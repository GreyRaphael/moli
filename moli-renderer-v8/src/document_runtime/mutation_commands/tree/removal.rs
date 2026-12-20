use super::super::{dom_binding_timing_started, record_dom_binding_timing};
use super::{node_iterators::NodeIteratorRemovalPlan, policy::TreeMutationSourceProfile};
use crate::{
    custom_elements,
    document_runtime::{DocumentRuntime, DomHandle, ScrollAnchorRemovalBatch},
    dom::native::{DomMutationEffects, Node},
    mutation_coordinator::RuntimeMutationOptions,
    native_bridge::{JsContextHost, element::StyleObservation},
};

pub(super) struct TreeRemovalPlan {
    pub(super) parent: DomHandle,
    pub(super) root: DomHandle,
    pub(super) lifecycle_connected_roots_before_remove: Vec<DomHandle>,
    pub(super) focus_reset_handle_before_remove: Option<DomHandle>,
    pub(super) focus_within_handles_before_remove: Vec<DomHandle>,
    pub(super) scroll_anchor_adjustment: Option<(f64, f64)>,
    pub(super) next_scroll_anchor_batch: Option<ScrollAnchorRemovalBatch>,
    pub(super) live_range_removal_index: Option<u32>,
    pub(super) live_range_previous_sibling: Option<DomHandle>,
    pub(super) node_iterator_plan: Option<NodeIteratorRemovalPlan>,
    pub(super) registry_retargets: Vec<custom_elements::RegistryAssociationRetarget>,
}

impl DocumentRuntime {
    pub(super) fn tree_removal_plan(
        &self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        parent: DomHandle,
        root: DomHandle,
    ) -> TreeRemovalPlan {
        self.tree_removal_plan_with_scroll_anchor(scope, host_ptr, parent, root, true)
    }

    fn tree_removal_plan_with_scroll_anchor(
        &self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        parent: DomHandle,
        root: DomHandle,
        compute_scroll_anchor: bool,
    ) -> TreeRemovalPlan {
        let roots = std::slice::from_ref(&root);
        let lifecycle_connected_roots_before_remove = roots
            .iter()
            .copied()
            .filter(|handle| self.is_custom_element_lifecycle_connected(*handle))
            .collect::<Vec<_>>();
        let focus_reset_handle_before_remove = self
            .focus_reset_handle_before_tree_change(roots, &lifecycle_connected_roots_before_remove);
        let focus_within_handles_before_remove = focus_reset_handle_before_remove
            .map(|active| self.focus_within_handles_for_active_element_before_tree_change(active))
            .unwrap_or_default();
        let (scroll_anchor_adjustment, next_scroll_anchor_batch) = if compute_scroll_anchor {
            self.window_scroll_anchor_plan_for_removal(scope, host_ptr, root)
        } else {
            self.scroll_anchor_removal_batch.set(None);
            (None, None)
        };
        let live_range_removal_index = if unsafe { &mut *host_ptr }.live_ranges_is_empty() {
            None
        } else {
            self.dom_host
                .child_index(parent, root)
                .map(|index| index as u32)
        };
        let live_range_previous_sibling = live_range_removal_index
            .and_then(|_| self.dom_host.node(root).and_then(Node::prev_sibling));
        let node_iterator_plan = if unsafe { &*host_ptr }.node_iterators_is_empty() {
            None
        } else {
            self.node_iterator_pre_remove_plan(parent, root)
        };
        let registry_retargets =
            custom_elements::registry_association_retargets_before_removal(host_ptr, root);
        TreeRemovalPlan {
            parent,
            root,
            lifecycle_connected_roots_before_remove,
            focus_reset_handle_before_remove,
            focus_within_handles_before_remove,
            scroll_anchor_adjustment,
            next_scroll_anchor_batch,
            live_range_removal_index,
            live_range_previous_sibling,
            node_iterator_plan,
            registry_retargets,
        }
    }

    pub(super) fn apply_tree_removal_node_iterator_plan_if_changed(
        &self,
        host_ptr: *mut JsContextHost,
        removal_plan: &TreeRemovalPlan,
        effects: &DomMutationEffects,
    ) {
        if effects.did_change()
            && let Some(node_iterator_plan) = removal_plan.node_iterator_plan.as_ref()
        {
            self.apply_node_iterator_pre_remove_plan(host_ptr, node_iterator_plan);
        }
    }

    pub(crate) fn remove_child(
        &mut self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        parent: DomHandle,
        child: DomHandle,
    ) -> bool {
        self.remove_child_with_source_profile(
            scope,
            host_ptr,
            parent,
            child,
            TreeMutationSourceProfile::js_dom_api(),
        )
    }

    pub(crate) fn remove_child_appending_to_current_reaction_queue(
        &mut self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        parent: DomHandle,
        child: DomHandle,
    ) -> bool {
        self.remove_child_with_source_profile(
            scope,
            host_ptr,
            parent,
            child,
            TreeMutationSourceProfile::js_dom_api_appending_to_current_reaction_queue(),
        )
    }

    /// Implements the DOM all-children removal used by `Document::open()`.
    ///
    /// The structural work still runs through the ordinary removal owner so
    /// ranges, focus, stylesheet candidates, child browsing contexts, and
    /// custom-element reactions cannot drift from `removeChild()`. Applying
    /// the collected effects once also preserves the DOM replace-all observer
    /// contract: one record containing every removed document child.
    pub(crate) fn remove_all_children_for_document_replacement(
        &mut self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        parent: DomHandle,
    ) -> bool {
        let removed_children = self.dom_host.child_handles(parent).collect::<Vec<_>>();
        if removed_children.is_empty() {
            return false;
        }

        let mut removal_plans = Vec::with_capacity(removed_children.len());
        let mut combined_effects = DomMutationEffects::default();
        let mut prepublished_removals = Vec::new();
        for &child in &removed_children {
            // Document replacement (`document.open()` / `setContent()`) tears down
            // every top-level child of the Document; running synchronous scroll
            // anchoring per child would force full layout passes on a discarded tree.
            let removal_plan =
                self.tree_removal_plan_with_scroll_anchor(scope, host_ptr, parent, child, false);
            prepublished_removals
                .extend(self.break_on_dom_debugger_before_tree_removal(host_ptr, parent, child));
            let effects = self.remove_child_effects_in_structural_scope(parent, child);
            self.apply_tree_removal_node_iterator_plan_if_changed(
                host_ptr,
                &removal_plan,
                &effects,
            );
            combined_effects.merge(effects);
            removal_plans.push(removal_plan);
        }
        combined_effects.coalesce_child_list_removals(parent, &removed_children);

        let changed = self.apply_runtime_mutation_effects_with_prepublished_removals(
            scope,
            host_ptr,
            combined_effects,
            RuntimeMutationOptions::js_dom_api(),
            prepublished_removals,
        );
        if changed {
            let profile =
                TreeMutationSourceProfile::js_dom_api_appending_to_current_reaction_queue();
            for removal_plan in &removal_plans {
                self.dispatch_tree_removal_side_effects_after_change(
                    scope,
                    host_ptr,
                    removal_plan,
                    profile,
                );
            }
        }
        changed
    }

    pub(super) fn remove_child_with_source_profile(
        &mut self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        parent: DomHandle,
        child: DomHandle,
        source_profile: TreeMutationSourceProfile,
    ) -> bool {
        let started = dom_binding_timing_started();
        let removal_plan = self.tree_removal_plan(scope, host_ptr, parent, child);
        let prepublished_removals =
            self.break_on_dom_debugger_before_tree_removal(host_ptr, parent, child);
        let effects = self.remove_child_effects_in_structural_scope(parent, child);
        self.apply_tree_removal_node_iterator_plan_if_changed(host_ptr, &removal_plan, &effects);
        let changed = self.apply_runtime_mutation_effects_with_prepublished_removals(
            scope,
            host_ptr,
            effects,
            RuntimeMutationOptions::js_dom_api(),
            prepublished_removals,
        );
        if changed {
            let dom_version_after_removal = self.dom_host.dom_version();
            self.dispatch_tree_removal_side_effects_after_change(
                scope,
                host_ptr,
                &removal_plan,
                source_profile,
            );
            if let Some(mut next_batch) = removal_plan.next_scroll_anchor_batch
                && self.dom_host.dom_version() == dom_version_after_removal
                && (crate::window_host::current_window_scroll_position(scope).1
                    - next_batch.expected_scroll_y)
                    .abs()
                    <= f64::EPSILON
            {
                next_batch.expected_dom_version = dom_version_after_removal;
                self.scroll_anchor_removal_batch.set(Some(next_batch));
            }
        }
        record_dom_binding_timing("dom.removeChild", started);
        changed
    }

    fn window_scroll_anchor_plan_for_removal(
        &self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        child: DomHandle,
    ) -> (Option<(f64, f64)>, Option<ScrollAnchorRemovalBatch>) {
        let previous_batch = self.scroll_anchor_removal_batch.take();
        if !self.dom_host.is_connected(child)
            || !self
                .dom_host
                .node(child)
                .is_some_and(|node| node.is_element())
        {
            return (None, None);
        }
        let (scroll_x, scroll_y) = crate::window_host::current_window_scroll_position(scope);
        if !scroll_x.is_finite() || !scroll_y.is_finite() {
            return (None, None);
        }
        // Scroll anchoring only computes a vertical adjustment from the removed
        // element's block-axis rect. `scroll_x` is passed through only when such
        // an adjustment is made, so a horizontally scrolled page at `scrollY == 0`
        // has no anchoring work to perform here. Keep this before overflow-anchor
        // style lookup and geometry: repeated connected removals can
        // otherwise amplify those compatibility reads into DCL-critical work.
        if scroll_y <= 0.0 {
            return (None, None);
        }
        let runtime = unsafe { &*host_ptr };
        let Some(owner_document) = self.dom_host.owner_document_handle(child) else {
            return (None, None);
        };
        if let Some(window_document) = active_window_document(scope, runtime)
            && window_document != owner_document
        {
            return (None, None);
        }
        let Some(is_in_flow) = self.inspect_removal_scroll_anchoring_style(runtime, child) else {
            return (None, None);
        };
        let style_epoch = runtime.style_invalidation_epoch_for_document(owner_document);

        // Consecutive batch removals with zero intervening DOM/style/scroll/viewport
        // mutations can reuse the frozen layout snapshot from the first removal in the
        // batch whenever the geometric shift is exact (non-overlapping document-space
        // bands, zero-height, or out-of-flow). Ambiguous cases conservatively fall back
        // to a fresh synchronous layout pass.
        let cached_resolution = previous_batch.and_then(|batch| {
            if batch.document != owner_document
                || batch.expected_dom_version != self.dom_host.dom_version()
                || (batch.expected_scroll_y - scroll_y).abs() > f64::EPSILON
                || batch.style_epoch != style_epoch
                || runtime.is_latest_layout_dom_fresh()
            {
                return None;
            }
            let (cached_rect, tree_scroll_y) =
                crate::native_bridge::element::cached_scroll_adjusted_client_rect_with_scroll(
                    runtime,
                    owner_document,
                    child,
                )?;
            let orig_doc_top = cached_rect.top + tree_scroll_y;
            let orig_doc_bottom = orig_doc_top + cached_rect.height;
            let effective_rect = resolve_batched_removal_rect(
                batch,
                cached_rect,
                orig_doc_top,
                orig_doc_bottom,
                scroll_y,
            )?;
            Some((effective_rect, orig_doc_top, orig_doc_bottom, batch))
        });

        let (rect, orig_doc_top, orig_doc_bottom, mut next_batch) = if let Some(resolved) =
            cached_resolution
        {
            resolved
        } else {
            let rect = match crate::native_bridge::element::observable_scroll_adjusted_client_rect(
                runtime,
                child,
                scroll_x,
                scroll_y,
                moli_layout::LayoutFlushReason::SynchronousGeometry,
            ) {
                Ok(rect) => rect,
                Err(error) => {
                    tracing::warn!(%error, "skipping scroll anchoring after layout failure");
                    return (None, None);
                }
            };
            let tree_scroll_y = runtime
                .with_latest_layout_tree_for_document(owner_document, |tree| {
                    f64::from(tree.viewport_scroll.y)
                })
                .unwrap_or(scroll_y);
            let orig_doc_top = rect.top + tree_scroll_y;
            let orig_doc_bottom = orig_doc_top + rect.height;
            let fresh_batch = ScrollAnchorRemovalBatch {
                document: owner_document,
                expected_dom_version: 0,
                expected_scroll_y: scroll_y,
                style_epoch,
                removed_above_in_flow_height: 0.0,
                removed_in_flow_doc_band: None,
                had_below_viewport_in_flow_removal: false,
            };
            (rect, orig_doc_top, orig_doc_bottom, fresh_batch)
        };

        let (adjustment, post_scroll_y, straddled_viewport_top) =
            if rect.height <= 0.0 || rect.top >= 0.0 {
                (None, scroll_y, false)
            } else {
                let delta = rect.height.min(-rect.top);
                let straddled = rect.top + rect.height > 0.0;
                if delta > 0.0 {
                    let next_y = (scroll_y - delta).max(0.0);
                    (Some((scroll_x, next_y)), next_y, straddled)
                } else {
                    (None, scroll_y, straddled)
                }
            };

        let next_batch = if runtime.layout_policy().uses_real_layout()
            && !straddled_viewport_top
            && post_scroll_y > 0.0
        {
            next_batch.expected_scroll_y = post_scroll_y;
            next_batch.style_epoch = style_epoch;
            if is_in_flow && rect.height > 0.0 {
                next_batch.removed_in_flow_doc_band = match next_batch.removed_in_flow_doc_band {
                    Some((min_y, max_y)) => {
                        Some((min_y.min(orig_doc_top), max_y.max(orig_doc_bottom)))
                    }
                    None => Some((orig_doc_top, orig_doc_bottom)),
                };
                if rect.top >= 0.0 {
                    next_batch.had_below_viewport_in_flow_removal = true;
                } else {
                    next_batch.removed_above_in_flow_height += rect.height;
                }
            }
            Some(next_batch)
        } else {
            None
        };

        (adjustment, next_batch)
    }

    pub(super) fn window_scroll_anchor_adjustment_for_connected_roots_moved_to_disconnected_parent(
        &self,
        scope: &mut v8::PinScope<'_, '_>,
        host_ptr: *mut JsContextHost,
        parent: DomHandle,
        roots: &[DomHandle],
    ) -> Option<(f64, f64)> {
        self.scroll_anchor_removal_batch.set(None);
        if self.dom_host.is_connected(parent) {
            return None;
        }
        let (scroll_x, mut scroll_y) = crate::window_host::current_window_scroll_position(scope);
        if !scroll_x.is_finite() || !scroll_y.is_finite() || scroll_y <= 0.0 {
            return None;
        }
        let runtime = unsafe { &*host_ptr };
        let window_document = active_window_document(scope, runtime);
        let mut adjusted = false;
        for &root in roots {
            if !self.dom_host.is_connected(root)
                || !self
                    .dom_host
                    .node(root)
                    .is_some_and(|node| node.is_element())
            {
                continue;
            }
            if let Some(window_document) = window_document
                && self.dom_host.owner_document_handle(root) != Some(window_document)
            {
                continue;
            }
            if self
                .inspect_removal_scroll_anchoring_style(runtime, root)
                .is_none()
            {
                continue;
            }
            let rect = match crate::native_bridge::element::observable_scroll_adjusted_client_rect(
                runtime,
                root,
                scroll_x,
                scroll_y,
                moli_layout::LayoutFlushReason::SynchronousGeometry,
            ) {
                Ok(rect) => rect,
                Err(error) => {
                    tracing::warn!(%error, "skipping one moved scroll anchor after layout failure");
                    continue;
                }
            };
            if rect.height <= 0.0 || rect.top >= 0.0 {
                continue;
            }
            let delta = rect.height.min(-rect.top);
            if delta > 0.0 {
                scroll_y -= delta;
                adjusted = true;
                if scroll_y <= 0.0 {
                    break;
                }
            }
        }
        adjusted.then_some((scroll_x, scroll_y))
    }

    /// Inspects `child` and its ancestors in a single `StyleObservation`.
    /// Returns `None` if scroll anchoring is excluded (`overflow-anchor: none`) or
    /// the removed subtree produces no layout boxes (`display: none`), avoiding a
    /// full synchronous layout pass for non-rendered elements (`<script>`, `<style>`,
    /// `<meta>`, `<link>`, hidden nodes). Otherwise returns `Some(is_in_flow)`.
    fn inspect_removal_scroll_anchoring_style(
        &self,
        runtime: &JsContextHost,
        child: DomHandle,
    ) -> Option<bool> {
        let mut observation = StyleObservation::new(runtime);
        let mut is_in_flow = true;
        let mut current = Some(child);
        while let Some(handle) = current {
            if self
                .dom_host
                .node(handle)
                .is_some_and(|node| node.is_element())
            {
                let read = observation.read(handle);
                if read.property("display") == "none" || read.property("overflow-anchor") == "none"
                {
                    return None;
                }
                if handle == child {
                    is_in_flow =
                        !matches!(read.property("position").as_str(), "absolute" | "fixed");
                }
            }
            current = self.dom_host.node(handle).and_then(Node::parent_node);
        }
        Some(is_in_flow)
    }
}

fn active_window_document(
    scope: &mut v8::PinScope<'_, '_>,
    runtime: &JsContextHost,
) -> Option<DomHandle> {
    runtime
        .current_window_document_task_target(scope)
        .and_then(|target| match target.dispatch_scope() {
            crate::native_bridge::OwnerDispatchScope::Top => Some(runtime.document_handle()),
            crate::native_bridge::OwnerDispatchScope::Child(handle) => {
                runtime.child_browsing_context_document_handle(handle)
            }
            crate::native_bridge::OwnerDispatchScope::LightweightPopup(popup_id) => {
                runtime.lightweight_popup_document_handle(popup_id)
            }
        })
}

fn resolve_batched_removal_rect(
    batch: ScrollAnchorRemovalBatch,
    cached_rect: crate::native_bridge::element::ClientRect,
    orig_doc_top: f64,
    orig_doc_bottom: f64,
    scroll_y: f64,
) -> Option<crate::native_bridge::element::ClientRect> {
    if cached_rect.height <= 0.0 {
        return Some(cached_rect);
    }
    let Some((band_min, band_max)) = batch.removed_in_flow_doc_band else {
        return Some(crate::native_bridge::element::ClientRect {
            top: orig_doc_top - scroll_y,
            ..cached_rect
        });
    };
    if orig_doc_top >= band_max - 1e-3 {
        if !batch.had_below_viewport_in_flow_removal {
            return Some(crate::native_bridge::element::ClientRect {
                top: (orig_doc_top - batch.removed_above_in_flow_height) - scroll_y,
                ..cached_rect
            });
        }
        if batch.removed_above_in_flow_height == 0.0 && orig_doc_top - scroll_y >= 0.0 {
            return Some(crate::native_bridge::element::ClientRect {
                top: orig_doc_top - scroll_y,
                ..cached_rect
            });
        }
        return None;
    }
    if orig_doc_bottom <= band_min + 1e-3 {
        return Some(crate::native_bridge::element::ClientRect {
            top: orig_doc_top - scroll_y,
            ..cached_rect
        });
    }
    None
}

#[cfg(test)]
mod batch_scroll_anchor_tests {
    use super::{ScrollAnchorRemovalBatch, resolve_batched_removal_rect};
    use crate::{document_runtime::DomHandle, native_bridge::element::ClientRect};

    fn rect(top: f64, height: f64) -> ClientRect {
        ClientRect {
            left: 0.0,
            top,
            right: 100.0,
            bottom: top + height,
            width: 100.0,
            height,
        }
    }

    fn base_batch() -> ScrollAnchorRemovalBatch {
        ScrollAnchorRemovalBatch {
            document: DomHandle::new(1),
            expected_dom_version: 10,
            expected_scroll_y: 500.0,
            style_epoch: (1, 1),
            removed_above_in_flow_height: 0.0,
            removed_in_flow_doc_band: None,
            had_below_viewport_in_flow_removal: false,
        }
    }

    #[test]
    fn forward_above_viewport_removal_shifts_subsequent_items_by_removed_height() {
        let mut batch = base_batch();
        batch.expected_scroll_y = 460.0;
        batch.removed_above_in_flow_height = 40.0;
        batch.removed_in_flow_doc_band = Some((0.0, 40.0));

        // Item 1 was originally at doc y=40..80. With scrollY=460, raw snapshot reports top=-420.
        // Because Item 0 (40px above) was removed, real doc y is 0..40 -> real top = 0 - 460 = -460.
        let resolved = resolve_batched_removal_rect(batch, rect(-420.0, 40.0), 40.0, 80.0, 460.0)
            .expect("non-overlapping item below removed band should reuse snapshot");
        assert!((resolved.top - (-460.0)).abs() < 1e-6);
        assert!((resolved.height - 40.0).abs() < 1e-6);
    }

    #[test]
    fn reverse_above_viewport_removal_keeps_upper_item_doc_y_unchanged() {
        let mut batch = base_batch();
        batch.expected_scroll_y = 460.0;
        batch.removed_above_in_flow_height = 40.0;
        batch.removed_in_flow_doc_band = Some((100.0, 140.0));

        // Item strictly above removed band (doc y=60..100) did not shift in document space.
        let resolved = resolve_batched_removal_rect(batch, rect(-400.0, 40.0), 60.0, 100.0, 460.0)
            .expect("non-overlapping item above removed band should reuse snapshot");
        assert!((resolved.top - (-400.0)).abs() < 1e-6);
    }

    #[test]
    fn overlapping_band_falls_back_to_fresh_layout() {
        let mut batch = base_batch();
        batch.expected_scroll_y = 460.0;
        batch.removed_above_in_flow_height = 40.0;
        batch.removed_in_flow_doc_band = Some((40.0, 80.0));

        // Side-by-side flex/grid sibling shares doc y=40..80 -> must fall back.
        assert!(
            resolve_batched_removal_rect(batch, rect(-420.0, 40.0), 40.0, 80.0, 460.0).is_none()
        );
    }

    #[test]
    fn below_viewport_batch_keeps_reusing_for_below_items() {
        let mut batch = base_batch();
        batch.expected_scroll_y = 200.0;
        batch.removed_in_flow_doc_band = Some((300.0, 340.0));
        batch.had_below_viewport_in_flow_removal = true;

        let resolved = resolve_batched_removal_rect(batch, rect(140.0, 40.0), 340.0, 380.0, 200.0)
            .expect("below-viewport removal should stay below viewport");
        assert!(resolved.top >= 0.0);
    }
}
