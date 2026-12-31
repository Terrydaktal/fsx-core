//! Complete per-directory counts using the mounted view for top-level
//! metadata and the raw index only for known, validated subdirectories.

use super::{Accounting, checked_reference, open_mounted, scan_subtree};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct DirectoryCounts {
    /// Directory and file counts, including the requested directory itself.
    pub root: (u64, u64),
    /// Counts for each visible directory, also including itself.
    pub children: HashMap<OsString, (u64, u64)>,
    pub entries: crate::metadata::TopLevelMetadata,
}

fn sum(a: u64, b: u64) -> io::Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| io::Error::other("MFT count overflow"))
}

/// The base must be canonical. Any ambiguity invalidates the entire result;
/// fall back to traversal through the filesystem driver on error.
pub fn directory_counts(
    base: &Path,
    show_hidden: bool,
    workers: usize,
) -> io::Result<DirectoryCounts> {
    let mounts = crate::mount::MountTable::fresh()?;
    let (volume, mut device, record) = open_mounted(base, &mounts)?;
    let mount = mounts
        .containing(base)
        .ok_or_else(|| io::Error::other("no mount"))?;
    let mut entries = Vec::new();
    let mut dirs = HashSet::new();
    let mut files = 0u64;
    let dev = base.metadata()?.dev();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name();
        if !show_hidden && name.as_bytes().first() == Some(&b'.') {
            continue;
        }
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            if metadata.dev() != dev {
                return Err(io::Error::other("nested mount"));
            }
            if !dirs.insert(name.clone()) {
                return Err(io::Error::other("duplicate directory entry"));
            }
        } else {
            files = sum(files, 1)?;
        }
        entries.push((name, metadata));
    }

    let children = count_children(
        &volume,
        &mut device,
        record,
        dirs,
        &mount.info.source,
        show_hidden,
        workers,
    )?;
    let mut directories = 1;
    for (d, f) in children.values() {
        directories = sum(directories, *d)?;
        files = sum(files, *f)?;
    }
    Ok(DirectoryCounts {
        root: (directories, files),
        children,
        entries,
    })
}

fn identity(disk: &fs::File) -> io::Result<(u64, u64, u64)> {
    let meta = disk.metadata()?;
    Ok((meta.dev(), meta.ino(), meta.rdev()))
}

pub(super) fn count_children(
    volume: &ntfs::Ntfs,
    device: &mut fs::File,
    record: u64,
    mut dirs: HashSet<OsString>,
    source: &Path,
    show_hidden: bool,
    workers: usize,
) -> io::Result<HashMap<OsString, (u64, u64)>> {
    if dirs.is_empty() {
        return Ok(HashMap::new());
    }
    let file = volume.file(device, record).map_err(io::Error::other)?;
    let index = file.directory_index(device).map_err(io::Error::other)?;
    let mut iter = index.entries();
    let mut children = Vec::with_capacity(dirs.len());
    while let Some(next) = iter.next(device) {
        let item = next.map_err(io::Error::other)?;
        let Some(name) = super::best_filename(&item) else {
            continue;
        };
        if dirs.remove(OsStr::new(&name)) {
            children.push((OsString::from(name), item.file_reference()));
        }
    }
    if !dirs.is_empty() {
        return Err(io::Error::other("incomplete MFT directory index"));
    }

    // Decode the boot record once. File::try_clone would share the seek
    // cursor, so each parallel worker needs its own open file description.
    let cursor = AtomicUsize::new(0);
    let scan = |disk: &mut fs::File| -> io::Result<Vec<_>> {
        let mut out = Vec::new();
        while let Some((name, reference)) = children.get(cursor.fetch_add(1, Ordering::Relaxed)) {
            let file = checked_reference(volume, disk, *reference)
                .filter(|child| child.is_directory())
                .ok_or_else(|| io::Error::other("unverified MFT directory"))?;
            let totals = scan_subtree(
                volume,
                disk,
                file.file_record_number(),
                show_hidden,
                Accounting::CountsOnly,
            )
            .exact()
            .ok_or_else(|| io::Error::other("incomplete MFT counts"))?;
            out.push((name.clone(), (sum(totals.dirs, 1)?, totals.files)));
        }
        Ok(out)
    };
    let workers = workers.min(children.len()).min(32);
    if workers < 2 {
        return Ok(scan(device)?.into_iter().collect());
    }
    let expected = identity(device)?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(io::Error::other)?;
    let mut counts = HashMap::with_capacity(children.len());
    for batch in pool.broadcast(|_| {
        let mut disk = fs::File::open(source)?;
        if identity(&disk)? != expected {
            return Err(io::Error::other("volume changed during MFT scan"));
        }
        scan(&mut disk)
    }) {
        counts.extend(batch?);
    }
    Ok(counts)
}
