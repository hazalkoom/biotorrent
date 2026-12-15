# Prompt: review this diff

Review the current branch against its base. Read `AGENTS.md`, the relevant docs, affected source, call sites and tests. Do not modify files.

Review in this order:
1. Correctness and state transitions.
2. Data-loss/resume behavior and filesystem path safety.
3. Concurrency, cancellation, deadlocks, races and unbounded resource use.
4. Security/privacy and log redaction.
5. Error handling and user-visible recovery.
6. Tests, regression coverage and missing edge cases.
7. API/dependency and cross-platform compatibility.
8. Performance claims and avoidable complexity.
9. Documentation/comments.

Report only actionable findings, ordered by severity. For each: file/line, scenario, impact and suggested fix. Separate definite bugs from questions and style suggestions. Do not praise without evidence and do not invent findings.
