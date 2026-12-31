//! Shared filesystem primitives used by the fsx command-line tools.
//!
//! The crate reports filesystem facts. Consumers remain responsible for their
//! own CLI policy, sorting, presentation layout, search behavior, and transfer
//! decisions.

pub mod build_info;
#[cfg(feature = "colors")]
pub mod colors;
pub mod content;
#[cfg(all(feature = "delete", any(target_os = "linux", target_os = "android")))]
pub mod delete;
#[cfg(any(feature = "scan", feature = "delete"))]
#[path = "scan/discovery.rs"]
pub mod discovery;
#[cfg(feature = "scan")]
pub mod entry;
pub mod error;
pub mod format;
#[cfg(feature = "git")]
pub mod git;
pub mod hierarchy;
#[cfg(feature = "ignore")]
pub mod ignore;
#[cfg(feature = "index")]
pub mod index;
#[cfg(unix)]
pub mod lease;
pub mod metadata;
pub mod mount;
#[cfg(feature = "ntfs")]
pub mod ntfs;
pub mod overflow;
pub mod path;
pub mod path_cache;
pub mod process;
#[cfg(feature = "scan")]
pub mod scan;
pub mod snapshot;
pub mod storage;
#[cfg(feature = "terminal")]
pub mod terminal;

#[cfg(feature = "scan")]
pub use entry::EntrySnapshot;
pub use error::{Error, ErrorCode, Result, code_for_message};
pub use format::{
    format_count, format_size_compact, format_size_compact_3, format_size_iec, format_time_display,
};
pub use metadata::{
    EntryKind, HardlinkKey, MetadataSnapshot, allocated_size, is_hardlink_candidate, logical_size,
    metadata_snapshot, metadata_snapshot_for,
};
pub use path::{
    decode_lossless_path, encode_lossless_path, normalize_lexical, realpath_allow_missing,
    realpath_preserve_final_symlink,
};

#[cfg(test)]
mod tests;
