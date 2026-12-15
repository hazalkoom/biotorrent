#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: scripts/start-branch.sh <feat|fix|docs|test|refactor|perf|build|ci|chore|security> <slug> [issue-number] [base-branch]"
}

if [[ $# -lt 2 || $# -gt 4 ]]; then usage >&2; exit 2; fi
kind="$1"
slug="$2"
issue="${3:-}"
base="${4:-main}"

case "$kind" in
  feat|fix|docs|test|refactor|perf|build|ci|chore|security) ;;
  *) echo "Unsupported branch type: $kind" >&2; usage >&2; exit 2 ;;
esac

slug="$(printf '%s' "$slug" | tr '[:upper:]' '[:lower:]' | sed -E 's/[^a-z0-9]+/-/g; s/^-+//; s/-+$//')"
if [[ -z "$slug" ]]; then echo "Slug must contain letters or numbers" >&2; exit 2; fi
if [[ -n "$issue" && ! "$issue" =~ ^[0-9]+$ ]]; then echo "Issue number must be numeric" >&2; exit 2; fi

ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" || { echo "Run inside a Git repository" >&2; exit 2; }
cd "$ROOT"

if ! git diff --quiet || ! git diff --cached --quiet || [[ -n "$(git ls-files --others --exclude-standard)" ]]; then
    echo "Refusing to create a branch with uncommitted or untracked files." >&2
    echo "Commit your work or move it deliberately; this script will not stash or discard anything." >&2
    exit 1
fi

current="$(git branch --show-current)"
if [[ "$current" == "$base" ]]; then
    echo "You are on $base. This is allowed only as a source; a new feature branch will be created." >&2
fi

if [[ -n "$issue" ]]; then
    branch="${kind}/${issue}-${slug}"
else
    branch="${kind}/${slug}"
fi

if git show-ref --verify --quiet "refs/heads/$branch"; then
    echo "Local branch already exists: $branch" >&2
    exit 1
fi

if git remote get-url origin >/dev/null 2>&1; then
    git fetch origin "+refs/heads/$base:refs/remotes/origin/$base"
    start_point="origin/$base"
else
    start_point="$base"
fi

git rev-parse --verify "$start_point" >/dev/null 2>&1 || {
    echo "Cannot find base ref '$start_point'. Create it or pass a valid base branch." >&2
    exit 1
}

git switch --create "$branch" "$start_point"
printf '\nCreated branch: %s\nBase: %s\n' "$branch" "$start_point"
