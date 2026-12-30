# Developer tooling and automation

## 1. Required tools

- Rust stable toolchain + Cargo (exact MSRV pinned after foundation spike).
- Git.
- Bash on Linux; Windows users may use Git Bash/WSL for the supplied shell helpers. A PowerShell equivalent can be added if Windows contributors need native shell support.
- Python 3 (standard library only for project helper scripts).
- Node.js and npm for the `ui` and `all` checks. Follow the [UI test setup](../README.md#development--testing) before running either command.
- GitHub CLI (`gh`) only for opening/pushing PRs and checking GitHub state.

## 2. Core Rust tools

| Tool | Purpose | When |
|---|---|---|
| rustfmt | Formatting | Every change / CI |
| Clippy | Lints | Every change / CI |
| rust-analyzer | IDE/LSP, symbol navigation and diagnostics | Daily development |
| cargo-nextest | Test execution | Once test suite grows; `cargo test --doc` separately |
| cargo-llvm-cov | Coverage | Weekly/CI report |
| cargo-audit | RustSec advisory scan | CI and dependency updates |
| cargo-deny | License, advisory, ban and source policy | CI |
| cargo-machete | Unused dependency detection | CI or weekly |
| cargo-mutants | Mutation testing | Scheduled/high-risk logic |
| cargo-fuzz | Fuzzing parsers and untrusted-input boundaries | Scheduled Linux/nightly |
| Criterion | Benchmarks | Only after representative workloads exist |
| cargo-dist | App release packaging | Evaluate near release milestone |

Install optional tools with `cargo install --locked <tool>` or use verified prebuilt releases. Do not assume the newest tool works with the project's chosen MSRV.

## 3. Supplied scripts

- `scripts/doctor.sh`: prints toolchain and repository environment details.
- `scripts/dev.sh`: common formatting, lint, test, docs, dependency/security and combined checks.
- `scripts/start-branch.sh`: creates a branch from an up-to-date base after checking for uncommitted work.
- `scripts/open-pr.sh`: optionally pushes and creates a draft PR; pushing/creating require explicit flags.
- `scripts/inspect.sh`: concise Git and repository inventory.
- `scripts/agent-context.py`: bounded context report for an AI agent/reviewer; does not dump the whole repository.
- `scripts/validate-docs.py`: checks internal Markdown links and required planning files.
- `scripts/worktree.sh`: list/add/remove Git worktrees safely for parallel branches/agents.
- `templates/deny.toml`, `templates/rust-toolchain.toml` and `templates/rustfmt.toml`: copy into the actual project after validating dependencies and toolchain requirements.

The repository is currently a planning pack; Cargo commands will report that a Cargo workspace is not present until implementation starts.

## 4. Useful investigation commands

```bash
# Repository inventory
rg --files
find src -maxdepth 4 -type f -print

# Search code and tests
rg -n "symbol_name|state_transition|error_variant" src tests

git log --oneline -- src/path/to/module.rs
git blame -L 20,80 src/path/to/module.rs

# Rust project structure / dependency impact
cargo metadata --no-deps --format-version 1
cargo tree -e features
cargo tree -i <crate-name>

# Full diff before PR
git diff --check
git diff --stat
git diff
```

## 5. CI local parity

Before pushing, run `scripts/dev.sh all`. On the feature branch, run the same checks as CI. If the change affects OS-specific code, run both platform builds or clearly identify the missing environment. A passing Linux build is not evidence of Windows correctness.

## 6. Scripts should remain boring

Scripts must:
- Fail loudly on command errors (`set -euo pipefail` for Bash).
- Print commands/results and avoid hidden destructive side effects.
- Never force-push, delete branches, commit, merge or rewrite history automatically.
- Require explicit flags for remote writes.
- Quote paths and arguments.
- Avoid logging tokens or private download URLs.
- Work from any subdirectory by resolving the Git root.
- Be testable with a temporary Git repository where practical.
