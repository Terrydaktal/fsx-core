# fsx-core

`fsx` supplies shared filesystem facts for Tree, Twig, Unearth, Trash, Copy,
Dirsize, Inspect, Friz and uvcache. It deliberately does not own command-line flags, sorting policy, search
semantics, transfer decisions, or terminal layout.

The repository publishes the library crate `fsx`, not an executable. Consumers
pin its Git revision and select only the required features. For example,
Copy and Friz do not enable `index`. Tree, Twig and Unearth can omit it
for SQLite-free builds. The library never requires a sibling Cargo workspace.

The optional `delete` feature exposes Linux descriptor-relative cleanup.
Callers authorize the targets: use `Directory::remove_tree` for a whole tree,
`remove_disjoint` only for non-overlapping trees, and `for_each_entry` for
independent manifest leaves that need verification. Use `Entry::remove_empty`
for ordered directory cleanup. The engine does not prompt, change permissions
or request elevated privileges. It shares the adaptive traversal scheduler
with scans, but enumerates pinned directories directly with `getdents64`.
Reuse a `Directory` across batches to reuse its lazily created worker pool.
Within a single large directory the engine splits file names between at most
two workers, and never does so inside an existing pool. For manifest checks
`Entry::stat` returns non-following identity, size, kind and modification time
without opening a descriptor for each file.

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
- depth-bounded listings, filterable snapshots and overlapping-root scans;
- Linux process identity, owner leases and clean-generation checks;
- raw NTFS record validation for logical totals and count-only listings;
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

### Size colours

Tree, Twig and Unearth pass the displayed byte count to `terminal::size_field`.
The scale is fixed across listings and interpolates logarithmically from green
through yellow (1 GiB) to dark red (500 GiB). Sizes of 500 GiB or more are bold.
Zero uses a muted green.
Tree's omitted sizes stay dim even at the darkest red.
Padding is applied to the plain label; ANSI codes do not affect alignment.
A nonempty `NO_COLOR` disables automatic colour, not explicit `--color=always`.

### Storage-aware scans

Run `cargo run --example storage -- . /mnt/data` to inspect scheduling hints
without traversing either tree. Call `storage::for_path` once per scan root or
`for_device_at` with known metadata. For new transfer targets, use
`endpoint_device` first to find the nearest existing parent. On Linux the
probe uses mount information and sysfs, including Btrfs members, partitions
and stacked devices such as LUKS. Rotational media use a single scan worker.
Use `storage::Workload` for automatic settings, never to override a user limit.
Metadata scans cap SSD and NVMe at 8 and 16 workers. Linux/Android NVMe
listings can use 24. NTFS record traversal uses at most 4 and deletion at
most 8. These hints never change index freshness checks or exclude paths.

Reuse `storage::Devices` for one operation to avoid repeating block-device
probes across planning, transfer and telemetry. `mount::MountTable::cached`
is a short-lived scheduling hint; use `fresh` for a new topology check,
including before attempting raw NTFS reads. Allocation comes from the
driver, not an MFT estimate. Missing records or unverified references
require live traversal.

`scan::walk::fold_files` reduces regular files without building a path for
each one. It skips unreadable entries; use `read_for_metadata` or
`walk_scoped` for callers that must report or reject incomplete scans.
`scan::physical_listing` retains visible levels only. `scan::scan_selected`
accepts a per-name `Selection` (skip, leaf or visit) and an entry projection.
Both use the same per-ancestor accounting as the full snapshot. A hardlink
adds one name per occurrence but contributes allocated bytes only once per
ancestor when deduplication is on. `scan::forest::measure` handles overlapping
requests without separately walking every requested subtree. Select payload,
regular-file counts or allocated sizes according to the caller's policy.

Tree uses the clean
index for unfiltered listings up to depth four and otherwise reads live metadata.
Indexed directory counts include the root; physical listing counts do not.
`snapshot` provides SQLite-free path discovery and validated streaming for
Friz. Snapshot and listing results do not authorize deletion.
`content` compares byte streams; the caller owns opening files and cancellation.

## Project Structure

```text
fsx-core/
├── Cargo.toml
├── integration/       cross-tool verification, release and benchmark tools
├── README.md
└── src/
    ├── lib.rs          public API and shared feature gates
    ├── tests.rs        end-to-end scan contracts
    ├── process.rs      process start/boot identity and heartbeat validation
    ├── lease.rs        private-file checks and advisory locks
    ├── entry.rs        shared path/depth/metadata entry snapshots
    ├── metadata.rs     logical/allocated metadata snapshots and inode keys
    ├── index.rs        freshness and batched exact recursive index aggregates
    ├── mount.rs        Linux mount topology lookup
    ├── ntfs.rs         checked MFT subtree accounting and count-only listings
    ├── storage.rs      storage classification and scan worker limits
    ├── path.rs         lexical and missing-leaf path operations
    ├── scan.rs         bounded traversal and recursive aggregation
    ├── scan/           discovery, selected levels, forest, physical and wide walks
    ├── ignore.rs       Git-ignore matching
    ├── git.rs          Git porcelain status parsing
    ├── terminal.rs     escaping, file URIs, and OSC 8 links
    ├── format.rs       size and count formatting
    ├── path_cache.rs   fzf history directory/file cache output
    └── error.rs        shared error types
```

The consumers provide the input flags and choose policies, call the fsx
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
