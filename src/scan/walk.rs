//! Streaming searches with caller-owned filtering. No sorting, eager path
//! construction for files, or retained tree. Children are only scheduled after
//! the whole directory has been examined, so a marker can prune its siblings.
use crate::EntryKind;
use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Descend for a directory, otherwise continue.
    Visit,
    /// Skip this entry.
    Skip,
    /// Stop reading and discard pending subdirectories of this directory.
    Prune,
}

/// Read a single directory without following a final symlink. A false result
/// means the caller pruned the directory or its device was outside the scan.
pub fn entries(
    dir: &Path,
    device: Option<u64>,
    mut visit: impl FnMut(&OsStr, EntryKind) -> io::Result<Action>,
) -> io::Result<bool> {
    read(dir, device, |e| visit(e.name, e.kind))
}

/// Directory-relative metadata is lazy. Names and directory handles are
/// borrowed only for the duration of a single visitor callback.
pub struct Entry<'a> {
    pub dir: &'a Path,
    pub name: &'a OsStr,
    pub kind: EntryKind,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fd: std::os::fd::BorrowedFd<'a>,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    raw: &'a std::ffi::CStr,
}

impl<'a> Entry<'a> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn for_metadata(
        dir: &'a Path,
        fd: std::os::fd::BorrowedFd<'a>,
        raw: &'a std::ffi::CStr,
    ) -> Self {
        use std::os::unix::ffi::OsStrExt;
        Self {
            dir,
            name: OsStr::from_bytes(raw.to_bytes()),
            kind: EntryKind::Other,
            fd,
            raw,
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(self.name)
    }

    /// Returns the same no-follow snapshot as metadata_snapshot_for, plus birth
    /// time where available. The fallback also supports kernels without statx.
    pub fn metadata(
        &self,
    ) -> io::Result<(
        crate::metadata::MetadataSnapshot,
        Option<std::time::SystemTime>,
    )> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use rustix::fs::{AtFlags, StatxFlags, StatxTimestamp, makedev, statx};
            use std::time::{Duration, UNIX_EPOCH};
            let required = StatxFlags::TYPE
                | StatxFlags::MODE
                | StatxFlags::INO
                | StatxFlags::SIZE
                | StatxFlags::BLOCKS
                | StatxFlags::NLINK
                | StatxFlags::MTIME;
            match statx(
                self.fd,
                self.raw,
                AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
                required | StatxFlags::BTIME,
            ) {
                Ok(st) if st.stx_mask & required.bits() == required.bits() => {
                    let timestamp = |t: StatxTimestamp| {
                        let seconds = Duration::from_secs(t.tv_sec.unsigned_abs());
                        let base = if t.tv_sec < 0 {
                            UNIX_EPOCH.checked_sub(seconds)
                        } else {
                            UNIX_EPOCH.checked_add(seconds)
                        };
                        base?.checked_add(Duration::from_nanos(t.tv_nsec.into()))
                    };
                    let kind = match u32::from(st.stx_mode) & libc::S_IFMT {
                        libc::S_IFREG => EntryKind::File,
                        libc::S_IFDIR => EntryKind::Directory,
                        libc::S_IFLNK => EntryKind::Symlink,
                        _ => EntryKind::Other,
                    };
                    let created = if st.stx_mask & StatxFlags::BTIME.bits() != 0 {
                        timestamp(st.stx_btime)
                    } else {
                        None
                    };
                    return Ok((
                        crate::metadata::MetadataSnapshot {
                            kind,
                            logical_size: st.stx_size,
                            allocated_size: st.stx_blocks.saturating_mul(512),
                            device: Some(makedev(st.stx_dev_major, st.stx_dev_minor)),
                            inode: Some(st.stx_ino),
                            links: Some(st.stx_nlink.into()),
                            mode: Some(st.stx_mode.into()),
                            modified: timestamp(st.stx_mtime),
                        },
                        created,
                    ));
                }
                Err(e)
                    if e != rustix::io::Errno::NOSYS
                        && e != rustix::io::Errno::INVAL
                        && e != rustix::io::Errno::PERM =>
                {
                    return Err(e.into());
                }
                _ => {}
            }
        }
        let meta = fs::symlink_metadata(self.path())?;
        Ok((
            crate::metadata::metadata_snapshot(&meta),
            meta.created().ok(),
        ))
    }
}

pub fn read(
    dir: &Path,
    device: Option<u64>,
    visit: impl FnMut(&Entry<'_>) -> io::Result<Action>,
) -> io::Result<bool> {
    read_inner::<true>(dir, device, visit)
}

/// For visitors that always stat entries themselves. Leave DT_UNKNOWN as
/// Other so a failed lookup is handled per entry instead of ending the read.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn read_for_metadata(
    dir: &Path,
    visit: impl FnMut(&Entry<'_>) -> io::Result<Action>,
) -> io::Result<bool> {
    read_inner::<false>(dir, None, visit)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn open_directory(dir: &Path) -> io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open};
    Ok(open(
        dir,
        OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::RDONLY,
        Mode::empty(),
    )?)
}

fn read_inner<const RESOLVE_UNKNOWN: bool>(
    dir: &Path,
    device: Option<u64>,
    mut visit: impl FnMut(&Entry<'_>) -> io::Result<Action>,
) -> io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use rustix::fs::{FileType, RawDir, fstat};
        use std::{mem::MaybeUninit, os::unix::ffi::OsStrExt};
        let fd = open_directory(dir)?;
        if let Some(dev) = device
            && fstat(&fd)?.st_dev as u64 != dev
        {
            return Ok(false);
        }
        let mut buffer = [MaybeUninit::uninit(); 16384];
        use std::os::fd::AsFd;
        let mut iter = RawDir::new(&fd, &mut buffer);
        while let Some(result) = iter.next() {
            let e = result?;
            let bytes = e.file_name().to_bytes();
            if matches!(bytes, b"." | b"..") {
                continue;
            }
            let name = OsStr::from_bytes(bytes);
            let kind = match e.file_type() {
                FileType::Directory => EntryKind::Directory,
                FileType::RegularFile => EntryKind::File,
                FileType::Symlink => EntryKind::Symlink,
                FileType::Unknown if RESOLVE_UNKNOWN => {
                    EntryKind::from_file_type(fs::symlink_metadata(dir.join(name))?.file_type())
                }
                _ => EntryKind::Other,
            };
            if visit(&Entry {
                dir,
                name,
                kind,
                fd: fd.as_fd(),
                raw: e.file_name(),
            })? == Action::Prune
            {
                return Ok(false);
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let meta = fs::symlink_metadata(dir)?;
        if meta.is_symlink() {
            return Ok(false);
        }
        #[cfg(unix)]
        if let Some(dev) = device
            && std::os::unix::fs::MetadataExt::dev(&meta) != dev
        {
            return Ok(false);
        }
        for e in fs::read_dir(dir)? {
            let e = e?;
            if visit(&Entry {
                dir,
                name: &e.file_name(),
                kind: EntryKind::from_file_type(e.file_type()?),
            })? == Action::Prune
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Methods can run concurrently in the caller's Rayon pool. Depth zero is
/// the root directory. No directory descriptor is held across recursion.
pub trait Visitor: Sync {
    fn entry(&self, dir: &Path, depth: usize, name: &OsStr, kind: EntryKind) -> Action;
    fn complete(&self, _dir: &Path, _depth: usize) {}
    fn error(&self, dir: &Path, depth: usize, error: io::Error);
}

pub fn parallel(
    pool: &rayon::ThreadPool,
    roots: &[(PathBuf, Option<u64>)],
    visitor: &impl Visitor,
) {
    pool.scope(|scope| {
        for (path, dev) in roots {
            scope.spawn(move |scope| descend(scope, visitor, path, 0, *dev));
        }
    })
}

fn descend<'s>(
    scope: &rayon::Scope<'s>,
    visitor: &'s impl Visitor,
    path: &Path,
    depth: usize,
    device: Option<u64>,
) {
    let mut children = Vec::new();
    let result = entries(path, device, |name, kind| {
        let action = visitor.entry(path, depth, name, kind);
        if kind.is_dir() && action == Action::Visit {
            children.push(path.join(name))
        }
        Ok(action)
    });
    match result {
        Ok(true) => {
            visitor.complete(path, depth);
            for child in children {
                scope.spawn(move |s| descend(s, visitor, &child, depth + 1, device));
            }
        }
        Ok(false) => {}
        Err(error) => visitor.error(path, depth, error),
    }
}

/// Iterative depth-first walk for callers already parallelising across roots.
/// Aborts on the first error. Pruning discards any children queued by this directory.
pub fn serial(
    root: &Path,
    device: Option<u64>,
    mut visit: impl FnMut(&Path, &OsStr, EntryKind) -> io::Result<Action>,
) -> io::Result<()> {
    serial_with_errors(
        root,
        device,
        |e| visit(e.dir, e.name, e.kind),
        |_, error| Err(error),
    )
}

/// Iterative walk with a per-directory error policy. Return Ok(()) from
/// on_error to keep scanning other subtrees after an unreadable directory.
pub fn serial_with_errors(
    root: &Path,
    device: Option<u64>,
    mut visit: impl FnMut(&Entry<'_>) -> io::Result<Action>,
    mut on_error: impl FnMut(&Path, io::Error) -> io::Result<()>,
) -> io::Result<()> {
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        let start = stack.len();
        let complete = read(&dir, device, |entry| {
            let action = visit(entry)?;
            if entry.kind.is_dir() && action == Action::Visit {
                stack.push(entry.path());
            }
            Ok(action)
        });
        match complete {
            Ok(true) => {}
            Ok(false) => stack.truncate(start),
            Err(e) => on_error(&dir, e)?,
        }
    }
    Ok(())
}

/// Best-effort file enumeration for read-only summaries. An explicitly named
/// root may be a file or a directory symlink. Nested symlinks are skipped.
/// Use a Visitor directly when errors must invalidate a result.
pub fn for_each_file(
    pool: &rayon::ThreadPool,
    root: &Path,
    include_hidden: bool,
    max_depth: Option<usize>,
    visit: impl Fn(PathBuf) + Sync,
) {
    struct Files<F> {
        include_hidden: bool,
        limit: usize,
        visit: F,
    }
    impl<F: Fn(PathBuf) + Sync> Visitor for Files<F> {
        fn entry(&self, dir: &Path, depth: usize, name: &OsStr, kind: EntryKind) -> Action {
            if !self.include_hidden && name.as_encoded_bytes().starts_with(b".") {
                return Action::Skip;
            }
            if kind.is_file() {
                (self.visit)(dir.join(name));
            } else if kind.is_dir() && depth + 1 < self.limit {
                return Action::Visit;
            }
            Action::Skip
        }
        fn error(&self, _: &Path, _: usize, _: io::Error) {}
    }
    if root.is_file() {
        visit(root.to_owned());
        return;
    }
    let limit = max_depth.unwrap_or(usize::MAX);
    if limit != 0 {
        let start = if root.is_symlink() {
            root.join(".")
        } else {
            root.to_owned()
        };
        parallel(
            pool,
            &[(start, None)],
            &Files {
                include_hidden,
                limit,
                visit,
            },
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, symlink},
    };
    use std::sync::Mutex;

    #[test]
    fn serial_and_parallel_preserve_names_and_respect_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let hidden = root.join(".hidden");
        fs::create_dir(&hidden).unwrap();
        let odd = hidden.join(OsStr::from_bytes(b"x\xff"));
        fs::write(&odd, []).unwrap();
        fs::write(root.join("visible"), []).unwrap();
        symlink(root, hidden.join("loop")).unwrap();
        let dev = root.metadata().unwrap().dev();
        let mut seen = vec![];
        serial(root, Some(dev), |dir, name, kind| {
            if kind.is_file() {
                seen.push(dir.join(name));
            }
            Ok(Action::Visit)
        })
        .unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let files = |hidden, limit| {
            let out = Mutex::new(Vec::new());
            for_each_file(&pool, root, hidden, limit, |p| out.lock().unwrap().push(p));
            let mut out = out.into_inner().unwrap();
            out.sort();
            out
        };
        seen.sort();
        assert_eq!(seen, vec![odd, root.join("visible")]);
        assert_eq!(files(true, None), seen);
        assert_eq!(files(false, None), vec![root.join("visible")]);
        assert_eq!(files(true, Some(1)), files(false, None));
        assert!(files(true, Some(0)).is_empty());
        assert!(!entries(root, Some(dev ^ 1), |_, _| panic!()).unwrap());
    }

    #[test]
    fn relative_stat_matches_std_including_symlinks_hardlinks_and_pre_epoch_times() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let p = root.join("one");
        let f = fs::File::create(&p).unwrap();
        f.set_len(1048576).unwrap();
        let _ = f.set_modified(std::time::UNIX_EPOCH - std::time::Duration::from_millis(1500));
        fs::hard_link(&p, root.join("two")).unwrap();
        symlink("missing", root.join("dangling")).unwrap();
        fs::create_dir(root.join("directory")).unwrap();
        let mut count = 0;
        read(root, None, |entry| {
            let actual = entry.metadata()?;
            let std = entry.path().symlink_metadata()?;
            let expected = crate::metadata::metadata_snapshot(&std);
            assert_eq!(actual.0.kind, expected.kind);
            assert_eq!(actual.0.hardlink_key(), expected.hardlink_key());
            assert_eq!(actual.0.logical_size, expected.logical_size);
            assert_eq!(actual.0.allocated_size, expected.allocated_size);
            assert_eq!(actual.0.links, expected.links);
            assert_eq!(actual.0.mode, expected.mode);
            assert_eq!(actual.0.modified, expected.modified);
            assert_eq!(actual.1, std.created().ok());
            count += 1;
            Ok(Action::Skip)
        })
        .unwrap();
        assert_eq!(count, 4);
    }

    #[test]
    fn marker_prunes_even_previously_queued_children() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/child"), []).unwrap();
        fs::write(root.join("stop"), []).unwrap();
        serial(root, None, |dir, name, _| {
            assert_eq!(dir, root);
            Ok(if name == "stop" {
                Action::Prune
            } else {
                Action::Visit
            })
        })
        .unwrap();
        struct Stop;
        impl Visitor for Stop {
            fn entry(&self, _: &Path, depth: usize, name: &OsStr, _: EntryKind) -> Action {
                assert_eq!(depth, 0);
                if name == "stop" {
                    Action::Prune
                } else {
                    Action::Visit
                }
            }
            fn complete(&self, _: &Path, _: usize) {
                panic!("pruned directory reported complete")
            }
            fn error(&self, _: &Path, _: usize, e: io::Error) {
                panic!("{e}")
            }
        }
        parallel(
            &rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .build()
                .unwrap(),
            &[(root.to_owned(), None)],
            &Stop,
        );
    }
}
