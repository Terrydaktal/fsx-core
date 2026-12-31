use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

pub fn write_raw_paths(dirs: &[PathBuf], files: &[PathBuf]) -> io::Result<()> {
    let mut cache = RawPathCache::open()?;
    for path in dirs {
        cache.write_dir(path)?;
    }
    for path in files {
        cache.write_file(path)?;
    }
    cache.finish()
}

pub struct RawPathCache {
    dirs: BufWriter<File>,
    files: BufWriter<File>,
    dirs_temp: PathBuf,
    files_temp: PathBuf,
    dirs_final: PathBuf,
    files_final: PathBuf,
    store: PathBuf,
    _lock: File,
}

impl RawPathCache {
    pub fn open() -> io::Result<Self> {
        let dir = cache_directory()?;
        let pid = fish_pid_suffix();
        Self::at(
            dir.join(format!(".universal-last-{pid}.store")),
            dir.join(format!("universal-last-dirs-{pid}")),
            dir.join(format!("universal-last-files-{pid}")),
        )
    }

    fn at(store: PathBuf, dirs_final: PathBuf, files_final: PathBuf) -> io::Result<Self> {
        private_directory(&store)?;
        // The directory inode is permanent. A crash releases this lock
        // without leaving a stale PID, and no writer ever unlinks the lock.
        let lock = File::open(&store)?;
        #[cfg(unix)]
        if !crate::lease::try_exclusive(&lock)? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        #[cfg(not(unix))]
        return Err(io::ErrorKind::Unsupported.into());
        let stage = store.join("next");
        private_directory(&stage)?;
        let dirs_temp = stage.join("dirs");
        let files_temp = stage.join("files");
        let (dirs, files) = create_pair(&dirs_temp, &files_temp)?;
        Ok(Self {
            dirs,
            files,
            dirs_temp,
            files_temp,
            dirs_final,
            files_final,
            store,
            _lock: lock,
        })
    }

    pub fn write_dir(&mut self, path: &Path) -> io::Result<()> {
        write_path(&mut self.dirs, path)
    }

    pub fn write_file(&mut self, path: &Path) -> io::Result<()> {
        write_path(&mut self.files, path)
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.publish()
    }

    /// Publish the accumulated paths durably, then start a new batch.
    pub fn flush(&mut self) -> io::Result<()> {
        self.publish()?;
        (self.dirs, self.files) = create_pair(&self.dirs_temp, &self.files_temp)?;
        Ok(())
    }

    fn publish(&mut self) -> io::Result<()> {
        self.dirs.flush()?;
        self.files.flush()?;
        self.dirs.get_ref().sync_all()?;
        self.files.get_ref().sync_all()?;
        let current = self.store.join("current");
        let next = self.store.join("next");
        private_directory(&current)?;
        File::open(&next)?.sync_all()?;
        // Both public paths resolve through one directory. Migrate old flat
        // files without changing their contents until the exchange commits.
        let files = [(&self.dirs_final, "dirs"), (&self.files_final, "files")];
        for (path, name) in files {
            prepare_public_path(path, &current, name)?;
        }
        File::open(&current)?.sync_all()?;
        File::open(&self.store)?.sync_all()?;
        File::open(self.store.parent().unwrap())?.sync_all()?;
        exchange(&next, &current)?;
        self._lock.sync_all()
    }
}

impl Drop for RawPathCache {
    fn drop(&mut self) {
        // After publication next/ is the previous generation.
        let _ = std::fs::remove_file(&self.dirs_temp);
        let _ = std::fs::remove_file(&self.files_temp);
    }
}

fn create_pair(dirs: &Path, files: &Path) -> io::Result<(BufWriter<File>, BufWriter<File>)> {
    for path in [dirs, files] {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    let first = open_secure_file(dirs)?;
    match open_secure_file(files) {
        Ok(second) => Ok((BufWriter::new(first), BufWriter::new(second))),
        Err(e) => {
            let _ = std::fs::remove_file(dirs);
            Err(e)
        }
    }
}

fn private_directory(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(path)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(io::Error::other("raw path cache must be a real directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::getuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "raw path cache has a different owner",
            ));
        }
        if meta.mode() & 0o777 != 0o700 {
            set_private_directory(path)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn prepare_public_path(path: &Path, current: &Path, name: &str) -> io::Result<()> {
    let slot = current.join(name);
    let target = slot
        .strip_prefix(path.parent().unwrap())
        .map_err(io::Error::other)?;
    match path.symlink_metadata() {
        Ok(m) if m.is_symlink() && path.read_link()? == target => return Ok(()),
        Ok(m) if m.is_file() => {
            use std::os::unix::fs::MetadataExt;
            match slot.symlink_metadata() {
                Ok(old) if old.dev() == m.dev() && old.ino() == m.ino() => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::hard_link(path, &slot)?,
                _ => return Err(io::Error::other("conflicting raw path cache generation")),
            }
            File::open(current)?.sync_all()?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        _ => return Err(io::Error::other("unexpected raw path cache file type")),
    }
    let temp = current.parent().unwrap().join(format!(".{name}.link"));
    if let Err(e) = std::fs::remove_file(&temp)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    std::os::unix::fs::symlink(target, &temp)?;
    std::fs::rename(temp, path)
}

#[cfg(not(unix))]
fn prepare_public_path(_: &Path, _: &Path, _: &str) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn exchange(stage: &Path, current: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let a = std::ffi::CString::new(stage.as_os_str().as_bytes())?;
    let b = std::ffi::CString::new(current.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated path buffers live through the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn exchange(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn write_path(writer: &mut BufWriter<File>, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        if bytes.iter().any(|byte| *byte == b'\n' || *byte == b'\r') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "raw path cache cannot represent newline-containing paths",
            ));
        }
        writer.write_all(bytes)?;
    }
    #[cfg(not(unix))]
    {
        let text = path.to_string_lossy();
        if text.contains(['\n', '\r']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "raw path cache cannot represent newline-containing paths",
            ));
        }
        writer.write_all(text.as_bytes())?;
    }
    writer.write_all(b"\n")
}

fn cache_directory() -> io::Result<PathBuf> {
    let user = std::env::var_os("USER")
        .and_then(|value| value.into_string().ok())
        .map(|value| {
            value
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                        ch
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let cache_dir = Path::new("/tmp").join(format!("fzf-history-{user}"));
    private_directory(&cache_dir)?;
    Ok(cache_dir)
}

fn open_secure_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let file = options.open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        options.open(path)
    }
}

fn set_private_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let _ = path;
    Ok(())
}

fn fish_pid_suffix() -> u32 {
    // Keep compatibility with callers that export the conventional uppercase
    // form while fish's native variable remains the preferred spelling.
    if let Some(value) = std::env::var_os("FISH_PID")
        && let Some(text) = value.to_str()
        && let Ok(pid) = text.parse::<u32>()
    {
        return pid;
    }
    if let Some(value) = std::env::var_os("fish_pid")
        && let Some(text) = value.to_str()
        && let Ok(pid) = text.parse::<u32>()
    {
        return pid;
    }

    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat")
        && let Some((_, after_comm)) = stat.rsplit_once(") ")
    {
        let mut fields = after_comm.split_whitespace();
        let _state = fields.next();
        if let Some(parent_pid) = fields.next().and_then(|value| value.parse().ok()) {
            return parent_pid;
        }
    }
    std::process::id()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_cache(directory: &Path) -> RawPathCache {
        RawPathCache::at(
            directory.join(".store"),
            directory.join("dirs"),
            directory.join("files"),
        )
        .unwrap()
    }

    fn directory_names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn finish_publishes_both_files_and_leaves_no_continuation_files_or_lock() {
        let fixture = tempfile::tempdir().unwrap();
        let mut cache = private_cache(fixture.path());
        cache.write_dir(Path::new("/tmp/dir")).unwrap();
        cache.write_file(Path::new("/tmp/file with space")).unwrap();
        cache.finish().unwrap();
        assert_eq!(
            std::fs::read(fixture.path().join("dirs")).unwrap(),
            b"/tmp/dir\n"
        );
        assert_eq!(
            std::fs::read(fixture.path().join("files")).unwrap(),
            b"/tmp/file with space\n"
        );
        assert_eq!(
            directory_names(fixture.path()),
            vec![".store", "dirs", "files"]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["dirs", "files"] {
                assert_eq!(
                    std::fs::metadata(fixture.path().join(name))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
        }
    }

    #[test]
    fn flush_keeps_the_lock_and_can_publish_a_second_batch_with_finish() {
        let fixture = tempfile::tempdir().unwrap();
        let mut cache = private_cache(fixture.path());
        cache.write_dir(Path::new("/first/dir")).unwrap();
        cache.write_file(Path::new("/first/file")).unwrap();
        cache.flush().unwrap();
        assert_eq!(
            RawPathCache::at(
                cache.store.clone(),
                cache.dirs_final.clone(),
                cache.files_final.clone()
            )
            .err()
            .expect("another writer acquired the active cache")
            .kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(cache.dirs_temp.exists());
        assert!(cache.files_temp.exists());
        assert_eq!(std::fs::read(&cache.files_final).unwrap(), b"/first/file\n");
        cache.write_file(Path::new("/second/file")).unwrap();
        cache.finish().unwrap();
        assert!(
            std::fs::read(fixture.path().join("dirs"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read(fixture.path().join("files")).unwrap(),
            b"/second/file\n"
        );
        assert_eq!(
            directory_names(fixture.path()),
            vec![".store", "dirs", "files"]
        );
    }

    #[test]
    fn failed_second_slot_cannot_replace_the_first() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dirs"), b"/old/\n").unwrap();
        std::fs::create_dir(dir.path().join("files")).unwrap();
        let mut cache = private_cache(dir.path());
        cache.write_dir(Path::new("/new/")).unwrap();
        assert!(cache.finish().is_err());
        assert_eq!(std::fs::read(dir.path().join("dirs")).unwrap(), b"/old/\n");
    }

    #[test]
    fn finish_preserves_errors_and_cleans_unpublished_files() {
        let fixture = tempfile::tempdir().unwrap();
        let mut cache = private_cache(fixture.path());
        cache.write_dir(Path::new("/tmp/dir")).unwrap();
        cache.write_file(Path::new("/tmp/file")).unwrap();
        std::fs::create_dir(&cache.files_final).unwrap();
        assert!(cache.finish().is_err());
        assert!(!fixture.path().join("dirs").exists());
        assert!(!fixture.path().join(".store/next/dirs").exists());
    }

    #[cfg(unix)]
    #[test]
    fn finish_preserves_raw_unix_bytes_and_rejects_newlines() {
        use std::os::unix::ffi::OsStrExt;
        let fixture = tempfile::tempdir().unwrap();
        let mut cache = private_cache(fixture.path());
        cache
            .write_file(Path::new(std::ffi::OsStr::from_bytes(b"/tmp/raw-\xff")))
            .unwrap();
        assert_eq!(
            cache
                .write_file(Path::new("/tmp/bad\npath"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        cache.finish().unwrap();
        assert_eq!(
            std::fs::read(fixture.path().join("files")).unwrap(),
            b"/tmp/raw-\xff\n"
        );
    }
}
