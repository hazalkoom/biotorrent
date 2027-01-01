# Issue 63 implementation plan

## Investigation

Read issue #63 and all six cross-referenced discussions, including paginated issue comments, PR reviews and inline comments, on January 1, 2027. The references are #75, #107, #122, #126, #127 and #128. No inline review comments were present.

The existing branch adds transactional metainfo ownership and magnet display metadata. Current main adds a bounded background drop importer. Their confirmation paths must be reconciled. Existing tests preserve display state after restart but do not prove verified payload resume.

Torrent commands pass from the desktop controller through its queue and network-policy checks to the torrent adapter. That adapter owns the engine and selective filesystem storage. Background metadata events require a successful SQLite acknowledgment before progress is accepted.

The locked librqbit 9.1.0 can export verified piece bits through its in-process API. It cannot accept those bits through its public add options. Its automatic JSON persistence starts torrents independently and rejects selective storage. A small documented local engine extension is needed. Keep automatic session persistence disabled.

## Work sequence

1. Run the existing persistence baseline and synchronize the two unpublished commits with origin/main. Preserve the merged drop lifecycle and all existing work.
2. Integrate durable import ownership with background preparation, retry and cleanup. Preserve existing input limits. Save resolved magnet names, sizes, file lists and selections transactionally.
3. Extend the locked engine with optional per-add verified piece bytes. Validate shape and sampled checksums correctly, falling back to its full checker. Keep engine types confined to the adapter.
4. Bind bounded resume checkpoints to task, info hash, output root, selection and file layout. Validate regular-file existence, exact lengths and timestamps before payload initialization. Invalidate the checkpoint before writing payload. Publish a fresh checkpoint only after successful quiescence. Exclude pieces requiring skipped boundary bytes that exist only in memory.
5. Add regression coverage for successful reuse, changed or missing files, truncated and enlarged data, corrupt samples, invalid checkpoints, prior errors, cancellation, selection changes and restart. Extend real process coexistence/restart and DOM coverage.
6. Independently review changes, run centralized verification and the real 50-download snapshot budget, and record exact results before publication.

## Invariants and verification

No automatic engine session restoration, queue bypass, kill-switch bypass, unchecked piece trust, new unsafe code, public tracker fixtures or unbounded cache/worker queues. Unselected files remain absent. Original imported files are never deleted. Failed writes preserve retryable UI and persisted state.

Use one absolute shared Cargo target, one compiler job, disabled incremental compilation and a 3 GiB memory cap. Run formatter, strict Clippy, all-target check, Rust integration/unit/doc tests, DOM tests, Python tests, documentation validation and benchmark budgets. Local dependency audit and LLVM coverage tools are unavailable and require the existing CI jobs.

## Draft publication status

The owner requested immediate draft publication before the remaining verification gates finish. Focused Linux Rust, engine, DOM and Python runs passed before the final Windows ownership follow-up. Formatting and documentation validation passed after that follow-up. Its six added tests have not run. A replacement-helper test still needs Windows review. Full latest-tree verification, the real 50-download desktop snapshot budget, native Windows checks and GitHub CI remain pending. Keep the PR in draft until those results are reviewed.
