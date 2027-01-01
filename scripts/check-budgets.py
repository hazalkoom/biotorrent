#!/usr/bin/env python3
"""Strict size, benchmark, and static architectural budget gate for BioTorrent."""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from pathlib import Path

BENCH_CEILINGS_NS: dict[str, float] = {
    "sanitize_filename": 1000.0,
    "inspect_torrent_bytes": 10000.0,
    "evaluate_schedules": 30.0,
    "quota_tracker_record_and_eval": 20.0,
    "native_messaging_frame_roundtrip": 4500.0,
    "parse_content_range": 250.0,
    "render_summary": 4500.0,
    # Four active torrents with 128 files each. Allow 1% of a 200 ms refresh until CI calibration.
    "serialize_desktop_snapshot": 2_000_000.0,
    # Full controller snapshot including 50 cards and 1,280 torrent files.
    "desktop_snapshot_json": 5_000_000.0,
    "ipc_command_roundtrip": 150_000.0,
    "sqlite_persist_batch": 10_000_000.0,
    "selective_storage_io": 25_000.0,
    "artwork_match_and_fallback_svg": 10_000.0,
    "evaluate_kill_switch": 150.0,
    "summarize_torrent_files": 150.0,
    "parse_media_title": 2500.0,
    "plan_http_segments": 250.0,
}

# Patterns banned in production Rust source (outside #[cfg(test)] and comments).
BANNED_CODE_PATTERNS: tuple[tuple[re.Pattern[str], str], ...] = (
    (re.compile(r"\bunsafe\s*\{"), "unsafe block"),
    (re.compile(r"\bunsafe\s+fn\b"), "unsafe fn"),
    (re.compile(r"\.unwrap\s*\("), ".unwrap()"),
    (re.compile(r"\.expect\s*\("), ".expect()"),
    (re.compile(r"\bmpsc::unbounded_channel\b"), "unbounded mpsc channel"),
)

SPAWN_RE = re.compile(r"\btokio::spawn\s*\(")
UI_BOUNDARY_RE = re.compile(r"\b(?:reqwest|librqbit|sqlx)\b")
APP_BOUNDARY_RE = re.compile(r"\bcrate::adapters\b")

# suite.mjs discovers tests dynamically. A deleted module would otherwise
# disappear silently while the remaining tests (including the extension) pass.
REQUIRED_UI_FILES = (
    "package.json", "package-lock.json", "suite.mjs", "harness.mjs",
    "controls.test.mjs", "custom_speed.test.mjs", "lists.test.mjs", "modals.test.mjs",
    "policy.test.mjs", "progress.test.mjs", "security.test.mjs", "status.test.mjs", "ticks.test.mjs",
    "drop.test.mjs",
)


def repo_root() -> Path:
    """Resolve repository root relative to this script."""
    return Path(__file__).resolve().parent.parent


def resolve_repo_path(raw: str, root: Path) -> Path:
    """Ensure a user-supplied path stays strictly inside the repository root."""
    candidate = Path(raw)
    if not candidate.is_absolute():
        candidate = root / candidate
    resolved = candidate.resolve()
    try:
        resolved.relative_to(root)
    except ValueError as exc:
        raise ValueError(f"path escapes repository root: {raw}") from exc
    return resolved


def strip_line_comment(line: str) -> str:
    """Remove trailing `//` comment outside simple string literals."""
    idx = line.find("//")
    return line if idx == -1 else line[:idx]


def check_line_violations(
    rel: str,
    lineno: int,
    code: str,
    prev_raw: str,
    is_ui_or_domain: bool,
    is_app_or_domain: bool,
) -> list[str]:
    """Return all budget violations detected on a single source line."""
    found: list[str] = []
    for pattern, label in BANNED_CODE_PATTERNS:
        if pattern.search(code):
            found.append(f"{rel}:{lineno}: disallowed {label} in runtime code")
    if SPAWN_RE.search(code) and (is_ui_or_domain or is_app_or_domain or "budget-bounded:" not in prev_raw):
        found.append(f"{rel}:{lineno}: unguarded tokio::spawn (requires '// budget-bounded:' rationale)")
    if (is_ui_or_domain or is_app_or_domain) and UI_BOUNDARY_RE.search(code):
        found.append(f"{rel}:{lineno}: engine/network crate leaked across boundary")
    if is_app_or_domain and APP_BOUNDARY_RE.search(code):
        found.append(f"{rel}:{lineno}: disallowed adapter import in domain/application layer")
    return found


def scan_rust_file(path: Path, root: Path) -> list[str]:
    """Scan non-test production code in a Rust file for budget violations."""
    rel = path.relative_to(root).as_posix()
    is_ui_or_domain = rel.startswith(("src/ui/", "src/domain/"))
    is_app_or_domain = rel.startswith(("src/application/", "src/domain/"))
    violations: list[str] = []
    prev_raw = ""

    for lineno, raw_line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        stripped = raw_line.strip()
        if stripped.startswith(("#[cfg(test)]", "#![cfg(test)]")):
            break
        code = strip_line_comment(raw_line)
        if code.strip():
            violations.extend(
                check_line_violations(rel, lineno, code, prev_raw, is_ui_or_domain, is_app_or_domain)
            )
        prev_raw = raw_line
    return violations


def run_ui_check(root: Path) -> int:
    """Require the DOM suite even before installing Node dependencies."""
    missing = []
    for name in REQUIRED_UI_FILES:
        path = root / "tests/ui" / name
        if not path.is_file() or not path.read_bytes().strip():
            missing.append(path.relative_to(root).as_posix())
    if missing:
        for relative_path in missing:
            print(f"FAIL [ui]: missing or empty DOM test file: {relative_path}", file=sys.stderr)
        return 1
    print("PASS [ui]: required WebView DOM test files present")
    return 0


def run_static_check(root: Path) -> int:
    """Check runtime source boundaries and the presence of the DOM suite."""
    src_dir = root / "src"
    if not src_dir.is_dir():
        print("ERROR: src/ directory not found", file=sys.stderr)
        return 2

    violations: list[str] = []
    for rs_file in sorted(src_dir.rglob("*.rs")):
        violations.extend(scan_rust_file(rs_file, root))

    if violations:
        for item in violations:
            print(f"FAIL [static]: {item}", file=sys.stderr)
        return 1

    print(f"PASS [static]: scanned Rust runtime sources in {src_dir.relative_to(root)} (0 violations)")
    return run_ui_check(root)


def load_bench_payload(input_arg: str, root: Path) -> dict[str, object]:
    """Load JSON benchmark payload from stdin ('-') or an in-repo file."""
    raw = sys.stdin.read() if input_arg == "-" else resolve_repo_path(input_arg, root).read_text(encoding="utf-8")
    data = json.loads(raw)
    if not isinstance(data, dict) or not isinstance(data.get("benchmarks"), dict):
        raise ValueError("benchmark JSON missing top-level 'benchmarks' object")
    return data["benchmarks"]


def parse_bench_metric(entry: object) -> float | None:
    """Return a finite, non-negative avg_ns float or None when invalid."""
    if not isinstance(entry, dict) or "avg_ns" not in entry:
        return None
    raw_val = entry["avg_ns"]
    if isinstance(raw_val, bool) or not isinstance(raw_val, (int, float)):
        return None
    avg_ns = float(raw_val)
    if not math.isfinite(avg_ns) or avg_ns < 0.0:
        return None
    return avg_ns


def run_bench_check(input_arg: str, root: Path, summary_out: str | None = None) -> int:
    """Validate benchmark JSON metrics against strict ns/op ceilings."""
    try:
        benchmarks = load_bench_payload(input_arg, root)
    except (OSError, ValueError) as exc:
        print(f"FAIL [bench]: {exc}", file=sys.stderr)
        return 2

    failures: list[str] = []
    lines = [
        "| Benchmark | Avg (ns/op) | Ceiling (ns/op) | Status |",
        "| --- | ---: | ---: | --- |",
    ]
    for name, ceiling in BENCH_CEILINGS_NS.items():
        avg_ns = parse_bench_metric(benchmarks.get(name))
        if avg_ns is None:
            failures.append(f"missing or invalid benchmark metric: {name}")
            lines.append(f"| `{name}` | INVALID | {ceiling:.1f} | FAIL |")
            continue
        passed = avg_ns <= ceiling
        status = "PASS" if passed else "FAIL"
        lines.append(f"| `{name}` | {avg_ns:.1f} | {ceiling:.1f} | {status} |")
        if not passed:
            failures.append(f"{name}: {avg_ns:.1f} ns/op exceeds ceiling {ceiling:.1f} ns/op")

    report = "\n".join(lines)
    print(report)
    if summary_out:
        resolve_repo_path(summary_out, root).write_text(report + "\n", encoding="utf-8")

    if failures:
        for msg in failures:
            print(f"FAIL [bench]: {msg}", file=sys.stderr)
        return 1
    return 0


def run_size_check(file_arg: str, max_mib: float, root: Path) -> int:
    """Verify a built artifact or binary stays within its MiB budget."""
    try:
        target = resolve_repo_path(file_arg, root)
    except ValueError as exc:
        print(f"FAIL [size]: {exc}", file=sys.stderr)
        return 2
    if not target.is_file():
        print(f"FAIL [size]: artifact not found: {target}", file=sys.stderr)
        return 2

    size_mib = target.stat().st_size / (1024.0 * 1024.0)
    rel = target.relative_to(root)
    if size_mib > max_mib:
        print(
            f"FAIL [size]: {rel} is {size_mib:.2f} MiB (budget <= {max_mib:.2f} MiB)",
            file=sys.stderr,
        )
        return 1
    print(f"PASS [size]: {rel} is {size_mib:.2f} MiB (budget <= {max_mib:.2f} MiB)")
    return 0


def build_parser() -> argparse.ArgumentParser:
    """Build CLI argument parser for UI, static, bench and size checks."""
    parser = argparse.ArgumentParser(description="Enforce BioTorrent size, perf, and code budgets.")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("ui", help="Check required WebView DOM test files.")
    sub.add_parser("static", help="Check Rust source boundaries and required DOM test files.")

    bench_p = sub.add_parser("bench", help="Check benchmark JSON output against ns/op ceilings.")
    bench_p.add_argument("--input", default="-", help="JSON path inside repo or '-' for stdin.")
    bench_p.add_argument("--summary-out", help="Optional relative path to write Markdown summary.")

    size_p = sub.add_parser("size", help="Check a built binary or archive size in MiB.")
    size_p.add_argument("--file", required=True, help="Relative path inside repository root.")
    size_p.add_argument("--max-mib", required=True, type=float, help="Maximum allowed size in MiB.")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    root = repo_root()
    if args.command == "ui":
        return run_ui_check(root)
    if args.command == "static":
        return run_static_check(root)
    if args.command == "bench":
        return run_bench_check(args.input, root, args.summary_out)
    return run_size_check(args.file, args.max_mib, root)


if __name__ == "__main__":
    raise SystemExit(main())
