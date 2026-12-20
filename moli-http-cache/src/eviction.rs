use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock},
};

use parking_lot::{Condvar, Mutex};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::metadata::{META_FILE, read_metadata_file};

const MAX_CACHED_INDEX_ROOTS: usize = 64;

#[derive(Debug, Clone)]
pub(crate) struct IndexedEntry {
    pub(crate) last_used_at_unix_ms: u64,
    pub(crate) last_persisted_touch_unix_ms: u64,
    pub(crate) meta_bytes: u64,
    pub(crate) non_meta_bytes: u64,
    pub(crate) body_file: Option<String>,
}

impl IndexedEntry {
    fn total_bytes(&self) -> u64 {
        self.meta_bytes.saturating_add(self.non_meta_bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TouchPlan {
    pub(crate) should_persist: bool,
    pub(crate) previous_persisted_unix_ms: u64,
}

#[derive(Debug)]
enum PendingIndexOp {
    Upsert {
        entry_key: String,
        entry: IndexedEntry,
    },
    Touch {
        entry_key: String,
        body_file: String,
        last_used_at_unix_ms: u64,
        persisted_meta_bytes: Option<u64>,
        claim_persisted: bool,
    },
    RollbackTouchPersist {
        entry_key: String,
        body_file: String,
        attempted_unix_ms: u64,
        previous_persisted_unix_ms: u64,
    },
    RefreshMeta {
        entry_key: String,
        body_file: String,
        last_used_at_unix_ms: u64,
        meta_bytes: u64,
    },
    MarkUnreadable {
        entry_key: String,
    },
    Remove {
        entry_key: String,
    },
    Clear,
}

#[derive(Debug, Default)]
struct CacheIndexState {
    hydrated: bool,
    hydrating: bool,
    total_bytes: u64,
    entries: FxHashMap<String, IndexedEntry>,
    lru_order: BTreeSet<(u64, String)>,
    pending_ops: Vec<PendingIndexOp>,
    pending_prune_max_bytes: Option<u64>,
    pending_protected_keys: FxHashSet<String>,
    #[cfg(test)]
    disk_scan_count: usize,
}

#[derive(Debug, Default)]
struct IndexRegistry {
    access_seq: u64,
    roots: FxHashMap<PathBuf, (u64, Arc<CacheIndex>)>,
}

/// Process-shared incremental metadata/size index for one HTTP cache root.
///
/// The cache root is scanned at most once to hydrate existing on-disk entries
/// (including orphaned directories). Subsequent writes update the index in
/// O(log N) in memory and only remove LRU victims when `total_bytes > max_bytes`.
#[derive(Debug)]
pub(crate) struct CacheIndex {
    state: Mutex<CacheIndexState>,
    hydration_done: Condvar,
}

impl CacheIndex {
    fn new() -> Self {
        Self {
            state: Mutex::new(CacheIndexState::default()),
            hydration_done: Condvar::new(),
        }
    }

    pub(crate) fn for_root(root: &Path) -> Arc<Self> {
        static REGISTRY: OnceLock<Mutex<IndexRegistry>> = OnceLock::new();
        let key = normalized_root_key(root);
        let mut registry = REGISTRY
            .get_or_init(|| Mutex::new(IndexRegistry::default()))
            .lock();
        registry.access_seq = registry.access_seq.saturating_add(1);
        let seq = registry.access_seq;
        if let Some((last_access, index)) = registry.roots.get_mut(&key) {
            *last_access = seq;
            return Arc::clone(index);
        }

        if registry.roots.len() >= MAX_CACHED_INDEX_ROOTS
            && let Some(evict_key) = registry
                .roots
                .iter()
                .min_by_key(|(_, (last_access, index))| {
                    (Arc::strong_count(index) > 1, *last_access)
                })
                .map(|(path, _)| path.clone())
        {
            registry.roots.remove(&evict_key);
        }

        let index = Arc::new(Self::new());
        registry.roots.insert(key, (seq, Arc::clone(&index)));
        index
    }

    pub(crate) fn record_write(
        &self,
        root: &Path,
        entry_key: &str,
        entry: IndexedEntry,
        max_bytes: Option<u64>,
    ) {
        let victims = {
            let mut state = self.state.lock();
            if state.hydrating {
                state.pending_ops.push(PendingIndexOp::Upsert {
                    entry_key: entry_key.to_owned(),
                    entry,
                });
                if let Some(max_bytes) = max_bytes {
                    state.pending_prune_max_bytes = Some(
                        state
                            .pending_prune_max_bytes
                            .map_or(max_bytes, |existing| existing.min(max_bytes)),
                    );
                    state.pending_protected_keys.insert(entry_key.to_owned());
                }
                return;
            }
            if !state.hydrated {
                let Some(max_bytes) = max_bytes else {
                    return;
                };
                state.hydrating = true;
                state.pending_ops.clear();
                state.pending_prune_max_bytes = None;
                state.pending_protected_keys.clear();
                drop(state);

                self.hydrate_after_write_and_prune(root, entry_key, entry, max_bytes);
                return;
            }

            apply_op(
                &mut state,
                PendingIndexOp::Upsert {
                    entry_key: entry_key.to_owned(),
                    entry,
                },
            );
            let Some(max_bytes) = max_bytes else {
                return;
            };
            if state.total_bytes <= max_bytes {
                return;
            }
            pop_eviction_victims_single_protected(&mut state, max_bytes, entry_key)
        };

        self.remove_victims_on_disk(root, victims);
    }

    pub(crate) fn reconcile_and_prune(&self, root: &Path, max_bytes: u64) {
        self.reconcile_and_prune_inner(root, max_bytes, || {});
    }

    #[cfg(test)]
    pub(crate) fn reconcile_and_prune_with_hook(
        &self,
        root: &Path,
        max_bytes: u64,
        on_scan_started: impl FnOnce(),
    ) {
        self.reconcile_and_prune_inner(root, max_bytes, on_scan_started);
    }

    fn reconcile_and_prune_inner(
        &self,
        root: &Path,
        max_bytes: u64,
        on_scan_started: impl FnOnce(),
    ) {
        {
            let mut state = self.state.lock();
            while state.hydrating {
                self.hydration_done.wait(&mut state);
            }
            state.hydrating = true;
            state.pending_ops.clear();
            state.pending_prune_max_bytes = None;
            state.pending_protected_keys.clear();
        }

        let mut guard = HydrationGuard {
            index: self,
            completed: false,
        };
        on_scan_started();
        let scanned = scan_cache_entries_on_disk(root);

        let victims = {
            let mut state = self.state.lock();
            install_scanned_entries(&mut state, scanned);
            let pending_ops = std::mem::take(&mut state.pending_ops);
            for op in pending_ops {
                apply_op(&mut state, op);
            }
            let effective_max_bytes = state
                .pending_prune_max_bytes
                .take()
                .map_or(max_bytes, |pending| pending.min(max_bytes));
            let protected = std::mem::take(&mut state.pending_protected_keys);
            state.hydrated = true;
            state.hydrating = false;
            guard.completed = true;
            self.hydration_done.notify_all();
            pop_eviction_victims(&mut state, effective_max_bytes, &protected)
        };

        self.remove_victims_on_disk(root, victims);
    }

    fn hydrate_after_write_and_prune(
        &self,
        root: &Path,
        entry_key: &str,
        entry: IndexedEntry,
        max_bytes: u64,
    ) {
        let mut guard = HydrationGuard {
            index: self,
            completed: false,
        };
        let scanned = scan_cache_entries_on_disk(root);

        let victims = {
            let mut state = self.state.lock();
            install_scanned_entries(&mut state, scanned);
            apply_op(
                &mut state,
                PendingIndexOp::Upsert {
                    entry_key: entry_key.to_owned(),
                    entry,
                },
            );
            let pending_ops = std::mem::take(&mut state.pending_ops);
            for op in pending_ops {
                apply_op(&mut state, op);
            }
            let effective_max_bytes = state
                .pending_prune_max_bytes
                .take()
                .map_or(max_bytes, |pending| pending.min(max_bytes));
            let mut protected = std::mem::take(&mut state.pending_protected_keys);
            protected.insert(entry_key.to_owned());
            state.hydrated = true;
            state.hydrating = false;
            guard.completed = true;
            self.hydration_done.notify_all();
            pop_eviction_victims(&mut state, effective_max_bytes, &protected)
        };

        self.remove_victims_on_disk(root, victims);
    }

    pub(crate) fn begin_touch(
        &self,
        entry_key: &str,
        body_file: &str,
        metadata_last_used_at_unix_ms: u64,
        now_unix_ms: u64,
        throttle_ms: u64,
    ) -> TouchPlan {
        let mut state = self.state.lock();
        let indexed_last_persisted = state
            .entries
            .get(entry_key)
            .and_then(|entry| {
                entry
                    .body_file
                    .as_deref()
                    .is_none_or(|current| current == body_file)
                    .then_some(entry.last_persisted_touch_unix_ms)
            })
            .unwrap_or(0);
        let effective_last_persisted = metadata_last_used_at_unix_ms.max(indexed_last_persisted);
        let should_persist = now_unix_ms.saturating_sub(effective_last_persisted) >= throttle_ms;

        let op = PendingIndexOp::Touch {
            entry_key: entry_key.to_owned(),
            body_file: body_file.to_owned(),
            last_used_at_unix_ms: now_unix_ms,
            persisted_meta_bytes: None,
            claim_persisted: should_persist,
        };
        if state.hydrating {
            state.pending_ops.push(op);
        } else if state.hydrated {
            apply_op(&mut state, op);
        }

        TouchPlan {
            should_persist,
            previous_persisted_unix_ms: indexed_last_persisted,
        }
    }

    pub(crate) fn finish_touch_persist(
        &self,
        entry_key: &str,
        body_file: &str,
        now_unix_ms: u64,
        meta_bytes: u64,
    ) {
        let mut state = self.state.lock();
        let op = PendingIndexOp::Touch {
            entry_key: entry_key.to_owned(),
            body_file: body_file.to_owned(),
            last_used_at_unix_ms: now_unix_ms,
            persisted_meta_bytes: Some(meta_bytes),
            claim_persisted: true,
        };
        if state.hydrating {
            state.pending_ops.push(op);
        } else if state.hydrated {
            apply_op(&mut state, op);
        }
    }

    pub(crate) fn rollback_touch_persist(
        &self,
        entry_key: &str,
        body_file: &str,
        attempted_unix_ms: u64,
        previous_persisted_unix_ms: u64,
    ) {
        let mut state = self.state.lock();
        let op = PendingIndexOp::RollbackTouchPersist {
            entry_key: entry_key.to_owned(),
            body_file: body_file.to_owned(),
            attempted_unix_ms,
            previous_persisted_unix_ms,
        };
        if state.hydrating {
            state.pending_ops.push(op);
        } else if state.hydrated {
            apply_op(&mut state, op);
        }
    }

    pub(crate) fn record_refresh_metadata(
        &self,
        entry_key: &str,
        body_file: &str,
        last_used_at_unix_ms: u64,
        meta_bytes: u64,
    ) {
        let mut state = self.state.lock();
        let op = PendingIndexOp::RefreshMeta {
            entry_key: entry_key.to_owned(),
            body_file: body_file.to_owned(),
            last_used_at_unix_ms,
            meta_bytes,
        };
        if state.hydrating {
            state.pending_ops.push(op);
        } else if state.hydrated {
            apply_op(&mut state, op);
        }
    }

    pub(crate) fn record_mark_unreadable(&self, entry_key: &str) {
        let mut state = self.state.lock();
        let op = PendingIndexOp::MarkUnreadable {
            entry_key: entry_key.to_owned(),
        };
        if state.hydrating {
            state.pending_ops.push(op);
        } else if state.hydrated {
            apply_op(&mut state, op);
        }
    }

    pub(crate) fn record_remove(&self, entry_key: &str) {
        let mut state = self.state.lock();
        let op = PendingIndexOp::Remove {
            entry_key: entry_key.to_owned(),
        };
        if state.hydrating {
            state.pending_ops.push(op);
        } else if state.hydrated {
            apply_op(&mut state, op);
        }
    }

    pub(crate) fn record_clear(&self) {
        let mut state = self.state.lock();
        if state.hydrating {
            state.pending_ops.push(PendingIndexOp::Clear);
        } else {
            apply_op(&mut state, PendingIndexOp::Clear);
            state.hydrated = false;
        }
    }

    fn remove_victims_on_disk(&self, root: &Path, victims: Vec<(String, IndexedEntry)>) {
        if victims.is_empty() {
            return;
        }
        let mut failed_victims = Vec::new();
        for (entry_key, entry) in victims {
            let entry_dir = root.join(&entry_key);
            match fs::remove_dir_all(&entry_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => failed_victims.push((entry_key, entry)),
            }
        }
        if failed_victims.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        if !state.hydrated {
            return;
        }
        for (entry_key, entry) in failed_victims {
            if !state.entries.contains_key(&entry_key) {
                apply_op(&mut state, PendingIndexOp::Upsert { entry_key, entry });
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn disk_scan_count(&self) -> usize {
        self.state.lock().disk_scan_count
    }

    #[cfg(test)]
    pub(crate) fn tracked_total_bytes(&self) -> Option<u64> {
        let state = self.state.lock();
        state.hydrated.then_some(state.total_bytes)
    }
}

struct HydrationGuard<'a> {
    index: &'a CacheIndex,
    completed: bool,
}

impl Drop for HydrationGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = self.index.state.lock();
            state.hydrating = false;
            state.pending_ops.clear();
            state.pending_prune_max_bytes = None;
            state.pending_protected_keys.clear();
            self.index.hydration_done.notify_all();
        }
    }
}

fn normalized_root_key(root: &Path) -> PathBuf {
    let path = if root.is_absolute() {
        Cow::Borrowed(root)
    } else if let Ok(cwd) = std::env::current_dir() {
        Cow::Owned(cwd.join(root))
    } else {
        Cow::Borrowed(root)
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn install_scanned_entries(state: &mut CacheIndexState, scanned: Vec<(String, IndexedEntry)>) {
    let previous_entries = std::mem::take(&mut state.entries);
    state.lru_order.clear();
    state.total_bytes = 0;

    for (entry_key, mut entry) in scanned {
        if let Some(previous) = previous_entries.get(&entry_key)
            && entry.body_file.is_some()
            && previous.body_file == entry.body_file
        {
            entry.last_used_at_unix_ms = entry
                .last_used_at_unix_ms
                .max(previous.last_used_at_unix_ms);
            entry.last_persisted_touch_unix_ms = entry
                .last_persisted_touch_unix_ms
                .max(previous.last_persisted_touch_unix_ms);
        }
        state.total_bytes = state.total_bytes.saturating_add(entry.total_bytes());
        state
            .lru_order
            .insert((entry.last_used_at_unix_ms, entry_key.clone()));
        state.entries.insert(entry_key, entry);
    }
    #[cfg(test)]
    {
        state.disk_scan_count = state.disk_scan_count.saturating_add(1);
    }
}

fn apply_op(state: &mut CacheIndexState, op: PendingIndexOp) {
    match op {
        PendingIndexOp::Upsert { entry_key, entry } => {
            if let Some(previous) = state.entries.remove(&entry_key) {
                state
                    .lru_order
                    .remove(&(previous.last_used_at_unix_ms, entry_key.clone()));
                state.total_bytes = state.total_bytes.saturating_sub(previous.total_bytes());
            }
            state.total_bytes = state.total_bytes.saturating_add(entry.total_bytes());
            state
                .lru_order
                .insert((entry.last_used_at_unix_ms, entry_key.clone()));
            state.entries.insert(entry_key, entry);
        }
        PendingIndexOp::Touch {
            entry_key,
            body_file,
            last_used_at_unix_ms,
            persisted_meta_bytes,
            claim_persisted,
        } => {
            if let Some(entry) = state.entries.get_mut(&entry_key)
                && entry
                    .body_file
                    .as_deref()
                    .is_none_or(|current| current == body_file)
            {
                let new_last_used = entry.last_used_at_unix_ms.max(last_used_at_unix_ms);
                if new_last_used != entry.last_used_at_unix_ms {
                    state
                        .lru_order
                        .remove(&(entry.last_used_at_unix_ms, entry_key.clone()));
                    entry.last_used_at_unix_ms = new_last_used;
                    state.lru_order.insert((new_last_used, entry_key));
                }
                if claim_persisted {
                    entry.last_persisted_touch_unix_ms =
                        entry.last_persisted_touch_unix_ms.max(last_used_at_unix_ms);
                }
                if let Some(new_meta_bytes) = persisted_meta_bytes {
                    state.total_bytes = state
                        .total_bytes
                        .saturating_sub(entry.meta_bytes)
                        .saturating_add(new_meta_bytes);
                    entry.meta_bytes = new_meta_bytes;
                }
            }
        }
        PendingIndexOp::RollbackTouchPersist {
            entry_key,
            body_file,
            attempted_unix_ms,
            previous_persisted_unix_ms,
        } => {
            if let Some(entry) = state.entries.get_mut(&entry_key)
                && entry
                    .body_file
                    .as_deref()
                    .is_none_or(|current| current == body_file)
                && entry.last_persisted_touch_unix_ms == attempted_unix_ms
            {
                entry.last_persisted_touch_unix_ms = previous_persisted_unix_ms;
            }
        }
        PendingIndexOp::RefreshMeta {
            entry_key,
            body_file,
            last_used_at_unix_ms,
            meta_bytes,
        } => {
            if let Some(entry) = state.entries.get_mut(&entry_key)
                && entry
                    .body_file
                    .as_deref()
                    .is_none_or(|current| current == body_file)
            {
                if entry.last_used_at_unix_ms != last_used_at_unix_ms {
                    state
                        .lru_order
                        .remove(&(entry.last_used_at_unix_ms, entry_key.clone()));
                    entry.last_used_at_unix_ms = last_used_at_unix_ms;
                    state.lru_order.insert((last_used_at_unix_ms, entry_key));
                }
                state.total_bytes = state
                    .total_bytes
                    .saturating_sub(entry.meta_bytes)
                    .saturating_add(meta_bytes);
                entry.meta_bytes = meta_bytes;
                entry.last_persisted_touch_unix_ms = last_used_at_unix_ms;
            }
        }
        PendingIndexOp::MarkUnreadable { entry_key } => {
            if let Some(entry) = state.entries.get_mut(&entry_key) {
                if entry.last_used_at_unix_ms != 0 {
                    state
                        .lru_order
                        .remove(&(entry.last_used_at_unix_ms, entry_key.clone()));
                    entry.last_used_at_unix_ms = 0;
                    state.lru_order.insert((0, entry_key));
                }
                state.total_bytes = state.total_bytes.saturating_sub(entry.meta_bytes);
                entry.meta_bytes = 0;
                entry.last_persisted_touch_unix_ms = 0;
                entry.body_file = None;
            }
        }
        PendingIndexOp::Remove { entry_key } => {
            if let Some(previous) = state.entries.remove(&entry_key) {
                state
                    .lru_order
                    .remove(&(previous.last_used_at_unix_ms, entry_key));
                state.total_bytes = state.total_bytes.saturating_sub(previous.total_bytes());
            }
        }
        PendingIndexOp::Clear => {
            state.entries.clear();
            state.lru_order.clear();
            state.total_bytes = 0;
        }
    }
}

fn pop_eviction_victims_single_protected(
    state: &mut CacheIndexState,
    max_bytes: u64,
    protected_key: &str,
) -> Vec<(String, IndexedEntry)> {
    let mut victims = Vec::new();
    let mut skipped_protected = None;
    while state.total_bytes > max_bytes {
        let Some((last_used, entry_key)) = state.lru_order.pop_first() else {
            break;
        };
        if entry_key == protected_key {
            skipped_protected = Some((last_used, entry_key));
            continue;
        }
        if let Some(entry) = state.entries.remove(&entry_key) {
            state.total_bytes = state.total_bytes.saturating_sub(entry.total_bytes());
            victims.push((entry_key, entry));
        }
    }
    if let Some(protected) = skipped_protected {
        state.lru_order.insert(protected);
    }
    victims
}

fn pop_eviction_victims(
    state: &mut CacheIndexState,
    max_bytes: u64,
    protected_keys: &FxHashSet<String>,
) -> Vec<(String, IndexedEntry)> {
    let mut victims = Vec::new();
    let mut skipped_protected = Vec::new();
    while state.total_bytes > max_bytes {
        let Some((last_used, entry_key)) = state.lru_order.pop_first() else {
            break;
        };
        if protected_keys.contains(&entry_key) {
            skipped_protected.push((last_used, entry_key));
            continue;
        }
        if let Some(entry) = state.entries.remove(&entry_key) {
            state.total_bytes = state.total_bytes.saturating_sub(entry.total_bytes());
            victims.push((entry_key, entry));
        }
    }
    for protected in skipped_protected {
        state.lru_order.insert(protected);
    }
    victims
}

fn scan_cache_entries_on_disk(root: &Path) -> Vec<(String, IndexedEntry)> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| scan_cache_entry_dir(&entry))
        .collect()
}

fn scan_cache_entry_dir(entry: &fs::DirEntry) -> Option<(String, IndexedEntry)> {
    let entry_key = entry.file_name().to_str()?.to_owned();
    if !entry_key.ends_with(".entry") {
        return None;
    }
    // DirEntry::file_type does not follow symlinks on supported platforms.
    if !entry
        .file_type()
        .ok()
        .is_some_and(|file_type| file_type.is_dir())
    {
        return None;
    }
    let entry_dir = entry.path();
    let (meta_bytes, non_meta_bytes) = directory_size_breakdown(&entry_dir);
    let (last_used_at_unix_ms, body_file) = read_metadata_file(&entry_dir.join(META_FILE))
        .ok()
        .map(|metadata| (metadata.last_used_at_unix_ms, Some(metadata.body_file)))
        .unwrap_or((0, None));
    Some((
        entry_key,
        IndexedEntry {
            last_used_at_unix_ms,
            last_persisted_touch_unix_ms: last_used_at_unix_ms,
            meta_bytes,
            non_meta_bytes,
            body_file,
        },
    ))
}

fn directory_size_breakdown(path: &Path) -> (u64, u64) {
    let Ok(entries) = fs::read_dir(path) else {
        return (0, 0);
    };
    let mut meta_bytes = 0u64;
    let mut non_meta_bytes = 0u64;
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        if entry.file_name() == META_FILE {
            meta_bytes = meta_bytes.saturating_add(metadata.len());
        } else {
            non_meta_bytes = non_meta_bytes.saturating_add(metadata.len());
        }
    }
    (meta_bytes, non_meta_bytes)
}
