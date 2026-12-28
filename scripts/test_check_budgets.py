#!/usr/bin/env python3
"""Unit tests for scripts/check-budgets.py."""

from __future__ import annotations

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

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

    def test_desktop_snapshot_metric_is_required_and_ceiling_is_inclusive(self) -> None:
        name = "serialize_desktop_snapshot"
        ceiling = check_budgets.BENCH_CEILINGS_NS[name]
        with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
            in_file = Path(tmp) / "snapshot.json"
            for value, expected in ((None, 1), (ceiling, 0), (ceiling + 1, 1)):
                with self.subTest(avg_ns=value):
                    payload = self._valid_payload()
                    metrics = payload["benchmarks"]
                    assert isinstance(metrics, dict)
                    if value is None:
                        del metrics[name]
                    else:
                        metrics[name] = {"avg_ns": value}
                    in_file.write_text(json.dumps(payload), encoding="utf-8")
                    rc = check_budgets.main(
                        ["bench", "--input", str(in_file.relative_to(check_budgets.repo_root()))]
                    )
                    self.assertEqual(rc, expected)

    def test_malformed_json_fails_with_exit_2(self) -> None:
        with tempfile.TemporaryDirectory(dir=check_budgets.repo_root()) as tmp:
            in_file = Path(tmp) / "bad.json"
            in_file.write_text("{not-json", encoding="utf-8")
            rc = check_budgets.main(
                ["bench", "--input", str(in_file.relative_to(check_budgets.repo_root()))]
            )
            self.assertEqual(rc, 2)

    def test_non_finite_and_negative_metrics_fail_with_exit_1(self) -> None:
        for bad_val in ("NaN", "Infinity", -1.0, True):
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


if __name__ == "__main__":
    raise SystemExit(unittest.main())
