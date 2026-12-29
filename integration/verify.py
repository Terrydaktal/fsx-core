#!/usr/bin/env python3
"""Build independent fsx packages and test the resulting binaries together."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib


HERE = Path(__file__).resolve().parent
DEFAULT_SOURCE_ROOT = HERE.parent.parent


def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args], text=True).strip()


def build_set(release, source_root, target, reuse, live_only, profile="release"):
    binaries = {}
    expected_core = f"git+{release['core_url']}?rev={release['core']}#{release['core']}"
    for name, package in release["tools"].items():
        repo = source_root / name
        revision = git(repo, "rev-parse", "HEAD")
        if revision != package["revision"] or Path(git(repo, "rev-parse", "--show-toplevel")) != repo.resolve():
            raise SystemExit(f"{repo} is not the checkout pinned by release-set.json")
        lock = tomllib.loads((repo / "Cargo.lock").read_text())
        core_sources = [row.get("source") for row in lock["package"] if row["name"] == "fsx"]
        if core_sources != [expected_core]:
            raise SystemExit(f"{repo} does not lock the public fsx-core revision in release-set.json")
        dirty = bool(git(repo, "status", "--porcelain=v1"))
        print(f"{name}: {revision} ({'dirty' if dirty else 'clean'})", flush=True)
        selected = package["binaries"]
        if live_only:
            selected = {key: binary for key, binary in selected.items() if key not in ("FSXD", "UNEARTHD")}
        if not reuse:
            command = ["cargo", "build", "--locked", "--profile", profile, "--target-dir", str(target)]
            if live_only:
                command += ["--no-default-features"]
            elif package.get("features"):
                command += ["--features", ",".join(package["features"])]
            for binary in selected.values():
                command += ["--bin", binary]
            subprocess.run(command, cwd=repo, check=True)
        for key, executable in selected.items():
            binary = target / profile / executable
            if not binary.is_file() or not os.access(binary, os.X_OK):
                raise SystemExit(f"missing executable: {binary}")
            info = json.loads(subprocess.check_output([str(binary), "--build-info"], text=True))
            # Cargo reports the release profile family for some custom profiles.
            if info["git_sha"] != revision or info["profile"] not in {"release", profile}:
                raise SystemExit(f"{binary} reports the wrong source revision or profile: {info}")
            expected_package = "unearth" if key == "UNEARTHD" else executable
            if info["package"] != expected_package:
                raise SystemExit(f"{binary} reports the wrong package identity: {info}")
            with binary.open("rb") as stream:
                checksum = hashlib.file_digest(stream, "sha256").hexdigest()
            print(f"  {executable}: {checksum}", flush=True)
            binaries[key] = str(binary)
    return binaries


def live_smoke(binaries, env):
    with tempfile.TemporaryDirectory(prefix="fsx-split-live-") as directory:
        root = Path(directory)
        source = root / "source"
        source.mkdir()
        needle = source / "fresh-needle.txt"
        needle.write_text("live traversal\n")
        database = root / "absent" / "index.sqlite"
        isolated = {**env, "HOME": str(root), "XDG_CACHE_HOME": str(root / "cache"),
                    "XDG_STATE_HOME": str(root / "state"), "FSX_INDEX_DB": str(database)}

        def run(key, *args, input_text=""):
            return subprocess.run([binaries[key], *map(str, args)], cwd=root, env=isolated,
                                  input=input_text, text=True, capture_output=True,
                                  check=True, timeout=20).stdout

        if run("UNEARTH", "--live", "--file", "fresh-needle", source).splitlines() != [str(needle)]:
            raise SystemExit("SQLite-free Unearth did not find the live fixture")
        for key in ("TREE", "TWIG"):
            if "fresh-needle.txt" not in run(key, "--color=never", source):
                raise SystemExit(f"SQLite-free {key} did not list the live fixture")
        copied = root / "copy.txt"
        run("COPY", needle, copied, input_text="y\n")
        if copied.read_bytes() != needle.read_bytes() or database.parent.exists() or (root / "cache/fsx/index").exists():
            raise SystemExit("standalone live smoke changed the expected copy or opened an index")
    print("SQLite-free live listing, search and copy smoke passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-root", type=Path, default=DEFAULT_SOURCE_ROOT,
                        help="parent of the independent Git checkouts")
    parser.add_argument("--target-dir", type=Path, help="output directory (default: integration target)")
    parser.add_argument("--reuse", action="store_true", help="test an already built release set")
    parser.add_argument("--sqlite-free", action="store_true", help="build without defaults and run live-only smoke")
    parser.add_argument("--previous-fsxd", type=Path, help="test the current tools against a prior daemon release")
    parser.add_argument("--previous-twig", type=Path, help="test a prior Twig release against the current daemon")
    options = parser.parse_args()
    # A reused artifact's build metadata does not prove its feature set.
    if options.reuse and options.sqlite_free:
        parser.error("--sqlite-free requires a new build; it cannot be combined with --reuse")
    if options.sqlite_free and (options.previous_fsxd or options.previous_twig):
        parser.error("index compatibility tests require indexed builds")
    target = options.target_dir or (HERE / "target" if not options.sqlite_free else HERE / "target/live")
    binaries = build_set(json.loads((HERE / "release-set.json").read_text()),
                         options.source_root.resolve(), target.resolve(), options.reuse, options.sqlite_free)
    env = dict(os.environ)
    env.pop("COPY_RS_RUN_SUDO_TEST", None)
    if options.sqlite_free:
        live_smoke(binaries, env)
    else:
        env.update({f"FSX_{name}_BIN": path for name, path in binaries.items()})
        subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests",
                        "-p", "test_artifacts.py", "-v"], env=env, cwd=HERE, check=True)
        subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s",
                        "tests/output_contract", "-v"], env=env, cwd=HERE, check=True)
        for name, prior in (("FSXD", options.previous_fsxd), ("TWIG", options.previous_twig)):
            if prior is None:
                continue
            prior = prior.resolve(strict=True)
            if not prior.is_file() or not os.access(prior, os.X_OK):
                raise SystemExit(f"not an executable: {prior}")
            print(f"Checking indexed/live parity with prior {name}: {prior}", flush=True)
            subprocess.run([
                sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests/output_contract",
                "-p", "test_indexed_stats.py", "-k", "test_indexed_and_live_listing_and_styles_agree_after_updates", "-v",
            ], env={**env, f"FSX_{name}_BIN": str(prior)}, cwd=HERE, check=True)


if __name__ == "__main__":
    main()
