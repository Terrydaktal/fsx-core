"""Daemon/live parity after structural and allocation changes in a private tree."""
from __future__ import annotations

import os
import sqlite3
import subprocess
import tempfile
import time
import unittest
from contextlib import closing
from pathlib import Path

try:
    from .harness import Fixture, REPO_ROOT, run_tool
except ImportError:
    from harness import Fixture, REPO_ROOT, run_tool


class IndexedStatsContractTests(unittest.TestCase):

    def test_indexed_and_live_listing_and_styles_agree_after_updates(self):
        binary = Path(os.environ.get("FSX_FSXD_BIN", REPO_ROOT / "target/debug/fsxd"))
        if not binary.is_file():
            self.skipTest("build fsxd to exercise indexed listing parity")
        fixture = Fixture()
        try:
            fixture.populate()
            # Full-path order can interleave a child's direct row and its
            # descendants with sibling names. Include encoded names and links
            # spanning children so a streaming reducer cannot merge buckets.
            for child in ("branch", "branch!", "branch-", "percent%é"):
                nested = fixture.src / child / "z"
                nested.mkdir(parents=True)
                (nested / "payload").write_bytes(child.encode() * 3000)
                (nested / "shared").hardlink_to(fixture.src / "a.txt")
            with tempfile.TemporaryDirectory(prefix="fsx-index-parity-") as directory:
                cache = Path(directory)
                database = cache / "index.sqlite"
                env = {**os.environ, "XDG_CACHE_HOME": str(cache), "FSX_INDEX_DB": str(database)}
                with tempfile.TemporaryFile(mode="w+") as log:
                    daemon = subprocess.Popen([str(binary), "--threads", "2", str(fixture.src)],
                                              env=env, stdout=log, stderr=log)
                    try:
                        def wait_clean(expected_size=None):
                            deadline = time.monotonic() + 20
                            while time.monotonic() < deadline:
                                if daemon.poll() is not None:
                                    log.seek(0)
                                    self.fail(log.read())
                                if database.exists():
                                    try:
                                        with closing(sqlite3.connect(f"file:{database}?mode=ro", uri=True)) as db:
                                            ready = db.execute("SELECT COUNT(*) FROM watch_state WHERE status='running' AND dirty=0 AND online=1").fetchone()[0]
                                            updated = expected_size is None or db.execute(
                                                "SELECT COUNT(*) FROM entries e JOIN strings s ON s.id=e.name_id WHERE s.value='perf-fresh' AND e.size=?",
                                                (expected_size,)).fetchone()[0] == 1
                                            if ready and updated:
                                                return
                                    except sqlite3.OperationalError:
                                        pass
                                time.sleep(0.02)
                            log.seek(0)
                            self.fail("index did not converge: " + log.read())

                        for update in (False, True):
                            if update:
                                nested = fixture.src / "target" / "nested"
                                nested.mkdir(parents=True)
                                (nested / "perf-fresh").write_bytes(b"fresh" * 100_000)
                            wait_clean(500_000 if update else None)
                            live_env = {**env, "FSX_INDEX_DB": str(cache / "absent.sqlite")}
                            for depth in (1, 2, 3):
                                for extra in ([], ["--no-dedupe-hardlinks"]):
                                    tree_args = ["-aSc", "-L", str(depth), "--color=never",
                                                 "--hyperlink=never", *extra, fixture.src]
                                    tree_index = run_tool("tree", tree_args, env=env)
                                    tree_live = run_tool("tree", tree_args, env=live_env)
                                    self.assertEqual(tree_index.returncode, 0, tree_index.plain)
                                    self.assertEqual(tree_live.returncode, 0, tree_live.plain)
                                    self.assertEqual(tree_index.stdout, tree_live.stdout)
                            args = ["-aS", "-c", "-L", "--sort", "name", "--color=never", "--hyperlink=never", fixture.src]
                            indexed = run_tool("twig", args, env=env)
                            live = run_tool("twig", args, env={**env, "FSX_INDEX_DB": str(cache / "absent.sqlite")})
                            self.assertEqual(indexed.returncode, 0, indexed.plain)
                            self.assertEqual(live.returncode, 0, live.plain)
                            self.assertEqual(indexed.stdout, live.stdout)
                            for extra in ([], ["--no-dedupe-hardlinks"]):
                                full_args = ["-F", "--almost-all", "-laS", "--color=always",
                                             "--hyperlink=always", *extra, fixture.src]
                                full_indexed = run_tool("twig", full_args, env=env)
                                full_live = run_tool("twig", full_args, env={**env, "FSX_INDEX_DB": str(cache / "absent.sqlite")})
                                self.assertEqual(full_indexed.returncode, 0, full_indexed.plain)
                                self.assertEqual(full_live.returncode, 0, full_live.plain)
                                self.assertEqual(full_indexed.stdout, full_live.stdout)
                            requested = [fixture.src, fixture.src / "sub", fixture.src / "empty", fixture.src]
                            if update:
                                requested.append(fixture.src / "target/nested")
                            for extra in ([], ["--no-dedupe-hardlinks"]):
                                multi_args = ["-nSc", "-L", "--sort", "name", "--color=never", "--hyperlink=never", *extra, *requested]
                                indexed_multi = run_tool("twig", multi_args, env=env)
                                live_multi = run_tool("twig", multi_args, env={**env, "FSX_INDEX_DB": str(cache / "absent.sqlite")})
                                self.assertEqual(indexed_multi.returncode, 0, indexed_multi.plain)
                                self.assertEqual(live_multi.returncode, 0, live_multi.plain)
                                self.assertEqual(indexed_multi.stdout, live_multi.stdout)
                            for styles in (["--color=always"], ["--color=always", "--classify", "--hyperlink"]):
                                streamed = run_tool("unearth", ["--index", *styles, "a", fixture.src], env=env)
                                buffered = run_tool("unearth", ["--index", "--sort", "name", "asc", *styles, "a", fixture.src], env=env)
                                self.assertEqual(streamed.returncode, 0, streamed.plain)
                                self.assertEqual(buffered.returncode, 0, buffered.plain)
                                self.assertEqual(sorted(streamed.stdout.splitlines()), sorted(buffered.stdout.splitlines()))
                    finally:
                        if daemon.poll() is None:
                            daemon.terminate()
                            try:
                                daemon.wait(timeout=15)
                            except subprocess.TimeoutExpired:
                                daemon.kill()
                                daemon.wait()
        finally:
            fixture.close()
