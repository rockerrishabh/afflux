# Afflux Desktop

Tauri 2 + Svelte 5 thin client over the in-process `afflux-service`
(ADR-0001): the Rust host owns the data directory while running and
bridges the service event stream (`JobUpdated` / `JobProgress` /
`JobRemoved`) into the window. Current slice: download list with
progress/speed, add-URL, pause/resume/remove, and tray hide/show. Queues,
categories, and the rest of the Phase 2 matrix are later milestones.

## Develop

From the repository root:
```sh
pnpm install
pnpm dev:desktop
```

Data dir and download dir honour the same env vars as the daemon
(`AFFLUX_DATA_DIR`, `AFFLUX_DOWNLOAD_DIR` — defaults from
`afflux_ipc::paths`), so desktop and `affluxd` share one database —
but only one process may own it at a time (exclusive `DataDirLock`).
Stop `affluxd` (`afflux stop`) before launching the desktop app, and
vice versa; if the lock is held, the desktop reports the conflict and
retries startup until the owner exits. Whichever process owns the data
dir also serves the daemon IPC endpoint, so the CLI and the bundled
`afflux-native-host` sidecar (registered with browsers on first run)
reach it either way.

Closing the window hides Afflux to the system tray (the in-process
service keeps downloading); left-click the tray icon to toggle the
window, right-click for Show/Quit. A second launch focuses the existing
window (`tauri-plugin-single-instance`).

## Build & Test

```sh
pnpm check:desktop                  # svelte-check + tsc + Vite build + Tauri clippy
pnpm test:desktop                   # Vite build + Rust host unit tests
pnpm build:desktop:nobundle         # executable in target/release/
pnpm build:desktop                  # + OS installers/bundles
```

Installer builds bundle `afflux-native-host` as a Tauri sidecar; the empty
files under `src-tauri/binaries/` are placeholders for headless cargo
checks — see `src-tauri/binaries/PLACEHOLDERS.md` for staging the real
binary before a local bundle build.

`afflux-desktop` is a member of the root Cargo workspace (`Cargo.toml`),
excluded from `default-members` so headless builds don't require system
WebKit/WebView2 dependencies.
