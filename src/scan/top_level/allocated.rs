//! Physical size listings need full metadata only for the displayed entries.
use super::{
    Aggregate, HardlinkMode, HardlinkSet, ScanRequest, TopLevelScanSnapshot,
    add_metadata_to_aggregate, include_hardlink_size, merge_aggregate, metadata_snapshot,
    record_scan_error,
};
use crate::scan::{discovery::scan_pending, walk};
use rayon::prelude::*;
use std::ffi::CStr;
use std::os::fd::AsFd;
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

// Keep small directories allocation-free. For wide ones, reuse a packed
// buffer of NUL-terminated names while the directory descriptor stays open.
const INLINE: usize = 1024;
const BATCH: usize = 8192;
const CHUNK: usize = 256;

fn read_directory(
    dir: &Dir,
    parallel: bool,
    pending: &mut Vec<Dir>,
    account: impl Fn(&walk::Entry<'_>, &mut Totals, &mut Vec<Dir>) + Sync,
    publish: impl Fn(Totals) + Sync,
) -> std::io::Result<()> {
    let fd = walk::open_directory(&dir.path)?;
    let mut delta = Totals::default();
    let mut buffer = [std::mem::MaybeUninit::uninit(); 16384];
    let mut reader = rustix::fs::RawDir::new(&fd, &mut buffer);
    let mut names = Vec::new();
    let mut offsets = Vec::new();
    let mut count = 0;
    let mut result = Ok(());
    loop {
        let mut done = true;
        while let Some(record) = reader.next() {
            let record = match record {
                Ok(record) => record,
                Err(err) => {
                    result = Err(err.into());
                    break;
                }
            };
            let name = record.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            if !parallel || count < INLINE {
                count += 1;
                account(
                    &walk::Entry::for_metadata(&dir.path, fd.as_fd(), name),
                    &mut delta,
                    pending,
                );
                continue;
            }
            let start = names.len();
            names.extend_from_slice(name.to_bytes_with_nul());
            offsets.push(start..names.len());
            if offsets.len() == BATCH {
                done = false;
                break;
            }
        }
        if !offsets.is_empty() {
            let groups: Vec<_> = offsets
                .par_chunks(CHUNK)
                .map(|chunk| {
                    let mut children = Vec::new();
                    let mut partial = Totals::default();
                    for range in chunk {
                        let name = CStr::from_bytes_with_nul(&names[range.clone()]).unwrap();
                        account(
                            &walk::Entry::for_metadata(&dir.path, fd.as_fd(), name),
                            &mut partial,
                            &mut children,
                        );
                    }
                    publish(partial);
                    children
                })
                .collect();
            pending.extend(groups.into_iter().flatten());
            offsets.clear();
            names.clear();
        }
        if done {
            break;
        }
    }
    publish(delta);
    result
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
    let mut entries = Vec::new();
    let mut buckets = Vec::new();
    let mut pending = Vec::new();
    if limit > 0
        && walk::read_for_metadata(root, |entry| {
            if !visible(entry.name) {
                return Ok(walk::Action::Skip);
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                record_scan_error(&errors);
                return Ok(walk::Action::Skip);
            };
            let snapshot = metadata_snapshot(&meta);
            let include = include_hardlink_size(&snapshot, request.hardlinks, seen.as_ref());
            add_metadata_to_aggregate(&mut total, &snapshot, request, true, include);
            if meta.is_dir() {
                if limit > 1 {
                    pending.push(Dir {
                        path,
                        bucket: buckets.len(),
                        depth: 1,
                    });
                }
                let mut totals = Totals::default();
                add_metadata_to_aggregate(&mut totals.child, &snapshot, request, false, true);
                buckets.push((
                    entry.name.to_owned(),
                    Bucket {
                        totals: Mutex::new(totals),
                        seen: OnceLock::new(),
                    },
                ));
            }
            entries.push((entry.name.to_owned(), meta));
            Ok(walk::Action::Visit)
        })
        .is_err()
    {
        record_scan_error(&errors);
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
        let parallel = request.threads > 1 && rayon::current_thread_index().is_some();
        if read_directory(dir, parallel, pending, account, publish).is_err() {
            record_scan_error(&errors);
        }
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
