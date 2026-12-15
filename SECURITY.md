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
