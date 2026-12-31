"""Source-selection tests do not build, edit or publish repositories."""
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from lineage import check_artifacts, check_pin, check_reuse, record_build
from rollout import update


class Lineage(unittest.TestCase):
    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.repo = Path(td.name)
        self.pin = {"core_url": "https://example.test/core.git", "core": "0" * 40}
        self.source = f"git+{self.pin['core_url']}?rev={self.pin['core']}"
        self.artifact = dict(reason="compiler-artifact", target={"name": "fsx"},
                             package_id=self.source + "#fsx@0.1.0",
                             manifest_path=str(self.repo / "Cargo.toml"), features=[])
        self.path = {**self.artifact, "package_id": self.repo.as_uri().replace("file:", "path+file:") + "#fsx@0.1.0"}

    def test_path_override_cannot_masquerade_as_public_release(self):
        check_artifacts([self.artifact], self.pin, None, False)
        check_artifacts([self.path], self.pin, self.repo, True)
        for records, core in [([], None), ([self.artifact, self.path], None),
                              ([self.path], None), ([self.artifact], self.repo),
                              ([self.path], self.repo / "elsewhere")]:
            with self.subTest(core=core), self.assertRaises(ValueError):
                check_artifacts(records, self.pin, core, False)

    def test_live_build_rejects_even_transitive_sqlite(self):
        sqlite = {**self.artifact, "target": {"name": "libsqlite3_sys"}}
        with self.assertRaises(ValueError):
            check_artifacts([self.path, sqlite], self.pin, self.repo, True)

    def test_manifest_and_lock_must_both_match(self):
        manifest = self.repo / "Cargo.toml"
        manifest.write_text(f'[dependencies]\nfsx={{git="{self.pin["core_url"]}",rev="{self.pin["core"]}"}}\n')
        lock = self.repo / "Cargo.lock"
        lock.write_text(f'[[package]]\nname="fsx"\nsource="{self.source}#{self.pin["core"]}"\n')
        check_pin(self.repo, self.pin)
        before = manifest.read_bytes(), lock.read_bytes()
        current, patch = update(self.repo, self.pin["core_url"], "a" * 40)
        self.assertEqual(current, self.pin["core"])
        self.assertEqual(patch.count("a" * 40), 1)
        self.assertNotIn("Cargo.lock", patch)
        self.assertEqual(update(self.repo, self.pin["core_url"], current)[1], "")
        self.assertEqual((manifest.read_bytes(), lock.read_bytes()), before)
        with self.assertRaises(ValueError):
            update(self.repo, self.pin["core_url"], "a" * 10)
        lock.write_text(lock.read_text().replace("#" + current, "#" + "1" * 40))
        with self.assertRaises(ValueError):
            update(self.repo, self.pin["core_url"], "a" * 40)
        manifest.write_text('[dependencies]\nfsx={path="../other"}\n')
        with self.assertRaises(ValueError):
            check_pin(self.repo, self.pin)

    def test_reuse_requires_matching_binary_and_build_inputs(self):
        expected = {"core": self.pin["core"], "sha256": "a" * 64}
        receipt = self.repo / "verified.json"
        receipt.write_text(json.dumps(expected))
        check_reuse(receipt, expected)
        with self.assertRaises(ValueError):
            check_reuse(receipt, {**expected, "sha256": "b" * 64})

    def test_release_receipt_never_follows_symlinks(self):
        target = self.repo / "unrelated"
        target.write_text("{}")
        path = self.repo / "receipt"
        path.symlink_to(target)
        with self.assertRaises(ValueError):
            check_reuse(path, {})
        record_build(path, self.pin)
        self.assertFalse(path.is_symlink())
        check_reuse(path, self.pin)
        self.assertEqual(target.read_text(), "{}")
