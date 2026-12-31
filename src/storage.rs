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
                cpus.min(24)
            }
            (Self::Search { .. }, Nvme) => cpus.min(12),
            (Self::Search { default }, _) => kind.scan_threads(default.min(cpus)),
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
    endpoint_device_with_policy(path, crate::mount::FinalSymlinkPolicy::Follow)
}

fn endpoint_device_with_policy(
    path: &Path,
    policy: crate::mount::FinalSymlinkPolicy,
) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for parent in path.ancestors() {
            let probe = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            let meta = if parent == path && policy == crate::mount::FinalSymlinkPolicy::Preserve {
                probe.symlink_metadata()
            } else {
                probe.metadata()
            };
            match meta {
                Ok(meta) => return Some(meta.dev()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => break,
            }
        }
    }
    let _ = (path, policy);
    None
}

/// Work and telemetry can share device discovery, but must never use it as
/// evidence that a path or inode is unchanged. Cache only for one operation.
#[derive(Default)]
pub struct Devices {
    by_device: std::sync::Mutex<std::collections::HashMap<u64, std::sync::Arc<Device>>>,
}

#[derive(Debug)]
pub struct Device {
    pub id: u64,
    pub kind: StorageKind,
    /// Diskstats uses partition numbers; schedulers use parent queues.
    pub counters: Vec<(u64, u64)>,
    pub rotational_queues: Vec<String>,
}

impl Devices {
    pub fn endpoint(
        &self,
        path: &Path,
        policy: crate::mount::FinalSymlinkPolicy,
    ) -> Option<std::sync::Arc<Device>> {
        let id = endpoint_device_with_policy(path, policy)?;
        Some(self.at(path, id, policy))
    }

    pub fn at(
        &self,
        path: &Path,
        id: u64,
        policy: crate::mount::FinalSymlinkPolicy,
    ) -> std::sync::Arc<Device> {
        let mut devices = self.by_device.lock().unwrap_or_else(|e| e.into_inner());
        std::sync::Arc::clone(devices.entry(id).or_insert_with(|| {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                std::sync::Arc::new(linux::describe(path, id, policy))
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                let _ = (path, policy);
                std::sync::Arc::new(Device {
                    id,
                    kind: StorageKind::Unknown,
                    counters: Vec::new(),
                    rotational_queues: Vec::new(),
                })
            }
        }))
    }

    pub fn workers(&self, workload: Workload, path: &Path) -> usize {
        workload.workers(
            self.kind(path),
            std::thread::available_parallelism().map_or(1, usize::from),
        )
    }

    pub fn kind(&self, path: &Path) -> StorageKind {
        self.endpoint(path, crate::mount::FinalSymlinkPolicy::Follow)
            .map_or(StorageKind::Unknown, |d| d.kind)
    }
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

    use super::Device;
    use crate::mount::FinalSymlinkPolicy;

    fn number(id: u64) -> (u64, u64) {
        (libc::major(id) as u64, libc::minor(id) as u64)
    }

    pub(super) fn describe(path: &Path, id: u64, policy: FinalSymlinkPolicy) -> Device {
        let mut device = Device {
            id,
            kind: Unknown,
            counters: vec![],
            rotational_queues: vec![],
        };
        device.kind = resolve(path, id, policy, &mut Some(&mut device));
        if device.counters.is_empty() && libc::major(id) != 0 {
            device.counters.push(number(id));
        }
        device.counters.sort_unstable();
        device.counters.dedup();
        device.rotational_queues.sort_unstable();
        device.rotational_queues.dedup();
        device
    }

    pub(super) fn probe(path: &Path, device: u64) -> StorageKind {
        resolve(path, device, FinalSymlinkPolicy::Follow, &mut None)
    }

    fn resolve(
        path: &Path,
        device: u64,
        policy: FinalSymlinkPolicy,
        details: &mut Option<&mut Device>,
    ) -> StorageKind {
        let mut seen = HashSet::new();
        if libc::major(device) != 0 {
            return classify(&block(device), &mut seen, details);
        }
        let Some(mount) = crate::mount::mount_for_path_with_policy(path, policy) else {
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
        let kind = if mount.filesystem == "btrfs"
            && let Some(devices) = btrfs_members(Path::new("/sys/fs/btrfs"), &source)
        {
            members(devices, &mut seen, details)
        } else {
            classify(&source, &mut seen, details)
        };
        if let Some(out) = details
            && out.counters.is_empty()
        {
            out.counters.push(number(meta.rdev()));
        }
        kind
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
        details: &mut Option<&mut Device>,
    ) -> StorageKind {
        let mut kind = None;
        for entry in devices {
            let child = entry.map_or(Unknown, |e| classify(&e.path(), seen, details));
            if child == Hdd && details.is_none() {
                return Hdd;
            }
            kind = Some(kind.map_or(child, |prev| child.combine(prev)));
        }
        kind.unwrap_or(Unknown)
    }

    fn classify(
        link: &Path,
        seen: &mut HashSet<PathBuf>,
        details: &mut Option<&mut Device>,
    ) -> StorageKind {
        let Ok(raw) = link.canonicalize() else {
            return Unknown;
        };
        let dev = if raw.join("partition").exists() {
            raw.parent().unwrap_or(&raw)
        } else {
            &raw
        };
        if seen.len() >= 32 || !seen.insert(dev.to_owned()) {
            return Unknown;
        }
        let result = classify_node(dev, &raw, seen, details);
        seen.remove(dev);
        result
    }

    fn classify_node(
        dev: &Path,
        raw: &Path,
        seen: &mut HashSet<PathBuf>,
        details: &mut Option<&mut Device>,
    ) -> StorageKind {
        // A mapper's own queue cannot tell SATA from NVMe. Resolve LUKS,
        // LVM and RAID down to their devices before considering that queue.
        if let Ok(devices) = fs::read_dir(dev.join("slaves")) {
            let mut devices = devices.peekable();
            if devices.peek().is_some() {
                return members(devices, seen, details);
            }
        }
        if let Some(out) = details
            && let Ok(raw_id) = fs::read_to_string(raw.join("dev"))
            && let Some((major, minor)) = raw_id.trim().split_once(':')
            && let (Ok(major), Ok(minor)) = (major.parse(), minor.parse())
        {
            out.counters.push((major, minor));
        }
        let Ok(value) = fs::read_to_string(dev.join("queue/rotational")) else {
            return Unknown;
        };
        match value.trim() {
            "1" => {
                if let Some(out) = details
                    && let Some(name) = dev.file_name().and_then(|s| s.to_str())
                {
                    out.rotational_queues.push(name.to_owned());
                }
                Hdd
            }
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
            assert_eq!(classify(&dm, &mut seen, &mut None), Nvme);
            assert_eq!(classify(&ssd, &mut seen, &mut None), Ssd);
            let sys = root.join("btrfs");
            let devices = sys.join("uuid/devices");
            fs::create_dir_all(&devices).unwrap();
            symlink(&dm, devices.join("dm-1")).unwrap();
            symlink(&hdd, devices.join("sdb")).unwrap();
            assert_eq!(
                members(btrfs_members(&sys, &dm).unwrap(), &mut seen, &mut None),
                Hdd
            );
            symlink(&hdd, dm.join("slaves/sdb")).unwrap();
            fs::write(part.join("dev"), "259:1\n").unwrap();
            fs::write(hdd.join("dev"), "8:16\n").unwrap();
            let mut detail = Device {
                id: 0,
                kind: Unknown,
                counters: vec![],
                rotational_queues: vec![],
            };
            assert_eq!(classify(&dm, &mut seen, &mut Some(&mut detail)), Hdd);
            detail.counters.sort_unstable();
            assert_eq!(detail.counters, [(8, 16), (259, 1)]);
            assert_eq!(detail.rotational_queues, ["sdb"]);
            assert_eq!(classify(&dm, &mut seen, &mut None), Hdd);
            assert_eq!(
                classify(&root.join("missing"), &mut seen, &mut None),
                Unknown
            );
            fs::create_dir(ssd.join("slaves")).unwrap();
            symlink(&ssd, ssd.join("slaves/sdc")).unwrap();
            assert_eq!(classify(&ssd, &mut seen, &mut None), Unknown);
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

    #[cfg(unix)]
    #[test]
    fn endpoint_cache_preserves_link_policy_and_expires_with_owner() {
        use super::Devices;
        use crate::mount::FinalSymlinkPolicy::{Follow, Preserve};
        use std::sync::Arc;
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink("/proc", &link).unwrap();
        let devices = Devices::default();
        let containing = devices.endpoint(tmp.path(), Follow).unwrap();
        assert!(Arc::ptr_eq(
            &containing,
            &devices.endpoint(&link, Preserve).unwrap()
        ));
        assert_eq!(
            devices.endpoint(&link, Follow).map(|d| d.id),
            super::endpoint_device(std::path::Path::new("/proc"))
        );
        assert!(!Arc::ptr_eq(
            &containing,
            &Devices::default().endpoint(tmp.path(), Follow).unwrap()
        ));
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
