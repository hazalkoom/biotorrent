#!/usr/bin/env python3
"""Exercise dev.sh step reporting without building or benchmarking Rust code."""

import os
import shutil
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .fixture_shell import run_bash
else:
    from fixture_shell import run_bash

ROOT = Path(__file__).resolve().parents[1]

# Bash loads these functions before running dev.sh. Log to stderr so the
# benchmark pipeline cannot hide a call or consume the log as input.
STUBS = """
git() { pwd; }
date() { echo 0; }
cargo() {
    echo "cargo $*" >&2
    case "$1 $2" in
        'nextest --version') return "${PROBE:-0}" ;;
        'nextest run') return "${NEXTEST:-0}" ;;
        'test --doc') return "${DOCTEST:-0}" ;;
        'test --workspace') return "${FALLBACK:-0}" ;;
        'bench --bench') return "${BENCH:-0}" ;;
    esac
}
npm() {
    echo "npm $*" >&2
    return "${NPM:-0}"
}
python3() {
    echo "python3 $*" >&2
    case "${2:-}" in
        static) return "${STATIC:-0}" ;;
        bench) return "${CHECK_BENCH:-0}" ;;
    esac
}
"""


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "Requires POSIX Bash")
class DevScriptTests(unittest.TestCase):
    def run_dev(self, command, expected, **statuses):
        with tempfile.TemporaryDirectory() as tmp:
            stubs = Path(tmp) / "stubs.sh"
            stubs.write_text(STUBS, encoding="utf-8")
            result = run_bash(
                [shutil.which("bash"), "scripts/dev.sh", command],
                cwd=ROOT,
                # Restrict PATH so a missing stub cannot invoke the real tool.
                env={"PATH": tmp, "BASH_ENV": str(stubs), **statuses},
                timeout=10,
            )
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        if expected:
            self.assertIn("[FAIL] Failed:", result.stderr)
            self.assertIn(f"exit={expected}", result.stderr)
        else:
            self.assertIn("[PASS] Completed:", result.stdout)
        return result.stderr

    def test_ui_command_reports_success_and_preserves_failure(self):
        log = self.run_dev("ui", 0)
        self.assertIn("npm --prefix tests/ui test", log)
        self.assertNotIn("cargo", log)
        self.run_dev("ui", 23, NPM="23")
        self.run_dev("ui", 127, NPM="127")

    def test_ui_failure_stops_all_before_documentation(self):
        log = self.run_dev("all", 24, NPM="24")
        self.assertIn("cargo test --doc --workspace", log)
        self.assertIn("npm --prefix tests/ui test", log)
        self.assertNotIn("cargo doc", log)

    def test_nextest_failure_stops_test_and_all(self):
        for command in ("test", "all"):
            with self.subTest(command=command):
                log = self.run_dev(command, 17, NEXTEST="17")
                self.assertNotIn("cargo test", log)
                self.assertNotIn("cargo doc", log)

    def test_nextest_success_runs_doctests_and_preserves_their_status(self):
        log = self.run_dev("test", 0)
        self.assertIn("cargo nextest run --workspace", log)
        self.assertIn("cargo test --doc --workspace", log)
        self.run_dev("test", 18, DOCTEST="18")

    def test_missing_nextest_uses_workspace_tests_and_preserves_their_status(self):
        log = self.run_dev("test", 0, PROBE="1")
        self.assertIn("cargo test --workspace", log)
        self.assertNotIn("cargo nextest run", log)
        self.assertNotIn("cargo test --doc", log)
        self.run_dev("test", 19, PROBE="1", FALLBACK="19")

    def test_static_failure_stops_before_benchmarks(self):
        log = self.run_dev("budgets", 20, STATIC="20")
        self.assertNotIn("cargo bench", log)
        self.assertNotIn("check-budgets.py bench", log)

    def test_budgets_requires_both_sides_of_the_pipeline(self):
        log = self.run_dev("budgets", 0)
        self.assertIn("check-budgets.py static", log)
        self.assertIn("cargo bench", log)
        self.assertIn("check-budgets.py bench", log)
        self.run_dev("budgets", 21, BENCH="21")
        self.run_dev("budgets", 22, CHECK_BENCH="22")


if __name__ == "__main__":
    unittest.main()
