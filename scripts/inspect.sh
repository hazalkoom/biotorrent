#!/usr/bin/env bash
set -euo pipefail
ROOT="$(git rev-parse --show-toplevel 2>/dev/null || (cd "$(dirname "$0")/.." && pwd))"
cd "$ROOT"

printf '=== Repository ===\n%s\n' "$ROOT"
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    printf '\n=== Branch/status ===\n'
    git status --short --branch
    printf '\n=== Recent commits ===\n'
    git log -8 --oneline --decorate 2>/dev/null || true
    printf '\n=== Diff summary ===\n'
    git diff --stat
    git diff --cached --stat
else
    echo "Not a Git repository."
fi

printf '\n=== Tracked/source files ===\n'
if command -v rg >/dev/null 2>&1; then
    rg --files -g '!target' -g '!dist' | sed -n '1,240p'
else
    find . -type f -not -path './.git/*' -not -path './target/*' | sed -n '1,240p'
fi

if [[ -f Cargo.toml ]]; then
    printf '\n=== Cargo workspace ===\n'
    cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; d=json.load(sys.stdin); print("workspace:", d.get("workspace_root")); [print("package:", p["name"], p["version"]) for p in d.get("packages", [])]'
fi
