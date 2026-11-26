use std::path::{Component, Path, PathBuf};

/// Encode a Unix path as UTF-8 without lossy replacement.
///
/// SQLite's text columns can hold the result, while `%` escaping keeps the
/// representation reversible and preserves `/` as the database hierarchy
/// separator. Valid UTF-8 remains readable; invalid bytes become `%XX`.
pub fn encode_lossless_path(path: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        encode_lossless_bytes(path.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().replace('%', "%25")
    }
}

#[cfg(unix)]
fn encode_lossless_bytes(bytes: &[u8]) -> String {
    // Historical encoding escapes every non-ASCII byte before the final
    // invalid UTF-8 sequence, even if those earlier bytes form valid Unicode.
    // Locate the valid trailing segment once, instead of revalidating the
    // entire remainder for each Unicode character. Advancing past each error
    // keeps validation linear and preserves existing database keys.
    let mut valid_suffix = 0;
    let suffix = loop {
        match std::str::from_utf8(&bytes[valid_suffix..]) {
            Ok(suffix) => break suffix,
            Err(error) => {
                valid_suffix += error.valid_up_to()
                    + error
                        .error_len()
                        .unwrap_or(bytes.len() - valid_suffix - error.valid_up_to());
            }
        }
    };
    let mut output = String::with_capacity(bytes.len());
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &byte in &bytes[..valid_suffix] {
        match byte {
            b'%' => output.push_str("%25"),
            0x20..=0x7e => output.push(byte as char),
            _ => {
                output.push('%');
                output.push(HEX[(byte >> 4) as usize] as char);
                output.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    for character in suffix.chars() {
        match character {
            '%' => output.push_str("%25"),
            '\u{0}'..='\u{1f}' | '\u{7f}' => {
                let byte = character as u8;
                output.push('%');
                output.push(HEX[(byte >> 4) as usize] as char);
                output.push(HEX[(byte & 0x0f) as usize] as char);
            }
            _ => output.push(character),
        }
    }
    output
}

/// Decode a path produced by [`encode_lossless_path`].
pub fn decode_lossless_path(encoded: &str) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut bytes = Vec::with_capacity(encoded.len());
        let encoded_bytes = encoded.as_bytes();
        let mut index = 0;
        while index < encoded_bytes.len() {
            if encoded_bytes[index] == b'%' && index + 2 < encoded_bytes.len() {
                let high = (encoded_bytes[index + 1] as char).to_digit(16);
                let low = (encoded_bytes[index + 2] as char).to_digit(16);
                if let (Some(high), Some(low)) = (high, low) {
                    bytes.push(((high << 4) | low) as u8);
                    index += 3;
                    continue;
                }
            }
            let character = encoded[index..]
                .chars()
                .next()
                .expect("non-empty encoded slice");
            let mut buffer = [0u8; 4];
            bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
            index += character.len_utf8();
        }
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(encoded.replace("%25", "%"))
    }
}

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let absolute = path.is_absolute();
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop_normal = output
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_)));
                if can_pop_normal {
                    output.pop();
                } else if !absolute {
                    output.push(component.as_os_str());
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                output.push(component.as_os_str())
            }
        }
    }
    if output.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        output
    }
}

pub fn realpath_allow_missing(path: &Path) -> PathBuf {
    realpath_with_policy(path, false)
}

/// Resolve existing ancestors while optionally preserving an existing final symlink.
pub fn realpath_preserve_final_symlink(path: &Path) -> PathBuf {
    realpath_with_policy(path, true)
}

fn realpath_with_policy(path: &Path, preserve_final_symlink: bool) -> PathBuf {
    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let path = anchored.as_path();

    if preserve_final_symlink
        && let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        let name = path.file_name().map(PathBuf::from);
        let parent = path.parent().unwrap_or_else(|| Path::new("/"));
        let mut resolved =
            std::fs::canonicalize(parent).unwrap_or_else(|_| normalize_lexical(parent));
        if let Some(name) = name {
            resolved.push(name);
        }
        return resolved;
    }

    if path.exists() {
        return std::fs::canonicalize(path).unwrap_or_else(|_| normalize_lexical(path));
    }
    let mut missing = Vec::new();
    let mut cursor = path;
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = cursor.parent() else { break };
        cursor = parent;
    }
    let mut result = std::fs::canonicalize(cursor).unwrap_or_else(|_| normalize_lexical(cursor));
    for name in missing.iter().rev() {
        result.push(name);
    }
    result
}

pub fn full_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    // The pre-optimization encoder is the compatibility oracle for persisted
    // SQLite keys, including its unusual Unicode-before-invalid-byte behavior.
    fn historical_encoding(bytes: &[u8]) -> String {
        let mut output = String::new();
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte == b'%' {
                output.push_str("%25");
            } else if (0x20..0x7f).contains(&byte) {
                output.push(byte as char);
            } else if byte >= 0x80
                && let Ok(suffix) = std::str::from_utf8(&bytes[index..])
            {
                let character = suffix.chars().next().unwrap();
                output.push(character);
                index += character.len_utf8();
                continue;
            } else {
                use std::fmt::Write;
                write!(output, "%{byte:02X}").unwrap();
            }
            index += 1;
        }
        output
    }

    fn assert_compatible(bytes: &[u8]) {
        let encoded = encode_lossless_bytes(bytes);
        assert_eq!(encoded, historical_encoding(bytes), "bytes={bytes:?}");
        assert_eq!(decode_lossless_path(&encoded).as_os_str().as_bytes(), bytes);
    }

    #[test]
    fn lossless_encoding_preserves_unicode_before_and_after_invalid_bytes() {
        assert_eq!(encode_lossless_bytes("/汉字/%é".as_bytes()), "/汉字/%25é");
        assert_eq!(encode_lossless_bytes(b"\xc3\xa9\xff\xc3\xa9"), "%C3%A9%FFé");
        assert_eq!(encode_lossless_bytes(b"\xc3\xa9\xe2\x82"), "%C3%A9%E2%82");
        assert_eq!(
            encode_lossless_bytes(b"\xff\xc3\xa9\x00%\x7f"),
            "%FFé%00%25%7F"
        );
        assert_compatible(&["汉字/".as_bytes(), &[0xff], "é/%\n😀".as_bytes()].concat());
    }

    #[test]
    fn lossless_encoding_matches_all_two_byte_values() {
        for first in 0..=u8::MAX {
            for second in 0..=u8::MAX {
                assert_compatible(&[first, second]);
            }
        }
    }

    #[test]
    fn lossless_encoding_preserves_generated_unix_names_and_long_unicode_paths() {
        let mut seed = 0x8c91_45fe_b931_29adu64;
        for length in 0..=96 {
            for _ in 0..32 {
                let mut bytes = "é/".as_bytes().to_vec();
                for _ in 0..length {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    bytes.push(seed as u8);
                }
                bytes.extend_from_slice("/汉字/😀%".as_bytes());
                assert_compatible(&bytes);
            }
        }
        assert_compatible("汉字é😀/".repeat(512).as_bytes());
    }
}
