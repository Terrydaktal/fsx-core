//! Physical size listings need full metadata only for the displayed entries.
use super::{
    Aggregate, HardlinkMode, HardlinkSet, ScanRequest, TopLevelScanSnapshot,
    add_metadata_to_aggregate, include_hardlink_size, merge_aggregate, metadata_snapshot,
    record_scan_error,
};
use crate::scan::{discovery::scan_pending, walk};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct Totals {
    child: Aggregate,
    // The root deduplicates across siblings, so its contribution can differ.
    root: Aggregate,
}

struct Bucket {
    totals: Mutex<Totals>,
    seen: OnceLock<Box<HardlinkSet>>,
}

struct Dir {
    path: PathBuf,
    bucket: usize,
    depth: usize,
}

pub(super) fn listing(
    request: &ScanRequest,
    root: &Path,
    mut total: Aggregate,
) -> TopLevelScanSnapshot {
    let limit = request.max_depth.unwrap_or(usize::MAX);
    let errors = AtomicU64::new(0);
    let seen =
        (request.hardlinks == HardlinkMode::DeduplicateCandidates).then(HardlinkSet::default);
    let visible =
        |name: &std::ffi::OsStr| request.show_hidden || !name.as_encoded_bytes().starts_with(b".");
    let pool = crate::scan::wide::WidePool::new(request.threads);
    let mut buckets = Vec::new();
    let mut pending = Vec::new();
    let entries = if limit > 0 {
        pool.visible(root, request, &errors)
    } else {
        Vec::new()
    };
    for (name, meta) in &entries {
        let snapshot = metadata_snapshot(meta);
        let include = include_hardlink_size(&snapshot, request.hardlinks, seen.as_ref());
        add_metadata_to_aggregate(&mut total, &snapshot, request, true, include);
        if meta.is_dir() {
            if limit > 1 {
                pending.push(Dir {
                    path: root.join(name),
                    bucket: buckets.len(),
                    depth: 1,
                });
            }
            let mut totals = Totals::default();
            add_metadata_to_aggregate(&mut totals.child, &snapshot, request, false, true);
            buckets.push((
                name.clone(),
                Bucket {
                    totals: Mutex::new(totals),
                    seen: OnceLock::new(),
                },
            ));
        }
    }

    let visit = |dir: &Dir, pending: &mut Vec<Dir>| {
        let bucket = &buckets[dir.bucket].1;
        let account = |entry: &walk::Entry<'_>, delta: &mut Totals, pending: &mut Vec<Dir>| {
            if !visible(entry.name) {
                return;
            }
            let Ok((meta, _)) = entry.metadata() else {
                record_scan_error(&errors);
                return;
            };
            if meta.kind.is_dir() && dir.depth + 1 < limit {
                pending.push(Dir {
                    path: entry.path(),
                    bucket: dir.bucket,
                    depth: dir.depth + 1,
                });
            }
            let local = (seen.is_some() && !meta.kind.is_dir() && meta.is_hardlink_candidate())
                .then(|| bucket.seen.get_or_init(Box::default).as_ref());
            let child_size = include_hardlink_size(&meta, request.hardlinks, local);
            let root_size = include_hardlink_size(&meta, request.hardlinks, seen.as_ref());
            add_metadata_to_aggregate(&mut delta.child, &meta, request, true, child_size);
            add_metadata_to_aggregate(&mut delta.root, &meta, request, true, root_size);
        };
        let publish = |delta: Totals| {
            let mut totals = bucket.totals.lock().unwrap_or_else(|err| err.into_inner());
            merge_aggregate(&mut totals.child, &delta.child);
            merge_aggregate(&mut totals.root, &delta.root);
        };
        let mut delta = Totals::default();
        if crate::scan::wide::read_directory(
            &dir.path, &pool, pending, &mut delta, account, publish,
        )
        .is_err()
        {
            record_scan_error(&errors);
        }
        publish(delta);
    };
    scan_pending(pending, request.threads, 2, |_| false, || &visit);
    let mut children = std::collections::HashMap::with_capacity(buckets.len());
    let mut overflowed = false;
    for (name, bucket) in buckets {
        let sums = bucket
            .totals
            .into_inner()
            .unwrap_or_else(|err| err.into_inner());
        merge_aggregate(&mut total, &sums.root);
        overflowed |= sums.child.overflowed;
        children.insert(name, sums.child);
    }
    let errors = errors.load(Ordering::Relaxed);
    TopLevelScanSnapshot {
        overflowed: overflowed || total.overflowed,
        root: total,
        children,
        complete: errors == 0,
        errors,
        top_entries: Some(entries),
    }
}
