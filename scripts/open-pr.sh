#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'USAGE'
Usage: scripts/open-pr.sh --title "PR title" [--base main] [--push] [--create] [--draft]

No remote write occurs unless --push and/or --create is supplied.
--push    Push the current branch to origin (normal push only; never force-push).
--create  Open a GitHub PR. Requires gh auth and a remote branch to exist.
--draft   Create the PR as a draft (default).
USAGE
}

TITLE=""
BASE="main"
DO_PUSH=0
DO_CREATE=0
DRAFT=1
while [[ $# -gt 0 ]]; do
    case "$1" in
        --title) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; TITLE="$2"; shift 2 ;;
        --base) [[ $# -ge 2 ]] || { usage >&2; exit 2; }; BASE="$2"; shift 2 ;;
        --push) DO_PUSH=1; shift ;;
        --create) DO_CREATE=1; shift ;;
        --draft) DRAFT=1; shift ;;
        --ready) DRAFT=0; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

if [[ "$DO_PUSH" -eq 0 && "$DO_CREATE" -eq 0 ]]; then
    echo "Nothing requested. Add --push and/or --create; remote writes are opt-in." >&2
    usage >&2
    exit 2
fi

ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" || { echo "Run inside a Git repository" >&2; exit 2; }
cd "$ROOT"
branch="$(git branch --show-current)"
if [[ -z "$branch" || "$branch" == "$BASE" || "$branch" == "master" ]]; then
    echo "Refusing to publish from the base/protected branch '$branch'." >&2
    exit 1
fi
if ! git diff --quiet || ! git diff --cached --quiet || [[ -n "$(git ls-files --others --exclude-standard)" ]]; then
    echo "Refusing: worktree has uncommitted or untracked files. Review and commit them first." >&2
    exit 1
fi
if ! git remote get-url origin >/dev/null 2>&1; then
    echo "Remote 'origin' is not configured." >&2
    exit 1
fi

if [[ -z "$TITLE" ]]; then
    TITLE="$(git log -1 --pretty=%s)"
fi

if git remote get-url origin >/dev/null 2>&1 && git rev-parse --verify "origin/$BASE" >/dev/null 2>&1; then
    compare_ref="origin/$BASE"
else
    compare_ref="$BASE"
fi
if ! git rev-parse --verify "$compare_ref" >/dev/null 2>&1; then
    echo "Base ref '$compare_ref' is not available. Fetch it before publishing." >&2
    exit 1
fi
commits_ahead="$(git rev-list --count "$compare_ref..HEAD")"
if [[ "$commits_ahead" -eq 0 ]]; then
    echo "Branch has no commits ahead of $compare_ref; refusing to open an empty PR." >&2
    exit 1
fi

if [[ "$DO_PUSH" -eq 1 ]]; then
    echo "Pushing $branch to origin (normal push; no force option)."
    git push --set-upstream origin "$branch"
fi

if [[ "$DO_CREATE" -eq 1 ]]; then
    command -v gh >/dev/null 2>&1 || { echo "GitHub CLI 'gh' is required" >&2; exit 2; }
    gh auth status >/dev/null
    if [[ "$DO_PUSH" -eq 0 ]] && ! git ls-remote --exit-code --heads origin "$branch" >/dev/null 2>&1; then
        echo "Remote branch does not exist. Use --push before --create." >&2
        exit 1
    fi
    TEMPLATE="$ROOT/templates/PULL_REQUEST_TEMPLATE.md"
    if [[ ! -f "$TEMPLATE" ]]; then
        echo "Missing PR template: $TEMPLATE" >&2
        exit 1
    fi
    args=(pr create --base "$BASE" --head "$branch" --title "$TITLE" --body-file "$TEMPLATE")
    if [[ "$DRAFT" -eq 1 ]]; then args+=(--draft); fi
    gh "${args[@]}"
fi
