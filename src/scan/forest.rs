//! Totals for a forest of overlapping physical directory requests.
//! Keep the owner on each pending directory; do not look up or lock every
//! ancestor per entry. Ordinary bytes fold postorder, links union by inode.
use super::{
    Aggregate, EntryKind, HardlinkKey, HardlinkMode, ScanRequest, SizeMode, add_entry_to_aggregate,
    merge_aggregate, walk,
};
use crate::hierarchy::PathRequests;
use crate::overflow::checked_add_u64;
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Listing counts every name. Payload counts regular names and logical bytes;
/// neither mode follows symlinks. Directory counts include the requested root.
#[derive(Clone, Copy)]
pub enum Measure {
    Listing {
        sizes: bool,
        counts: bool,
        deduplicate: bool,
    },
    Payload,
    /// Count regular names only; do not stat files on typed filesystems.
    RegularCounts,
}

impl Measure {
    fn request(self) -> ScanRequest {
        let (size_mode, counts, dedup) = match self {
            Self::Listing {
                sizes,
                counts,
                deduplicate,
            } => (
                if sizes {
                    SizeMode::Allocated
                } else {
                    SizeMode::None
                },
                counts,
                deduplicate,
            ),
            Self::Payload => (SizeMode::Logical, true, false),
            Self::RegularCounts => (SizeMode::None, true, false),
        };
        ScanRequest {
            size_mode,
            count_files: counts,
            count_dirs: counts,
            hardlinks: if dedup {
                HardlinkMode::DeduplicateCandidates
            } else {
                HardlinkMode::CountEveryEntry
            },
            ..Default::default()
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct Measurement {
    pub total: Aggregate,
    pub errors: u64,
}

impl Measurement {
    pub fn complete(&self) -> bool {
        self.errors == 0 && !self.total.overflowed
    }
}

#[derive(Default)]
struct Bucket {
    measurement: Measurement,
    links: HashMap<HardlinkKey, u64>,
    link_bytes: u64,
    reached: bool,
}

impl Bucket {
    fn merge(&mut self, mut other: Self) {
        merge_aggregate(&mut self.measurement.total, &other.measurement.total);
        self.measurement.errors = self
            .measurement
            .errors
            .saturating_add(other.measurement.errors);
        self.reached |= other.reached;
        if other.links.len() > self.links.len() {
            std::mem::swap(&mut self.links, &mut other.links);
            std::mem::swap(&mut self.link_bytes, &mut other.link_bytes);
        }
        for (key, bytes) in other.links {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.links.entry(key) {
                entry.insert(bytes);
                self.measurement.total.overflowed |= checked_add_u64(&mut self.link_bytes, bytes);
            }
        }
    }
}

struct Task {
    dir: PathBuf,
    scope: usize,
    bytes: u64,
}

fn start(dir: &Path, scope: usize, policy: &ScanRequest, bucket: &Mutex<Bucket>) -> Option<Task> {
    let mut bytes = 0;
    if policy.size_mode == SizeMode::Allocated {
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() => bytes = crate::allocated_size(&meta),
            _ => {
                let mut slot = bucket.lock().unwrap();
                slot.reached = true;
                slot.measurement.errors = 1;
                return None;
            }
        }
    }
    Some(Task {
        dir: dir.to_owned(),
        scope,
        bytes,
    })
}

/// Results use the exact order of PathRequests::paths. The filter only applies
/// to non-directories; traversal is independent of file selection.
pub fn measure(
    requests: &PathRequests,
    mode: Measure,
    mut workers: impl FnMut(&Path) -> usize,
    include: impl Fn(&Path, &OsStr) -> bool + Sync,
) -> Vec<Measurement> {
    let policy = mode.request();
    let buckets: Vec<_> = (0..requests.len())
        .map(|_| Mutex::<Bucket>::default())
        .collect();
    let visit = |task: &Task, pending: &mut Vec<Task>| {
        let mut delta = Bucket {
            reached: true,
            ..Default::default()
        };
        let total = &mut delta.measurement.total;
        total.dirs = u64::from(policy.count_dirs);
        total.allocated_size = task.bytes;
        let mut account = |entry: &walk::Entry<'_>| {
            let need_meta = match mode {
                Measure::Payload => {
                    !matches!(entry.kind, EntryKind::Symlink | EntryKind::Directory)
                }
                Measure::Listing { sizes, .. } => sizes,
                Measure::RegularCounts => false,
            };
            let metadata = if need_meta {
                match entry.metadata() {
                    Ok((m, _)) => Some(m),
                    Err(_) => {
                        if matches!(mode, Measure::Payload)
                            && entry.kind.is_file()
                            && include(&task.dir, entry.name)
                        {
                            add_entry_to_aggregate(total, entry.kind, None, &policy, true, false);
                        }
                        delta.measurement.errors = delta.measurement.errors.saturating_add(1);
                        return Ok(walk::Action::Skip);
                    }
                }
            } else {
                None
            };
            let kind = metadata.as_ref().map_or(entry.kind, |m| m.kind);
            if kind.is_dir() {
                let path = entry.path();
                let scope = if requests.len() > 1 {
                    requests.id(&path).unwrap_or(task.scope)
                } else {
                    task.scope
                };
                let bytes = if policy.size_mode == SizeMode::Allocated {
                    metadata.as_ref().map_or(0, |m| m.allocated_size)
                } else {
                    0
                };
                pending.push(Task {
                    dir: path,
                    scope,
                    bytes,
                });
            } else if (matches!(mode, Measure::Listing { .. }) || kind.is_file())
                && include(&task.dir, entry.name)
            {
                let mut charge = true;
                if policy.hardlinks == HardlinkMode::DeduplicateCandidates
                    && let Some(m) = &metadata
                    && m.is_hardlink_candidate()
                    && let Some(key) = m.hardlink_key()
                {
                    if let std::collections::hash_map::Entry::Vacant(entry) = delta.links.entry(key)
                    {
                        entry.insert(m.allocated_size);
                        total.overflowed |=
                            checked_add_u64(&mut delta.link_bytes, m.allocated_size);
                    }
                    charge = false;
                }
                add_entry_to_aggregate(total, kind, metadata.as_ref(), &policy, true, charge);
            }
            Ok(walk::Action::Visit)
        };
        let read = if policy.size_mode == SizeMode::None {
            walk::read(&task.dir, None, &mut account)
        } else {
            walk::read_for_metadata(&task.dir, &mut account)
        };
        if !matches!(read, Ok(true)) {
            delta.measurement.errors = delta.measurement.errors.saturating_add(1);
        }
        buckets[task.scope].lock().unwrap().merge(delta);
    };

    // Combine skinny independent roots by budget. A worker pool is only built
    // if a budget's frontier becomes wide enough to split.
    let mut frontiers = BTreeMap::<usize, Vec<Task>>::new();
    for (id, root) in requests.roots() {
        if let Some(task) = start(root, id, &policy, &buckets[id]) {
            frontiers
                .entry(workers(root).clamp(1, rayon::max_num_threads()))
                .or_default()
                .push(task);
        }
    }
    for (threads, pending) in frontiers {
        crate::discovery::scan_pending(pending, threads, 16, |_| false, || &visit);
    }

    // A child of a search-only parent can still be listed by name. Do not
    // graft its bytes onto the incomplete result for the parent.
    let mut detached = vec![false; requests.len()];
    for (id, path) in requests.paths() {
        if !buckets[id].lock().unwrap().reached {
            detached[id] = true;
            if let Some(task) = start(path, id, &policy, &buckets[id]) {
                crate::discovery::adaptive_tasks(
                    task,
                    workers(path).clamp(1, rayon::max_num_threads()),
                    |_| false,
                    visit,
                );
            }
        }
    }
    let mut buckets: Vec<_> = buckets
        .into_iter()
        .map(|b| b.into_inner().unwrap())
        .collect();
    let mut results = vec![Measurement::default(); requests.len()];
    for (id, _) in requests.paths().rev() {
        let bucket = std::mem::take(&mut buckets[id]);
        let mut result = bucket.measurement.clone();
        result.total.overflowed |=
            checked_add_u64(&mut result.total.allocated_size, bucket.link_bytes);
        results[id] = result;
        if !detached[id]
            && let Some(parent) = requests.parent(id)
        {
            buckets[parent].merge(bucket);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn overlapping_requests_match_independent_physical_listings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for i in 0..16 {
            fs::create_dir_all(root.join(format!("{i}/child"))).unwrap();
        }
        fs::write(root.join("0/file"), b"some data").unwrap();
        for alias in ["0/child/also", "1/child/.hidden", "10/another"] {
            fs::hard_link(root.join("0/file"), root.join(alias)).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root, root.join("0/loop")).unwrap();
        let requests =
            PathRequests::new(["", "0", "0/child", "1", "1", "10"].map(|p| root.join(p)));
        for threads in [1, 8] {
            for (sizes, counts, deduplicate) in [
                (true, true, true),
                (true, false, false),
                (false, true, true),
            ] {
                let mode = Measure::Listing {
                    sizes,
                    counts,
                    deduplicate,
                };
                let totals = measure(&requests, mode, |_| threads, |_, _| true);
                for (id, path) in requests.paths() {
                    assert!(totals[id].complete());
                    let mut expected = crate::scan::scan_top_level(&ScanRequest {
                        root: path.into(),
                        ..mode.request()
                    })
                    .root;
                    expected.dirs += u64::from(counts);
                    assert_eq!(totals[id].total, expected, "{path:?}");
                }
            }
            let totals = measure(
                &requests,
                Measure::Payload,
                |_| threads,
                |_, name| name != "another",
            );
            assert_eq!(
                (
                    totals[0].total.files,
                    totals[0].total.dirs,
                    totals[0].total.logical_size
                ),
                (3, 33, 27)
            );
            assert_eq!(
                totals[requests.id(&root.join("1")).unwrap()]
                    .total
                    .logical_size,
                9
            );
            let counts = measure(
                &requests,
                Measure::RegularCounts,
                |_| threads,
                |_, name| name != "another",
            );
            for (count, payload) in counts.iter().zip(totals) {
                assert_eq!(count.total.files, payload.total.files);
                assert_eq!(count.total.dirs, payload.total.dirs);
                assert_eq!(count.total.logical_size, 0);
            }
        }
    }

    #[test]
    fn missing_requests_do_not_poison_a_successful_parent() {
        let temp = tempfile::tempdir().unwrap();
        let requests = PathRequests::new([temp.path().into(), temp.path().join("missing")]);
        let totals = measure(&requests, Measure::Payload, |_| 1, |_, _| true);
        assert!(totals[0].complete());
        assert!(!totals[1].complete());
        assert_eq!(totals[0].total.dirs, 1);
    }
}
