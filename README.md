# Afflux

A cross-platform, open-source download manager (GPL-3.0) with a crash-safe
engine: SQLite-checkpointed progress, fenced segment writers, a
`sync_data()` barrier before every commit, no-clobber atomic finalization,
and resume that survives process death — plus an optional browser handoff
and Android companion app.

> **Status:** experimental. The Rust engine, daemon, and CLI are usable;
> the browser extension and Android app are Phase 0/1 harnesses, not yet
> product surfaces. See [Roadmap](docs/Roadmap.md) for what is and isn’t done.

## Quick start (CLI + daemon)

```sh
cargo build --release -p afflux-cli
# afflux (CLI) and affluxd (daemon) land in target/release/

afflux add https://example.com/file.zip --name file.zip
afflux list --json
afflux pause 1
afflux resume 1
afflux stop            # stop the daemon (downloads pause at checkpoints)
affluxd --once         # alternative: resume everything in-process, then exit
```

The first mutating command auto-starts `affluxd` in the background (log at
`<data-dir>/affluxd.log`). Downloads continue in the daemon after the CLI
exits; `afflux pause <id>` pauses them cooperatively.

Useful flags: `--segments N`, `--limit-rate 16K|1M|1048576` (per-download),
`--sha256/--sha1/--md5/--blake3 HEX` (verified before publishing),
`--url NEW_URL` on `resume` for expired links. Daemon-wide limits via
`AFFLUX_GLOBAL_LIMIT_BPS` / `AFFLUX_CONNECTION_LIMIT_BPS`. Data lives in
`$AFFLUX_DATA_DIR` (per-OS app-data dir by default); completed files go to
`~/Downloads` by default (`$AFFLUX_DOWNLOAD_DIR`).

## Browser extension (experimental)

Firefox: Mozilla-signed unlisted build via
[AMO](https://addons.mozilla.org/) self-distribution — install flow is in
the add-on page; updates are served from
<https://rockerrishabh.github.io/afflux/updates.json> (GitHub Pages,
published from the `gh-pages` branch by the release workflow).
Chromium: load the unpacked
`extension/dist/chromium` folder in Developer Mode (`npm run build` in
`extension/` first).

The extension hands downloads to the local `affluxd` daemon via native
messaging. It pauses the browser download first and only lets the browser
cancel it after Afflux has durably recorded the job — if the daemon is
unreachable, the browser keeps its download. Known limitation: the
downloads API cannot report the HTTP method, so captures assume GET
(Phase 3 eligibility work).

## Android (experimental harness)

The Android app is a Phase 0 gate harness (transfer lifecycle, storage
capability, keystore probes), not a product UI yet. Debug builds:
`python scripts/build_android.py --mode debug` (requires JDK 21, Android
SDK/NDK, `cargo-ndk`). Release signing uses `AFFLUX_KEYSTORE_*` env vars
or gitignored `apps/android/keystore.properties`; the expected release
certificate SHA-256 fingerprint is pinned in
`apps/android/signing-cert-sha256.txt` and verified in CI releases.

## Development

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
python scripts/check_guardrails.py
```

CI pins Rust **1.100.1** and checks the declared **1.89.0** MSRV.
AFFLUX_FAILPOINT env hooks (used by the 100-kill suite) are documented in
`crates/core/src/http.rs`.

## Documentation

- [Architecture](docs/Architecture.md) — contracts, invariants, state machines
- [Roadmap](docs/Roadmap.md) — phased plan and honest status per item
- [ADRs](docs/adr/) — decision records (storage, lifecycle, signing, releases)
- [Changelog](CHANGELOG.md) · [Security](SECURITY.md)

## License

GPL-3.0-only. See [LICENSE](LICENSE).
