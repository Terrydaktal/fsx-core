//! Advisory, descriptor-owned Unix leases. Never unlink a live lock pathname.
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Return false only for contention. The caller keeps the descriptor open.
/// Supports the Rust 1.88 consumers that predate File::try_lock.
pub fn try_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: the file owns the descriptor for the duration of flock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(error)
    }
}

/// For caller-owned regular records in a trusted state directory. Recheck
/// after acquisition and when accepting a descriptor from another process.
pub fn verify_private(file: &File, path: &Path) -> io::Result<()> {
    let held = file.metadata()?;
    let current = path.symlink_metadata()?;
    // SAFETY: geteuid takes no arguments and cannot fail.
    if !held.is_file()
        || held.uid() != unsafe { libc::geteuid() }
        || held.nlink() != 1
        || held.mode() & 0o022 != 0
        || (held.dev(), held.ino()) != (current.dev(), current.ino())
    {
        return Err(io::Error::other("invalid or replaced private record"));
    }
    Ok(())
}

pub fn open_private(path: &Path, create: bool) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)?;
    verify_private(&file, path)?;
    Ok(file)
}

pub fn lock_private(file: &File, path: &Path) -> io::Result<()> {
    if !try_exclusive(file)? {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    verify_private(file, path)
}
