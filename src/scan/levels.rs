//! Physical listings retain directory totals and metadata only through the
//! render depth. Deeper directories contribute directly to the last bucket.
use super::*;

mod selected;
pub use selected::{SelectedEntry, Selection, scan_selected};
pub(super) use selected::{immediate, snapshot};

pub struct DirectoryListing<T = (OsString, std::fs::Metadata)> {
    pub totals: HashMap<PathBuf, Aggregate>,
    pub children: HashMap<PathBuf, Vec<T>>,
}

impl<T> Default for DirectoryListing<T> {
    fn default() -> Self {
        Self {
            totals: HashMap::new(),
            children: HashMap::new(),
        }
    }
}

type Row<T> = (usize, PathBuf, Arc<Bucket>, Vec<T>);

impl<T> DirectoryListing<T> {
    fn from_rows(mut rows: Vec<Row<T>>, aggregate: bool) -> Self {
        if aggregate {
            rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.0));
        }
        let mut result = Self::default();
        for (_, path, bucket, children) in rows {
            if !aggregate {
                if !children.is_empty() {
                    result.children.insert(path, children);
                }
                continue;
            }
            if !children.is_empty() {
                result.children.insert(path.clone(), children);
            }
            let mut totals = bucket.totals.lock().unwrap().clone();
            if let Some(parent) = &bucket.parent {
                merge_aggregate(&mut parent.totals.lock().unwrap(), &totals);
            }
            // Candidate bytes have already been charged to every ancestor.
            merge_aggregate(&mut totals, &bucket.linked_bytes.lock().unwrap());
            result.totals.insert(path, totals);
        }
        result
    }
}

#[derive(Default)]
struct Bucket {
    parent: Option<Arc<Bucket>>,
    totals: Mutex<Aggregate>,
    links: OnceLock<Box<HardlinkSet>>,
    linked_bytes: Mutex<Aggregate>,
}

struct Task {
    path: PathBuf,
    depth: usize,
    bucket: Arc<Bucket>,
}

impl Task {
    /// Keep one bucket per retained directory. Below the display depth
    /// bytes and counts feed the last visible ancestor without new maps.
    fn account(
        &self,
        direct: &mut Aggregate,
        request: &ScanRequest,
        visible: bool,
        name: &std::ffi::OsStr,
        kind: EntryKind,
        metadata: Option<&MetadataSnapshot>,
    ) -> Option<Task> {
        let child = if kind.is_dir() {
            let bucket = if visible {
                let mut own = Aggregate::default();
                add_entry_to_aggregate(&mut own, kind, metadata, request, false, true);
                Arc::new(Bucket {
                    parent: Some(self.bucket.clone()),
                    totals: Mutex::new(own),
                    ..Default::default()
                })
            } else {
                self.bucket.clone()
            };
            Some(Task {
                path: self.path.join(name),
                depth: self.depth + 1,
                bucket,
            })
        } else {
            None
        };
        let candidate = request.hardlinks == HardlinkMode::DeduplicateCandidates
            && request.size_mode != SizeMode::None
            && !kind.is_dir()
            && metadata.is_some_and(MetadataSnapshot::is_hardlink_candidate);
        add_entry_to_aggregate(
            direct,
            kind,
            metadata,
            request,
            true,
            !candidate && !(visible && kind.is_dir()),
        );
        if candidate {
            // A shared inode contributes once to each visible ancestor,
            // independently of which sibling happens to finish first.
            let meta = metadata.unwrap();
            let mut ancestor = Some(&*self.bucket);
            while let Some(bucket) = ancestor {
                let seen = bucket.links.get_or_init(Default::default);
                if include_hardlink_size(meta, request.hardlinks, Some(seen)) {
                    add_metadata_to_aggregate(
                        &mut bucket.linked_bytes.lock().unwrap(),
                        meta,
                        request,
                        false,
                        true,
                    );
                }
                ancestor = bucket.parent.as_deref();
            }
        }
        child
    }

    fn merge(&self, direct: &Aggregate) {
        merge_aggregate(&mut self.bucket.totals.lock().unwrap(), direct);
    }
}

/// Strict callers receive no listing after an incomplete scan.
pub fn physical_listing(request: &ScanRequest) -> Option<DirectoryListing> {
    let (listing, errors) = DirectoryListing::scan_with_errors(request)?;
    (errors == 0).then_some(listing)
}

impl DirectoryListing {
    /// The index supplies the recursive totals, not display metadata. Use
    /// the same bounded discovery path for visible levels as a live listing;
    /// keep the database connection and coverage checks on the caller.
    #[cfg(feature = "index")]
    pub(crate) fn visible_metadata(
        request: &ScanRequest,
    ) -> Option<HashMap<PathBuf, TopLevelMetadata>> {
        let limit = request.retain_depth?;
        if limit == 0 {
            return Some(HashMap::new());
        }
        let rows = Mutex::new(HashMap::new());
        let errors = AtomicU64::new(0);
        let pool = wide::WidePool::new(request.threads);
        discovery::adaptive_tasks(
            (request.root.clone(), 0usize),
            request.threads.clamp(1, 8),
            |_| false,
            |(path, depth), pending| {
                if errors.load(Ordering::Relaxed) != 0 {
                    return;
                }
                let children = pool.visible(path, request, &errors);
                if depth + 1 < limit {
                    pending.extend(
                        children
                            .iter()
                            .filter(|(_, meta)| meta.is_dir())
                            .map(|(name, _)| (path.join(name), depth + 1)),
                    );
                }
                rows.lock().unwrap().insert(path.clone(), children);
            },
        );
        (errors.into_inner() == 0).then(|| rows.into_inner().unwrap())
    }

    /// Keep all readable entries and count failures without a second traversal.
    pub fn scan_with_errors(request: &ScanRequest) -> Option<(Self, u64)> {
        if request.symlinks != SymlinkMode::DoNotFollow || request.max_depth.is_some() {
            return None;
        }
        let limit = request.retain_depth?;
        let meta = request.root.symlink_metadata().ok()?;
        if !meta.is_dir() {
            return None;
        }
        if limit == 1 {
            let top = scan_top_level_directory_listing(request, &meta);
            let errors = top.errors.max(u64::from(!top.complete));
            let mut listing = DirectoryListing::default();
            listing.totals.insert(request.root.clone(), top.root);
            listing
                .children
                .insert(request.root.clone(), top.top_entries?);
            listing.totals.extend(
                top.children
                    .into_iter()
                    .map(|(name, a)| (request.root.join(name), a)),
            );
            return Some((listing, errors));
        }

        let root = Task {
            path: request.root.clone(),
            depth: 0,
            bucket: Arc::default(),
        };
        add_metadata_to_aggregate(
            &mut root.bucket.totals.lock().unwrap(),
            &metadata_snapshot(&meta),
            request,
            false,
            true,
        );
        let rows = Mutex::new(Vec::new());
        let errors = AtomicU64::new(0);
        let pool = wide::WidePool::new(request.threads);
        discovery::adaptive_tasks(
            root,
            request.threads,
            |_| false,
            |task, pending| {
                let visible = task.depth < limit;
                let mut direct = Aggregate::default();
                let mut account =
                    |name: &std::ffi::OsStr,
                     kind: EntryKind,
                     metadata: Option<MetadataSnapshot>| {
                        if let Some(child) = task.account(
                            &mut direct,
                            request,
                            visible,
                            name,
                            kind,
                            metadata.as_ref(),
                        ) {
                            pending.push(child);
                        }
                    };
                let mut children = Vec::new();
                if visible {
                    children = pool.visible(&task.path, request, &errors);
                    for (name, meta) in &children {
                        let facts = metadata_snapshot(meta);
                        account(name, facts.kind, Some(facts));
                    }
                } else {
                    let mut visit = |entry: &walk::Entry<'_>| {
                        if !request.show_hidden && entry.name.as_encoded_bytes().starts_with(b".") {
                            return Ok(walk::Action::Skip);
                        }
                        if request.size_mode == SizeMode::None {
                            account(entry.name, entry.kind, None);
                        } else {
                            match entry.metadata() {
                                Ok((facts, _)) => account(entry.name, facts.kind, Some(facts)),
                                Err(_) => record_scan_error(&errors),
                            }
                        }
                        Ok(walk::Action::Visit)
                    };
                    let result = if request.size_mode == SizeMode::None {
                        walk::read(&task.path, None, &mut visit)
                    } else {
                        walk::read_for_metadata(&task.path, &mut visit)
                    };
                    if !matches!(result, Ok(true)) {
                        record_scan_error(&errors);
                    }
                }
                task.merge(&direct);
                if task.depth <= limit {
                    rows.lock().unwrap().push((
                        task.depth,
                        task.path.clone(),
                        task.bucket.clone(),
                        children,
                    ));
                }
            },
        );
        Some((
            Self::from_rows(rows.into_inner().unwrap(), true),
            errors.into_inner(),
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn dormant_bucket_does_not_embed_the_sharded_inode_table() {
        assert!(std::mem::size_of::<Bucket>() < 256);
    }

    #[cfg(feature = "index")]
    #[test]
    fn visible_index_metadata_respects_depth_raw_names_and_link_boundaries() {
        use std::os::unix::ffi::OsStrExt;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        for i in 0..12 {
            let dir = root.join(i.to_string());
            fs::create_dir_all(dir.join("deeper")).unwrap();
            fs::write(dir.join(std::ffi::OsStr::from_bytes(b"raw-\xff")), b"bytes").unwrap();
        }
        std::os::unix::fs::symlink(root, root.join("cycle")).unwrap();
        for threads in [1, 4] {
            let request = ScanRequest {
                root: root.to_owned(),
                threads,
                retain_depth: Some(2),
                show_hidden: true,
                ..Default::default()
            };
            let rows = DirectoryListing::visible_metadata(&request).unwrap();
            assert_eq!(rows.len(), 13);
            assert_eq!(rows[root].len(), 13);
            assert!(
                rows[root]
                    .iter()
                    .any(|(name, md)| name == "cycle" && md.is_symlink())
            );
            assert!(
                rows[&root.join("3")]
                    .iter()
                    .any(|(name, md)| name.as_bytes() == b"raw-\xff" && md.len() == 5)
            );
            assert!(!rows.contains_key(&root.join("3/deeper")));
            assert!(
                DirectoryListing::visible_metadata(&ScanRequest {
                    root: root.join("missing"),
                    ..request
                })
                .is_none()
            );
        }
    }

    #[test]
    fn visible_ancestors_charge_shared_bytes_only_once() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        for path in ["a/sub/deep", "b/sibling"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let file = root.join("a/sub/deep/data");
        fs::write(&file, [1; 8192]).unwrap();
        fs::hard_link(&file, root.join("a/again")).unwrap();
        fs::hard_link(&file, root.join("b/sibling/link")).unwrap();
        fs::write(root.join(".hidden"), [1; 32]).unwrap();
        std::os::unix::fs::symlink(root, root.join("a/cycle")).unwrap();
        for depth in [1, 2, 3, 4] {
            for hardlinks in [
                HardlinkMode::DeduplicateCandidates,
                HardlinkMode::CountEveryEntry,
            ] {
                let request = ScanRequest {
                    root: root.to_owned(),
                    retain_depth: Some(depth),
                    size_mode: SizeMode::Allocated,
                    count_dirs: true,
                    count_files: true,
                    show_hidden: false,
                    hardlinks,
                    threads: 4,
                    ..Default::default()
                };
                let listing = physical_listing(&request).unwrap();
                assert_eq!(listing.totals[&request.root].dirs, 5);
                assert_eq!(listing.totals[&request.root].files, 4);
                for (path, actual) in listing.totals {
                    assert!(path.strip_prefix(root).unwrap().components().count() <= depth);
                    let expected = scan_top_level(&ScanRequest {
                        root: path.clone(),
                        ..request.clone()
                    })
                    .root;
                    assert_eq!(
                        (actual.allocated_size, actual.dirs, actual.files),
                        (expected.allocated_size, expected.dirs, expected.files),
                        "{path:?}"
                    );
                }
            }
        }
    }
}
