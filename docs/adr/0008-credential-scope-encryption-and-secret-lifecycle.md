# ADR-0008: Credential Scope, Encryption, and Secret Lifecycle

- **Status:** Accepted (Phase 0 Gate 9 verified for desktop `keyring`, `AndroidKeyStore` + DataStore, Argon2id, AAD-bound `XChaCha20-Poly1305`, and redaction)

## Context
Authenticated downloads require storing saved logins and transient cookies/tokens across pauses, schedules, and restarts while obeying OS keychain size limits (~2.5 KB on Windows) and preventing secret leakage across redirects, logs, exports, or `yt-dlp` arguments (`I-10`).

## Decision
1. **AEAD record format:** Encrypt saved logins and per-download secrets in SQLite with `XChaCha20-Poly1305` stored as `format_version | key_id | nonce | ciphertext_and_tag`, binding AAD to `(record_id, field_type, format_version)`.
2. **Host-supplied 256-bit key:** `keyring` on desktop, Android Keystore on Android, `0600` key file on headless servers, Argon2id passphrase (random salt) in portable mode—never fall back to plaintext. Fail closed on decryption error (preserve download, prompt user).
3. **Origin isolation & lifecycle:** Isolate credential contexts per download; restrict cookies/auth headers to authorized origins across redirects; disable private-browsing capture by default; purge transient secrets on completion/removal; exclude secrets from exports/backups.
4. **Structured redaction & `yt-dlp` hygiene:** Use structured redaction across URLs (paths, queries, userinfo, fragments), headers, redirects, errors, and helper output. Pass headers via typed `--config-locations -` stdin serialization and cookies via owner-only temp files deleted on exit and startup.

## Alternatives Considered
- **Store raw cookies directly in OS keychain:** Exceeds Windows Credential Manager per-entry size limits and fails in headless/portable modes.
- **In-memory-only per-download secrets:** Breaks scheduled downloads and resumes after restart.

## Consequences
- High security at rest and across process boundaries without size-limit failures.

## Validation Requirements
- Phase 0 Gate 9: Verify master-key retrieval across targets, Argon2id portable unlock, AAD binding, fail-closed decryption, and structured log redaction.
