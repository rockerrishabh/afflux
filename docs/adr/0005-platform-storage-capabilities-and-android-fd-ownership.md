# ADR-0005: Platform Storage Capabilities and Android FD Ownership

- **Status:** Accepted (MediaStore/SAF FD `pwrite`+`sync_data`, persisted-URI reopen across process death, and grant-revocation → staging-fallback recovery qualified on real phone; non-seekable third-party providers & multi-device remain for Phase 5)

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
- **Phase 0 Gate 7 (Observed on real phone):** Duplicated `MediaStore.Downloads` (`IS_PENDING=1`) `ParcelFileDescriptor` passed `probe_fd_capabilities` (`seekable=true, sync=true, staging=false`), and SAF `CreateDocument` wrote 1 byte via `write_all_at` (`DocumentsContract.deleteDocument` used for SAF cleanup). **2026-12-15 (Motorola Edge 30 Pro):** a persisted SAF URI (`content://com.android.providers.downloads.documents/document/4507`, saved to `gate7-saf-uri.txt` at 15:39) reopened with `seekable=true, sync=true, staging=false` in a brand-new process (PID 15115) after repeated swipe-away kills of earlier processes (23782→10489→11390→12180→14331), proving the persistable URI grant + saved-URI file survive process death. Deleting the underlying file in Files did **not** revoke access on this provider: reopening `"rw"` recreated it (new MediaStore row `_id` 1000886053→1000886056, CREATE event) and the probe passed. True revocation via `releasePersistableUriPermission` + reopen instead failed with `SecurityException: Permission Denial opening provider …DownloadStorageProvider … requires ACTION_OPEN_DOCUMENT`, and the harness recovery path reported `state=Waiting for storage permission` + `app-staging fallback=ready` (PID 27790).
- **Remaining (Phase 5):** Non-seekable third-party SAF providers and multi-device validation.
