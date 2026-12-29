use super::*;
use crate::metadata::allocated_size;
use crate::scan::{scan_top_level, scan_top_level_directory_listing, scan_top_level_with_metadata};
use std::fs;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

// Independent recursive read_dir oracle. It does not use jwalk, bucket IDs,
// worker reductions, MetadataSnapshot, or the scanner's aggregation helpers.
fn oracle(path: &Path, request: &ScanRequest, remaining: usize) -> Aggregate {
    let mut value = Aggregate::default();
    let mut files = HashSet::new();
    fn visit(
        path: &Path,
        request: &ScanRequest,
        depth: usize,
        limit: usize,
        result: &mut Aggregate,
        files: &mut HashSet<(u64, u64)>,
    ) {
        let metadata = fs::symlink_metadata(path).unwrap();
        if depth != 0 {
            if metadata.is_dir() {
                result.dirs += u64::from(request.count_dirs);
            } else {
                result.files += u64::from(request.count_files);
            }
        }
        #[cfg(unix)]
        let include = metadata.is_dir()
            || request.hardlinks == HardlinkMode::CountEveryEntry
            || metadata.nlink() <= 1
            || files.insert((metadata.dev(), metadata.ino()));
        #[cfg(not(unix))]
        let include = true;
        if include {
            match request.size_mode {
                SizeMode::Allocated => result.allocated_size += allocated_size(&metadata),
                SizeMode::Logical if !metadata.is_dir() => result.logical_size += metadata.len(),
                _ => {}
            }
        }
        if metadata.is_dir() && depth < limit {
            for child in fs::read_dir(path).unwrap() {
                let child = child.unwrap();
                if !request.show_hidden && child.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                visit(&child.path(), request, depth + 1, limit, result, files);
            }
        }
    }
    visit(path, request, 0, remaining, &mut value, &mut files);
    value
}

fn assert_aggregate(actual: &Aggregate, expected: &Aggregate) {
    assert_eq!(
        (
            actual.logical_size,
            actual.allocated_size,
            actual.files,
            actual.dirs,
            actual.overflowed
        ),
        (
            expected.logical_size,
            expected.allocated_size,
            expected.files,
            expected.dirs,
            expected.overflowed
        )
    );
}

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    for directory in ["a/deep/more", "b/empty", ".hidden/deep", "a/.hidden"] {
        fs::create_dir_all(temp.path().join(directory)).unwrap();
    }
    for (path, length) in [
        ("plain", 17),
        ("a/x", 6000),
        ("a/deep/more/y", 111),
        ("b/z", 9000),
        (".hidden/deep/file", 123),
        ("a/.hidden/file", 61),
    ] {
        fs::write(temp.path().join(path), vec![9; length]).unwrap();
    }
    fs::hard_link(temp.path().join("a/x"), temp.path().join("a/deep/x-again")).unwrap();
    fs::hard_link(temp.path().join("a/x"), temp.path().join("b/x-again")).unwrap();
    fs::hard_link(temp.path().join("a/x"), temp.path().join("root-x-again")).unwrap();
    #[cfg(unix)]
    {
        symlink("a", temp.path().join("alias-a")).unwrap();
        symlink("missing", temp.path().join("broken")).unwrap();
    }
    temp
}

#[test]
fn generic_and_listing_scopes_match_independent_deep_hardlink_oracle() {
    let temp = fixture();
    let metadata = fs::symlink_metadata(temp.path()).unwrap();
    for threads in [1, 2, 8] {
        for size_mode in [SizeMode::None, SizeMode::Logical, SizeMode::Allocated] {
            for hardlinks in [
                HardlinkMode::CountEveryEntry,
                HardlinkMode::DeduplicateCandidates,
            ] {
                for show_hidden in [false, true] {
                    for limit in [0, 1, 2, usize::MAX] {
                        let request = ScanRequest {
                            root: temp.path().into(),
                            size_mode,
                            hardlinks,
                            show_hidden,
                            threads,
                            max_depth: Some(limit),
                            count_files: true,
                            count_dirs: true,
                            ..ScanRequest::default()
                        };
                        let plain = scan_top_level(&request);
                        let generic = scan_top_level_with_metadata(&request);
                        let listing = scan_top_level_directory_listing(&request, &metadata);
                        let expected = oracle(temp.path(), &request, limit);
                        for snapshot in [&plain, &generic, &listing] {
                            assert!(snapshot.complete, "{snapshot:?}");
                            assert_eq!(snapshot.errors, 0);
                            assert_aggregate(&snapshot.root, &expected);
                        }
                        assert!(plain.top_entries.is_none());
                        let expected_entries = if limit == 0 {
                            Vec::new()
                        } else {
                            fs::read_dir(temp.path())
                                .unwrap()
                                .map(|entry| entry.unwrap())
                                .filter(|entry| {
                                    show_hidden
                                        || !entry.file_name().to_string_lossy().starts_with('.')
                                })
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(generic.children.len(), expected_entries.len());
                        assert_eq!(
                            listing.children.len(),
                            expected_entries
                                .iter()
                                .filter(|entry| entry.file_type().unwrap().is_dir())
                                .count()
                        );
                        assert_eq!(
                            listing.top_entries.as_ref().unwrap().len(),
                            expected_entries.len()
                        );
                        for entry in expected_entries {
                            let name = entry.file_name();
                            let expected = oracle(&entry.path(), &request, limit.saturating_sub(1));
                            assert_aggregate(&generic.children[&name], &expected);
                            if entry.file_type().unwrap().is_dir() {
                                assert_aggregate(&listing.children[&name], &expected);
                            } else {
                                assert!(!listing.children.contains_key(&name));
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn parallel_allocated_listing_deduplicates_across_and_within_children() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let shared = root.join("shared");
    fs::write(&shared, [9; 8192]).unwrap();
    for index in 0..32 {
        let dir = root.join(index.to_string());
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::hard_link(&shared, dir.join("link")).unwrap();
        fs::hard_link(&shared, dir.join("nested/.second")).unwrap();
        fs::File::create(dir.join("sparse"))
            .unwrap()
            .set_len(1 << 24)
            .unwrap();
    }
    for hardlinks in [
        HardlinkMode::DeduplicateCandidates,
        HardlinkMode::CountEveryEntry,
    ] {
        let request = ScanRequest {
            root: root.to_owned(),
            size_mode: SizeMode::Allocated,
            count_files: true,
            count_dirs: true,
            hardlinks,
            threads: 4,
            ..ScanRequest::default()
        };
        let listing = scan_top_level_directory_listing(&request, &fs::metadata(root).unwrap());
        assert!(listing.complete);
        assert_eq!(listing.children.len(), 32);
        assert_aggregate(&listing.root, &oracle(root, &request, usize::MAX));
        for (name, total) in listing.children {
            assert_aggregate(&total, &oracle(&root.join(name), &request, usize::MAX));
        }
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn wide_subdirectory_preserves_links_and_partial_batches() {
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let wide = root.join("wide");
    fs::create_dir(&wide).unwrap();
    for i in 0..8 {
        fs::create_dir(root.join(i.to_string())).unwrap();
    }
    let source = root.join("source");
    fs::write(&source, [7; 4096]).unwrap();
    for i in 0..9500 {
        fs::hard_link(&source, wide.join(format!("link-{i}"))).unwrap();
    }
    fs::create_dir(wide.join("sub")).unwrap();
    fs::write(wide.join("sub/.hidden"), [0; 8193]).unwrap();
    fs::write(wide.join(OsStr::from_bytes(b"invalid-\xff")), [1; 512]).unwrap();
    symlink(root, wide.join("loop")).unwrap();
    for hardlinks in [
        HardlinkMode::DeduplicateCandidates,
        HardlinkMode::CountEveryEntry,
    ] {
        for show_hidden in [true, false] {
            let request = ScanRequest {
                root: root.to_owned(),
                size_mode: SizeMode::Allocated,
                count_files: true,
                count_dirs: true,
                threads: 4,
                hardlinks,
                show_hidden,
                ..ScanRequest::default()
            };
            let listing = scan_top_level_directory_listing(&request, &fs::metadata(root).unwrap());
            assert!(listing.complete);
            assert_aggregate(&listing.root, &oracle(root, &request, usize::MAX));
            assert_aggregate(
                &listing.children[OsStr::new("wide")],
                &oracle(&wide, &request, usize::MAX),
            );
        }
    }
}

#[test]
fn wide_file_listing_retains_metadata_without_file_aggregate_buckets() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("directory")).unwrap();
    for index in 0..4096 {
        fs::write(temp.path().join(format!("file-{index}")), b"data").unwrap();
    }
    let request = ScanRequest {
        root: temp.path().into(),
        size_mode: SizeMode::Allocated,
        count_files: true,
        hardlinks: HardlinkMode::DeduplicateCandidates,
        threads: 8,
        ..ScanRequest::default()
    };
    let listing =
        scan_top_level_directory_listing(&request, &fs::symlink_metadata(temp.path()).unwrap());
    assert!(listing.complete);
    assert_eq!(listing.children.len(), 1);
    assert_eq!(listing.top_entries.unwrap().len(), 4097);
    assert_aggregate(&listing.root, &oracle(temp.path(), &request, usize::MAX));
    let generic = scan_top_level_with_metadata(&request);
    assert_eq!(
        generic.children.len(),
        4097,
        "generic API must retain its existing file buckets"
    );
}

#[test]
fn dormant_directory_bucket_does_not_embed_the_sharded_inode_table() {
    // A wide root reserves one bucket even for each empty directory. This
    // bound has slack for ordinary metadata but excludes 32 inline shards.
    assert!(std::mem::size_of::<Bucket>() < 256);
}

#[test]
fn worker_child_reductions_remain_bounded_and_flush_without_losing_totals() {
    let mut registry = Registry::default();
    for index in 0..4096 {
        let name: Arc<OsStr> = Arc::from(OsString::from(index.to_string()));
        registry.ids.insert(Arc::clone(&name), index);
        registry.buckets.push(Bucket {
            name,
            total: Mutex::default(),
            published: AtomicBool::new(false),
            seen: OnceLock::new(),
        });
    }
    let mut reduction = Reduction::default();
    let value = Aggregate {
        allocated_size: 7,
        files: 1,
        ..Aggregate::default()
    };
    for round in 0..3 {
        for id in 0..4096 {
            reduction.add(&registry, &value, Some((id, &value)));
            assert!(
                reduction.children.len() <= CHILD_REDUCTION_LIMIT,
                "round={round} id={id}"
            );
        }
    }
    reduction.flush(&registry);
    assert!(reduction.children.is_empty());
    assert_eq!(
        (reduction.root.files, reduction.root.allocated_size),
        (12288, 12288 * 7)
    );
    for bucket in &registry.buckets {
        let total = bucket.total.lock().unwrap();
        assert_eq!((total.files, total.allocated_size), (3, 21));
    }
}

#[cfg(unix)]
#[test]
fn followed_aliases_and_cycles_keep_deterministic_independent_child_totals() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("a/deep")).unwrap();
    fs::write(temp.path().join("a/deep/file"), b"contents").unwrap();
    symlink("a", temp.path().join("z-alias")).unwrap();
    symlink("..", temp.path().join("a/deep/cycle")).unwrap();
    let request = ScanRequest {
        root: temp.path().into(),
        size_mode: SizeMode::Allocated,
        count_files: true,
        count_dirs: true,
        hardlinks: HardlinkMode::DeduplicateCandidates,
        symlinks: SymlinkMode::Follow,
        threads: 8,
        ..ScanRequest::default()
    };
    let result = scan_top_level_with_metadata(&request);
    let expected_bytes = [
        temp.path().to_path_buf(),
        temp.path().join("a"),
        temp.path().join("a/deep"),
        temp.path().join("a/deep/file"),
    ]
    .iter()
    .map(|path| allocated_size(&fs::symlink_metadata(path).unwrap()))
    .sum();
    assert!(result.complete);
    assert_eq!(
        (
            result.root.allocated_size,
            result.root.files,
            result.root.dirs
        ),
        (expected_bytes, 1, 2)
    );
    assert_eq!(result.children.len(), 1);
    assert_eq!(
        (
            result.children[OsStr::new("a")].files,
            result.children[OsStr::new("a")].dirs
        ),
        (1, 1)
    );
    assert_eq!(result.top_entries.unwrap().len(), 2);
}

#[test]
fn missing_and_disappearing_roots_are_reported_not_silently_complete() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let metadata = fs::symlink_metadata(&root).unwrap();
    fs::remove_dir(&root).unwrap();
    let request = ScanRequest {
        root,
        size_mode: SizeMode::Allocated,
        threads: 2,
        ..ScanRequest::default()
    };
    for snapshot in [
        scan_top_level(&request),
        scan_top_level_directory_listing(&request, &metadata),
    ] {
        assert!(!snapshot.complete);
        assert_eq!(snapshot.errors, 1);
        assert!(snapshot.children.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn unreadable_directory_keeps_its_inode_and_reports_exactly_one_failed_read() {
    let temp = tempfile::tempdir().unwrap();
    let blocked = temp.path().join("blocked");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("hidden-by-permissions"), b"data").unwrap();
    fs::write(temp.path().join("visible"), b"data").unwrap();
    let original = fs::metadata(&blocked).unwrap().permissions();
    struct Restore<'a>(&'a Path, fs::Permissions);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            fs::set_permissions(self.0, self.1.clone()).unwrap();
        }
    }
    let _restore = Restore(&blocked, original);
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o0)).unwrap();
    let request = ScanRequest {
        root: temp.path().into(),
        size_mode: SizeMode::Allocated,
        count_files: true,
        count_dirs: true,
        threads: 4,
        ..ScanRequest::default()
    };
    let snapshot =
        scan_top_level_directory_listing(&request, &fs::symlink_metadata(temp.path()).unwrap());
    if unsafe { libc::geteuid() } == 0 {
        // Root can read mode-000 fixtures; explicitly validate that alternate
        // contract rather than silently count a permission-denial case passed.
        assert!(snapshot.complete);
        assert_eq!(snapshot.root.files, 2);
    } else {
        assert!(!snapshot.complete);
        assert_eq!(snapshot.errors, 1);
        assert_eq!((snapshot.root.files, snapshot.root.dirs), (1, 1));
        assert_eq!(
            snapshot.children[OsStr::new("blocked")].allocated_size,
            allocated_size(&fs::symlink_metadata(&blocked).unwrap())
        );
    }
}
