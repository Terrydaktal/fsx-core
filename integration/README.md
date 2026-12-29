# fsx cross-tool verification

This directory is part of fsx-core. It has no separate Git repository or
runtime dependency. The tools retain their own independent Cargo manifests,
lockfiles, versions, release profiles, and single-tool tests.

```text
integration/
├── release-set.json       pinned application and core revisions
├── verify.py              assemble and verify the independent releases
├── tests/output_contract/ cross-tool classifier, link, and index parity
├── tools/android/         SQLite-free builds and on-device smoke tools
├── tools/build/           resource fixtures, source and symbol packaging
└── history/               former-workspace performance and diagnostic reports
```

From this directory, with the published app checkouts beside fsx-core:

```sh
python3 verify.py
python3 verify.py --sqlite-free
python3 tools/build/performance-regressions.py --bin-dir target/release
tools/android/build.sh check
```

Set `--source-root` or `FSX_CHECKOUTS` to locate the application repositories
elsewhere. `verify.py` checks each application's Git revision and public core
lock pin; update `release-set.json` when adopting new commits. It prints the
built artifact hashes and uses an isolated fixture daemon to verify indexed
and live Twig output after build-directory updates. It doesn't install
binaries or restart the user's service. `--previous-fsxd` and
`--previous-twig` run the same parity case with a prior binary.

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
the pinned shared core. Package an uncommitted candidate only if you intend
to retain its untracked and modified source (archives are private by default).
The manifest is published only after all binaries and source checks succeed.
The symbol check resolves an address using only an isolated binary/debug pair;
the retrieval check checks archive digests and extracts each application under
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
