use crate::path::full_path;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
mod output;
#[cfg(unix)]
pub use output::capture;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StatusPair {
    pub staged: char,
    pub worktree: char,
}

pub fn parse_status_pair(status: &str) -> StatusPair {
    if matches!(status, "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU") {
        return StatusPair {
            staged: 'U',
            worktree: 'U',
        };
    }
    if status == "!!" {
        return StatusPair {
            staged: ' ',
            worktree: '!',
        };
    }
    if status == "??" {
        return StatusPair {
            staged: ' ',
            worktree: '?',
        };
    }
    let mut chars = status.chars();
    StatusPair {
        staged: chars.next().unwrap_or(' '),
        worktree: chars.next().unwrap_or(' '),
    }
}

pub fn display_status_symbol(status: char) -> char {
    match status {
        ' ' => '-',
        '?' => 'N',
        '!' => 'I',
        other => other,
    }
}

/// Already displayed pairs must not be reparsed as porcelain: two
/// independently aggregated additions do not constitute an AA conflict.
pub type Symbols = (char, char);

pub fn symbols(status: &str) -> Symbols {
    let pair = parse_status_pair(status);
    (
        display_status_symbol(pair.staged),
        display_status_symbol(pair.worktree),
    )
}

pub fn merge_symbols(left: Symbols, right: Symbols) -> Symbols {
    fn rank(c: char) -> u8 {
        match c {
            'U' => 9,
            'D' => 8,
            'R' => 7,
            'C' => 6,
            'T' => 5,
            'M' => 4,
            'A' => 3,
            'N' => 2,
            'I' => 1,
            _ => 0,
        }
    }
    fn pick(a: char, b: char) -> char {
        std::cmp::max_by_key(a, b, |&ch| (rank(ch), ch))
    }
    (pick(left.0, right.0), pick(left.1, right.1))
}

/// Porcelain -z emits both sides of a rename. Both enclosing directories
/// need the marker, even if only one side is visible in this listing.
#[cfg(unix)]
pub fn paths(raw: &[u8]) -> impl Iterator<Item = (Symbols, &Path)> {
    use std::os::unix::ffi::OsStrExt;
    records(raw).flat_map(|(xy, path, prior)| {
        let status = symbols(xy);
        std::iter::once(path)
            .chain(prior)
            .map(move |name| (status, Path::new(std::ffi::OsStr::from_bytes(name))))
    })
}

#[test]
fn conflicts_and_mixed_parent_statuses_are_order_independent() {
    for xy in ["AA", "DD", "UU", "DU", "UD", "UA", "AU"] {
        assert_eq!(symbols(xy), ('U', 'U'));
    }
    let entries = [symbols("A "), symbols(" D"), symbols("MM"), symbols("??")];
    for a in entries {
        for b in entries {
            assert_eq!(merge_symbols(a, b), merge_symbols(b, a));
        }
    }
    assert_eq!(entries.into_iter().reduce(merge_symbols), Some(('M', 'D')));
}

pub fn normalize_status(status: &str) -> char {
    if status == "!!" {
        'I'
    } else {
        display_status_symbol(parse_status_pair(status).staged)
    }
}

pub fn parse_porcelain_v1_z(raw: &[u8]) -> HashMap<PathBuf, String> {
    parse_porcelain_v1_z_at(raw, Path::new("."))
}

/// Consume both NUL fields of renames even when a caller skips the new
/// name. Git uses destination, source order for porcelain v1 -z.
pub fn records(raw: &[u8]) -> impl Iterator<Item = (&str, &[u8], Option<&[u8]>)> {
    let mut fields = raw.split(|byte| *byte == 0);
    std::iter::from_fn(move || {
        loop {
            let field = fields.next()?;
            if field.len() < 4 || field[2] != b' ' {
                continue;
            }
            let status = std::str::from_utf8(&field[..2]).ok()?;
            let previous = if status.contains(['R', 'C']) {
                Some(fields.next()?)
            } else {
                None
            };
            return Some((status, &field[3..], previous));
        }
    })
}

pub fn parse_porcelain_v1_z_at(raw: &[u8], root: &Path) -> HashMap<PathBuf, String> {
    let mut statuses = HashMap::new();
    for (status, path, previous) in records(raw) {
        statuses.insert(
            full_path(&root.join(path_from_bytes(path))),
            status.to_owned(),
        );
        if let Some(previous) = previous {
            statuses.insert(
                full_path(&root.join(path_from_bytes(previous))),
                status.to_owned(),
            );
        }
    }
    statuses
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

#[cfg(test)]
#[test]
fn rename_source_cannot_become_a_spurious_record() {
    let raw = b" R outside\0M  inside\0?? real\0";
    let parsed: Vec<_> = records(raw).collect();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].2, Some(&b"M  inside"[..]));
    assert_eq!(parsed[1].1, b"real");
}

pub fn status_output(root: &Path) -> io::Result<std::process::Output> {
    let mut command = Command::new("git");
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=all",
        ]);
    #[cfg(unix)]
    {
        capture(command, std::time::Duration::from_secs(2))
    }
    #[cfg(not(unix))]
    {
        command.output()
    }
}

pub fn status_map(root: &Path) -> io::Result<HashMap<PathBuf, String>> {
    let output = status_output(root)?;
    if !output.status.success() {
        return Ok(HashMap::new());
    }
    Ok(parse_porcelain_v1_z_at(&output.stdout, root))
}
