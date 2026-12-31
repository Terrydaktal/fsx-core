#!/usr/bin/env python3
"""Repeatable performance fixtures with correctness checks, not timing gates.

Runs only on freshly created temporary data. Its optional daemon watches only
that private fixture; no privilege escalation or user-tree traversal is needed.
wait4 reports child CPU and
peak RSS separately from fixture construction and output verification.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import signal
import sqlite3
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
CONTROLS = re.compile(r"\x1b\].*?(?:\x1b\\|\x07)|\x1b\[[0-?]*[ -/]*[@-~]")


def measure(runner: Path, command: list[str], output_path: Path, error_path: Path, input_path: Path,
            env: dict[str, str]) -> dict[str, float]:
    metrics_path = output_path.with_name("metrics")
    with output_path.open("wb") as output, error_path.open("wb") as error, input_path.open("rb") as stdin:
        with subprocess.Popen([str(runner), str(metrics_path), *command], stdin=stdin, stdout=output,
                              stderr=error, env=env, start_new_session=True) as process:
            try:
                process.wait(timeout=120)
            except subprocess.TimeoutExpired:
                # The unreaped runner owns this newly created process group.
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                raise
            if process.returncode:
                raise RuntimeError(f"{command}: {error_path.read_text(errors='replace')}")
    user, system, rss, elapsed = metrics_path.read_text().split()
    return {"elapsed_ms": float(elapsed),
            "user_ms": float(user) * 1000, "system_ms": float(system) * 1000,
            "peak_rss_kib": int(rss)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
    parser.add_argument("--files", type=int, default=4096)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--trace-costs", action="store_true", help="also check Linux strace budgets on a local filesystem")
    parser.add_argument("--only-twig", action="store_true",
                        help="measure just Twig, including coloured/hyperlinked long size listings")
    args = parser.parse_args()
    if args.files < 32 or args.repeat < 1:
        parser.error("--files must be >= 32 and --repeat must be positive")
    binaries = {name: (args.bin_dir / name).resolve(strict=True)
                for name in ("tree", "twig", "unearth", "copy-rs", "fsxd")}
    report = {"files": args.files, "repeat": args.repeat, "binaries": {
        name: {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
        for name, path in binaries.items()}, "workloads": {}}
    with tempfile.TemporaryDirectory(prefix="fsx-perf-") as directory:
        root = Path(directory)
        runner = root / "measure"
        subprocess.run(["cc", "-O2", "-Wall", "-Wextra", "-Werror", str(ROOT / "tools/build/measure.c"),
                        "-o", str(runner)], check=True)
        source = root / "source"
        source.mkdir()
        input_path = root / "stdin"
        input_path.write_text("y\n")
        expected_files = set()
        # Overlapping matching directories, target/ contents, tiny files and
        # sibling hardlinks exercise the optimizations without a content cache.
        for i in range(args.files):
            parent = source / f"bucket-{i // 64:04d}" / "target" / "nested"
            parent.mkdir(parents=True, exist_ok=True)
            path = parent / f"item-{i:06d}"
            path.write_bytes(bytes([i % 251]) * (64 + i % 1024))
            expected_files.add(str(path))
        targets = sorted(expected_files)
        for i in range(min(64, args.files)):
            path = source / f"hardlink-{i:04d}"
            path.hardlink_to(Path(targets[i]))
            expected_files.add(str(path))

        wide = root / "wide-files"
        wide.mkdir()
        for i in range(args.files):
            (wide / f"file-{i:06d}").write_bytes(bytes([i % 251]) * (64 + i % 1024))
        # Long listings must compare the same timestamps across separate
        # before/after fixture runs, rather than their construction time.
        for fixture_path in [source, *source.rglob("*"), wide, *wide.iterdir()]:
            os.utime(fixture_path, (1_700_000_000, 1_700_000_000), follow_symlinks=False)

        names = root / "long-names"
        names.mkdir()
        for i in range(256):
            (names / ("x" * 170 + f"-{i:03d}.tar.gz")).write_bytes(b"name fixture")
        overlapping = [source, source / "bucket-0000", source / "bucket-0000/target/nested"]

        state = root / "state"
        state.mkdir()
        env = {**os.environ, "XDG_STATE_HOME": str(state), "XDG_CACHE_HOME": str(root / "cache"),
               "FSX_INDEX_DB": str(root / "missing-index.sqlite3"),
               "COPY_RS_DISABLE_ETA_PRIORS": "1", "LC_ALL": "C", "TERM": "xterm-256color"}
        env["LS_COLORS"] = "di=34:ex=32:*.gz=31:*.tar.gz=35"
        # -U means auto; replace it with always while stdout is captured, so
        # this exercises the presentation used by the interactive fish alias.
        long_size_flags = ["-F", "--almost-all", "-laS", "--color=always", "--hyperlink=always"]

        def validate_long_listing(name: str, output_path: Path, output_text: str) -> str:
            fixture_path = wide if name.endswith("-wide") else source
            expected = {path.name for path in fixture_path.iterdir()} | {"."}
            rows = output_text.splitlines()
            observed = {row.rsplit(maxsplit=1)[-1].rstrip("/@*") for row in rows}
            assert len(rows) == len(expected) and observed == expected, name
            raw = output_path.read_bytes()
            assert b"\x1b[" in raw and b"\x1b]8;;file://" in raw, name
            # Compare exact presentation bytes while normalizing only the
            # private fixture's randomly generated absolute path prefix.
            return hashlib.sha256(raw.replace(str(root).encode(), b"<fixture>")).hexdigest()

        workloads = {
            "twig-live-sizes": ("twig", ["-aS", "--color=never", str(source)]),
            "tree-truncated-size-counts": ("tree", ["-Sc", "-L", "3", "-T", "4", str(source)]),
            "unearth-sparse-match": ("unearth", ["--live", "--file", "--color=never", "item-000000", str(source)]),
            "unearth-styled-files": ("unearth", ["--live", "--file", "--color=always", "*", str(source)]),
            "unearth-overlapping-sizes": ("unearth", ["--live", "--dir", "--sizes", "*", str(source)]),
            "unearth-name-top-k-sizes": ("unearth", ["--live", "--dir", "--sizes", "--sort", "name", "asc", "--limit", "5", "*", str(source)]),
            "copy-preview": ("copy-rs", ["--preview", str(source), str(root / "preview-dest")]),
            "copy-tiny-atomic": ("copy-rs", []),
            "twig-overlapping-roots": ("twig", ["-nSc", "-L", "--color=never", "--hyperlink=never", *map(str, overlapping)]),
            "unearth-long-coloured-names": ("unearth", ["--live", "--file", "--color=always", "--hyperlink", "*", str(names)]),
            "twig-live-la-s": ("twig", [*long_size_flags, str(source)]),
            "twig-live-la-s-wide": ("twig", [*long_size_flags, str(wide)]),
        }
        if args.only_twig:
            workloads = {name: item for name, item in workloads.items() if item[0] == "twig"}
        for name, (tool, arguments) in workloads.items():
            samples = []
            presentation_hashes = set()
            for iteration in range(args.repeat):
                destination = root / f"copy-dest-{iteration}"
                command = arguments if arguments else [str(source), str(destination)]
                output_path = root / "stdout"
                samples.append(measure(runner, [str(binaries[tool]), *command], output_path,
                                       root / "stderr", input_path, env))
                output_text = CONTROLS.sub("", output_path.read_text())
                if name in ("twig-live-la-s", "twig-live-la-s-wide"):
                    presentation_hashes.add(validate_long_listing(name, output_path, output_text))
                elif name == "unearth-sparse-match":
                    assert output_text.splitlines() == [str(source / "bucket-0000/target/nested/item-000000")], name
                elif name == "unearth-styled-files":
                    assert set(output_text.splitlines()) == expected_files, name
                elif name == "unearth-overlapping-sizes":
                    listed = [line.split("\t", 1)[1].rstrip("/") for line in output_text.splitlines()]
                    expected = {str(p) for p in source.rglob("*") if p.is_dir()}
                    assert set(listed) == expected, name
                elif name == "unearth-name-top-k-sizes":
                    assert len(output_text.splitlines()) == 5, name
                elif name == "copy-tiny-atomic":
                    copied = {str(p.relative_to(destination)) for p in destination.rglob("*") if p.is_file()}
                    expected = {str(Path(p).relative_to(source)) for p in expected_files}
                    assert copied == expected, name
                    for relative in expected:
                        assert (source / relative).read_bytes() == (destination / relative).read_bytes(), relative
                    for i, target in enumerate(targets[:64]):
                        alias = destination / f"hardlink-{i:04d}"
                        assert alias.samefile(destination / Path(target).relative_to(source)), alias
                        assert not alias.samefile(target), alias
                elif name == "twig-overlapping-roots":
                    assert len(output_text.splitlines()) == len(overlapping), name
                elif name == "unearth-long-coloured-names":
                    assert set(output_text.splitlines()) == {str(p) for p in names.iterdir()}, name
                else:
                    assert output_text.strip(), name
            report["workloads"][name] = {key: round(statistics.median(s[key] for s in samples), 3)
                                         for key in samples[0]}
            if presentation_hashes:
                assert len(presentation_hashes) == 1, (name, "unstable presentation")
                report["workloads"][name]["presentation_sha256"] = presentation_hashes.pop()
        if args.trace_costs:
            from resource_checks import measure_costs
            report["syscalls"] = measure_costs(binaries, env)
        assert not (root / "missing-index.sqlite3").exists(), "live workload created an index"

        indexed_env = {**env, "FSX_INDEX_DB": str(root / "index.sqlite3")}
        with tempfile.TemporaryFile(mode="w+") as daemon_log:
            daemon = subprocess.Popen([str(binaries["fsxd"]), "--threads", "2", str(source), str(wide)],
                                      env=indexed_env, stdout=daemon_log, stderr=daemon_log)
            try:
                def wait_clean(fresh_size: int | None = None) -> None:
                    deadline = time.monotonic() + 30
                    while time.monotonic() < deadline:
                        if daemon.poll() is not None:
                            daemon_log.seek(0)
                            raise RuntimeError(daemon_log.read())
                        try:
                            with sqlite3.connect(f"file:{root / 'index.sqlite3'}?mode=ro", uri=True) as db:
                                ready = db.execute("SELECT COUNT(*) FROM watch_state WHERE status='running' AND dirty=0 AND online=1").fetchone()[0]
                                fresh = fresh_size is None or db.execute(
                                    "SELECT COUNT(*) FROM entries e JOIN strings s ON s.id=e.name_id WHERE s.value='perf-fresh' AND e.size=?",
                                    (fresh_size,)).fetchone()[0] == 1
                                if ready == 2 and fresh:
                                    return
                        except sqlite3.OperationalError:
                            pass
                        time.sleep(0.02)
                    daemon_log.seek(0)
                    raise RuntimeError("private index did not converge: " + daemon_log.read())

                wait_clean()
                indexed_workloads = {
                    "twig-indexed-sizes": ("twig", ["-aS", "--color=never", str(source)]),
                    "twig-indexed-overlapping-roots": ("twig", ["-nSc", "-L", "--color=never", "--hyperlink=never", *map(str, overlapping)]),
                    "unearth-indexed-styled": ("unearth", ["--index", "--file", "--color=always", "*", str(source)]),
                    "unearth-indexed-recent": ("unearth", ["--index", "--recent", "256", "--file", str(source)]),
                    "unearth-indexed-logical-sizes": ("unearth", ["--index", "--dir", "--sizes", "*", str(source)]),
                    "twig-indexed-la-s": ("twig", [*long_size_flags, str(source)]),
                    "twig-indexed-la-s-wide": ("twig", [*long_size_flags, str(wide)]),
                }
                if args.only_twig:
                    indexed_workloads = {name: item for name, item in indexed_workloads.items() if item[0] == "twig"}
                for name, (tool, arguments) in indexed_workloads.items():
                    samples = []
                    presentation_hashes = set()
                    for _ in range(args.repeat):
                        output_path = root / "stdout"
                        samples.append(measure(runner, [str(binaries[tool]), *arguments], output_path,
                                               root / "stderr", input_path, indexed_env))
                        output_text = CONTROLS.sub("", output_path.read_text())
                        if name in ("twig-indexed-la-s", "twig-indexed-la-s-wide"):
                            presentation_hashes.add(validate_long_listing(name, output_path, output_text))
                        elif name == "unearth-indexed-styled":
                            assert set(output_text.splitlines()) == expected_files, name
                        elif name == "unearth-indexed-recent":
                            assert len(output_text.splitlines()) == 256, name
                            assert set(output_text.splitlines()) <= expected_files, name
                        elif name == "twig-indexed-overlapping-roots":
                            assert len(output_text.splitlines()) == len(overlapping), name
                        else:
                            assert output_text.strip(), name
                    report["workloads"][name] = {key: round(statistics.median(s[key] for s in samples), 3)
                                                for key in samples[0]}
                    if presentation_hashes:
                        assert len(presentation_hashes) == 1, (name, "unstable presentation")
                        digest = presentation_hashes.pop()
                        live_name = name.replace("-indexed-", "-live-")
                        assert digest == report["workloads"][live_name]["presentation_sha256"], name
                        report["workloads"][name]["presentation_sha256"] = digest
                # Assert target/ additions and modifications become visible;
                # measurements must never reward stale indexed responses.
                fresh = source / "bucket-0000/target/nested/perf-fresh"
                for size in [123, 456]:
                    fresh.write_bytes(b"x" * size)
                    wait_clean(size)
                    result = subprocess.run([str(binaries["unearth"]), "--index", "--file", "perf-fresh", str(source)],
                                            env=indexed_env, text=True, capture_output=True, check=True)
                    assert str(fresh) in CONTROLS.sub("", result.stdout).splitlines(), "indexed target freshness"
            finally:
                if daemon.poll() is None:
                    daemon.terminate()
                    try:
                        daemon.wait(timeout=15)
                    except subprocess.TimeoutExpired:
                        daemon.kill()
                        daemon.wait()
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
