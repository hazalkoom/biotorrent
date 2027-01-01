## Plain-English summary

Describe the fix in plain English with no technical talk (5–6 lines max).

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

For each applicable rule, name the tests or report the measurement below. Explain any rule marked N/A.

- [ ] UI or snapshot/command changes extend and pass the DOM suite for every status, disabled controls and preserved focus, drafts, selections and scrolling across 200 ms ticks.
- [ ] Persistence, launch, native messaging, remote API or transfer changes test an active app with a second CLI or `--native-host` process and a full restart after moving or deleting the external source.
- [ ] `desktop_snapshot_json` passes its ceiling locally and in CI with 50 downloads including multi-file torrents.
- [ ] Each form or endpoint showing a redacted secret has a round-trip test proving that an unrelated save preserves the stored secret.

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

- [ ] Small, focused change on its own branch (one branch per bug fix)
- [ ] Regression test added for a bug fix (fails before fix, passes after)
- [ ] New behavior meets minimum test bar (1 happy path + 2 edge/boundary cases + 1 failure/cancel/restart test where applicable)
- [ ] All required CI checks and SonarCloud Quality Gate pass before merging
- [ ] No secrets, private URLs, downloaded payloads or generated build output
- [ ] No new dependency without justification and license/security review
- [ ] Performance claims include reproducible measurements
- [ ] Known limitations and skipped checks are disclosed
