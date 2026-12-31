use std::collections::HashSet;
use std::fs::File;
use std::path::{Component, Path};

#[cfg(all(feature = "scan", unix))]
mod listing;
#[cfg(all(feature = "scan", unix))]
pub use listing::{DirectoryCounts, directory_counts};

/// Logical bytes and file names for a disjoint request. Callers must use
/// the mounted view if the MFT cannot account for every descendant.
pub fn logical_totals(
    base: &Path,
    mounts: &crate::mount::MountTable,
) -> std::io::Result<(u64, u64)> {
    let (ntfs, mut disk, id) = open_mounted(&base.canonicalize()?, mounts)?;
    let stats = scan_subtree(&ntfs, &mut disk, id, true, Accounting::Logical)
        .exact()
        .ok_or_else(|| std::io::Error::other("incomplete MFT scan"))?;
    Ok((stats.bytes, stats.files))
}

/// Locate a directory on a mounted volume. Raw records cannot substitute
/// for the mounted view through a bind subtree or across nested mounts.
pub fn open_mounted(
    base: &Path,
    mounts: &crate::mount::MountTable,
) -> std::io::Result<(ntfs::Ntfs, File, u64)> {
    use std::io::Error;
    let mount = mounts
        .containing(base)
        .ok_or_else(|| Error::other("no mount"))?;
    if !mount.info.is_ntfs() {
        return Err(Error::other("not ntfs"));
    }
    if mount.root != Path::new("/") || mounts.nested(base).next().is_some() {
        return Err(Error::other("bound subtree or nested mount"));
    }
    let mut device = File::open(&mount.info.source)?;
    let volume = ntfs::Ntfs::new(&mut device).map_err(Error::other)?;
    let root = volume
        .root_directory(&mut device)
        .map_err(Error::other)?
        .file_record_number();
    let relative = base
        .strip_prefix(&mount.info.mount_point)
        .map_err(Error::other)?;
    let record = find_subdir_record(&volume, &mut device, root, relative)
        .ok_or_else(|| Error::other("base directory not found in MFT"))?;
    Ok((volume, device, record))
}

pub fn find_subdir_record(
    ntfs: &ntfs::Ntfs,
    device: &mut File,
    start: u64,
    rel: &Path,
) -> Option<u64> {
    let mut record = start;
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        let name = name.to_str()?;
        let dir = ntfs.file(device, record).ok()?;
        let index = dir.directory_index(device).ok()?;
        let mut entries = index.entries();
        record = loop {
            let entry = entries.next(device)?.ok()?;
            let key = entry.key()?.ok()?;
            if key.namespace() != ntfs::structured_values::NtfsFileNamespace::Dos
                && key.name().to_string().ok()? == name
            {
                let child = checked_reference(ntfs, device, entry.file_reference())?;
                if !child.is_directory() {
                    return None;
                }
                break child.file_record_number();
            }
        };
    }
    Some(record)
}

pub enum Accounting<'a> {
    /// Logical bytes per name, falling back to the mounted filesystem at reparse points.
    Logical,
    /// Count names; optionally deduplicate bytes per subtree and across roots.
    Allocated {
        block_size: u64,
        shared: Option<&'a std::sync::Mutex<HashSet<u64>>>,
    },
    CountsOnly,
}

#[derive(Default)]
#[must_use = "check exact() before using MFT results for a filesystem listing"]
pub struct Totals {
    pub bytes: u64,
    pub unique_bytes: u64,
    pub dirs: u64,
    pub files: u64,
    pub incomplete: bool,
    /// Raw records cannot describe the mounted driver's directory allocations.
    pub estimated: bool,
}

impl Totals {
    pub fn exact(self) -> Option<Self> {
        (!self.estimated && !self.incomplete).then_some(self)
    }
}

pub fn scan_subtree(
    ntfs: &ntfs::Ntfs,
    device: &mut File,
    root: u64,
    hidden: bool,
    accounting: Accounting<'_>,
) -> Totals {
    let mut totals = Totals {
        estimated: matches!(accounting, Accounting::Allocated { .. }),
        ..Totals::default()
    };
    totals.incomplete = scan_checked(ntfs, device, root, hidden, accounting, &mut totals).is_none();
    totals
}

fn scan_checked(
    ntfs: &ntfs::Ntfs,
    device: &mut File,
    root: u64,
    hidden: bool,
    accounting: Accounting<'_>,
    totals: &mut Totals,
) -> Option<()> {
    let mut pending = vec![root];
    let mut directories = HashSet::new();
    let mut local = HashSet::new();
    let mut shared_links = Vec::new();
    while let Some(id) = pending.pop() {
        if !directories.insert(id) {
            return None;
        }
        let dir = ntfs.file(device, id).ok()?;
        if let Accounting::Allocated { block_size, .. } = accounting {
            totals.bytes = totals.bytes.checked_add(block_size)?;
            totals.unique_bytes = totals.unique_bytes.checked_add(block_size)?;
        }
        let index = dir.directory_index(device).ok()?;
        let mut entries = index.entries();
        while let Some(entry) = entries.next(device) {
            let entry = entry.ok()?;
            let key = entry.key()?.ok()?;
            if key.namespace() == ntfs::structured_values::NtfsFileNamespace::Dos {
                continue;
            }
            let name = key.name().to_string().ok()?;
            if name == "." || name == ".." || (!hidden && name.starts_with('.')) {
                continue;
            }
            let reference = entry.file_reference();
            let record = reference.file_record_number();
            let child = checked_reference(ntfs, device, reference)?;
            if child.is_directory() {
                totals.dirs = totals.dirs.checked_add(1)?;
                pending.push(record);
                continue;
            }
            totals.files = totals.files.checked_add(1)?;
            match accounting {
                // Match the live walker: logical bytes are counted per name.
                Accounting::Logical => {
                    let size = child
                        .data(device, "")?
                        .ok()?
                        .to_attribute()
                        .ok()?
                        .value_length();
                    totals.bytes = totals.bytes.checked_add(size)?;
                }
                Accounting::Allocated { block_size, shared } => {
                    let linked = shared.is_some() && child.hard_link_count() > 1;
                    if linked && !local.insert(record) {
                        continue;
                    }
                    let size = checked_allocation(&child, device, block_size)?;
                    totals.bytes = totals.bytes.checked_add(size)?;
                    if linked {
                        shared_links.push((record, size));
                    } else {
                        totals.unique_bytes = totals.unique_bytes.checked_add(size)?;
                    }
                }
                Accounting::CountsOnly => (),
            }
        }
    }
    // No lock for single-link records, no partial inserts on I/O failure.
    if let Accounting::Allocated {
        shared: Some(shared),
        ..
    } = accounting
    {
        for batch in shared_links.chunks(512) {
            let mut seen = shared.lock().ok()?;
            for &(record, size) in batch {
                if seen.insert(record) {
                    totals.unique_bytes = totals.unique_bytes.checked_add(size)?;
                }
            }
        }
    }
    Some(())
}

fn checked_allocation(file: &ntfs::NtfsFile, device: &mut File, block_size: u64) -> Option<u64> {
    let item = file.data(device, "")?.ok()?;
    let attr = item.to_attribute().ok()?;
    use ntfs::attribute_value::NtfsAttributeValue::*;
    match attr.value(device).ok()? {
        NonResident(value) => value.data_runs().try_fold(0u64, |sum, run| {
            let run = run.ok()?;
            if run.data_position().value().is_some() {
                sum.checked_add(run.allocated_size())
            } else {
                Some(sum)
            }
        }),
        AttributeListNonResident(_) => None,
        Resident(value) => Some(round_up(value.len(), block_size)),
    }
}

fn round_up(size: u64, block_size: u64) -> u64 {
    if size == 0 || block_size == 0 {
        return size;
    }
    size.saturating_add(block_size - 1) / block_size * block_size
}

pub fn best_filename(
    entry: &ntfs::NtfsIndexEntry<'_, ntfs::indexes::NtfsFileNameIndex>,
) -> Option<String> {
    let file_name = entry.key()?.ok()?;
    match file_name.namespace() {
        ntfs::structured_values::NtfsFileNamespace::Dos => None,
        _ => file_name.name().to_string().ok(),
    }
}

/// Validate a reference before descending. A reused record number or
/// reparse point cannot be assumed to represent the driver's view.
fn checked_reference<'a>(
    volume: &'a ntfs::Ntfs,
    device: &mut File,
    reference: ntfs::NtfsFileReference,
) -> Option<ntfs::NtfsFile<'a>> {
    let file = volume.file(device, reference.file_record_number()).ok()?;
    if file.sequence_number() != reference.sequence_number() || checked_reparse(&file, device)? {
        return None;
    }
    Some(file)
}

fn checked_reparse(file: &ntfs::NtfsFile, device: &mut File) -> Option<bool> {
    let mut attributes = file.attributes();
    while let Some(item) = attributes.next(device) {
        if item.ok()?.to_attribute().ok()?.ty().ok()? == ntfs::NtfsAttributeType::ReparsePoint {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_estimates_and_incomplete_totals() {
        assert!(
            Totals {
                estimated: true,
                ..Totals::default()
            }
            .exact()
            .is_none()
        );
        assert!(
            Totals {
                incomplete: true,
                ..Totals::default()
            }
            .exact()
            .is_none()
        );
        assert!(Totals::default().exact().is_some());
    }

    /// Set FSX_NTFS_TEST_IMAGE to ntfs-0.4.0/testdata/testfs1 from the
    /// dependency. Never mount or modify the fixture.
    #[test]
    #[ignore = "requires the ntfs crate testfs1 image"]
    fn verifies_mft_and_rejects_short_reads() {
        let image = std::path::PathBuf::from(std::env::var_os("FSX_NTFS_TEST_IMAGE").unwrap());
        let mut disk = File::open(&image).unwrap();
        let ntfs = ntfs::Ntfs::new(&mut disk).unwrap();
        let root = ntfs.root_directory(&mut disk).unwrap().file_record_number();
        let id = find_subdir_record(&ntfs, &mut disk, root, Path::new("many_subdirs")).unwrap();
        for mode in [Accounting::CountsOnly, Accounting::Logical] {
            // ntfs 0.4.0 reports an update-sequence error at record 255
            // on this image. Only accept an exact, independently known count.
            let totals = scan_subtree(&ntfs, &mut disk, id, true, mode);
            assert!(totals.dirs > 0);
            if let Some(result) = totals.exact() {
                assert_eq!((result.dirs, result.files, result.bytes), (512, 0, 0));
            }
            let sub = find_subdir_record(&ntfs, &mut disk, id, Path::new("1")).unwrap();
            let ok = scan_subtree(&ntfs, &mut disk, sub, true, Accounting::CountsOnly)
                .exact()
                .unwrap();
            assert_eq!((ok.dirs, ok.files), (0, 0));
        }
        #[cfg(all(feature = "scan", unix))]
        {
            for workers in [1, 4] {
                let children = listing::count_children(
                    &ntfs,
                    &mut disk,
                    id,
                    ["1".into(), "2".into()].into(),
                    &image,
                    true,
                    workers,
                )
                .unwrap();
                assert_eq!(
                    children,
                    [("1".into(), (1, 0)), ("2".into(), (1, 0))].into()
                );
            }
            let replacement = tempfile::NamedTempFile::new().unwrap();
            assert!(
                listing::count_children(
                    &ntfs,
                    &mut disk,
                    id,
                    ["1".into(), "2".into()].into(),
                    replacement.path(),
                    true,
                    2
                )
                .is_err()
            );
            assert!(
                listing::count_children(
                    &ntfs,
                    &mut disk,
                    id,
                    ["missing".into()].into(),
                    &image,
                    true,
                    1
                )
                .is_err()
            );
        }

        let mut empty = tempfile::tempfile().unwrap();
        let broken = scan_subtree(&ntfs, &mut empty, id, true, Accounting::CountsOnly);
        assert!(broken.incomplete && broken.exact().is_none());
    }
}
