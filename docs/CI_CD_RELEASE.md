# CI/CD and release plan

## 1. Goals

- Catch formatting, compilation, lint, test, dependency and security failures before merge.
- Build on Linux and Windows x86-64 for the first supported release.
- Keep release signing and publishing separate from untrusted PR execution.
- Add ARM64 jobs only after x86-64 behavior is stable and runners/toolchains are validated.

## 2. Pull-request CI

Every branch or tag push and pull request runs the WebView DOM tests and core benchmark budgets in `.github/workflows/ci.yml`. Pull requests, pushes to `main` and manual runs also run the full matrix, supply-chain checks and coverage publication. A push to an open PR runs the two gates on the branch commit and again on the PR merge commit.

1. Checkout exact commit.
2. Install pinned stable Rust toolchain; use `Cargo.lock` and locked dependency resolution.
3. Cache Cargo registry/git/build artifacts.
4. `cargo fmt --all -- --check` (Linux).
5. `cargo clippy --workspace --all-targets --locked -- -D warnings` (strict lints).
6. `cargo test --workspace --locked` runs unit, integration, compiled-binary lifecycle and doc tests. Linux also runs the [native WebView smoke test](TESTING_STRATEGY.md#executed-tests-and-coverage-publication) on a private Xvfb display.
7. `python3 -m unittest discover -s scripts -p "test_*.py"` and `--print-firefox-manifest` / `--native-host` smoke checks.
8. `cargo build --workspace --locked` on Linux, Windows, and macOS.
9. Build docs with `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked`.
10. Validate project markdown (`python3 scripts/validate-docs.py`) and static architecture budgets (`python3 scripts/check-budgets.py static`).
11. **Benchmark budget gate:** `cargo bench --bench core_benchmarks --locked -- --json > bench-results.json` followed by `python3 scripts/check-budgets.py bench --input bench-results.json --summary-out bench-summary.md` (no `tee` pipeline masking failures; raw JSON + summary archived as artifacts).
12. **Coverage baseline:** `cargo llvm-cov --workspace --locked --lcov --output-path lcov.info` with a minimum `50.0%` line-coverage floor.

The **WebView DOM tests** job checks that required test files exist, checks JavaScript syntax, installs locked dependencies and runs the [DOM suite](TESTING_STRATEGY.md#gui-component-tests) once with coverage. Each `*.test.mjs` module must register at least one case through `harness.mjs`. Keep the required file list in `scripts/check-budgets.py` current when adding or renaming DOM modules. Locally, `bash scripts/dev.sh ui` checks the files and runs the suite without coverage.

The local `bench`, `budgets` and `all` commands enforce the same benchmark ceilings as CI. A failed benchmark process or a missing, invalid or over-budget result fails the check. Reviewers verify that the 50-download `desktop_snapshot_json` fixture still exercises full snapshot construction. They also check the PR's test evidence for new UI behavior, cross-process recovery and redacted fields against [the review rules](../AGENTS.md#required-regression-coverage).

```bash
cargo fmt --all -- --check
python3 -m unittest discover -s scripts -p "test_*.py"
for f in assets/ui/*.js; do node --check "$f"; done
node --check browser-extension/src/background.js
npm --prefix tests/ui ci --ignore-scripts
bash scripts/dev.sh all
```

Initial matrix: `ubuntu-latest` and `windows-latest`, x86-64. Do not claim ARM64 support based only on Linux cross-compilation; test real native runners or reliable target environments before release.

## 3. Security workflow

Run separately from basic CI where appropriate:
- `cargo audit` on the committed lockfile.
- `cargo deny check` for advisories, licenses, bans and sources.
- CodeQL for Rust and GitHub Actions workflows.
- Dependabot updates for Cargo and GitHub Actions.
- Secret scanning and push protection if available on the repository plan.
- Optional `cargo machete` for unused dependencies.

Do not auto-merge security/dependency PRs without tests and compatibility review. A vulnerability in a transitive dependency may require a feature change or upstream fix, not blind lockfile churn.

## 4. Workflow security

- Use least-privilege `permissions` per workflow/job.
- Pin third-party Actions to verified full-length commit SHAs in production workflows. Use Dependabot to track tag releases and update SHAs.
- Do not use `pull_request_target` to check out and execute untrusted PR code with write credentials.
- Do not expose signing keys, release tokens or repository secrets to fork PRs.
- Use protected GitHub Environments for release credentials and require human approval where supported.
- Limit artifact retention and avoid uploading downloaded content or sensitive logs.

The supplied YAML files under `templates/workflows/` are starter templates. Review action versions and convert action references to verified full commit SHAs before enabling them in the actual repository.

## 5. Nightly/weekly jobs

- Full coverage report (`cargo llvm-cov`).
- Longer integration test suite with local torrent swarm.
- Fuzzing on Linux/nightly for parsers and input boundaries.
- Mutation testing for selected core state/quotas/path logic (not every PR).
- Performance benchmark trend report; alert on large changes for stable benchmarks.
- Dependency/license inventory and unused dependency checks.

Schedule extended performance runs and fuzzing separately. The core benchmark ceilings still apply to every PR.

## 6. Release pipeline

The Linux and Windows packaging scripts stage the `biotorrent` executable reported by the current Cargo build. Both ZIPs, the desktop entry, the portable handler generator and the Windows installer use that staged copy. A custom `CARGO_TARGET_DIR` can contain spaces. Packaging stops before staging if Cargo reports no matching executable, multiple matches, or a missing or empty file.

Run `python3 -m unittest discover -s scripts -p 'test_package_*_target.py'` on Linux with Cargo and PowerShell (`pwsh`) to check both scripts against isolated build directories.

Releases require human approval and a version tag.

The tag workflow requires one ZIP and a checksum manifest from each of the Linux and Windows packaging jobs. If Inno Setup is available, it also attaches the Windows installer. A ZIP-only Windows build can be published with either changelog notes or generated notes. Run `python3 -B scripts/test_release_assets.py` to exercise the publication step offline with synthetic artifacts and a recording GitHub CLI stub.
1. Confirm changelog, version, migration compatibility and release notes.
2. Run full Linux/Windows test matrix.
3. Build release binaries/installers with reproducible configuration.
4. Sign Windows artifacts (certificate availability required); Linux package signing/distribution strategy decided later.
5. Generate SHA-256 checksums and SBOM/dependency inventory.
6. Generate provenance/attestation if the final supply-chain workflow supports it.
7. Publish GitHub Release with artifacts, checksums, supported platforms and known limitations.
8. Verify install, upgrade, uninstall and data preservation on clean test machines.

`scripts/package-windows.ps1` runs `scripts/test-portable-windows.ps1` on the finished ZIP. Windows PR CI also runs this test against the release executable and shipped generator. It extracts to a different path with spaces and Unicode, verifies that the archive contains no prebuilt registration file, and checks both generated handler commands without importing them.

`cargo-dist` is a candidate for release automation, not yet selected. Validate its supported formats and installer behavior against requirements. Potential packages include Windows installer/portable archive and Linux AppImage plus distro-specific packages if maintainable. Avoid shipping many formats before support capacity exists.

### Windows package checks

Run `scripts/package-windows.ps1` from the repository root. It clears the previous Windows checksum manifest before reading Cargo metadata. Any native command failure stops packaging. Before looking for Inno Setup, the script removes the previous installer for the current version. If `ISCC.exe` is available, it must produce a new, nonempty installer. Otherwise `dist/SHA256SUMS-windows.txt` lists only the ZIP.

On Linux with PowerShell 7 (`pwsh`) on `PATH`, run `python3 -m unittest -v scripts/test_package_windows_exit.py`. The tests use synthetic native commands in temporary directories and verify the packaged bytes and checksums. Release candidates still need a native Windows installer smoke test.

## 7. Docker and Kubernetes

- Docker is optional for deterministic local HTTP fixtures, test services or build tooling. It is not required to run or package the desktop app.
- Do not put the desktop application in a container as the normal user workflow; GUI integration, file paths, torrent ports and OS handlers make that awkward.
- Kubernetes is not applicable to the initial single-user desktop product. Reconsider only if a separately scoped hosted relay/service is later created.
