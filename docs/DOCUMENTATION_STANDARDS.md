# Documentation and comment standards

## 1. Documentation types

- `README.md`: what Rustorrent is, support status, screenshot when available, install/run, links to docs.
- PRD: observable product behavior and scope.
- TDD: module boundaries, data flow, concurrency and failure handling.
- ADRs: consequential decisions, context, alternatives, consequences and status.
- Rustdoc: public API contracts, units, errors, cancellation and invariants.
- Module docs: responsibility and dependencies, not a list of every function.
- User guide: settings, quota, remote access, browser extension and recovery behavior.
- Release notes: user-visible changes, migration behavior, platform limitations and known issues.

## 2. Comment rules

Good comments explain why the code is shaped this way, a protocol quirk, an invariant, an unsafe boundary or a cross-platform caveat. Bad comments repeat the next line in English.

Use comments to explain:
- Why a resume response is rejected and restarted.
- Why a file path is normalized/rejected.
- Why a task is cancelled in a particular order.
- Why a lock scope or buffer limit is required.
- Why a protocol field is not trusted.

Do not add comments such as `// increment counter` before `counter += 1`.

## 3. Rustdoc

Public structs/functions/enums should document:
- Purpose and expected use.
- Units (bytes vs bytes/sec; UTC vs local time).
- Error conditions.
- Cancellation/timeout semantics for async functions.
- Invariants and ownership/lifetime expectations where non-obvious.
- Examples for APIs intended for reuse.

## 4. Keeping docs accurate

A PR changing a public behavior, setting, database field, protocol capability, security boundary or module responsibility must update the matching docs. Do not document aspirational future capabilities as implemented. Mark planned features with release/roadmap status.

Use relative Markdown links inside the repo. `scripts/validate-docs.py` checks required planning docs and internal link targets; it does not replace human review or verify external URLs.
