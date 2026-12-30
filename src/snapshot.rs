//! Unearth's read-only path snapshot format. Does not require the SQLite feature.
use std::{
    fs::File,
    io::{self, BufRead, Read},
    path::PathBuf,
};

pub const MAGIC: &[u8; 8] = b"UNRTHS01";
const MAX_PATH: usize = 1024 * 1024;

fn base_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
}

pub fn cache_dir() -> Option<PathBuf> {
    Some(base_dir()?.join("fsx"))
}
pub fn legacy_cache_dir() -> Option<PathBuf> {
    Some(base_dir()?.join("unearth"))
}

pub fn stable_root_hash(root: &str) -> u64 {
    root.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn filename(root: &str) -> String {
    format!("{:016x}.snapshot", stable_root_hash(root))
}

pub fn path(root: &str) -> Option<PathBuf> {
    Some(cache_dir()?.join("index").join(filename(root)))
}

pub fn open(root: &str) -> io::Result<File> {
    let current = path(root).ok_or(io::ErrorKind::NotFound)?;
    match File::open(current) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => File::open(
            legacy_cache_dir()
                .ok_or(io::ErrorKind::NotFound)?
                .join("index")
                .join(filename(root)),
        ),
        result => result,
    }
}

fn bytes<const N: usize>(reader: &mut impl Read) -> Option<[u8; N]> {
    let mut buf = [0; N];
    reader.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Callers must publish accumulated output only on success. Unselected paths
/// are skipped without allocation but still contribute to header validation.
pub fn read(
    mut reader: impl BufRead,
    root: &str,
    select: impl Fn(u8) -> bool,
    mut visit: impl FnMut(String),
) -> Option<usize> {
    if &bytes::<8>(&mut reader)? != MAGIC {
        return None;
    }
    let len = u32::from_le_bytes(bytes(&mut reader)?) as usize;
    if len != root.len() || len > MAX_PATH {
        return None;
    }
    let mut stored = vec![0; len];
    reader.read_exact(&mut stored).ok()?;
    if stored != root.as_bytes() {
        return None;
    }
    let all = u64::from_le_bytes(bytes(&mut reader)?);
    let mut files = u64::from_le_bytes(bytes(&mut reader)?);
    let mut dirs = u64::from_le_bytes(bytes(&mut reader)?);
    if files.checked_add(dirs)? > all {
        return None;
    }
    let mut selected = 0usize;
    for _ in 0..all {
        let [kind] = bytes(&mut reader)?;
        match kind {
            0 => files = files.checked_sub(1)?,
            1 => dirs = dirs.checked_sub(1)?,
            _ => (),
        }
        let len = u32::from_le_bytes(bytes(&mut reader)?) as usize;
        if len == 0 || len > MAX_PATH {
            return None;
        }
        if select(kind) {
            let mut path = vec![0; len];
            reader.read_exact(&mut path).ok()?;
            visit(String::from_utf8(path).ok()?);
            selected = selected.checked_add(1)?;
        } else {
            let mut left = len;
            while left > 0 {
                let n = reader.fill_buf().ok()?.len().min(left);
                if n == 0 {
                    return None;
                }
                reader.consume(n);
                left -= n;
            }
        }
    }
    (files == 0 && dirs == 0 && reader.fill_buf().ok()?.is_empty()).then_some(selected)
}

#[test]
fn invalid_counts_for_skipped_kinds_are_rejected() {
    let mut data = MAGIC.to_vec();
    data.extend_from_slice(&1u32.to_le_bytes());
    data.push(b'/');
    for value in [1u64, 1, 0] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    data.push(1);
    data.extend_from_slice(&3u32.to_le_bytes());
    data.extend_from_slice(b"/d/");
    assert_eq!(read(&data[..], "/", |_| false, |_| unreachable!()), None);
}
