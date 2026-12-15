# Contributing to Rustorrent

## Start here

Read `AGENTS.md`, `README.md`, the issue, and the relevant `docs/` pages before changing code. For AI-assisted work, follow the same rules as human contributions.

## Local setup

The project implementation has not started yet. The intended baseline is the current stable Rust toolchain, Cargo, Git, Python 3, Bash, and GitHub CLI (`gh`) for remote GitHub operations. Exact compiler MSRV and dependency versions will be selected during the foundation milestone and committed in `rust-toolchain.toml` / `Cargo.lock`.

Run:

```bash
scripts/doctor.sh
scripts/dev.sh fmt
scripts/dev.sh check
scripts/dev.sh test
scripts/validate-docs.py
```

Some commands become available only after a Cargo workspace exists.

## Branches and commits

Use `feat/<issue>-<slug>`, `fix/<issue>-<slug>`, `docs/<issue>-<slug>`, `test/<issue>-<slug>`, `refactor/<issue>-<slug>`, `build/<issue>-<slug>`, `ci/<issue>-<slug>`, or `chore/<issue>-<slug>`.

Commit subjects use `type(scope): imperative summary`, for example:

- `feat(http): persist resumable download metadata`
- `fix(torrent): reject unsafe relative file paths`
- `test(quota): cover monthly rollover`
- `docs(architecture): clarify engine adapter boundary`

Prefer several reviewable commits over one enormous commit. Keep each commit buildable where practical. Do not include unrelated formatting or generated files.

## Pull requests

Open a draft PR early when a design needs feedback. A ready-for-review PR must meet the checklist in `.github/PULL_REQUEST_TEMPLATE.md` (copy from `templates/` when initializing the repository). CI must be green; the author/agent must explain any skipped tests. Do not merge your own PR.

## Code review expectations

Review correctness, failure handling, cancellation, data loss/resume safety, path safety, resource bounds, privacy/log redaction, test quality, docs and unnecessary complexity. Performance claims require measurements and an identified workload.
