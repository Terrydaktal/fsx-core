//! Native deletion of caller-authorized entries. No selection or permission repair.
use crate::{
    discovery::scan_with_pool,
    storage::{self, StorageKind},
};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RawDir, ResolveFlags};
use rustix::io::Errno;
use std::ffi::{CStr, OsStr};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

fn workers(kind: StorageKind, cpus: usize) -> usize {
    storage::Workload::Deletion.workers(kind, cpus)
}

pub fn worker_budget(root: &Path) -> usize {
    if rayon::current_thread_index().is_some() {
        return 1;
    }
    workers(
        storage::for_path(root),
        std::thread::available_parallelism().map_or(1, usize::from),
    )
}

/// Parallelize independent manifest entries, never an ordered directory pass.
/// A chunk reuses one parent descriptor while processing adjacent siblings.
pub fn for_each_entry<T: Sync>(
    root: &Path,
    entries: &[T],
    path: impl Fn(&T) -> &Path + Sync,
    visit: impl Fn(&T, &Entry<'_>) -> io::Result<()> + Sync,
) -> io::Result<()> {
    use rayon::prelude::*;
    if entries.is_empty() {
        return Ok(());
    }
    let anchor = Directory::open(root)?;
    let process = |chunk: &[T]| {
        let mut cached = None;
        let mut previous = Path::new("");
        for item in chunk {
            let relative = path(item);
            validate(relative)?;
            let parent = relative.parent().unwrap();
            if parent != previous {
                cached = if parent.as_os_str().is_empty() {
                    None
                } else {
                    match anchor.child(parent) {
                        Ok(dir) => Some(dir),
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) =>
                        {
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                };
                previous = parent;
            }
            let entry = cached
                .as_ref()
                .unwrap_or(&anchor)
                .entry(relative.file_name().unwrap())?;
            visit(item, &entry)?;
        }
        Ok(())
    };
    let mut threads = (entries.len() / 256).min(worker_budget(root));
    // Concurrent unlinks in the same directory contend on the directory lock.
    if threads > 4 {
        let parent = path(&entries[0]).parent();
        if entries.iter().all(|item| path(item).parent() == parent) {
            threads = 4;
        }
    }
    if threads > 1
        && let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).build()
    {
        let grain = entries.len().div_ceil(threads * 8).clamp(64, 1024);
        return pool.install(|| entries.par_chunks(grain).try_for_each(process));
    }
    process(entries)
}

fn validate(path: &Path) -> io::Result<()> {
    if path.file_name().is_none()
        || path.as_os_str().as_bytes().ends_with(b"/.")
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a relative deletion target",
        ));
    }
    Ok(())
}

/// Pinned parent for a group of siblings. All leaf operations are non-recursive.
pub struct Directory {
    fd: File,
    pool: OnceLock<Option<rayon::ThreadPool>>,
}

impl Directory {
    fn from_file(fd: File) -> Self {
        Self {
            fd,
            pool: OnceLock::new(),
        }
    }

    fn workers(&self, threads: usize) -> Option<&rayon::ThreadPool> {
        self.pool
            .get_or_init(|| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .ok()
            })
            .as_ref()
            .filter(|pool| pool.current_num_threads() == threads)
    }

    pub fn open(root: &Path) -> io::Result<Self> {
        Self::open_with(root, OFlags::PATH).map(Self::from_file)
    }

    /// Pin a physical path without requesting directory read permission.
    pub fn open_handle(path: &Path) -> io::Result<File> {
        Self::open_with(path, OFlags::PATH)
    }

    /// Open the final directory for descriptor-relative metadata updates and
    /// sync. No symlinks in any component; ancestors need search permission only.
    pub fn open_for_sync(root: &Path) -> io::Result<File> {
        Self::open_with(root, OFlags::RDONLY)
    }

    fn open_with(root: &Path, access: OFlags) -> io::Result<File> {
        if root.components().any(|c| c == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "parent traversal",
            ));
        }
        let root = if root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            root
        };
        // Some Android kernels disallow openat2 in the app sandbox. Keep
        // O_PATH on the ancestors so traversing / needs no read permission.
        #[cfg(not(target_os = "android"))]
        match fs::openat2(
            fs::CWD,
            root,
            access | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        ) {
            Ok(fd) => return Ok(fd.into()),
            Err(Errno::NOSYS) => {}
            Err(err) => return Err(err.into()),
        }
        Self::open_by_component(root, access)
    }

    fn open_by_component(root: &Path, access: OFlags) -> io::Result<File> {
        let physical = OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let start = if root.is_absolute() { "/" } else { "." };
        let mut fd = fs::open(start, physical | OFlags::PATH, Mode::empty())?;
        for component in root.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => {
                    fd = fs::openat(&fd, name, physical | OFlags::PATH, Mode::empty())?
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "parent traversal",
                    ));
                }
            }
        }
        if access != OFlags::PATH {
            fd = fs::openat(&fd, ".", access | physical, Mode::empty())?;
        }
        Ok(fd.into())
    }

    fn resolve(&self, path: &Path, access: OFlags) -> io::Result<File> {
        Ok(fs::openat2(
            &self.fd,
            path,
            access | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?
        .into())
    }

    pub fn child(&self, relative: &Path) -> io::Result<Self> {
        validate(relative)?;
        self.resolve(relative, OFlags::PATH).map(Self::from_file)
    }

    pub fn entry<'a>(&'a self, name: &'a OsStr) -> io::Result<Entry<'a>> {
        if Path::new(name).file_name() != Some(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected one basename",
            ));
        }
        Ok(Entry { parent: self, name })
    }

    /// Resolve an ordered manifest item without crossing a mount or symlink.
    pub fn with_entry<T>(
        &self,
        path: &Path,
        visit: impl FnOnce(&Entry<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        validate(path)?;
        let parent = self.parent(path)?.map(Self::from_file);
        visit(
            &parent
                .as_ref()
                .unwrap_or(self)
                .entry(path.file_name().unwrap())?,
        )
    }

    fn parent(&self, path: &Path) -> io::Result<Option<File>> {
        let parent = path.parent().expect("validated relative path");
        if parent.as_os_str().is_empty() {
            Ok(None)
        } else {
            self.resolve(parent, OFlags::PATH).map(Some)
        }
    }

    /// Remove only this selected tree. Non-directory leaves are never followed.
    pub fn remove_tree(&self, path: &Path, threads: usize) -> io::Result<()> {
        self.remove_disjoint(std::iter::once(path), threads)
    }

    /// The caller must supply non-overlapping relative paths. Finish all
    /// in-flight work before returning. Never mask a non-retryable failure
    /// with a permission error that might trigger a caller's recovery path.
    pub fn remove_disjoint<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
        threads: usize,
    ) -> io::Result<()> {
        let mut tasks = Vec::new();
        for path in paths {
            validate(path)?;
            tasks.push(Task {
                path: path.to_owned(),
                parent: None,
            });
        }
        let failure = OnceLock::new();
        let denied = OnceLock::new();
        let threads = threads.clamp(1, 8);
        scan_with_pool(
            tasks,
            threads,
            8,
            |_| false,
            || {
                let mut scratch = Scratch::default();
                let failure = &failure;
                let denied = &denied;
                move |task: &Task, pending: &mut Vec<Task>| {
                    if let Err(err) = self.visit(task, pending, &mut scratch, threads) {
                        let slot = if err.kind() == io::ErrorKind::PermissionDenied {
                            denied
                        } else {
                            failure
                        };
                        slot.get_or_init(|| {
                            io::Error::new(err.kind(), format!("{}: {err}", task.path.display()))
                        });
                    }
                }
            },
            || self.workers(threads),
        );
        failure
            .into_inner()
            .or_else(|| denied.into_inner())
            .map_or(Ok(()), Err)
    }

    fn visit(
        &self,
        task: &Task,
        pending: &mut Vec<Task>,
        scratch: &mut Scratch,
        threads: usize,
    ) -> io::Result<()> {
        let dir = match self.resolve(&task.path, OFlags::RDONLY) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return self.finish(task.parent.clone());
            }
            Err(e)
                if task.parent.is_none()
                    && matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) =>
            {
                let parent = self.parent(&task.path)?;
                fs::unlinkat(
                    parent.as_ref().unwrap_or(&self.fd),
                    task.path.file_name().unwrap(),
                    AtFlags::empty(),
                )?;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let ino = dir.metadata()?.ino();
        scratch.names.clear();
        scratch.dirs.clear();
        let mut nfiles = 0usize;
        let mut stream = RawDir::new(&dir, &mut scratch.buffer);
        while let Some(record) = stream.next() {
            let record = record?;
            let name = record.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let kind = if record.file_type() == FileType::Unknown {
                FileType::from_raw_mode(fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode)
            } else {
                record.file_type()
            };
            let names = if kind == FileType::Directory {
                &mut scratch.dirs
            } else {
                nfiles += 1;
                &mut scratch.names
            };
            names.extend_from_slice(name.to_bytes_with_nul());
        }
        // Finish reading first: mutating a directory can invalidate its cookies.
        let names = scratch.names.as_slice();
        let first_error = remove_files(&dir, names, nfiles, threads);
        let children = scratch.dirs.split_inclusive(|b| *b == 0);
        let base = pending.len();
        for child in children {
            let name = OsStr::from_bytes(&child[..child.len() - 1]);
            pending.push(Task {
                path: {
                    let mut path =
                        PathBuf::with_capacity(task.path.as_os_str().len() + 1 + name.len());
                    path.push(&task.path);
                    path.push(name);
                    path
                },
                parent: None,
            });
        }
        let count = pending.len() - base;
        if count == 0 {
            if let Some(error) = first_error {
                return Err(error.into());
            }
            self.rmdir(&task.path, ino)?;
            return self.finish(task.parent.clone());
        }
        let parent = Arc::new(Parent {
            path: task.path.clone(),
            ino,
            // A failed file unlink must not produce a secondary ENOTEMPTY.
            remaining: AtomicUsize::new(count + usize::from(first_error.is_some())),
            parent: task.parent.clone(),
        });
        for child in &mut pending[base..] {
            child.parent = Some(parent.clone());
        }
        first_error.map_or(Ok(()), |err| Err(err.into()))
    }

    fn rmdir(&self, path: &Path, ino: u64) -> io::Result<()> {
        let parent = self.parent(path)?;
        let parent = parent.as_ref().unwrap_or(&self.fd);
        let name = path.file_name().unwrap();
        let meta = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if meta.st_ino != ino {
            return Err(io::Error::other("directory changed during deletion"));
        }
        fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    // Only the last completed child retires a parent. Pending work holds no FDs.
    fn finish(&self, mut node: Option<Arc<Parent>>) -> io::Result<()> {
        while let Some(parent) = node {
            if parent.remaining.fetch_sub(1, Ordering::AcqRel) != 1 {
                break;
            }
            self.rmdir(&parent.path, parent.ino)?;
            node = parent.parent.clone();
        }
        Ok(())
    }
}

const FLAT_SPLIT_MIN: usize = 2048;

fn remove_files(dir: &File, names: &[u8], nfiles: usize, threads: usize) -> Option<Errno> {
    // Split a wide, otherwise serial directory once. Never spawn extra
    // workers in a tree pool, or when the storage budget is one.
    if nfiles >= FLAT_SPLIT_MIN && threads > 1 && rayon::current_thread_index().is_none() {
        let middle = names.len() / 2;
        let split = middle
            + CStr::from_bytes_until_nul(&names[middle..])
                .expect("terminated directory name")
                .to_bytes_with_nul()
                .len();
        let (left, right) = names.split_at(split);
        std::thread::scope(|scope| {
            let Ok(worker) =
                std::thread::Builder::new().spawn_scoped(scope, || unlink_files(dir, left))
            else {
                return unlink_files(dir, names);
            };
            let result = unlink_files(dir, right);
            match worker.join().expect("unlink worker") {
                Some(err) if io::Error::from(err).kind() != io::ErrorKind::PermissionDenied => {
                    Some(err)
                }
                other => result.or(other),
            }
        })
    } else {
        unlink_files(dir, names)
    }
}

fn unlink_files(dir: &File, mut files: &[u8]) -> Option<Errno> {
    let mut first_error = None;
    while !files.is_empty() {
        let name = CStr::from_bytes_until_nul(files).expect("kernel name");
        files = &files[name.to_bytes_with_nul().len()..];
        if let Err(err) = fs::unlinkat(dir, name, AtFlags::empty())
            && err != Errno::NOENT
            && (first_error.is_none()
                || io::Error::from(err).kind() != io::ErrorKind::PermissionDenied)
        {
            first_error = Some(err);
        }
    }

    first_error
}

struct Task {
    path: PathBuf,
    parent: Option<Arc<Parent>>,
}
struct Parent {
    path: PathBuf,
    ino: u64,
    remaining: AtomicUsize,
    parent: Option<Arc<Parent>>,
}

struct Scratch {
    buffer: Vec<std::mem::MaybeUninit<u8>>,
    names: Vec<u8>,
    dirs: Vec<u8>,
}

impl Default for Scratch {
    fn default() -> Self {
        Self {
            buffer: vec![std::mem::MaybeUninit::uninit(); 32768],
            names: vec![],
            dirs: vec![],
        }
    }
}

pub struct Entry<'a> {
    parent: &'a Directory,
    name: &'a OsStr,
}

/// Identity and change indicators for non-following manifest checks.
pub struct EntryStat {
    pub kind: crate::EntryKind,
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl Entry<'_> {
    /// Avoid opening and closing a descriptor for every leaf of a manifest.
    pub fn stat(&self) -> io::Result<EntryStat> {
        use crate::EntryKind;
        let stat = fs::statat(&self.parent.fd, self.name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => EntryKind::File,
            FileType::Directory => EntryKind::Directory,
            FileType::Symlink => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        let secs = stat.st_mtime;
        let offset = Duration::from_secs(secs.unsigned_abs());
        let modified = if secs < 0 {
            SystemTime::UNIX_EPOCH.checked_sub(offset)
        } else {
            SystemTime::UNIX_EPOCH.checked_add(offset)
        }
        .and_then(|t| t.checked_add(Duration::from_nanos(stat.st_mtime_nsec as u64)));
        Ok(EntryStat {
            kind,
            device: stat.st_dev,
            inode: stat.st_ino,
            size: stat.st_size as u64,
            modified,
        })
    }

    pub fn metadata(&self) -> io::Result<Metadata> {
        let fd = fs::openat(
            &self.parent.fd,
            self.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        File::from(fd).metadata()
    }

    pub fn read_link(&self) -> io::Result<PathBuf> {
        let raw = fs::readlinkat(&self.parent.fd, self.name, Vec::new())?;
        Ok(PathBuf::from(OsStr::from_bytes(raw.as_bytes())))
    }

    pub fn unlink(&self) -> io::Result<()> {
        Ok(fs::unlinkat(&self.parent.fd, self.name, AtFlags::empty())?)
    }

    pub fn remove_empty(&self) -> io::Result<()> {
        Ok(fs::unlinkat(
            &self.parent.fd,
            self.name,
            AtFlags::REMOVEDIR,
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as files;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn concurrency_is_limited_by_media_and_available_cpus() {
        assert_eq!(workers(StorageKind::Hdd, 32), 1);
        assert_eq!(workers(StorageKind::Unknown, 32), 4);
        assert_eq!(workers(StorageKind::Ssd, 2), 2);
        assert_eq!(workers(StorageKind::Nvme, 32), 8);
    }

    #[test]
    fn physical_handles_reject_symlinks_on_both_open_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::os::unix::fs::symlink("a", root.join("alias")).unwrap();
        for rel in ["alias", "alias/b", "a/../a"] {
            assert!(Directory::open_handle(&root.join(rel)).is_err());
            assert!(Directory::open_for_sync(&root.join(rel)).is_err());
            assert!(Directory::open_by_component(&root.join(rel), OFlags::PATH).is_err());
        }
        Directory::open_for_sync(&root.join("a/b"))
            .unwrap()
            .sync_all()
            .unwrap();
    }

    #[test]
    fn flat_split_respects_raw_names_and_link_boundaries() {
        let temp = tempdir().unwrap();
        let root = Directory::open(temp.path()).unwrap();
        let flat = temp.path().join("flat");
        files::create_dir(&flat).unwrap();
        for index in 0..FLAT_SPLIT_MIN {
            let name = format!(".{index}-{}", "x".repeat(index % 23));
            File::create(flat.join(name)).unwrap();
        }
        let keep = temp.path().join("keep");
        files::write(&keep, b"safe").unwrap();
        symlink(&keep, flat.join(OsStr::from_bytes(b".\xff"))).unwrap();
        root.remove_tree(Path::new("flat"), 8).unwrap();
        assert!(!flat.exists());
        assert_eq!(files::read(keep).unwrap(), b"safe");
        assert!(root.pool.get().is_none());
    }

    #[test]
    fn split_keeps_errors_from_either_half_and_finishes_both() {
        let temp = tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        files::create_dir(temp.path().join("blocked")).unwrap();
        let last_file = (FLAT_SPLIT_MIN - 2).to_string();
        for blocked in [0, FLAT_SPLIT_MIN - 1] {
            let mut names = Vec::new();
            for i in 0..FLAT_SPLIT_MIN {
                let name = if i == blocked {
                    "blocked".to_string()
                } else {
                    i.to_string()
                };
                names.extend_from_slice(name.as_bytes());
                names.push(0);
            }
            File::create(temp.path().join("1")).unwrap();
            File::create(temp.path().join(&last_file)).unwrap();
            assert!(remove_files(&dir, &names, FLAT_SPLIT_MIN, 2).is_some());
            assert!(!temp.path().join("1").exists());
            assert!(!temp.path().join(&last_file).exists());
        }
        assert!(temp.path().join("blocked").is_dir());
    }

    #[test]
    fn batches_reuse_workers_without_reusing_paths_or_errors() {
        let temp = tempdir().unwrap();
        let root = Directory::open(temp.path()).unwrap();
        let names = ["first", "second"].map(Path::new);
        for threads in [1, 2, 2, 1] {
            for name in names {
                files::create_dir(temp.path().join(name)).unwrap();
            }
            root.remove_disjoint(names, threads).unwrap();
            assert_eq!(files::read_dir(temp.path()).unwrap().count(), 0);
            if threads == 2 {
                assert!(root.pool.get().is_some());
            }
        }
        assert!(root.workers(2).is_some());
        assert!(root.workers(1).is_none());
    }

    #[test]
    fn stat_matches_nofollow_metadata_including_pre_epoch_times() {
        let temp = tempdir().unwrap();
        let root = Directory::open(temp.path()).unwrap();
        let file = temp.path().join("item");
        files::write(&file, b"payload").unwrap();
        File::open(&file)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH - Duration::from_millis(456))
            .unwrap();
        symlink("item", temp.path().join("link")).unwrap();
        files::create_dir(temp.path().join("dir")).unwrap();
        for name in ["item", "link", "dir"] {
            let expected = files::symlink_metadata(temp.path().join(name)).unwrap();
            let actual = root.entry(OsStr::new(name)).unwrap().stat().unwrap();
            assert_eq!(
                actual.kind,
                crate::EntryKind::from_file_type(expected.file_type())
            );
            assert_eq!(actual.device, expected.dev());
            assert_eq!(actual.inode, expected.ino());
            assert_eq!(actual.size, expected.len());
            assert_eq!(actual.modified, expected.modified().ok());
        }
    }

    #[test]
    fn branching_tree_is_removed_child_first_without_following_links() {
        let temp = tempdir().unwrap();
        let root = Directory::open(temp.path()).unwrap();
        let keep = temp.path().join("keep");
        files::write(&keep, b"safe").unwrap();
        for i in 0..64 {
            let dir = temp.path().join(format!("tree/{i}/.hidden"));
            files::create_dir_all(&dir).unwrap();
            files::write(dir.join(OsStr::from_bytes(b".\xff")), b"").unwrap();
            symlink(&keep, dir.join("link")).unwrap();
        }
        root.remove_tree(Path::new("tree"), 4).unwrap();
        assert!(!temp.path().join("tree").exists());
        assert_eq!(files::read(keep).unwrap(), b"safe");
    }

    #[test]
    fn rejects_escape_and_symlink_ancestors_but_unlinks_leaf_links() {
        let temp = tempdir().unwrap();
        let root = Directory::open(temp.path()).unwrap();
        files::write(temp.path().join("keep"), b"safe").unwrap();
        symlink(".", temp.path().join("link")).unwrap();
        for path in ["", ".", "..", "../keep", "/keep", "link/keep", "link/."] {
            assert!(root.remove_tree(Path::new(path), 1).is_err());
        }
        assert!(root.entry(OsStr::new("link/keep")).is_err());
        root.remove_tree(Path::new("link"), 1).unwrap();
        assert!(!temp.path().join("link").is_symlink());
        assert!(temp.path().join("keep").exists());
    }

    #[test]
    fn refuses_replaced_or_nonempty_directories() {
        let temp = tempdir().unwrap();
        let root = Directory::open(temp.path()).unwrap();
        let dir = temp.path().join("dir");
        files::create_dir(&dir).unwrap();
        let ino = dir.metadata().unwrap().ino();
        files::rename(&dir, temp.path().join("old")).unwrap();
        files::create_dir(&dir).unwrap();
        assert!(root.rmdir(Path::new("dir"), ino).is_err());
        files::write(dir.join("new"), b"safe").unwrap();
        assert!(
            root.with_entry(Path::new("dir"), |entry| entry.remove_empty())
                .is_err()
        );
        assert!(dir.join("new").exists());
    }
}
