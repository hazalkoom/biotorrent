# Instructions for AI coding agents

These instructions apply to every AI agent, coding assistant and automated contributor working in this repository. The agent is a junior engineer operating under review, not an autonomous maintainer.

## 1. Before doing anything

1. Read this file and the closest nested `AGENTS.md` files.
2. Read `README.md`, the relevant product requirement, architecture section, ADRs and issue acceptance criteria.
3. Run `git status --short --branch`. Never overwrite, reset, stash, clean or discard work you did not create.
4. Confirm the current branch. Never work directly on `main` or `master`.
5. Run `scripts/doctor.sh` and the narrowest relevant checks. If the repository has not yet reached an executable milestone, state which checks cannot run and why.
6. Do not edit code until you have completed the investigation and written a concise plan.

## 1A. Learning-first collaboration mode

The project owner is learning Rust through this project. Default to **coach mode**, not autopilot mode:

- Explain the problem and relevant concepts in small pieces.
- Ask the owner to predict behavior or propose a function/type signature before revealing a complete solution when the task is a learning exercise.
- Give progressive hints; do not immediately paste a complete implementation if the owner has not attempted it.
- Let the owner write the implementation when they are practicing. Review it honestly and identify specific errors.
- After a feature, ask a few questions about control flow, ownership, error paths, concurrency and tests; ask one question at a time when the owner is actively learning.
- Require the owner to reproduce a small important part without looking at the original when that is the learning objective.
- Switch to implementation-agent mode only when the task explicitly asks the agent to implement the code. Even then, explain the changed design and provide a testable diff rather than hiding the work.
- Never claim the owner understands code merely because they accepted an explanation or generated implementation.

Use `templates/prompts/` for consistent investigation, coaching and review prompts.

## 2. How to read and understand existing code

Do not read the entire repository indiscriminately and do not start editing after seeing one matching function. Build a focused map:

1. Inventory tracked files with `rg --files`, `find`, and `cargo metadata --no-deps` where applicable.
2. Read root guidance, README, module documentation, relevant ADRs, and the package/module manifest.
3. Search symbols and call sites with `rg`, `git grep`, and rust-analyzer/LSP. Use `cargo tree -e features` when dependency behavior matters.
4. Trace the complete path for the target behavior: UI event → application command/use case → domain state → port/trait → adapter → filesystem/network/database → emitted event/state update.
5. Read the tests for the target behavior, neighboring tests, relevant error types, and all call sites of any function or type being changed.
6. Inspect history with `git log -- path`, `git blame`, and prior fixes when behavior is surprising or compatibility-sensitive.
7. Check whether the behavior is already implemented elsewhere. Reuse established patterns rather than introducing a parallel abstraction.
8. Record assumptions, invariants, failure paths, concurrency ownership, and the source of any external API claim.
9. Use `scripts/agent-context.py --base origin/main` as a bounded change/context report. It is not a substitute for reading the relevant source and tests.

Before editing, report: what the current code does, the affected files, the call flow, important invariants, the intended minimal change, and the tests that will prove it.

## 3. Implementation rules

- Implement the smallest vertical slice that meets the acceptance criteria.
- Keep source files small, focused, and single-purpose. Split a file when it grows beyond roughly 600–800 lines or takes on a second clear responsibility. Keep unit tests in sibling `tests.rs` files rather than growing multi-thousand-line runtime files.
- **No repetition (DRY) — reuse existing code first:** Before writing a new helper, struct, method, or object, search the codebase and reuse what already exists. Extract a shared helper when non-trivial logic repeats across modules, while keeping abstractions plain and readable.
- **Segregate traits and interfaces by responsibility:** Prefer small, cohesive port traits (for example `DownloadRepository`, `QuotaRepository`, `SettingsRepository`, `ScheduleRepository`) composed via a blanket supertrait when needed, rather than growing monolithic traits.
- Prefer readable, explicit Rust over clever abstractions, macros, premature generics or unnecessary crates.
- Keep GUI code thin. It renders view state and sends user intents; it must not perform blocking disk, database or network work.
- Keep `librqbit`, `reqwest`, SQLx and OS-specific types behind adapter boundaries. Domain/application code must not depend on engine-specific types.
- Do not introduce `unsafe` without an issue explaining why safe Rust is insufficient, a written safety argument, targeted tests, and human approval.
- Avoid `unwrap()` and `expect()` in runtime paths. They may be acceptable in tests or for a documented invariant that cannot be violated; explain the invariant.
- Do not silently swallow errors. Preserve context and classify expected user errors separately from internal failures.
- Do not hold a mutex/RwLock guard across `.await`. Keep lock scopes small. Avoid unbounded channels and unbounded task spawning.
- Do not clone large buffers or entire state snapshots without a reason. Pass IDs/handles or bounded immutable snapshots where possible.
- Never log magnet URIs, tracker URLs containing passkeys, auth tokens, cookies, full peer IPs by default, or arbitrary downloaded content.
- Treat torrent metadata, filenames, URLs, browser messages and remote API payloads as untrusted input.
- Use byte counts (`u64`) internally; convert only at UI/formatting boundaries. Do not use floating point for persisted byte counters or quota accounting.
- Do not make network behavior depend on the GUI refresh rate.
- No network activity, file deletion, remote listener exposure, or system integration should be triggered merely by opening a screen.
- Avoid feature flags and configuration options unless they have a real requirement and tests.

## 4. Dependencies and research

Before adding, removing or upgrading a dependency:

1. Search for an existing dependency that already solves the problem.
2. Check current upstream docs, release activity, license, MSRV, platform support, feature flags, transitive dependency impact and security advisories.
3. Prefer minimal feature sets; disable unused default features when practical and verified.
4. Explain why the dependency is needed and why a standard-library or existing-project solution is insufficient.
5. Update `Cargo.lock`, relevant docs and license/notice inventory.
6. Run `cargo tree -e features`, `cargo deny check`, `cargo audit` and relevant tests when available.

Never invent an API. Verify it against the exact version in `Cargo.lock` and local compiler errors/docs. If upstream documentation conflicts with the installed version, trust the locked version and record the discrepancy.

## 5. Comments and documentation

- Comments explain **why**, invariants, constraints, safety, protocol subtleties or non-obvious trade-offs. Do not narrate obvious syntax.
- Public Rust items need useful rustdoc. Include behavior, errors, cancellation, units, invariants and examples where they help.
- Keep module docs current when boundaries or data flow change.
- A TODO must include a GitHub issue reference, for example `TODO(#123): ...`. Do not leave vague TODO/FIXME comments.
- Update product/architecture/database/security docs, module docs, README architecture summaries, and ADRs in the same PR whenever files are split, traits or APIs move, or behavior and contracts change. Do not claim a feature exists before it does.
- Never add generated API documentation or a report as a substitute for a meaningful explanation.

## 6. Testing requirements

- **Plain-English issue & enhancement rule:** Every new bug report or enhancement issue must start with a plain-English summary (no technical talk).
- **Reproduce first (do not assume):** Before fixing any bug or claiming a gap exists in an enhancement, reproduce it first rather than assuming it—preferably both manually and with an automated test whenever practical.
- **Mandatory regression test for every bug fix:** Write a failing regression test that reproduces the bug *before* or alongside the fix, and verify it passes after the fix. A bug-fix PR is not ready to merge without it.
- **Minimum test bar for every new feature or behavior:** Do not stop at a single happy-path test. Every new feature/function with non-trivial logic must include:
  - at least **1 happy-path test**;
  - at least **2 edge-case / boundary tests** (for example: empty/zero/max values, invalid or malformed input, duplicate items, or state-transition boundaries);
  - at least **1 failure, cancellation, or restart/resume test** whenever network, filesystem, async tasks, or database persistence are involved.
- Add unit tests for domain rules and state transitions.
- Add adapter integration tests for network, database and filesystem behavior.
- Add property tests for parsers, range arithmetic, path normalization and quota calculations where useful.
- Test restart/resume behavior and database migrations.
- Do not make tests depend on public trackers, public torrents, or uncontrolled internet services.
- Do not use copyrighted or unlicensed real-world payloads as fixtures. Generate tiny synthetic fixtures locally.
- Run formatter, Clippy, relevant tests and documentation checks before finishing.
- Report tests not run and the reason. Never claim a test passed if it was not executed.

### Required regression coverage

- **DOM updates.** Changes to `assets/ui/*` or the snapshot or command DTOs in `src/ui/gui/dto.rs` or `src/ui/bridge.rs` must extend the `node:test` suite in `tests/ui/` and pass it locally and in CI. Check rendering and disabled controls across all transfer statuses. Simulate successive 200 ms updates and verify that focus, drafts, unsaved selections and scroll positions survive.
- **Cross-process lifecycle.** Changes to SQLite persistence, CLI launch intents, browser native messaging, the remote API or transfer engines must include integration tests for both coexistence and restart. Keep the app active while a second CLI or `--native-host` process uses the same profile. Check that existing work survives. Then test a full restart after moving or deleting the original external file, such as a synthetic `.torrent`, and verify recovery from saved state.
- **Desktop snapshot budget.** Run `bash scripts/dev.sh budgets` or `all` locally. Every branch or tag push and PR must pass the `desktop_snapshot_json` ceiling in `scripts/check-budgets.py` using 50 downloads including multi-file torrents in `benches/core_benchmarks.rs`.
- **Redacted fields.** Every UI form or API endpoint displaying a masked token, `***` or a redacted proxy URL needs its own round-trip test. Store a synthetic secret, load the redacted view, save an unrelated setting and reload the stored value. Assert that the original secret survives unchanged.

## 7. Git and pull-request behavior

- Branch from the current up-to-date `main`, using `scripts/start-branch.sh`.
- **One branch per bug fix:** Open every bug fix on its own dedicated branch (for example `fix/<issue-number>-<short-name>`) and PR rather than bundling unrelated fixes directly onto `main`.
- **Wait for CI before merging:** Never merge a PR until **all required CI checks and the SonarCloud Quality Gate** are green on the latest pushed commit.
- Use small, logical, Conventional Commit-style commits. A feature branch may contain many commits; each commit should describe one coherent step.
- Do not amend, rebase, reset, force-push, delete branches, merge PRs or push to a remote unless the task explicitly authorizes that specific action.
- A user request to implement code is not automatically permission to publish it. Use `scripts/open-pr.sh --push --create` only when explicitly authorized.
- Never commit credentials, access tokens, private torrent URLs, personal downloads, databases, logs or test payloads.
- PRs must explain the problem, approach, alternatives, tests, risks, docs changes and any AI assistance that materially affected design/implementation.
- **Plain-English PR section:** Every PR must include a `## Plain-English summary` section describing the fix in plain English with no technical talk (5–6 lines max).
- **PR update comments:** Whenever code related to an open PR is edited again after the PR is opened, add a comment on the PR summarizing what was updated.
- Do not self-approve or merge your own PR. Wait for human review when the workflow requires it.

## 7A. General reliability & self-review rules

Before opening any PR, verify these general invariants:

- **Explicit contracts:** Never silently ignore parameters, enum variants, or `Result` errors. If something is unsupported, return an explicit error or do not expose it in the API.
- **Bounded resources:** Every in-memory cache, queue, buffer, channel, and retry loop must have an explicit upper bound and clear eviction or backoff behavior.
- **Async & state-machine safety:** Guard against stale or out-of-order events overwriting paused, stopped, failed, or completed states. Never hold locks across `.await`.
- **Single source of truth for config:** When creating or rebuilding any client, worker, or adapter, construct it from a single config struct rather than passing ad-hoc subsets of settings.
- **Test every fallback path:** Any retry, downgrade, recovery, or fallback branch must have its own dedicated automated test.
- **Verify docs match behavior:** Whenever changing architecture, dependencies, UI, or user-facing behavior, update the relevant docs in the same PR.

Reject the PR if any applicable check in Section 6 lacks evidence. For example, reject these cases even when other tests pass.

- **DOM updates.** A snapshot or command change has only Rust tests, a stopped task enables Stop, or a 200 ms update resets an unsaved file selection or scroll position.
- **Cross-process lifecycle.** Tests launch both processes sequentially, use separate profiles or leave the external torrent file in place for every restart.
- **Desktop snapshot budget.** The 50-download `desktop_snapshot_json` result is missing, exceeds its ceiling or measures only serialization of an already-built snapshot.
- **Redacted fields.** A test checks the mask alone, or saving a different preference replaces stored proxy credentials with `***`.

## 8. Required completion report

Summarize:
- behavior implemented and deliberately not implemented;
- files changed and key design decisions;
- tests/checks run with exact results;
- risks, assumptions and follow-up issues;
- commands needed to reproduce verification;
- commit hashes and PR URL only when actually created.

Never claim a push, PR, release, test, benchmark or security scan succeeded unless the command/result confirms it.
