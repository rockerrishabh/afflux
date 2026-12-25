# Third-Party Notices

Afflux is licensed under the **GNU General Public License v3.0 only (`GPL-3.0-only`)**.
See [`LICENSE`](LICENSE) for the full license text.

## Desktop UI Framework

- **Slint** (`slint`, `slint-build` 1.19.1) — https://slint.dev/
  Used under `GPL-3.0-only` (SixtyFPS GmbH).

## Rust Dependencies

All Rust crate dependencies in `Cargo.lock` are audited for GPL-3.0 compatibility
by `cargo-deny` (`deny.toml`) on every pull request.

## Optional Auto-Managed Media Sidecars

Desktop builds download these SHA-256-verified upstream binaries only on user
request (see `assets/sidecar-manifest.json`). They are never compiled with
`--enable-nonfree` and Afflux does not circumvent DRM.

| Component | License | Upstream |
| --- | --- | --- |
| `yt-dlp` | Unlicense | https://github.com/yt-dlp/yt-dlp |
| `yt-dlp-ejs` | Unlicense | https://github.com/yt-dlp/ejs |
| `quickjs-ng` | MIT | https://github.com/quickjs-ng/quickjs |
| `ffmpeg` (yt-dlp/FFmpeg-Builds, end-of-month retained builds) | LGPL/GPL-3.0+ (no `--enable-nonfree`) | https://github.com/yt-dlp/FFmpeg-Builds |

## Android `full` Flavor Note

The Android `full` APK flavor (planned in Ch. 8) additionally bundles Python
(PSF License) alongside the media sidecars above.
