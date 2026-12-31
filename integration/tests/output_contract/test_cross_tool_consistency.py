from __future__ import annotations

import os
import unittest

try:
    from .harness import Fixture, osc8_links, run_tool, strip_terminal_controls
except ImportError:  # unittest discover -s tests/output_contract
    from harness import Fixture, osc8_links, run_tool, strip_terminal_controls  # type: ignore


class CrossToolOutputContractTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fixture = Fixture()
        self.fixture.populate()

    def tearDown(self) -> None:
        self.fixture.close()

    def test_git_parent_priorities_and_rename_sources_match(self) -> None:
        # A deterministic porcelain producer avoids editing any real Git index.
        root = self.fixture.mkdir("git-root")
        self.fixture.mkdir("git-root/.git")
        for name in ("conflict/a", "mixed/a", "mixed/b", "src/keep", "dst/new"):
            self.fixture.write(f"git-root/{name}")
        provider = self.fixture.write("provider/git", (
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "if 'rev-parse' in sys.argv: print(os.environ['FIXTURE_REPOSITORY'])\n"
            "elif 'status' in sys.argv:\n"
            "    sys.stdout.buffer.write(b'AA conflict/a\\0AM mixed/a\\0MD mixed/b\\0R  dst/new\\0src/old\\0')\n"
            "else: sys.exit(1)\n"
        ), executable=True)
        env = {"PATH": f"{provider.parent}{os.pathsep}{os.environ['PATH']}",
               "FIXTURE_REPOSITORY": str(root)}
        for tool in ("tree", "twig"):
            with self.subTest(tool=tool):
                result = run_tool(tool, ["--git", "--color=never", "--hyperlink=never", root], env=env)
                self.assertEqual(result.returncode, 0, result.plain)
                for name, status in (("conflict", "UU"), ("mixed", "MD"), ("src", "R-"), ("dst", "R-")):
                    row = next(line for line in result.plain.splitlines() if line.rstrip("/").endswith(name))
                    self.assertEqual(row.split()[0], status, result.plain)

    @unittest.skipIf(os.geteuid() == 0, "requires an unprivileged directory reader")
    def test_partial_totals_are_not_reported_as_complete(self) -> None:
        root = self.fixture.mkdir("probe")
        src = self.fixture.write("elsewhere/source", "copy")
        good = self.fixture.write("probe/partdir/good/file", "x" * 13)
        restricted = self.fixture.write("probe/partdir/blocked/file", "y" * 56).parent
        commands = [
            ("unearth", ["--live", "--sizes", "-R", "partdir", root]),
            ("copy", ["--preview", src, root]),
            ("tree", ["-aS", root]),
            ("twig", ["-aS", root]),
        ]
        restricted.chmod(0)
        try:
            if os.access(restricted, os.R_OK):
                self.skipTest("filesystem allows reads through mode 000")
            for tool, args in commands:
                with self.subTest(tool=tool, readable=False):
                    result = run_tool(tool, args)
                    self.assertNotEqual(result.returncode, 0, result.plain)
                    self.assertRegex(result.plain.lower(), r"incomplete|unreadable|permission denied")
                    self.assertFalse((root / src.name).exists())
                    self.assertEqual(good.read_bytes(), b"x" * 13)
        finally:
            restricted.chmod(0o755)
        for tool, args in commands:
            with self.subTest(tool=tool, readable=True):
                result = run_tool(tool, args)
                self.assertEqual(result.returncode, 0, result.plain)
                if tool == "unearth":
                    self.assertRegex(result.plain, r"69(?:\.0+)?\s*B")
                if tool == "copy":
                    self.assertRegex(result.plain, r"Files *\| *1 *\| *2 *\|")
                self.assertFalse((root / src.name).exists())

    def test_size_colours_use_raw_bytes_and_preserve_column_layout(self) -> None:
        root = self.fixture.mkdir("sizes")
        self.fixture.write("sizes/empty", "")
        # Sparse: the logical size is 1 GiB, but no data blocks are allocated.
        with (root / "sparse").open("wb") as stream:
            stream.truncate(1 << 30)
        green = "\x1b[38;2;74;154;84m"
        yellow = "\x1b[38;2;255;225;72m"
        for name, args, expected in [
            ("tree", ["-S", root], [green]),
            ("twig", ["-s", "-S", root], [yellow, green]),
            ("unearth", ["--live", "--sizes", "sparse", root], [yellow]),
            ("unearth", ["--live", "-l", "sparse", root], [yellow]),
        ]:
            with self.subTest(name=name, args=args):
                styled = run_tool(name, ["--color=always", *args])
                plain = run_tool(name, ["--color=never", *args])
                self.assertEqual(styled.returncode, 0, styled.plain)
                self.assertEqual(plain.returncode, 0, plain.plain)
                self.assertEqual(strip_terminal_controls(styled.stdout), plain.stdout)
                row = next(line for line in styled.stdout.splitlines() if "sparse" in line)
                for colour in expected:
                    self.assertIn(colour, row)
                self.assertIn("\x1b[0m", row.split("sparse")[0])

    def test_tree_and_twig_agree_on_file_type_classifiers(self) -> None:
        tree = run_tool(
            "tree",
            ["-a", "-F", "--color", "never", "--hyperlink", "never", self.fixture.src],
        )
        twig = run_tool(
            "twig",
            ["-a", "-L", "-F", "--color", "never", "--hyperlink=never", self.fixture.src],
        )
        self.assertEqual(tree.returncode, 0, tree.plain)
        self.assertEqual(twig.returncode, 0, twig.plain)
        tree_plain = strip_terminal_controls(tree.combined)
        twig_plain = strip_terminal_controls(twig.combined)
        for name, suffix in (("empty", "/"), ("run.sh", "*"), ("link", "@"), ("dir-link", "@")):
            self.assertIn(name + suffix, tree_plain)
            self.assertIn(name + suffix, twig_plain)

    def test_tree_twig_and_unearth_use_file_hyperlinks(self) -> None:
        tree = run_tool(
            "tree",
            ["--hyperlink", "always", "--color", "never", self.fixture.src],
        )
        twig = run_tool(
            "twig",
            ["-L", "--hyperlink=always", "--color", "never", self.fixture.src],
        )
        unearth = run_tool(
            "unearth",
            ["--hyperlink", "--color=never", "a.txt", self.fixture.src],
        )
        for result in (tree, twig, unearth):
            self.assertEqual(result.returncode, 0, strip_terminal_controls(result.combined))
            links = osc8_links(result.combined)
            self.assertTrue(links, repr(result.combined))
            self.assertTrue(any(uri.startswith("file://") for uri, _label in links))



if __name__ == "__main__":
    unittest.main()
