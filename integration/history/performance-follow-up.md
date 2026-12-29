# Performance follow-up

The optimizations retain filesystem coverage (including build outputs), indexed
freshness checks, output ordering, hardlink accounting, and Copy's publication
and recovery boundaries. They do not introduce a content cache.

- Tree resolves display-only metadata after truncation and reduces shallow
  recursive sizes once per directory before updating shared totals.
- Live Twig avoids a worker pool for flat directories on filesystems where the
  root link count describes subdirectories. The hint affects scheduling only,
  never coverage, and explicit thread settings still win. Shared size scanners
  no longer reserve a sharded hardlink set in each unused bucket.
- Indexed Twig reuses component-exact watcher lookups and owner validation
  within each phase of a multi-root query. It repeats those checks outside the
  read snapshot, without reusing the earlier proof cache.
- Watched Unearth reuses the prepared root and database connection. If the
  daemon handshake fails, it checks current coverage again before reading from
  SQLite. Recent queries use a directory-first plan for small subtrees; both
  plans preserve activity ties at the per-kind limit. Rendering shares one
  mode lookup per result and avoids following links for fixed symlink colours.
- fsxd reconciles exact binary path ranges, reuses a fresh publication-time
  metadata observation, and seeks into its ordered watch map for subtree
  removal and rebasing.
- Copy counts unrelated destination files once, without a metadata map for
  file-only previews. Batch media detection probes each device once. Atomic
  regular-file transfers write through the exclusive staging descriptor and
  release the temporary pathname after publication. Large dense files keep
  best-effort extent reservations across buffered fallback without changing EOF.

## Release comparisons

These warm local samples compare the pre-existing release artifacts with
isolated optimized builds, checking identical output. They are not
whole-filesystem or phone-transfer throughput estimates.

| Workload | Before | After |
| --- | ---: | ---: |
| Copy preview: 1,024 source files, 21,771 destination entries | 420.6 ms | 36.4 ms |
| Tree truncated classified listing on `/usr/share/man` | 29.82 ms | 12.53 ms |
| Tree metadata calls for that listing | 27,442 | 25 |
| Tree shallow size listing on `/usr/share/man` | 34.42 ms | 32.92 ms |
| Twig live long-size listing of a small flat source directory | 3.81 ms | 1.65 ms |
| Twig live long-size listing of 4,096 files | 13.21 ms | 10.66 ms |
| Twig indexed long-size listing of 4,096 files | 11.63 ms | 11.58 ms |
| Unearth recent: one old match among 30,000 unrelated newer files | 7.75 ms | 1.62 ms |
| Client opens of the main SQLite database on a healthy watched query | 4 | 1 |

For the transfer fallback, an isolated 64 MiB test forced the kernel-copy route
to decline. The new route used one staging-file open instead of two and did not
truncate away its allocation; output length and SHA-256 stayed identical.

The regression inventory is
[`tests/output_contract/performance_contracts.json`](../tests/output_contract/performance_contracts.json).
Coverage includes case and byte distinctions in watched paths, recent-query
ties, symlink styling, hardlinks, collision counts, staging descriptors, and
live fallback when a watch becomes dirty during a failed handshake. Real
Android/MTP and privileged execution need device or interactive verification.
