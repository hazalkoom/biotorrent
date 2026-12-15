# Git, branches, commits and pull-request workflow

## 1. Branching model

Use short-lived feature branches based on `main`; no long-lived develop branch.

Branch names:

- `feat/<issue>-<slug>`
- `fix/<issue>-<slug>`
- `docs/<issue>-<slug>`
- `test/<issue>-<slug>`
- `refactor/<issue>-<slug>`
- `perf/<issue>-<slug>`
- `build/<issue>-<slug>`
- `ci/<issue>-<slug>`
- `chore/<issue>-<slug>`

Use `scripts/start-branch.sh <type> <slug> [issue-number]`. The script checks for a clean worktree and refuses to start from the protected branch. It fetches the remote base when available but does not delete or rewrite user work.

## 2. Commit conventions

Use Conventional Commit-like subjects:

`type(scope): imperative summary`

Types: `feat`, `fix`, `docs`, `test`, `refactor`, `perf`, `build`, `ci`, `chore`, `security`.

Rules:
- One coherent logical change per commit.
- Explain why in the body when the subject is insufficient.
- Keep commits small enough to review and bisect.
- Prefer each commit to compile and pass the narrow relevant tests.
- Do not bundle unrelated formatting, dependency updates or generated artifacts.
- Include issue references (`Closes #123`) in the PR description, not every commit unless useful.

The project intentionally allows multiple meaningful commits in one PR. Configure GitHub to use **rebase and merge** if preserving individual commits is desired; do not squash by default without an explicit project decision.

## 3. Issue-first planning

Each implementation issue should include:
- Context/problem.
- Expected user behavior.
- Scope and explicit non-goals.
- Acceptance criteria.
- Relevant architecture/data/security implications.
- Test plan.
- Documentation impact.
- Dependencies/blockers.

Split big features into vertical slices with independently testable acceptance criteria.

## 4. PR lifecycle

1. Open issue and create branch.
2. Agent investigates current code and writes a plan before edits.
3. Implement in small commits; run narrow tests after each meaningful step.
4. Before PR: inspect full diff, check for secrets, run `scripts/dev.sh all` and docs validation.
5. Push and open a draft PR only when explicitly authorized, using `scripts/open-pr.sh --push --create`.
6. CI runs Linux/Windows checks, tests and security checks.
7. Author responds to review and updates branch with normal commits; no force-push unless a human explicitly requests it.
8. Mark ready only after acceptance criteria, docs and tests are satisfied.
9. Human reviewer approves and merges. Agents must not merge their own PRs.
10. Delete branch after merge according to GitHub policy.

## 5. PR size and multiple branches

- Prefer one coherent feature per PR, not one PR per file.
- Use dependent branches only when a follow-up truly depends on an unmerged foundation. Document the dependency and base PR.
- Avoid multiple agents editing the same files concurrently. Assign disjoint modules or serialize work.
- Before starting a second branch, ensure the working tree is clean and the first branch's work is committed. Do not stash automatically.
- Keep a maximum of one active branch per agent/worktree unless separate Git worktrees are intentionally configured.
- For parallel work, use `git worktree add` with a distinct directory per branch; never share one worktree between agents.

## 6. GitHub protections

When a GitHub repo exists:
- Protect `main`; require PRs, required CI checks and at least one human review when feasible.
- Block force pushes and branch deletion on `main`.
- Require linear history if rebase-and-merge is chosen.
- Restrict workflow permissions to read-only by default.
- Keep release permissions in a separate workflow/environment.
- Use CODEOWNERS for security, database migrations and release workflows when there are maintainers to assign.

## 7. PR checklist

- [ ] Problem and intended behavior are clear.
- [ ] Scope is limited; no unrelated refactor.
- [ ] Acceptance criteria are met.
- [ ] Tests cover success, error and cancellation paths as appropriate.
- [ ] Regression test added for a bug fix.
- [ ] `cargo fmt`, Clippy and relevant tests pass.
- [ ] Docs/ADR/database migration updated where applicable.
- [ ] Security/privacy and resource bounds reviewed.
- [ ] No secrets, user data, downloaded payloads or generated build artifacts.
- [ ] Performance claims include reproducible measurements.
- [ ] Limitations and skipped checks are reported.
