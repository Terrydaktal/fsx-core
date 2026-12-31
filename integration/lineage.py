"""Prove which core a standalone Cargo invocation actually selected."""
import json
from pathlib import Path
import subprocess
import tempfile
import tomllib


def check_pin(repo, release):
    pin = tomllib.loads((repo / "Cargo.toml").read_text())["dependencies"]["fsx"]
    revision = release["core"]
    url = release["core_url"]
    expected = f"git+{url}?rev={revision}#{revision}"
    lock = tomllib.loads((repo / "Cargo.lock").read_text())
    sources = [row.get("source") for row in lock["package"] if row["name"] == "fsx"]
    if pin.get("git") != url or pin.get("rev") != revision or sources != [expected]:
        raise ValueError(f"{repo}: Cargo.toml and Cargo.lock must both pin {expected}")


def check_artifacts(messages, release, candidate, live_only):
    records = [m for m in messages if m["reason"] == "compiler-artifact"]
    names = {m["target"]["name"] for m in records}
    if live_only and names & {"libsqlite3_sys", "rusqlite", "fsxd", "unearthd"}:
        raise ValueError("SQLite or a daemon was built for the live-only set")
    core = [m for m in records if m["target"]["name"] == "fsx"]
    if len(core) != 1:
        raise ValueError(f"expected one compiled fsx library; got {len(core)}")
    record = core[0]
    source = record["package_id"].split("#", 1)[0]
    if candidate is None:
        expected = f"git+{release['core_url']}?rev={release['core']}"
    else:
        expected = "path+" + candidate.resolve().as_uri()
        if Path(record["manifest_path"]).resolve() != candidate.resolve() / "Cargo.toml":
            raise ValueError("Cargo used the wrong sibling core")
    if source != expected:
        raise ValueError(f"Cargo used {source}, expected {expected}")
    if live_only and "index" in record["features"]:
        raise ValueError("fsx index feature enabled for a live-only build")
    return source


def build(repo, release, candidate, command, live_only):
    # Cargo discovers config from cwd, *not* from --manifest-path. Isolate
    # the public build from ../.cargo/config.toml and opt into a candidate
    # explicitly. Also verify the actual compiler output (including fresh
    # artifacts), since user-wide config can still override Cargo sources.
    config = [] if candidate is None else ["--config", "paths=" + json.dumps([str(candidate)])]
    args = ["cargo", *config, "build", "--locked", "--manifest-path", str(repo / "Cargo.toml"),
            "--message-format=json-render-diagnostics", *command]
    with tempfile.TemporaryDirectory(prefix="fsx-cargo-") as cwd:
        output = subprocess.check_output(args, cwd=cwd, text=True)
    records = [json.loads(line) for line in output.splitlines()]
    source = check_artifacts(records, release, candidate, live_only)
    print(f"  compiled core: {source}", flush=True)
    return {Path(m["executable"]).resolve() for m in records
            if m["reason"] == "compiler-artifact" and m.get("executable")}


def record_build(path, identity):
    """Publish only complete receipts, without following a pre-existing symlink."""
    with tempfile.TemporaryDirectory(dir=path.parent) as directory:
        temporary = Path(directory) / "receipt"
        temporary.write_text(json.dumps(identity, sort_keys=True) + "\n")
        temporary.replace(path)


def check_reuse(path, expected):
    if path.is_symlink() or not path.is_file() or json.loads(path.read_text()) != expected:
        raise ValueError(f"unverified or changed binary: rebuild without --reuse ({path})")
