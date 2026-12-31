"""Check that source retrieval respects each binary's recorded checkout."""

import io
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools/build"))
import artifacts  # noqa: E402


class ArtifactSourceTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="fsx-artifact-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.bundle = self.root / "release"
        self.destination = self.root / "retrieved"
        (self.bundle / "source").mkdir(parents=True)
        self.document = {"schema": 2, "binaries": {}, "sources": {}}
        for index, owner in enumerate(("copy", "unearth", "fsx-core"), start=1):
            self.archive(owner)
            self.document["sources"][owner] = {
                "commit": str(index) * 40, "dirty": False,
                "sha256": artifacts.digest(self.archive_path(owner)),
            }
        for executable, owner in (("copy-rs", "copy"), ("fsxd", "unearth")):
            self.document["binaries"][executable] = {
                "owner": owner, "build_id": "4" * 40, "sha256": "5" * 64, "debug_sha256": "6" * 64,
                "build_info": {"git_sha": self.document["sources"][owner]["commit"], "git_dirty": False},
            }

    def archive_path(self, owner):
        return self.bundle / "source" / f"{owner}.tar.gz"

    def archive(self, owner, path="Cargo.toml", link=None):
        member = tarfile.TarInfo(f"{owner}/{path}")
        data = owner.encode()
        if link is None:
            member.size = len(data)
        else:
            member.type = tarfile.SYMTYPE
            member.linkname = link
        with tarfile.open(self.archive_path(owner), "w:gz") as archive:
            archive.addfile(member, io.BytesIO(data) if link is None else None)

    def retrieve_fsxd(self):
        (self.bundle / "manifest.json").write_text(json.dumps(self.document))
        artifacts.retrieve(self.bundle, self.destination, "fsxd")

    def test_fsxd_retrieves_unearth_and_core_only(self):
        self.retrieve_fsxd()
        self.assertEqual({entry.name for entry in self.destination.iterdir()}, {"unearth", "fsx-core"})
        self.assertEqual((self.destination / "unearth/Cargo.toml").read_text(), "unearth")

    def test_failed_preflight_creates_no_artifact_directory(self):
        artifacts_dir = self.root / "unpublished"
        with patch.object(artifacts, "validate_inputs", side_effect=ValueError("dirty release")):
            with self.assertRaisesRegex(ValueError, "dirty release"):
                artifacts.pack(self.root, self.root / "target", artifacts_dir)
        self.assertFalse(artifacts_dir.exists())

    def test_rejects_a_binary_paired_with_the_wrong_owner(self):
        self.document["binaries"]["fsxd"]["owner"] = "copy"
        with self.assertRaisesRegex(ValueError, "source revision does not match fsxd"):
            self.retrieve_fsxd()
        self.assertFalse(self.destination.exists())

    def test_rejects_a_substituted_source_archive_before_extraction(self):
        self.archive_path("unearth").write_bytes(self.archive_path("copy").read_bytes())
        with self.assertRaisesRegex(ValueError, "invalid artifact asset: source/unearth"):
            self.retrieve_fsxd()
        self.assertFalse(self.destination.exists())

    def test_rejects_members_and_links_into_sibling_sources(self):
        for path, link in (("../copy/Cargo.toml", None), ("link", "../fsx-core/Cargo.toml")):
            with self.subTest(path=path, link=link):
                self.destination = self.root / path.replace("/", "-")
                self.archive("unearth", path, link)
                self.document["sources"]["unearth"]["sha256"] = artifacts.digest(self.archive_path("unearth"))
                with self.assertRaisesRegex(ValueError, "outside the unearth source root"):
                    self.retrieve_fsxd()
                self.assertFalse((self.destination / "copy").exists())
                self.assertFalse((self.destination / "unearth").exists())
