from __future__ import annotations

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
