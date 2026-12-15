# ADR-0010: Signed Updates, Key Rotation, and Rollback

- **Status:** Accepted (Phase 0 Gate 10 verified: AMO unlisted `.xpi` installed in Firefox, Android RSA-4096 `apksigner`, `crates/updater` Ed25519 + anti-downgrade tests)

## Context
Afflux distributes outside app/extension stores across desktop installers, Windows portable archives, Linux packages, Android per-ABI APKs, Firefox `.xpi`, and `yt-dlp` binaries. Rejecting all remote downgrades while allowing recovery from a broken `yt-dlp` update requires explicit separation of trust rules.

## Decision
1. **Hosting & channels:** GitHub Releases is the sole release host through v1.0 with separate `stable` and `prerelease` channels and no embedded GitHub API tokens.
2. **Authenticated manifests:** Beyond Tauri's artifact signatures, verify signed update manifests containing format version, `key_id` (for key rotation), channel, platform/CPU arch, minimum compatible app version, monotonic release sequence, and artifact SHA-256 hashes using embedded trusted public keys.
3. **Separate keys & offline backups:** Maintain separate signing keys for desktop updates, Android APK signing, and helper verification, with offline key backups.
4. **Downgrade protection vs bounded local rollback:** Reject any remote update older than the installed sequence/version. For `yt-dlp`, authorize bounded rollback **only** to a locally retained, previously verified last-known-good binary if the newly updated binary fails post-update health checks.
5. **Platform updaters:** Dedicated staged replacement updater for Windows portable (with failure rollback); Android per-ABI APK verification + `PackageInstaller` approval flow; permanent HTTPS `updates.json` for Firefox.

## Alternatives Considered
- **Rely solely on HTTPS transport or Tauri artifact signatures:** Insufficient for portable builds, Android APKs, and downgrade/channel-confusion protection.

## Consequences
- Prevents replay, cross-channel substitution, and malicious downgrades while preserving safe recovery from broken `yt-dlp` updates.

## Validation Requirements
- Phase 0 Gate 10 & Phase 6: Verify manifest rejection on tampered signatures, mismatched arch/channel, and remote downgrade attempts, plus `yt-dlp` health-check rollback.
