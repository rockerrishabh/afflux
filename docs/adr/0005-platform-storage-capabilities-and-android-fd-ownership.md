# ADR-0005: Platform Storage Capabilities and Android FD Ownership

- **Status:** Accepted (MediaStore/SAF FD `pwrite`+`sync_data` qualified on real phone; process-death URI reopen & permission-revocation recovery remain for Phase 5)

## Context
Desktop local filesystems support random-access `pwrite`, `sync_data()`, and atomic rename within a directory. Android `ParcelFileDescriptor`s returned by `ContentResolver` (`MediaStore` or arbitrary SAF document providers) vary by provider and may not support seekable writes, durable sync, or reopening after process death (`I-12`).

## Decision
1. `crates/core` accepts both filesystem paths and capability-qualified open FDs, delegating finalization (`rename` vs `MediaStore` `IS_PENDING=0` / SAF export) to the platform host.
2. **Capability-qualified Android storage:**
   - Qualify `MediaStore` (`IS_PENDING=1`) FDs on real devices during Phase 0 for seekable writes, sync, and URI reopening across process death.
   - Automatically use **app-private staging storage** followed by export copy for arbitrary SAF providers, non-seekable FDs, or whenever `MediaStore` persistence cannot be qualified.
   - Check free space before staging and exporting (accounting for ~2x temporary space), retain verified staged files until export succeeds, and recover cleanly from revoked permissions.
3. Enforce explicit FD duplication or ownership transfer across Kotlin/Rust so Kotlin never closes an FD while Rust writes.

## Alternatives Considered
- **Assume all Android FDs support random-access `.part` writes:** Risks silent truncation or `ESPIPE`/`EINVAL` failures across SAF providers.
- **Always stage on Android without qualifying `MediaStore`:** Simpler, retained as the immediate fallback if Phase 0 fails to qualify direct `MediaStore` persistence.

## Consequences
- Guarantees uniform crash-safety regardless of storage provider quirks.
- Adds staging-space accounting and an export step for SAF targets.

## Validation Requirements
- **Phase 0 Gate 7 (Observed on real phone):** Duplicated `MediaStore.Downloads` (`IS_PENDING=1`) `ParcelFileDescriptor` passed `probe_fd_capabilities` (`seekable=true, sync=true, staging=false`), and SAF `CreateDocument` wrote 1 byte via `write_all_at` (`DocumentsContract.deleteDocument` used for SAF cleanup).
- **Remaining (Phase 5):** Test URI reopening after process death, non-seekable third-party SAF providers, and recovery from revoked destination permissions across multiple devices.
