"""Audit consumer pins or print a proposed update to a published fsx-core main.

Read only: no files, Git refs, repositories or release records are updated.
"""
import argparse
import difflib
import json
from pathlib import Path
import re
import subprocess
import tomllib

from lineage import check_pin
from verify import DEFAULT_SOURCE_ROOT, HERE, git


def update(repo, url, revision=None):
    """Check both pins before proposing an unambiguous manifest update."""
    manifest = repo / "Cargo.toml"
    before = manifest.read_text()
    pin = tomllib.loads(before)["dependencies"]["fsx"]
    current = pin.get("rev", "") if isinstance(pin, dict) else ""
    if not re.fullmatch(r"[0-9a-f]{40}", current):
        raise ValueError(f"{repo}: expected a full fsx Git revision")
    check_pin(repo, {"core": current, "core_url": url})
    if revision is None or revision == current:
        return current, ""
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("use the full published main revision")
    # The new core may change its dependency graph (for example, removing
    # jwalk). Cargo, not a string replacement, must refresh each lockfile.
    if before.count(current) != 1:
        raise ValueError(f"{manifest}: ambiguous previous pin, review manually")
    label = f"{repo.name}/{manifest.name}"
    return current, "".join(difflib.unified_diff(
        before.splitlines(True), before.replace(current, revision).splitlines(True),
        fromfile="a/" + label, tofile="b/" + label,
    ))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-root", default=DEFAULT_SOURCE_ROOT, type=Path)
    parser.add_argument("--published", help="verify this full SHA against the public main branch and print a diff")
    args = parser.parse_args()
    spec = json.loads((HERE / "release-set.json").read_text())
    url = spec["core_url"]
    if args.published is not None:
        if not re.fullmatch(r"[0-9a-f]{40}", args.published):
            parser.error("use the full published main revision")
        result = git(HERE.parent, "ls-remote", "--exit-code", "--refs", url, "refs/heads/main")
        if result != args.published + "\trefs/heads/main":
            parser.error("revision does not match the published fsx-core main")
    # Each app's release commit becomes known only after it adopts the
    # new core. Never derive those commits from the dirty candidate checkout.
    names = (*spec["tools"], "friz", "g", "symlinks", "trash")
    results = {name: update(args.source_root / name, url, args.published) for name in names}
    for name, (revision, patch) in results.items():
        if args.published is None:
            print(f"{name}: {revision}")
        else:
            print(patch, end="")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"rollout: {error}") from None
