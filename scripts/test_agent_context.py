"""Exercise agent-context.py against a local Git history with no network access."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("agent-context.py")


class AgentContextTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.repo = Path(directory.name)
        # Keep the fixture independent of the developer's signing settings and hooks.
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        self.git("init", "-q", "--initial-branch=topic")
        self.git("config", "user.name", "Context Test")
        self.git("config", "user.email", "context@example.invalid")
        self.git("commit", "--allow-empty", "-m", "base")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")

    def git(self, *args: str) -> str:
        return subprocess.run(
            ["git", *args], cwd=self.repo, env=self.env, check=True, text=True, capture_output=True
        ).stdout.strip()

    def report(self, base: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPT), f"--base={base}"],
            cwd=self.repo, env=self.env, text=True, capture_output=True,
        )

    def test_remote_tracking_base_includes_committed_diff(self) -> None:
        (self.repo / "sample.txt").write_text("added line\n", encoding="utf-8")
        self.git("add", "sample.txt")
        self.git("commit", "-m", "change")
        result = self.report("origin/main")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Base: `origin/main` (available)", result.stdout)
        self.assertIn("A\tsample.txt", result.stdout)
        self.assertIn("## Committed branch diff", result.stdout)
        self.assertIn("+added line", result.stdout)

    def test_missing_base_preserves_report_without_diff(self) -> None:
        result = self.report("origin/missing")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Base: `origin/missing` (not available)", result.stdout)
        self.assertIn("## Working tree", result.stdout)
        self.assertNotIn("## Committed branch diff", result.stdout)

    def test_tree_object_is_unavailable_as_a_commit_base(self) -> None:
        tree = self.git("rev-parse", "HEAD^{tree}")
        result = self.report(tree)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"Base: `{tree}` (not available)", result.stdout)
        self.assertNotIn("## Committed branch diff", result.stdout)

    def test_invalid_refs_are_rejected(self) -> None:
        for base in ("--help", "main..HEAD", "HEAD^{tree}"):
            with self.subTest(base=base):
                result = self.report(base)
                self.assertEqual(result.returncode, 2)
                self.assertIn("invalid git ref", result.stderr)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
