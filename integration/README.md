# fsx cross-tool verification

This directory is part of fsx-core. It has no separate Git repository or
runtime dependency. The tools retain their own independent Cargo manifests,
lockfiles, versions, release profiles, and single-tool tests.

```text
integration/
├── release-set.json       pinned application and core revisions
├── verify.py              assemble and verify the independent releases
├── lineage.py             check compiled source, features and release receipts
├── rollout.py             read-only consumer pin audit and proposed manifest diffs
├── tests/output_contract/ cross-tool classifier, link, and index parity
├── tools/android/         SQLite-free builds and on-device smoke tools
├── tools/build/           resource fixtures, source and symbol packaging
└── history/               former-workspace performance and diagnostic reports
```

## Test the current worktrees

From this directory with sibling checkouts of Tree, Twig, Unearth and Copy:

```sh
python3 verify.py --candidate --full
python3 verify.py --candidate --sqlite-free --full
python3 tools/build/performance-regressions.py --bin-dir target/candidate/release --trace-costs --files 4096 --repeat 3
tools/android/build.sh check
```

`--candidate` explicitly selects the current fsx-core worktree. The verifier
checks the actual Cargo artifacts from a neutral directory, including which
core and features were compiled. This allows testing a change before the Git
pins move. `--full` adds all four output suites and the private watcher tests
to the cross-tool checks. The separate SQLite-free lane builds four live tools
without the daemons and checks that a fixture copy, listing and search work
without an index. With `--full`, it also runs the cross-tool and individual
CLI contracts except for index queries and watcher tests. Neither lane installs binaries or restarts a service.

The performance runner uses disposable fixtures. Compare medians and peak
memory on the same machine and filesystem; `--trace-costs` also needs
`strace` to check worker creation, index opens and redundant metadata calls.
See [the contract inventory](tests/output_contract/performance_contracts.json)
for the independent checks, including tests needing optional hardware or privileges.

## Adopt a published core

1. Run `python3 rollout.py` for an offline audit of the manifest and lockfile
   pins in all eight Git consumers. Resolve disagreements before updating.
2. After publishing fsx-core, `python3 rollout.py --published FULL_SHA`
   verifies the remote main revision and prints proposed manifest diffs.
   It does not edit files, change Git refs or publish anything.
3. Apply the reviewed changes and let Cargo update each lockfile from a
   directory outside any local Cargo path overrides, using
   `cargo check --manifest-path /path/to/app/Cargo.toml`. Review dependency
   changes and repeat with `--locked`. Do not substitute hashes in lockfiles.
4. Once the tools are published, record the four application commits and
   shared core commit in `release-set.json`. With clean application checkouts
   at those revisions, run `python3 verify.py --full` and
   `python3 verify.py --sqlite-free --full`. For compatibility tests supply
   `--previous-fsxd` or `--previous-twig` to the indexed verifier.

Use `--source-root` to locate application checkouts for the Python commands;
the Android helper accepts `FSX_CHECKOUTS`. The default indexed release target
is `target/release`. `verify.py --reuse` accepts only matching release receipts
and binary hashes, never candidate or SQLite-free builds.

Copy preview and Unearth search contracts now run in their owning repos.
Tree and Twig have only their own copies of the single-tool contracts.
For standalone version counters and `--version`, build from full Git clones
with the Python version documented by the app. Code from the package registry
and fsx-core's own ABI version aren't used for the app's version counter.
`version <command>` can read the embedded version from a built ELF without
running the command. Rebuild to advance its build version; `version … update`
doesn't edit these apps' Cargo manifest versions.

## Release artifacts and debugging

```sh
tools/build/release-artifacts.sh
# Set ARTIFACT to the directory printed by the command above.
tools/build/verify-symbolization.sh "$ARTIFACT"
tools/build/verify-source-retrieval.sh "$ARTIFACT"
tools/build/retrieve-source.sh "$ARTIFACT" ./retrieved-fsx-source fsxd
```

The packager builds `release-symbols` without diagnostic Copy hooks. It
records each executable's application commit, dirty flag, format version, ELF
Build ID, and checksums for the stripped and matching debug files. Source
archives include the exact checked worktree of each app and a Git export of
the pinned shared core. Packaging requires clean, pinned application checkouts;
uncommitted candidate builds are never release artifacts.
The manifest is published only after all binaries and source checks succeed.
The symbol check resolves an address using only an isolated binary/debug pair;
the retrieval check validates archive digests and extracts each application under
its own directory. Give the retrieval command an optional binary name to
retrieve just its own sources and the matching core. Source extraction
requires Python's tarfile data filter.

For source-level debugging, use each application's recorded `build_root` to
map its original paths to the retrieved checkout in your debugger. The former
workspace's debuggability contract and notes are in `history/` for reference,
not active validation of the split paths. Copy owns the diagnostic overhead
check, and Unearth owns the daemon evidence capture script.

The downloaded symbol and source files are for verification, not installation.
This checkout does not replace the installed service or change watch coverage.
