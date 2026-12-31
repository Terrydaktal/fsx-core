use crate::entry::EntrySnapshot;
use crate::metadata::{EntryKind, HardlinkKey, MetadataSnapshot, metadata_snapshot};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub use crate::discovery;
pub mod forest;
mod hardlinks;
use hardlinks::HardlinkSet;
mod levels;
mod top_level;
mod wide;
pub use levels::{DirectoryListing, SelectedEntry, Selection, physical_listing, scan_selected};
pub mod walk;

pub use crate::metadata::TopLevelMetadata;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SizeMode {
    None,
    Logical,
    Allocated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HardlinkMode {
    CountEveryEntry,
    DeduplicateCandidates,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymlinkMode {
    DoNotFollow,
    Follow,
}

#[derive(Clone, Debug)]
pub struct ScanRequest {
    pub root: PathBuf,
    pub max_depth: Option<usize>,
    pub retain_depth: Option<usize>,
    pub size_mode: SizeMode,
    pub count_files: bool,
    pub count_dirs: bool,
    pub hardlinks: HardlinkMode,
    pub symlinks: SymlinkMode,
    pub show_hidden: bool,
    pub threads: usize,
}

impl Default for ScanRequest {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            max_depth: None,
            retain_depth: None,
            size_mode: SizeMode::None,
            count_files: false,
            count_dirs: false,
            hardlinks: HardlinkMode::CountEveryEntry,
            symlinks: SymlinkMode::DoNotFollow,
            show_hidden: true,
            threads: 1,
        }
    }
}

pub type ScannedEntry = EntrySnapshot;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Aggregate {
    pub logical_size: u64,
    pub allocated_size: u64,
    pub files: u64,
    pub dirs: u64,
    pub overflowed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ScanSnapshot {
    pub entries: Vec<ScannedEntry>,
    pub aggregates: std::collections::HashMap<PathBuf, Aggregate>,
    pub complete: bool,
    /// Number of entries that could not be read or inspected.  `complete`
    /// remains a cheap compatibility flag while callers that need diagnostics
    /// can report the magnitude of a partial walk.
    pub errors: u64,
    pub overflowed: bool,
}

/// A memory-bounded recursive snapshot for callers that only need totals for
/// the root and each of its immediate children.
///
/// Unlike [`scan`], this does not retain every descendant or create an
/// aggregate for every directory. Directory counts exclude the aggregate's
/// own directory; sizes include the directory inode when `size_mode` is
/// [`SizeMode::Allocated`].
#[derive(Clone, Debug)]
pub struct TopLevelScanSnapshot {
    pub root: Aggregate,
    pub children: HashMap<OsString, Aggregate>,
    pub complete: bool,
    pub errors: u64,
    pub overflowed: bool,
    /// Invocation-local metadata, only collected by the listing entry point.
    pub top_entries: Option<TopLevelMetadata>,
}

impl Default for TopLevelScanSnapshot {
    fn default() -> Self {
        Self {
            root: Aggregate::default(),
            children: HashMap::new(),
            complete: true,
            errors: 0,
            overflowed: false,
            top_entries: None,
        }
    }
}

/// Recursively aggregate only the root and its immediate children.
///
/// Hard-link candidates are deduplicated independently inside each immediate
/// child and globally for the root.
pub fn scan_top_level(request: &ScanRequest) -> TopLevelScanSnapshot {
    top_level::scan(request, false, top_level::ChildScope::All, None)
}

/// Retain immediate-child metadata without a second readdir/stat pass.
/// The generic child-map contract includes files, symlinks and directories.
pub fn scan_top_level_with_metadata(request: &ScanRequest) -> TopLevelScanSnapshot {
    top_level::scan(request, true, top_level::ChildScope::All, None)
}

/// Listing-specific scan: retain every immediate entry's live metadata, but
/// build recursive aggregate buckets only for directories. File and symlink
/// sizes are already available in that metadata and still contribute to root
/// totals. `root_metadata` must describe this invocation's resolved root under
/// the request's symlink policy; it is never cached across invocations.
pub fn scan_top_level_directory_listing(
    request: &ScanRequest,
    root_metadata: &std::fs::Metadata,
) -> TopLevelScanSnapshot {
    top_level::scan(
        request,
        true,
        top_level::ChildScope::Directories,
        Some(root_metadata),
    )
}

fn record_scan_error(errors: &AtomicU64) {
    // Required by standalone consumers supporting Rust 1.88 (before try_update).
    #[allow(deprecated)]
    let _ = errors.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(1))
    });
}

fn register_directory_identity(
    metadata: &MetadataSnapshot,
    seen: &Mutex<HashSet<HardlinkKey>>,
) -> bool {
    let Some(key) = metadata.hardlink_key() else {
        return true;
    };
    seen.lock().map(|mut seen| seen.insert(key)).unwrap_or(true)
}

fn include_hardlink_size(
    metadata: &MetadataSnapshot,
    mode: HardlinkMode,
    seen: Option<&HardlinkSet>,
) -> bool {
    if mode == HardlinkMode::CountEveryEntry
        || metadata.kind == EntryKind::Directory
        || !metadata.is_hardlink_candidate()
    {
        return true;
    }
    let Some(key) = metadata.hardlink_key() else {
        return true;
    };
    let Some(seen) = seen else {
        return true;
    };
    seen.insert(key)
}

fn add_metadata_to_aggregate(
    aggregate: &mut Aggregate,
    metadata: &MetadataSnapshot,
    request: &ScanRequest,
    include_count: bool,
    include_size: bool,
) -> bool {
    add_entry_to_aggregate(
        aggregate,
        metadata.kind,
        Some(metadata),
        request,
        include_count,
        include_size,
    )
}

fn add_entry_to_aggregate(
    aggregate: &mut Aggregate,
    kind: EntryKind,
    metadata: Option<&MetadataSnapshot>,
    request: &ScanRequest,
    include_count: bool,
    include_size: bool,
) -> bool {
    let mut overflowed = false;
    if include_count {
        match kind {
            EntryKind::Directory if request.count_dirs => {
                overflowed |= add_value(&mut aggregate.dirs, 1);
            }
            EntryKind::File | EntryKind::Symlink | EntryKind::Other if request.count_files => {
                overflowed |= add_value(&mut aggregate.files, 1);
            }
            _ => {}
        }
    }
    if include_size && let Some(metadata) = metadata {
        match request.size_mode {
            SizeMode::None => {}
            SizeMode::Logical if kind != EntryKind::Directory => {
                overflowed |= add_value(&mut aggregate.logical_size, metadata.logical_size);
            }
            SizeMode::Logical => {}
            SizeMode::Allocated => {
                overflowed |= add_value(&mut aggregate.allocated_size, metadata.allocated_size);
            }
        }
    }
    aggregate.overflowed |= overflowed;
    overflowed
}

fn merge_aggregate(target: &mut Aggregate, source: &Aggregate) -> bool {
    let mut overflowed = source.overflowed;
    overflowed |= add_value(&mut target.logical_size, source.logical_size);
    overflowed |= add_value(&mut target.allocated_size, source.allocated_size);
    overflowed |= add_value(&mut target.files, source.files);
    overflowed |= add_value(&mut target.dirs, source.dirs);
    target.overflowed |= overflowed;
    overflowed
}

fn add_value(target: &mut u64, value: u64) -> bool {
    crate::overflow::checked_add_u64(target, value)
}

pub fn scan(request: &ScanRequest) -> ScanSnapshot {
    levels::snapshot(request)
}

fn root_metadata(path: &Path, symlinks: SymlinkMode) -> std::io::Result<std::fs::Metadata> {
    match symlinks {
        SymlinkMode::DoNotFollow => std::fs::symlink_metadata(path),
        SymlinkMode::Follow => std::fs::metadata(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn followed_names_prefer_a_real_sibling_and_do_not_lose_dangling_links() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        std::fs::create_dir(root.join("z-real")).unwrap();
        std::fs::write(root.join("z-real/file"), b"payload").unwrap();
        std::os::unix::fs::symlink("z-real", root.join("a-alias")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();
        let request = ScanRequest {
            root: root.to_owned(),
            symlinks: SymlinkMode::Follow,
            count_files: true,
            count_dirs: true,
            threads: 4,
            ..Default::default()
        };
        let result = scan(&request);
        assert!(result.complete);
        let top = scan_top_level_with_metadata(&request);
        assert!(top.complete);
        assert!(top.children.contains_key(std::ffi::OsStr::new("z-real")));
        assert!(!top.children.contains_key(std::ffi::OsStr::new("a-alias")));
        assert_eq!(top.root, result.aggregates[root]);
        assert_eq!(top.top_entries.unwrap().len(), 3);
        assert!(
            result
                .entries
                .iter()
                .any(|e| e.path == root.join("z-real/file"))
        );
        assert!(result.entries.iter().any(|e| e.name == "dangling"));
        assert_eq!(result.aggregates[root].dirs, 1);
        assert_eq!(result.aggregates[root].files, 2);
    }

    #[test]
    fn full_scan_counts_names_and_charges_hardlinks_per_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for subdir in ["a", "b"] {
            std::fs::create_dir(root.join(subdir)).unwrap();
        }
        let original = root.join("a/one");
        std::fs::write(&original, b"hello").unwrap();
        for alias in ["a/two", "b/three"] {
            std::fs::hard_link(&original, root.join(alias)).unwrap();
        }
        for mode in [SizeMode::Logical, SizeMode::Allocated, SizeMode::None] {
            for threads in [1, 4] {
                let request = ScanRequest {
                    root: root.into(),
                    count_files: true,
                    count_dirs: true,
                    hardlinks: HardlinkMode::DeduplicateCandidates,
                    threads,
                    size_mode: mode,
                    ..Default::default()
                };
                let snapshot = scan(&request);
                assert!(snapshot.complete);
                let top = scan_top_level(&request);
                let result = &snapshot.aggregates[root];
                assert_eq!((result.files, result.dirs), (3, 2));
                assert_eq!(result, &top.root);
                for (dir, names) in [("a", 2), ("b", 1)] {
                    let child = &snapshot.aggregates[&root.join(dir)];
                    assert_eq!(child.files, names);
                    assert_eq!(child, &top.children[std::ffi::OsStr::new(dir)]);
                    if mode == SizeMode::Logical {
                        assert_eq!(child.logical_size, 5);
                    }
                }
            }
        }
    }

    #[test]
    fn listing_metadata_is_bounded_to_immediate_children() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("target/deep")).unwrap();
        std::fs::write(temp.path().join("file"), b"12345").unwrap();
        std::fs::write(temp.path().join("target/deep/nested"), b"123").unwrap();
        let request = ScanRequest {
            root: temp.path().into(),
            count_files: true,
            threads: 4,
            ..ScanRequest::default()
        };
        let plain = scan_top_level(&request);
        assert!(plain.top_entries.is_none());
        let listing = scan_top_level_with_metadata(&request);
        assert!(listing.complete);
        assert_eq!(listing.root.files, 2, "{listing:?}");
        let entries = listing.top_entries.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries
                .iter()
                .find(|(name, _)| name == "file")
                .unwrap()
                .1
                .len(),
            5
        );
        assert!(
            entries
                .iter()
                .find(|(name, _)| name == "target")
                .unwrap()
                .1
                .is_dir()
        );
    }

    fn file_metadata(logical_size: u64, allocated_size: u64) -> MetadataSnapshot {
        MetadataSnapshot {
            kind: EntryKind::File,
            logical_size,
            allocated_size,
            device: Some(1),
            inode: Some(1),
            links: Some(1),
            mode: Some(0o100644),
            modified: None,
        }
    }

    #[test]
    fn aggregate_updates_saturate_and_propagate_overflow() {
        let request = ScanRequest {
            size_mode: SizeMode::Allocated,
            count_files: true,
            ..ScanRequest::default()
        };
        let mut aggregate = Aggregate {
            allocated_size: u64::MAX - 1,
            files: u64::MAX,
            ..Aggregate::default()
        };
        let overflowed =
            add_metadata_to_aggregate(&mut aggregate, &file_metadata(7, 2), &request, true, true);
        assert!(overflowed);
        assert!(aggregate.overflowed);
        assert_eq!(aggregate.allocated_size, u64::MAX);
        assert_eq!(aggregate.files, u64::MAX);

        let mut merged = Aggregate {
            logical_size: u64::MAX - 2,
            dirs: u64::MAX,
            ..Aggregate::default()
        };
        let source = Aggregate {
            logical_size: 3,
            dirs: 1,
            overflowed: true,
            ..Aggregate::default()
        };
        assert!(merge_aggregate(&mut merged, &source));
        assert!(merged.overflowed);
        assert_eq!(merged.logical_size, u64::MAX);
        assert_eq!(merged.dirs, u64::MAX);

        let snapshot = TopLevelScanSnapshot {
            root: merged,
            children: HashMap::new(),
            complete: true,
            errors: 0,
            overflowed: overflowed || source.overflowed,
            top_entries: None,
        };
        assert!(snapshot.overflowed);
        assert!(snapshot.root.overflowed);
    }
}
