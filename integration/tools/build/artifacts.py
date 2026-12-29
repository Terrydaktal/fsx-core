#!/usr/bin/env python3
"""Package and verify symbols and source for the independently built fsx tools."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile


INTEGRATION = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(INTEGRATION))
from verify import DEFAULT_SOURCE_ROOT, build_set, git  # noqa: E402

NAME = re.compile(r"[a-z][a-z0-9-]*\Z")
GIT_SHA = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})\Z")
SHA256 = re.compile(r"[0-9a-f]{64}\Z")
BUILD_ID = re.compile(r"[0-9a-f]{16,128}\Z")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def output(*command, **kwargs):
    return subprocess.check_output(command, text=True, errors="surrogateescape", **kwargs)


def elf_build_id(path):
    ids = re.findall(r"Build ID:\s*([0-9a-f]+)", output("readelf", "-n", str(path), stderr=subprocess.PIPE))
    if len(ids) != 1 or not BUILD_ID.fullmatch(ids[0]):
        raise ValueError(f"missing or ambiguous ELF Build ID: {path}")
    return ids[0]


def safe_name(value, pattern=NAME):
    if not isinstance(value, str) or not pattern.fullmatch(value):
        raise ValueError(f"invalid artifact identity: {value!r}")
    return value


def source_inventory(repo):
    listed = subprocess.check_output([
        "git", "-C", str(repo), "ls-files", "-z", "--cached", "--others", "--exclude-standard",
    ])
    inventory = {}
    for raw in sorted(set(listed.split(b"\0")) - {b""}):
        name = os.fsdecode(raw)
        path = repo / name
        # Do not archive a checkout entry through a replaced ancestor.
        if not path.parent.resolve().is_relative_to(repo):
            raise ValueError(f"source entry escapes checkout: {path}")
        try:
            mode = path.lstat().st_mode
        except FileNotFoundError:
            continue  # tracked deletion in a dirty checkout
        if stat.S_ISREG(mode):
            content = digest(path)
        elif stat.S_ISLNK(mode):
            if not path.resolve().is_relative_to(repo):
                raise ValueError(f"external source symlink: {path}")
            content = os.readlink(path)
        else:
            raise ValueError(f"unsupported source entry: {path}")
        inventory[name] = (mode, content)
    return inventory


def snapshot(repo, destination, name):
    before = source_inventory(repo)
    if "Cargo.toml" not in before:
        raise ValueError(f"missing standalone Cargo source: {repo}")
    with tarfile.open(destination, "w:gz", dereference=False) as archive:
        for entry in before:
            archive.add(repo / entry, arcname=f"{name}/{entry}", recursive=False)
    if source_inventory(repo) != before:
        raise ValueError(f"source changed during snapshot: {repo}")
    return before


def pack(repos, target, artifact_root):
    spec = json.loads((INTEGRATION / "release-set.json").read_text())
    artifact_root.mkdir(parents=True, exist_ok=True)
    artifact = Path(tempfile.mkdtemp(prefix="release-", dir=artifact_root))
    for directory in ("bin", "debug", "source"):
        (artifact / directory).mkdir()

    sources, inventories = {}, {}
    for owner, package in spec["tools"].items():
        safe_name(owner)
        repo = (repos / owner).resolve(strict=True)
        revision = safe_name(package["revision"], GIT_SHA)
        if git(repo, "rev-parse", "HEAD") != revision:
            raise ValueError(f"{repo} is not at the pinned commit")
        archive = artifact / "source" / f"{owner}.tar.gz"
        inventories[owner] = (repo, snapshot(repo, archive, owner))
        sources[owner] = {
            "commit": revision, "dirty": bool(git(repo, "status", "--porcelain=v1")),
            "build_root": str(repo), "sha256": digest(archive),
        }

    core_rev = safe_name(spec["core"], GIT_SHA)
    core_archive = artifact / "source/fsx-core.tar.gz"
    with core_archive.open("xb") as stream:
        subprocess.run(["git", "-C", str(INTEGRATION.parent), "archive", "--format=tar.gz",
                        "--prefix=fsx-core/", core_rev], stdout=stream, check=True)
    sources["fsx-core"] = {"commit": core_rev, "dirty": False, "sha256": digest(core_archive)}

    binaries = build_set(spec, repos, target, reuse=False, live_only=False, profile="release-symbols")
    for owner, (repo, before) in inventories.items():
        if (git(repo, "rev-parse", "HEAD") != sources[owner]["commit"]
                or bool(git(repo, "status", "--porcelain=v1")) != sources[owner]["dirty"]
                or source_inventory(repo) != before):
            raise ValueError(f"{repo} changed while building; no manifest was published")

    records = {}
    for owner, package in spec["tools"].items():
        for key, binary in package["binaries"].items():
            safe_name(binary)
            original = Path(binaries[key])
            info = json.loads(output(str(original), "--build-info"))
            if (info["git_sha"], info["git_dirty"]) != (sources[owner]["commit"], sources[owner]["dirty"]):
                raise ValueError(f"{binary} does not match the captured source identity")
            build_id = elf_build_id(original)
            debug = artifact / "debug" / f"{binary}-{build_id}.debug"
            stripped = artifact / "bin" / binary
            subprocess.run(["objcopy", "--only-keep-debug", original, debug], check=True)
            shutil.copy2(original, stripped)
            subprocess.run(["strip", "--strip-debug", "--strip-unneeded", stripped], check=True)
            subprocess.run(["objcopy", f"--add-gnu-debuglink={debug}", stripped], check=True)
            if elf_build_id(stripped) != build_id or elf_build_id(debug) != build_id:
                raise ValueError(f"ELF Build IDs differ after splitting {binary}")
            records[binary] = {
                "owner": owner, "build_id": build_id, "build_info": info,
                "sha256": digest(stripped), "debug_sha256": digest(debug),
            }

    # The directory is private and unique; write the authoritative manifest last.
    document = {"schema": 2, "profile": "release-symbols", "sources": sources, "binaries": records}
    (artifact / "manifest.json").write_text(json.dumps(document, indent=2, sort_keys=True) + "\n")
    print(f"release artifacts: {artifact}")
    return artifact


def manifest(directory):
    doc = json.loads((directory / "manifest.json").read_text())
    if doc["schema"] != 2 or not doc["binaries"] or "fsx-core" not in doc["sources"]:
        raise ValueError("missing or unsupported fsx release manifest")
    for owner, source in doc["sources"].items():
        safe_name(owner)
        safe_name(source["commit"], GIT_SHA)
        safe_name(source["sha256"], SHA256)
    for name, row in doc["binaries"].items():
        safe_name(name)
        safe_name(row["build_id"], BUILD_ID)
        safe_name(row["sha256"], SHA256)
        safe_name(row["debug_sha256"], SHA256)
        source = doc["sources"][row["owner"]]
        if (row["build_info"]["git_sha"], row["build_info"]["git_dirty"]) != (source["commit"], source["dirty"]):
            raise ValueError(f"source revision does not match {name}")
    return doc


def asset(directory, relative, expected_digest):
    path = directory / relative
    if not path.is_file() or not path.resolve().is_relative_to(directory) or digest(path) != expected_digest:
        raise ValueError(f"missing or invalid artifact asset: {relative}")
    return path


def first_line_address(debug):
    with subprocess.Popen(["readelf", "--debug-dump=decodedline", debug],
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
                          errors="surrogateescape") as reader:
        assert reader.stdout is not None
        for line in reader.stdout:
            found = re.search(r"\b0x[0-9a-f]+\b", line)
            if found:
                reader.terminate()
                return found[0]
    raise ValueError(f"no DWARF line address in {debug}")


def verify_symbols(directory):
    doc = manifest(directory)
    with tempfile.TemporaryDirectory(prefix="fsx-symbols-") as temporary:
        for binary, row in doc["binaries"].items():
            build_id = row["build_id"]
            source = asset(directory, f"bin/{binary}", row["sha256"])
            debug = asset(directory, f"debug/{binary}-{build_id}.debug", row["debug_sha256"])
            if elf_build_id(source) != build_id or elf_build_id(debug) != build_id:
                raise ValueError(f"symbol Build ID mismatch: {binary}")
            link = output("readelf", "--string-dump=.gnu_debuglink", str(source))
            if not re.search(r"\]\s+" + re.escape(debug.name) + r"\s*$", link, re.MULTILINE):
                raise ValueError(f"debuglink mismatch: {binary}")
            isolated = Path(temporary) / binary
            isolated.mkdir()
            shutil.copy2(source, isolated / binary)
            shutil.copy2(debug, isolated / debug.name)
            address = first_line_address(isolated / debug.name)
            line = output("addr2line", "-e", str(isolated / binary), "-fip", address,
                          cwd=isolated, env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"})
            if "??:?" in line or "??:0" in line or not re.search(r":\d+", line):
                raise ValueError(f"clean-machine symbolization failed: {binary}: {line}")
            print(f"{binary}: {build_id} symbolized")


def retrieve(directory, destination, binary=None):
    doc = manifest(directory)
    if binary is None:
        names = set(doc["sources"])
    else:
        names = {doc["binaries"][safe_name(binary)]["owner"], "fsx-core"}
    archives = [(name, asset(directory, f"source/{name}.tar.gz", doc["sources"][name]["sha256"]))
                for name in sorted(names)]
    destination.mkdir(mode=0o700, parents=True, exist_ok=False)
    for name, path in archives:
        with tarfile.open(path, "r:gz") as archive:
            for member in archive.getmembers():
                member_path = PurePosixPath(member.name)
                if not member_path.parts or member_path.parts[0] != name or ".." in member_path.parts:
                    raise ValueError(f"archive member outside the {name} source root")
                if member.issym() or member.islnk():
                    target = posixpath.normpath(posixpath.join(
                        str(member_path.parent) if member.issym() else "", member.linkname,
                    ))
                    if not PurePosixPath(target).is_relative_to(name):
                        raise ValueError(f"archive link outside the {name} source root")
                tarfile.data_filter(member, str(destination))
            archive.extractall(destination, filter="data")
        if not (destination / name / "Cargo.toml").is_file():
            raise ValueError(f"retrieved source is missing {name}/Cargo.toml")
        print(f"{name}: retrieved {doc['sources'][name]['commit']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    build = sub.add_parser("pack", help="build and collect independent symbolized releases")
    build.add_argument("--source-root", type=Path, default=DEFAULT_SOURCE_ROOT)
    build.add_argument("--target-dir", type=Path, default=INTEGRATION / "target")
    build.add_argument("--artifact-root", type=Path,
                       default=Path(os.environ.get("FSX_ARTIFACT_ROOT", INTEGRATION / "target/fsx-artifacts")))
    for key in ("verify-symbols", "retrieve-source", "verify-source"):
        command = sub.add_parser(key)
        command.add_argument("artifact", type=Path)
        if key == "retrieve-source":
            command.add_argument("destination", type=Path)
            command.add_argument("binary", nargs="?")
    args = parser.parse_args()
    if args.command == "pack":
        pack(args.source_root.resolve(), args.target_dir.resolve(), args.artifact_root.resolve())
    elif args.command == "verify-symbols":
        verify_symbols(args.artifact.resolve(strict=True))
    elif args.command == "retrieve-source":
        retrieve(args.artifact.resolve(strict=True), args.destination, args.binary)
    else:
        with tempfile.TemporaryDirectory(prefix="fsx-source-check-") as temporary:
            retrieve(args.artifact.resolve(strict=True), Path(temporary) / "source")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, subprocess.SubprocessError, tarfile.TarError) as error:
        raise SystemExit(f"artifact verification failed: {error}") from error
