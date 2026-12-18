# Security Policy

## Reporting a vulnerability

Please report suspected vulnerabilities privately via GitHub’s
**Report a vulnerability** flow (Security → Advisories on this repository)
rather than opening a public issue. Include affected component, version,
and reproduction steps. We aim to acknowledge within a few days; Afflux is
a solo-maintained experimental project, so fix timelines are best-effort.

## Scope notes

- The `affluxd` daemon IPC endpoint (Windows named pipe / Unix socket) is
  scoped to the current OS user; the data directory is protected by an
  exclusive OS file lock and per-connection protocol version checks.
- Per-download credentials/secrets are stored encrypted at rest
  (XChaCha20-Poly1305) — see `crates/store`. Never commit keystores,
  `keystore.properties`, or database files (all gitignored).
- Android release APKs are signed with the project key whose expected
  certificate SHA-256 fingerprint is pinned in
  `apps/android/signing-cert-sha256.txt` and verified in the release
  workflow. If a downloaded APK’s signer fingerprint differs, do not install it.
- Browser capture sends download URLs/headers to the local daemon only;
  nothing is transmitted to the project’s servers (there are none).

## Release signing & verification

| Release artifact | Current signing status | How to verify |
| --- | --- | --- |
| **Android APK** (`arm64-v8a`) | Self-signed RSA-4096 project keystore (`CN=Afflux, O=Afflux Project, C=IN`) | `apksigner verify --print-certs <apk>` matches `apps/android/signing-cert-sha256.txt`, plus `SHA256SUMS` / `gh attestation verify` |
| **Firefox extension** (`.xpi`) | Signed via Mozilla AMO (unlisted) with HTTPS `updates.json` | Mozilla signature enforced by Firefox; verify release archive via `SHA256SUMS` / `gh attestation verify` |
| **Chromium extension** | Unpackaged / manual developer load (self-signed `.crx` is not trusted outside enterprise policy) | Build locally via `pnpm build:ext` or verify source checkout |
| **Desktop installers & CLI** (`.exe`, `.msi`, `.AppImage`, `.deb`, archives) | **OS-unsigned** (Windows SmartScreen / macOS Gatekeeper warnings are expected; no self-signed Authenticode is used) | Check `SHA256SUMS` and `gh attestation verify <file> --repo rockerrishabh/afflux` |

Trusted OS code signing (SignPath / CA Authenticode) and Ed25519 self-updater manifest signing are tracked on [docs/Roadmap.md](docs/Roadmap.md).
