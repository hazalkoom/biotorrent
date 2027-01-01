# Testing strategy

Testing is organized by risk and boundary. A green test suite is necessary but not sufficient; critical manual smoke tests are required before releases.

## 1. Test pyramid

### Unit tests (many, fast)

Target pure domain/application rules:
- Download state transitions and invalid transitions.
- Queue order, priorities and concurrency slots.
- Quota accounting, threshold behavior and monthly rollover.
- Rate-limit arithmetic and byte/unit formatting.
- Schedule evaluation across midnight, timezone changes and daylight-saving transitions.
- HTTP range/validator decision logic.
- File-name/path normalization and collision policy.
- Retry/backoff and error classification.
- Torrent file selection and priority mapping.

Use table-driven tests and `proptest` for arithmetic/parser/path properties. Inject clocks rather than sleeping.

### Integration tests (moderate)

Use temporary directories and local-only fixtures:
- SQLite migration from empty DB and previous schema version.
- Repository transactions, uniqueness, recovery and concurrent access behavior.
- HTTP server fixture that can return ETag, Last-Modified, Range/Content-Range, 200-on-range, 206, 416, redirects, truncated body, slow response, 429, 5xx and changed content.
- HTTP resume after process/task interruption, validator mismatch and server ignoring Range.
- Local torrent swarm with synthetic tiny payload and test-only local tracker/DHT setup where feasible. Do not depend on public trackers or uncontrolled peers.
- Torrent restart, pause/resume, selected files, priority, seed-after-completion and remove-keep/delete behavior.
- Filesystem failures: disk full simulation where practical, permissions, path traversal names, Windows reserved names and filename collisions.
- Browser native-messaging frame parser and IPC authorization.

### GUI component tests

The DOM suite has a 60-second aggregate deadline, including dependency loading, and a shared 15-second timeout for each case. Each case creates and closes its own window. The aggregate allowance covers filesystem startup latency while preserving the individual case limit.

Rust tests cover `DesktopApp` snapshots and command handling. The `node:test` suite in `tests/ui/` checks rendered content and the commands that user actions send. Run it from the repository root using the [development instructions](../README.md#development--testing).

Each test opens `assets/ui/index.html` in jsdom and executes the bundled `assets/ui/app.js`. The harness feeds synthetic desktop snapshots to `window.__biotorrentUpdate` and records commands sent through `window.ipc.postMessage`. Deliver successive snapshots synchronously to simulate the desktop's 200 ms updates without sleeps or real transfers.

- Check the card and inspector together when a transfer changes state. Checking shows checksum progress and disables Stop. Seeding shows only the upload rate. Finished hides transfer rates and ETA.
- Exercise bulk actions, removal confirmation, the context menu, keyboard shortcuts, torrent file selection and the artwork picker. Assert the target ID and payload for each command and check that disabled actions send nothing.
- Advance progress while editing Settings, Quota, search and open dialogs. Verify that focus, text selection, unsaved choices and file list scroll positions survive.
- Check that saving an unrelated network setting omits the proxy URL. Only a valid replacement or an explicit clear should send a proxy value. A display mask must never be submitted.

Use native smoke tests for visual layout, real scrolling, accessible labels, platform shortcuts and theme behavior.

Use visual snapshots for stable high-value layouts only. Review every changed snapshot; never update snapshots blindly just to make tests pass.

### End-to-end tests

Automate the real application + local fixtures on Linux and Windows:
1. Launch app with isolated app-data and download directories.
2. Add a local HTTP URL and a synthetic local torrent.
3. Verify progress and output bytes/hash.
4. Pause and resume.
5. Close/reopen and verify recovery.
6. Change global/per-task speed settings and verify observed rate envelope within a tolerance.
7. Reach quota threshold and verify warning/pause policy.
8. Exercise remove with keep-data and delete-data paths.
9. Enable LAN remote control and verify unauthorized requests are rejected.

For native OS integration and browser extension, use platform-specific smoke tests; keep the main CI E2E suite deterministic.

## 2. Regression policy

Every bug fix must:
1. Describe the original observable failure.
2. Add a test that fails before the fix where practical.
3. Fix the narrow cause.
4. Keep the test permanently unless it is demonstrably redundant.
5. Mention the regression test in the PR.

Critical regressions: corrupted resume, incorrect range append, path traversal, data deletion, quota overrun policy, leaked remote access, unbounded resource use and lost DB state.

## 3. Security testing

- Fuzz `.torrent` bencode parser boundary if app code parses any input itself; otherwise fuzz our validation/conversion boundary and upstream adapter integration.
- Fuzz magnet URI parsing and browser/remote JSON message parsers.
- Test path traversal (`../`, absolute paths, drive prefixes, UNC paths, reserved device names, Unicode normalization, symlink/race cases).
- Test remote API auth bypass, token revocation, request-size limits, origin/CORS policy and unsafe URL schemes.
- Test secret redaction in structured logs and crash reports.
- Run `cargo audit`, `cargo deny`, CodeQL and dependency update checks.
- Threat-model new network listeners and OS integration.

## 4. Performance tests

Establish repeatable workloads and record environment/hardware:
- Idle app open for 5 minutes; measure CPU/RSS and wakeups if available.
- One HTTP stream at controlled fixture rate.
- Multiple HTTP downloads at configured concurrency.
- A small controlled torrent swarm with known payload size and peer count.
- Many queued tasks with few active transfers.
- Large torrent metadata/file lists.
- Frequent progress updates and large peer list to measure GUI responsiveness.
- Resume DB checkpoint overhead and shutdown/restart time.
- Release binary/installer size and cold startup.

Use Criterion for isolated algorithms and scripted end-to-end measurements for actual transfers. Do not compare numbers from different machines as if directly comparable. Store benchmark environment and baseline; investigate material regressions, but avoid flaky hard thresholds until enough stable measurements exist.

## 5. Tools

- `cargo test` initially; `cargo-nextest` for faster/reliable orchestration when the test suite grows. Nextest does not run doctests; run `cargo test --doc` separately.
- `tempfile` for isolated filesystem tests.
- `proptest` for properties.
- `DesktopApp` IPC tests for command handling and state snapshots.
- `bash scripts/dev.sh ui` for DOM tests. The combined `bash scripts/dev.sh all` check runs them too.
- `cargo-llvm-cov` for coverage reports.
- `cargo-mutants` for mutation testing of high-risk pure logic.
- `cargo-fuzz` for parser and boundary fuzzing on supported Unix-like CI/nightly jobs.
- Criterion for microbenchmarks.

## 6. Merge gates

At minimum: formatter, Clippy with warnings denied, unit/integration tests, docs build, dependency/security checks. Feature PRs affecting platform code must compile/test on both Linux and Windows. Release candidates must pass cross-platform smoke tests and manual review of file association, tray, notifications, installer/uninstaller and browser native messaging where included.

### Executed tests and coverage publication

CI runs workspace unit, integration and documentation tests on Linux, Windows and macOS. The compiled-binary suite in `tests/cli_smoke.rs` uses isolated profiles, bounded output and a ten-second process deadline. It exercises summary and manifest modes, invalid CLI input, offline native messaging and recovery on the next desktop open.

The [handoff tests](../tests/cli_smoke/handoff.rs) run compiled secondary processes against a headless desktop controller using the same profile. They check that links appear in the live queue, a local file opens a preview, active rows avoid recovery and a loopback HTTP transfer finishes across a browser submission. Run `cargo test --locked --test cli_smoke --test os_integration` to cover handoff and handler registration. Native smoke tests still need to check window activation, file associations, autostart and the installed browser extension on each platform that supports them.

The same native host stays alive across desktop startup and shutdown in the lifecycle suite. A confirmed local torrent remains queued across shutdown and restart after its external source is deleted. The test checks the saved task and selected file indices. The [torrent restart tests](../tests/cli_smoke/torrent_resume.rs) also keep the desktop active while a compiled native host uses the same profile, then delete the original metainfo before starting a fresh desktop. Synthetic partial payload cases cover checkpoint reuse and regular verification after modification or truncation, preserving the selected file and leaving the skipped file absent. Handoff adapter tests cover malformed frames, capability and greeting mismatches, lost replies, listener cancellation and the single outstanding request limit.

The existing WebView job runs every discovered JavaScript test module once with Node's V8 coverage enabled. The harness gives the actual bundled frontend its source filename through jsdom's VM context. This keeps coverage attributed to `assets/ui/app.js`. Browser-extension tests execute the unchanged background script with synthetic Chromium and Firefox APIs. They cover menu registration, explicit user actions, rejected schemes and callback, promise and synchronous transport failures.

The LLVM job also runs all discovered Python script tests with coverage.py 7.18.1, a test-only Apache-2.0 tool. Subprocess collection and combination include CLI tests that execute Python in child processes. Copied shell fixtures and PowerShell are exercised by their existing tests and platform gates, and are outside the Python and JavaScript coverage measurements. Stable Rust documentation tests execute in the workspace test jobs and are outside the LLVM line report.

The same LLVM job downloads the JavaScript report and uploads the three LCOV reports together to Codecov using GitHub OIDC. Only that job has `id-token: write` permission. No upload secret is committed. Missing reports, missing executed production sources and uploader errors fail the job. The existing Rust 50% line floor remains enforced. Codecov tracks the combined project baseline with a one-percentage-point tolerance and a 60% changed-line target. The initial project comparison requires a successful default-branch upload. All referenced actions are pinned to immutable commits.

Run the additional local checks from the repository root.

```bash
mkdir -p coverage
python3 -m venv /tmp/biotorrent-coverage
/tmp/biotorrent-coverage/bin/python -m pip install coverage==7.18.1
/tmp/biotorrent-coverage/bin/python -m coverage erase
/tmp/biotorrent-coverage/bin/python -m coverage run -m unittest discover -s scripts -p 'test_*.py'
/tmp/biotorrent-coverage/bin/python -m coverage combine
/tmp/biotorrent-coverage/bin/python -m coverage lcov
npm --prefix tests/ui ci --ignore-scripts
npm --prefix tests/ui run coverage
python3 scripts/check_coverage.py coverage/python.lcov coverage/javascript.lcov \
  --require-source scripts/agent-context.py --require-source assets/ui/app.js \
  --require-source browser-extension/src/background.js
```

The [December 30 coverage audit](TEST_COVERAGE_AUDIT.md) records the added cases and the remaining issue-linked gaps. Coverage percentages describe measured execution and do not establish correctness, security or complete real-user lifecycle coverage.

### WebView progress regressions

Install the locked development-only DOM packages with `npm --prefix tests/ui ci --ignore-scripts` and run `npm --prefix tests/ui test`. The node:test suite executes the embedded frontend against jsdom with external resource loading disabled. Repeated full snapshots and compact progress patches exercise drafts, focus, cursor selection, file scrolling, stable controls, proxy saves, listener transitions and one-shot clipboard behavior. The tests use synthetic data and close each window after execution. A single suite entry discovers test modules and loads shared DOM dependencies once, avoiding repeated startup on slow filesystems while preserving the 15-second timeout. Custom speed validation uses the same DOM harness for both download and upload commands, retaining the 40 input/command cases introduced in #96. jsdom does not verify native WebView layout, OS focus behavior or real network transfers.

The [progress tests](../tests/ui/progress.test.mjs) cover a magnet's empty inspector becoming a resolved name, size and file list, then restored choices across all seven transfer statuses. They exercise verification error snapshots and alternate full snapshots with compact file updates on the simulated 200 ms cadence while preserving the add draft, pending preview choices, focus and scroll positions. Sanitization and SQLite persistence are represented by controller snapshots in these DOM cases and need their separate Rust coverage.

Rust tests in `ui::gui::live_updates` compare compact metrics with full snapshots, coalesce sparse file samples, exercise terminal and visibility changes, and force delivery failure and recovery. The baseline retains scalar metadata and a single replaced progress vector per sampled torrent during a drain. Local checks run one build job with 4 GiB RAM, 256 MiB swap and 96 tasks. The DOM and script checks run with 1 GiB RAM, no swap and 64 tasks. These are local investigation limits, not application requirements.

Linux and Windows native smoke tests must still check focus, menus, file scrolling, clipboard handling and graphics during a local synthetic transfer.

### Torrent import and resume regressions

The controller import tests exercise shared background preparation for dropped, pasted and opened files, confirmation failures with retained choices, cancellation and SQLite restart with owned metadata. The [checkpoint unit tests](../src/adapters/torrent/resume.rs) cover identity, layout, selection and bounds validation. The [adapter tests](../tests/torrent_adapter.rs) cover clean pause and consumption, missing, modified, truncated and enlarged payloads, malformed checkpoints, failed invalidation and failed payload initialization. Storage recovery tests check that a prior payload write failure prevents checkpoint publication and that resume and duplicate add reconstruct the stale engine tracker before full verification. All fixtures are generated locally.

Run the focused suites from the repository root.

```bash
cargo test --locked --lib durable_drop_confirmation -- --test-threads=1
cargo test --locked --lib adapters::torrent::resume::tests -- --test-threads=1
cargo test --locked --test torrent_adapter checkpoint -- --test-threads=1
cargo test --locked --test cli_smoke torrent_resume:: -- --test-threads=1
node tests/ui/progress.test.mjs
bash scripts/dev.sh engine
```

The `engine` command checks provenance, runs `rustfmt --check` on the three changed upstream source files and executes the focused `verified_piece_resume_tests` with `rust-tls,disable-upload`. The `test` and `all` commands and the CI platform quality jobs invoke these checks too. The engine tests use the preserved `vendor/librqbit/Cargo.lock` with `--locked`. This separate development test graph can resolve different transitive versions from the application's root `Cargo.lock`, so application integration tests remain necessary.

The local engine tests cover bitmap shape, sampled checksum mismatch, read errors and prior-error retries. Deterministic barriers exercise Pause during sampled reads, interrupted fallback consuming supplied bits once and initialization result publication. The [patch notes](../vendor/librqbit/BIOTORRENT_PATCH.md) describe the changes and attribution. These commands and coverage descriptions do not record a passing result for the current implementation. Final verification remains pending. Platform smoke tests still need to exercise native WebView delivery and filesystem identity handling.

### Runtime benchmark budgets

Run `bash scripts/dev.sh budgets` for the local gate. To keep the raw measurements and reproduce the CI benchmark check, run the following commands from the repository root.

```bash
cargo bench --locked --bench core_benchmarks -- --json > bench-results.json
python3 scripts/check-budgets.py bench --input bench-results.json --summary-out bench-summary.md
python3 -m unittest scripts.test_check_budgets
```

The local, pull request and weekly checks use the same registry in `scripts/check-budgets.py`. Each required average must be finite, nonnegative and at or below its ceiling. The harness warms up each case before timing. These workloads use synthetic data without network transfers or a native window.

| Benchmark | Work per operation | Local average | Ceiling |
| --- | --- | ---: | ---: |
| `serialize_desktop_snapshot` | Serialize four prebuilt torrent cards with 512 files | 390 µs | 2 ms |
| `desktop_snapshot_json` | Build and serialize 10 active torrents with 128 files each, 40 queued HTTP tasks, two schedules, 40 speed samples and file, peer and upload telemetry | 1.38 ms | 5 ms |
| `ipc_command_roundtrip` | Parse a priority command, alternate high and low priority and serialize the updated ten-task bridge state | 62.2 µs | 150 µs |
| `sqlite_persist_batch` | Apply four HTTP progress events and persist all four records and aggregate quota in a temporary WAL database | 195 µs | 10 ms |
| `selective_storage_io` | Write and read 16 KiB at offset 16 KiB, cache two adjacent skipped chunks and check covered and one-byte-overrun reads | 5.29 µs | 25 µs |
| `artwork_match_and_fallback_svg` | Score a normalized title match and render an escaped SVG | 1.59 µs | 10 µs |

The December 30, 2026 reference run used an optimized build on Linux with a Ryzen 5 3400G and a memory-backed `/tmp`. The 5 ms snapshot ceiling represents 2.5% of a 200 ms interval. This measures full snapshot construction and serialization, excluding WebView delivery and compact progress ticks. The SQLite case includes the application's individual writes per checkpoint. Setup and reopen verification are outside the timer.

Record the temporary filesystem when comparing results. With `TMPDIR` on an external NTFS volume, two runs took 213–234 ms per SQLite batch and 120–177 µs per storage operation, exceeding both limits. Compare like filesystems and review repeated CI measurements before adjusting these ceilings.

### Desktop drop regressions

Run `node tests/ui/drop.test.mjs` for focused DOM assertions and `bash scripts/dev.sh ui` for the complete suite. The drop module covers overlay lifecycle, navigation prevention, files with duplicate URI representations, HTTP(S), magnets, local file URIs, malformed input, size boundaries, read failures and Escape cancellation. It also exercises successive full and compact updates with every transfer status while retaining focus, drafts, file selections and scroll positions. The static UI gate requires this module to remain present.

Run `cargo test --locked --lib drop -- --test-threads=1` for controller and import-worker coverage. Synthetic metadata exercises independent IPC bounds, extension and scheme validation, unique managed paths, regular-file reads, storage errors, preview ownership, both cancellation timings, disconnection, shutdown and SQLite reopen with saved file selection. No public trackers or payloads are used.

Run `cargo test --locked --test cli_smoke desktop_drop:: -- --test-threads=1` for both file-URI and byte-import process tests. A separate headless desktop process retains ownership while the compiled native host submits a request into the same profile. Existing synthetic active rows survive that request. The parent removes the original torrent file before launching a fresh desktop process, which verifies the managed metadata, selected file and saved tasks. An ignored helper entry point is invoked explicitly by these tests.

These tests exercise DOM behavior and the headless controller. Native Windows WebView2 and Linux Wayland compositor delivery still require platform smoke evidence. Cross-platform compilation and headless tests alone do not establish that a particular desktop drag source delivers the expected MIME representations.
