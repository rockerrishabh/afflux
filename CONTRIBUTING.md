# Contributing to Afflux

Thanks for your interest in contributing! Please read [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) before participating.

## License

Afflux is licensed under **`GPL-3.0-only`** ([LICENSE](LICENSE)). By submitting a contribution, you agree that your contribution is licensed under the same `GPL-3.0-only` license.

## Workflow

- Branch off `main` using short-lived branches (`feat/...`, `fix/...`, `chore/...`, `docs/...`).
- Open a pull request against `main` with a **Conventional Commits** title (e.g. `feat(ipc): add paginated list`).
- PRs are squash-merged using the PR title.
- Add a label (`enhancement`, `bug`, `documentation`, `security`, or `dependencies`) for auto-generated release notes.
- When adding a new Cargo workspace member, always use **`cargo new --vcs none`**.

## Local Checks

```powershell
cargo fmt --all --check
cargo clippy -p afflux-core --no-default-features --all-targets --locked -- -D warnings
cargo clippy --workspace --all-features --all-targets --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo deny --locked check licenses
cargo deny --locked check advisories sources
```

## Architecture

See [docs/adr/0001-architecture.md](docs/adr/0001-architecture.md).
