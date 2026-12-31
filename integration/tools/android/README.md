# Android builds and smoke tests

These scripts build the independent ARM64 tool repositories without `fsxd`
or the index features. They use the sibling repos by default. Set
`FSX_CHECKOUTS` to locate them elsewhere. Friz defaults to `$FSX_CHECKOUTS/friz`,
or can be selected with `FRIZ_DIR`; no shortcut is needed. Friz still needs
its own `fuzzy-rank` dependency.

Install the Android Rust target and either `cargo-ndk` or an Android NDK linker,
then run:

```sh
tools/android/build.sh check   # cross-target type/build check
tools/android/build.sh         # release binaries
tools/android/smoke.sh         # rooted adb device smoke test
```

The smoke test expects a conventional user-invoked root command named `sudo`.
Set `FSX_ANDROID_ROOT_CMD` when the phone uses a different wrapper. It creates
only a unique directory under `/data/local/tmp/fsx-smoke.*`, verifies Tree,
Unearth live mode, Twig, Copy, and the absence of SQLite files, and removes that temporary directory on
exit. Friz is built and pushed, but is not automatically driven because its UI
requires an interactive `/dev/tty`.

The no-default-features builds are deliberate: Unearth and Twig then omit their
optional SQLite/index dependencies. Desktop builds keep the normal indexed
features. Android outputs are collected in the integration target directory
unless you set `CARGO_TARGET_DIR`.
