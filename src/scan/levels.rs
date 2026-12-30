//! Physical listings retain directory totals and metadata only through the
//! render depth. Deeper directories contribute directly to the last bucket.
use super::*;
use std::sync::atomic::AtomicBool;

#[derive(Default)]
pub struct DirectoryListing {
    pub totals: HashMap<PathBuf, Aggregate>,
    pub children: HashMap<PathBuf, TopLevelMetadata>,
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

/// A failed read invalidates the whole fast result. Callers needing partial
/// output with diagnostics can then use their policy-aware fallback.
pub fn physical_listing(request: &ScanRequest) -> Option<DirectoryListing> {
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
        if !top.complete || top.errors != 0 {
            return None;
        }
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
        return Some(listing);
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
    let failed = AtomicBool::new(false);
    discovery::adaptive_tasks(
        root,
        request.threads,
        |_| false,
        |task, pending| {
            if failed.load(Ordering::Relaxed) {
                return;
            }
            let visible = task.depth < limit;
            let mut children = Vec::new();
            let mut direct = Aggregate::default();
            let mut visit = |entry: &walk::Entry<'_>| {
                if !request.show_hidden && entry.name.as_encoded_bytes().starts_with(b".") {
                    return Ok(walk::Action::Skip);
                }
                let metadata = if visible {
                    let meta = entry.path().symlink_metadata()?;
                    let value = metadata_snapshot(&meta);
                    children.push((entry.name.to_owned(), meta));
                    Some(value)
                } else if request.size_mode != SizeMode::None {
                    Some(entry.metadata()?.0)
                } else {
                    None
                };
                let kind = metadata.as_ref().map_or(entry.kind, |m| m.kind);
                if kind.is_dir() {
                    let bucket = if visible {
                        let mut own = Aggregate::default();
                        add_entry_to_aggregate(
                            &mut own,
                            kind,
                            metadata.as_ref(),
                            request,
                            false,
                            true,
                        );
                        Arc::new(Bucket {
                            parent: Some(task.bucket.clone()),
                            totals: Mutex::new(own),
                            ..Default::default()
                        })
                    } else {
                        task.bucket.clone()
                    };
                    pending.push(Task {
                        path: entry.path(),
                        depth: task.depth + 1,
                        bucket,
                    });
                }
                let candidate = request.hardlinks == HardlinkMode::DeduplicateCandidates
                    && request.size_mode != SizeMode::None
                    && !kind.is_dir()
                    && metadata
                        .as_ref()
                        .is_some_and(MetadataSnapshot::is_hardlink_candidate);
                add_entry_to_aggregate(
                    &mut direct,
                    kind,
                    metadata.as_ref(),
                    request,
                    true,
                    !candidate && !(visible && kind.is_dir()),
                );
                if candidate {
                    // A shared inode contributes once to each visible ancestor,
                    // independently of which sibling happens to finish first.
                    let meta = metadata.as_ref().unwrap();
                    let mut ancestor = Some(&*task.bucket);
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
                Ok(walk::Action::Visit)
            };
            let result = if !visible && request.size_mode == SizeMode::None {
                walk::read(&task.path, None, &mut visit)
            } else {
                walk::read_for_metadata(&task.path, &mut visit)
            };
            if !matches!(result, Ok(true)) {
                failed.store(true, Ordering::Relaxed);
                return;
            }
            merge_aggregate(&mut task.bucket.totals.lock().unwrap(), &direct);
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
    if failed.into_inner() {
        return None;
    }
    let mut rows = rows.into_inner().unwrap();
    rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.0));
    let mut result = DirectoryListing::default();
    for (_, path, bucket, children) in rows {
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
    Some(result)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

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
