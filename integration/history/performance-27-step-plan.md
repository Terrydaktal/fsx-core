# Further performance implementation plan

This implements the October 2026 audit's 27 findings. Preserve visible output,
ordering, search coverage and freshness, exact path encoding, hardlink accounting,
error reporting, cancellation, safe publication, and every transfer durability
boundary. Existing Tree/Twig output fixes are retained. No content cache is added.

## Implementation steps

1. [x] Tree: remove the redundant global worker pool.
2. [x] Tree: collect metadata and executable permissions only when used.
3. [x] Tree: remove name-comparison allocations and prepare numeric sort keys.
4. [x] Tree: release scan maps before rendering and reduce reverse-output copies.
5. [x] Twig: batch overlapping recursive size/count requests per invocation.
6. [x] Twig: pin dot entries in place while preserving stable ordering.
7. [x] Unearth/fsxd: initialize workers only when needed and reuse the scan pool.
8. [x] Index refresh: pack nullable metadata with explicit presence bits.
9. [x] Daemon queries: batch each protocol result's framing writes.
10. [x] Recent queries: replace repeated OFFSET paging with ordered cursors.
11. [x] Unearth: omit redundant preliminary sorting when final sorting owns order.
12. [x] Indexed sizes: maintain direct logical-file counters transactionally.
13. [x] Watcher: skip ancestry bookkeeping when no reconciliation captures exist.
14. [x] Query workers: use channel shutdown instead of idle timeout polling.
15. [x] Copy moves: index directory cleanup paths instead of quadratic lookup.
16. [x] Copy: move consumed preview/path collections instead of cloning them.
17. [x] Copy preview: borrow names and reuse prepared directory rows.
18. [x] Copy: synchronize hardlink publication per identity.
19. [x] Copy verification: reuse size-aware worker buffers.
20. [x] Copy backups: reuse a lazy buffer through recursive fallback.
21. [x] Copy telemetry: share device discovery and reuse counter-read buffers.
22. [x] Shared paths: make lossless encoding linear with exact byte compatibility.
23. [x] Shared colours: avoid hashing every possible suffix.
24. [x] Shared ignores: reuse inherited matcher chains per directory.
25. [x] Raw-path output: finalize without opening disposable continuation files.
26. [x] Hyperlinks: append directly with fewer temporary strings.
27. [x] Release artifacts: avoid optimizing unused tests/benchmarks in build steps.

## Verification and measurements

Each step receives focused behavior or mechanism coverage where relevant, using
the existing Rust and output-contract suites. Database migrations, NULL/value
transitions, IPC bytes/shutdown, arbitrary Unix names, nested ignore whitelists,
overlapping roots, hardlinks, and Copy's failure/publication boundaries require
explicit regression checks. Final checks include workspace all-feature tests,
output contracts, Copy integration/fault tests, standalone builds, strict CI
Clippy, formatting, shell checks and uninstrumented release output verification.

Before/after measurements use the existing private fixture harness. Extend it
with indexed/daemon and name/colour workloads. Record artifact identity, CPU,
elapsed time and peak RSS; distinguish warm synthetic measurements from real
filesystem performance. Production services and user data are not test fixtures.

## Results

All 27 implementation steps are complete. No content cache was introduced, no
production service was started or restarted, and no changes were committed.
Twig batches both live and indexed overlapping roots, preserving independent
hardlink accounting for each requested root and falling back when indexed
coverage or freshness cannot be established.

### Verification

- Workspace all-target/all-feature tests: **253 Rust tests passed**, plus nine
  benchmark smoke cases. Tests/benchmarks remain in the verification job; only
  deployable release build jobs omit `--all-targets`.
- The five normal release artifacts were rebuilt. **74 output-contract tests
  passed** against those explicit release paths, including ordering, metadata,
  ANSI/hyperlink bytes, indexed/live parity and target-directory freshness.
- Copy: **193 integration/fault tests passed**, with one actual privilege
  escalation test deliberately skipped. Real localhost SSH/rsync, live signals,
  crash boundaries and adversarial mutation were exercised using private fixtures.
- SQLite-free fsx, Twig and Unearth builds/tests passed. Strict workspace Clippy
  passed with the existing CI presentation-lint allowlist; formatting, shell
  checks, whitespace checks and the debuggability contract validator passed.
- Copy's diagnostic isolation gate passed: fault hooks are absent from normal
  release artifacts and present in the separately built diagnostic artifact.
- The symbolized release artifact build, clean-machine symbolization and source
  retrieval checks passed. Symbolization verification exposed and received a
  narrow fix for an early-exiting `awk` consumer causing producer SIGPIPE under
  `pipefail`.

Verification exposed a separate invalid-path bug: a nonexistent nested literal
search root could fall back to scanning `/`. The narrow parser correction keeps
documented global shorthands intact. Repeated release-process tests cover 48
empty/missing-root invocations and 24 expired-deadline invocations. Both walkers
also check cancellation at bounded entry intervals and before recursion.

### Measured results

Measurements were taken on private, warm, 4,096-file fixtures, with three repeats
before and after. The final measurement ran without concurrent agent builds or
test jobs. Other system activity was not stopped. Values are medians; CPU is the
sum of the reported user/system medians, not wall time. These short synthetic
workloads are not whole-disk benchmarks or guarantees for every invocation.

| Existing workload | Before ms | After ms | Before CPU ms | After CPU ms | Before peak KiB | After peak KiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Copy preview | 9.644 | 9.278 | 15.852 | 14.031 | 46,588 | 46,660 |
| Copy tiny atomic transfer | 66.033 | 63.708 | 283.848 | 256.885 | 53,004 | 50,772 |
| Tree truncated sizes/counts | 5.501 | 3.452 | 17.506 | 12.562 | 78,824 | 45,848 |
| Twig live sizes | 4.296 | 4.067 | 16.684 | 16.664 | 68,212 | 74,548 |
| Unearth name top-k sizes | 4.806 | 2.975 | 15.284 | 6.325 | 49,140 | 49,476 |
| Unearth overlapping sizes | 4.959 | 3.984 | 15.842 | 11.098 | 49,248 | 51,192 |
| Unearth styled files | 7.793 | 6.170 | 11.826 | 9.353 | 52,004 | 49,348 |

Tree's measured peak RSS fell about **42%**, with elapsed time about **37%**
lower. Unearth's measured live searches were about **20–38%** faster. Copy's
improvements were modest on this fixture. Twig's live elapsed time improved
slightly, but peak RSS rose about **9%**; this is not a blanket memory-reduction
claim. Packed refresh records have a separately tested structural reduction:
`ScannedIndexEntry` is 96 rather than 144 bytes, and `ExistingIndexEntry` is 112
rather than 160 bytes on 64-bit targets, excluding separately allocated paths.

The expanded harness also checks new workloads with no pre-change baseline:

| Additional workload | Elapsed ms | CPU ms | Peak KiB |
| --- | ---: | ---: | ---: |
| Twig live overlapping roots | 3.845 | 16.276 | 64,580 |
| Twig indexed sizes | 2.405 | 2.142 | 13,944 |
| Twig indexed overlapping roots | 1.994 | 1.814 | 13,724 |
| Unearth long coloured names | 3.411 | 4.607 | 51,684 |
| Unearth indexed styled files | 6.969 | 6.154 | 13,400 |
| Unearth indexed recent files | 2.127 | 1.817 | 12,920 |
| Unearth indexed logical sizes | 2.710 | 2.304 | 13,964 |

The harness creates a private daemon/index and asserts that target-directory
additions and modifications become searchable before declaring success. It
does not measure a stale cache or traverse user data. The local machine-readable
report is `target/performance-27-after.json` (an ignored generated artifact).

Release artifact SHA-256 identities for this final run:

```text
tree     0a01dc1903f1b239d34390d5e95c5c32fcaa1497d8a8c499806636db30481f62
twig     d4a54ed7550fc9fd204f394a8e1ed7c6f83c0da44a4547d405bebcd534066991
unearth  28725176cfa0f2654fb923d4a2c356c6c04f68762091580b4a21635a51b3f837
copy-rs  142695d35f5536b1663c99a11ac137d9c24f0da818c5aba85466526a931a46c4
fsxd     41cf18c391c1e3244f8dd7c42294d8fa65eb22082565cb7390d192a9a301284f
```

Pre-change identities captured with the original seven workloads:

```text
tree     11994577ac5865564e5b4425230b53d9abf7c5ea6d36ab51fec968a0f9eece94
twig     6b8b98ef9f1b614ee72d7b632695c2ab09e18f68efbbc028a4a6c0b0d271534a
unearth  eaf61d792037a48459b4cff14959ab3bfa40236de42b5cd3b413ec1b7647c37c
copy-rs  e28eedadbb524ba402dd9f714a9ee92e6cf575f56c1d96d4963ea4d14b26754d
```

### Limits of this local verification

The existing shell help matrix's global shorthand case scans all of `/` before
searching matched roots. It exceeded its unchanged 20-second budget on this
host, so that unbounded host-wide case did not pass here. Parser contracts and
bounded real-walker/output tests passed; no shorthand semantics or test deadline
was changed to hide this limitation.

Root-required kernel ENOSPC/read-only/device-removal experiments, actual `sudo`
escalation, Android cross-compilation and rooted-device runs were not executed.
The privileged Linux harness's syntax/safety gate passed without escalation.
These limits are separate from the completed implementations and passing local
regression suites; they must not be described as tested platform guarantees.

## Single-directory `la -S` follow-up (10 October 2026)

The previous multi-root batching is not used by the ordinary one-directory
listing path. This follow-up addresses that path directly, preserving allocated
size semantics, independent root/child hardlink accounting, live top-level
metadata, exact terminal bytes, error counts and indexed freshness validation.

1. [x] Live: omit unused per-file child aggregate buckets from listing scans.
2. [x] Live: propagate bucket IDs and reduce directory results without a central
   aggregation lock per directory.
3. [x] Both: reuse invocation-local canonical root/filesystem/root metadata facts.
4. [x] Both: append long-format rows into reused buffers, reducing temporary
   strings and using the existing append-style hyperlink helpers.
5. [x] Indexed: benchmark and select a prefix-range aggregation alternative that
   avoids SQLite's temporary subtree grouping without write amplification.

The original release artifacts were saved before implementation. The performance
harness now includes the user's long, classified, coloured and hyperlinked size
flags, both live and indexed, plus a wide file-heavy fixture. Presentation hashes
normalize only the temporary path prefix and must match between the live and
indexed paths. All four long-listing presentation hashes match both between
live/indexed modes and between the saved and rebuilt release artifacts.

### Implementation and verification

The generic top-level scanner still returns child aggregates for every entry;
the new listing-specific entry point omits only unused file/symlink buckets.
All immediate metadata and root totals remain available. Numeric branch IDs
replace descendant path reconstruction. Reductions retain at most 128 child
slots each and at most 32 reduction slots, publishing through per-child locks
only when needed. Root and child hardlink identity sets remain independent.

Twig passes its fresh root metadata into the collector, reuses one canonical
base and one filesystem verdict, and moves child names without cloning in
size-only/count-only conversions. Mount-detection internals and the NTFS legacy
fallback retain their existing canonicalization behavior. Long rendering now
appends fields, permissions, names and links into reused output/scratch buffers.
Its previous renderer is retained only under `cfg(test)` as a byte-exact oracle.

The indexed listing uses an ordered path-prefix range and borrowed SQLite rows
instead of a temporary grouping B-tree. A child map handles interleaved names
such as `a`, `a!`, `a!/z`, `a/z`; lexical ordering alone does not make child
subtrees contiguous. One read transaction and a watcher proof before/after the
query reject mixed or concurrently changed committed generations. Invalid,
missing or overflowing facts fall back to a live scan. No schema migration,
recursive rollup, writer-side amplification or persistent metadata/content cache
was added. This does not introduce a barrier for filesystem events still
buffered by the watcher; the proof validates committed index publication.

Final local checks passed:

- Production-feature release workspace build.
- 275 all-feature workspace Rust tests and nine Criterion smoke cases. The one
  intentionally ignored query benchmark was executed separately and passed.
- 89 shared/Twig no-default-feature Rust tests, without SQLite/index features.
- 77 process-level output contracts against explicit release paths for all five
  binaries, including a private release daemon, allocated-block/hardlink oracles,
  committed target updates, hyperlink boundaries and the real PTY alias flags.
- Renderer regressions covering 1,024 exact-output configurations, 64 partial Git
  configurations and all 8,192 plain/coloured permission combinations.
- Independent scanner tests for wide/deep trees, depth limits, symlink cycles,
  hardlinks, missing/unreadable roots, metadata reuse and bounded reductions.
- Indexed malformed-fact, overflow, query-plan and WAL concurrent-publication
  regressions; harmless heartbeat renewal remains accepted.
- CI's warnings-as-errors Clippy command with its existing explicit allowlist,
  formatting, Python compilation and `git diff --check`.
- The full 18-workload performance harness with 2,048 files and two repeats,
  including all four tools and private target-directory freshness checks.

### Follow-up measurements

Two quiet end-to-end comparisons used private warm 4,096-file fixtures, seven
repeats per workload, first before/after and then after/before. No concurrent
agent build or test jobs ran during these comparisons; unrelated host activity
was not controlled. The following table records the first comparison. CPU is
the sum of reported user/system medians, and RSS is median per-process peak KiB.

| Workload | Before ms | After ms | Before CPU ms | After CPU ms | Before peak KiB | After peak KiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Live sizes | 4.152 | 4.282 | 17.125 | 17.580 | 70,480 | 70,000 |
| Live overlapping roots | 3.763 | 3.920 | 16.898 | 14.108 | 60,100 | 60,056 |
| Live long `la -S` | 4.076 | 4.046 | 15.446 | 14.776 | 77,024 | 64,400 |
| Live wide long `la -S` | 19.003 | 13.584 | 34.856 | 27.746 | 92,484 | 91,268 |
| Indexed sizes | 1.976 | 2.091 | 2.018 | 1.888 | 13,908 | 13,872 |
| Indexed overlapping roots | 1.886 | 1.676 | 1.541 | 1.614 | 13,852 | 13,868 |
| Indexed long `la -S` | 2.283 | 2.042 | 2.248 | 2.432 | 14,180 | 14,200 |
| Indexed wide long `la -S` | 16.483 | 11.972 | 16.195 | 11.707 | 24,412 | 24,320 |

Wide long listings were consistently faster: live elapsed time fell about 28%
in both comparisons, and indexed elapsed time fell 27–32%. Their CPU totals
fell 20–23% live and 28–30% indexed. The directory-heavy long listing's elapsed
improvement varied from under 1% to 12% live, and 5–11% indexed. Small/plain
workloads and RSS fluctuated, including some increases; these measurements do
not establish a universal latency or memory reduction. The structural bounds
and removal of temporary allocations are tested independently of noisy RSS.

The isolated release query benchmark retained 11 alternating-order samples
after two warmups, comparing the original SQL with the ordered fold:

| SQLite fixture | Directory rows | Original grouped µs | Ordered fold µs |
| --- | ---: | ---: | ---: |
| Empty | 1 | 31.089 | 22.242 |
| Tiny | 9 | 37.832 | 28.073 |
| Medium | 257 | 194.449 | 148.962 |
| Wide | 4,097 | 2,704.393 | 2,166.804 |
| Deep | 8,193 | 8,375.116 | 3,338.605 |
| Mixed names/prefixes | 4,097 | 2,196.851 | 1,953.811 |
| Hardlinks including deduction | 4,097 | 7,010.791 | 6,561.140 |

The ordered fold won all seven query-stage fixtures, justifying its production
selection. These synthetic, warm SQLite results are not whole-command or
whole-disk speed guarantees. Generated evidence is ignored under `target/`:
`la-size-five-{before,after}-quiet.json`,
`la-size-five-{before,after}-repeat.json`, `la-size-five-query-benchmark.log`,
`la-size-five-full-performance.json` and the associated verification logs.

Final release SHA-256 identities:

```text
tree     cf34ce92a8ed4f2796c48705c59134dccea522e8b40ff1e1d1c5962d30d295bb
twig     d6f1f8ce5e4768c032f200bf02ed8e27e0da4bbef43dfcc67c008f100fa3d8ef
unearth  5ebe248d953af9c826414619bb5a225af9ddbef7f820c789f58301d8b2be50e3
copy-rs  49a8f446bc52f179b5920d5960e37a53930ae54145e5991c496c3159e5840068
fsxd     644b9bfca3110f768677bf33ee8db62649c2f87102d7284edbce6a000e7af573
```

The production daemon was inactive and was not started or restarted. No user
directories were benchmarked. Android/root-required experiments and clean-machine
symbolization were not rerun for this performance-only follow-up.
