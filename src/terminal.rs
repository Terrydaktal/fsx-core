use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputMode {
    Always,
    Auto,
    Never,
}

impl OutputMode {
    pub fn enabled(self, is_tty: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Auto => is_tty,
            Self::Never => false,
        }
    }
}

/// Preserve the command's existing spelling of unprintable filenames.
#[derive(Clone, Copy)]
pub enum EscapeStyle {
    Hex,
    Unicode,
}

impl EscapeStyle {
    #[inline]
    fn needs_escape(self, text: &str) -> bool {
        text.bytes().any(|b| b < 0x20 || b == 0x7f)
            || (matches!(self, Self::Unicode)
                && !text.is_ascii()
                && text.chars().any(char::is_control))
    }

    pub fn append(self, out: &mut String, text: &str) {
        if self.needs_escape(text) {
            self.append_slow(out, text)
        } else {
            out.push_str(text)
        }
    }

    fn append_slow(self, out: &mut String, text: &str) {
        use std::fmt::Write;
        for ch in text.chars() {
            match ch {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{7f}' => out.push_str("\\x7f"),
                ch if matches!(self, Self::Unicode) && ch.is_control() => {
                    write!(out, "\\u{{{:x}}}", ch as u32).unwrap();
                }
                '\0'..='\u{1f}' => write!(out, "\\x{:02x}", ch as u32).unwrap(),
                _ => out.push(ch),
            }
        }
    }
    pub fn escape(self, text: &str) -> Cow<'_, str> {
        if !self.needs_escape(text) {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        self.append_slow(&mut out, text);
        Cow::Owned(out)
    }
}

pub fn escape_terminal_text(text: &str) -> Cow<'_, str> {
    EscapeStyle::Hex.escape(text)
}

pub fn dim_text(text: &str, enabled: bool) -> String {
    if enabled {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// Check once when resolving automatic colour, independently of hyperlinks.
/// Explicit --color=always and --color=never remain authoritative.
pub fn auto_color(is_tty: bool) -> bool {
    is_tty && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

const DARK_RED: [u8; 3] = [247, 51, 51];
const BOLD_RED_MIN_BYTES: u64 = 500 << 30;

/// Absolute byte anchors; blend in log space so each doubling has equal weight.
fn size_rgb(bytes: u64) -> [u8; 3] {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    const STOPS: [(u64, [u8; 3]); 7] = [
        (4 << 10, [84, 205, 106]),
        (MIB, [132, 229, 80]),
        (100 * MIB, [190, 232, 74]),
        (GIB, [255, 225, 72]),
        (10 * GIB, [255, 160, 56]),
        (100 * GIB, [255, 93, 54]),
        (BOLD_RED_MIN_BYTES, DARK_RED),
    ];
    if bytes == 0 {
        return [74, 154, 84];
    }
    if bytes <= STOPS[0].0 {
        return STOPS[0].1;
    }
    for (&(low, from), &(high, to)) in STOPS.iter().zip(&STOPS[1..]) {
        if bytes <= high {
            let t = (bytes as f64 / low as f64).log2() / (high as f64 / low as f64).log2();
            let mut rgb = std::array::from_fn(|i| {
                let start = f64::from(from[i]);
                (start + t * (f64::from(to[i]) - start)).round() as u8
            });
            // Green is the last channel to round to its endpoint. Reserve that
            // final step for the exact dark-red threshold.
            if rgb == DARK_RED && bytes < high {
                rgb[1] += 1;
            }
            return rgb;
        }
    }
    STOPS[STOPS.len() - 1].1
}

/// Pad the caller's existing size label before counting any ANSI sequences.
/// Plain output performs no colour calculations or extra allocations.
pub fn size_field(label: &str, bytes: u64, enabled: bool) -> SizeField<'_> {
    SizeField {
        label,
        rgb: enabled.then(|| size_rgb(bytes)),
        bold: bytes >= BOLD_RED_MIN_BYTES,
        dimmed: false,
    }
}

pub struct SizeField<'a> {
    label: &'a str,
    rgb: Option<[u8; 3]>,
    bold: bool,
    dimmed: bool,
}

impl SizeField<'_> {
    pub fn dimmed(mut self) -> Self {
        self.dimmed = true;
        self
    }
}

impl fmt::Display for SizeField<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some([r, g, b]) = self.rgb else {
            return f.pad(self.label);
        };
        if self.dimmed {
            f.write_str("\x1b[2m")?;
        } else if self.bold {
            f.write_str("\x1b[1m")?;
        }
        write!(f, "\x1b[38;2;{r};{g};{b}m")?;
        f.pad(self.label)?;
        f.write_str("\x1b[0m")
    }
}

pub fn encode_file_uri_path(path: &std::path::Path) -> Option<String> {
    let mut uri = String::new();
    append_file_uri_path(&mut uri, path);
    Some(uri)
}

fn append_file_uri_path(output: &mut String, path: &Path) {
    output.push_str("file://");
    append_encoded_uri_path(output, path);
}

fn append_encoded_uri_path(output: &mut String, path: &Path) {
    let absolute = if path.is_absolute() {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(crate::path::full_path(path))
    };
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(unix)]
    let bytes = absolute.as_os_str().as_bytes();
    #[cfg(not(unix))]
    let text = absolute.to_string_lossy();
    #[cfg(not(unix))]
    let bytes = text.as_bytes();
    output.reserve(bytes.len());
    append_uri_bytes(output, bytes);
}

fn append_uri_bytes(output: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                output.push(byte as char)
            }
            byte => {
                output.push('%');
                output.push(HEX[(byte >> 4) as usize] as char);
                output.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
}

#[derive(Default)]
pub struct HyperlinkCache {
    encoded_parent_paths: HashMap<PathBuf, String>,
    /// Reused for a split link's two targets; never retained per output entry.
    encoded_leaf_scratch: String,
}

const MAX_CACHED_PARENTS: usize = 256;

impl HyperlinkCache {
    /// Link a visible entry directly to itself. Directory links must remain
    /// direct so terminal middle-click handlers receive the directory path.
    pub fn direct_link(&mut self, path: &Path, label: &str) -> String {
        let mut output = String::new();
        self.append_direct_link(&mut output, path, label);
        output
    }

    pub fn append_direct_link(&mut self, output: &mut String, path: &Path, label: &str) {
        let absolute = absolute_path(path);
        output.push_str("\x1b]8;;");
        append_file_uri_path(output, &absolute);
        append_link_label(output, label);
    }

    /// Explicitly open an entry's parent and select the entry.
    /// Ordinary basename labels should use `direct_link`; selection is reserved
    /// for the dirname portion of a split full path.
    pub fn select_link(&mut self, path: &Path, label: &str) -> String {
        let mut output = String::new();
        self.append_select_link(&mut output, path, label);
        output
    }

    pub fn append_select_link(&mut self, output: &mut String, path: &Path, label: &str) {
        let absolute = absolute_path(path);
        output.push_str("\x1b]8;;");
        output.push_str(Self::parent_uri(&mut self.encoded_parent_paths, &absolute));
        output.push_str("?select=");
        // The selection value is the URI's encoded path without `file://`.
        append_encoded_uri_path(output, &absolute);
        append_link_label(output, label);
    }

    /// Render a path using Unearth's split-link behavior: the visible prefix
    /// selects the entry in its parent, while the basename opens the entry.
    pub fn split_path_link(&mut self, path: &Path, prefix: &str, leaf: &str) -> String {
        self.split_path_link_with_leaf_selection(path, prefix, leaf, false)
    }

    pub fn append_split_path_link(
        &mut self,
        output: &mut String,
        path: &Path,
        prefix: &str,
        leaf: &str,
    ) {
        self.append_split_path_link_with_leaf_selection(output, path, prefix, leaf, false);
    }

    /// Render a split path while optionally making the basename select the
    /// entry in its parent instead of opening the entry directly.
    pub fn split_path_link_with_leaf_selection(
        &mut self,
        path: &Path,
        prefix: &str,
        leaf: &str,
        select_leaf: bool,
    ) -> String {
        let mut output = String::new();
        self.append_split_path_link_with_leaf_selection(
            &mut output,
            path,
            prefix,
            leaf,
            select_leaf,
        );
        output
    }

    pub fn append_split_path_link_with_leaf_selection(
        &mut self,
        output: &mut String,
        path: &Path,
        prefix: &str,
        leaf: &str,
        select_leaf: bool,
    ) {
        let absolute = absolute_path(path);
        if prefix.is_empty() {
            if select_leaf {
                self.append_select_link(output, &absolute, leaf);
            } else {
                self.append_direct_link(output, &absolute, leaf);
            }
            return;
        }
        self.encoded_leaf_scratch.clear();
        append_file_uri_path(&mut self.encoded_leaf_scratch, &absolute);
        let parent_uri = Self::parent_uri(&mut self.encoded_parent_paths, &absolute);
        let leaf_uri = &self.encoded_leaf_scratch;
        output.push_str("\x1b]8;;");
        append_selection_uri(output, parent_uri, leaf_uri);
        append_link_label(output, prefix);
        output.push_str("\x1b]8;;");
        if select_leaf {
            append_selection_uri(output, parent_uri, leaf_uri);
        } else {
            output.push_str(leaf_uri);
        }
        append_link_label(output, leaf);
    }

    fn parent_uri<'a>(cache: &'a mut HashMap<PathBuf, String>, absolute: &Path) -> &'a str {
        let parent = absolute.parent().unwrap_or_else(|| Path::new("/"));
        if !cache.contains_key(parent) {
            let mut uri = String::new();
            append_file_uri_path(&mut uri, parent);
            if !uri.ends_with('/') {
                uri.push('/');
            }
            // Leaf paths are generally rendered once. Only retain reusable
            // parents, with a fixed bound even for a streamed whole-disk search.
            if cache.len() >= MAX_CACHED_PARENTS {
                cache.clear();
            }
            cache.insert(parent.to_path_buf(), uri);
        }
        cache.get(parent).expect("parent URI was cached")
    }
}

pub fn osc8_link(path: &Path, label: &str) -> String {
    HyperlinkCache::default().direct_link(path, label)
}

fn absolute_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        if path.is_absolute()
            && (bytes == b"/"
                || bytes
                    .split(|byte| *byte == b'/')
                    .skip(1)
                    .all(|part| !part.is_empty() && part != b"." && part != b".."))
        {
            return Cow::Borrowed(path);
        }
    }
    let absolute = if path.is_absolute() {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(crate::path::full_path(path))
    };
    Cow::Owned(crate::path::normalize_lexical(&absolute))
}

fn uri_path(uri: &str) -> &str {
    uri.strip_prefix("file://").unwrap_or(uri)
}

fn append_selection_uri(output: &mut String, parent_uri: &str, leaf_uri: &str) {
    output.push_str(parent_uri);
    output.push_str("?select=");
    output.push_str(uri_path(leaf_uri));
}

fn append_link_label(output: &mut String, label: &str) {
    output.push_str("\x1b\\");
    output.push_str(label);
    output.push_str(osc8_wrap_close());
}

fn osc8_wrap_close() -> &'static str {
    "\x1b]8;;\x1b\\"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_spellings_append_without_changing_plain_unicode() {
        let input = "a\0\x1b\t\n\r\x7f\u{85}∆";
        for (style, expected) in [
            (EscapeStyle::Unicode, r"a\u{0}\u{1b}\t\n\r\x7f\u{85}∆"),
            (EscapeStyle::Hex, "a\\x00\\x1b\\t\\n\\r\\x7f\u{85}∆"),
        ] {
            assert_eq!(style.escape(input), expected);
            let mut row = String::from("row:");
            style.append(&mut row, input);
            assert_eq!(&row[4..], expected);
            assert!(matches!(style.escape("工程"), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn unique_links_do_not_accumulate_leaf_paths_or_unbounded_parents() {
        let mut cache = HyperlinkCache::default();
        for i in 0..10_000 {
            let path = PathBuf::from(format!("/tmp/parent-{i}/file #"));
            let direct = cache.direct_link(&path, "file");
            assert!(direct.contains("/file%20%23"));
            cache.select_link(&path, "file");
            assert!(cache.encoded_parent_paths.len() <= MAX_CACHED_PARENTS);
        }
    }

    #[test]
    fn direct_directory_link_targets_the_directory_itself() {
        let mut cache = HyperlinkCache::default();
        let rendered = cache.direct_link(Path::new("/tmp/fsx/space name"), "space name/");
        assert_eq!(
            rendered,
            "\x1b]8;;file:///tmp/fsx/space%20name\x1b\\space name/\x1b]8;;\x1b\\"
        );
        assert!(!rendered.contains("?select="));
    }

    #[test]
    fn selection_link_targets_parent_and_selects_encoded_entry() {
        let mut cache = HyperlinkCache::default();
        assert_eq!(
            cache.select_link(Path::new("/tmp/fsx/space name"), "space name"),
            "\x1b]8;;file:///tmp/fsx/?select=/tmp/fsx/space%20name\x1b\\space name\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn split_link_matches_unearth_parent_selection_behavior() {
        let mut cache = HyperlinkCache::default();
        assert_eq!(
            cache.split_path_link(Path::new("/tmp/fsx/space name"), "/tmp/fsx/", "space name",),
            "\x1b]8;;file:///tmp/fsx/?select=/tmp/fsx/space%20name\x1b\\/tmp/fsx/\x1b]8;;\x1b\\\x1b]8;;file:///tmp/fsx/space%20name\x1b\\space name\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn split_link_can_select_the_leaf_entry() {
        let mut cache = HyperlinkCache::default();
        assert_eq!(
            cache.split_path_link_with_leaf_selection(
                Path::new("/tmp/fsx/space name"),
                "/tmp/fsx/",
                "space name",
                true,
            ),
            "\x1b]8;;file:///tmp/fsx/?select=/tmp/fsx/space%20name\x1b\\/tmp/fsx/\x1b]8;;\x1b\\\x1b]8;;file:///tmp/fsx/?select=/tmp/fsx/space%20name\x1b\\space name\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn size_gradient_uses_fixed_byte_anchors_and_logarithmic_midpoints() {
        assert_eq!(size_rgb(0), [74, 154, 84]);
        assert_eq!(size_rgb(4096), [84, 205, 106]);
        assert_eq!(size_rgb(64 << 10), [108, 217, 93]);
        assert_eq!(size_rgb(1 << 20), [132, 229, 80]);
        assert_eq!(size_rgb(100 << 20), [190, 232, 74]);
        assert_eq!(size_rgb(1 << 30), [255, 225, 72]);
        assert_eq!(size_rgb(10 << 30), [255, 160, 56]);
        assert_eq!(size_rgb(100 << 30), [255, 93, 54]);
        assert_eq!(size_rgb((500 << 30) - 1), [247, 52, 51]);
        assert_eq!(size_rgb(500 << 30), [247, 51, 51]);
        assert_eq!(size_rgb(1 << 40), [247, 51, 51]);
        assert_eq!(size_rgb(u64::MAX), [247, 51, 51]);
    }

    #[test]
    fn bold_starts_at_500_gib_even_when_labels_round_identically() {
        let limit = 500_u64 << 30;
        assert_eq!(
            size_field("500.0G", limit - 1, true).to_string(),
            "\x1b[38;2;247;52;51m500.0G\x1b[0m"
        );
        assert_eq!(
            size_field("500.0G", limit, true).to_string(),
            "\x1b[1m\x1b[38;2;247;51;51m500.0G\x1b[0m"
        );
    }

    #[test]
    fn summary_dimming_overrides_bold_sizes() {
        assert_eq!(
            format!("{:>6} name", size_field("1.0T", 1 << 40, true)),
            "\x1b[1m\x1b[38;2;247;51;51m  1.0T\x1b[0m name"
        );
        assert_eq!(
            size_field("2.0T", 2 << 40, true).dimmed().to_string(),
            "\x1b[2m\x1b[38;2;247;51;51m2.0T\x1b[0m"
        );
        assert_eq!(
            size_field("100G", 100 << 30, true).to_string(),
            "\x1b[38;2;255;93;54m100G\x1b[0m"
        );
        assert_eq!(size_field("1.0T", 1 << 40, false).to_string(), "1.0T");
    }

    #[test]
    fn size_field_keeps_padding_inside_the_style_and_resets_before_the_name() {
        assert_eq!(
            format!("{:>6} name", size_field("4.0K", 4096, true)),
            "\x1b[38;2;84;205;106m  4.0K\x1b[0m name"
        );
        assert_eq!(
            format!("{:>6} name", size_field("4.0K", 4096, false)),
            "  4.0K name"
        );
    }

    #[test]
    fn dim_text_uses_the_shared_terminal_style() {
        assert_eq!(dim_text(" 8 Aug 12:30", true), "\x1b[2m 8 Aug 12:30\x1b[0m");
        assert_eq!(dim_text(" 8 Aug 12:30", false), " 8 Aug 12:30");
    }

    fn reference_uri(path: &Path) -> String {
        use std::fmt::Write;
        let mut uri = String::from("file://");
        #[cfg(unix)]
        use std::os::unix::ffi::OsStrExt;
        #[cfg(unix)]
        let bytes = path.as_os_str().as_bytes();
        #[cfg(not(unix))]
        let text = path.to_string_lossy();
        #[cfg(not(unix))]
        let bytes = text.as_bytes();
        for &byte in bytes {
            if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
                uri.push(byte as char);
            } else {
                write!(uri, "%{byte:02X}").unwrap();
            }
        }
        uri
    }

    fn reference_wrap(uri: &str, label: &str) -> String {
        format!("\x1b]8;;{uri}\x1b\\{label}\x1b]8;;\x1b\\")
    }

    fn assert_appended_link_bytes(path: &Path) {
        let normalized = crate::path::normalize_lexical(&crate::path::full_path(path));
        let leaf_uri = reference_uri(&normalized);
        let mut parent_uri = reference_uri(normalized.parent().unwrap_or_else(|| Path::new("/")));
        if !parent_uri.ends_with('/') {
            parent_uri.push('/');
        }
        let select_uri = format!(
            "{parent_uri}?select={}",
            leaf_uri.strip_prefix("file://").unwrap()
        );
        let mut cache = HyperlinkCache::default();
        let mut output = String::from("existing row prefix:");
        cache.append_direct_link(&mut output, path, "label*/");
        assert_eq!(
            output,
            format!(
                "existing row prefix:{}",
                reference_wrap(&leaf_uri, "label*/")
            )
        );
        assert_eq!(
            cache.direct_link(path, "label*/"),
            reference_wrap(&leaf_uri, "label*/")
        );
        output.clear();
        cache.append_select_link(&mut output, path, "label");
        assert_eq!(output, reference_wrap(&select_uri, "label"));
        for prefix in ["", "display/parent/"] {
            for select_leaf in [false, true] {
                output.clear();
                cache.append_split_path_link_with_leaf_selection(
                    &mut output,
                    path,
                    prefix,
                    "leaf",
                    select_leaf,
                );
                let mut expected = String::new();
                if !prefix.is_empty() {
                    expected.push_str(&reference_wrap(&select_uri, prefix));
                }
                expected.push_str(&reference_wrap(
                    if select_leaf { &select_uri } else { &leaf_uri },
                    "leaf",
                ));
                assert_eq!(
                    output, expected,
                    "path={path:?}, prefix={prefix:?}, select_leaf={select_leaf}"
                );
            }
        }
    }

    #[test]
    fn append_apis_preserve_reference_bytes_and_existing_output() {
        for path in [
            "/",
            "/tmp/file",
            "/tmp/./dir/../file/",
            "///tmp//space #/%file",
            "/tmp/é/汉字😀",
            "relative/../file with space",
        ] {
            assert_appended_link_bytes(Path::new(path));
        }
    }

    #[cfg(unix)]
    #[test]
    fn append_apis_encode_raw_unix_bytes_and_control_characters_exactly() {
        use std::os::unix::ffi::OsStrExt;
        assert_appended_link_bytes(Path::new(std::ffi::OsStr::from_bytes(
            b"/tmp/\xc3\xa9%/raw-\xff\n\x1b",
        )));
    }

    #[cfg(unix)]
    #[test]
    fn already_normalized_absolute_paths_are_borrowed_and_split_scratch_is_reused() {
        assert!(matches!(
            absolute_path(Path::new("/tmp/file")),
            Cow::Borrowed(_)
        ));
        assert!(matches!(absolute_path(Path::new("/")), Cow::Borrowed(_)));
        assert_eq!(
            absolute_path(Path::new("/tmp/./file/")),
            Path::new("/tmp/file")
        );
        let mut cache = HyperlinkCache::default();
        let mut output = String::new();
        cache.append_split_path_link(
            &mut output,
            Path::new("/tmp/long-name-with-space #"),
            "/tmp/",
            "leaf",
        );
        let pointer = cache.encoded_leaf_scratch.as_ptr();
        output.clear();
        cache.append_split_path_link(&mut output, Path::new("/tmp/x"), "/tmp/", "x");
        assert_eq!(cache.encoded_leaf_scratch.as_ptr(), pointer);
        assert_eq!(cache.encoded_parent_paths.len(), 1);
    }
}
