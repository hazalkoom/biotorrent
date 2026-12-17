#!/usr/bin/env python3
"""Create a bounded Git/context report for an AI agent or reviewer.

This intentionally reports repository metadata and a capped diff, not the whole
source tree. Agents must still open and read the relevant files and tests.
"""
from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

TEXT_FENCE = "```text"
UNIFIED_DIFF = "--unified=3"
SAFE_REF_RE = re.compile(r"^[A-Za-z0-9._/\-]+$")


def run_git(*args: str, check: bool = True) -> str:
    result = subprocess.run(["git", *args], text=True, capture_output=True)
    if check and result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or f"git {' '.join(args)} failed")
    return result.stdout.strip()


def validate_git_ref(ref: str) -> str:
    if not ref or ref.startswith("-") or ".." in ref or not SAFE_REF_RE.fullmatch(ref):
        raise ValueError(f"invalid git ref: {ref!r}")
    return ref


def resolve_repo_output(root: Path, raw_output: Path) -> Path:
    resolved_root = root.resolve()
    resolved_out = (resolved_root / raw_output).resolve() if not raw_output.is_absolute() else raw_output.resolve()
    resolved_out.relative_to(resolved_root)
    return resolved_out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="origin/main", help="Base ref for diff (default: origin/main)")
    parser.add_argument("--max-diff-lines", type=int, default=500, help="Maximum diff lines to include")
    parser.add_argument("--output", type=Path, help="Write report to this file instead of stdout")
    args = parser.parse_args()

    try:
        base_ref = validate_git_ref(args.base)
        root = Path(run_git("rev-parse", "--show-toplevel"))
        branch = run_git("branch", "--show-current")
        status = run_git("status", "--short", "--branch")
        files = run_git("ls-files")
        recent = run_git("log", "-8", "--oneline", "--decorate", check=False)
        base_exists = (
            subprocess.run(["git", "rev-parse", "--verify", "--", base_ref], capture_output=True).returncode
            == 0
        )

        lines: list[str] = [
            "# Agent context report",
            "",
            f"Repository: `{root}`",
            f"Branch: `{branch or '(detached HEAD)'}`",
            f"Base: `{base_ref}` ({'available' if base_exists else 'not available'})",
            "",
            "## Working tree",
            TEXT_FENCE,
            status or "(clean)",
            "```",
            "",
            "## Recent commits",
            TEXT_FENCE,
            recent or "(none)",
            "```",
            "",
            "## Tracked file inventory",
            TEXT_FENCE,
            files or "(no tracked files)",
            "```",
            "",
        ]

        if base_exists:
            diff_stat = run_git("diff", "--stat", f"{base_ref}...HEAD", check=False)
            changed = run_git("diff", "--name-status", f"{base_ref}...HEAD", check=False)
            committed_diff = run_git("diff", "--no-ext-diff", UNIFIED_DIFF, f"{base_ref}...HEAD", check=False)
            staged_diff = run_git("diff", "--cached", "--no-ext-diff", UNIFIED_DIFF, check=False)
            unstaged_diff = run_git("diff", "--no-ext-diff", UNIFIED_DIFF, check=False)
            lines += [
                "## Change summary versus base",
                TEXT_FENCE,
                diff_stat or "(no committed diff)",
                "```",
                "",
                "## Changed paths",
                TEXT_FENCE,
                changed or "(none in committed branch diff)",
                "```",
            ]
            remaining = max(0, args.max_diff_lines)
            for title, diff_text in (
                ("Committed branch diff", committed_diff),
                ("Staged worktree diff", staged_diff),
                ("Unstaged worktree diff", unstaged_diff),
            ):
                diff_lines = diff_text.splitlines()
                capped = diff_lines[:remaining]
                remaining -= len(capped)
                lines += ["", f"## {title}", "```diff", *capped, "```"]
                if len(diff_lines) > len(capped):
                    lines += [f"Diff truncated; remaining lines omitted from this report: {len(diff_lines) - len(capped)}."]
                if remaining <= 0:
                    lines += ["", "Maximum diff line budget reached; inspect the actual Git diffs and relevant source/test files directly."]
                    break
        else:
            lines += ["Base ref unavailable. Fetch the remote base or pass a valid `--base` ref to include a branch diff."]

        lines += [
            "",
            "> This report is an index, not proof of understanding. Read AGENTS.md, the relevant docs, source, tests, call sites and history before editing.",
            "",
        ]
        report = "\n".join(lines)
        if args.output:
            out_path = resolve_repo_output(root, args.output)
            out_path.write_text(report, encoding="utf-8")
            print(f"Wrote {out_path}")
        else:
            print(report)
        return 0
    except (RuntimeError, OSError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
