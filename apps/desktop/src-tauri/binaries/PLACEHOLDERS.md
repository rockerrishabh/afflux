# Native-host sidecar placeholders

The empty `afflux-native-host-<target-triple>` files in this directory exist
only so `tauri-build` config validation passes for headless
`cargo clippy/check/test -p afflux-desktop` runs. They are not usable
binaries (the desktop app skips empty candidates when registering the
native host).

Release builds overwrite the host-triple placeholder with the real binary
before bundling (see the "Stage native-host sidecar" steps in
`.github/workflows/release.yml`). For a local installer build:

```sh
cargo build --release -p afflux-native-host --bin afflux-native-host
# Windows (PowerShell):
#   Copy-Item target/release/afflux-native-host.exe `
#     apps/desktop/src-tauri/binaries/afflux-native-host-x86_64-pc-windows-msvc.exe -Force
# Linux/macOS:
#   cp target/release/afflux-native-host \
#     apps/desktop/src-tauri/binaries/afflux-native-host-<host-triple>
pnpm build:desktop
```
