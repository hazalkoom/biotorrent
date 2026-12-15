#!/usr/bin/env bash
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
cd "$ROOT"

check_bin() {
    local label="$1" command_name="$2"
    if command -v "$command_name" >/dev/null 2>&1; then
        printf 'FOUND  %-16s %s\n' "$label" "$(command -v "$command_name")"
    else
        printf 'MISS   %-16s (not installed)\n' "$label"
    fi
}

printf 'Rustorrent developer environment\nRepository: %s\n\n' "$ROOT"
for pair in 'rustc rustc' 'cargo cargo' 'rustfmt rustfmt' 'git git' 'python3 python3' 'bash bash' 'gh gh' 'rg rg'; do
    # shellcheck disable=SC2086
    check_bin $pair
done
printf '\nVersions:\n'
for tool in rustc cargo git python3 gh; do
    if command -v "$tool" >/dev/null 2>&1; then
        "$tool" --version 2>/dev/null | head -n 1 || true
    fi
done
if command -v cargo >/dev/null 2>&1; then
    for sub in clippy nextest llvm-cov audit deny machete mutants fuzz; do
        if cargo "$sub" --version >/dev/null 2>&1; then
            printf 'FOUND  cargo %s\n' "$sub"
        else
            printf 'MISS   cargo %s (optional at this stage)\n' "$sub"
        fi
    done
fi
if [[ -f Cargo.toml ]]; then
    printf '\nCargo workspace: present\n'
else
    printf '\nCargo workspace: not created yet (planning pack only)\n'
fi
