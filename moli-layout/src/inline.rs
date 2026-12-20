// SPDX-License-Identifier: MIT OR Apache-2.0
//
// The one-Parley-tree-per-IFC shape follows DioxusLabs/blitz commit
// d788124ab881f9bb537cb452ec1d837604a374a8, especially
// `layout/construct.rs::build_inline_layout_into`. Moli deliberately
// keeps the item stream, source mapping, and Parley layout pass-local.
// Relative positioning of atomic inline boxes additionally follows Blitz
// commit 4a9be930accc971675d5730e4fde3cfa13c3b57e.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Debug,
    hash::Hash,
    ops::Range,
};

use parley::{BreakReason, InlineBox, InlineBoxKind, Layout, PositionedLayoutItem, TextStyle};
use taffy::{MaybeResolve as _, Point, Size};

use crate::{
    LayoutBoxId, LayoutBoxKind, LayoutWorld, PaintColor, PaintRect,
    style::{
        InlineDirection, InlineTextTransform, InlineUnicodeBidi, InlineVerticalAlign,
        InlineWhiteSpaceCollapse, LayoutInlineAlignment,
    },
    stylo_to_parley::TextBrush,
    text::{DocumentLayoutServices, InlineFontMetrics},
};

/// Resolve the relative inset applied after Parley has positioned an atomic
/// inline box. Taffy cannot do this itself because atomic IFC children are
/// represented as Parley inline objects and their final locations are written
/// back after line layout.
pub(crate) fn relative_atomic_inset_offset(
    style: &taffy::Style<style::Atom>,
    containing_block_size: Size<f32>,
    container_direction: InlineDirection,
) -> Point<f32> {
    let inset = taffy::Rect {
        left: style.inset.left.maybe_resolve(
            containing_block_size.width,
            crate::style::resolve_stylo_calc_value,
        ),
        right: style.inset.right.maybe_resolve(
            containing_block_size.width,
            crate::style::resolve_stylo_calc_value,
        ),
        top: style.inset.top.maybe_resolve(
            containing_block_size.height,
            crate::style::resolve_stylo_calc_value,
        ),
        bottom: style.inset.bottom.maybe_resolve(
            containing_block_size.height,
            crate::style::resolve_stylo_calc_value,
        ),
    };
    Point {
        x: if container_direction == InlineDirection::Rtl {
            inset
                .right
                .map(|value| -value)
                .or(inset.left)
                .unwrap_or(0.0)
        } else {
            inset
                .left
                .or(inset.right.map(|value| -value))
                .unwrap_or(0.0)
        },
        y: inset
            .top
            .or(inset.bottom.map(|value| -value))
            .unwrap_or(0.0),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InlineSourceMapEntry {
    pub(crate) output_range: Range<usize>,
    pub(crate) box_id: LayoutBoxId,
    pub(crate) source_byte_range: Range<usize>,
    pub(crate) source_utf16_range: Range<usize>,
    /// UTF-8 byte length per codepoint when output bytes map 1:1 verbatim to
    /// source bytes (`1`, `2`, `3`, or `4`), or `0` for atomic/non-verbatim
    /// mappings (CRLF merges, collapsed multi-space, case-expansion, etc.).
    pub(crate) verbatim_stride: u8,
}

#[derive(Clone, Debug)]
pub(crate) struct InlineTextUnit {
    pub(crate) output_range: Range<usize>,
    pub(crate) style_box: LayoutBoxId,
    pub(crate) ancestors: Vec<LayoutBoxId>,
    pub(crate) control: bool,
    pub(crate) break_spaces_opportunity: bool,
}

#[derive(Clone, Debug)]
struct SourceOrigin {
    box_id: LayoutBoxId,
    byte_range: Range<usize>,
    utf16_range: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineObjectRole {
    Atomic,
    Float,
    OutOfFlow,
    StartEdge,
    EndEdge,
}

#[derive(Clone, Debug)]
pub(crate) struct InlineObject {
    pub(crate) box_id: LayoutBoxId,
    pub(crate) role: InlineObjectRole,
    pub(crate) ancestors: Vec<LayoutBoxId>,
    /// The object's own computed `vertical-align`. Structural ancestor shifts
    /// are applied by the per-line inline box-state tree.
    pub(crate) vertical_align: InlineVerticalAlign,
}

/// Pass-owned metadata for one non-atomic inline box flattened into Parley.
///
/// Parley owns shaping and inline-axis breaking, while this hierarchy restores
/// the box states required by CSS line layout. It mirrors Blink's
/// `InlineBoxState`: every inline keeps its own font strut, parent, and
/// `vertical-align` instead of composing all ancestors onto each glyph run.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InlineStructuralBox {
    pub(crate) box_id: LayoutBoxId,
    pub(crate) parent: LayoutBoxId,
    pub(crate) vertical_align: InlineVerticalAlign,
    pub(crate) strut: Option<InlineStrutMetrics>,
    pub(crate) include_used_font_metrics: bool,
}

#[derive(Debug)]
pub(crate) struct InlineFormattingContext {
    pub(crate) root_style: LayoutBoxId,
    /// Reusable Parley layout for intrinsic and final-width probes. Line
    /// breaking replaces only Parley's line output while retaining the shaped
    /// runs, clusters, glyphs, and their allocations, so probes must not clone
    /// the complete shaped paragraph.
    pub(crate) measurement_layout: Option<Layout<TextBrush>>,
    /// The accepted `PerformLayout` result consumed by paint and CSSOM. This is
    /// kept separate from the reusable measurement layout so a later intrinsic
    /// probe cannot overwrite the last accepted line layout.
    pub(crate) laid_out: Option<Layout<TextBrush>>,
    /// Pass-local memo for intrinsic widths of a pure-text paragraph. Numeric
    /// positioning buffers intentionally remain probe-local: retaining their
    /// capacity on every IFC increases the peak footprint of the fresh layout
    /// world more than it saves allocator traffic.
    pub(crate) content_widths: InlineContentWidthsMemo,
    pub(crate) text_units: Vec<InlineTextUnit>,
    pub(crate) source_map: Vec<InlineSourceMapEntry>,
    pub(crate) selection: Option<InlineSelection>,
    pub(crate) objects: Vec<InlineObject>,
    /// Primary-font metrics indexed by Parley's style index. Glyph runs may
    /// use fallback fonts, but their CSSOM rectangles and text-edge alignment
    /// retain these primary metrics. Only `line-height: normal` additionally
    /// unites the used font's metrics into the enclosing line box.
    pub(crate) font_metrics: Vec<Option<InlineFontMetrics>>,
    /// The IFC owner's primary-font strut used while reconstructing CSS line
    /// baselines. Fallback glyph fonts must not replace its line height or
    /// x-height.
    pub(crate) parent_strut: Option<InlineStrutMetrics>,
    pub(crate) root_includes_used_font_metrics: bool,
    /// Direct structural parent of each shaped style. Including this identity
    /// in style deduplication prevents glyph runs from crossing a box-state
    /// boundary even when their paint/font properties are otherwise equal.
    pub(crate) style_parents: Vec<LayoutBoxId>,
    pub(crate) structural_boxes: Vec<InlineStructuralBox>,
    pub(crate) line_placements: Vec<InlineLinePlacement>,
    pub(crate) fragments: InlineFragments,
}

#[derive(Debug, Default)]
pub(crate) struct InlineContentWidthsMemo {
    entry: Option<InlineContentWidthsCache>,
    #[cfg(test)]
    hits: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InlineContentWidthsCacheKey {
    indent_bits: u32,
    each_line: bool,
    hanging: bool,
}

impl InlineContentWidthsCacheKey {
    fn new(indent: f32, options: parley::IndentOptions) -> Self {
        Self {
            indent_bits: indent.to_bits(),
            each_line: options.each_line,
            hanging: options.hanging,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct InlineContentWidthsCache {
    key: InlineContentWidthsCacheKey,
    widths: parley::ContentWidths,
}

impl InlineContentWidthsMemo {
    /// Reuses intrinsic widths only when the IFC contains shaped text and no
    /// inline object whose width can change between Taffy probes.
    ///
    /// Parley deliberately recalculates content widths on every call. For a
    /// pure-text IFC, however, the scanned items and cluster advances are
    /// immutable for this fresh layout pass. The key includes text-indent so
    /// this adapter remains correct if Parley starts incorporating indentation
    /// into intrinsic widths in a future release.
    pub(crate) fn content_widths_for_probe(
        &mut self,
        layout: &Layout<TextBrush>,
        indent: f32,
        options: parley::IndentOptions,
    ) -> parley::ContentWidths {
        if !layout.inline_boxes().is_empty() {
            return layout.calculate_content_widths();
        }

        let key = InlineContentWidthsCacheKey::new(indent, options);
        if let Some(cached) = self.entry.filter(|cached| cached.key == key) {
            #[cfg(test)]
            {
                self.hits += 1;
            }
            return cached.widths;
        }

        let widths = layout.calculate_content_widths();
        self.entry = Some(InlineContentWidthsCache { key, widths });
        widths
    }
}

/// Restores the reusable Parley paragraph to its shaped, unbroken state before
/// another inline measurement probe.
///
/// `text-align: justify` mutates whitespace cluster advances. Parley undoes
/// those adjustments when a new line breaker is created, so this reset must
/// happen before intrinsic content widths are read for the next probe. Dropping
/// the breaker immediately also clears the previous line output while retaining
/// its vector capacity and all shaped runs, clusters, and glyphs.
pub(crate) fn reset_inline_layout_for_probe(layout: &mut Layout<TextBrush>) {
    drop(layout.break_lines());
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct InlineStrutMetrics {
    line_ascent: f32,
    line_descent: f32,
    text_ascent: f32,
    text_descent: f32,
    x_height: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InlineSelection {
    Range(Range<usize>),
    Caret { offset: usize, color: PaintColor },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineLinePlacement {
    pub(crate) line_index: usize,
    pub(crate) rect: PaintRect,
    pub(crate) baseline: f32,
    /// CSS phantom line boxes retain positions for their inline descendants,
    /// but do not contribute height, baselines, or block margin-collapse
    /// barriers.
    pub(crate) phantom: bool,
    content_offset: f32,
    item_offsets: Vec<f32>,
    glyph_offsets: Vec<InlineGlyphOffset>,
    box_block_placements: Vec<InlineBoxBlockPlacement>,
}

/// Numeric line-box result shared by intrinsic measurement and final inline
/// placement. Intrinsic probes need these four values, but do not need the
/// per-item, per-glyph, and per-box vectors stored by [`InlineLinePlacement`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct InlineLineMetrics {
    pub(crate) line_expansion: f32,
    pub(crate) first_baseline: Option<f32>,
    pub(crate) last_baseline: Option<f32>,
    pub(crate) has_non_phantom_line: bool,
}

impl InlineLinePlacement {
    pub(crate) fn item_offset(&self, item_index: usize) -> f32 {
        self.item_offsets
            .get(item_index)
            .copied()
            .unwrap_or_default()
    }

    fn glyph_offset(&self, run_index: usize, style_index: usize) -> f32 {
        self.glyph_offsets
            .iter()
            .find(|offset| offset.run_index == run_index && offset.style_index == style_index)
            .map_or(self.content_offset, |offset| offset.offset)
    }

    pub(crate) fn translate_block_axis(&mut self, offset: f32) {
        self.rect.y += offset;
        self.baseline += offset;
        self.content_offset += offset;
        for item_offset in &mut self.item_offsets {
            *item_offset += offset;
        }
        for glyph_offset in &mut self.glyph_offsets {
            glyph_offset.offset += offset;
        }
        for box_placement in &mut self.box_block_placements {
            box_placement.top += offset;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct InlineGlyphOffset {
    run_index: usize,
    style_index: usize,
    offset: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct InlineBoxBlockPlacement {
    box_id: LayoutBoxId,
    top: f32,
    height: f32,
}

impl InlineFormattingContext {
    pub(crate) fn object(&self, id: u64) -> Option<&InlineObject> {
        usize::try_from(id)
            .ok()
            .and_then(|index| self.objects.get(index))
    }

    fn style_parent(&self, index: usize) -> LayoutBoxId {
        self.style_parents
            .get(index)
            .copied()
            .unwrap_or(self.root_style)
    }

    fn box_includes_used_font_metrics(&self, box_id: LayoutBoxId) -> bool {
        if box_id == self.root_style {
            return self.root_includes_used_font_metrics;
        }
        self.structural_box(box_id)
            .is_some_and(|state| state.include_used_font_metrics)
    }

    fn structural_box(&self, id: LayoutBoxId) -> Option<&InlineStructuralBox> {
        self.structural_boxes
            .iter()
            .find(|state| state.box_id == id)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct InlineFragments {
    pub(crate) lines: Vec<InlineLineFragment>,
    pub(crate) text: Vec<InlineSourceFragment>,
    pub(crate) boxes: Vec<InlineBoxFragment>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InlineLineFragment {
    pub(crate) line_index: usize,
    pub(crate) rect: PaintRect,
    /// Conservative glyph/decoration/shadow ink used only by capture culling.
    /// CSSOM line geometry continues to use `rect`.
    pub(crate) paint_bounds: InlinePaintBounds,
    pub(crate) baseline: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum InlinePaintBounds {
    #[default]
    Empty,
    Bounded(PaintRect),
    Unbounded,
}

impl InlinePaintBounds {
    fn include(&mut self, rect: PaintRect) {
        *self = match *self {
            Self::Empty => Self::Bounded(rect),
            Self::Bounded(current) => Self::Bounded(current.union(rect)),
            Self::Unbounded => Self::Unbounded,
        };
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineSourceFragment {
    pub(crate) line_index: usize,
    pub(crate) box_id: LayoutBoxId,
    pub(crate) source_byte_range: Range<usize>,
    pub(crate) source_utf16_range: Range<usize>,
    pub(crate) rtl: bool,
    pub(crate) rect: PaintRect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InlineBoxFragment {
    pub(crate) line_index: usize,
    pub(crate) box_id: LayoutBoxId,
    pub(crate) rect: PaintRect,
    pub(crate) has_start_edge: bool,
    pub(crate) has_end_edge: bool,
}

pub(crate) fn build_inline_fragments(
    context: &InlineFormattingContext,
    layout: &Layout<TextBrush>,
    line_placements: &[InlineLinePlacement],
) -> InlineFragments {
    // Binary overlap lookup relies on both endpoints being monotonic. Validate
    // each immutable normalization product once, rather than rescanning the
    // complete maps for every visual glyph cluster in debug and test builds.
    debug_assert!(output_ranges_are_monotonic(&context.text_units));
    debug_assert!(output_ranges_are_monotonic(&context.source_map));
    let mut fragments = InlineFragments::default();
    let mut box_fragments = HashMap::<(usize, usize), FragmentAccumulator>::new();
    let mut text_fragments = Vec::<InlineSourceFragment>::new();
    let style_paint_outsets = layout
        .styles()
        .iter()
        .map(text_style_paint_outsets)
        .collect::<Vec<_>>();

    for (line_index, line) in layout.lines().enumerate() {
        let line_text_start = text_fragments.len();
        let metrics = line.metrics();
        let placement = line_placements
            .get(line_index)
            .filter(|placement| placement.line_index == line_index);
        let line_rect = placement.map_or_else(
            || {
                PaintRect::new(
                    metrics.inline_min_coord + metrics.offset,
                    metrics.block_min_coord,
                    metrics.advance,
                    (metrics.block_max_coord - metrics.block_min_coord).max(0.0),
                )
            },
            |placement| placement.rect,
        );
        fragments.lines.push(InlineLineFragment {
            line_index,
            rect: line_rect,
            paint_bounds: context
                .selection
                .as_ref()
                .map_or(InlinePaintBounds::Empty, |_| {
                    InlinePaintBounds::Bounded(line_rect)
                }),
            baseline: placement.map_or(metrics.baseline, |placement| placement.baseline),
        });
        if let Some(placement) = placement {
            for box_placement in &placement.box_block_placements {
                box_fragments
                    .entry((box_placement.box_id.index(), line_index))
                    .or_default()
                    .include_block_axis(box_placement.top, box_placement.height);
            }
        }

        for run in line.runs() {
            let run_metrics = run.metrics();
            for cluster in run.visual_clusters() {
                let range = cluster.text_range();
                let style_index = cluster
                    .glyphs()
                    .next()
                    .map(|glyph| glyph.style_index())
                    .unwrap_or_default();
                let vertical_offset = placement.map_or(0.0, |placement| {
                    placement.glyph_offset(run.index(), style_index)
                });
                // CSSOM text quads use the typographic font box. CSS
                // `line-height` and its leading enlarge the containing line
                // box, but not LayoutText/Range geometry. This matches
                // Blink's InlineBoxState::text_top/text_height contract.
                let font_metrics = context
                    .font_metrics
                    .get(style_index)
                    .copied()
                    .flatten()
                    .map(|metrics| inline_strut_metrics(metrics, true));
                let ascent = font_metrics.map_or(run_metrics.ascent, |metrics| metrics.text_ascent);
                let descent =
                    font_metrics.map_or(run_metrics.descent, |metrics| metrics.text_descent);
                let rect = PaintRect::new(
                    metrics.inline_min_coord + cluster.visual_offset().unwrap_or(metrics.offset),
                    metrics.baseline - ascent + vertical_offset,
                    cluster.advance().max(0.0),
                    (ascent + descent).max(0.0),
                );
                if let Some(style) = layout.styles().get(style_index)
                    && style.brush.paint
                {
                    // Parley exposes typographic cluster boxes rather than
                    // exact outline bounds. A two-em guard is deliberately
                    // conservative for italic/color-glyph overhang, while the
                    // style sidecar adds arbitrary CSS shadow/decoration
                    // displacement. This work happens once, alongside final
                    // fragment materialization, not during every paint.
                    let glyph_guard = run.font_size().max(0.0) * 2.0 + 1.0;
                    let line = &mut fragments.lines[line_index];
                    match style_paint_outsets.get(style_index).copied().flatten() {
                        Some(outsets) => {
                            line.paint_bounds.include(outsets.outset(rect, glyph_guard))
                        }
                        None => line.paint_bounds = InlinePaintBounds::Unbounded,
                    }
                }
                for unit in overlapping_output_ranges(&context.text_units, &range) {
                    for ancestor in &unit.ancestors {
                        box_fragments
                            .entry((ancestor.index(), line_index))
                            .or_default()
                            .include_inline_axis(rect.x, rect.width);
                    }
                }
                let rtl = cluster.is_rtl();
                for source in overlapping_output_ranges(&context.source_map, &range) {
                    let (byte_range, utf16_range) = map_cluster_to_source(source, &range);
                    let merged = text_fragments.len() > line_text_start
                        && text_fragments.last_mut().is_some_and(|previous| {
                            try_merge_text_fragment(
                                previous,
                                source.box_id,
                                &byte_range,
                                &utf16_range,
                                rtl,
                                rect,
                            )
                        });
                    if !merged {
                        text_fragments.push(InlineSourceFragment {
                            line_index,
                            box_id: source.box_id,
                            source_byte_range: byte_range,
                            source_utf16_range: utf16_range,
                            rtl,
                            rect,
                        });
                    }
                }
            }
        }
        coalesce_line_text_fragments(&mut text_fragments, line_text_start);

        for (item_index, item) in line.items().enumerate() {
            let PositionedLayoutItem::InlineBox(positioned) = item else {
                continue;
            };
            let Some(object) = context.object(positioned.id) else {
                continue;
            };
            let rect = (object.role == InlineObjectRole::Atomic).then(|| {
                PaintRect::new(
                    positioned.x,
                    positioned.y
                        + placement.map_or(0.0, |placement| placement.item_offset(item_index)),
                    positioned.width.max(0.0),
                    positioned.height.max(0.0),
                )
            });
            for ancestor in &object.ancestors {
                let accumulator = box_fragments
                    .entry((ancestor.index(), line_index))
                    .or_default();
                if let Some(rect) = rect {
                    accumulator.include_inline_axis(rect.x, rect.width);
                } else if matches!(
                    object.role,
                    InlineObjectRole::StartEdge | InlineObjectRole::EndEdge
                ) {
                    accumulator.include_inline_axis(positioned.x, positioned.width);
                }
            }
            match object.role {
                InlineObjectRole::StartEdge | InlineObjectRole::EndEdge => {
                    let accumulator = box_fragments
                        .entry((object.box_id.index(), line_index))
                        .or_default();
                    accumulator.include_inline_axis(positioned.x, positioned.width);
                    accumulator.has_start_edge |= object.role == InlineObjectRole::StartEdge;
                    accumulator.has_end_edge |= object.role == InlineObjectRole::EndEdge;
                }
                InlineObjectRole::Atomic
                | InlineObjectRole::Float
                | InlineObjectRole::OutOfFlow => {}
            }
        }
    }

    let mut box_fragments = box_fragments.into_iter().collect::<Vec<_>>();
    box_fragments.sort_unstable_by_key(|(key, _)| *key);
    fragments.boxes = box_fragments
        .into_iter()
        .filter_map(|((box_index, line_index), accumulator)| {
            let line_rect = fragments.lines.get(line_index)?.rect;
            Some(InlineBoxFragment {
                line_index,
                box_id: LayoutBoxId::from_index(box_index),
                rect: accumulator.rect(line_rect)?,
                has_start_edge: accumulator.has_start_edge,
                has_end_edge: accumulator.has_end_edge,
            })
        })
        .collect();
    text_fragments.sort_unstable_by(|left, right| {
        left.box_id
            .index()
            .cmp(&right.box_id.index())
            .then_with(|| {
                left.source_byte_range
                    .start
                    .cmp(&right.source_byte_range.start)
            })
            .then_with(|| left.source_byte_range.end.cmp(&right.source_byte_range.end))
            .then_with(|| {
                left.source_utf16_range
                    .start
                    .cmp(&right.source_utf16_range.start)
            })
            .then_with(|| {
                left.source_utf16_range
                    .end
                    .cmp(&right.source_utf16_range.end)
            })
            .then_with(|| left.line_index.cmp(&right.line_index))
            .then_with(|| left.rtl.cmp(&right.rtl))
    });
    fragments.text = text_fragments;
    fragments
}

fn utf8_bytes_to_utf16_units(byte_delta: usize, stride: u8) -> usize {
    match stride {
        1 => byte_delta,
        2 => byte_delta / 2,
        3 => byte_delta / 3,
        4 => (byte_delta / 4) * 2,
        _ => unreachable!("invalid verbatim UTF-8 stride"),
    }
}

fn map_cluster_to_source(
    entry: &InlineSourceMapEntry,
    cluster_range: &Range<usize>,
) -> (Range<usize>, Range<usize>) {
    if entry.verbatim_stride == 0 {
        return (
            entry.source_byte_range.clone(),
            entry.source_utf16_range.clone(),
        );
    }
    let start = cluster_range.start.max(entry.output_range.start);
    let end = cluster_range.end.min(entry.output_range.end);
    let delta_start = start - entry.output_range.start;
    let delta_end = end - entry.output_range.start;
    let byte_range =
        (entry.source_byte_range.start + delta_start)..(entry.source_byte_range.start + delta_end);
    let utf16_delta_start = utf8_bytes_to_utf16_units(delta_start, entry.verbatim_stride);
    let utf16_delta_end = utf8_bytes_to_utf16_units(delta_end, entry.verbatim_stride);
    let utf16_range = (entry.source_utf16_range.start + utf16_delta_start)
        ..(entry.source_utf16_range.start + utf16_delta_end);
    (byte_range, utf16_range)
}

fn try_merge_text_fragment(
    previous: &mut InlineSourceFragment,
    box_id: LayoutBoxId,
    byte_range: &Range<usize>,
    utf16_range: &Range<usize>,
    rtl: bool,
    rect: PaintRect,
) -> bool {
    if previous.box_id != box_id || previous.rtl != rtl {
        return false;
    }
    let y_tol = previous.rect.height.abs().max(rect.height.abs()).max(1.0) * f32::EPSILON * 16.0;
    if (previous.rect.y - rect.y).abs() > y_tol
        || (previous.rect.height - rect.height).abs() > y_tol
    {
        return false;
    }
    let x_tol = previous.rect.right().abs().max(rect.x.abs()).max(1.0) * 1e-4;
    if rect.x > previous.rect.right() + x_tol || previous.rect.x > rect.right() + x_tol {
        return false;
    }
    if previous.source_byte_range == *byte_range && previous.source_utf16_range == *utf16_range {
        previous.rect = previous.rect.union(rect);
        return true;
    }
    if previous.source_byte_range.end == byte_range.start
        && previous.source_utf16_range.end == utf16_range.start
    {
        previous.source_byte_range.end = byte_range.end;
        previous.source_utf16_range.end = utf16_range.end;
        previous.rect = previous.rect.union(rect);
        return true;
    }
    if byte_range.end == previous.source_byte_range.start
        && utf16_range.end == previous.source_utf16_range.start
    {
        previous.source_byte_range.start = byte_range.start;
        previous.source_utf16_range.start = utf16_range.start;
        previous.rect = previous.rect.union(rect);
        return true;
    }
    false
}

fn coalesce_line_text_fragments(fragments: &mut Vec<InlineSourceFragment>, line_text_start: usize) {
    if fragments.len().saturating_sub(line_text_start) <= 1 {
        return;
    }
    fragments[line_text_start..].sort_unstable_by(|left, right| {
        left.box_id
            .index()
            .cmp(&right.box_id.index())
            .then_with(|| left.rtl.cmp(&right.rtl))
            .then_with(|| {
                left.source_byte_range
                    .start
                    .cmp(&right.source_byte_range.start)
            })
            .then_with(|| left.source_byte_range.end.cmp(&right.source_byte_range.end))
            .then_with(|| {
                left.source_utf16_range
                    .start
                    .cmp(&right.source_utf16_range.start)
            })
            .then_with(|| {
                left.source_utf16_range
                    .end
                    .cmp(&right.source_utf16_range.end)
            })
    });
    let mut write = line_text_start;
    for read in (line_text_start + 1)..fragments.len() {
        let next = fragments[read].clone();
        if try_merge_text_fragment(
            &mut fragments[write],
            next.box_id,
            &next.source_byte_range,
            &next.source_utf16_range,
            next.rtl,
            next.rect,
        ) {
            continue;
        }
        write += 1;
        if write != read {
            fragments.swap(write, read);
        }
    }
    fragments.truncate(write + 1);
}

#[derive(Clone, Copy, Debug, Default)]
struct TextPaintOutsets {
    top: f32,
    right: f32,
    bottom: f32,
    left: f32,
}

impl TextPaintOutsets {
    fn outset(self, rect: PaintRect, guard: f32) -> PaintRect {
        let top = self.top.max(0.0) + guard;
        let right = self.right.max(0.0) + guard;
        let bottom = self.bottom.max(0.0) + guard;
        let left = self.left.max(0.0) + guard;
        PaintRect::new(
            rect.x - left,
            rect.y - top,
            (rect.width + left + right).max(0.0),
            (rect.height + top + bottom).max(0.0),
        )
    }
}

fn text_style_paint_outsets(style: &parley::layout::Style<TextBrush>) -> Option<TextPaintOutsets> {
    let mut outsets = TextPaintOutsets::default();
    for shadow in style
        .brush
        .shadows
        .iter()
        .filter(|shadow| shadow.color.alpha > 0.0)
    {
        if !shadow.offset.x.is_finite()
            || !shadow.offset.y.is_finite()
            || !shadow.blur_radius.is_finite()
        {
            return None;
        }
        let blur = shadow.blur_radius.max(0.0) * 4.0 + 1.0;
        outsets.left = outsets.left.max(blur - shadow.offset.x);
        outsets.right = outsets.right.max(blur + shadow.offset.x);
        outsets.top = outsets.top.max(blur - shadow.offset.y);
        outsets.bottom = outsets.bottom.max(blur + shadow.offset.y);
    }

    let decoration = style.brush.decoration;
    if decoration.underline || decoration.overline || decoration.line_through {
        // Normal decoration ink remains inside the guarded typographic box.
        // Authored underline offsets can move it arbitrarily far away.
        let displaced = decoration.underline_offset.unwrap_or_default().abs()
            + decoration.thickness.unwrap_or(1.0).max(0.0) * 3.0
            + 1.0;
        outsets.top = outsets.top.max(displaced);
        outsets.bottom = outsets.bottom.max(displaced);
    }
    Some(outsets)
}

/// Breaks a shared IFC text stream while preserving CSS `break-spaces`
/// trailing-space semantics that Parley 0.10 does not model directly.
pub(crate) fn break_inline_lines(
    context: &InlineFormattingContext,
    layout: &mut Layout<TextBrush>,
    max_advance: Option<f32>,
) {
    layout.break_all_lines(max_advance);
    let Some(width) = max_advance.filter(|width| width.is_finite() && *width > 0.0) else {
        return;
    };
    if !context
        .text_units
        .iter()
        .any(|unit| unit.break_spaces_opportunity)
    {
        return;
    }

    // Parley hangs an overflowing U+0020 on the preceding line. That is
    // correct for normal whitespace but not for `break-spaces`, where every
    // preserved space occupies line width. Identify only the lines where the
    // initial break actually overflowed through trailing whitespace.
    let tolerance = width.abs().max(1.0) * f32::EPSILON * 8.0;
    let adjust_lines = layout
        .lines()
        .map(|line| {
            let metrics = line.metrics();
            let line_range = line.text_range();
            metrics.trailing_whitespace > 0.0
                && metrics.advance > width + tolerance
                && overlapping_output_ranges(&context.text_units, &line_range)
                    .iter()
                    .any(|unit| unit.break_spaces_opportunity)
        })
        .collect::<Vec<_>>();
    if !adjust_lines.iter().any(|adjust| *adjust) {
        return;
    }

    // Moving the affected line width one representable step inward makes the
    // last fitting preserved space use Parley's normal overflowing-space
    // commit. Restore the real CSS width on every committed line so alignment
    // and fragments still observe the containing block, not the breaker shim.
    let adjusted_width = (width - tolerance).max(0.0);
    let mut breaker = layout.break_lines();
    breaker.state_mut().set_layout_max_advance(width);
    let mut line_index = 0;
    let mut use_normal_breaking = false;
    while !breaker.is_done() {
        let line_width = if adjust_lines.get(line_index).copied().unwrap_or(false) {
            adjusted_width
        } else {
            width
        };
        breaker.state_mut().set_line_max_advance(line_width);
        match breaker.break_next() {
            Some(parley::YieldData::LineBreak(_)) => {
                breaker.set_prior_line_width(width);
                line_index += 1;
            }
            Some(
                parley::YieldData::MaxHeightExceeded(_) | parley::YieldData::InlineBoxBreak(_),
            ) => {
                // Neither condition is produced by Moli's rectangular
                // IFC input. Fall back to the already supported normal
                // breaker instead of looping or publishing a partial layout.
                use_normal_breaking = true;
                break;
            }
            None => break,
        }
    }
    breaker.finish();
    if use_normal_breaking {
        layout.break_all_lines(Some(width));
    }
}

/// Builds the pass-local vertical placement sidecar that Parley 0.10 does not
/// provide for CSS `vertical-align`. The sidecar leaves Parley's shaped data
/// immutable and applies the same offsets to glyph projection, atomic boxes,
/// out-of-flow static positions, and fragment geometry.
pub(crate) fn measure_inline_lines(
    context: &InlineFormattingContext,
    layout: &Layout<TextBrush>,
    atomic_baseline_ascents: &[Option<f32>],
    structural_edge_contributions: &[bool],
) -> InlineLineMetrics {
    resolve_inline_lines(
        context,
        layout,
        atomic_baseline_ascents,
        structural_edge_contributions,
        None,
    )
}

pub(crate) fn build_inline_line_placements(
    context: &InlineFormattingContext,
    layout: &Layout<TextBrush>,
    atomic_baseline_ascents: &[Option<f32>],
    structural_edge_contributions: &[bool],
) -> (Vec<InlineLinePlacement>, InlineLineMetrics) {
    let mut placements = Vec::with_capacity(layout.lines().len());
    let metrics = resolve_inline_lines(
        context,
        layout,
        atomic_baseline_ascents,
        structural_edge_contributions,
        Some(&mut placements),
    );
    (placements, metrics)
}

fn resolve_inline_lines(
    context: &InlineFormattingContext,
    layout: &Layout<TextBrush>,
    atomic_baseline_ascents: &[Option<f32>],
    structural_edge_contributions: &[bool],
    mut placements: Option<&mut Vec<InlineLinePlacement>>,
) -> InlineLineMetrics {
    let mut result = InlineLineMetrics::default();
    let mut preceding_adjustment = 0.0;
    let mut unadjusted_line_top = 0.0;

    for (line_index, line) in layout.lines().enumerate() {
        let metrics = line.metrics();
        let raw_top = unadjusted_line_top;
        let raw_bottom = raw_top + metrics.line_height.max(0.0);
        let mut geometries = line
            .items()
            .map(|item| match item {
                PositionedLayoutItem::GlyphRun(glyph_run) => {
                    let run = glyph_run.run();
                    let run_metrics = run.metrics();
                    let paint = glyph_run.style().brush.paint;
                    let style_index = glyph_run.glyphs().next().map(|glyph| glyph.style_index());
                    let structural_parent =
                        style_index.map_or(context.root_style, |index| context.style_parent(index));
                    let primary_strut = style_index
                        .and_then(|index| context.font_metrics.get(index).copied().flatten())
                        .map(|metrics| inline_strut_metrics(metrics, true));
                    let bounds = glyph_line_bounds(
                        primary_strut,
                        run_metrics,
                        context.box_includes_used_font_metrics(structural_parent),
                    );
                    InlineItemVerticalGeometry {
                        bounds,
                        initial_top: glyph_run.baseline() + bounds.top,
                        structural_parent,
                        edge_box: None,
                        vertical_align: InlineVerticalAlign::default(),
                        // Parley may expose an empty root-style run next to
                        // float/out-of-flow placeholders. It carries the font
                        // style but no glyph geometry and is not in-flow line
                        // content by itself.
                        contributes_to_line: paint && style_index.is_some(),
                        creates_line: paint && style_index.is_some(),
                        glyph_key: if paint {
                            style_index.map(|index| (run.index(), index))
                        } else {
                            None
                        },
                        anchor: LineVerticalAnchor::Root,
                        relative_offset: 0.0,
                    }
                }
                PositionedLayoutItem::InlineBox(positioned) => {
                    let object = context.object(positioned.id);
                    let object_index = usize::try_from(positioned.id).ok();
                    let internal_baseline_ascent = object
                        .filter(|object| object.role == InlineObjectRole::Atomic)
                        .and(object_index)
                        .and_then(|index| atomic_baseline_ascents.get(index).copied().flatten());
                    let is_atomic =
                        object.is_some_and(|object| object.role == InlineObjectRole::Atomic);
                    let baseline_ascent = internal_baseline_ascent
                        .or_else(|| is_atomic.then_some(positioned.height))
                        .unwrap_or_default();
                    InlineItemVerticalGeometry {
                        bounds: if is_atomic {
                            InlineVerticalBounds {
                                top: -baseline_ascent,
                                bottom: positioned.height - baseline_ascent,
                            }
                        } else {
                            InlineVerticalBounds::ZERO
                        },
                        initial_top: positioned.y,
                        structural_parent: object
                            .and_then(|object| object.ancestors.last().copied())
                            .unwrap_or(context.root_style),
                        edge_box: object.and_then(|object| {
                            matches!(
                                object.role,
                                InlineObjectRole::StartEdge | InlineObjectRole::EndEdge
                            )
                            .then_some(object.box_id)
                        }),
                        vertical_align: if is_atomic {
                            object
                                .map(|object| object.vertical_align)
                                .unwrap_or_default()
                        } else {
                            InlineVerticalAlign::default()
                        },
                        contributes_to_line: is_atomic,
                        creates_line: object.is_some_and(|object| match object.role {
                            InlineObjectRole::Atomic => true,
                            InlineObjectRole::StartEdge | InlineObjectRole::EndEdge => object_index
                                .and_then(|index| structural_edge_contributions.get(index))
                                .copied()
                                .unwrap_or(false),
                            InlineObjectRole::Float | InlineObjectRole::OutOfFlow => false,
                        }),
                        glyph_key: None,
                        anchor: LineVerticalAnchor::Root,
                        relative_offset: 0.0,
                    }
                }
            })
            .collect::<Vec<_>>();
        let phantom = css_line_is_phantom(
            line.break_reason(),
            geometries.iter().any(|geometry| geometry.creates_line),
        );
        let mut states = build_line_inline_box_states(context, line.text_range(), &geometries);
        let mut state_indices = BTreeMap::new();
        for (index, state) in states.iter().enumerate() {
            state_indices.insert(state.box_id.index(), index);
        }
        for state in &mut states {
            state.parent = state_indices.get(&state.parent_box.index()).copied();
            state.anchor = state
                .parent
                .map_or(LineVerticalAnchor::Root, LineVerticalAnchor::State);
        }
        for geometry in &mut geometries {
            geometry.anchor = geometry.edge_box.map_or_else(
                || {
                    state_indices
                        .get(&geometry.structural_parent.index())
                        .copied()
                        .map_or(LineVerticalAnchor::Root, LineVerticalAnchor::State)
                },
                |box_id| {
                    state_indices
                        .get(&box_id.index())
                        .copied()
                        .map_or(LineVerticalAnchor::Root, LineVerticalAnchor::State)
                },
            );
        }

        let fallback_root_bounds = InlineVerticalBounds {
            top: -metrics.ascent - metrics.leading * 0.5,
            bottom: metrics.descent + metrics.leading * 0.5,
        };
        let mut root_bounds = (!phantom).then(|| {
            context
                .parent_strut
                .map_or(fallback_root_bounds, InlineVerticalBounds::from_strut)
        });
        for state in &mut states {
            state.metrics = (!phantom)
                .then_some(state.strut)
                .flatten()
                .map(InlineVerticalBounds::from_strut);
        }

        // One pending list per structural target plus one for the root line
        // box. Top/bottom descendants are resolved only after the target's
        // other aligned descendants have established its subtree metrics.
        let root_pending_index = states.len();
        let mut pending = vec![Vec::<PendingLineAlignment>::new(); states.len() + 1];

        for (item_index, geometry) in geometries.iter_mut().enumerate() {
            if !geometry.contributes_to_line {
                continue;
            }
            let parent = match geometry.anchor {
                LineVerticalAnchor::State(index) => Some(index),
                LineVerticalAnchor::Root => None,
            };
            if matches!(
                geometry.vertical_align.kind,
                LayoutInlineAlignment::Top | LayoutInlineAlignment::Bottom
            ) {
                let target =
                    nearest_top_or_bottom_target(&states, parent).unwrap_or(root_pending_index);
                pending[target].push(PendingLineAlignment {
                    member: PendingLineMember::Item(item_index),
                    bounds: geometry.bounds,
                    vertical_align: geometry.vertical_align,
                });
                continue;
            }
            let offset = non_edge_vertical_offset(
                geometry.vertical_align,
                alignment_reference(context, &states, parent),
                geometry.bounds,
            );
            geometry.relative_offset = offset;
            include_in_parent(
                geometry.bounds.shifted(offset),
                parent,
                &mut states,
                &mut root_bounds,
            );
        }

        let mut state_order = (0..states.len()).collect::<Vec<_>>();
        state_order.sort_by_key(|index| std::cmp::Reverse(states[*index].depth));
        for state_index in state_order.iter().copied() {
            let target_pending = std::mem::take(&mut pending[state_index]);
            let mut target_metrics = states[state_index].metrics.take();
            resolve_pending_alignments(
                target_pending,
                LineVerticalAnchor::State(state_index),
                &mut target_metrics,
                &mut states,
                &mut geometries,
            );
            states[state_index].metrics = target_metrics;

            let Some(state_bounds) = states[state_index].metrics else {
                continue;
            };
            let parent = states[state_index].parent;
            let vertical_align = states[state_index].vertical_align;
            if matches!(
                vertical_align.kind,
                LayoutInlineAlignment::Top | LayoutInlineAlignment::Bottom
            ) {
                let target =
                    nearest_top_or_bottom_target(&states, parent).unwrap_or(root_pending_index);
                pending[target].push(PendingLineAlignment {
                    member: PendingLineMember::State(state_index),
                    bounds: state_bounds,
                    vertical_align,
                });
                continue;
            }
            let offset = non_edge_vertical_offset(
                vertical_align,
                alignment_reference(context, &states, parent),
                state_bounds,
            );
            states[state_index].relative_offset = offset;
            include_in_parent(
                state_bounds.shifted(offset),
                parent,
                &mut states,
                &mut root_bounds,
            );
        }

        resolve_pending_alignments(
            std::mem::take(&mut pending[root_pending_index]),
            LineVerticalAnchor::Root,
            &mut root_bounds,
            &mut states,
            &mut geometries,
        );

        let bounds = if phantom {
            InlineVerticalBounds::ZERO
        } else {
            root_bounds.unwrap_or(fallback_root_bounds)
        };
        let line_height = bounds.height();
        let root_baseline = raw_top + preceding_adjustment - bounds.top;

        if !phantom {
            result.has_non_phantom_line = true;
            result.first_baseline.get_or_insert(root_baseline);
            result.last_baseline = Some(root_baseline);
        }

        // Intrinsic and flex/grid probes need only the resolved line height
        // and baselines. The following state walk and vectors exist solely to
        // place final glyphs, atomic objects, and structural fragments.
        if let Some(placements) = placements.as_mut() {
            let mut ascending_states = (0..states.len()).collect::<Vec<_>>();
            ascending_states.sort_by_key(|index| states[*index].depth);
            for state_index in ascending_states {
                states[state_index].global_offset = states[state_index].relative_offset
                    + anchor_global_offset(states[state_index].anchor, &states);
            }
            let item_offsets = geometries
                .iter()
                .map(|geometry| {
                    let desired_top = root_baseline
                        + anchor_global_offset(geometry.anchor, &states)
                        + geometry.relative_offset
                        + geometry.bounds.top;
                    desired_top - geometry.initial_top
                })
                .collect::<Vec<_>>();
            let glyph_offsets = geometries
                .iter()
                .zip(&item_offsets)
                .filter_map(|(geometry, offset)| {
                    let (run_index, style_index) = geometry.glyph_key?;
                    Some(InlineGlyphOffset {
                        run_index,
                        style_index,
                        offset: *offset,
                    })
                })
                .collect();
            let box_block_placements = states
                .iter()
                .filter_map(|state| {
                    let strut = state.strut?;
                    let baseline = root_baseline + state.global_offset;
                    Some(InlineBoxBlockPlacement {
                        box_id: state.box_id,
                        top: baseline - strut.text_ascent,
                        height: (strut.text_ascent + strut.text_descent).max(0.0),
                    })
                })
                .collect();
            placements.push(InlineLinePlacement {
                line_index,
                rect: PaintRect::new(
                    metrics.inline_min_coord + metrics.offset,
                    raw_top + preceding_adjustment,
                    metrics.advance,
                    line_height,
                ),
                baseline: root_baseline,
                phantom,
                content_offset: root_baseline - metrics.baseline,
                item_offsets,
                glyph_offsets,
                box_block_placements,
            });
        }
        preceding_adjustment += line_height - (raw_bottom - raw_top);
        unadjusted_line_top += metrics.line_height.max(0.0);
    }

    result.line_expansion = preceding_adjustment;
    result
}

#[derive(Clone, Copy, Debug)]
struct InlineItemVerticalGeometry {
    /// Line-height bounds relative to this item's own alignment baseline.
    bounds: InlineVerticalBounds,
    /// Parley's original block-start coordinate for converting the resolved
    /// baseline back into an item delta.
    initial_top: f32,
    structural_parent: LayoutBoxId,
    /// Structural edges track their own box baseline rather than their parent.
    edge_box: Option<LayoutBoxId>,
    vertical_align: InlineVerticalAlign,
    /// Whether this item supplies block-axis geometry to the line.
    contributes_to_line: bool,
    /// Whether this item prevents the line from being a CSS phantom line box.
    /// Structural inline edges with non-zero inline-axis decorations create a
    /// line without themselves affecting its block-axis height.
    creates_line: bool,
    glyph_key: Option<(usize, usize)>,
    anchor: LineVerticalAnchor,
    relative_offset: f32,
}

#[derive(Clone, Copy, Debug)]
struct LineInlineBoxState {
    box_id: LayoutBoxId,
    parent_box: LayoutBoxId,
    parent: Option<usize>,
    depth: usize,
    vertical_align: InlineVerticalAlign,
    strut: Option<InlineStrutMetrics>,
    metrics: Option<InlineVerticalBounds>,
    anchor: LineVerticalAnchor,
    relative_offset: f32,
    global_offset: f32,
}

#[derive(Clone, Copy, Debug)]
enum LineVerticalAnchor {
    Root,
    State(usize),
}

#[derive(Clone, Copy, Debug)]
enum PendingLineMember {
    State(usize),
    Item(usize),
}

#[derive(Clone, Copy, Debug)]
struct PendingLineAlignment {
    member: PendingLineMember,
    bounds: InlineVerticalBounds,
    vertical_align: InlineVerticalAlign,
}

#[derive(Clone, Copy, Debug)]
struct InlineVerticalBounds {
    top: f32,
    bottom: f32,
}

impl InlineVerticalBounds {
    const ZERO: Self = Self {
        top: 0.0,
        bottom: 0.0,
    };

    fn from_strut(strut: InlineStrutMetrics) -> Self {
        Self {
            top: -strut.line_ascent,
            bottom: strut.line_descent,
        }
    }

    fn shifted(self, offset: f32) -> Self {
        Self {
            top: self.top + offset,
            bottom: self.bottom + offset,
        }
    }

    fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    fn include(&mut self, other: Self) {
        self.top = self.top.min(other.top);
        self.bottom = self.bottom.max(other.bottom);
    }
}

fn glyph_line_bounds(
    primary_strut: Option<InlineStrutMetrics>,
    used_font: &parley::layout::RunMetrics,
    include_used_font_metrics: bool,
) -> InlineVerticalBounds {
    let used_strut = inline_strut_metrics(
        InlineFontMetrics {
            ascent: used_font.ascent,
            descent: used_font.descent,
            line_height: used_font.line_height,
            x_height: used_font.x_height.unwrap_or(used_font.ascent * 0.56),
        },
        true,
    );
    let used_bounds = InlineVerticalBounds::from_strut(used_strut);
    let mut bounds = primary_strut.map_or(used_bounds, InlineVerticalBounds::from_strut);
    if include_used_font_metrics {
        bounds.include(used_bounds);
    }
    bounds
}

fn build_line_inline_box_states(
    context: &InlineFormattingContext,
    line_range: Range<usize>,
    geometries: &[InlineItemVerticalGeometry],
) -> Vec<LineInlineBoxState> {
    if context.structural_boxes.is_empty() {
        return Vec::new();
    }
    let mut present = std::collections::BTreeSet::new();
    for unit in overlapping_output_ranges(&context.text_units, &line_range) {
        for ancestor in &unit.ancestors {
            mark_structural_path(context, *ancestor, &mut present);
        }
    }
    for geometry in geometries {
        mark_structural_path(context, geometry.structural_parent, &mut present);
        if let Some(box_id) = geometry.edge_box {
            mark_structural_path(context, box_id, &mut present);
        }
    }

    context
        .structural_boxes
        .iter()
        .filter(|state| present.contains(&state.box_id.index()))
        .map(|state| LineInlineBoxState {
            box_id: state.box_id,
            parent_box: state.parent,
            parent: None,
            depth: structural_box_depth(context, state.box_id),
            vertical_align: state.vertical_align,
            strut: state.strut,
            metrics: None,
            anchor: LineVerticalAnchor::Root,
            relative_offset: 0.0,
            global_offset: 0.0,
        })
        .collect()
}

fn mark_structural_path(
    context: &InlineFormattingContext,
    mut box_id: LayoutBoxId,
    present: &mut std::collections::BTreeSet<usize>,
) {
    while box_id != context.root_style {
        let Some(state) = context.structural_box(box_id) else {
            break;
        };
        present.insert(box_id.index());
        box_id = state.parent;
    }
}

fn structural_box_depth(context: &InlineFormattingContext, mut box_id: LayoutBoxId) -> usize {
    let mut depth = 0;
    while box_id != context.root_style {
        let Some(state) = context.structural_box(box_id) else {
            break;
        };
        depth += 1;
        box_id = state.parent;
    }
    depth
}

fn alignment_reference(
    context: &InlineFormattingContext,
    states: &[LineInlineBoxState],
    parent: Option<usize>,
) -> Option<InlineStrutMetrics> {
    parent
        .and_then(|index| states.get(index).and_then(|state| state.strut))
        .or_else(|| parent.is_none().then_some(context.parent_strut).flatten())
}

fn include_in_parent(
    bounds: InlineVerticalBounds,
    parent: Option<usize>,
    states: &mut [LineInlineBoxState],
    root_bounds: &mut Option<InlineVerticalBounds>,
) {
    let target = parent
        .and_then(|index| states.get_mut(index).map(|state| &mut state.metrics))
        .unwrap_or(root_bounds);
    match target {
        Some(metrics) => metrics.include(bounds),
        None => *target = Some(bounds),
    }
}

fn nearest_top_or_bottom_target(
    states: &[LineInlineBoxState],
    mut parent: Option<usize>,
) -> Option<usize> {
    while let Some(index) = parent {
        let state = &states[index];
        if matches!(
            state.vertical_align.kind,
            LayoutInlineAlignment::Top | LayoutInlineAlignment::Bottom
        ) {
            return Some(index);
        }
        parent = state.parent;
    }
    None
}

fn resolve_pending_alignments(
    pending: Vec<PendingLineAlignment>,
    target_anchor: LineVerticalAnchor,
    target_metrics: &mut Option<InlineVerticalBounds>,
    states: &mut [LineInlineBoxState],
    geometries: &mut [InlineItemVerticalGeometry],
) {
    if pending.is_empty() {
        return;
    }
    let aligned = target_metrics.unwrap_or(InlineVerticalBounds::ZERO);
    let mut maximum = aligned;
    for child in &pending {
        let height = child.bounds.height();
        if height <= maximum.height() {
            continue;
        }
        maximum = match child.vertical_align.kind {
            LayoutInlineAlignment::Top => InlineVerticalBounds {
                top: aligned.top,
                bottom: aligned.top + height,
            },
            LayoutInlineAlignment::Bottom => InlineVerticalBounds {
                top: aligned.bottom - height,
                bottom: aligned.bottom,
            },
            _ => maximum,
        };
    }
    for child in pending {
        let offset = match child.vertical_align.kind {
            LayoutInlineAlignment::Top => maximum.top - child.bounds.top,
            LayoutInlineAlignment::Bottom => maximum.bottom - child.bounds.bottom,
            _ => 0.0,
        } - child.vertical_align.baseline_shift;
        match child.member {
            PendingLineMember::State(index) => {
                states[index].anchor = target_anchor;
                states[index].relative_offset = offset;
            }
            PendingLineMember::Item(index) => {
                geometries[index].anchor = target_anchor;
                geometries[index].relative_offset = offset;
            }
        }
        let shifted = child.bounds.shifted(offset);
        match target_metrics {
            Some(metrics) => metrics.include(shifted),
            None => *target_metrics = Some(shifted),
        }
    }
}

fn anchor_global_offset(anchor: LineVerticalAnchor, states: &[LineInlineBoxState]) -> f32 {
    match anchor {
        LineVerticalAnchor::Root => 0.0,
        LineVerticalAnchor::State(index) => {
            states.get(index).map_or(0.0, |state| state.global_offset)
        }
    }
}

/// CSS line boxes ending in a preserved newline exist even when they contain
/// no paintable item. Parley's explicit break reason covers both preserved
/// segment breaks and the normalized `<br>` control.
fn css_line_is_phantom(break_reason: BreakReason, has_in_flow_content: bool) -> bool {
    !has_in_flow_content && break_reason != BreakReason::Explicit
}

fn non_edge_vertical_offset(
    vertical_align: InlineVerticalAlign,
    parent: Option<InlineStrutMetrics>,
    item: InlineVerticalBounds,
) -> f32 {
    let baseline_shift = -vertical_align.baseline_shift;
    let (parent_text_top, parent_text_bottom, parent_x_height) = parent
        .map_or((0.0, 0.0, 0.0), |strut| {
            (-strut.text_ascent, strut.text_descent, strut.x_height)
        });
    let alignment_shift = match vertical_align.kind {
        LayoutInlineAlignment::Baseline => 0.0,
        LayoutInlineAlignment::TextTop => parent_text_top - item.top,
        LayoutInlineAlignment::Middle => -parent_x_height * 0.5 - (item.top + item.bottom) * 0.5,
        LayoutInlineAlignment::TextBottom => parent_text_bottom - item.bottom,
        LayoutInlineAlignment::Top | LayoutInlineAlignment::Bottom => 0.0,
    };
    alignment_shift + baseline_shift
}

#[derive(Clone, Copy, Debug, Default)]
struct FragmentAccumulator {
    min_x: Option<f32>,
    min_y: Option<f32>,
    max_x: Option<f32>,
    max_y: Option<f32>,
    has_start_edge: bool,
    has_end_edge: bool,
}

impl FragmentAccumulator {
    fn include_inline_axis(&mut self, x: f32, width: f32) {
        self.min_x = Some(self.min_x.map_or(x, |value| value.min(x)));
        self.max_x = Some(self.max_x.map_or(x + width, |value| value.max(x + width)));
    }

    fn include_block_axis(&mut self, y: f32, height: f32) {
        self.min_y = Some(self.min_y.map_or(y, |value| value.min(y)));
        self.max_y = Some(self.max_y.map_or(y + height, |value| value.max(y + height)));
    }

    fn rect(self, fallback_block_rect: PaintRect) -> Option<PaintRect> {
        let min_x = self.min_x?;
        let min_y = self.min_y.unwrap_or(fallback_block_rect.y);
        let max_y = self
            .max_y
            .unwrap_or(fallback_block_rect.y + fallback_block_rect.height);
        Some(PaintRect::new(
            min_x,
            min_y,
            (self.max_x? - min_x).max(0.0),
            (max_y - min_y).max(0.0),
        ))
    }
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

trait HasInlineOutputRange {
    fn output_range(&self) -> &Range<usize>;
}

impl HasInlineOutputRange for InlineTextUnit {
    fn output_range(&self) -> &Range<usize> {
        &self.output_range
    }
}

impl HasInlineOutputRange for InlineSourceMapEntry {
    fn output_range(&self) -> &Range<usize> {
        &self.output_range
    }
}

/// Returns the contiguous slice intersecting `target` from an output-ordered
/// inline map. Normalization produces non-overlapping ranges, except that a
/// single output range can have multiple source origins (for example CRLF
/// merged across text nodes). Visual glyph clusters are not ordered under
/// bidi, so two binary searches are used instead of a stateful cursor.
fn overlapping_output_ranges<'a, T>(items: &'a [T], target: &Range<usize>) -> &'a [T]
where
    T: HasInlineOutputRange,
{
    if target.is_empty() {
        return &items[..0];
    }
    let start = items.partition_point(|item| item.output_range().end <= target.start);
    let end = start + items[start..].partition_point(|item| item.output_range().start < target.end);
    &items[start..end]
}

fn output_ranges_are_monotonic<T>(items: &[T]) -> bool
where
    T: HasInlineOutputRange,
{
    items.windows(2).all(|pair| {
        pair[0].output_range().start <= pair[1].output_range().start
            && pair[0].output_range().end <= pair[1].output_range().end
    })
}

struct CachedInlineStyle {
    /// Unresolved Parley style, kept only when per-character `unicode-range`
    /// resolution is required.
    unresolved_base: Option<TextStyle<'static, 'static, TextBrush>>,
    /// Font-family-resolved Parley style for `character = None`.
    resolved_default: TextStyle<'static, 'static, TextBrush>,
    default_metrics: Option<InlineFontMetrics>,
    default_strut: Option<InlineStrutMetrics>,
}

fn resolve_inline_style_entry<N>(
    world: &LayoutWorld<N>,
    parley: &mut crate::text::ParleyDocumentServices,
    style_cache: &mut HashMap<usize, CachedInlineStyle>,
    box_id: LayoutBoxId,
    quantize: bool,
) -> CachedInlineStyle
where
    N: Copy + Debug + Eq + Hash,
{
    let layout_style = &world.boxes[box_id.index()].style;
    if let Some(computed) = layout_style.stylo_computed_values() {
        let key = (&**computed) as *const _ as usize;
        if let Some(cached) = style_cache.get(&key) {
            return CachedInlineStyle {
                unresolved_base: cached.unresolved_base.clone(),
                resolved_default: cached.resolved_default.clone(),
                default_metrics: cached.default_metrics,
                default_strut: cached.default_strut,
            };
        }
        let entry = build_cached_inline_style(layout_style, parley, quantize);
        style_cache.insert(
            key,
            CachedInlineStyle {
                unresolved_base: entry.unresolved_base.clone(),
                resolved_default: entry.resolved_default.clone(),
                default_metrics: entry.default_metrics,
                default_strut: entry.default_strut,
            },
        );
        return entry;
    }
    build_cached_inline_style(layout_style, parley, quantize)
}

fn build_cached_inline_style(
    layout_style: &crate::ResolvedLayoutStyle,
    parley: &mut crate::text::ParleyDocumentServices,
    quantize: bool,
) -> CachedInlineStyle {
    let base_style = layout_style.parley_text_style();
    let requires_character_resolution = parley.requires_character_font_resolution(&base_style);
    let (unresolved_base, mut resolved_default) = if requires_character_resolution {
        (Some(base_style.clone()), base_style)
    } else {
        (None, base_style)
    };
    parley.resolve_font_families(&mut resolved_default, None);
    let default_metrics = parley.inline_font_metrics(&resolved_default, None);
    let default_strut = default_metrics.map(|metrics| inline_strut_metrics(metrics, quantize));
    CachedInlineStyle {
        unresolved_base,
        resolved_default,
        default_metrics,
        default_strut,
    }
}

pub(crate) fn prepare_inline_contexts<N>(
    world: &mut LayoutWorld<N>,
    services: &mut DocumentLayoutServices,
) where
    N: Copy + Debug + Eq + Hash,
{
    for layout_box in &mut world.boxes {
        layout_box.inline_layout = None;
        layout_box.inline_context_owner = None;
        layout_box.inline_flattened = false;
        layout_box.inline_static_position = None;
    }

    let owners = (0..world.boxes.len())
        .map(LayoutBoxId::from_index)
        .filter(|id| world.boxes[id.index()].inline_formatting_context)
        .collect::<Vec<_>>();
    let mut initialized = false;
    let mut style_cache = HashMap::<usize, CachedInlineStyle>::new();
    for owner in owners {
        // A normal inline descendant is already flattened into the ancestor's
        // Parley tree. Atomic inline boxes still establish their own inner IFC.
        if world.boxes[owner.index()].inline_flattened {
            continue;
        }
        let input = collect_inline_input(world, owner);
        if input.units.is_empty() && input.objects.is_empty() {
            continue;
        }
        let parley = services.parley_mut();
        let context = input.build(world, parley, &mut style_cache);
        world.boxes[owner.index()].inline_layout = Some(context);
        initialized = true;
    }
    if initialized {
        services.text_layout_passes = services.text_layout_passes.saturating_add(1);
    }
}

struct InlineBuildInput {
    text: String,
    units: Vec<InlineTextUnit>,
    objects: Vec<(usize, InlineObject, InlineBoxKind)>,
    source_map: Vec<InlineSourceMapEntry>,
    root_style: LayoutBoxId,
}

fn intern_resolved_inline_style(
    styles: &mut Vec<TextStyle<'static, 'static, TextBrush>>,
    style_parents: &mut Vec<LayoutBoxId>,
    style_samples: &mut Vec<Option<char>>,
    style_default_metrics: &mut Vec<Option<InlineFontMetrics>>,
    style: TextStyle<'static, 'static, TextBrush>,
    structural_parent: LayoutBoxId,
    sample: Option<char>,
    default_metrics: Option<InlineFontMetrics>,
) -> usize {
    let style_slot = styles
        .iter()
        .enumerate()
        .position(|(index, candidate)| {
            *candidate == style && style_parents[index] == structural_parent
        })
        .unwrap_or_else(|| {
            let index = styles.len();
            styles.push(style);
            style_parents.push(structural_parent);
            style_samples.push(None);
            style_default_metrics.push(default_metrics);
            index
        });
    if style_samples[style_slot].is_none() {
        style_samples[style_slot] = sample;
    }
    if style_default_metrics[style_slot].is_none() {
        style_default_metrics[style_slot] = default_metrics;
    }
    style_slot
}

fn append_resolved_inline_run(
    runs: &mut Vec<(Range<usize>, usize)>,
    range: Range<usize>,
    style_slot: usize,
) {
    match runs.last_mut() {
        Some((previous_range, previous_slot))
            if *previous_slot == style_slot && previous_range.end == range.start =>
        {
            previous_range.end = range.end;
        }
        _ => runs.push((range, style_slot)),
    }
}

impl InlineBuildInput {
    fn build<N>(
        mut self,
        world: &LayoutWorld<N>,
        parley: &mut crate::text::ParleyDocumentServices,
        style_cache: &mut HashMap<usize, CachedInlineStyle>,
    ) -> InlineFormattingContext
    where
        N: Copy + Debug + Eq + Hash,
    {
        let selection = project_inline_selection(world, &self.source_map);
        let quantize = true;
        let root_cached =
            resolve_inline_style_entry(world, parley, style_cache, self.root_style, quantize);
        let root_text_style = root_cached.resolved_default;
        let parent_strut = root_cached.default_strut;
        let mut styles = Vec::new();
        let mut style_parents = Vec::new();
        let mut style_samples = Vec::new();
        let mut style_default_metrics = Vec::new();
        let mut resolved_runs = Vec::<(Range<usize>, usize)>::new();
        for unit in &self.units {
            let cached =
                resolve_inline_style_entry(world, parley, style_cache, unit.style_box, quantize);
            // `vertical-align` belongs to the structural inline box, not to
            // each descendant glyph. Keep glyphs baseline-aligned within their
            // direct box state; closing that state moves the complete subtree.
            let structural_parent = unit.ancestors.last().copied().unwrap_or(self.root_style);
            let Some(mut base_style) = cached.unresolved_base else {
                let mut resolved_style = cached.resolved_default;
                resolved_style.brush.paint = !unit.control;
                let sample = (!unit.control)
                    .then(|| self.text[unit.output_range.clone()].chars().next())
                    .flatten();
                let style_slot = intern_resolved_inline_style(
                    &mut styles,
                    &mut style_parents,
                    &mut style_samples,
                    &mut style_default_metrics,
                    resolved_style,
                    structural_parent,
                    sample,
                    cached.default_metrics,
                );
                append_resolved_inline_run(
                    &mut resolved_runs,
                    unit.output_range.clone(),
                    style_slot,
                );
                continue;
            };
            base_style.brush.paint = !unit.control;
            for (relative_start, character) in self.text[unit.output_range.clone()].char_indices() {
                let start = unit.output_range.start + relative_start;
                let end = start + character.len_utf8();
                let mut style = base_style.clone();
                parley.resolve_font_families(&mut style, Some(character));
                let style_slot = intern_resolved_inline_style(
                    &mut styles,
                    &mut style_parents,
                    &mut style_samples,
                    &mut style_default_metrics,
                    style,
                    structural_parent,
                    (!unit.control).then_some(character),
                    None,
                );
                append_resolved_inline_run(&mut resolved_runs, start..end, style_slot);
            }
        }
        let mut builder = parley.layout_context.style_run_builder(
            &mut parley.font_context,
            &self.text,
            1.0,
            quantize,
        );
        let style_indices = styles
            .iter()
            .map(|style| builder.push_style(style.clone()))
            .collect::<Vec<_>>();
        if resolved_runs.is_empty() {
            let style_index = builder.push_style(root_text_style);
            builder.push_style_run(style_index, 0..0);
        } else {
            for (range, style_slot) in &resolved_runs {
                builder.push_style_run(style_indices[*style_slot], range.clone());
            }
        }
        for (object_id, (byte_index, _, kind)) in self.objects.iter().enumerate() {
            builder.push_inline_box(InlineBox {
                id: u64::try_from(object_id).expect("one IFC exceeded the u64 object limit"),
                kind: *kind,
                index: *byte_index,
                width: 0.0,
                height: 0.0,
            });
        }
        let layout = builder.build(&self.text);
        let font_metrics = styles
            .iter()
            .zip(style_samples)
            .zip(style_default_metrics)
            .map(|((style, sample), cached_default)| {
                cached_default.or_else(|| parley.inline_font_metrics(style, sample))
            })
            .collect();
        let mut structural_boxes = Vec::new();
        for (_, object, _) in &self.objects {
            if object.role != InlineObjectRole::StartEdge
                || structural_boxes
                    .iter()
                    .any(|state: &InlineStructuralBox| state.box_id == object.box_id)
            {
                continue;
            }
            let cached =
                resolve_inline_style_entry(world, parley, style_cache, object.box_id, quantize);
            structural_boxes.push(InlineStructuralBox {
                box_id: object.box_id,
                parent: object.ancestors.last().copied().unwrap_or(self.root_style),
                vertical_align: object.vertical_align,
                strut: cached.default_strut,
                include_used_font_metrics: world.boxes[object.box_id.index()]
                    .style
                    .includes_used_font_metrics(),
            });
        }
        let objects = self
            .objects
            .drain(..)
            .map(|(_, object, _)| object)
            .collect();
        InlineFormattingContext {
            root_style: self.root_style,
            measurement_layout: Some(layout),
            laid_out: None,
            content_widths: InlineContentWidthsMemo::default(),
            text_units: self.units,
            source_map: self.source_map,
            selection,
            objects,
            font_metrics,
            parent_strut,
            root_includes_used_font_metrics: world.boxes[self.root_style.index()]
                .style
                .includes_used_font_metrics(),
            style_parents,
            structural_boxes,
            line_placements: Vec::new(),
            fragments: InlineFragments::default(),
        }
    }
}

fn inline_strut_metrics(metrics: InlineFontMetrics, quantize: bool) -> InlineStrutMetrics {
    let (ascent, descent, leading_above, leading_below) = if quantize {
        let ascent = metrics.ascent.round();
        let descent = metrics.descent.round();
        let leading = metrics.line_height - ascent - descent;
        let leading_above = (leading * 0.5).floor();
        let leading_below = leading.round() - leading_above;
        (ascent, descent, leading_above, leading_below)
    } else {
        let half_leading = (metrics.line_height - metrics.ascent - metrics.descent) * 0.5;
        (metrics.ascent, metrics.descent, half_leading, half_leading)
    };
    InlineStrutMetrics {
        line_ascent: ascent + leading_above,
        line_descent: descent + leading_below,
        text_ascent: ascent,
        text_descent: descent,
        x_height: metrics.x_height,
    }
}

fn utf16_offset_to_output_start(entry: &InlineSourceMapEntry, utf16_offset: usize) -> usize {
    if entry.verbatim_stride == 0 {
        return entry.output_range.start;
    }
    let delta = utf16_offset.saturating_sub(entry.source_utf16_range.start);
    let byte_delta = match entry.verbatim_stride {
        1 => delta,
        2 => delta.saturating_mul(2),
        3 => delta.saturating_mul(3),
        4 => (delta / 2).saturating_mul(4),
        _ => unreachable!("invalid verbatim UTF-8 stride"),
    };
    entry
        .output_range
        .start
        .saturating_add(byte_delta)
        .min(entry.output_range.end)
}

fn utf16_offset_to_output_end(entry: &InlineSourceMapEntry, utf16_offset: usize) -> usize {
    if entry.verbatim_stride == 0 {
        return entry.output_range.end;
    }
    let delta = utf16_offset
        .saturating_sub(entry.source_utf16_range.start)
        .min(
            entry
                .source_utf16_range
                .end
                .saturating_sub(entry.source_utf16_range.start),
        );
    let byte_delta = match entry.verbatim_stride {
        1 => delta,
        2 => delta.saturating_mul(2),
        3 => delta.saturating_mul(3),
        4 => delta.div_ceil(2).saturating_mul(4),
        _ => unreachable!("invalid verbatim UTF-8 stride"),
    };
    entry
        .output_range
        .start
        .saturating_add(byte_delta)
        .min(entry.output_range.end)
}

fn project_inline_selection<N>(
    world: &LayoutWorld<N>,
    source_map: &[InlineSourceMapEntry],
) -> Option<InlineSelection>
where
    N: Copy + Debug + Eq + Hash,
{
    let mut selected_start = None::<usize>;
    let mut selected_end = None::<usize>;
    let mut caret = None::<(usize, PaintColor)>;

    for entry in source_map {
        let Some(selection) = world.boxes[entry.box_id.index()].text_selection else {
            continue;
        };
        if selection.is_caret() {
            if caret.is_none() {
                caret = caret_output_offset(source_map, entry.box_id, selection.start)
                    .map(|offset| (offset, world.boxes[entry.box_id.index()].style.text_color()));
            }
            continue;
        }
        let selected = selection.start.min(selection.end)..selection.start.max(selection.end);
        if !ranges_overlap(&entry.source_utf16_range, &selected) {
            continue;
        }
        let overlap_start = selected.start.max(entry.source_utf16_range.start);
        let overlap_end = selected.end.min(entry.source_utf16_range.end);
        let out_start = utf16_offset_to_output_start(entry, overlap_start);
        let out_end = utf16_offset_to_output_end(entry, overlap_end);
        selected_start = Some(selected_start.map_or(out_start, |start| start.min(out_start)));
        selected_end = Some(selected_end.map_or(out_end, |end| end.max(out_end)));
    }

    match (selected_start, selected_end) {
        (Some(start), Some(end)) if start < end => Some(InlineSelection::Range(start..end)),
        _ => caret.map(|(offset, color)| InlineSelection::Caret { offset, color }),
    }
}

fn caret_output_offset(
    source_map: &[InlineSourceMapEntry],
    box_id: LayoutBoxId,
    utf16_offset: usize,
) -> Option<usize> {
    let entries = source_map
        .iter()
        .filter(|entry| entry.box_id == box_id)
        .collect::<Vec<_>>();
    let first = entries.first()?;
    if utf16_offset <= first.source_utf16_range.start {
        return Some(first.output_range.start);
    }
    for entry in &entries {
        if utf16_offset < entry.source_utf16_range.end {
            return Some(utf16_offset_to_output_start(entry, utf16_offset));
        }
        if utf16_offset == entry.source_utf16_range.end {
            return Some(entry.output_range.end);
        }
    }
    entries.last().map(|entry| entry.output_range.end)
}

fn collect_inline_input<N>(world: &mut LayoutWorld<N>, owner: LayoutBoxId) -> InlineBuildInput
where
    N: Copy + Debug + Eq + Hash,
{
    let mut normalizer = InlineNormalizer::new(owner);
    let children = world.boxes[owner.index()].children.clone();
    for child in children {
        collect_box(world, owner, child, &mut Vec::new(), &mut normalizer);
    }
    normalizer.finish()
}

fn collect_box<N>(
    world: &mut LayoutWorld<N>,
    owner: LayoutBoxId,
    id: LayoutBoxId,
    ancestors: &mut Vec<LayoutBoxId>,
    normalizer: &mut InlineNormalizer,
) where
    N: Copy + Debug + Eq + Hash,
{
    let kind = world.boxes[id.index()].kind;
    let display = world.boxes[id.index()].style.display();
    if kind == LayoutBoxKind::PseudoMarker && world.boxes[id.index()].outside_list_marker {
        return;
    }
    world.boxes[id.index()].inline_context_owner = Some(owner);

    if kind == LayoutBoxKind::Text {
        world.boxes[id.index()].inline_flattened = true;
        let text = world.boxes[id.index()].text.clone().unwrap_or_default();
        normalizer.push_text(
            id,
            &text,
            world.boxes[id.index()].style.white_space_collapse(),
            world.boxes[id.index()].style.text_transform(),
            ancestors,
        );
        return;
    }
    if kind == LayoutBoxKind::LineBreak {
        world.boxes[id.index()].inline_flattened = true;
        normalizer.hard_break(id, ancestors);
        return;
    }

    if world.boxes[id.index()].style.is_floated() {
        normalizer.push_object(
            id,
            InlineObjectRole::Float,
            InlineBoxKind::CustomOutOfFlow,
            ancestors,
            world.boxes[id.index()].style.vertical_align(),
        );
        return;
    }

    let out_of_flow = world.boxes[id.index()].style.is_out_of_flow();
    if out_of_flow {
        normalizer.push_object(
            id,
            InlineObjectRole::OutOfFlow,
            InlineBoxKind::OutOfFlow,
            ancestors,
            world.boxes[id.index()].style.vertical_align(),
        );
        return;
    }

    let structural_inline = display.is_inline_flow()
        && !matches!(
            kind,
            LayoutBoxKind::Replaced
                | LayoutBoxKind::FormControl
                | LayoutBoxKind::InlineTableWrapper
        );
    if !structural_inline {
        normalizer.push_object(
            id,
            InlineObjectRole::Atomic,
            InlineBoxKind::InFlow,
            ancestors,
            world.boxes[id.index()].style.vertical_align(),
        );
        return;
    }

    world.boxes[id.index()].inline_flattened = true;
    let vertical_align = world.boxes[id.index()].style.vertical_align();
    normalizer.open_inline(
        id,
        world.boxes[id.index()].style.unicode_bidi(),
        world.boxes[id.index()].style.direction(),
        ancestors,
        vertical_align,
    );
    ancestors.push(id);
    let children = world.boxes[id.index()].children.clone();
    for child in children {
        collect_box(world, owner, child, ancestors, normalizer);
    }
    ancestors.pop();
    normalizer.close_inline(
        id,
        world.boxes[id.index()].style.unicode_bidi(),
        ancestors,
        vertical_align,
    );
}

struct PendingWhitespace {
    output_index: usize,
    unit_index: usize,
    source_map_index: usize,
    object_index: usize,
    style_box: LayoutBoxId,
    ancestors: Vec<LayoutBoxId>,
    sources: Vec<SourceOrigin>,
    single_verbatim_space: bool,
    contains_segment_break: bool,
}

struct PendingCarriageReturn {
    style_box: LayoutBoxId,
    mode: InlineWhiteSpaceCollapse,
    ancestors: Vec<LayoutBoxId>,
    origin: SourceOrigin,
}

enum CharacterOrigins {
    None,
    Single {
        origin: SourceOrigin,
        verbatim_stride: u8,
    },
    Pair(SourceOrigin, SourceOrigin),
}

struct TransformedChars {
    chars: [char; 4],
    len: u8,
}

impl TransformedChars {
    const fn single(character: char) -> Self {
        Self {
            chars: [character, '\0', '\0', '\0'],
            len: 1,
        }
    }

    fn from_iter(iter: impl Iterator<Item = char>) -> Self {
        let mut chars = ['\0'; 4];
        let mut len = 0u8;
        for character in iter {
            debug_assert!((len as usize) < chars.len());
            if (len as usize) < chars.len() {
                chars[len as usize] = character;
                len += 1;
            }
        }
        Self { chars, len }
    }

    fn as_slice(&self) -> &[char] {
        &self.chars[..self.len as usize]
    }
}

struct InlineNormalizer {
    root_style: LayoutBoxId,
    text: String,
    units: Vec<InlineTextUnit>,
    source_map: Vec<InlineSourceMapEntry>,
    objects: Vec<(usize, InlineObject, InlineBoxKind)>,
    pending: Option<PendingWhitespace>,
    pending_carriage_return: Option<PendingCarriageReturn>,
    line_has_content: bool,
    capitalize_word_start: bool,
}

impl InlineNormalizer {
    fn new(root_style: LayoutBoxId) -> Self {
        Self {
            root_style,
            text: String::new(),
            units: Vec::new(),
            source_map: Vec::new(),
            objects: Vec::new(),
            pending: None,
            pending_carriage_return: None,
            line_has_content: false,
            capitalize_word_start: true,
        }
    }

    fn push_text(
        &mut self,
        box_id: LayoutBoxId,
        text: &str,
        mode: InlineWhiteSpaceCollapse,
        transform: InlineTextTransform,
        ancestors: &[LayoutBoxId],
    ) {
        self.text.reserve(text.len());
        let mut utf16_offset = 0;
        let mut characters = text.char_indices().peekable();
        if let Some(pending) = self.pending_carriage_return.take() {
            if let Some(&(byte_offset, '\n')) = characters.peek() {
                characters.next();
                let utf16_end = '\n'.len_utf16();
                self.push_character(
                    pending.style_box,
                    '\n',
                    pending.mode,
                    &pending.ancestors,
                    CharacterOrigins::Pair(
                        pending.origin,
                        SourceOrigin {
                            box_id,
                            byte_range: byte_offset..byte_offset + '\n'.len_utf8(),
                            utf16_range: 0..utf16_end,
                        },
                    ),
                );
                utf16_offset = utf16_end;
            } else {
                self.push_character(
                    pending.style_box,
                    '\n',
                    pending.mode,
                    &pending.ancestors,
                    CharacterOrigins::Single {
                        origin: pending.origin,
                        verbatim_stride: 0,
                    },
                );
            }
        }
        while let Some((byte_offset, source_char)) = characters.next() {
            let byte_end = byte_offset + source_char.len_utf8();
            let utf16_end = utf16_offset + source_char.len_utf16();
            let origin = SourceOrigin {
                box_id,
                byte_range: byte_offset..byte_end,
                utf16_range: utf16_offset..utf16_end,
            };
            utf16_offset = utf16_end;
            if source_char == '\r' {
                if let Some(&(next_byte, '\n')) = characters.peek() {
                    characters.next();
                    let lf_utf16_end = utf16_offset + '\n'.len_utf16();
                    self.push_character(
                        box_id,
                        '\n',
                        mode,
                        ancestors,
                        CharacterOrigins::Pair(
                            origin,
                            SourceOrigin {
                                box_id,
                                byte_range: next_byte..next_byte + '\n'.len_utf8(),
                                utf16_range: utf16_offset..lf_utf16_end,
                            },
                        ),
                    );
                    utf16_offset = lf_utf16_end;
                    continue;
                }
                if characters.peek().is_none() {
                    self.pending_carriage_return = Some(PendingCarriageReturn {
                        style_box: box_id,
                        mode,
                        ancestors: ancestors.to_vec(),
                        origin,
                    });
                    break;
                }
            }
            let transformed = self.transform_char(source_char, transform);
            let slice = transformed.as_slice();
            if slice.len() == 1 {
                let character = slice[0];
                let verbatim_stride = if character == source_char {
                    character.len_utf8() as u8
                } else {
                    0
                };
                self.push_character(
                    box_id,
                    character,
                    mode,
                    ancestors,
                    CharacterOrigins::Single {
                        origin,
                        verbatim_stride,
                    },
                );
            } else {
                for &character in slice {
                    self.push_character(
                        box_id,
                        character,
                        mode,
                        ancestors,
                        CharacterOrigins::Single {
                            origin: origin.clone(),
                            verbatim_stride: 0,
                        },
                    );
                }
            }
        }
    }

    fn transform_char(
        &mut self,
        character: char,
        transform: InlineTextTransform,
    ) -> TransformedChars {
        let transformed = match transform {
            InlineTextTransform::None => TransformedChars::single(character),
            InlineTextTransform::Uppercase => TransformedChars::from_iter(character.to_uppercase()),
            InlineTextTransform::Lowercase => TransformedChars::from_iter(character.to_lowercase()),
            InlineTextTransform::Capitalize
                if self.capitalize_word_start && character.is_alphabetic() =>
            {
                TransformedChars::from_iter(character.to_uppercase())
            }
            InlineTextTransform::Capitalize => TransformedChars::single(character),
        };
        if character.is_alphanumeric() {
            self.capitalize_word_start = false;
        } else if !is_combining_mark(character) {
            self.capitalize_word_start = true;
        }
        transformed
    }

    fn push_character(
        &mut self,
        style_box: LayoutBoxId,
        character: char,
        mode: InlineWhiteSpaceCollapse,
        ancestors: &[LayoutBoxId],
        origins: CharacterOrigins,
    ) {
        let is_segment_break = matches!(character, '\n' | '\r' | '\u{000C}');
        let collapsible = character == ' ' || character == '\t' || is_segment_break;
        match mode {
            InlineWhiteSpaceCollapse::Collapse if collapsible => {
                let is_verbatim_ascii_space = matches!(
                    origins,
                    CharacterOrigins::Single {
                        verbatim_stride: 1,
                        ..
                    }
                ) && character == ' ';
                self.queue_whitespace(
                    style_box,
                    ancestors,
                    origins,
                    is_verbatim_ascii_space,
                    is_segment_break,
                );
            }
            InlineWhiteSpaceCollapse::PreserveBreaks if is_segment_break => {
                self.pending = None;
                let origins = if character == '\n' {
                    origins
                } else {
                    clear_verbatim_stride(origins)
                };
                self.append_unit(style_box, '\n', ancestors, origins, false, false);
                self.line_has_content = false;
            }
            InlineWhiteSpaceCollapse::PreserveBreaks if collapsible => {
                let is_verbatim_ascii_space = matches!(
                    origins,
                    CharacterOrigins::Single {
                        verbatim_stride: 1,
                        ..
                    }
                ) && character == ' ';
                self.queue_whitespace(
                    style_box,
                    ancestors,
                    origins,
                    is_verbatim_ascii_space,
                    false,
                );
            }
            InlineWhiteSpaceCollapse::Preserve | InlineWhiteSpaceCollapse::BreakSpaces => {
                self.flush_pending();
                let (character, origins) = if matches!(character, '\r' | '\u{000C}') {
                    ('\n', clear_verbatim_stride(origins))
                } else {
                    (character, origins)
                };
                self.append_unit(style_box, character, ancestors, origins, false, false);
                if mode == InlineWhiteSpaceCollapse::BreakSpaces && character == ' ' {
                    // Parley 0.10 has no CSS `break-spaces` mode. U+200B adds
                    // the required opportunity after every preserved space;
                    // its control brush keeps it out of paint and source
                    // fragments while the actual space remains measurable.
                    self.append_unit(
                        style_box,
                        '\u{200B}',
                        ancestors,
                        CharacterOrigins::None,
                        true,
                        true,
                    );
                }
                self.line_has_content = character != '\n';
            }
            InlineWhiteSpaceCollapse::Collapse | InlineWhiteSpaceCollapse::PreserveBreaks => {
                self.flush_pending();
                self.append_unit(style_box, character, ancestors, origins, false, false);
                self.line_has_content = true;
            }
        }
    }

    fn push_pending_origin(sources: &mut Vec<SourceOrigin>, origin: SourceOrigin) {
        if let Some(last) = sources.last_mut()
            && last.box_id == origin.box_id
            && last.byte_range.end == origin.byte_range.start
            && last.utf16_range.end == origin.utf16_range.start
        {
            last.byte_range.end = origin.byte_range.end;
            last.utf16_range.end = origin.utf16_range.end;
            return;
        }
        sources.push(origin);
    }

    fn queue_whitespace(
        &mut self,
        style_box: LayoutBoxId,
        ancestors: &[LayoutBoxId],
        origins: CharacterOrigins,
        is_verbatim_ascii_space: bool,
        segment_break: bool,
    ) {
        let already_pending = self.pending.is_some();
        let pending = self.pending.get_or_insert_with(|| PendingWhitespace {
            output_index: self.text.len(),
            unit_index: self.units.len(),
            source_map_index: self.source_map.len(),
            object_index: self.objects.len(),
            style_box,
            ancestors: ancestors.to_vec(),
            sources: Vec::new(),
            single_verbatim_space: is_verbatim_ascii_space,
            contains_segment_break: false,
        });
        if already_pending {
            pending.single_verbatim_space = false;
        }
        match origins {
            CharacterOrigins::None => {}
            CharacterOrigins::Single { origin, .. } => {
                Self::push_pending_origin(&mut pending.sources, origin);
            }
            CharacterOrigins::Pair(first, second) => {
                pending.single_verbatim_space = false;
                Self::push_pending_origin(&mut pending.sources, first);
                Self::push_pending_origin(&mut pending.sources, second);
            }
        }
        pending.contains_segment_break |= segment_break;
    }

    fn append_or_coalesce_unit(
        &mut self,
        output_range: Range<usize>,
        style_box: LayoutBoxId,
        ancestors: &[LayoutBoxId],
        control: bool,
        break_spaces_opportunity: bool,
    ) {
        if let Some(last) = self.units.last_mut()
            && last.output_range.end == output_range.start
            && last.style_box == style_box
            && last.control == control
            && last.break_spaces_opportunity == break_spaces_opportunity
            && last.ancestors.as_slice() == ancestors
        {
            last.output_range.end = output_range.end;
            return;
        }
        self.units.push(InlineTextUnit {
            output_range,
            style_box,
            ancestors: ancestors.to_vec(),
            control,
            break_spaces_opportunity,
        });
    }

    fn append_or_coalesce_source_map(
        &mut self,
        output_range: Range<usize>,
        origin: SourceOrigin,
        verbatim_stride: u8,
    ) {
        if verbatim_stride != 0
            && let Some(last) = self.source_map.last_mut()
            && last.verbatim_stride == verbatim_stride
            && last.box_id == origin.box_id
            && last.output_range.end == output_range.start
            && last.source_byte_range.end == origin.byte_range.start
            && last.source_utf16_range.end == origin.utf16_range.start
        {
            last.output_range.end = output_range.end;
            last.source_byte_range.end = origin.byte_range.end;
            last.source_utf16_range.end = origin.utf16_range.end;
            return;
        }
        self.source_map.push(InlineSourceMapEntry {
            output_range,
            box_id: origin.box_id,
            source_byte_range: origin.byte_range,
            source_utf16_range: origin.utf16_range,
            verbatim_stride,
        });
    }

    fn flush_pending(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if !self.line_has_content {
            return;
        }

        let verbatim_stride = u8::from(pending.single_verbatim_space && pending.sources.len() == 1);
        if pending.output_index == self.text.len()
            && pending.unit_index == self.units.len()
            && pending.source_map_index == self.source_map.len()
            && pending.object_index == self.objects.len()
        {
            let start = self.text.len();
            self.text.push(' ');
            let range = start..self.text.len();
            self.append_or_coalesce_unit(
                range.clone(),
                pending.style_box,
                &pending.ancestors,
                false,
                false,
            );
            for origin in pending.sources {
                self.append_or_coalesce_source_map(range.clone(), origin, verbatim_stride);
            }
            return;
        }

        // Inline boundaries and bidi controls can be collected while a
        // collapsible space is still pending. If the space survives, it
        // precedes all of those later items in DOM order. Insert it at the
        // point where the collapsible sequence began instead of appending it
        // after the deferred boundaries.
        self.text.insert(pending.output_index, ' ');
        for unit in &mut self.units[pending.unit_index..] {
            unit.output_range.start += 1;
            unit.output_range.end += 1;
        }
        for entry in &mut self.source_map[pending.source_map_index..] {
            entry.output_range.start += 1;
            entry.output_range.end += 1;
        }
        for (byte_index, _, _) in &mut self.objects[pending.object_index..] {
            *byte_index += 1;
        }
        let range = pending.output_index..pending.output_index + 1;
        self.units.insert(
            pending.unit_index,
            InlineTextUnit {
                output_range: range.clone(),
                style_box: pending.style_box,
                ancestors: pending.ancestors,
                control: false,
                break_spaces_opportunity: false,
            },
        );
        let inserted = pending
            .sources
            .into_iter()
            .map(|origin| InlineSourceMapEntry {
                output_range: range.clone(),
                box_id: origin.box_id,
                source_byte_range: origin.byte_range,
                source_utf16_range: origin.utf16_range,
                verbatim_stride,
            });
        self.source_map
            .splice(pending.source_map_index..pending.source_map_index, inserted);
    }

    fn hard_break(&mut self, box_id: LayoutBoxId, ancestors: &[LayoutBoxId]) {
        self.flush_pending_carriage_return();
        self.pending = None;
        self.append_unit(
            box_id,
            '\n',
            ancestors,
            CharacterOrigins::None,
            false,
            false,
        );
        self.line_has_content = false;
        self.capitalize_word_start = true;
    }

    fn open_inline(
        &mut self,
        box_id: LayoutBoxId,
        bidi: InlineUnicodeBidi,
        direction: InlineDirection,
        ancestors: &[LayoutBoxId],
        vertical_align: InlineVerticalAlign,
    ) {
        // CSS Writing Modes injects the opening bidi controls outside the
        // inline box boundary. Keep the opaque item order aligned with
        // Blink's InlineItemsBuilder: enter bidi context, then open the tag.
        for &control in bidi_open(bidi, direction) {
            self.append_unit(
                box_id,
                control,
                ancestors,
                CharacterOrigins::None,
                true,
                false,
            );
        }
        self.push_object(
            box_id,
            InlineObjectRole::StartEdge,
            InlineBoxKind::InFlow,
            ancestors,
            vertical_align,
        );
    }

    fn close_inline(
        &mut self,
        box_id: LayoutBoxId,
        bidi: InlineUnicodeBidi,
        ancestors: &[LayoutBoxId],
        vertical_align: InlineVerticalAlign,
    ) {
        // Close the inline box before leaving its injected bidi context.
        self.push_object(
            box_id,
            InlineObjectRole::EndEdge,
            InlineBoxKind::InFlow,
            ancestors,
            vertical_align,
        );
        for &control in bidi_close(bidi) {
            self.append_unit(
                box_id,
                control,
                ancestors,
                CharacterOrigins::None,
                true,
                false,
            );
        }
    }

    fn push_object(
        &mut self,
        box_id: LayoutBoxId,
        role: InlineObjectRole,
        kind: InlineBoxKind,
        ancestors: &[LayoutBoxId],
        vertical_align: InlineVerticalAlign,
    ) {
        self.flush_pending_carriage_return();
        if matches!(
            role,
            InlineObjectRole::Atomic | InlineObjectRole::Float | InlineObjectRole::OutOfFlow
        ) {
            self.flush_pending();
            self.line_has_content = true;
        }
        self.objects.push((
            self.text.len(),
            InlineObject {
                box_id,
                role,
                ancestors: ancestors.to_vec(),
                vertical_align,
            },
            kind,
        ));
    }

    fn append_unit(
        &mut self,
        style_box: LayoutBoxId,
        character: char,
        ancestors: &[LayoutBoxId],
        origins: CharacterOrigins,
        control: bool,
        break_spaces_opportunity: bool,
    ) {
        let start = self.text.len();
        self.text.push(character);
        let range = start..self.text.len();
        self.append_or_coalesce_unit(
            range.clone(),
            style_box,
            ancestors,
            control,
            break_spaces_opportunity,
        );
        match origins {
            CharacterOrigins::None => {}
            CharacterOrigins::Single {
                origin,
                verbatim_stride,
            } => {
                self.append_or_coalesce_source_map(range, origin, verbatim_stride);
            }
            CharacterOrigins::Pair(first, second) => {
                self.append_or_coalesce_source_map(range.clone(), first, 0);
                self.append_or_coalesce_source_map(range, second, 0);
            }
        }
    }

    fn finish(mut self) -> InlineBuildInput {
        self.flush_pending_carriage_return();
        // Pending collapsed whitespace at the end of an IFC is discarded.
        self.pending = None;
        InlineBuildInput {
            text: self.text,
            units: self.units,
            objects: self.objects,
            source_map: self.source_map,
            root_style: self.root_style,
        }
    }

    fn flush_pending_carriage_return(&mut self) {
        let Some(pending) = self.pending_carriage_return.take() else {
            return;
        };
        self.push_character(
            pending.style_box,
            '\n',
            pending.mode,
            &pending.ancestors,
            CharacterOrigins::Single {
                origin: pending.origin,
                verbatim_stride: 0,
            },
        );
    }
}

fn clear_verbatim_stride(origins: CharacterOrigins) -> CharacterOrigins {
    match origins {
        CharacterOrigins::Single { origin, .. } => CharacterOrigins::Single {
            origin,
            verbatim_stride: 0,
        },
        other => other,
    }
}

fn bidi_open(bidi: InlineUnicodeBidi, direction: InlineDirection) -> &'static [char] {
    match (bidi, direction) {
        (InlineUnicodeBidi::Normal, _) => &[],
        (InlineUnicodeBidi::Embed, InlineDirection::Ltr) => &['\u{202A}'],
        (InlineUnicodeBidi::Embed, InlineDirection::Rtl) => &['\u{202B}'],
        (InlineUnicodeBidi::Isolate, InlineDirection::Ltr) => &['\u{2066}'],
        (InlineUnicodeBidi::Isolate, InlineDirection::Rtl) => &['\u{2067}'],
        (InlineUnicodeBidi::BidiOverride, InlineDirection::Ltr) => &['\u{202D}'],
        (InlineUnicodeBidi::BidiOverride, InlineDirection::Rtl) => &['\u{202E}'],
        (InlineUnicodeBidi::IsolateOverride, InlineDirection::Ltr) => &['\u{2066}', '\u{202D}'],
        (InlineUnicodeBidi::IsolateOverride, InlineDirection::Rtl) => &['\u{2067}', '\u{202E}'],
        (InlineUnicodeBidi::Plaintext, _) => &['\u{2068}'],
    }
}

fn bidi_close(bidi: InlineUnicodeBidi) -> &'static [char] {
    match bidi {
        InlineUnicodeBidi::Normal => &[],
        InlineUnicodeBidi::Embed | InlineUnicodeBidi::BidiOverride => &['\u{202C}'],
        InlineUnicodeBidi::Isolate | InlineUnicodeBidi::Plaintext => &['\u{2069}'],
        InlineUnicodeBidi::IsolateOverride => &['\u{202C}', '\u{2069}'],
    }
}

fn is_combining_mark(character: char) -> bool {
    matches!(character as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_output_range_lookup_handles_duplicates_gaps_and_bidi_order() {
        let source = |output_range: Range<usize>| InlineSourceMapEntry {
            output_range,
            box_id: LayoutBoxId::from_index(1),
            source_byte_range: 0..1,
            source_utf16_range: 0..1,
            verbatim_stride: 0,
        };
        let entries = vec![
            source(0..1),
            source(1..2),
            source(1..2),
            source(2..5),
            source(7..9),
        ];
        assert!(output_ranges_are_monotonic(&entries));
        assert!(!output_ranges_are_monotonic(&[source(1..3), source(0..4),]));
        assert!(!output_ranges_are_monotonic(&[source(0..4), source(1..3),]));
        let ranges = |query: Range<usize>| {
            overlapping_output_ranges(&entries, &query)
                .iter()
                .map(|entry| entry.output_range.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(ranges(1..3), vec![1..2, 1..2, 2..5]);
        // Visual clusters may query logical text in either direction.
        assert_eq!(ranges(7..8), vec![7..9]);
        assert_eq!(ranges(0..1), vec![0..1]);
        assert!(ranges(5..7).is_empty());
        assert!(ranges(2..2).is_empty());
    }

    #[test]
    fn normal_line_height_unites_metrics_from_the_shaped_fallback_font() {
        let primary = InlineStrutMetrics {
            line_ascent: 8.0,
            line_descent: 2.0,
            text_ascent: 8.0,
            text_descent: 2.0,
            x_height: 4.0,
        };
        let fallback = parley::layout::RunMetrics {
            ascent: 18.0,
            descent: 6.0,
            line_height: 30.0,
            ..parley::layout::RunMetrics::default()
        };

        let explicit = glyph_line_bounds(Some(primary), &fallback, false);
        assert_eq!(explicit.top, -8.0);
        assert_eq!(explicit.bottom, 2.0);

        let normal = glyph_line_bounds(Some(primary), &fallback, true);
        assert_eq!(normal.top, -21.0);
        assert_eq!(normal.bottom, 9.0);
    }

    #[test]
    fn text_edge_alignment_excludes_line_height_leading() {
        let strut = inline_strut_metrics(
            InlineFontMetrics {
                ascent: 10.0,
                descent: 2.0,
                line_height: 20.0,
                x_height: 5.0,
            },
            false,
        );
        let baseline = strut.line_ascent;

        assert_eq!(baseline - strut.line_ascent, 0.0);
        assert_eq!(baseline - strut.text_ascent, 4.0);
        assert_eq!(baseline + strut.text_descent, 16.0);
        assert_eq!(baseline + strut.line_descent, 20.0);
        assert_eq!(
            non_edge_vertical_offset(
                InlineVerticalAlign {
                    kind: LayoutInlineAlignment::TextTop,
                    baseline_shift: 0.0,
                },
                Some(strut),
                InlineVerticalBounds {
                    top: -baseline,
                    bottom: 8.0 - baseline,
                },
            ),
            4.0,
        );
    }

    #[test]
    fn explicit_break_prevents_an_otherwise_empty_line_from_being_phantom() {
        assert!(!css_line_is_phantom(BreakReason::Explicit, false));
        assert!(css_line_is_phantom(BreakReason::None, false));
        assert!(!css_line_is_phantom(BreakReason::None, true));
    }

    #[test]
    fn parley_forced_break_and_optional_editor_tail_map_to_css_phantom_lines() {
        let text = "\n";
        let mut font_context = parley::FontContext::new();
        let mut layout_context = parley::LayoutContext::<TextBrush>::new();
        let mut builder = layout_context.style_run_builder(&mut font_context, text, 1.0, true);
        let style = builder.push_style(TextStyle::default());
        builder.push_style_run(style, ..);
        let mut layout = builder.build(text);
        layout.break_all_lines(None);

        let mut lines = layout.lines();
        let forced_break_line = lines.next().expect("preserved newline must create a line");
        assert_eq!(forced_break_line.break_reason(), BreakReason::Explicit);
        assert!(!css_line_is_phantom(
            forced_break_line.break_reason(),
            false,
        ));
        for editor_tail in lines {
            let break_reason = editor_tail.break_reason();
            assert!(
                css_line_is_phantom(break_reason, false),
                "Parley editor tail must not become an extra CSS line box: {break_reason:?}"
            );
        }
    }

    #[test]
    fn parley_shaped_layout_can_be_rebroken_across_probe_widths() {
        let text = "alpha beta gamma delta epsilon";
        let mut font_context = parley::FontContext::new();
        let mut layout_context = parley::LayoutContext::<TextBrush>::new();
        let mut builder = layout_context.style_run_builder(&mut font_context, text, 1.0, true);
        let style = builder.push_style(TextStyle::default());
        builder.push_style_run(style, ..);
        let shaped = builder.build(text);
        let mut reused = shaped.clone();

        let signature = |layout: &Layout<TextBrush>| {
            (
                layout.width(),
                layout.full_width(),
                layout.height(),
                layout
                    .lines()
                    .map(|line| (line.text_range(), line.break_reason(), *line.metrics()))
                    .collect::<Vec<_>>(),
            )
        };

        // Exercise the same order used by Taffy: intrinsic constraints may
        // alternate with definite widths, and a scrollbar correction may ask
        // the accepted paragraph to break at another width later in the pass.
        for width in [45.0, 160.0, 65.0, 160.0] {
            reused.break_all_lines(Some(width));
            let mut fresh = shaped.clone();
            fresh.break_all_lines(Some(width));
            assert_eq!(signature(&reused), signature(&fresh));
        }
    }

    #[test]
    fn parley_probe_reset_removes_justification_before_intrinsic_widths() {
        let text = "alpha beta gamma delta epsilon zeta eta theta";
        let mut font_context = parley::FontContext::new();
        let mut layout_context = parley::LayoutContext::<TextBrush>::new();
        let mut builder = layout_context.style_run_builder(&mut font_context, text, 1.0, true);
        let style = builder.push_style(TextStyle::default());
        builder.push_style_run(style, ..);
        let shaped = builder.build(text);
        let expected = shaped.calculate_content_widths();
        let mut reused = shaped.clone();

        reused.break_all_lines(Some(120.0));
        reused.align(
            parley::Alignment::Justify,
            parley::AlignmentOptions {
                align_when_overflowing: false,
            },
        );
        let justified = reused.calculate_content_widths();
        assert!(
            justified.max > expected.max,
            "the regression fixture must expose justification-mutated cluster advances"
        );

        reset_inline_layout_for_probe(&mut reused);
        let restored = reused.calculate_content_widths();
        assert_eq!(restored.min, expected.min);
        assert_eq!(restored.max, expected.max);
        assert!(
            reused.is_empty(),
            "a fresh probe must not retain the previous line output"
        );
    }

    #[test]
    fn pure_text_content_width_cache_is_keyed_and_object_probes_bypass_it() {
        let text = "alpha beta gamma delta";
        let mut font_context = parley::FontContext::new();
        let mut layout_context = parley::LayoutContext::<TextBrush>::new();
        let mut builder = layout_context.style_run_builder(&mut font_context, text, 1.0, true);
        let style = builder.push_style(TextStyle::default());
        builder.push_style_run(style, ..);
        let layout = builder.build(text);
        let options = parley::IndentOptions::default();
        let mut memo = InlineContentWidthsMemo::default();

        let first = memo.content_widths_for_probe(&layout, 0.0, options);
        let second = memo.content_widths_for_probe(&layout, 0.0, options);
        assert_eq!(first.min, second.min);
        assert_eq!(first.max, second.max);
        assert_eq!(memo.hits, 1);

        let changed_options = parley::IndentOptions {
            each_line: true,
            hanging: false,
        };
        memo.content_widths_for_probe(&layout, 12.0, changed_options);
        assert_eq!(memo.hits, 1);
        assert_eq!(
            memo.entry.expect("cache must be populated").key,
            InlineContentWidthsCacheKey::new(12.0, changed_options),
        );

        let cached = memo.entry;
        let mut object_builder =
            layout_context.style_run_builder(&mut font_context, text, 1.0, true);
        let object_style = object_builder.push_style(TextStyle::default());
        object_builder.push_style_run(object_style, ..);
        object_builder.push_inline_box(InlineBox {
            id: 0,
            kind: InlineBoxKind::InFlow,
            index: 5,
            width: 20.0,
            height: 10.0,
        });
        let mut object_layout = object_builder.build(text);
        let object_first = memo.content_widths_for_probe(&object_layout, 12.0, changed_options);
        object_layout.inline_boxes_mut()[0].width = 60.0;
        let object_second = memo.content_widths_for_probe(&object_layout, 12.0, changed_options);
        assert!(object_second.max > object_first.max);
        assert_eq!(memo.hits, 1);
        assert_eq!(
            memo.entry.map(|entry| entry.key),
            cached.map(|entry| entry.key),
            "a dynamic inline-object probe must neither reuse nor replace the pure-text cache",
        );
    }

    #[test]
    fn intrinsic_line_summary_matches_materialized_line_placements() {
        let root = LayoutBoxId::from_index(0);
        let text = "first line\nsecond line";
        let mut font_context = parley::FontContext::new();
        let mut layout_context = parley::LayoutContext::<TextBrush>::new();
        let mut builder = layout_context.style_run_builder(&mut font_context, text, 1.0, true);
        let style = builder.push_style(TextStyle::default());
        builder.push_style_run(style, ..);
        let mut layout = builder.build(text);
        layout.break_all_lines(Some(80.0));

        let context = InlineFormattingContext {
            root_style: root,
            measurement_layout: Some(layout.clone()),
            laid_out: None,
            content_widths: InlineContentWidthsMemo::default(),
            text_units: Vec::new(),
            source_map: Vec::new(),
            selection: None,
            objects: Vec::new(),
            font_metrics: vec![None],
            parent_strut: None,
            root_includes_used_font_metrics: false,
            style_parents: vec![root],
            structural_boxes: Vec::new(),
            line_placements: Vec::new(),
            fragments: InlineFragments::default(),
        };
        let summary = measure_inline_lines(&context, &layout, &[], &[]);
        let (placements, materialized_summary) =
            build_inline_line_placements(&context, &layout, &[], &[]);

        assert_eq!(summary, materialized_summary);
        assert_eq!(placements.len(), layout.lines().len());
        assert_eq!(
            placements
                .iter()
                .find(|line| !line.phantom)
                .map(|line| line.baseline),
            summary.first_baseline
        );
        assert_eq!(
            placements
                .iter()
                .rev()
                .find(|line| !line.phantom)
                .map(|line| line.baseline),
            summary.last_baseline
        );
    }

    fn normalize(
        chunks: &[(LayoutBoxId, &str)],
        mode: InlineWhiteSpaceCollapse,
        transform: InlineTextTransform,
    ) -> InlineBuildInput {
        let root = LayoutBoxId::from_index(0);
        let mut normalizer = InlineNormalizer::new(root);
        for (box_id, text) in chunks {
            normalizer.push_text(*box_id, text, mode, transform, &[root]);
        }
        normalizer.finish()
    }

    #[test]
    fn preserve_merges_crlf_across_adjacent_text_nodes_with_both_origins() {
        let first = LayoutBoxId::from_index(1);
        let second = LayoutBoxId::from_index(2);
        let input = normalize(
            &[(first, "A\r"), (second, "\nB")],
            InlineWhiteSpaceCollapse::Preserve,
            InlineTextTransform::None,
        );

        assert_eq!(input.text, "A\nB");
        assert_eq!(
            input.source_map,
            vec![
                InlineSourceMapEntry {
                    output_range: 0..1,
                    box_id: first,
                    source_byte_range: 0..1,
                    source_utf16_range: 0..1,
                    verbatim_stride: 1,
                },
                InlineSourceMapEntry {
                    output_range: 1..2,
                    box_id: first,
                    source_byte_range: 1..2,
                    source_utf16_range: 1..2,
                    verbatim_stride: 0,
                },
                InlineSourceMapEntry {
                    output_range: 1..2,
                    box_id: second,
                    source_byte_range: 0..1,
                    source_utf16_range: 0..1,
                    verbatim_stride: 0,
                },
                InlineSourceMapEntry {
                    output_range: 2..3,
                    box_id: second,
                    source_byte_range: 1..2,
                    source_utf16_range: 1..2,
                    verbatim_stride: 1,
                },
            ]
        );
    }

    #[test]
    fn collapse_turns_a_cjk_segment_break_into_space_across_text_nodes() {
        let first = LayoutBoxId::from_index(1);
        let second = LayoutBoxId::from_index(2);
        let input = normalize(
            &[(first, "\u{4e2d}\n"), (second, "\u{6587}")],
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
        );

        assert_eq!(input.text, "\u{4e2d} \u{6587}");
        assert_eq!(input.source_map.len(), 3);
        assert_eq!(input.source_map[0].box_id, first);
        assert_eq!(input.source_map[0].source_byte_range, 0..3);
        assert_eq!(input.source_map[0].source_utf16_range, 0..1);
        assert_eq!(input.source_map[1].output_range, 3..4);
        assert_eq!(input.source_map[1].box_id, first);
        assert_eq!(input.source_map[1].source_byte_range, 3..4);
        assert_eq!(input.source_map[1].source_utf16_range, 1..2);
        assert_eq!(input.source_map[2].box_id, second);
        assert_eq!(input.source_map[2].source_byte_range, 0..3);
        assert_eq!(input.source_map[2].source_utf16_range, 0..1);
    }

    #[test]
    fn break_spaces_inserts_non_source_break_controls_after_preserved_spaces() {
        let text = LayoutBoxId::from_index(1);
        let input = normalize(
            &[(text, "A  B")],
            InlineWhiteSpaceCollapse::BreakSpaces,
            InlineTextTransform::None,
        );

        assert_eq!(input.text, "A \u{200B} \u{200B}B");
        assert_eq!(input.units.iter().filter(|unit| unit.control).count(), 2);
        assert_eq!(
            input
                .units
                .iter()
                .filter(|unit| unit.break_spaces_opportunity)
                .count(),
            2
        );
        assert_eq!(input.source_map.len(), 3);
        assert_eq!(input.source_map[0].output_range, 0..2);
        assert_eq!(input.source_map[0].source_byte_range, 0..2);
        assert_eq!(input.source_map[0].source_utf16_range, 0..2);
        assert_eq!(input.source_map[1].output_range, 5..6);
        assert_eq!(input.source_map[1].source_byte_range, 2..3);
        assert_eq!(input.source_map[1].source_utf16_range, 2..3);
        assert_eq!(input.source_map[2].output_range, 9..10);
        assert_eq!(input.source_map[2].source_byte_range, 3..4);
        assert_eq!(input.source_map[2].source_utf16_range, 3..4);
        assert!(
            input
                .source_map
                .iter()
                .all(|entry| { !input.text[entry.output_range.clone()].contains('\u{200B}') })
        );
    }

    #[test]
    fn collapsed_spaces_remain_in_dom_order_across_inline_boundaries() {
        let root = LayoutBoxId::from_index(0);
        let first_inline = LayoutBoxId::from_index(1);
        let first_text = LayoutBoxId::from_index(2);
        let outer_space = LayoutBoxId::from_index(3);
        let second_inline = LayoutBoxId::from_index(4);
        let second_text = LayoutBoxId::from_index(5);
        let trailing_text = LayoutBoxId::from_index(6);
        let mut normalizer = InlineNormalizer::new(root);

        normalizer.open_inline(
            first_inline,
            InlineUnicodeBidi::Normal,
            InlineDirection::Ltr,
            &[],
            InlineVerticalAlign::default(),
        );
        normalizer.push_text(
            first_text,
            "A",
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
            &[first_inline],
        );
        normalizer.close_inline(
            first_inline,
            InlineUnicodeBidi::Normal,
            &[],
            InlineVerticalAlign::default(),
        );
        normalizer.push_text(
            outer_space,
            " ",
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
            &[],
        );
        normalizer.open_inline(
            second_inline,
            InlineUnicodeBidi::Embed,
            InlineDirection::Ltr,
            &[],
            InlineVerticalAlign::default(),
        );
        normalizer.push_text(
            second_text,
            "B ",
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
            &[second_inline],
        );
        normalizer.close_inline(
            second_inline,
            InlineUnicodeBidi::Embed,
            &[],
            InlineVerticalAlign::default(),
        );
        normalizer.push_text(
            trailing_text,
            "C",
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
            &[],
        );

        let input = normalizer.finish();
        assert_eq!(input.text, "A \u{202a}B \u{202c}C");
        assert_eq!(
            input
                .objects
                .iter()
                .map(|(index, object, _)| (*index, object.box_id, object.role))
                .collect::<Vec<_>>(),
            vec![
                (0, first_inline, InlineObjectRole::StartEdge),
                (1, first_inline, InlineObjectRole::EndEdge),
                (5, second_inline, InlineObjectRole::StartEdge),
                (7, second_inline, InlineObjectRole::EndEdge),
            ]
        );
        assert_eq!(input.units[1].output_range, 1..2);
        assert!(input.units[1].ancestors.is_empty());
        assert_eq!(input.units[4].output_range, 6..7);
        assert_eq!(input.units[4].ancestors, vec![second_inline]);
    }

    #[test]
    fn uppercase_expansion_retains_byte_and_utf16_source_ranges() {
        let text = LayoutBoxId::from_index(1);
        let input = normalize(
            &[(text, "\u{df}\u{1f642}")],
            InlineWhiteSpaceCollapse::Preserve,
            InlineTextTransform::Uppercase,
        );

        assert_eq!(input.text, "SS\u{1f642}");
        assert_eq!(input.source_map.len(), 3);
        for entry in &input.source_map[..2] {
            assert_eq!(entry.box_id, text);
            assert_eq!(entry.source_byte_range, 0..2);
            assert_eq!(entry.source_utf16_range, 0..1);
        }
        assert_eq!(input.source_map[0].output_range, 0..1);
        assert_eq!(input.source_map[1].output_range, 1..2);
        assert_eq!(input.source_map[2].output_range, 2..6);
        assert_eq!(input.source_map[2].source_byte_range, 2..6);
        assert_eq!(input.source_map[2].source_utf16_range, 1..3);
    }

    #[test]
    fn normalizer_coalesces_contiguous_runs_and_preserves_multibyte_utf16_offsets() {
        let ascii = LayoutBoxId::from_index(1);
        let input = normalize(
            &[(ascii, "hello world from moli")],
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
        );
        assert_eq!(input.text, "hello world from moli");
        assert_eq!(input.units.len(), 1);
        assert_eq!(input.units[0].output_range, 0..21);
        assert_eq!(input.source_map.len(), 1);
        assert_eq!(input.source_map[0].output_range, 0..21);
        assert_eq!(input.source_map[0].source_byte_range, 0..21);
        assert_eq!(input.source_map[0].source_utf16_range, 0..21);
        assert_eq!(input.source_map[0].verbatim_stride, 1);

        let mixed = LayoutBoxId::from_index(2);
        let mixed_text = "AB\u{4e2d}\u{6587}\u{1f642}\u{1f643}C";
        let mixed_input = normalize(
            &[(mixed, mixed_text)],
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
        );
        assert_eq!(mixed_input.units.len(), 1);
        assert_eq!(mixed_input.source_map.len(), 4);
        assert_eq!(mixed_input.source_map[0].verbatim_stride, 1);
        assert_eq!(mixed_input.source_map[0].source_utf16_range, 0..2);
        assert_eq!(mixed_input.source_map[1].verbatim_stride, 3);
        assert_eq!(mixed_input.source_map[1].source_byte_range, 2..8);
        assert_eq!(mixed_input.source_map[1].source_utf16_range, 2..4);
        assert_eq!(mixed_input.source_map[2].verbatim_stride, 4);
        assert_eq!(mixed_input.source_map[2].source_byte_range, 8..16);
        assert_eq!(mixed_input.source_map[2].source_utf16_range, 4..8);
        assert_eq!(mixed_input.source_map[3].verbatim_stride, 1);
        assert_eq!(mixed_input.source_map[3].source_byte_range, 16..17);
        assert_eq!(mixed_input.source_map[3].source_utf16_range, 8..9);

        // Verify exact sub-run cluster mapping & caret UTF-16 -> UTF-8 projection.
        assert_eq!(
            map_cluster_to_source(&mixed_input.source_map[1], &(5..8)),
            (5..8, 3..4)
        );
        assert_eq!(
            map_cluster_to_source(&mixed_input.source_map[2], &(12..16)),
            (12..16, 6..8)
        );
        assert_eq!(
            caret_output_offset(&mixed_input.source_map, mixed, 0),
            Some(0)
        );
        assert_eq!(
            caret_output_offset(&mixed_input.source_map, mixed, 3),
            Some(5)
        );
        assert_eq!(
            caret_output_offset(&mixed_input.source_map, mixed, 6),
            Some(12)
        );
        assert_eq!(
            caret_output_offset(&mixed_input.source_map, mixed, 9),
            Some(17)
        );
    }

    #[test]
    fn build_inline_fragments_merges_contiguous_runs_per_line_and_splits_on_wrap() {
        let root = LayoutBoxId::from_index(0);
        let text_box = LayoutBoxId::from_index(1);
        let sample = "alpha beta gamma";
        let input = normalize(
            &[(text_box, sample)],
            InlineWhiteSpaceCollapse::Collapse,
            InlineTextTransform::None,
        );

        let mut font_context = parley::FontContext::new();
        let mut layout_context = parley::LayoutContext::<TextBrush>::new();
        let mut builder =
            layout_context.style_run_builder(&mut font_context, &input.text, 1.0, true);
        let style = builder.push_style(TextStyle {
            font_size: 16.0,
            ..TextStyle::default()
        });
        builder.push_style_run(style, ..);
        let mut single_line_layout = builder.build(&input.text);
        let mut wrapped_layout = single_line_layout.clone();
        single_line_layout.break_all_lines(Some(600.0));
        wrapped_layout.break_all_lines(Some(60.0));

        let context = InlineFormattingContext {
            root_style: root,
            measurement_layout: None,
            laid_out: None,
            content_widths: InlineContentWidthsMemo::default(),
            text_units: input.units,
            source_map: input.source_map,
            selection: None,
            objects: Vec::new(),
            font_metrics: vec![None],
            parent_strut: None,
            root_includes_used_font_metrics: false,
            style_parents: vec![root],
            structural_boxes: Vec::new(),
            line_placements: Vec::new(),
            fragments: InlineFragments::default(),
        };

        let (single_placements, _) =
            build_inline_line_placements(&context, &single_line_layout, &[], &[]);
        let single_fragments =
            build_inline_fragments(&context, &single_line_layout, &single_placements);
        assert_eq!(
            single_fragments.text.len(),
            1,
            "a single-line text node must coalesce into one text fragment: {:?}",
            single_fragments.text
        );
        assert_eq!(single_fragments.text[0].box_id, text_box);
        assert_eq!(single_fragments.text[0].line_index, 0);
        assert_eq!(single_fragments.text[0].source_byte_range, 0..sample.len());
        assert_eq!(
            single_fragments.text[0].source_utf16_range,
            0..sample.encode_utf16().count()
        );

        let (wrapped_placements, _) =
            build_inline_line_placements(&context, &wrapped_layout, &[], &[]);
        let wrapped_fragments =
            build_inline_fragments(&context, &wrapped_layout, &wrapped_placements);
        assert!(
            wrapped_fragments.lines.len() >= 2,
            "wrapped fixture must span at least two lines"
        );
        assert_eq!(
            wrapped_fragments.text.len(),
            wrapped_fragments.lines.len(),
            "each wrapped line should emit one merged text fragment"
        );
        assert_eq!(
            wrapped_fragments
                .text
                .first()
                .unwrap()
                .source_byte_range
                .start,
            0
        );
        assert_eq!(
            wrapped_fragments.text.last().unwrap().source_byte_range.end,
            sample.len()
        );
        for pair in wrapped_fragments.text.windows(2) {
            assert!(pair[0].line_index < pair[1].line_index);
            assert!(pair[0].source_byte_range.end <= pair[1].source_byte_range.start);
            assert!(pair[0].source_utf16_range.end <= pair[1].source_utf16_range.start);
        }
    }
}
