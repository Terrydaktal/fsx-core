use std::collections::HashSet;
use std::fs::File;
use std::path::{Component, Path};

pub fn find_subdir_record(
    ntfs: &ntfs::Ntfs,
    device: &mut File,
    start: u64,
    rel: &Path,
) -> Option<u64> {
    let mut record = start;
    for component in rel.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let name = name.to_string_lossy();
        let dir = ntfs.file(device, record).ok()?;
        let index = dir.directory_index(device).ok()?;
        let mut entries = index.entries();
        record = loop {
            let Ok(entry) = entries.next(device)? else {
                continue;
            };
            if best_filename(&entry).as_deref() == Some(name.as_ref()) {
                break entry.file_reference().file_record_number();
            }
        };
    }
    Some(record)
}

pub enum Accounting<'a> {
    /// One logical data stream per record in a directory; omit reparse points.
    Logical,
    /// Count names; optionally deduplicate bytes per subtree and across roots.
    Allocated {
        block_size: u64,
        shared: Option<&'a std::sync::Mutex<HashSet<u64>>>,
    },
    CountsOnly,
}

#[derive(Default)]
pub struct Totals {
    pub bytes: u64,
    pub unique_bytes: u64,
    pub dirs: u64,
    pub files: u64,
}

pub fn scan_subtree(
    ntfs: &ntfs::Ntfs,
    device: &mut File,
    root: u64,
    hidden: bool,
    accounting: Accounting<'_>,
) -> Totals {
    let mut totals = Totals::default();
    let mut pending = vec![root];
    let mut directories = HashSet::new();
    let mut local = HashSet::new();
    let mut records = HashSet::new();
    while let Some(id) = pending.pop() {
        if !directories.insert(id) {
            continue;
        }
        let Ok(dir) = ntfs.file(device, id) else {
            continue;
        };
        if let Accounting::Allocated { block_size, .. } = accounting {
            totals.bytes = totals.bytes.saturating_add(block_size);
            totals.unique_bytes = totals.unique_bytes.saturating_add(block_size);
        }
        let Ok(index) = dir.directory_index(device) else {
            continue;
        };
        let mut entries = index.entries();
        records.clear();
        while let Some(entry) = entries.next(device) {
            let Ok(entry) = entry else { continue };
            let Some(name) = best_filename(&entry) else {
                continue;
            };
            if name == "." || name == ".." || (!hidden && name.starts_with('.')) {
                continue;
            }
            let record = entry.file_reference().file_record_number();
            if matches!(accounting, Accounting::Logical) && !records.insert(record) {
                continue;
            }
            let Ok(child) = ntfs.file(device, record) else {
                continue;
            };
            let reparse = is_reparse_point(&child, device);
            if child.is_directory() && !reparse {
                totals.dirs = totals.dirs.saturating_add(1);
                pending.push(record);
                continue;
            }
            match accounting {
                Accounting::Logical if reparse => continue,
                Accounting::Logical => {
                    totals.bytes = totals
                        .bytes
                        .saturating_add(data_logical_size(&child, device));
                }
                Accounting::Allocated { block_size, shared } => {
                    let include = shared.is_none() || local.insert(record);
                    let global = shared
                        .is_none_or(|seen| seen.lock().map_or(true, |mut set| set.insert(record)));
                    if include || global {
                        let size = data_allocated_size(&child, device, block_size);
                        if include {
                            totals.bytes = totals.bytes.saturating_add(size);
                        }
                        if global {
                            totals.unique_bytes = totals.unique_bytes.saturating_add(size);
                        }
                    }
                }
                Accounting::CountsOnly => (),
            }
            totals.files = totals.files.saturating_add(1);
        }
    }
    totals
}

pub fn data_logical_size(file: &ntfs::NtfsFile, device: &mut File) -> u64 {
    let Some(Ok(data_item)) = file.data(device, "") else {
        return 0;
    };
    let Ok(data_attr) = data_item.to_attribute() else {
        return 0;
    };
    data_attr
        .value(device)
        .map(|value| value.len())
        .unwrap_or(0)
}

pub fn data_allocated_size(file: &ntfs::NtfsFile, device: &mut File, block_size: u64) -> u64 {
    let Some(Ok(data_item)) = file.data(device, "") else {
        return 0;
    };
    let Ok(data_attr) = data_item.to_attribute() else {
        return 0;
    };
    if data_attr.is_resident() {
        return round_up(data_attr.value_length(), block_size);
    }
    let Ok(value) = data_attr.value(device) else {
        return 0;
    };
    match value {
        ntfs::attribute_value::NtfsAttributeValue::NonResident(value) => value
            .data_runs()
            .flatten()
            .filter(|run| run.data_position().value().is_some())
            .map(|run| run.allocated_size())
            .sum(),
        ntfs::attribute_value::NtfsAttributeValue::AttributeListNonResident(value) => {
            round_up(value.len(), block_size)
        }
        ntfs::attribute_value::NtfsAttributeValue::Resident(value) => {
            round_up(value.len(), block_size)
        }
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
        _ => Some(file_name.name().to_string_lossy().to_string()),
    }
}

pub fn is_reparse_point(file: &ntfs::NtfsFile, device: &mut File) -> bool {
    let mut attributes = file.attributes();
    while let Some(attribute_result) = attributes.next(device) {
        if let Ok(attribute_item) = attribute_result
            && let Ok(attribute) = attribute_item.to_attribute()
            && let Ok(attribute_type) = attribute.ty()
            && attribute_type == ntfs::NtfsAttributeType::ReparsePoint
        {
            return true;
        }
    }
    false
}
