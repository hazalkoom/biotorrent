# Prompt: investigate before editing

Read `AGENTS.md` and the relevant docs first. Do not edit any files yet.

Investigate this task: <paste issue and acceptance criteria>

Trace the complete behavior from UI/event entry point through application/domain logic to the adapter, persistence/filesystem/network boundary and tests. Search call sites and history; inspect exact dependency APIs from the locked version. Do not read the entire repo indiscriminately.

Return:
1. Current behavior and call flow.
2. Relevant files/types/functions/tests.
3. Invariants, ownership and concurrency boundaries.
4. Failure/cancellation paths.
5. Existing implementation patterns and dependencies.
6. Proposed minimal implementation plan.
7. Tests and docs that should change.
8. Facts vs assumptions vs questions.

Do not implement until the user approves the plan or explicitly asks you to proceed.
