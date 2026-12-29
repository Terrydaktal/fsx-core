//! Inspect scan scheduling without opening files or walking the supplied trees.
fn main() {
    for path in std::env::args_os().skip(1) {
        let path = std::path::Path::new(&path);
        let kind = fsx::storage::for_path(path);
        println!(
            "{}: {kind:?}, scan cap with 16 available: {}",
            path.display(),
            kind.scan_threads(16)
        );
    }
}
