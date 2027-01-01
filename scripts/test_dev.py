#!/usr/bin/env python3
"""Exercise dev.sh step reporting without building or benchmarking Rust code."""

import os
import shutil
import subprocess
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
        'test --manifest-path') return "${ENGINE:-0}" ;;
        'bench --bench') return "${BENCH:-0}" ;;
    esac
}
rustfmt() {
    echo "rustfmt $*" >&2
    return "${ENGINE_FMT:-0}"
}
npm() {
    echo "npm $*" >&2
    return "${NPM:-0}"
}
python3() {
    echo "python3 $*" >&2
    if [[ "$1" == scripts/test_librqbit_patch.py ]]; then
        return "${PATCH:-0}"
    fi
    case "${2:-}" in
        ui) return "${UI:-0}" ;;
        static) return "${STATIC:-0}" ;;
        bench) return "${CHECK_BENCH:-0}" ;;
    esac
}
"""


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "Requires POSIX Bash")
class DevScriptTests(unittest.TestCase):
    def test_ci_runs_desktop_gates_for_all_pushes_and_pull_requests(self):
        workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        for event in ("push", "pull_request"):
            # A branches filter would silently exclude tags from the push gate.
            self.assertRegex(workflow, rf"(?m)^  {event}:\n(?!    )")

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
        self.assertIn("check-budgets.py ui", log)
        self.assertIn("npm --prefix tests/ui test", log)
        self.assertNotIn("cargo", log)
        self.run_dev("ui", 23, NPM="23")
        self.run_dev("ui", 127, NPM="127")

    def test_missing_ui_suite_stops_before_npm(self):
        for command in ("ui", "all"):
            with self.subTest(command=command):
                log = self.run_dev(command, 26, UI="26")
                self.assertNotIn("npm", log)
                self.assertNotIn("cargo bench", log)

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

    def test_engine_check_uses_preserved_lock_and_application_features(self):
        log = self.run_dev("engine", 0)
        self.assertIn("python3 scripts/test_librqbit_patch.py", log)
        self.assertIn(
            "cargo test --manifest-path vendor/librqbit/Cargo.toml --locked "
            "--no-default-features --features rust-tls,disable-upload --lib "
            "verified_piece_resume_tests -- --test-threads=1", log,
        )
        self.assertNotIn("cargo test --workspace", log)
        self.assertNotIn("cargo nextest", log)
        self.assertEqual(log.count("rustfmt --check --edition 2024"), 3)

    def test_engine_checks_run_after_both_workspace_test_runners(self):
        for statuses in ({}, {"PROBE": "1"}):
            with self.subTest(statuses=statuses):
                log = self.run_dev("test", 0, **statuses)
                self.assertEqual(log.count("python3 scripts/test_librqbit_patch.py"), 1)
                self.assertEqual(log.count("cargo test --manifest-path"), 1)

    def test_engine_provenance_failure_stops_before_engine_tests(self):
        for command in ("engine", "test", "all"):
            with self.subTest(command=command):
                log = self.run_dev(command, 27, PATCH="27")
                self.assertNotIn("cargo test --manifest-path", log)
                self.assertNotIn("rustfmt", log)
                self.assertNotIn("npm", log)

    def test_engine_format_failure_stops_before_engine_tests(self):
        log = self.run_dev("engine", 29, ENGINE_FMT="29")
        self.assertEqual(log.count("rustfmt --check"), 1)
        self.assertNotIn("cargo test --manifest-path", log)

    def test_engine_test_failure_stops_before_later_checks(self):
        for command in ("engine", "test", "all"):
            with self.subTest(command=command):
                log = self.run_dev(command, 28, ENGINE="28")
                self.assertIn("python3 scripts/test_librqbit_patch.py", log)
                self.assertNotIn("npm", log)
                self.assertNotIn("cargo doc", log)

    def test_static_failure_stops_before_benchmarks(self):
        log = self.run_dev("budgets", 20, STATIC="20")
        self.assertNotIn("cargo bench", log)
        self.assertNotIn("check-budgets.py bench", log)

    def test_benchmark_commands_require_both_sides_of_the_pipeline(self):
        for command in ("bench", "budgets", "all"):
            with self.subTest(command=command):
                log = self.run_dev(command, 0)
                if command != "bench":
                    self.assertIn("check-budgets.py static", log)
                self.assertEqual(log.count("cargo bench --bench core_benchmarks --locked -- --json"), 1)
                self.assertIn("check-budgets.py bench --input -", log)
                self.run_dev(command, 21, BENCH="21")
                self.run_dev(command, 22, CHECK_BENCH="22")


@unittest.skipUnless(shutil.which("node"), "Requires Node.js")
class DomDiscoveryTests(unittest.TestCase):
    def test_suite_rejects_empty_discovery_and_modules_without_cases(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copyfile(ROOT / "tests/ui/suite.mjs", root / "suite.mjs")
            # Exercise the real discovery loop without jsdom or a browser.
            (root / "harness.mjs").write_text(
                'import { test as nodeTest } from "node:test";\n'
                'let registeredTests = 0;\n'
                'export function registeredTestCount() { return registeredTests; }\n'
                'export function test(body) { registeredTests += 1; nodeTest("case", body); }\n',
                encoding="utf-8",
            )

            def run_suite():
                return subprocess.run(
                    [shutil.which("node"), "suite.mjs"], cwd=root, timeout=10,
                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                )

            empty = run_suite()
            self.assertNotEqual(empty.returncode, 0)
            self.assertIn("No UI test modules", empty.stdout)
            case = 'import { test } from "./harness.mjs"; test(() => {});'
            (root / "controls.test.mjs").write_text(case, encoding="utf-8")
            self.assertEqual(run_suite().returncode, 0)
            ticks = root / "ticks.test.mjs"
            ticks.write_text("// no cases", encoding="utf-8")
            missing = run_suite()
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("ticks.test.mjs registered no tests", missing.stdout)
            ticks.write_text(case.replace("{}", '{ throw new Error("tick failed"); }'), encoding="utf-8")
            failed = run_suite()
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("tick failed", failed.stdout)


if __name__ == "__main__":
    unittest.main()
