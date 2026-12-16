## Summary

Describe the user-visible or engineering problem and the change.

## Scope

- Included:
- Not included:

## Design and implementation

Explain the approach, key alternatives, important invariants, and any architecture/database/security impact.

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] Relevant unit/integration tests
- [ ] `cargo test --doc --workspace` (when applicable)
- [ ] Docs validation
- [ ] Linux and Windows build/test coverage considered

Commands run and results:

## Risk and recovery

Describe failure modes, migration/data-loss risk, resource impact, and rollback/recovery plan.

## Documentation

- [ ] README/docs updated where behavior or architecture changed
- [ ] ADR added/updated for a consequential decision
- [ ] Release notes/changelog updated if user-visible

## AI assistance (optional but useful)

State where AI materially assisted and what the author independently reviewed/tested.

## Checklist

- [ ] Small, focused change; no unrelated refactor
- [ ] Regression test added for a bug fix
- [ ] No secrets, private URLs, downloaded payloads or generated build output
- [ ] No new dependency without justification and license/security review
- [ ] Performance claims include reproducible measurements
- [ ] Known limitations and skipped checks are disclosed
