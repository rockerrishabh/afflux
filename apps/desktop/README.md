# Afflux Desktop

Tauri 2 + Svelte 5 thin client over the in-process `afflux-service`
(ADR-0001): the Rust host owns the data directory while running and
bridges the service event stream (`JobUpdated` / `JobProgress` /
`JobRemoved`) into the window. Current slice: download list with
progress/speed, add-URL, pause/resume/remove. Tray, queues, categories,
and the rest of the Phase 2 matrix are later milestones.

## Develop

```sh
npm install
npm run tauri dev
```

Data dir and download dir honour the same env vars as the daemon
(`AFFLUX_DATA_DIR`, `AFFLUX_DOWNLOAD_DIR` — defaults from
`afflux_ipc::paths`), so desktop and `affluxd` share one database —
but only one process may own it at a time (exclusive data-dir lock).
Stop `affluxd` (`afflux stop`) before launching the desktop app, and
vice versa.

Closing the window hides Afflux to the system tray (the in-process
service keeps downloading); left-click the tray icon to toggle the
window, right-click for Show/Quit. The WebView is hidden rather than
destroyed for now — destroy/recreate on tray-close is the remaining
step toward the ADR-0001 minimized working-set target. A second
launch just focuses the existing window (single-instance plugin).

## Build

```sh
npm run tauri build --no-bundle   # plain executable in src-tauri/target/release
npm run tauri build               # + installers (NSIS/MSI on Windows)
npm run check                     # svelte-check + tsc
```

The Rust host is its own Cargo workspace (`src-tauri/Cargo.toml`
declares `[workspace]`) and is excluded from the root workspace so
WebView system dependencies don't leak into headless CI builds.
