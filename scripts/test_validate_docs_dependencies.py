"""Keep installed package documentation outside the project link checks."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("validate-docs.py")
SPEC = importlib.util.spec_from_file_location("validate_docs", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
validate_docs = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(validate_docs)


class DependencyDocsTests(unittest.TestCase):
    def test_package_markdown_is_skipped_before_reading(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            md = root / "tests/ui/node_modules/@scope/package/README.md"
            md.parent.mkdir(parents=True)
            md.write_bytes(b"\xff")  # Would fail UTF-8 decoding if opened.
            failures: list[str] = []
            self.assertEqual(validate_docs.validate_markdown_file(md, root, failures), 0)
            self.assertEqual(failures, [])

    def test_project_docs_are_checked_even_under_a_node_modules_ancestor(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "node_modules/checkout"
            md = root / "tests/ui/THIRD_PARTY_NOTICES.md"
            md.parent.mkdir(parents=True)
            (md.parent / "package.json").touch()
            md.write_text("[Manifest](package.json) [Missing](missing.md)", encoding="utf-8")
            failures: list[str] = []
            self.assertEqual(validate_docs.validate_markdown_file(md, root, failures), 2)
            self.assertEqual(len(failures), 1)
            self.assertIn("Broken local link:", failures[0])
            self.assertIn("missing.md", failures[0])

    def test_upstream_vendor_markdown_is_skipped_before_reading(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            md = root / "vendor/librqbit/README.md"
            md.parent.mkdir(parents=True)
            md.write_bytes(b"\xff")
            failures: list[str] = []
            self.assertEqual(validate_docs.validate_markdown_file(md, root, failures), 0)
            self.assertEqual(failures, [])

    def test_local_patch_notes_keep_their_link_checks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            md = root / "vendor/librqbit/BIOTORRENT_PATCH.md"
            md.parent.mkdir(parents=True)
            (md.parent / "LICENSE").touch()
            md.write_text("[License](LICENSE) [Missing](missing.md)", encoding="utf-8")
            failures: list[str] = []
            self.assertEqual(validate_docs.validate_markdown_file(md, root, failures), 2)
            self.assertEqual(len(failures), 1)
            self.assertIn("BIOTORRENT_PATCH.md -> missing.md", failures[0])


if __name__ == "__main__":
    unittest.main()
