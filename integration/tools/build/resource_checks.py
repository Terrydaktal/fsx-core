"""Linux syscall budgets for cheap operations. Run outside timed samples."""
from pathlib import Path
import re
import subprocess
import tempfile


def measure_costs(binaries, env):
    with tempfile.TemporaryDirectory(prefix="fsx-costs-") as directory:
        root = Path(directory)
        database = root / "absent.sqlite"
        traced_env = {**env, "FSX_INDEX_DB": str(database)}
        for variable in ("TWIG_SCAN_THREADS", "RAYON_NUM_THREADS", "COPY_RS_THREADS"):
            traced_env.pop(variable, None)

        def trace(name, *args):
            log = root / (name + ".trace")
            command = ["strace", "-qqf", "-s", "1024", "-o", str(log),
                       "-e", "trace=openat,clone,clone3,statx,newfstatat,utimensat",
                       str(binaries[name]), *args]
            result = subprocess.run(command, cwd=root, env=traced_env, text=True,
                                    capture_output=True, input="y\n", timeout=20, check=True)
            return result.stdout, log.read_text().splitlines()

        def workers(lines):
            return sum(bool(re.search(r"\bclone3?\(", row)) and " = -1 " not in row for row in lines)

        operands = ["links", "links/a", "links/b", "src", "src/one", "src/one/lower", "src/two"]
        for path in operands:
            (root / path).mkdir()
        payload = root / "links/a/first"
        payload.write_bytes(b"payload")
        (root / "links/b/second").hardlink_to(payload)
        for relative in ("src/one/lower/other", "src/two/file"):
            (root / relative).write_bytes(b"payload")

        output, calls = trace("twig", "-nSc", "-L", "--color=never", "--hyperlink=never", *operands)
        totals = {fields[-1]: tuple(map(int, fields[1:3])) for fields in map(str.split, output.splitlines())}
        assert totals == {"links": (3, 2), "a": (1, 1), "b": (1, 1), "src": (4, 2),
                          "one": (2, 1), "lower": (1, 1), "two": (1, 1)}, totals
        probes = sum("openat(" in row and f'"{database}"' in row for row in calls)
        assert probes <= 1 and not database.exists(), probes
        twig_workers = workers(calls)
        assert twig_workers == 0, twig_workers

        dest = root / "dest"
        dest.mkdir()
        for i in range(80):
            (dest / f"irrelevant-{i}").touch()
        output, calls = trace("copy-rs", "--preview", "src/two/file", "dest")
        assert re.search(r"Files *\| *1 *\| *80 *\|", output), output
        assert not (dest / "file").exists()
        sibling_stats = sum("irrelevant-" in row and ("statx(" in row or "newfstatat(" in row)
                            for row in calls)
        # Requires local d_type support, as provided by the Linux CI fixture.
        assert sibling_stats == 0, sibling_stats

        output, calls = trace("copy-rs", "src", "fresh")
        for name in ("one/lower/other", "two/file"):
            assert (root / "fresh" / name).read_bytes() == b"payload", output
        copy_workers = workers(calls)
        assert copy_workers <= 3, copy_workers
        return {"twig_db_open_attempts": probes, "twig_threads": twig_workers,
                "copy_sibling_stats": sibling_stats, "copy_threads": copy_workers}
