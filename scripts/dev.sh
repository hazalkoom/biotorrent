#!/usr/bin/env bash
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || (cd "$(dirname "$0")/.." && pwd))"
cd "$ROOT"

ts_utc() {
    date -u +"%Y-%m-%dT%H:%M:%SZ"
}

log_info() {
    printf '[%s] [INFO] %s\n' "$(ts_utc)" "$*"
}

log_pass() {
    printf '[%s] [PASS] %s\n' "$(ts_utc)" "$*"
}

log_fail() {
    printf '[%s] [FAIL] %s\n' "$(ts_utc)" "$*" >&2
}

run_step() {
    local label="$1"
    shift
    local start_s end_s elapsed_s status=0
    start_s="$(date +%s)"
    if [[ "${GITHUB_ACTIONS:-false}" == "true" ]]; then
        printf '::group::%s\n' "$label"
    fi
    log_info "Starting: $label"
    # Bash suppresses errexit inside functions used as an if condition.
    # Multi-command helpers must propagate intermediate failures explicitly.
    if "$@"; then
        end_s="$(date +%s)"
        elapsed_s="$((end_s - start_s))"
        log_pass "Completed: $label (${elapsed_s}s)"
    else
        status=$?
        end_s="$(date +%s)"
        elapsed_s="$((end_s - start_s))"
        log_fail "Failed: $label (${elapsed_s}s, exit=$status)"
    fi
    if [[ "${GITHUB_ACTIONS:-false}" == "true" ]]; then
        printf '::endgroup::\n'
    fi
    return "$status"
}

usage() {
    cat <<'USAGE'
Usage: scripts/dev.sh <command>

Commands:
  fmt       Check formatting
  lint      Run Clippy with warnings denied
  test      Run tests (nextest if installed, otherwise cargo test)
  ui        Run WebView DOM tests
  bench     Run core benchmarks and enforce all ns/op ceilings
  budgets   Check Rust architecture and DOM test files, then run bench
  docs      Build rustdoc without dependencies
  check     Run cargo check for all workspace targets
  security  Run cargo-audit and cargo-deny (both required)
  deps      Check for unused dependencies (cargo-machete)
  all       Run fmt, lint, check, Rust and UI tests, docs, budgets and link validation

Before ui or all, install the UI test dependencies from the repository root.
  npm --prefix tests/ui ci --ignore-scripts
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

run_tests() {
    if cargo nextest --version >/dev/null 2>&1; then
        cargo nextest run --workspace || return "$?"
        cargo test --doc --workspace
    else
        cargo test --workspace
    fi
}

run_ui_tests() {
    run_step "WebView DOM test files" python3 scripts/check-budgets.py ui
    run_step "WebView DOM tests" npm --prefix tests/ui test
}

run_docs() {
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
}

run_lint() {
    cargo clippy --workspace --all-targets -- -D warnings -D clippy::dbg_macro -D clippy::todo -D clippy::unimplemented -D clippy::exit
}

run_benchmark_gate() {
    cargo bench --bench core_benchmarks --locked -- --json | python3 scripts/check-budgets.py bench --input -
}

run_budgets() {
    run_step "Static architecture and DOM checks" python3 scripts/check-budgets.py static
    run_step "Core benchmark budgets" run_benchmark_gate
}

cmd="${1:-}"
case "$cmd" in
    fmt)
        need_cargo
        run_step "Formatting check" cargo fmt --all -- --check
        ;;
    lint)
        need_cargo
        run_step "Clippy lint" run_lint
        ;;
    test)
        need_cargo
        run_step "Workspace & doc tests" run_tests
        ;;
    ui)
        run_ui_tests
        ;;
    bench)
        need_cargo
        run_step "Core benchmark budgets" run_benchmark_gate
        ;;
    budgets)
        need_cargo
        run_budgets
        ;;
    docs)
        need_cargo
        run_step "Rustdoc build" run_docs
        ;;
    check)
        need_cargo
        run_step "Cargo check" cargo check --workspace --all-targets
        ;;
    security)
        need_cargo
        require_subcommand audit
        require_subcommand deny
        run_step "Cargo audit" cargo audit --deny warnings
        run_step "Cargo deny" cargo deny check
        ;;
    deps)
        need_cargo
        require_subcommand machete
        run_step "Unused dependency check" cargo machete
        ;;
    all)
        need_cargo
        run_step "Formatting check" cargo fmt --all -- --check
        run_step "Clippy lint" run_lint
        run_step "Cargo check" cargo check --workspace --all-targets
        run_step "Workspace & doc tests" run_tests
        run_ui_tests
        run_step "Rustdoc build" run_docs
        run_budgets
        run_step "Documentation link validation" python3 scripts/validate-docs.py
        ;;
    -h|--help|help)
        usage
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac
