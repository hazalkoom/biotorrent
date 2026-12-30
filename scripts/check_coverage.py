#!/usr/bin/env python3
"""Validate LCOV summaries and required production sources before publishing coverage."""

from __future__ import annotations

import argparse
import math
import sys
from pathlib import Path

REPOSITORY_ROOT = Path(__file__).resolve().parent.parent


def completed_record(source: str | None, counts: dict[str, int]) -> tuple[str, int, int]:
    """Validate one closed source record before using its line totals."""
    found, hit = counts.get("LF"), counts.get("LH")
    if not source or found is None or hit is None or not 0 <= hit <= found:
        raise ValueError("LCOV record has missing or invalid source/line counters")
    return source, found, hit


def record_counter(line: str, source: str | None, counts: dict[str, int]) -> None:
    """Accept exactly one numeric value per counter within an open source record."""
    if source is None:
        raise ValueError("LCOV line counters appear before source")
    key, value = line.split(":", 1)
    if key in counts:
        raise ValueError(f"duplicate LCOV {key} counter")
    counts[key] = int(value)


def read_report(path: Path) -> str:
    """Read an existing report contained within this checkout, following symlinks first."""
    resolved = path.resolve()
    if not resolved.is_relative_to(REPOSITORY_ROOT):
        raise ValueError("coverage report path escapes repository root")
    return resolved.read_text(encoding="utf-8")


def parse_report(text: str) -> list[tuple[str, int, int]]:
    """Return source, instrumented lines and hit lines for complete LCOV records."""
    records = []
    source = None
    counts: dict[str, int] = {}
    for line in text.splitlines():
        if line.startswith("SF:"):
            if source is not None:
                raise ValueError("LCOV record is missing end_of_record")
            source = line[3:].replace("\\", "/")
        elif line.startswith(("LF:", "LH:")):
            record_counter(line, source, counts)
        elif line == "end_of_record":
            records.append(completed_record(source, counts))
            source, counts = None, {}
    if source is not None or counts:
        raise ValueError("LCOV report ends inside a record")
    if not records or sum(found for _, found, _ in records) == 0:
        raise ValueError("LCOV report contains no instrumented lines")
    return records


def main(argv: list[str] | None = None) -> int:
    """Check each supplied report and reject missing or unexecuted required sources."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", type=Path, nargs="+")
    parser.add_argument("--minimum-percent", type=float, default=0.0)
    parser.add_argument("--require-source", action="append", default=[])
    arguments = parser.parse_args(argv)
    minimum = arguments.minimum_percent
    if not math.isfinite(minimum) or not 0 <= minimum <= 100:
        parser.error("minimum percent must be finite and between 0 and 100")
    executed_sources = set()
    try:
        for path in arguments.reports:
            records = parse_report(read_report(path))
            found = sum(found for _, found, _ in records)
            hit = sum(hit for _, _, hit in records)
            percent = hit * 100 / found
            print(f"{path}: {hit}/{found} lines ({percent:.2f}%)")
            if percent < minimum:
                raise ValueError(f"{path} coverage is below {minimum:.2f}%")
            executed_sources.update(source for source, _, hit in records if hit > 0)
        for required in arguments.require_source:
            if not any(source == required or source.endswith("/" + required) for source in executed_sources):
                raise ValueError(f"required source has no executed coverage: {required}")
    except (OSError, ValueError) as error:
        print(f"Coverage validation failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
