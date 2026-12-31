use crate::path::{realpath_allow_missing, realpath_preserve_final_symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountInfo {
    pub source: PathBuf,
    pub mount_point: PathBuf,
    pub filesystem: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinalSymlinkPolicy {
    Follow,
    Preserve,
}

pub fn mount_for_path(path: &Path) -> Option<MountInfo> {
    mount_for_path_with_policy(path, FinalSymlinkPolicy::Follow)
}

pub fn mount_for_path_with_policy(
    path: &Path,
    final_symlink_policy: FinalSymlinkPolicy,
) -> Option<MountInfo> {
    let probe = existing_probe_path(path)?;
    let probe = match final_symlink_policy {
        FinalSymlinkPolicy::Follow => realpath_allow_missing(&probe),
        FinalSymlinkPolicy::Preserve => realpath_preserve_final_symlink(&probe),
    };
    Some(MountTable::cached()?.containing(&probe)?.info.clone())
}

/// One namespace snapshot. Lookups walk path components, never string prefixes.
/// Keep live safety checks separate from the short-lived discovery cache.
#[derive(Debug)]
pub struct MountTable {
    records: Vec<MountRecord>,
    exact: std::collections::HashMap<PathBuf, usize>,
}

#[derive(Debug)]
pub struct MountRecord {
    pub id: u64,
    pub root: PathBuf,
    pub info: MountInfo,
}

impl MountInfo {
    pub fn is_ntfs(&self) -> bool {
        matches!(self.filesystem.as_str(), "ntfs" | "ntfs3" | "fuseblk")
    }
}

impl MountTable {
    pub fn fresh() -> std::io::Result<Self> {
        Self::parse(&std::fs::read("/proc/self/mountinfo")?)
    }

    pub fn parse(data: &[u8]) -> std::io::Result<Self> {
        let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid mountinfo");
        let mut records = Vec::new();
        let mut exact = std::collections::HashMap::new();
        for row in data.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            let mut fields = row.split(|byte| *byte == b' ');
            let id = std::str::from_utf8(fields.next().ok_or_else(invalid)?)
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid)?;
            let root = mount_path(fields.nth(2).ok_or_else(invalid)?);
            let mount_point = mount_path(fields.next().ok_or_else(invalid)?);
            // nsfs roots are identifiers such as net:[4026533120], not paths.
            if !mount_point.is_absolute()
                || root.as_os_str().is_empty()
                || !fields.any(|f| f == b"-")
            {
                return Err(invalid());
            }
            let filesystem =
                String::from_utf8_lossy(fields.next().ok_or_else(invalid)?).into_owned();
            let source = mount_path(fields.next().ok_or_else(invalid)?);
            let entry = MountRecord {
                id,
                root,
                info: MountInfo {
                    source,
                    mount_point,
                    filesystem,
                },
            };
            if let Some(&i) = exact.get(&entry.info.mount_point) {
                records[i] = entry;
            } else {
                exact.insert(entry.info.mount_point.clone(), records.len());
                records.push(entry);
            }
        }
        if records.is_empty() {
            return Err(invalid());
        }
        Ok(Self { records, exact })
    }

    /// For scheduling and non-destructive path classification only.
    pub fn cached() -> Option<Arc<Self>> {
        type MountCache = Option<(Instant, Arc<MountTable>)>;
        static CACHE: OnceLock<Mutex<MountCache>> = OnceLock::new();
        let mut guard = CACHE.get_or_init(|| Mutex::new(None)).lock().ok()?;
        if let Some((created, mounts)) = guard.as_ref()
            && created.elapsed() < Duration::from_secs(5)
        {
            return Some(Arc::clone(mounts));
        }
        let mounts = Arc::new(Self::fresh().ok()?);
        *guard = Some((Instant::now(), Arc::clone(&mounts)));
        Some(mounts)
    }

    pub fn entries(&self) -> impl Iterator<Item = &MountRecord> {
        self.records.iter()
    }

    pub fn exact(&self, location: &Path) -> Option<&MountRecord> {
        self.exact.get(location).map(|&id| &self.records[id])
    }

    /// No path resolution or filesystem access. Caller supplies a physical path.
    pub fn containing(&self, location: &Path) -> Option<&MountRecord> {
        location
            .ancestors()
            .find_map(|ancestor| self.exact(ancestor))
    }

    pub fn nested<'a>(&'a self, root: &'a Path) -> impl Iterator<Item = &'a Path> {
        self.entries()
            .map(|entry| entry.info.mount_point.as_path())
            .filter(move |path| *path != root && path.starts_with(root))
    }
}

pub fn existing_probe_path(path: &Path) -> Option<PathBuf> {
    let mut probe = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    };
    loop {
        if std::fs::symlink_metadata(&probe).is_ok() {
            return Some(probe);
        }
        if !probe.pop() {
            return None;
        }
    }
}

pub fn unescape_mount_field(field: &str) -> String {
    String::from_utf8_lossy(&decode_mount_field(field.as_bytes())).into_owned()
}

/// Parse a single mountinfo row without caching the caller's live mount table.
pub fn parse_mountpoint(line: &[u8]) -> Option<PathBuf> {
    Some(mount_path(line.split(|b| *b == b' ').nth(4)?))
}

fn mount_path(field: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(decode_mount_field(field)))
    }
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(&decode_mount_field(field)).as_ref())
}

pub fn decode_mount_field(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 3 < bytes.len() {
            let octal = [bytes[index + 1], bytes[index + 2], bytes[index + 3]];
            if octal[0] <= b'3' && octal.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
                output.push((octal[0] - b'0') * 64 + (octal[1] - b'0') * 8 + (octal[2] - b'0'));
                index += 4;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    output
}

#[cfg(test)]
mod table_tests {
    use super::*;
    #[test]
    fn disjoint_prefixes_binds_and_stacked_mounts() {
        let table = MountTable::parse(
            br"1 2 0:1 / / rw - ext4 dev rw
2 1 0:2 / /mnt/a rw - tmpfs tmpfs rw
3 1 0:3 / /mnt/a rw shared:3 - ntfs3 /dev/has\040space rw
4 3 0:3 /a /mnt/a/bind rw - ext4 /dev/id rw
5 1 0:5 net:[1234] /run/netns/example rw - nsfs nsfs rw",
        )
        .unwrap();
        let a = table.containing(Path::new("/mnt/a/a")).unwrap();
        assert_eq!(a.id, 3);
        assert!(a.info.is_ntfs());
        assert_eq!(a.info.source, Path::new("/dev/has space"));
        assert_eq!(table.containing(Path::new("/mnt/ab")).unwrap().id, 1);
        assert_eq!(
            table.nested(Path::new("/mnt/a")).collect::<Vec<_>>(),
            [Path::new("/mnt/a/bind")]
        );
        assert_eq!(
            table.exact(Path::new("/mnt/a/bind")).unwrap().root,
            Path::new("/a")
        );
        for bad in ["", "bad", "1 2 0:4 / / rw"] {
            assert!(MountTable::parse(bad.as_bytes()).is_err());
        }
    }
}
