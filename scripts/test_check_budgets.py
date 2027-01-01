#!/usr/bin/env python3
"""Unit tests for scripts/check-budgets.py."""

from __future__ import annotations

import importlib.util
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

SCRIPT_PATH = Path(__file__).resolve().parent / "check-budgets.py"
SPEC = importlib.util.spec_from_file_location("check_budgets", SCRIPT_PATH)
assert SPEC is not None
assert SPEC.loader is not None
check_budgets = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check_budgets)


class CheckBudgetsBenchTests(unittest.TestCase):
    def _valid_payload(self) -> dict[str, object]:
        return {
            "benchmarks": {
                name: {"avg_ns": ceiling * 0.5}
                for name, ceiling in check_budgets.BENCH_CEILINGS_NS.items()
            }
        }

    def _check_stdin_payload(self, payload: object, *extra_args: str) -> tuple[int, str, str]:
        stdout, stderr = io.StringIO(), io.StringIO()
        with (
            patch.object(sys, "stdin", io.StringIO(json.dumps(payload))),
            redirect_stdout(stdout),
            redirect_stderr(stderr),
        ):
            rc = check_budgets.main(["bench", "--input", "-", *extra_args])
        return rc, stdout.getvalue(), stderr.getvalue()

    def test_valid_payload_passes_and_writes_summary(self) -> None:
        with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
            tmp_path = Path(tmp)
            in_file = tmp_path / "bench.json"
            out_file = tmp_path / "summary.md"
            in_file.write_text(json.dumps(self._valid_payload()), encoding="utf-8")
            rc = check_budgets.main(
                [
                    "bench",
                    "--input",
                    str(in_file.relative_to(check_budgets.repo_root())),
                    "--summary-out",
                    str(out_file.relative_to(check_budgets.repo_root())),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertIn("| Benchmark | Avg (ns/op) |", out_file.read_text(encoding="utf-8"))

    def test_missing_metrics_fails_with_exit_1(self) -> None:
        with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
            in_file = Path(tmp) / "empty.json"
            in_file.write_text('{"benchmarks":{}}', encoding="utf-8")
            rc = check_budgets.main(
                ["bench", "--input", str(in_file.relative_to(check_budgets.repo_root()))]
            )
            self.assertEqual(rc, 1)

    def test_each_benchmark_is_required_and_its_ceiling_is_inclusive(self) -> None:
        for name, ceiling in check_budgets.BENCH_CEILINGS_NS.items():
            for value, expected in ((None, 1), (ceiling, 0), (ceiling + 1, 1)):
                with self.subTest(benchmark=name, avg_ns=value):
                    payload = self._valid_payload()
                    metrics = payload["benchmarks"]
                    assert isinstance(metrics, dict)
                    if value is None:
                        del metrics[name]
                    else:
                        metrics[name] = {"avg_ns": value}
                    rc, stdout, stderr = self._check_stdin_payload(payload)
                    self.assertEqual(rc, expected)
                    self.assertIn(f"`{name}`", stdout)
                    if expected:
                        self.assertIn(name, stderr)
                    else:
                        self.assertEqual(stderr, "")

    def test_runtime_benchmarks_keep_their_calibrated_ceilings(self) -> None:
        # The parametrized checks above cannot detect a deleted registry entry.
        for name, ceiling in {
            "desktop_snapshot_json": 5_000_000,
            "ipc_command_roundtrip": 150_000,
            "sqlite_persist_batch": 10_000_000,
            "selective_storage_io": 25_000,
            "artwork_match_and_fallback_svg": 10_000,
        }.items():
            with self.subTest(benchmark=name):
                self.assertEqual(check_budgets.BENCH_CEILINGS_NS.get(name), ceiling)

    def test_invalid_payload_shapes_fail_with_exit_2(self) -> None:
        for payload in (
            None,
            [],
            "scalar",
            True,
            {},
            {"benchmarks": None},
            {"benchmarks": []},
            {"benchmarks": "metrics"},
            {"benchmarks": 1},
        ):
            with self.subTest(payload=payload):
                rc, stdout, stderr = self._check_stdin_payload(payload)
                self.assertEqual(rc, 2)
                self.assertEqual(stdout, "")
                self.assertIn("missing top-level 'benchmarks' object", stderr)

    def test_invalid_metric_shapes_fail_with_exit_1(self) -> None:
        for entry in (None, [], 0, "12.5", {}, {"avg_ns": None}, {"avg_ns": []}):
            with self.subTest(entry=entry):
                payload = self._valid_payload()
                payload["benchmarks"]["sanitize_filename"] = entry  # type: ignore[index]
                rc, stdout, stderr = self._check_stdin_payload(payload)
                self.assertEqual(rc, 1)
                self.assertIn("| `sanitize_filename` | INVALID |", stdout)
                self.assertIn("missing or invalid benchmark metric: sanitize_filename", stderr)

    def test_input_outside_repository_is_rejected_with_exit_2(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            in_file = Path(tmp) / "bench.json"
            in_file.write_text(json.dumps(self._valid_payload()), encoding="utf-8")
            stderr = io.StringIO()
            with redirect_stderr(stderr):
                rc = check_budgets.main(["bench", "--input", str(in_file)])
            self.assertEqual(rc, 2)
            self.assertIn("path escapes repository root", stderr.getvalue())

    def test_summary_outside_repository_is_rejected_without_overwriting_it(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / "summary.md"
            out_file.write_text("existing summary\n", encoding="utf-8")
            payload = self._valid_payload()
            output_path = str(out_file)
            with self.assertRaisesRegex(ValueError, "path escapes repository root"):
                self._check_stdin_payload(payload, "--summary-out", output_path)
            self.assertEqual(out_file.read_text(encoding="utf-8"), "existing summary\n")

    def test_summary_write_failure_propagates(self) -> None:
        with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
            # A directory is always an invalid report file, regardless of OS permissions.
            payload = self._valid_payload()
            with self.assertRaises(OSError):
                self._check_stdin_payload(payload, "--summary-out", tmp)

    def test_malformed_json_fails_with_exit_2(self) -> None:
        with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
            in_file = Path(tmp) / "bad.json"
            in_file.write_text("{not-json", encoding="utf-8")
            rc = check_budgets.main(
                ["bench", "--input", str(in_file.relative_to(check_budgets.repo_root()))]
            )
            self.assertEqual(rc, 2)

    def test_non_finite_and_negative_metrics_fail_with_exit_1(self) -> None:
        for bad_val in (
            "NaN", "Infinity", float("nan"), float("inf"), -float("inf"), -1.0, True, False,
        ):
            payload = self._valid_payload()
            payload["benchmarks"]["sanitize_filename"] = {"avg_ns": bad_val}  # type: ignore[index]
            with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
                in_file = Path(tmp) / "bad_num.json"
                in_file.write_text(json.dumps(payload), encoding="utf-8")
                rc = check_budgets.main(
                    ["bench", "--input", str(in_file.relative_to(check_budgets.repo_root()))]
                )
                self.assertEqual(rc, 1, f"expected exit 1 for {bad_val!r}")

    def test_over_budget_metric_fails_with_exit_1(self) -> None:
        payload = self._valid_payload()
        payload["benchmarks"]["sanitize_filename"] = {"avg_ns": 99999.0}  # type: ignore[index]
        with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
            in_file = Path(tmp) / "slow.json"
            in_file.write_text(json.dumps(payload), encoding="utf-8")
            rc = check_budgets.main(
                ["bench", "--input", str(in_file.relative_to(check_budgets.repo_root()))]
            )
            self.assertEqual(rc, 1)


class CheckRustSourceTests(unittest.TestCase):
    def test_file_level_test_configuration_excludes_only_test_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "tests.rs"
            runtime = 'fn value() { Some(1).expect("fixture"); }\n'
            source.write_text("#![cfg(test)]\n" + runtime, encoding="utf-8")
            self.assertEqual(check_budgets.scan_rust_file(source, root), [])
            source.write_text(runtime, encoding="utf-8")
            self.assertEqual(len(check_budgets.scan_rust_file(source, root)), 1)


class CheckDomSuiteTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "src").mkdir()
        self.ui = self.root / "tests/ui"
        self.ui.mkdir(parents=True)
        for source in (SCRIPT_PATH.parents[1] / "tests/ui").iterdir():
            if source.is_file():
                (self.ui / source.name).write_bytes(source.read_bytes())

    def check(self, expected: int, missing: str = "") -> None:
        for command in ("ui", "static"):
            with (
                self.subTest(command=command),
                patch.object(check_budgets, "repo_root", return_value=self.root),
                redirect_stdout(io.StringIO()),
                redirect_stderr(io.StringIO()) as stderr,
            ):
                self.assertEqual(check_budgets.main([command]), expected)
                if missing:
                    self.assertIn(f"tests/ui/{missing}", stderr.getvalue())

    def test_complete_suite_does_not_require_installed_dependencies(self) -> None:
        self.check(0)

    def test_each_required_module_is_checked_even_with_extension_tests_present(self) -> None:
        modules = {path.name for path in self.ui.glob("*.test.mjs")}
        modules.discard("browser-extension.test.mjs")
        for name in ("package.json", "package-lock.json", "suite.mjs", "harness.mjs", *sorted(modules)):
            with self.subTest(name=name):
                path = self.ui / name
                original = path.read_bytes()
                path.unlink()
                self.check(1, name)
                path.write_bytes(original)

    def test_whitespace_only_module_fails(self) -> None:
        (self.ui / "ticks.test.mjs").write_text(" \n", encoding="utf-8")
        self.check(1, "ticks.test.mjs")


if __name__ == "__main__":
    raise SystemExit(unittest.main())
