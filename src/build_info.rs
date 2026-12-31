//! Compile-time build identity shared by every fsx executable.
//!
//! The values are embedded during compilation. No filesystem, environment,
//! clock, or subprocess access is performed by the runtime API.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildInfo {
    pub package: &'static str,
    pub version: &'static str,
    pub git_sha: &'static str,
    pub git_dirty: bool,
    pub target: &'static str,
    pub profile: &'static str,
    pub rustc: &'static str,
}

pub fn current(package: &'static str, version: &'static str) -> BuildInfo {
    BuildInfo {
        package,
        version,
        git_sha: match option_env!("FSX_GIT_SHA") {
            Some(value) => value,
            None => "unknown",
        },
        git_dirty: matches!(option_env!("FSX_GIT_DIRTY"), Some("true")),
        target: env!("FSX_TARGET"),
        profile: env!("FSX_PROFILE"),
        rustc: match option_env!("RUSTC_VERSION") {
            Some(value) => value,
            None => "unknown",
        },
    }
}

pub fn print_json(info: BuildInfo) {
    println!(
        "{{\"package\":\"{}\",\"version\":\"{}\",\"git_sha\":\"{}\",\"git_dirty\":{},\"target\":\"{}\",\"profile\":\"{}\",\"rustc\":\"{}\"}}",
        escape_json(info.package),
        escape_json(info.version),
        escape_json(info.git_sha),
        info.git_dirty,
        escape_json(info.target),
        escape_json(info.profile),
        escape_json(info.rustc),
    );
}

/// JSON string contents without quotes for the lightweight diagnostic writers.
pub fn escape_json(value: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    use std::fmt::Write;
    if !value.bytes().any(|b| b < 0x20 || matches!(b, b'\\' | b'"')) {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0'..='\u{1f}' => write!(out, "\\u{:04x}", c as u32).unwrap(),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escapes_identity_fields() {
        assert_eq!(
            escape_json("\0\t\n\r\u{1b}\\\"α"),
            r#"\u0000\t\n\r\u001b\\\"α"#
        );
        let info = BuildInfo {
            package: "tool",
            version: "1",
            git_sha: "sha\"x",
            git_dirty: false,
            target: "target",
            profile: "release",
            rustc: "rustc",
        };
        assert!(escape_json(info.git_sha).contains("\\\""));
    }
}
