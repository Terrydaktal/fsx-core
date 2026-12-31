//! The live directory listing has a dedicated descriptor-based size fast path.
//! All other requests share the bounded, policy-aware level scanner.
use super::*;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod allocated;

#[cfg(test)]
mod tests;

pub(super) enum ChildScope {
    All,
    Directories,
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

    let Some(metadata) = metadata else {
        return TopLevelScanSnapshot {
            errors: 1,
            complete: false,
            top_entries: retain_metadata.then(Vec::new),
            ..Default::default()
        };
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if matches!(child_scope, ChildScope::Directories)
        && request.size_mode == SizeMode::Allocated
        && request.symlinks == SymlinkMode::DoNotFollow
        && metadata.is_dir()
    {
        let mut root_total = Aggregate::default();
        add_metadata_to_aggregate(
            &mut root_total,
            &metadata_snapshot(metadata),
            request,
            false,
            true,
        );
        return allocated::listing(request, &root, root_total);
    }
    let (mut listing, errors) = levels::immediate(request, metadata, retain_metadata);
    let total = listing.totals.remove(&request.root).unwrap_or_default();
    let rows = listing.children.remove(&request.root).unwrap_or_default();
    let mut top_entries = retain_metadata.then(|| Vec::with_capacity(rows.len()));
    let mut children = HashMap::with_capacity(listing.totals.len());
    for (name, directory, meta) in rows {
        if directory {
            // Display aliases, but never publish a second copy of their subtree.
            if let Some(value) = listing.totals.remove(&request.root.join(&name)) {
                children.insert(name.clone(), value);
            }
        } else if matches!(child_scope, ChildScope::All) {
            let mut value = Aggregate::default();
            if let Some(md) = &meta {
                add_metadata_to_aggregate(&mut value, &metadata_snapshot(md), request, false, true);
            }
            children.insert(name.clone(), value);
        }
        if let (Some(entries), Some(md)) = (&mut top_entries, meta) {
            entries.push((name, md));
        }
    }
    TopLevelScanSnapshot {
        overflowed: total.overflowed || children.values().any(|child| child.overflowed),
        root: total,
        children,
        complete: errors == 0,
        errors,
        top_entries,
    }
}
