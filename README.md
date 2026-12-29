# fsx-core

`fsx` is the shared filesystem fact layer for the Tree, Twig, Unearth, and Copy
tools. It deliberately does not own command-line flags, sorting policy, search
semantics, transfer decisions, or terminal layout.

The repository publishes the library crate `fsx`, not an executable. Consumers
pin its Git revision and select only the required features. For example,
Tree and Copy do not enable `index`, and Twig and Unearth can omit it for
SQLite-free builds. The library never requires a sibling Cargo workspace.

Run `cargo test --all-features` and `cargo test --no-default-features` here.
The [integration suite](integration/README.md) runs cross-tool output and index
compatibility tests. Unearth owns schema migrations, and Twig must fall back to a live read
when the indexed data cannot be proven compatible and fresh.

The repository's source history was extracted from `crates/fsx` in the fsx
workspace. Keep Git pins immutable; publish the core revision before switching
tool manifests to a new revision. Application build identities come from each
consuming tool's Git checkout, not this library.

The crate provides:

- stable metadata snapshots with explicit logical and allocated-size semantics;
- lexical path normalization and missing-leaf path resolution;
- storage detection and automatic worker limits for recursive scans;
- bounded top-level or fully retained recursive filesystem scanning with optional aggregation;
- candidate-only hard-link accounting and symlink-cycle protection;
- batched clean-index recursive statistics for a root and its visible children;
- Git-ignore matching and porcelain status parsing;
- terminal escaping, file URI encoding, and compact size/count formatting.
- shared `ls`-style timestamp formatting and ANSI dim detail-column styling.
- reversible Unix path encoding for UTF-8/SQLite boundaries, plus checked saturating arithmetic
  for filesystem aggregate overflow diagnostics.

The first release is Linux-oriented because the consumers use Unix inode,
allocation-block, and mode information. APIs expose optional fields where the
underlying platform cannot provide those values.

### Storage-aware scans

Run `cargo run --example storage -- . /mnt/data` to inspect scheduling hints
without traversing either tree. Call `storage::for_path` once per scan root or
`for_device_at` with known metadata. For new transfer targets, use
`endpoint_device` first to find the nearest existing parent. On Linux the
probe uses mount information and sysfs, including Btrfs members, partitions
and stacked devices such as LUKS. Rotational media use a single scan worker.
SSD and NVMe scans are capped at 8 and 16 respectively, subject to each
caller's lower limit. Unknown devices keep the caller's fallback. These
hints do not exclude paths or change index freshness checks.

## Project Structure

```text
fsx/
├── Cargo.toml
├── README.md
└── src/
    ├── lib.rs          public API and integration tests
    ├── entry.rs        shared path/depth/metadata entry snapshots
    ├── metadata.rs     logical/allocated metadata snapshots and inode keys
    ├── index.rs        freshness and batched exact recursive index aggregates
    ├── mount.rs        Linux mount topology lookup
    ├── storage.rs      storage classification and scan worker limits
    ├── path.rs         lexical and missing-leaf path operations
    ├── scan.rs         bounded traversal and recursive aggregation
    ├── ignore.rs       Git-ignore matching
    ├── git.rs          Git porcelain status parsing
    ├── terminal.rs     escaping, file URIs, and OSC 8 links
    ├── format.rs       size and count formatting
    ├── path_cache.rs   fzf history directory/file cache output
    └── error.rs        shared error types
```

The four consumers provide the input flags and choose policies, call the fsx
fact APIs, then render or act on the returned data. `fsx` has no executable or
background pipeline of its own and creates cache files only when a consumer
explicitly calls `path_cache::write_raw_paths`.

`scan::scan_top_level` streams one filesystem walk into a root aggregate and
one aggregate per immediate child. It does not retain descendants or build an
aggregate for every directory. Hardlink candidates are deduplicated globally
for the root and independently per child; completion, error-count, and overflow
state travel with the returned snapshot so concurrent callers do not share
mutable status.

`encode_lossless_path` and `decode_lossless_path` are intended for text-only storage boundaries
such as SQLite. They preserve valid Unicode, escape `%`, and encode invalid Unix bytes as `%XX`.
Use the decoded `PathBuf` for filesystem calls and the encoded string for SQL keys. Aggregate
callers can use `overflow::checked_add_u64` to saturate safely while retaining an explicit
overflow signal.
