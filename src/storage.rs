//! Best-effort storage hints for a scan root. Never use these to decide which
//! entries to visit. Probe once per root/batch, not per directory or file.
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageKind {
    Hdd,
    Ssd,
    Nvme,
    Unknown,
}

/// Automatic worker budgets. Explicit CLI limits always take precedence.
#[derive(Clone, Copy, Debug)]
pub enum Workload {
    Search { default: usize },
    Metadata,
    Listing,
    Ntfs,
    Deletion,
}

impl Workload {
    pub fn for_path(self, root: &Path) -> usize {
        self.workers(
            for_path(root),
            std::thread::available_parallelism().map_or(1, usize::from),
        )
    }

    pub fn workers(self, kind: StorageKind, available: usize) -> usize {
        use StorageKind::*;
        let cpus = available.max(1);
        match (self, kind) {
            (Self::Ntfs, _) => kind.scan_threads(cpus.min(4)),
            (Self::Deletion, Hdd) => 1,
            (Self::Deletion, Nvme) => cpus.min(8),
            (Self::Deletion, _) => cpus.min(4),
            (Self::Listing, Nvme) if cfg!(any(target_os = "linux", target_os = "android")) => {
                cpus.min(32)
            }
            (Self::Search { default }, _) if kind != Nvme => kind.scan_threads(default.min(cpus)),
            _ => kind.scan_threads(cpus.min(16)),
        }
    }
}

impl StorageKind {
    /// Apply only to automatic settings. The caller owns explicit overrides.
    pub fn scan_threads(self, default: usize) -> usize {
        let default = default.max(1);
        match self {
            Self::Hdd => 1,
            Self::Ssd => default.min(8),
            Self::Nvme => default.min(16),
            Self::Unknown => default,
        }
    }

    /// Use the slowest member of a stacked device. Do not infer an all-NVMe
    /// array when one of its members could not be identified.
    pub fn combine(self, other: Self) -> Self {
        use StorageKind::*;
        match (self, other) {
            (Hdd, _) | (_, Hdd) => Hdd,
            (Unknown, _) | (_, Unknown) => Unknown,
            (Ssd, _) | (_, Ssd) => Ssd,
            _ => Nvme,
        }
    }
}

/// Resolve the device of a transfer endpoint, including not-yet-created
/// destinations. Do not infer the device on permission or I/O errors.
pub fn endpoint_device(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for parent in path.ancestors() {
            let probe = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            match probe.metadata() {
                Ok(meta) => return Some(meta.dev()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => break,
            }
        }
    }
    let _ = path;
    None
}

/// Probe an existing scan root. A missing mount must not inherit its parent's
/// storage policy; only transfer endpoints use the ancestor fallback.
pub fn for_path(path: &Path) -> StorageKind {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = path.metadata() {
            return for_device_at(path, meta.dev());
        }
    }
    let _ = path;
    StorageKind::Unknown
}

/// Reuse the root's st_dev if the caller already statted it. Btrfs and FUSE
/// can have anonymous device numbers: resolve their mount's block source instead.
pub fn for_device_at(path: &Path, device: u64) -> StorageKind {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        linux::probe(path, device)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (path, device);
        StorageKind::Unknown
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use super::StorageKind::{self, *};
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::{Path, PathBuf};

    fn block(device: u64) -> PathBuf {
        PathBuf::from(format!(
            "/sys/dev/block/{}:{}",
            libc::major(device),
            libc::minor(device)
        ))
    }

    pub(super) fn probe(path: &Path, device: u64) -> StorageKind {
        let mut seen = HashSet::new();
        if libc::major(device) != 0 {
            return classify(&block(device), &mut seen);
        }
        let Some(mount) = crate::mount::mount_for_path(path) else {
            return Unknown;
        };
        if !mount.source.starts_with("/dev") {
            return Unknown;
        }
        let Ok(meta) = mount.source.metadata() else {
            return Unknown;
        };
        if !meta.file_type().is_block_device() {
            return Unknown;
        }
        let source = block(meta.rdev());
        if mount.filesystem == "btrfs"
            && let Some(devices) = btrfs_members(Path::new("/sys/fs/btrfs"), &source)
        {
            return members(devices, &mut seen);
        }
        classify(&source, &mut seen)
    }

    fn btrfs_members(sys: &Path, source: &Path) -> Option<fs::ReadDir> {
        let dev = source.canonicalize().ok()?;
        let name = dev.file_name()?;
        for item in fs::read_dir(sys).ok()?.flatten() {
            let devices = item.path().join("devices");
            if devices.join(name).canonicalize().ok().as_ref() == Some(&dev) {
                return fs::read_dir(devices).ok();
            }
        }
        None
    }

    fn members(
        devices: impl Iterator<Item = std::io::Result<fs::DirEntry>>,
        seen: &mut HashSet<PathBuf>,
    ) -> StorageKind {
        let mut kind = None;
        for entry in devices {
            let child = entry.map_or(Unknown, |e| classify(&e.path(), seen));
            if child == Hdd {
                return Hdd;
            }
            kind = Some(kind.map_or(child, |prev| child.combine(prev)));
        }
        kind.unwrap_or(Unknown)
    }

    fn classify(link: &Path, seen: &mut HashSet<PathBuf>) -> StorageKind {
        let Ok(mut dev) = link.canonicalize() else {
            return Unknown;
        };
        if dev.join("partition").exists() {
            dev.pop();
        }
        if seen.len() >= 32 || !seen.insert(dev.clone()) {
            return Unknown;
        }
        let result = classify_node(&dev, seen);
        seen.remove(&dev);
        result
    }

    fn classify_node(dev: &Path, seen: &mut HashSet<PathBuf>) -> StorageKind {
        // A mapper's own queue cannot tell SATA from NVMe. Resolve LUKS,
        // LVM and RAID down to their devices before considering that queue.
        if let Ok(devices) = fs::read_dir(dev.join("slaves")) {
            let mut devices = devices.peekable();
            if devices.peek().is_some() {
                return members(devices, seen);
            }
        }
        let Ok(value) = fs::read_to_string(dev.join("queue/rotational")) else {
            return Unknown;
        };
        match value.trim() {
            "1" => Hdd,
            "0" if dev
                .file_name()
                .is_some_and(|n| n.as_encoded_bytes().starts_with(b"nvme")) =>
            {
                Nvme
            }
            "0" => Ssd,
            _ => Unknown,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn resolves_btrfs_mapper_partitions_and_mixed_members() {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let disk = |name: &str, value: &str| {
                let path = root.join(name);
                fs::create_dir_all(path.join("queue")).unwrap();
                fs::write(path.join("queue/rotational"), value).unwrap();
                path
            };
            let hdd = disk("sdb", "1\n");
            let ssd = disk("sdc", "0\n");
            let nvme = disk("nvme0n1", "0\n");
            let part = nvme.join("nvme0n1p1");
            fs::create_dir(&part).unwrap();
            fs::write(part.join("partition"), "1").unwrap();
            let dm = disk("dm-1", "0");
            fs::create_dir(dm.join("slaves")).unwrap();
            symlink(&part, dm.join("slaves/nvme0n1p1")).unwrap();
            let mut seen = HashSet::new();
            assert_eq!(classify(&dm, &mut seen), Nvme);
            assert_eq!(classify(&ssd, &mut seen), Ssd);
            let sys = root.join("btrfs");
            let devices = sys.join("uuid/devices");
            fs::create_dir_all(&devices).unwrap();
            symlink(&dm, devices.join("dm-1")).unwrap();
            symlink(&hdd, devices.join("sdb")).unwrap();
            assert_eq!(members(btrfs_members(&sys, &dm).unwrap(), &mut seen), Hdd);
            symlink(&hdd, dm.join("slaves/sdb")).unwrap();
            assert_eq!(classify(&dm, &mut seen), Hdd);
            assert_eq!(classify(&root.join("missing"), &mut seen), Unknown);
            fs::create_dir(ssd.join("slaves")).unwrap();
            symlink(&ssd, ssd.join("slaves/sdc")).unwrap();
            assert_eq!(classify(&ssd, &mut seen), Unknown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StorageKind::*;

    #[test]
    fn missing_mount_and_uncreated_transfer_target_are_distinct() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("not-mounted/subdir");
        assert_eq!(super::for_path(&missing), Unknown);
        assert_eq!(
            super::endpoint_device(&missing),
            super::endpoint_device(temp.path())
        );
        assert_eq!(
            super::endpoint_device(std::path::Path::new("")),
            super::endpoint_device(std::path::Path::new("."))
        );
    }

    #[test]
    fn worker_budgets_match_workload() {
        use super::Workload::*;
        for work in [Search { default: 8 }, Listing, Metadata, Deletion, Ntfs] {
            assert_eq!(work.workers(Hdd, 32), 1);
            assert_eq!(work.workers(Nvme, 0), 1);
            assert_eq!(work.workers(Nvme, 3), 3);
        }
        assert_eq!(Metadata.workers(Nvme, 32), 16);
        assert_eq!(Search { default: 4 }.workers(Unknown, 32), 4);
        assert_eq!(Deletion.workers(Ssd, 32), 4);
        assert_eq!(Ntfs.workers(Nvme, 32), 4);
    }

    #[test]
    fn automatic_threads_respect_media_and_existing_limits() {
        assert_eq!(Hdd.scan_threads(16), 1);
        assert_eq!(Ssd.scan_threads(16), 8);
        assert_eq!(Nvme.scan_threads(32), 16);
        assert_eq!(Unknown.scan_threads(12), 12);
        assert_eq!(Nvme.scan_threads(4), 4);
        assert_eq!(Hdd.combine(Unknown), Hdd);
        assert_eq!(Nvme.combine(Unknown), Unknown);
    }
}
