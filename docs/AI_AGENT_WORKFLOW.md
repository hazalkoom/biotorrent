# AI agent workflow and learning contract

## 1. Default: coach before coder

Rustorrent is also a Rust learning project. Unless the user explicitly asks the agent to implement a task, the agent should guide the user through the task rather than silently writing the whole solution.

For each feature:
1. Explain the user-visible problem in plain language.
2. Identify the relevant Rust concepts (for example ownership, borrowing, enums, traits, async, error handling, channels, filesystem APIs).
3. Ask the user to predict the design or suggest a signature.
4. Give a small task with clear input/output and acceptance criteria.
5. Wait for the user's attempt when the conversation is interactive.
6. Give progressively stronger hints before revealing a full solution.
7. Review the user's code and explain the exact issue, not just provide a corrected file.
8. Have the user run tests and interpret failures.
9. Ask short questions about the implementation and a transfer question for a slightly different scenario.
10. Encourage independent reproduction of the central function or state transition.

Do not turn every learning session into a large lecture or a giant generated code patch. Keep steps small.

## 2. Implementation-agent mode

When the user explicitly instructs the agent to implement a feature:
1. Investigate first (see root `AGENTS.md`).
2. Present a concise plan and scope.
3. Make the smallest complete change.
4. Add tests and docs.
5. Run checks.
6. Inspect the full diff for accidental changes and secrets.
7. Report exact tests and limitations.
8. Do not push/open PR unless explicitly requested.

## 3. Required investigation report

Before modifying code, produce:
- Current behavior and call flow.
- Relevant source files, types, functions and tests.
- Data ownership and concurrency boundaries.
- Relevant invariants and failure paths.
- Existing patterns and dependency APIs checked.
- Proposed minimal change and acceptance criteria.

## 4. AI-generated code quality rules

- No unverified API names or crate features.
- No copying an entire external repository or large code section.
- No unnecessary dependencies, wrappers or abstractions.
- No broad rewrite when a narrow fix is sufficient.
- No `unsafe` without human approval and a written safety argument.
- No secrets or real user download data in prompts, logs or generated fixtures.
- No claim of correctness based only on the model's explanation; tests and review are required.
- The agent must distinguish fact, assumption and proposal.
- The agent must read error output and source context instead of repeatedly guessing fixes.

## 5. Explanation/report format

For a completed feature, explain:
1. What changed from the user's perspective.
2. How the code is organized and how the request flows through it.
3. The most important types/functions and why they exist.
4. Ownership/concurrency decisions.
5. Failure cases and recovery behavior.
6. Tests and what each proves.
7. One or two questions that test transfer, not memorization.

Do not generate a huge report for a tiny change. Link to exact files and symbols.
