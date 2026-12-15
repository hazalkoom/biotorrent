#!/usr/bin/env bash
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || (cd "$(dirname "$0")/.." && pwd))"
cd "$ROOT"

usage() {
    cat <<'USAGE'
Usage: scripts/dev.sh <command>

Commands:
  fmt       Check formatting
  lint      Run Clippy with warnings denied
  test      Run tests (nextest if installed, otherwise cargo test)
  docs      Build rustdoc without dependencies
  check     Run cargo check for all workspace targets
  security  Run cargo-audit and cargo-deny (both required)
  deps      Check for unused dependencies (cargo-machete)
  all       Run fmt, lint, check, tests, docs and docs validation
USAGE
}

need_cargo() {
    if [[ ! -f Cargo.toml ]]; then
        echo "No Cargo.toml found. This repository currently contains the planning pack." >&2
        echo "Initialize the Rust workspace in the foundation milestone before using this command." >&2
        exit 2
    fi
    command -v cargo >/dev/null 2>&1 || { echo "cargo is required" >&2; exit 2; }
}

require_subcommand() {
    local sub="$1"
    if ! cargo "$sub" --version >/dev/null 2>&1; then
        echo "Required Cargo subcommand 'cargo $sub' is not installed." >&2
        exit 2
    fi
}

cmd="${1:-}"
case "$cmd" in
    fmt)
        need_cargo
        cargo fmt --all -- --check
        ;;
    lint)
        need_cargo
        cargo clippy --workspace --all-targets -- -D warnings
        ;;
    test)
        need_cargo
        if cargo nextest --version >/dev/null 2>&1; then
            cargo nextest run --workspace
            cargo test --doc --workspace
        else
            cargo test --workspace
        fi
        ;;
    docs)
        need_cargo
        RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
        ;;
    check)
        need_cargo
        cargo check --workspace --all-targets
        ;;
    security)
        need_cargo
        require_subcommand audit
        require_subcommand deny
        cargo audit --deny warnings
        cargo deny check
        ;;
    deps)
        need_cargo
        require_subcommand machete
        cargo machete
        ;;
    all)
        need_cargo
        cargo fmt --all -- --check
        cargo clippy --workspace --all-targets -- -D warnings
        cargo check --workspace --all-targets
        if cargo nextest --version >/dev/null 2>&1; then
            cargo nextest run --workspace
            cargo test --doc --workspace
        else
            cargo test --workspace
        fi
        RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
        python3 scripts/validate-docs.py
        ;;
    -h|--help|help)
        usage
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac
