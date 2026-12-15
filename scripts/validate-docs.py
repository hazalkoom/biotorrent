#!/usr/bin/env python3
"""Validate required planning files and local Markdown link targets."""
from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REQUIRED = [
    "AGENTS.md",
    "README.md",
    "CONTRIBUTING.md",
    "docs/PRODUCT_REQUIREMENTS.md",
    "docs/ENGINEERING_RESEARCH.md",
    "docs/TECHNICAL_DESIGN.md",
    "docs/DATABASE_DESIGN.md",
    "docs/TESTING_STRATEGY.md",
    "docs/SECURITY_PRIVACY.md",
    "docs/CI_CD_RELEASE.md",
    "docs/DEVELOPMENT_WORKFLOW.md",
    "docs/TOOLING_AUTOMATION.md",
    "docs/LOGGING_OBSERVABILITY.md",
    "docs/DOCUMENTATION_STANDARDS.md",
    "docs/ROADMAP.md",
    "docs/OPEN_DECISIONS.md",
    "docs/AI_AGENT_WORKFLOW.md",
    "docs/UI_DESIGN_GUIDELINES.md",
    "docs/RESEARCH_SOURCES.md",
]
LINK_RE = re.compile(r"(?<!!)\[[^\]]*\]\(([^)]+)\)")


def strip_code_fences(text: str) -> str:
    return re.sub(r"```.*?```", "", text, flags=re.DOTALL)


def main() -> int:
    failures: list[str] = []
    for rel in REQUIRED:
        if not (ROOT / rel).is_file():
            failures.append(f"Missing required file: {rel}")

    checked = 0
    for md in ROOT.rglob("*.md"):
        if any(part in {".git", "target", "dist"} for part in md.parts):
            continue
        text = strip_code_fences(md.read_text(encoding="utf-8"))
        for raw_target in LINK_RE.findall(text):
            target = raw_target.strip().split()[0].strip("<>")
            if not target or re.match(r"^(https?://|mailto:|#)", target, flags=re.I):
                continue
            path_part = target.split("#", 1)[0].split("?", 1)[0]
            if not path_part:
                continue
            checked += 1
            target_path = (md.parent / path_part).resolve()
            try:
                target_path.relative_to(ROOT.resolve())
            except ValueError:
                failures.append(f"Link escapes repository: {md.relative_to(ROOT)} -> {target}")
                continue
            if not target_path.exists():
                failures.append(f"Broken local link: {md.relative_to(ROOT)} -> {target}")

    if failures:
        print("Documentation validation FAILED:")
        for failure in failures:
            print(f"- {failure}")
        return 1
    print(f"Documentation validation passed: {len(REQUIRED)} required files, {checked} local links checked.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
