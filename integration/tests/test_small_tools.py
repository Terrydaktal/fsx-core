"""Observable behavior of the sibling directory utilities, using only disposable data."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
BINS = {name: ROOT / repo / "target" / "release" / name for repo, name in
        (("date", "datemap"), ("dirsize", "dirsize"), ("daterepair", "daterepair"), ("inspect", "inspect"))}


@unittest.skipUnless(all(p.is_file() for p in BINS.values()), "build release versions of all four utilities")
class DirectoryTools(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.root = self.base / "input"
        self.child = self.root / "inner"
        self.child.mkdir(parents=True)
        self.file = self.child / "alpha.Txt"
        self.file.write_bytes(b"abc" * 100)
        os.utime(self.file, (1577836800, 1577836800))

    def tool(self, name, *args, out=subprocess.PIPE):
        return subprocess.run([BINS[name], *args], cwd=self.base, stdout=out,
                              stderr=subprocess.PIPE, timeout=8, text=True)

    def test_repair_is_bottom_up_and_idempotent(self):
        original = self.root.stat().st_mtime_ns
        before = self.tool("daterepair", "-n", self.root)
        self.assertEqual(before.returncode, 0, before.stderr)
        self.assertEqual(before.stdout.count("Would update:"), 2)
        self.assertEqual(self.root.stat().st_mtime_ns, original)
        apply = self.tool("daterepair", self.root)
        self.assertEqual(apply.returncode, 0, apply.stderr)
        for directory in (self.child, self.root):
            self.assertEqual(directory.stat().st_mtime_ns, self.file.stat().st_mtime_ns)
        again = self.tool("daterepair", self.root)
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertNotIn("[UPDATED]", again.stdout)

    @unittest.skipIf(os.geteuid() == 0, "requires a nonprivileged reader")
    def test_incomplete_scans_and_dry_run_never_repair_a_parent(self):
        inaccessible = self.root / "inaccessible"
        inaccessible.mkdir(mode=0)
        self.addCleanup(inaccessible.chmod, 0o700)
        mtimes = [p.stat().st_mtime_ns for p in (self.root, self.child)]
        for tool, flags in (("datemap", []), ("dirsize", []), ("inspect", ["--json"]),
                            ("daterepair", ["-n"]), ("daterepair", ["-q"])):
            with self.subTest(tool=tool, flags=flags):
                result = self.tool(tool, *flags, self.root)
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue(result.stderr)
                self.assertNotIn("Would update:", result.stdout)
                self.assertEqual([p.stat().st_mtime_ns for p in (self.root, self.child)], mtimes)

    @unittest.skipUnless(Path("/dev/full").exists(), "needs /dev/full")
    def test_failed_final_flush(self):
        for tool, args in (("inspect", ["--json"]), ("inspect", []), ("datemap", []), ("dirsize", [])):
            with self.subTest(tool=tool, args=args), open("/dev/full", "wb") as full:
                result = self.tool(tool, *args, self.root, out=full)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn("panicked", result.stderr)

    def test_flat_batch_uses_all_and_only_regular_names(self):
        for i in range(5600):
            (self.child / f"{i}.txt").touch()
        (self.root / "link").symlink_to(self.child)
        (self.root / "hard.txt").hardlink_to(self.file)
        inspected = self.tool("inspect", "--json", self.root)
        self.assertEqual(inspected.returncode, 0, inspected.stderr)
        row = json.loads(inspected.stdout)
        self.assertEqual((row["extension"], row["files"], row["total_size"]), (".txt", 5602, 600))
        for workers in ("1", "8"):
            size = self.tool("dirsize", "-t", workers, self.root)
            self.assertEqual(size.returncode, 0, size.stderr)
            self.assertIn("files: 5602\nbytes: 600\n", size.stdout)


if __name__ == "__main__":
    unittest.main()
