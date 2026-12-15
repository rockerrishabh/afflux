pub mod process_tree;

use afflux_domain::BackendCapabilities;
pub use process_tree::ProcessTreeChild;
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MediaHelperError {
    #[error("helper path must be an existing absolute file path: {0}")]
    InvalidHelperPath(String),
    #[error("configuration value contains forbidden control or newline characters")]
    UnsafeConfigValue,
    #[error(
        "remote version {incoming} is older than installed version {installed} (downgrade rejected)"
    )]
    DowngradeRejected { installed: String, incoming: String },
    #[error("checksum mismatch for {filename}")]
    ChecksumMismatch { filename: String },
    #[error("io error: {0}")]
    Io(String),
}

impl From<io::Error> for MediaHelperError {
    fn from(value: io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

pub trait MediaBackend {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> BackendCapabilities;
}

pub struct YtDlpBackend;

impl MediaBackend for YtDlpBackend {
    fn name(&self) -> &'static str {
        "yt-dlp"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::external_media_helper()
    }
}

/// Validates and serializes typed options for `yt-dlp --config-locations -` stdin (`SEC-09`).
#[derive(Debug, Default)]
pub struct YtDlpStdinConfig {
    lines: Vec<String>,
}

impl YtDlpStdinConfig {
    pub fn add_header(&mut self, name: &str, value: &str) -> Result<(), MediaHelperError> {
        if has_unsafe_chars(name)
            || has_unsafe_chars(value)
            || name.contains(':')
            || name.trim().is_empty()
        {
            return Err(MediaHelperError::UnsafeConfigValue);
        }
        let escaped = format!("{name}: {value}")
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        self.lines.push(format!("--add-headers \"{escaped}\""));
        Ok(())
    }

    pub fn set_rate_limit(&mut self, bytes_per_sec: u64) {
        if bytes_per_sec > 0 {
            self.lines.push(format!("--limit-rate {bytes_per_sec}"));
        }
    }

    #[must_use]
    pub fn to_stdin_bytes(&self) -> Vec<u8> {
        let mut out = self.lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out.into_bytes()
    }
}

fn has_unsafe_chars(s: &str) -> bool {
    s.chars()
        .any(|c| c == '\n' || c == '\r' || c == '\0' || c.is_control())
}

/// Builds strict full-path arguments for invoking `yt-dlp` without `PATH` lookup or user config (`I-11`).
pub fn build_yt_dlp_args(
    yt_dlp_exe: &Path,
    ffmpeg_exe: &Path,
    deno_exe: &Path,
    cookie_file: Option<&Path>,
    url: &str,
) -> Result<Vec<String>, MediaHelperError> {
    for p in [yt_dlp_exe, ffmpeg_exe, deno_exe] {
        if !p.is_absolute() {
            return Err(MediaHelperError::InvalidHelperPath(p.display().to_string()));
        }
    }
    let mut args = vec![
        "--ignore-config".to_owned(),
        "--no-playlist".to_owned(),
        "--config-locations".to_owned(),
        "-".to_owned(),
        "--ffmpeg-location".to_owned(),
        ffmpeg_exe.display().to_string(),
        "--js-runtimes".to_owned(),
        format!("deno:{}", deno_exe.display()),
    ];
    if let Some(cookies) = cookie_file {
        args.push("--cookies".to_owned());
        args.push(cookies.display().to_string());
    }
    args.push("--".to_owned());
    args.push(url.to_owned());
    Ok(args)
}

/// RAII owner-only temporary cookie file cleaned up on drop and swept at startup.
pub struct TempCookieFile {
    path: PathBuf,
}

impl TempCookieFile {
    pub fn create(dir: &Path, name: &str, netscape_cookies: &[u8]) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("afflux-cookie-{name}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        io::Write::write_all(&mut file, netscape_cookies)?;
        file.sync_all()?;
        Ok(Self { path })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn sweep_stale(dir: &Path) -> io::Result<usize> {
        if !dir.exists() {
            return Ok(0);
        }
        let mut removed = 0usize;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("afflux-cookie-")
                && s.ends_with(".tmp")
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

impl Drop for TempCookieFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Enforces monotonic version upgrade (`YYYY.MM.DD`) while supporting bounded local rollback (`ADR-0010`).
pub fn verify_helper_update(
    installed_version: (u32, u32, u32),
    incoming_version: (u32, u32, u32),
    binary_bytes: &[u8],
    expected_sha256_hex: &str,
    filename: &str,
) -> Result<(), MediaHelperError> {
    if incoming_version < installed_version {
        return Err(MediaHelperError::DowngradeRejected {
            installed: format!(
                "{}.{}.{}",
                installed_version.0, installed_version.1, installed_version.2
            ),
            incoming: format!(
                "{}.{}.{}",
                incoming_version.0, incoming_version.1, incoming_version.2
            ),
        });
    }
    let digest = Sha256::digest(binary_bytes);
    let actual_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if !actual_hex.eq_ignore_ascii_case(expected_sha256_hex) {
        return Err(MediaHelperError::ChecksumMismatch {
            filename: filename.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn gate8_rejects_header_injection_and_relative_helper_paths() {
        let mut cfg = YtDlpStdinConfig::default();
        assert!(cfg.add_header("X-Test", "ok").is_ok());
        assert!(matches!(
            cfg.add_header("X-Evil", "val\n--exec calc.exe"),
            Err(MediaHelperError::UnsafeConfigValue)
        ));

        assert!(matches!(
            build_yt_dlp_args(
                Path::new("yt-dlp"),
                Path::new("C:\\ffmpeg.exe"),
                Path::new("C:\\deno.exe"),
                None,
                "https://example.com/v"
            ),
            Err(MediaHelperError::InvalidHelperPath(_))
        ));
    }

    #[test]
    fn gate8_cookie_file_cleanup_and_update_downgrade_protection() {
        let dir = tempdir().unwrap();
        let path = {
            let cookie = TempCookieFile::create(dir.path(), "job1", b"# Netscape\n").unwrap();
            assert!(cookie.path().exists());
            cookie.path().to_path_buf()
        };
        assert!(!path.exists());

        // Stale sweep cleans leftover cookie temps
        std::fs::write(dir.path().join("afflux-cookie-leftover.tmp"), b"stale").unwrap();
        assert_eq!(TempCookieFile::sweep_stale(dir.path()).unwrap(), 1);

        // Downgrade & checksum verification
        let data = b"yt-dlp-binary-bytes";
        let sum: String = Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(verify_helper_update((2026, 12, 1), (2026, 12, 14), data, &sum, "yt-dlp").is_ok());
        assert!(matches!(
            verify_helper_update((2026, 12, 14), (2026, 11, 1), data, &sum, "yt-dlp"),
            Err(MediaHelperError::DowngradeRejected { .. })
        ));
        assert!(matches!(
            verify_helper_update((2026, 12, 1), (2026, 12, 14), data, "0000", "yt-dlp"),
            Err(MediaHelperError::ChecksumMismatch { .. })
        ));
    }
}
