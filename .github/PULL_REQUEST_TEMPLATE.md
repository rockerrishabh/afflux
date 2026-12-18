## Summary

Describe what this pull request changes and why.

## Checklist

- [ ] Changes follow the workspace boundaries and `<= 1,000` line production-file guardrail (`cargo xtask check-guardrails`).
- [ ] Formatting and lints pass (`pnpm fmt:check`, `pnpm lint`, `pnpm check:js`).
- [ ] Tests pass for affected crates/apps (`cargo test --workspace --exclude afflux-desktop`, plus desktop/extension/Android checks if touched).
- [ ] Any new dependencies remain `GPL-3.0-only` compatible (`cargo deny check`).
- [ ] If transfer state, HTTP validation, segment fencing, finalization, secrets, or browser handoff changed, invariants `I-01`..`I-15` in `docs/Architecture.md` are preserved and tested.
