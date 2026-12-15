#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage:
  scripts/worktree.sh list
  scripts/worktree.sh add <branch-name> <directory> [base-branch]
  scripts/worktree.sh remove <directory>

Removal refuses dirty worktrees and never deletes the branch.
USAGE
}

ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" || { echo "Run inside a Git repository" >&2; exit 2; }
cd "$ROOT"
cmd="${1:-}"
case "$cmd" in
  list)
    git worktree list --porcelain
    ;;
  add)
    [[ $# -ge 3 && $# -le 4 ]] || { usage >&2; exit 2; }
    branch="$2"
    dir="$3"
    base="${4:-main}"
    [[ ! -e "$dir" ]] || { echo "Path already exists: $dir" >&2; exit 1; }
    if git remote get-url origin >/dev/null 2>&1; then
      git fetch origin "$base"
      start="origin/$base"
    else
      start="$base"
    fi
    git rev-parse --verify "$start" >/dev/null
    if git show-ref --verify --quiet "refs/heads/$branch"; then
      echo "Branch already exists: $branch" >&2
      exit 1
    fi
    git worktree add -b "$branch" "$dir" "$start"
    ;;
  remove)
    [[ $# -eq 2 ]] || { usage >&2; exit 2; }
    dir="$2"
    git -C "$dir" rev-parse --is-inside-work-tree >/dev/null 2>&1 || { echo "Not a worktree: $dir" >&2; exit 1; }
    if ! git -C "$dir" diff --quiet || ! git -C "$dir" diff --cached --quiet || [[ -n "$(git -C "$dir" ls-files --others --exclude-standard)" ]]; then
      echo "Refusing to remove dirty worktree. Commit or deliberately preserve its files first." >&2
      exit 1
    fi
    git worktree remove "$dir"
    ;;
  -h|--help|help) usage ;;
  *) usage >&2; exit 2 ;;
esac
