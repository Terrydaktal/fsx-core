//! Bounded Linux process identity. Missing evidence is not evidence of death.
use std::{fs::File, io::Read};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Owner {
    Alive,
    Gone,
    Unknown,
}

fn read(path: &str) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(16_385)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() <= 16_384).then_some(data)
}

pub fn boot_id() -> Option<String> {
    let id = read("/proc/sys/kernel/random/boot_id")?;
    let id = std::str::from_utf8(&id).ok()?.trim();
    (!id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .then(|| id.to_owned())
}

fn parse_starttime(bytes: &[u8]) -> Option<u64> {
    // comm may contain spaces, parentheses, newlines, or non-UTF8 bytes.
    let end = bytes.iter().rposition(|&byte| byte == b')')?;
    std::str::from_utf8(&bytes[end + 1..])
        .ok()?
        .split_ascii_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

pub fn starttime(pid: u32) -> Option<u64> {
    parse_starttime(&read(&format!("/proc/{pid}/stat"))?)
}

pub fn status(pid: u32, boot: Option<&str>, start: Option<u64>) -> Owner {
    if pid == 0 || pid > i32::MAX as u32 {
        return Owner::Unknown;
    }
    let current = boot.and_then(|_| boot_id());
    let same_boot = match (boot, current.as_deref()) {
        (Some(""), _) => return Owner::Unknown,
        (Some(expected), Some(actual)) if expected != actual => return Owner::Gone,
        (Some(_), Some(_)) => true,
        _ => false,
    };
    if let Some(actual) = starttime(pid) {
        return match start {
            Some(expected) if actual != expected => Owner::Gone,
            Some(_) if same_boot => Owner::Alive,
            _ => Owner::Unknown,
        };
    }
    #[cfg(unix)]
    // SAFETY: a positive, range-checked PID and signal 0 only test existence.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return Owner::Gone;
    }
    Owner::Unknown
}

pub fn watch_status(pid: Option<i64>, boot: Option<&str>, start: Option<i64>) -> Owner {
    let Some(pid) = pid.and_then(|p| u32::try_from(p).ok()) else {
        return Owner::Unknown;
    };
    status(pid, boot, start.and_then(|s| u64::try_from(s).ok()))
}

/// Reject timestamps from the future too (e.g. after a wall-clock step).
pub fn fresh_heartbeat(now: i64, heartbeat: Option<i64>) -> bool {
    heartbeat.is_some_and(|value| (0..=30).contains(&now.saturating_sub(value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_comm_does_not_require_utf8_or_simple_parentheses() {
        let stat = b"17 (strange) (\xff) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 438";
        assert_eq!(parse_starttime(stat), Some(438));
        assert_eq!(parse_starttime(b"12 (truncated) S 7"), None);
    }

    #[test]
    fn fresh_only_in_closed_window() {
        for age in -2..=32 {
            assert_eq!(
                fresh_heartbeat(100, Some(100 - age)),
                (0..=30).contains(&age)
            );
        }
        assert!(!fresh_heartbeat(0, None));
        assert!(!fresh_heartbeat(i64::MAX, Some(i64::MIN)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn require_complete_matching_identity() {
        let pid = std::process::id();
        let boot = boot_id().unwrap();
        let start = starttime(pid).unwrap();
        assert_eq!(status(pid, Some(&boot), Some(start)), Owner::Alive);
        assert_eq!(status(pid, Some(&boot), Some(start + 1)), Owner::Gone);
        assert_eq!(status(pid, Some("other-boot"), Some(start)), Owner::Gone);
        assert_eq!(status(pid, None, Some(start)), Owner::Unknown);
        assert_eq!(status(pid, Some(&boot), None), Owner::Unknown);
        assert_eq!(watch_status(Some(-1), None, None), Owner::Unknown);
        assert_eq!(watch_status(Some(0), None, None), Owner::Unknown);
    }
}
