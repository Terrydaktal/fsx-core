//! Filtered listings and full snapshots use the same level reducer as
//! physical listings. Only link-following requires stable sibling order.
use super::*;
use std::{ffi::OsStr, fs, io};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// Hide the name and prune its subtree.
    Skip,
    /// Keep the name and its own metadata but do not descend.
    Leaf,
    Visit,
}

pub struct SelectedEntry {
    pub name: OsString,
    pub path: PathBuf,
    pub depth: usize,
    pub file_type: fs::FileType,
    pub is_symlink: bool,
    pub metadata: Option<fs::Metadata>,
}

/// Return only selected rows through retain_depth. Count every visible name,
/// but descend into a followed directory once. Callers that only need names
/// can defer metadata until after truncating or sorting the result.
pub fn scan_selected<T: Send>(
    request: &ScanRequest,
    retain_metadata: bool,
    select: impl Fn(&Path, &OsStr, fs::FileType) -> Selection + Sync,
    render: impl Fn(SelectedEntry) -> T + Sync,
) -> (DirectoryListing<T>, u64) {
    collect(request, retain_metadata, Scope::Listing, select, render)
}

pub(crate) fn snapshot(request: &ScanRequest) -> ScanSnapshot {
    // The snapshot API bounds retained entries but exposes all directory
    // totals. Listings can also bound the latter to their visible depth.
    let (listing, errors) = collect(
        request,
        true,
        Scope::Snapshot,
        |_, _, _| Selection::Visit,
        |entry| {
            entry.metadata.map(|meta| ScannedEntry {
                name: entry.name,
                path: entry.path,
                depth: entry.depth,
                metadata: metadata_snapshot(&meta),
            })
        },
    );
    let mut entries: Vec<_> = listing.children.into_values().flatten().flatten().collect();
    if request.symlinks == SymlinkMode::Follow {
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }
    ScanSnapshot {
        entries,
        complete: errors == 0,
        errors,
        overflowed: listing.totals.values().any(|a| a.overflowed),
        aggregates: listing.totals,
    }
}

enum Scope<'a> {
    Listing,
    Snapshot,
    TopLevel(&'a fs::Metadata),
}

type Immediate = (OsString, bool, Option<fs::Metadata>);

pub(in crate::scan) fn immediate(
    request: &ScanRequest,
    root: &fs::Metadata,
    retain_metadata: bool,
) -> (DirectoryListing<Immediate>, u64) {
    collect(
        request,
        retain_metadata,
        Scope::TopLevel(root),
        |_, _, _| Selection::Visit,
        |entry| (entry.name, entry.file_type.is_dir(), entry.metadata),
    )
}

fn collect<T: Send>(
    request: &ScanRequest,
    retain_metadata: bool,
    scope: Scope<'_>,
    select: impl Fn(&Path, &OsStr, fs::FileType) -> Selection + Sync,
    render: impl Fn(SelectedEntry) -> T + Sync,
) -> (DirectoryListing<T>, u64) {
    let owned;
    let root_meta = if let Scope::TopLevel(meta) = scope {
        meta
    } else {
        let Ok(meta) = root_metadata(&request.root, request.symlinks) else {
            return (DirectoryListing::default(), 1);
        };
        owned = meta;
        &owned
    };
    let full_snapshot = matches!(scope, Scope::Snapshot);
    let top_level = matches!(scope, Scope::TopLevel(_));
    let follow = request.symlinks == SymlinkMode::Follow;
    let visited = Mutex::new(HashSet::new());
    let root = Task {
        path: request.root.clone(),
        depth: 0,
        bucket: Arc::default(),
    };
    let root_info = metadata_snapshot(root_meta);
    if follow && root_meta.is_dir() {
        register_directory_identity(&root_info, &visited);
    }
    let aggregate = top_level
        || request.size_mode != SizeMode::None
        || request.count_dirs
        || request.count_files;
    if aggregate {
        add_metadata_to_aggregate(
            &mut root.bucket.totals.lock().unwrap(),
            &root_info,
            request,
            false,
            true,
        );
    }
    let limit = if top_level {
        1
    } else {
        request.retain_depth.unwrap_or(usize::MAX)
    };
    let max_depth = request.max_depth.unwrap_or(usize::MAX);
    let errors = AtomicU64::new(0);
    let rows = Mutex::new(Vec::new());
    let threads = if follow {
        1
    } else {
        request.threads.clamp(1, rayon::max_num_threads())
    };
    discovery::adaptive_tasks(
        root,
        threads,
        |_| false,
        |task, pending| {
            let visible = task.depth < limit;
            let retain_totals = aggregate && (full_snapshot || visible);
            let mut direct = Aggregate::default();
            let mut children = Vec::new();
            let base = pending.len();
            let mut visit = |entry: fs::DirEntry, name: OsString, original: fs::FileType| {
                let is_symlink = original.is_symlink();
                let target = if follow && is_symlink {
                    match entry.path().metadata() {
                        Ok(md) => Some(md),
                        Err(err) => {
                            if err.kind() != io::ErrorKind::NotFound {
                                record_scan_error(&errors);
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                let file_type = target.as_ref().map_or(original, fs::Metadata::file_type);
                let selection = select(&task.path, &name, file_type);
                if selection == Selection::Skip {
                    return;
                }
                let need_meta = request.size_mode != SizeMode::None
                    || (visible && retain_metadata)
                    || (follow && file_type.is_dir());
                let metadata = target.or_else(|| {
                    if !need_meta {
                        return None;
                    }
                    match entry.metadata() {
                        Ok(md) => Some(md),
                        Err(_) => {
                            record_scan_error(&errors);
                            None
                        }
                    }
                });
                let facts = metadata.as_ref().map(metadata_snapshot);
                let alias = follow
                    && file_type.is_dir()
                    && !facts
                        .as_ref()
                        .is_some_and(|md| register_directory_identity(md, &visited));
                if alias && full_snapshot {
                    return;
                }
                if alias || selection == Selection::Leaf {
                    if aggregate && !(alias && top_level) {
                        add_entry_to_aggregate(
                            &mut direct,
                            EntryKind::from_file_type(file_type),
                            facts.as_ref(),
                            request,
                            true,
                            !alias,
                        );
                    }
                } else if aggregate {
                    if let Some(child) = task.account(
                        &mut direct,
                        request,
                        retain_totals,
                        &name,
                        EntryKind::from_file_type(file_type),
                        facts.as_ref(),
                    ) {
                        pending.push(child);
                    }
                } else if file_type.is_dir() && task.depth + 1 < max_depth {
                    pending.push(Task {
                        path: task.path.join(&name),
                        depth: task.depth + 1,
                        bucket: task.bucket.clone(),
                    });
                }
                if visible {
                    children.push(render(SelectedEntry {
                        path: task.path.join(&name),
                        name,
                        depth: task.depth + 1,
                        file_type,
                        is_symlink,
                        metadata,
                    }));
                }
            };
            if root_meta.is_dir() && task.depth < max_depth {
                match fs::read_dir(&task.path) {
                    Ok(entries) => {
                        let mut ordered = Vec::new();
                        for result in entries {
                            let Ok(entry) = result else {
                                record_scan_error(&errors);
                                continue;
                            };
                            let name = entry.file_name();
                            if !request.show_hidden && name.as_encoded_bytes().starts_with(b".") {
                                continue;
                            }
                            let Ok(kind) = entry.file_type() else {
                                record_scan_error(&errors);
                                continue;
                            };
                            if follow {
                                ordered.push((entry, name, kind));
                            } else {
                                visit(entry, name, kind);
                            }
                        }
                        if follow {
                            // Prefer the real sibling even when its alias sorts first.
                            ordered.sort_unstable_by(|a, b| {
                                (a.2.is_symlink(), &a.1).cmp(&(b.2.is_symlink(), &b.1))
                            });
                            for (entry, name, kind) in ordered {
                                visit(entry, name, kind);
                            }
                            pending[base..].reverse();
                        }
                    }
                    Err(_) => record_scan_error(&errors),
                }
            }
            if aggregate {
                task.merge(&direct);
            }
            if (aggregate && (full_snapshot || task.depth <= limit)) || !children.is_empty() {
                rows.lock().unwrap().push((
                    task.depth,
                    task.path.clone(),
                    task.bucket.clone(),
                    children,
                ));
            }
        },
    );
    (
        DirectoryListing::from_rows(rows.into_inner().unwrap(), aggregate),
        errors.into_inner(),
    )
}
