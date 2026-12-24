//! Desktop sidecar provisioning (SHA-256-verified upstream downloads), safe `yt-dlp`
//! subprocess execution, and opt-outable GitHub Releases update checking.
//!
//! Policy invariants:
//! - Only pinned `https://` upstream URLs with exact 64-char SHA-256 digests are accepted.
//! - Archives are verified **before** extraction and extracted via explicit OS `tar` argv
//!   (no shell), rejecting any unsafe relative paths or missing target binaries.
//! - `yt-dlp` and `yt-dlp-ejs` are always installed/updated together as a matched pair.
//! - Subprocess execution uses `kill_on_drop(true)`, bounded stdout/stderr, and a timeout.

use crate::checksum::file_sha256_hex;
use crate::error::CoreError;
use crate::media::extractor::{
    ExtractOptions, SidecarEntry, SidecarKind, SidecarManager, SidecarManifest,
    build_yt_dlp_info_args, parse_yt_dlp_json, parse_yt_dlp_playlist_json,
};
use crate::media::{
    MAX_MANIFEST_BYTES, MediaDownloaderConfig, MediaInfo, PlaylistInfo, fetch_bytes,
    validate_http_url,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::fs;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Embedded immutable upstream manifest pinned to verified SHA-256 digests.
pub const EMBEDDED_UPSTREAM_MANIFEST_JSON: &str =
    include_str!("../../../../assets/sidecar-manifest.json");

/// Maximum single sidecar download size (350 MiB, comfortably covers static `ffmpeg` builds).
const MAX_SIDECAR_DOWNLOAD_BYTES: usize = 350 * 1024 * 1024;

/// Maximum time allowed for a single `yt-dlp --dump-single-json` metadata lookup.
const YT_DLP_TIMEOUT: Duration = Duration::from_secs(60);

/// Filename for the verified local `SidecarManifest` written after provisioning completes.
pub const LOCAL_MANIFEST_FILENAME: &str = "sidecar-manifest.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    None,
    Zip,
    TarXz,
}

/// Pinned upstream artifact specification for one `(platform, kind)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamArtifact {
    pub platform: String,
    pub kind: SidecarKind,
    pub version: String,
    pub license: String,
    pub url: String,
    pub download_sha256_hex: String,
    pub archive_format: ArchiveFormat,
    #[serde(default)]
    pub extract_bin_name: Option<String>,
    pub install_rel_path: String,
}

/// Pinned multi-platform upstream manifest bundled with Afflux.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamSidecarManifest {
    pub bundle_version: String,
    pub yt_dlp_pair_tag: String,
    pub artifacts: Vec<UpstreamArtifact>,
}

impl UpstreamSidecarManifest {
    pub fn embedded() -> Result<Self, CoreError> {
        let parsed: Self = serde_json::from_str(EMBEDDED_UPSTREAM_MANIFEST_JSON)
            .map_err(|e| CoreError::Internal(format!("invalid embedded sidecar manifest: {e}")))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.yt_dlp_pair_tag.trim().is_empty() {
            return Err(CoreError::InvalidRequest(
                "upstream sidecar manifest missing yt_dlp_pair_tag".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for a in &self.artifacts {
            if !seen.insert((a.platform.as_str(), a.kind)) {
                return Err(CoreError::InvalidRequest(format!(
                    "duplicate upstream artifact for {} {:?}",
                    a.platform, a.kind
                )));
            }
            let url = validate_http_url(&a.url)?;
            if url.scheme() != "https" {
                return Err(CoreError::InvalidRequest(
                    "upstream sidecar URLs must use https://".into(),
                ));
            }
            if a.download_sha256_hex.len() != 64
                || !a.download_sha256_hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(CoreError::InvalidRequest(format!(
                    "invalid SHA-256 hex for {} {:?}",
                    a.platform, a.kind
                )));
            }
            if !is_safe_rel_path(&a.install_rel_path) {
                return Err(CoreError::InvalidRequest(format!(
                    "unsafe install_rel_path for {} {:?}",
                    a.platform, a.kind
                )));
            }
            if a.archive_format != ArchiveFormat::None && a.extract_bin_name.is_none() {
                return Err(CoreError::InvalidRequest(format!(
                    "archived artifact {} {:?} missing extract_bin_name",
                    a.platform, a.kind
                )));
            }
        }
        Ok(())
    }

    pub fn artifacts_for_platform(&self, platform: &str) -> Vec<&UpstreamArtifact> {
        self.artifacts
            .iter()
            .filter(|a| a.platform == platform)
            .collect()
    }
}

/// Returns the manifest platform key for the current desktop target, if supported.
pub const fn current_platform_key() -> Option<&'static str> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x86_64")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x86_64")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("linux-aarch64")
    } else {
        None
    }
}

/// Verification status for one sidecar item on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarItemStatus {
    pub kind: SidecarKind,
    pub version: String,
    pub installed: bool,
    pub verified: bool,
}

/// Aggregate status of the local desktop sidecar directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarStatusReport {
    pub platform: Option<String>,
    pub bundle_version: String,
    pub yt_dlp_pair_tag: String,
    pub ready: bool,
    pub items: Vec<SidecarItemStatus>,
}

/// Inspects `sidecar_dir` against `manifest` without downloading or executing anything.
pub fn inspect_sidecar_status(
    sidecar_dir: &Path,
    upstream: &UpstreamSidecarManifest,
    platform: Option<&str>,
) -> SidecarStatusReport {
    let Some(plat) = platform else {
        return SidecarStatusReport {
            platform: None,
            bundle_version: upstream.bundle_version.clone(),
            yt_dlp_pair_tag: upstream.yt_dlp_pair_tag.clone(),
            ready: false,
            items: Vec::new(),
        };
    };
    let local_manifest = load_local_manifest(sidecar_dir).ok();
    let manifest_matches = local_manifest.as_ref().is_some_and(|lm| {
        lm.bundle_version == upstream.bundle_version
            && lm.yt_dlp_pair_tag == upstream.yt_dlp_pair_tag
    });
    let artifacts = upstream.artifacts_for_platform(plat);
    let mut items = Vec::with_capacity(artifacts.len());
    let mut all_ready = !artifacts.is_empty() && manifest_matches;

    for art in artifacts {
        let path = sidecar_dir.join(&art.install_rel_path);
        let installed = path.is_file();
        let verified = installed
            && manifest_matches
            && local_manifest
                .as_ref()
                .and_then(|lm| lm.entry(art.kind))
                .is_some_and(|e| {
                    e.version == art.version
                        && e.rel_path == art.install_rel_path
                        && file_sha256_hex(&path)
                            .is_ok_and(|actual| actual.eq_ignore_ascii_case(&e.sha256_hex))
                });
        if !verified {
            all_ready = false;
        }
        items.push(SidecarItemStatus {
            kind: art.kind,
            version: art.version.clone(),
            installed,
            verified,
        });
    }

    SidecarStatusReport {
        platform: Some(plat.to_string()),
        bundle_version: upstream.bundle_version.clone(),
        yt_dlp_pair_tag: upstream.yt_dlp_pair_tag.clone(),
        ready: all_ready,
        items,
    }
}

/// Loads and validates a previously provisioned local `SidecarManifest`.
pub fn load_local_manifest(sidecar_dir: &Path) -> Result<SidecarManifest, CoreError> {
    let raw = std::fs::read_to_string(sidecar_dir.join(LOCAL_MANIFEST_FILENAME))
        .map_err(|e| CoreError::ExtractorUnavailable(format!("sidecar manifest missing: {e}")))?;
    let manifest: SidecarManifest = serde_json::from_str(&raw)
        .map_err(|e| CoreError::InvalidRequest(format!("invalid local sidecar manifest: {e}")))?;
    manifest.validate()?;
    Ok(manifest)
}

/// Opens a verified [`SidecarManager`] from `sidecar_dir` if already provisioned.
pub fn open_local_sidecar_manager(sidecar_dir: &Path) -> Result<SidecarManager, CoreError> {
    let manifest = load_local_manifest(sidecar_dir)?;
    SidecarManager::new(sidecar_dir.to_path_buf(), manifest)
}

/// Downloads, SHA-256-verifies, extracts (if archived), and atomically installs all sidecars
/// for the specified `platform` into `sidecar_dir`, writing `sidecar-manifest.json` only after
/// every artifact passes verification.
pub async fn install_sidecars(
    client: &Client,
    cfg: &MediaDownloaderConfig,
    sidecar_dir: &Path,
    upstream: &UpstreamSidecarManifest,
    platform: &str,
) -> Result<SidecarStatusReport, CoreError> {
    upstream.validate()?;
    let artifacts = upstream.artifacts_for_platform(platform);
    if artifacts.is_empty() {
        return Err(CoreError::ExtractorUnavailable(format!(
            "no pinned media sidecars available for platform '{platform}'"
        )));
    }

    fs::create_dir_all(sidecar_dir).await?;
    // Serialize concurrent installs so two requests never share/delete `.staging`
    // or interleave writes against the live bundle.
    let lock_path = sidecar_dir.join(".afflux.sidecar.lock");
    let _lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .and_then(|f| {
            f.try_lock().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "another sidecar install is already running",
                )
            })?;
            Ok(f)
        })
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                CoreError::EngineLocked(lock_path.to_string_lossy().into_owned())
            } else {
                CoreError::from_io(e)
            }
        })?;

    let staging = sidecar_dir.join(".staging");
    let ready_dir = staging.join("ready");
    let backup_dir = staging.join("backup");
    let _ = fs::remove_dir_all(&staging).await;
    fs::create_dir_all(&ready_dir).await?;
    fs::create_dir_all(&backup_dir).await?;

    let result = async {
        // Phase 1: download, verify SHA-256, extract, and stage EVERY artifact before
        // touching any file in the live `sidecar_dir`.
        let mut entries = Vec::with_capacity(artifacts.len());
        let mut staged_moves: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
        for art in &artifacts {
            let (bytes, _) = fetch_bytes(
                client,
                cfg,
                &art.url,
                None,
                MAX_SIDECAR_DOWNLOAD_BYTES,
                None,
            )
            .await?;

            let actual_dl_hash = sha256_hex(&bytes);
            if !actual_dl_hash.eq_ignore_ascii_case(&art.download_sha256_hex) {
                return Err(CoreError::ChecksumMismatch {
                    expected: art.download_sha256_hex.to_ascii_lowercase(),
                    actual: actual_dl_hash,
                });
            }

            let staged_path = ready_dir.join(&art.install_rel_path);
            let target_path = sidecar_dir.join(&art.install_rel_path);
            let backup_path = backup_dir.join(&art.install_rel_path);
            if let Some(p) = staged_path.parent() {
                fs::create_dir_all(p).await?;
            }
            if let Some(p) = backup_path.parent() {
                fs::create_dir_all(p).await?;
            }

            let final_hash = match art.archive_format {
                ArchiveFormat::None => {
                    fs::write(&staged_path, &bytes).await?;
                    set_executable_if_unix(&staged_path)?;
                    actual_dl_hash
                }
                ArchiveFormat::Zip | ArchiveFormat::TarXz => {
                    let ext = match art.archive_format {
                        ArchiveFormat::Zip => "zip",
                        ArchiveFormat::TarXz => "tar.xz",
                        ArchiveFormat::None => unreachable!(),
                    };
                    let archive_path = staging.join(format!("{:?}.{ext}", art.kind));
                    let extract_dir = staging.join(format!("{:?}_extract", art.kind));
                    fs::create_dir_all(&extract_dir).await?;
                    fs::write(&archive_path, &bytes).await?;

                    extract_with_os_tar(&archive_path, &extract_dir).await?;
                    let bin_name = art.extract_bin_name.as_deref().ok_or_else(|| {
                        CoreError::InvalidRequest("missing extract_bin_name".into())
                    })?;
                    let extracted_bin =
                        find_regular_file(&extract_dir, bin_name).ok_or_else(|| {
                            CoreError::Internal(format!(
                                "archive did not contain expected binary '{bin_name}'"
                            ))
                        })?;
                    set_executable_if_unix(&extracted_bin)?;
                    let bin_hash = file_sha256_hex(&extracted_bin)?;
                    fs::rename(&extracted_bin, &staged_path).await?;
                    bin_hash
                }
            };

            staged_moves.push((staged_path, target_path, backup_path));
            entries.push(SidecarEntry {
                kind: art.kind,
                version: art.version.clone(),
                rel_path: art.install_rel_path.clone(),
                sha256_hex: final_hash,
            });
        }

        let local_manifest = SidecarManifest {
            bundle_version: upstream.bundle_version.clone(),
            yt_dlp_pair_tag: upstream.yt_dlp_pair_tag.clone(),
            entries,
        };
        local_manifest.validate()?;
        let json = serde_json::to_string_pretty(&local_manifest)
            .map_err(|e| CoreError::Internal(format!("serialize local manifest failed: {e}")))?;
        let manifest_staged = ready_dir.join(LOCAL_MANIFEST_FILENAME);
        let manifest_target = sidecar_dir.join(LOCAL_MANIFEST_FILENAME);
        let manifest_backup = backup_dir.join(LOCAL_MANIFEST_FILENAME);
        fs::write(&manifest_staged, json.as_bytes()).await?;
        staged_moves.push((manifest_staged, manifest_target, manifest_backup));

        // Phase 2: swap all staged files + manifest into place with rollback on any error.
        let mut applied: Vec<(PathBuf, PathBuf, bool)> = Vec::with_capacity(staged_moves.len());
        for (staged, target, backup) in staged_moves {
            if let Some(p) = target.parent()
                && let Err(err) = fs::create_dir_all(p).await
            {
                rollback_moves(&applied).await;
                return Err(CoreError::from_io(err));
            }
            let had_existing = target.exists();
            if had_existing && let Err(err) = replace_file(&target, &backup).await {
                rollback_moves(&applied).await;
                return Err(err);
            }
            if let Err(err) = replace_file(&staged, &target).await {
                if had_existing {
                    let _ = replace_file(&backup, &target).await;
                }
                rollback_moves(&applied).await;
                return Err(err);
            }
            applied.push((target, backup, had_existing));
        }
        Ok::<_, CoreError>(())
    }
    .await;

    let _ = fs::remove_dir_all(&staging).await;
    drop(_lock_file);
    result?;
    Ok(inspect_sidecar_status(
        sidecar_dir,
        upstream,
        Some(platform),
    ))
}

/// Runs SHA-256-verified `yt-dlp --dump-single-json` with pinned QuickJS (shell-free)
/// and parses the result into [`MediaInfo`].
pub async fn run_yt_dlp_extract(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
) -> Result<MediaInfo, CoreError> {
    let raw = run_yt_dlp_json(mgr, url, opts, false).await?;
    parse_yt_dlp_json(&raw)
}

/// Runs SHA-256-verified `yt-dlp --flat-playlist --dump-single-json` and parses [`PlaylistInfo`].
pub async fn run_yt_dlp_extract_playlist(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
) -> Result<PlaylistInfo, CoreError> {
    let raw = run_yt_dlp_json(mgr, url, opts, true).await?;
    parse_yt_dlp_playlist_json(&raw)
}

async fn run_yt_dlp_json(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
    playlist: bool,
) -> Result<String, CoreError> {
    // Verify the paired yt-dlp + yt-dlp-ejs + QuickJS binaries/scripts before execution.
    let yt_dlp_path = mgr.resolve_verified(SidecarKind::YtDlp)?;
    let _ejs_path = mgr.resolve_verified(SidecarKind::YtDlpEjs)?;
    let qjs_path = mgr.resolve_verified(SidecarKind::QuickJs)?;

    let args = build_yt_dlp_info_args(url, opts, Some(&qjs_path), playlist)?;
    let mut cmd = Command::new(&yt_dlp_path);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::ExtractorUnavailable(format!("failed to start yt-dlp: {e}")))?;
    let child_pid = child.id();

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::Internal("missing yt-dlp stdout pipe".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CoreError::Internal("missing yt-dlp stderr pipe".into()))?;

    let out_task = tokio::spawn(read_bounded(stdout, MAX_MANIFEST_BYTES));
    let err_task = tokio::spawn(read_bounded(stderr, 64 * 1024));

    let status = match tokio::time::timeout(YT_DLP_TIMEOUT, child.wait()).await {
        Ok(res) => res.map_err(|e| CoreError::Internal(format!("yt-dlp wait failed: {e}")))?,
        Err(_) => {
            terminate_process_tree(child_pid).await;
            let _ = child.kill().await;
            out_task.abort();
            err_task.abort();
            return Err(CoreError::NetworkTimeout(
                "yt-dlp metadata lookup timed out".into(),
            ));
        }
    };

    let out_bytes = out_task
        .await
        .map_err(|_| CoreError::Internal("yt-dlp stdout reader panicked".into()))??;
    let err_bytes = err_task
        .await
        .map_err(|_| CoreError::Internal("yt-dlp stderr reader panicked".into()))??;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&err_bytes);
        let safe_err = crate::redact::redact_urls_in_text(stderr_text.trim());
        if safe_err.to_ascii_lowercase().contains("drm") {
            return Err(CoreError::DrmUnsupported("stream is DRM-protected".into()));
        }
        return Err(CoreError::Internal(format!(
            "yt-dlp exited with status {status}: {safe_err}"
        )));
    }

    String::from_utf8(out_bytes)
        .map_err(|_| CoreError::InvalidRequest("yt-dlp output was not valid UTF-8".into()))
}

/// Opt-outable GitHub Releases latest-version check result (no telemetry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
}

/// Checks `https://api.github.com/repos/{repo}/releases/latest` (zero auth, zero telemetry).
pub async fn check_github_release_update(
    client: &Client,
    repo: &str,
    current_version: &str,
) -> Result<UpdateCheckResult, CoreError> {
    if !repo.contains('/') || repo.contains(['?', '#', ' ']) {
        return Err(CoreError::InvalidRequest(
            "invalid GitHub repository slug".into(),
        ));
    }
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let resp = client
        .get(&url)
        .header(
            reqwest::header::USER_AGENT,
            format!("afflux/{current_version}"),
        )
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| CoreError::from_reqwest(&e))?;

    if !resp.status().is_success() {
        return Err(CoreError::Internal(format!(
            "update check returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| CoreError::from_reqwest(&e))?;
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| CoreError::Internal(format!("invalid update JSON: {e}")))?;
    let tag = val
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::InvalidRequest("release response missing tag_name".into()))?;
    let release_url = val
        .get("html_url")
        .and_then(Value::as_str)
        .filter(|u| validate_http_url(u).is_ok())
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{repo}/releases/latest"));

    let latest_clean = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let current_clean = current_version
        .strip_prefix('v')
        .unwrap_or(current_version)
        .to_string();
    let update_available = is_newer_semver(&latest_clean, &current_clean);

    Ok(UpdateCheckResult {
        current_version: current_clean,
        latest_version: latest_clean,
        update_available,
        release_url,
    })
}

/// Compares `X.Y.Z[-pre]` strings conservatively (returns `true` only when `candidate > current`).
pub fn is_newer_semver(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| -> Option<((u64, u64, u64), Option<String>)> {
        let s = s.trim().strip_prefix('v').unwrap_or(s.trim());
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p.to_string())),
            None => (s, None),
        };
        let mut parts = core.split('.');
        let maj = parts.next()?.parse().ok()?;
        let min = parts.next()?.parse().ok()?;
        let pat = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(((maj, min, pat), pre))
    };
    let (Some((c_core, c_pre)), Some((cur_core, cur_pre))) = (parse(candidate), parse(current))
    else {
        return false;
    };
    if c_core != cur_core {
        return c_core > cur_core;
    }
    match (c_pre, cur_pre) {
        (None, Some(_)) => true,  // stable beats pre-release of same version
        (Some(_), None) => false, // pre-release does not beat stable
        (Some(a), Some(b)) => compare_prerelease(&a, &b) == std::cmp::Ordering::Greater,
        (None, None) => false,
    }
}

/// SemVer 2.0.0 §11.4 dot-separated pre-release comparison (numeric identifiers sort numerically).
fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ap), Some(bp)) => {
                if ap == bp {
                    continue;
                }
                match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => return an.cmp(&bn),
                    (Ok(_), Err(_)) => return std::cmp::Ordering::Less,
                    (Err(_), Ok(_)) => return std::cmp::Ordering::Greater,
                    (Err(_), Err(_)) => return ap.cmp(bp),
                }
            }
        }
    }
}

async fn read_bounded(
    mut reader: impl AsyncReadExt + Unpin,
    cap: usize,
) -> Result<Vec<u8>, CoreError> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > cap {
            return Err(CoreError::InvalidRequest(
                "subprocess output exceeded allowed limit".into(),
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

async fn replace_file(src: &Path, dst: &Path) -> Result<(), CoreError> {
    #[cfg(windows)]
    if dst.exists() {
        fs::remove_file(dst).await?;
    }
    fs::rename(src, dst).await?;
    Ok(())
}

async fn rollback_moves(applied: &[(PathBuf, PathBuf, bool)]) {
    for (target, backup, had_existing) in applied.iter().rev() {
        if *had_existing {
            let _ = replace_file(backup, target).await;
        } else {
            let _ = fs::remove_file(target).await;
        }
    }
}

fn system_tar_path() -> Result<PathBuf, CoreError> {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let p = PathBuf::from(root).join("System32").join("tar.exe");
        if p.is_file() {
            return Ok(p);
        }
        Err(CoreError::Internal(
            "system tar.exe not found in System32".into(),
        ))
    }
    #[cfg(unix)]
    {
        for candidate in ["/usr/bin/tar", "/bin/tar"] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return Ok(p);
            }
        }
        Err(CoreError::Internal(
            "system tar not found in /usr/bin/tar or /bin/tar".into(),
        ))
    }
}

async fn terminate_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let taskkill = PathBuf::from(root).join("System32").join("taskkill.exe");
        if taskkill.is_file() {
            let _ = Command::new(taskkill)
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: sends SIGKILL to the dedicated process group created via `process_group(0)`.
        #[allow(unsafe_code)]
        unsafe {
            let _ = libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

async fn extract_with_os_tar(archive: &Path, dest: &Path) -> Result<(), CoreError> {
    let tar_path = system_tar_path()?;
    let status = Command::new(tar_path)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(|e| CoreError::Internal(format!("failed to invoke system tar: {e}")))?;
    if !status.success() {
        return Err(CoreError::Internal(format!(
            "system tar extraction failed with status {status}"
        )));
    }
    Ok(())
}

fn find_regular_file(dir: &Path, target_name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let meta = std::fs::symlink_metadata(entry.path()).ok()?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(target_name))
        {
            return Some(entry.path());
        }
        if meta.is_dir()
            && let Some(found) = find_regular_file(&entry.path(), target_name)
        {
            return Some(found);
        }
    }
    None
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.trim().is_empty() {
        return false;
    }
    let p = Path::new(rel);
    !p.is_absolute() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

fn set_executable_if_unix(path: &Path) -> Result<(), CoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms)?;
    }
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_upstream_manifest_is_valid_and_paired() {
        let manifest = UpstreamSidecarManifest::embedded().unwrap();
        for plat in ["windows-x86_64", "linux-x86_64", "linux-aarch64"] {
            let arts = manifest.artifacts_for_platform(plat);
            assert!(arts.iter().any(|a| a.kind == SidecarKind::YtDlp));
            assert!(arts.iter().any(|a| a.kind == SidecarKind::YtDlpEjs));
            assert!(arts.iter().any(|a| a.kind == SidecarKind::QuickJs));
            assert!(arts.iter().any(|a| a.kind == SidecarKind::Ffmpeg));
        }
    }

    #[test]
    fn semver_comparison_handles_prereleases() {
        assert!(is_newer_semver("0.2.0", "0.1.0"));
        assert!(is_newer_semver("v0.2.0", "0.2.0-alpha.1"));
        assert!(!is_newer_semver("0.2.0-alpha.1", "0.2.0"));
        assert!(!is_newer_semver("0.1.0", "0.1.0"));
        assert!(is_newer_semver("0.2.0-alpha.2", "0.2.0-alpha.1"));
        assert!(is_newer_semver("0.2.0-alpha.10", "0.2.0-alpha.9"));
        assert!(is_newer_semver("0.2.0-rc.10", "0.2.0-rc.2"));
        assert!(!is_newer_semver("invalid", "0.1.0"));
    }

    #[test]
    fn inspect_reports_not_ready_when_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = UpstreamSidecarManifest::embedded().unwrap();
        let report = inspect_sidecar_status(tmp.path(), &manifest, Some("windows-x86_64"));
        assert!(!report.ready);
        assert_eq!(report.items.len(), 4);
        assert!(report.items.iter().all(|i| !i.installed && !i.verified));
    }
}
