# Afflux Architecture Specification

This document defines the architectural contracts, state machines, security invariants, and qualification boundaries for Afflux. It complements [Roadmap.md](Roadmap.md) and the decision records in [docs/adr/](adr/).

> [!NOTE]
> Decisions whose runtime feasibility depends on OS, filesystem, or browser behavior remain **conditional** until proven by the 11 Phase 0 exit gates. Untested platform capabilities must never be treated as verified.

---

## 1. Workspace Layout, Licensing, and Guardrails

### Lean Workspace Growth
Crates are created only when their implementation starts—never create empty placeholder crates for deferred v1.x features (`crates/protocols`).

```text
afflux/
├── crates/
│   ├── domain/        # Optional pure domain contracts (IDs, states, capabilities, errors)
│   ├── core/          # HTTP engine, SegmentLease fencing, validation, limits, path/FD targets
│   ├── media/         # Media backend traits, yt-dlp/FFmpeg adapters (native HLS/DASH deferred)
│   ├── store/         # SQLite schema, migrations, AEAD secret store
│   ├── service/       # Authoritative job actor, queues, scheduler, rules, coalesced events
│   ├── ipc/           # Typed wire messages for desktop UI, CLI, native-host, and daemon
│   ├── native-host/   # Browser native messaging bridge
│   ├── android-ffi/   # UniFFI bindings for Android
│   ├── cli/           # `afflux` CLI and `affluxd` headless daemon
│   └── protocols/     # Deferred to v1.x (FTP, SFTP, torrent, Metalink)
├── apps/
│   ├── desktop/       # Tauri 2 + Svelte 5 + Vite + TypeScript (excluded from Cargo default-members)
│   └── android/       # Kotlin + Jetpack Compose
├── extension/
│   ├── src/           # Shared Manifest V3 TypeScript WebExtension
│   ├── chromium/      # Unpacked Chromium config (fixed `key`, manual Developer mode)
│   └── firefox/       # Firefox config (unlisted AMO ID + permanent HTTPS `update_url`)
├── xtask/             # Pure-Rust workspace tooling (guardrails, Android build, release helpers)
├── testserver/        # Deliberately unreliable HTTP server
├── docs/
│   ├── Roadmap.md
│   ├── Architecture.md
│   └── adr/           # ADR-0001..ADR-0015
└── .github/workflows/ # CI builds, dependency checks, guardrails
```

### Hard Dependency & Code Guardrails
- `crates/domain` MUST contain only stable domain types and MUST NOT depend on Tokio, Tauri, SQLite, UniFFI, reqwest, or platform APIs.
- `crates/service` MUST NOT depend on Tauri, UniFFI, Android APIs, or UI frameworks.
- `afflux-desktop` (`apps/desktop/src-tauri`) MUST interact with the engine through `afflux-service` / `afflux-ipc` and MUST NOT depend directly on `afflux-core`, `afflux-store`, `rusqlite`, or `reqwest`.
- **License**: `GPL-3.0-only` across the Cargo workspace, enforced in CI via `cargo-deny` alongside npm, Gradle, Python, FFmpeg, and JS runtime license audits.
- **Code quality ratchet**: Responsibility-based modules (no monolithic `lib.rs`); 1,000-line production-file growth ratchet in CI with documented exceptions (excluding generated code and tests, without mechanically splitting cohesive modules); architectural dependency checks enforced via `cargo xtask check-guardrails`.

---

## 2. Process Ownership, Service Actor, and Local IPC

### Single-Owner Process Rule
- **Exactly one process** owns the SQLite database and active `.part` / staging files at any time, enforced by acquiring an **exclusive OS file lock** in the active data directory (`I-08`).
- `apps/desktop` (Tauri 2) hosts `crates/service` and the system tray, destroying the WebView window when minimized/closed to tray.
- `affluxd` lives in `crates/cli` alongside `afflux`, sharing `crates/service`. Used in Phase 1 before `apps/desktop` exists and for Phase 8 headless/Docker deployments.
- **Local IPC (`crates/ipc`)**: Windows named pipe / Unix domain socket restricted to the current OS user, with an explicit protocol-version handshake.
- **Desktop auto-launch**: `afflux` CLI and `native-host` launch `apps/desktop` hidden in the tray if no owner holds the lock. On Windows, `native-host` attempts `CREATE_BREAKAWAY_FROM_JOB`, **treated as conditional**: if the parent browser Job Object prohibits breakaway or auto-launch fails, `native-host` falls back cleanly so the browser keeps the download.

### Authoritative Service Actor & Job Lifecycle
Arbitrary network workers, UI handlers, and helper callbacks NEVER mutate SQLite independently. A single **service actor** validates commands against current job state, increments transfer `generation` on every restart, rejects stale worker/IPC mutations (`I-02`, `I-14`), coalesces UI progress events, and delegates all DB writes to a dedicated blocking SQLite writer connection (WAL mode, `synchronous=FULL`).

```mermaid
stateDiagram-v2
    [*] --> Queued
    Queued --> Probing
    Probing --> Downloading
    Probing --> WaitingForCredentials
    Probing --> WaitingForNetwork
    Probing --> Failed
    Downloading --> Verifying
    Downloading --> Pausing
    Downloading --> RetryScheduled
    Downloading --> WaitingForNetwork
    Downloading --> WaitingForCredentials
    Downloading --> Failed
    Pausing --> Paused
    Paused --> Probing
    RetryScheduled --> Probing
    WaitingForNetwork --> Probing
    WaitingForCredentials --> Probing
    Verifying --> Finalizing
    Verifying --> Failed
    Finalizing --> Complete
    Finalizing --> DestinationConflict
    Finalizing --> Failed
    DestinationConflict --> Finalizing
```

Android extends waiting states with explicit OS eligibility reasons: `WaitingForOsExecutionPermission`, `PausedByOs`, `InterruptedByProcessDeath`, `WaitingForUserInteraction`, `WaitingForStoragePermission`, and `ForegroundBudgetExhausted`.

---

## 3. HTTP Engine and Representation Validation (`crates/core`)

### Transport Boundary & Concurrency Defaults
- Start with HTTP/1.1 (`reqwest::Client` with `.http1_only()` cached per network profile: proxy, IP family, TLS settings) behind a transport capability trait so HTTP/2 and HTTP/3 can be evaluated later without rewrites.
- Disable automatic response decompression and explicitly send `Accept-Encoding: identity` so byte ranges match server offsets.
- Pace body reads via hierarchical token buckets (per-connection, per-download, global); measure stall timeouts around socket reads **excluding** throttle delays. Note that body-read pacing throttles consumption rather than imposing an exact wire-level cap across TCP/HTTP buffers.

| Resource                         | Initial Default | Notes                                         |
| -------------------------------- | --------------- | --------------------------------------------- |
| Concurrent active downloads      | 3               | Fair scheduling prevents single-job starvation |
| Segments per download            | 8               | Static ranges first; dynamic added after proof |
| Maximum segments per download    | 16              | Configurable; capped by per-origin limit       |
| Active connections per origin    | 8               | Enforced by semaphore; overrides segment count |
| Global active connections        | 32              | Prevents descriptor/socket exhaustion          |
| Global queued write-buffer cap   | 16–32 MiB       | Byte-bounded backpressure to network readers   |

### RFC 9110 Representation Validation (P0-01, `I-04`)
Matching URL, filename, or file size alone NEVER establishes representation equivalence across resumes or link refreshes. Weak `ETag`s (`W/...`) MUST NOT be used for `If-Range` validation.

| Server Response                              | Engine Decision                                            |
| -------------------------------------------- | ---------------------------------------------------------- |
| `206` with matching `Content-Range` & strong validator | Accept bytes into authorized segment               |
| `206` with mismatched starting offset        | Reject response; abort segment                             |
| `206` with inconsistent total length         | Reject response; invalidate and re-probe                   |
| `200` in response to a ranged resume request | Never append; restart from offset 0 or fall back to single-stream |
| `416 Range Not Satisfiable`                  | Revalidate representation and local completion             |
| Unexpected `Content-Encoding`                | Reject ranged mode                                         |
| Missing trustworthy representation identity  | Conservative single-stream mode or restart                 |
| Changed `ETag` / strong validator            | Invalidate all existing segments and `.part`               |
| Premature EOF                                | Retry remaining validated bytes                            |

Expired URLs may be replaced, retaining partial data **only** when the replacement response proves equivalent strong representation identity.

---

## 4. Segment Ownership, Writer Fencing, and Crash-Safe Persistence

### Fenced Segment Ownership (P0-02, `I-01`, `I-02`)
Build and verify **static segmentation** first; enable dynamic segment splitting only after fixed-range invariants pass. All ranges are half-open `[start, end_exclusive)` governed by explicit leases:

```rust
struct SegmentLease {
    download_id: DownloadId,
    segment_id: SegmentId,
    generation: u64,
    start: u64,
    end_exclusive: u64,
    committed_cursor: u64,
}
```

Every write message submitted to the writer carries `(download_id, segment_id, generation, offset, bytes)`. The writer rejects stale generations and any write outside `[start, end_exclusive)`. Dynamic splitting MUST:
1. Establish a safe split point strictly ahead of buffered/acknowledged progress.
2. Fence the original segment's write authority (updating `end_exclusive` at the writer before acknowledging).
3. Account for acknowledged and in-flight buffered bytes.
4. Atomically persist the updated segment layout.
5. Admit the new worker only after fencing succeeds.

### Four-Cursor Checkpoint Invariant (P0-03, `I-03`, `I-13`)
The engine strictly separates four per-segment positions:

$$C_{\mathrm{db}} \le C_{\mathrm{synced}} \le C_{\mathrm{written}} \le C_{\mathrm{received}}$$

- **Dedicated writer thread**: Fed by a **byte-bounded** queue (16–32 MiB global budget) using `write_all_at` on Unix and a `seek_write` loop on Windows (sparse file after free-space check—never treat sparse logical file size as valid downloaded bytes). Handle partial writes, `ENOSPC`, and sync failures explicitly.
- **Writer barrier**: One authoritative progress-commit coordinator requests an immutable durable snapshot from the writer thread (`flush` -> `sync_data()`), then commits all segment cursors for that job in one serialized SQLite transaction (`synchronous=FULL`).
- **Monotonicity**: Committed cursors never move backwards within a generation; stale checkpoints from superseded generations are rejected.

### Finalization Intents & Startup Reconciliation (P0-04, `I-06`, `I-07`, `I-15`)
Persist a `finalization_intents` record (transfer generation, temp file identity, authorized target directory/path, expected length, digest, collision policy) before publishing. On startup, reconcile interrupted `finalizing` jobs deterministically:

| Partial File | Destination                  | Recovery Decision                                   |
| ------------ | ---------------------------- | --------------------------------------------------- |
| Exists       | Missing                      | Retry authorized finalization                       |
| Missing      | Verified expected file       | Mark `Complete`                                     |
| Exists       | Unrelated existing file      | Enter `DestinationConflict` (never clobber)         |
| Missing      | Unverified existing file     | Investigate / `Failed` (never assume completion)    |
| Missing      | Missing                      | Mark missing / `Failed` (never claim success)       |

Desktop publication enforces same-filesystem staging or explicit cross-volume safe move, parent-directory sync where applicable, and no-clobber semantics.

---

## 5. Database Logical Inventory (`crates/store`)

Introduce tables incrementally as phases require them (no speculative tables for deferred v1.x features in Phase 0):
- `jobs`: identity, state, priority, backend/protocol type, capability flags, active `generation`
- `http_transfers`: URL, strong validators (`ETag`, `Last-Modified`), expected length, representation identity
- `segments`: half-open ranges `[start, end_exclusive)`, `committed_cursor`, `generation`
- `destinations`: authorized directory/target, staging path or Android capability/URI metadata, collision policy
- `queues`: queue policy, priority, concurrency limits
- `credentials`: AEAD-encrypted sensitive payloads
- `handoffs`: browser capture ownership receipts and states
- `finalization_intents`: recoverable publication records
- `settings` and `schema_migrations`

---

## 6. Browser Extensions and Reliable Capture Handoff (`extension/` + `native-host/`)

### Capture Eligibility Matrix (P0-06)
Evaluate eligibility **before** pausing the browser download:

| Download Type                   | v1.0 Behavior                             |
| ------------------------------- | ----------------------------------------- |
| Public HTTP/HTTPS `GET`         | Capture                                   |
| Authenticated `GET`             | Capture with origin-scoped credentials    |
| Redirected `GET`                | Capture with redirect-origin validation   |
| Expiring signed URL (`GET`)     | Capture conditionally                     |
| `POST`-generated download       | Leave to browser (never persist/replay POST) |
| One-time download token         | Leave to browser                          |
| `blob:` / `data:` / `file:` / `javascript:` | Leave to browser              |

### Handoff Ownership State Machine (P0-05, `I-09`)
Exactly-once transfer across two independently crashing systems is impossible; the protocol prioritizes **preserving the user's download** and exposing uncertain/duplicate outcomes:

```mermaid
flowchart LR
    B[Browser owns download] --> I[Record handoff intent]
    I --> P[Pause & verify browser state]
    P --> A[Afflux persists provisional job]
    A --> C{Browser cancel confirmed?}
    C -- Yes --> D[Commit Afflux ownership]
    C -- No or ~10s timeout --> R[Reconcile: resume browser or keep finished file]
    R --> X[Abort provisional Afflux job]
```

- Default setting (on): *"Start Afflux when a download is captured"*.
- Persisted handoff records NEVER store captured credentials/cookies (`P1-01`).
- Private-browsing capture is disabled by default; credential contexts are isolated per download with explicit redirect-header rules.
- **Distribution (`P1-02`)**: Chromium (`Chrome`, `Edge`, `Brave`, `Opera`, `Vivaldi`) uses manual Developer-mode unpacked installation with a fixed `key` (not treated as cryptographic identity proof) and reload prompt after updates; Firefox uses an unlisted Mozilla-signed `.xpi` with permanent HTTPS `updates.json`.

---

## 7. Android Architecture (`apps/android` + `crates/android-ffi`)

- **UI & Service**: Jetpack Compose UI + Kotlin `JobService` (Android 14+ UIDT) / `ForegroundService` (older Android, respecting Android 15 `dataSync` 6h/24h limits and `BOOT_COMPLETED` restrictions), running `crates/service` without requiring an `Activity`.
- **Capability-Qualified Storage (P0-07, `I-12`)**:
  - Qualify destination capabilities explicitly—never assume an arbitrary `ParcelFileDescriptor` supports random-access `pwrite` or `fsync`.
  - Use direct `MediaStore` (`IS_PENDING=1`) FDs **only if** Phase 0 proves random-access, sync, and URI reopening across process death on real phones; otherwise fall back conservatively to app-private staging storage + export copy (checking ~2x free space, keeping verified staged file until export succeeds, recovering cleanly from revoked permissions).
  - Duplicate or explicitly transfer FD ownership across JNI/UniFFI so Kotlin can never close an FD while Rust writes.

---

## 8. Media Execution Boundaries & Helper Supervision (`crates/media`)

- **v1.0 delegation (P0-09)**: `yt-dlp` (desktop) and `youtubedl-android` (Android) handle HLS, DASH, SABR, live streams, and site extraction behind a replaceable `MediaBackend` trait; `crates/core` handles direct single-file HTTP/HTTPS transfers. Native HLS/DASH orchestration is deferred to v1.x.
- **Capability reporting (P1-05)**: Jobs expose backend capability flags (`supports_pause_resume`, `exact_byte_progress`, `rate_limit_precision`, `crash_safe_checkpoints`) so the UI never overpromises native HTTP guarantees for external helpers.
- **URL refresh & fallback (P0-10)**: Expired media URLs retain partial files only if representation equivalence is proven; any fallback acquires exclusive ownership of staging files before starting.
- **Helper supervision & provenance**:
  - `yt-dlp`: embedded public key verifies `SHA2-256SUMS.sig` and binary hash; enforce remote downgrade protection separately from bounded rollback to a locally retained last-known-good binary. Never run `yt-dlp -U`.
  - `FFmpeg` and `Deno`: pinned version + SHA-256 per Afflux release; FFmpeg binary + exact corresponding source, patches, and build scripts re-hosted on Afflux GitHub Releases. Note `yt-dlp` may invoke FFmpeg for transfers as well as muxing.
  - Execute helpers strictly by full path inside isolated working directories with restricted env, bounded stdout/stderr collection, process-tree cleanup, `--ffmpeg-location`, `--js-runtimes`, `--ignore-config`, and typed `--config-locations -` stdin serialization (cookies via owner-only temp files deleted on exit and startup).

---

## 9. Security Architecture (`SEC-01`..`SEC-10`)

- **Path & filesystem safety (`SEC-01`)**: Enforce authorized destination directories, securely created temp files, explicit collision policies, and rejection/containment of traversal, Windows reserved names, ADS, UNC paths, symlinks, junctions, reparse points, and case-insensitive collisions. Never accept arbitrary absolute destinations from extensions or servers.
- **Origin & SSRF boundary (`SEC-02`)**: Separate local user-initiated requests from external browser/remote requests; revalidate redirects against loopback, private-network, and cloud metadata IPs for external requests.
- **Structured redaction (`SEC-03`)**: Strip/redact secrets across URLs (paths, queries, userinfo, fragments), headers, redirect locations, errors, and helper stdout/stderr via structured logging rather than post-hoc string scrubbing.
- **AEAD record format (`SEC-04`)**: Store secrets in SQLite as `format_version | key_id | nonce | ciphertext_and_tag` using `XChaCha20-Poly1305` with AAD bound to `(record_id, field_type, format_version)`. Host supplies the 256-bit key (`keyring`, Android Keystore, `0600` server key file, or Argon2id passphrase with random salt in portable mode—never plaintext fallback). Fail closed on decryption error; purge transient secrets on completion/removal; exclude secrets from exports/backups.
- **Local API auth (`SEC-05`)**: Deferred to Phase 8; requires token + per-command authorization + `Origin`/`Host` validation.
- **Trust markers (`SEC-10`)**: Apply Windows Mark-of-the-Web and macOS quarantine flags with explicit failure handling (do not silently ignore failures on executable/untrusted payloads).

---

## 10. Release Hosting, Updates, and Performance Budgets

### Signed Updates & Hosting
- **GitHub Releases** is the sole release host through v1.0 (`stable` and `prerelease` channels; zero embedded GitHub API tokens).
- Separate signing keys (desktop updates, Android APK, helper verification) with offline backups and key-rotation IDs.
- Update manifests include format version, `key_id`, channel, platform/CPU arch, minimum compatible app version, monotonic release sequence, and SHA-256 hashes (separate from Tauri's artifact signatures).
- Portable mode uses a staged replacement updater with interrupted-install recovery; Android uses per-ABI APKs with consistent app ID/signing key and `PackageInstaller` approval flow.

### Split Performance & Memory Budgets
Measured against defined reference hardware, filesystem, and local-server workloads:

| Mode / Metric                  | Target                               |
| ------------------------------ | ------------------------------------ |
| Headless idle service          | $\le 40\text{ MiB}$ RSS              |
| Headless active transfer       | $\le 100\text{ MiB}$ RSS             |
| Desktop minimized to tray      | $\le 150\text{ MiB}$ combined working set |
| Desktop window open            | $\le 300\text{ MiB}$ combined working set |
| Throughput                     | $\ge 90\%$ of local-server baseline  |
| Transfer list                  | 5,000 jobs smooth without UI stalls  |
| Idle CPU usage                 | $< 1\%$ on reference machine         |
| External helper processes      | Tracked under separate helper budgets |

---

## 11. Protected Invariants (`I-01`..`I-15`)

Every invariant maps to permanent regression tests across refactoring milestones:

| ID   | Invariant                                                        |
| ---- | ---------------------------------------------------------------- |
| I-01 | No writes outside an authorized segment `[start, end_exclusive)` |
| I-02 | No stale worker can write after a generation change              |
| I-03 | No database cursor exceeds durably synchronized file data ($C_{\mathrm{db}} \le C_{\mathrm{synced}}$) |
| I-04 | No mixing of incompatible server representations                 |
| I-05 | No completion with missing byte ranges                           |
| I-06 | No unauthorized destination overwrite                            |
| I-07 | No unrelated recovery file deletion                              |
| I-08 | No two processes own the same active data directory              |
| I-09 | No silent loss of browser handoff state                          |
| I-10 | No credential forwarding outside its authorization scope         |
| I-11 | No unverified helper execution                                   |
| I-12 | No persistence claim stronger than the storage provider guarantees |
| I-13 | No unbounded worker, queue, memory, or retry growth              |
| I-14 | No stale IPC command mutates a newer job generation              |
| I-15 | No database completion before confirmed finalization             |
