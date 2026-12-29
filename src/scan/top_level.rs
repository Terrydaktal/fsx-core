use super::hardlinks::HardlinkSet;
use super::{
    Aggregate, HardlinkMode, ScanRequest, SizeMode, SymlinkMode, TopLevelScanSnapshot,
    add_entry_to_aggregate, add_metadata_to_aggregate, include_hardlink_size, merge_aggregate,
    record_scan_error, register_directory_identity, root_metadata, scan_parallelism,
};
use crate::metadata::{EntryKind, HardlinkKey, metadata_snapshot};
use jwalk::WalkDirGeneric;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(any(target_os = "linux", target_os = "android"))]
mod allocated;

#[cfg(test)]
mod tests;

pub(super) enum ChildScope {
    All,
    Directories,
}

struct Bucket {
    name: Arc<OsStr>,
    total: Mutex<Aggregate>,
    published: AtomicBool,
    // The sharded set is large; reserve it only for children that actually
    // contain a multi-link candidate, not in every directory bucket.
    seen: OnceLock<Box<HardlinkSet>>,
}

#[derive(Default)]
struct Registry {
    ids: HashMap<Arc<OsStr>, usize>,
    buckets: Vec<Bucket>,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registry")
            .field("buckets", &self.buckets.len())
            .finish()
    }
}

impl Registry {
    fn publish(&self, id: usize, value: &Aggregate) {
        let bucket = &self.buckets[id];
        let mut total = bucket
            .total
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        merge_aggregate(&mut total, value);
        bucket.published.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Default, Debug)]
struct Branch {
    registry: Option<Arc<Registry>>,
    bucket: Option<usize>,
}

// Each worker accumulates independently. Child slots are capped so a wide
// directory cannot multiply retained child maps by every worker indefinitely.
const CHILD_REDUCTION_LIMIT: usize = 128;

#[derive(Default)]
struct Reduction {
    root: Aggregate,
    children: HashMap<usize, Aggregate>,
}

impl Reduction {
    fn add(&mut self, registry: &Registry, root: &Aggregate, child: Option<(usize, &Aggregate)>) {
        merge_aggregate(&mut self.root, root);
        if let Some((id, value)) = child {
            if self.children.len() == CHILD_REDUCTION_LIMIT && !self.children.contains_key(&id) {
                self.flush(registry);
            }
            merge_aggregate(self.children.entry(id).or_default(), value);
        }
    }

    fn flush(&mut self, registry: &Registry) {
        for (id, value) in self.children.drain() {
            registry.publish(id, &value);
        }
    }
}

pub(super) fn scan(
    request: &ScanRequest,
    retain_metadata: bool,
    child_scope: ChildScope,
    prepared_root_metadata: Option<&std::fs::Metadata>,
) -> TopLevelScanSnapshot {
    let root = crate::path::full_path(&request.root);
    let owned_metadata = prepared_root_metadata
        .is_none()
        .then(|| root_metadata(&root, request.symlinks).ok())
        .flatten();
    let metadata = prepared_root_metadata.or(owned_metadata.as_ref());
    let mut root_total = Aggregate::default();
    if let Some(metadata) = metadata {
        let snapshot = metadata_snapshot(metadata);
        add_metadata_to_aggregate(&mut root_total, &snapshot, request, false, true);
        if request.symlinks == SymlinkMode::DoNotFollow && metadata.file_type().is_symlink() {
            return TopLevelScanSnapshot {
                root: root_total,
                ..TopLevelScanSnapshot::default()
            };
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if matches!(child_scope, ChildScope::Directories)
            && request.size_mode == SizeMode::Allocated
            && request.symlinks == SymlinkMode::DoNotFollow
            && metadata.is_dir()
        {
            return allocated::listing(request, &root, root_total);
        }
    }

    let errors = Arc::new(AtomicU64::new(0));
    let registry = Arc::new(OnceLock::<Arc<Registry>>::new());
    let top_entries = Arc::new(Mutex::new(Vec::new()));
    let dedupe = request.size_mode != SizeMode::None
        && request.hardlinks == HardlinkMode::DeduplicateCandidates;
    let root_seen = dedupe.then(|| Arc::new(HardlinkSet::default()));
    let followed_dirs = (request.symlinks == SymlinkMode::Follow)
        .then(|| Arc::new(Mutex::new(HashSet::<HardlinkKey>::new())));
    if let (Some(metadata), Some(seen)) = (metadata, followed_dirs.as_deref())
        && metadata.is_dir()
    {
        register_directory_identity(&metadata_snapshot(metadata), seen);
    }
    // This is bounded independently of an explicit very large thread override.
    let reductions: Arc<Vec<Mutex<Reduction>>> = Arc::new(
        (0..request.threads.clamp(1, 32))
            .map(|_| Mutex::default())
            .collect(),
    );
    let callback_registry = Arc::clone(&registry);
    let callback_entries = Arc::clone(&top_entries);
    let callback_errors = Arc::clone(&errors);
    let callback_reductions = Arc::clone(&reductions);
    let callback_request = request.clone();
    let walker = WalkDirGeneric::<(Branch, ())>::new(&root)
        .sort(request.symlinks == SymlinkMode::Follow)
        .skip_hidden(!request.show_hidden)
        .follow_links(request.symlinks == SymlinkMode::Follow)
        .max_depth(request.max_depth.unwrap_or(usize::MAX))
        .parallelism(scan_parallelism(request))
        .process_read_dir(move |depth, path, branch, children| {
            let Some(depth) = depth else { return };
            if depth == 0 {
                let mut value = Registry::default();
                for child in children.iter().filter_map(|child| child.as_ref().ok()) {
                    if matches!(child_scope, ChildScope::All) || child.file_type().is_dir() {
                        let name: Arc<OsStr> = Arc::from(child.file_name());
                        let id = value.buckets.len();
                        value.ids.insert(Arc::clone(&name), id);
                        value.buckets.push(Bucket {
                            name,
                            total: Mutex::default(),
                            published: AtomicBool::new(false),
                            seen: OnceLock::new(),
                        });
                    }
                }
                let value = Arc::new(value);
                let _ = callback_registry.set(Arc::clone(&value));
                branch.registry = Some(value);
            } else if depth == 1 {
                // jwalk clones one parent branch state for all children. Resolve
                // each top-level directory once, then descendants inherit its
                // numeric ID without reconstructing any path/name or hashing.
                branch.bucket = branch.registry.as_ref().and_then(|registry| {
                    path.file_name()
                        .and_then(|name| registry.ids.get(name).copied())
                });
            }
            let Some(registry) = branch.registry.as_ref() else {
                record_scan_error(&callback_errors);
                return;
            };
            if depth != 0 && branch.bucket.is_none() {
                record_scan_error(&callback_errors);
                return;
            }
            let descendant = branch.bucket.map(|id| &registry.buckets[id]);
            if let Some(bucket) = descendant {
                bucket.published.store(true, Ordering::Relaxed);
            }
            let mut root_delta = Aggregate::default();
            let mut child_delta = Aggregate::default();
            let mut immediate = Vec::new();
            let mut entries = Vec::with_capacity(if depth == 0 && retain_metadata {
                children.len()
            } else {
                0
            });
            for child in children.iter_mut().filter_map(|child| child.as_mut().ok()) {
                let mut metadata = None;
                if depth == 0 && retain_metadata {
                    match child.metadata() {
                        Ok(value) => {
                            metadata = Some(metadata_snapshot(&value));
                            entries.push((child.file_name().to_os_string(), value));
                        }
                        Err(_) => {
                            record_scan_error(&callback_errors);
                            continue;
                        }
                    }
                }
                if child.file_type().is_dir()
                    && let Some(seen) = followed_dirs.as_deref()
                {
                    let value =
                        match metadata.take().map(Ok).unwrap_or_else(|| {
                            child.metadata().map(|value| metadata_snapshot(&value))
                        }) {
                            Ok(value) => value,
                            Err(_) => {
                                record_scan_error(&callback_errors);
                                child.read_children_path = None;
                                continue;
                            }
                        };
                    if !register_directory_identity(&value, seen) {
                        child.read_children_path = None;
                        continue;
                    }
                    metadata = Some(value);
                }
                if callback_request.size_mode != SizeMode::None && metadata.is_none() {
                    match child.metadata() {
                        Ok(value) => metadata = Some(metadata_snapshot(&value)),
                        Err(_) => {
                            record_scan_error(&callback_errors);
                            continue;
                        }
                    }
                }
                let kind = metadata
                    .as_ref()
                    .map(|value| value.kind)
                    .unwrap_or_else(|| EntryKind::from_file_type(child.file_type()));
                let root_includes_size = metadata.as_ref().is_some_and(|metadata| {
                    include_hardlink_size(
                        metadata,
                        callback_request.hardlinks,
                        root_seen.as_deref(),
                    )
                });
                add_entry_to_aggregate(
                    &mut root_delta,
                    kind,
                    metadata.as_ref(),
                    &callback_request,
                    true,
                    root_includes_size,
                );
                let child_includes_size = if depth == 0 {
                    metadata.is_some()
                } else {
                    metadata.as_ref().is_some_and(|metadata| {
                        let seen = (dedupe
                            && metadata.kind != EntryKind::Directory
                            && metadata.is_hardlink_candidate())
                        .then(|| descendant.unwrap().seen.get_or_init(Box::default).as_ref());
                        include_hardlink_size(metadata, callback_request.hardlinks, seen)
                    })
                };
                if depth == 0 {
                    if let Some(id) = registry.ids.get(child.file_name()).copied() {
                        let mut value = Aggregate::default();
                        add_entry_to_aggregate(
                            &mut value,
                            kind,
                            metadata.as_ref(),
                            &callback_request,
                            false,
                            child_includes_size,
                        );
                        immediate.push((id, value));
                    }
                } else {
                    add_entry_to_aggregate(
                        &mut child_delta,
                        kind,
                        metadata.as_ref(),
                        &callback_request,
                        true,
                        child_includes_size,
                    );
                }
            }
            if depth == 0 {
                if retain_metadata {
                    *callback_entries
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = entries;
                }
                for (id, value) in immediate {
                    registry.publish(id, &value);
                }
            }
            let slot = rayon::current_thread_index().unwrap_or(0) % callback_reductions.len();
            callback_reductions[slot]
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .add(
                    registry,
                    &root_delta,
                    branch.bucket.map(|id| (id, &child_delta)),
                );
        });
    for result in walker {
        match result {
            Ok(entry) if entry.read_children_error.is_some() => record_scan_error(&errors),
            Err(_) => record_scan_error(&errors),
            _ => {}
        }
    }
    let mut children = HashMap::<OsString, Aggregate>::new();
    for reduction in reductions.iter() {
        let mut reduction = reduction.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(registry) = registry.get() {
            reduction.flush(registry);
        }
        merge_aggregate(&mut root_total, &reduction.root);
    }
    if let Some(registry) = registry.get() {
        children.reserve(registry.buckets.len());
        for bucket in &registry.buckets {
            if bucket.published.load(Ordering::Relaxed) {
                children.insert(
                    bucket.name.to_os_string(),
                    bucket
                        .total
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone(),
                );
            }
        }
    }
    let error_count = errors.load(Ordering::Relaxed);
    let overflowed = root_total.overflowed || children.values().any(|value| value.overflowed);
    let top_entries = retain_metadata.then(|| {
        std::mem::take(
            &mut *top_entries
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    });
    TopLevelScanSnapshot {
        root: root_total,
        children,
        complete: error_count == 0,
        errors: error_count,
        overflowed,
        top_entries,
    }
}
