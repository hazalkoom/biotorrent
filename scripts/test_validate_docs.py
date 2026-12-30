"""CLI tests for Markdown discovery in nested checkouts."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("validate-docs.py")
SPEC = importlib.util.spec_from_file_location("validate_docs", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
validate_docs = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(validate_docs)


class ValidateDocsTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name) / "target" / "dist" / ".git" / "checkout"
        self.script = self.root / "scripts" / SCRIPT.name
        self.script.parent.mkdir(parents=True)
        self.script.write_bytes(SCRIPT.read_bytes())
        for required in validate_docs.REQUIRED:
            path = self.root / required
            path.parent.mkdir(parents=True, exist_ok=True)
            path.touch()

    def validate(self) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(self.script)], cwd=self.root, text=True, capture_output=True
        )

    def test_broken_link_is_reported_under_excluded_ancestors(self) -> None:
        (self.root / "README.md").write_text("[Missing](missing.md)", encoding="utf-8")
        result = self.validate()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("Broken local link: README.md -> missing.md", result.stdout)

    def test_valid_link_is_counted_under_excluded_ancestors(self) -> None:
        (self.root / "docs" / "guide.md").write_text("[Home](../README.md)", encoding="utf-8")
        result = self.validate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("1 local links checked", result.stdout)

    def test_excluded_subtrees_inside_checkout_are_ignored(self) -> None:
        for directory in (".git", "target", "docs/dist"):
            path = self.root / directory / "generated.md"
            path.parent.mkdir(parents=True)
            path.write_text("[Missing](missing.md)", encoding="utf-8")
        result = self.validate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("0 local links checked", result.stdout)


if __name__ == "__main__":
    unittest.main()
