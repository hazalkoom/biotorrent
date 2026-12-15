# CI/CD and release plan

## 1. Goals

- Catch formatting, compilation, lint, test, dependency and security failures before merge.
- Build on Linux and Windows x86-64 for the first supported release.
- Keep release signing and publishing separate from untrusted PR execution.
- Add ARM64 jobs only after x86-64 behavior is stable and runners/toolchains are validated.

## 2. Pull-request CI

Recommended workflow stages:

1. Checkout exact commit.
2. Install pinned stable Rust toolchain; use `Cargo.lock` and locked dependency resolution.
3. Cache Cargo registry/git/build artifacts.
4. `cargo fmt --all -- --check`.
5. `cargo clippy --workspace --all-targets -- -D warnings` (feature set chosen to avoid mutually exclusive platform features).
6. `cargo test --workspace --locked` or `cargo nextest run --workspace --locked`, plus `cargo test --doc --workspace --locked`.
7. `cargo build --workspace --locked` on Linux and Windows.
8. Build docs with `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` where practical.
9. Validate project markdown and templates.
10. Upload test logs/reports as artifacts on failure when they do not contain secrets or local paths.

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

These jobs can be scheduled; do not burden every small documentation PR with expensive fuzzing or full benchmarks.

## 6. Release pipeline

Release is tag-driven and human-approved:
1. Confirm changelog, version, migration compatibility and release notes.
2. Run full Linux/Windows test matrix.
3. Build release binaries/installers with reproducible configuration.
4. Sign Windows artifacts (certificate availability required); Linux package signing/distribution strategy decided later.
5. Generate SHA-256 checksums and SBOM/dependency inventory.
6. Generate provenance/attestation if the final supply-chain workflow supports it.
7. Publish GitHub Release with artifacts, checksums, supported platforms and known limitations.
8. Verify install, upgrade, uninstall and data preservation on clean test machines.

`cargo-dist` is a candidate for release automation, not yet selected. Validate its supported formats and installer behavior against requirements. Potential packages include Windows installer/portable archive and Linux AppImage plus distro-specific packages if maintainable. Avoid shipping many formats before support capacity exists.

## 7. Docker and Kubernetes

- Docker is optional for deterministic local HTTP fixtures, test services or build tooling. It is not required to run or package the desktop app.
- Do not put the desktop application in a container as the normal user workflow; GUI integration, file paths, torrent ports and OS handlers make that awkward.
- Kubernetes is not applicable to the initial single-user desktop product. Reconsider only if a separately scoped hosted relay/service is later created.
