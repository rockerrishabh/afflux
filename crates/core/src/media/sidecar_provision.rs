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
    ExtractOptions, MuxRequest, SidecarEntry, SidecarKind, SidecarManager, SidecarManifest,
    build_ffmpeg_mux_args, build_yt_dlp_info_args, parse_yt_dlp_json, parse_yt_dlp_playlist_json,
};
use crate::media::{
    MAX_MANIFEST_BYTES, MediaDownloaderConfig, MediaInfo, PlaylistInfo, build_media_http_client,
    build_media_stream_client, fetch_bytes, validate_http_url,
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

/// Maximum time allowed for a single `ffmpeg` stream-copy mux operation.
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(600);

/// Safety cap for a single direct progressive track downloaded inside an adaptive pair.
const MAX_DIRECT_TRACK_BYTES: u64 = 20 * 1024 * 1024 * 1024;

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

/// Verification status for one sidecar item on disk (managed and/or system PATH).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarItemStatus {
    pub kind: SidecarKind,
    pub version: String,
    pub installed: bool,
    pub verified: bool,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub update_available: bool,
    #[serde(default)]
    pub system_path: Option<String>,
    #[serde(default)]
    pub system_version: Option<String>,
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

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn apply_no_window_tokio(cmd: &mut Command) {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = cmd;
}

fn find_on_path(candidates: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if !dir.is_dir() {
            continue;
        }
        for name in candidates {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            #[cfg(windows)]
            if !name.ends_with(".exe") {
                let with_exe = dir.join(format!("{name}.exe"));
                if with_exe.is_file() {
                    return Some(with_exe);
                }
            }
        }
    }
    None
}

/// Checks read-only whether a matching tool exists on `PATH` without executing it.
///
/// Afflux only executes SHA-256-verified managed binaries under `sidecar_dir`, so
/// PATH presence is purely informational and never triggers a subprocess probe.
fn detect_system_sidecar(kind: SidecarKind) -> (Option<String>, Option<String>) {
    let names: &[&str] = match kind {
        SidecarKind::YtDlp => &["yt-dlp"],
        SidecarKind::Ffmpeg => &["ffmpeg"],
        SidecarKind::QuickJs => &["qjs", "quickjs"],
        SidecarKind::YtDlpEjs => return (None, None),
    };
    let Some(path) = find_on_path(names) else {
        return (None, None);
    };
    (Some(path.to_string_lossy().into_owned()), None)
}

fn acquire_sidecar_lock(sidecar_dir: &Path) -> Result<std::fs::File, CoreError> {
    let lock_path = sidecar_dir.join(".afflux.sidecar.lock");
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .and_then(|f| {
            f.try_lock().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "another sidecar operation is already running",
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
        })
}

/// Removes only Afflux-managed sidecar artifacts and the local manifest from
/// `sidecar_dir`, holding `.afflux.sidecar.lock` to avoid racing with an install.
/// Never touches unrelated files, `.staging`, or system `PATH` tools.
pub fn remove_sidecars(
    sidecar_dir: &Path,
    upstream: &UpstreamSidecarManifest,
    platform: Option<&str>,
) -> Result<SidecarStatusReport, CoreError> {
    if sidecar_dir.is_dir() {
        let _lock = acquire_sidecar_lock(sidecar_dir)?;
        let mut errors = Vec::new();
        let mut candidate_rel_paths: BTreeSet<String> = BTreeSet::new();
        candidate_rel_paths.insert(LOCAL_MANIFEST_FILENAME.to_string());
        if let Some(plat) = platform {
            for art in upstream.artifacts_for_platform(plat) {
                if is_safe_rel_path(&art.install_rel_path) {
                    candidate_rel_paths.insert(art.install_rel_path.clone());
                }
            }
        }
        if let Ok(local) = load_local_manifest(sidecar_dir) {
            for entry in &local.entries {
                if is_safe_rel_path(&entry.rel_path) {
                    candidate_rel_paths.insert(entry.rel_path.clone());
                }
            }
        }

        let mut parent_dirs = BTreeSet::new();
        for rel in candidate_rel_paths {
            let path = sidecar_dir.join(&rel);
            if let Some(parent) = path.parent()
                && parent != sidecar_dir
            {
                parent_dirs.insert(parent.to_path_buf());
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => errors.push(format!("{rel}: {e}")),
            }
        }

        // Remove empty managed subdirectories (deepest first); ignore non-empty errors.
        let mut dirs: Vec<PathBuf> = parent_dirs.into_iter().collect();
        dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for dir in dirs {
            let _ = std::fs::remove_dir(&dir);
        }

        if !errors.is_empty() {
            return Err(CoreError::Internal(format!(
                "failed to remove managed sidecar files: {}",
                errors.join("; ")
            )));
        }
    }
    Ok(inspect_sidecar_status(sidecar_dir, upstream, platform))
}

/// Inspects `sidecar_dir` against `manifest` (and checks system PATH read-only).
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
        let local_entry = local_manifest.as_ref().and_then(|lm| lm.entry(art.kind));
        let installed_version = installed
            .then(|| local_entry.map(|e| e.version.clone()))
            .flatten();
        let verified = installed
            && manifest_matches
            && local_entry.is_some_and(|e| {
                e.version == art.version
                    && e.rel_path == art.install_rel_path
                    && file_sha256_hex(&path)
                        .is_ok_and(|actual| actual.eq_ignore_ascii_case(&e.sha256_hex))
            });
        let update_available = installed
            && !verified
            && installed_version
                .as_deref()
                .is_some_and(|v| v != art.version);
        if !verified {
            all_ready = false;
        }
        let (system_path, system_version) = detect_system_sidecar(art.kind);
        items.push(SidecarItemStatus {
            kind: art.kind,
            version: art.version.clone(),
            installed,
            verified,
            installed_version,
            update_available,
            system_path,
            system_version,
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
    let _lock_file = acquire_sidecar_lock(sidecar_dir)?;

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

async fn wait_stop_signal(
    rx: Option<&mut tokio::sync::watch::Receiver<crate::ControlSignal>>,
) -> crate::ControlSignal {
    match rx {
        Some(stop_rx) => loop {
            let s = *stop_rx.borrow();
            if matches!(
                s,
                crate::ControlSignal::Pause
                    | crate::ControlSignal::Cancel
                    | crate::ControlSignal::Shutdown
            ) {
                return s;
            }
            if stop_rx.changed().await.is_err() {
                std::future::pending::<crate::ControlSignal>().await;
            }
        },
        None => std::future::pending::<crate::ControlSignal>().await,
    }
}

/// Runs SHA-256-verified `yt-dlp --dump-single-json` with pinned QuickJS (shell-free)
/// and parses the result into [`MediaInfo`].
pub async fn run_yt_dlp_extract(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
) -> Result<MediaInfo, CoreError> {
    let raw = run_yt_dlp_json_cancellable(mgr, url, opts, false, None).await?;
    parse_yt_dlp_json(&raw)
}

/// Cancellation-aware variant of [`run_yt_dlp_extract`] that terminates the entire
/// `yt-dlp` helper process tree (including JS runtime descendants) when `stop_rx`
/// receives `Cancel` or `Shutdown`.
pub async fn run_yt_dlp_extract_cancellable(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
    stop_rx: tokio::sync::watch::Receiver<crate::ControlSignal>,
) -> Result<MediaInfo, CoreError> {
    let raw = run_yt_dlp_json_cancellable(mgr, url, opts, false, Some(stop_rx)).await?;
    parse_yt_dlp_json(&raw)
}

/// Runs SHA-256-verified `yt-dlp --flat-playlist --dump-single-json` and parses [`PlaylistInfo`].
pub async fn run_yt_dlp_extract_playlist(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
) -> Result<PlaylistInfo, CoreError> {
    let raw = run_yt_dlp_json_cancellable(mgr, url, opts, true, None).await?;
    parse_yt_dlp_playlist_json(&raw)
}

/// Cancellation-aware variant of [`run_yt_dlp_extract_playlist`] that terminates the
/// entire `yt-dlp` helper process tree when `stop_rx` receives `Cancel` or `Shutdown`.
pub async fn run_yt_dlp_extract_playlist_cancellable(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
    stop_rx: tokio::sync::watch::Receiver<crate::ControlSignal>,
) -> Result<PlaylistInfo, CoreError> {
    let raw = run_yt_dlp_json_cancellable(mgr, url, opts, true, Some(stop_rx)).await?;
    parse_yt_dlp_playlist_json(&raw)
}

async fn run_yt_dlp_json_cancellable(
    mgr: &SidecarManager,
    url: &str,
    opts: &ExtractOptions,
    playlist: bool,
    mut stop_rx: Option<tokio::sync::watch::Receiver<crate::ControlSignal>>,
) -> Result<String, CoreError> {
    // Verify the paired yt-dlp + yt-dlp-ejs + QuickJS binaries/scripts before execution.
    let yt_dlp_path = mgr.resolve_verified(SidecarKind::YtDlp)?;
    let _ejs_path = mgr.resolve_verified(SidecarKind::YtDlpEjs)?;
    let qjs_path = mgr.resolve_verified(SidecarKind::QuickJs)?;

    let args = build_yt_dlp_info_args(url, opts, Some(&qjs_path), playlist)?;
    let mut cmd = Command::new(&yt_dlp_path);
    apply_no_window_tokio(&mut cmd);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let total_started = std::time::Instant::now();
    let spawn_started = std::time::Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::ExtractorUnavailable(format!("failed to start yt-dlp: {e}")))?;
    let spawn_ms = spawn_started.elapsed().as_millis();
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
    let err_task = tokio::spawn(read_drain_bounded(stderr, 64 * 1024));

    let extract_started = std::time::Instant::now();
    let status = tokio::select! {
        wait_res = tokio::time::timeout(YT_DLP_TIMEOUT, child.wait()) => match wait_res {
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
        },
        sig = wait_stop_signal(stop_rx.as_mut()) => {
            terminate_process_tree(child_pid).await;
            let _ = child.kill().await;
            out_task.abort();
            err_task.abort();
            return Err(CoreError::Internal(if sig == crate::ControlSignal::Cancel {
                "canceled".into()
            } else {
                "daemon stopped".into()
            }));
        }
    };
    let extract_ms = extract_started.elapsed().as_millis();
    let total_ms = total_started.elapsed().as_millis();
    tracing::info!(
        playlist,
        spawn_ms,
        extract_ms,
        total_ms,
        "yt-dlp metadata extraction finished"
    );

    let out_bytes = out_task
        .await
        .map_err(|_| CoreError::Internal("yt-dlp stdout reader panicked".into()))??;
    let (err_bytes, err_truncated) = err_task
        .await
        .map_err(|_| CoreError::Internal("yt-dlp stderr reader panicked".into()))??;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&err_bytes);
        let safe_err = crate::redact::redact_urls_in_text(stderr_text.trim());
        let suffix = if err_truncated { " ...[truncated]" } else { "" };
        if safe_err.to_ascii_lowercase().contains("drm") {
            return Err(CoreError::DrmUnsupported("stream is DRM-protected".into()));
        }
        return Err(CoreError::Internal(format!(
            "yt-dlp exited with status {status}: {safe_err}{suffix}"
        )));
    }

    String::from_utf8(out_bytes)
        .map_err(|_| CoreError::InvalidRequest("yt-dlp output was not valid UTF-8".into()))
}

/// Request describing an adaptive HLS/DASH (or video+audio pair) download and `ffmpeg` mux.
#[derive(Debug, Clone)]
pub struct AdaptiveDownloadRequest {
    pub source_url: String,
    pub video_url: String,
    pub audio_url: Option<String>,
    pub output_dir: PathBuf,
    pub filename: Option<String>,
    pub audio_only: bool,
    pub headers: std::collections::BTreeMap<String, String>,
    pub audio_headers: std::collections::BTreeMap<String, String>,
    pub cookies: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub proxy_url: Option<String>,
    /// Deterministic staging dir (`.afflux-stage-{id}`) for resumable Pause/restart.
    /// When `None`, uses a temporary `.afflux-media-*` dir removed on completion or exit.
    pub stage_dir: Option<PathBuf>,
    /// When `true` and not `audio_only`, muxes output (and checked subtitles) into `.mkv`.
    pub save_as_mkv: bool,
    /// Optional subtitle tracks to mux (when `save_as_mkv`) or save as sidecar files (`.mp4`).
    pub subtitles: Vec<crate::auth::AdaptiveSubtitleSpec>,
    /// Optional thumbnail URL to embed via `attached_pic` (best-effort; skipped on error).
    pub thumbnail_url: Option<String>,
}

/// Removes any abandoned `.afflux-media-*` staging directories left behind after a crash.
pub fn sweep_stale_adaptive_dirs(output_dir: &Path) -> usize {
    sweep_orphaned_adaptive_dirs(output_dir, &std::collections::HashSet::new())
}

/// Removes legacy `.afflux-media-*` dirs and any `.afflux-stage-<id>` dirs whose ID is
/// not in `keep_ids` (active, paused, or queued adaptive jobs).
pub fn sweep_orphaned_adaptive_dirs(
    output_dir: &Path,
    keep_ids: &std::collections::HashSet<u64>,
) -> usize {
    let Ok(entries) = std::fs::read_dir(output_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let is_legacy = name.starts_with(".afflux-media-");
        let is_orphan_stage = name
            .strip_prefix(".afflux-stage-")
            .and_then(|rest| rest.parse::<u64>().ok())
            .is_some_and(|id| !keep_ids.contains(&id));
        if (is_legacy || is_orphan_stage) && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// RAII guard that removes a staging directory even if the owning task is cancelled or panics.
/// Call [`StagingDirGuard::disarm`] on Pause/Shutdown to preserve cached segments for resume.
struct StagingDirGuard(Option<PathBuf>);

impl StagingDirGuard {
    fn new(dir: PathBuf) -> Self {
        Self(Some(dir))
    }

    fn disarm(mut self) {
        self.0 = None;
    }

    async fn cleanup(mut self) {
        if let Some(dir) = self.0.as_ref() {
            let _ = fs::remove_dir_all(dir).await;
        }
        // Only disarm Drop after remove_dir_all finishes so cancellation mid-await still cleans up.
        self.0 = None;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            // Avoid blocking a Tokio worker thread when cancelled mid-transfer.
            let _ = std::thread::Builder::new()
                .name("afflux-stage-clean".into())
                .spawn(move || {
                    let _ = std::fs::remove_dir_all(dir);
                });
        }
    }
}

/// Drains a child output pipe to EOF so the subprocess never blocks on a full pipe,
/// while retaining at most `cap` bytes for diagnostics and marking truncation.
async fn read_drain_bounded(
    mut reader: impl AsyncReadExt + Unpin,
    cap: usize,
) -> Result<(Vec<u8>, bool), CoreError> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(out.len());
        if room > 0 {
            out.extend_from_slice(&buf[..n.min(room)]);
        }
        if n > room {
            truncated = true;
        }
    }
    Ok((out, truncated))
}

/// Runs SHA-256-verified `ffmpeg` stream-copy muxing (no re-encoding, no shell).
pub async fn run_ffmpeg_mux(mgr: &SidecarManager, req: &MuxRequest) -> Result<(), CoreError> {
    run_ffmpeg_mux_cancellable(mgr, req, None).await
}

/// Cancellation-aware variant of [`run_ffmpeg_mux`] that terminates the entire `ffmpeg`
/// process tree when `stop_rx` receives `Cancel` or `Shutdown`.
pub async fn run_ffmpeg_mux_cancellable(
    mgr: &SidecarManager,
    req: &MuxRequest,
    stop_rx: Option<&mut tokio::sync::watch::Receiver<crate::ControlSignal>>,
) -> Result<(), CoreError> {
    let ffmpeg_path = mgr.resolve_verified(SidecarKind::Ffmpeg)?;
    let args = build_ffmpeg_mux_args(req)?;
    let mut cmd = Command::new(&ffmpeg_path);
    apply_no_window_tokio(&mut cmd);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::ExtractorUnavailable(format!("failed to start ffmpeg: {e}")))?;
    let child_pid = child.id();
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CoreError::Internal("missing ffmpeg stderr pipe".into()))?;
    let err_task = tokio::spawn(read_drain_bounded(stderr, 64 * 1024));

    let status = tokio::select! {
        wait_res = tokio::time::timeout(FFMPEG_TIMEOUT, child.wait()) => match wait_res {
            Ok(res) => res.map_err(|e| CoreError::Internal(format!("ffmpeg wait failed: {e}")))?,
            Err(_) => {
                terminate_process_tree(child_pid).await;
                let _ = child.kill().await;
                err_task.abort();
                return Err(CoreError::NetworkTimeout("ffmpeg mux timed out".into()));
            }
        },
        sig = wait_stop_signal(stop_rx) => {
            terminate_process_tree(child_pid).await;
            let _ = child.kill().await;
            err_task.abort();
            return Err(CoreError::Internal(if sig == crate::ControlSignal::Cancel {
                "canceled".into()
            } else {
                "daemon stopped before mux completed".into()
            }));
        }
    };
    let (err_bytes, truncated) = err_task
        .await
        .map_err(|_| CoreError::Internal("ffmpeg stderr reader panicked".into()))??;
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&err_bytes);
        let safe_err = crate::redact::redact_urls_in_text(stderr_text.trim());
        let suffix = if truncated { " ...[truncated]" } else { "" };
        return Err(CoreError::Internal(format!(
            "ffmpeg exited with status {status}: {safe_err}{suffix}"
        )));
    }
    Ok(())
}

/// Segment-level checkpoint persisted as `adaptive-state.json` inside the deterministic
/// per-download staging dir. Intentionally stores ONLY completed segment indices and
/// counts — never raw signed CDN URLs, cookies, or headers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveCheckpoint {
    pub total_video: usize,
    pub total_audio: usize,
    pub completed_video: Vec<usize>,
    pub completed_audio: Vec<usize>,
}

impl AdaptiveCheckpoint {
    pub fn load(stage_dir: &Path) -> Self {
        std::fs::read_to_string(stage_dir.join("adaptive-state.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, stage_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(stage_dir)?;
        let path = stage_dir.join("adaptive-state.json");
        let tmp = stage_dir.join("adaptive-state.json.tmp");
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &path)
    }

    pub fn is_video_done(&self, idx: usize) -> bool {
        self.completed_video.contains(&idx)
    }

    pub fn is_audio_done(&self, idx: usize) -> bool {
        self.completed_audio.contains(&idx)
    }
}

/// Deterministic staging dir for resumable adaptive HLS/DASH downloads.
pub fn adaptive_staging_dir(output_dir: &Path, download_id: u64) -> PathBuf {
    output_dir.join(format!(".afflux-stage-{download_id}"))
}

/// Unique staging `.mkv` path inside `output_dir` so live recordings never overwrite
/// existing files before atomic collision-safe publication via [`publish_no_replace`].
pub fn unique_live_staging_path(output_dir: &Path, download_id: u64) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    output_dir.join(format!(".afflux-live-{download_id}-{unique}.mkv"))
}

/// Result returned when [`record_live_stream_mkv`] finishes.
#[derive(Debug, Clone)]
pub struct LiveRecordOutcome {
    pub output_path: PathBuf,
    /// Set when recording ended due to `ControlSignal::Cancel` or `ControlSignal::Shutdown`.
    /// On `Cancel`, the staged partial file is removed before returning.
    pub stopped_by: Option<crate::ControlSignal>,
}

/// Records a live stream into a crash-safe Matroska (`.mkv`) file using `ffmpeg`,
/// bounded by `max_secs` and `max_bytes`.
///
/// Policy:
/// - Proxy credentials (HTTP/HTTPS only) are passed via child environment (`http_proxy` /
///   `https_proxy`), never argv. Unsupported schemes (e.g. `socks5://`) return an error
///   rather than silently bypassing the user's proxy.
/// - Sends `q\n` to stdin when `stop_rx` triggers so FFmpeg finalizes the MKV cleanly.
/// - On `ControlSignal::Cancel`, the partial staged file is deleted and `stopped_by` is
///   `Some(ControlSignal::Cancel)` so callers mark the job `Canceled`.
/// - On normal exit, timeout limit, or `Shutdown`, both layers of `child.wait()`, exit
///   status, and non-empty output file existence are verified before returning `Ok`.
pub async fn record_live_stream_mkv(
    mgr: &SidecarManager,
    req: &crate::media::extractor::LiveRecordRequest,
    mut stop_rx: tokio::sync::watch::Receiver<crate::ControlSignal>,
) -> Result<LiveRecordOutcome, CoreError> {
    let ffmpeg_path = mgr.resolve_verified(SidecarKind::Ffmpeg)?;
    let args = crate::media::extractor::build_ffmpeg_live_record_args(req)?;
    if let Some(parent) = req.output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut cmd = Command::new(&ffmpeg_path);
    apply_no_window_tokio(&mut cmd);
    if let Some(proxy_raw) = &req.proxy_url {
        let parsed = url::Url::parse(proxy_raw.trim())
            .map_err(|_| CoreError::InvalidRequest("invalid proxy URL".into()))?;
        match parsed.scheme() {
            "http" | "https" => {
                cmd.env("http_proxy", parsed.as_str())
                    .env("https_proxy", parsed.as_str())
                    .env("HTTP_PROXY", parsed.as_str())
                    .env("HTTPS_PROXY", parsed.as_str());
            }
            other => {
                return Err(CoreError::InvalidRequest(format!(
                    "proxy scheme '{other}' is not supported for ffmpeg live recording"
                )));
            }
        }
    }
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::ExtractorUnavailable(format!("failed to start ffmpeg: {e}")))?;
    let child_pid = child.id();
    let mut stdin = child.stdin.take();
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CoreError::Internal("missing ffmpeg stderr pipe".into()))?;
    let mut err_task = Some(tokio::spawn(read_drain_bounded(stderr, 64 * 1024)));

    let max_wait = Duration::from_secs(req.max_secs.clamp(10, 24 * 60 * 60).saturating_add(30));
    let timeout_fut = tokio::time::sleep(max_wait);
    tokio::pin!(timeout_fut);

    enum StopReason {
        Exited(std::process::ExitStatus),
        Signal(crate::ControlSignal),
        LimitReached,
    }

    let reason = tokio::select! {
        wait_res = child.wait() => {
            let status = wait_res.map_err(|e| CoreError::Internal(format!("ffmpeg wait failed: {e}")))?;
            StopReason::Exited(status)
        }
        sig = wait_stop_signal(Some(&mut stop_rx)) => StopReason::Signal(sig),
        _ = &mut timeout_fut => StopReason::LimitReached,
    };

    let (status, stopped_by) = match reason {
        StopReason::Exited(st) => (st, None),
        StopReason::Signal(sig) => {
            if let Some(ref mut si) = stdin {
                use tokio::io::AsyncWriteExt;
                let _ = si.write_all(b"q\n").await;
                let _ = si.flush().await;
            }
            drop(stdin);
            let st = match tokio::time::timeout(Duration::from_secs(8), child.wait()).await {
                Ok(Ok(st)) => st,
                Ok(Err(e)) => {
                    if let Some(t) = err_task.take() {
                        t.abort();
                    }
                    let _ = fs::remove_file(&req.output_path).await;
                    return Err(CoreError::Internal(format!("ffmpeg wait failed: {e}")));
                }
                Err(_) => {
                    terminate_process_tree(child_pid).await;
                    let _ = child.kill().await;
                    if let Some(t) = err_task.take() {
                        t.abort();
                    }
                    if sig == crate::ControlSignal::Cancel {
                        let _ = fs::remove_file(&req.output_path).await;
                        return Ok(LiveRecordOutcome {
                            output_path: req.output_path.clone(),
                            stopped_by: Some(crate::ControlSignal::Cancel),
                        });
                    }
                    let _ = fs::remove_file(&req.output_path).await;
                    return Err(CoreError::Internal(
                        "ffmpeg did not exit cleanly after stop signal".into(),
                    ));
                }
            };
            (st, Some(sig))
        }
        StopReason::LimitReached => {
            if let Some(ref mut si) = stdin {
                use tokio::io::AsyncWriteExt;
                let _ = si.write_all(b"q\n").await;
                let _ = si.flush().await;
            }
            drop(stdin);
            let st = match tokio::time::timeout(Duration::from_secs(8), child.wait()).await {
                Ok(Ok(st)) => st,
                Ok(Err(e)) => {
                    if let Some(t) = err_task.take() {
                        t.abort();
                    }
                    return Err(CoreError::Internal(format!("ffmpeg wait failed: {e}")));
                }
                Err(_) => {
                    terminate_process_tree(child_pid).await;
                    let _ = child.kill().await;
                    if let Some(t) = err_task.take() {
                        t.abort();
                    }
                    return Err(CoreError::NetworkTimeout(
                        "ffmpeg live record did not exit cleanly at limit".into(),
                    ));
                }
            };
            (st, None)
        }
    };

    let (err_bytes, truncated) = if let Some(t) = err_task.take() {
        t.await
            .map_err(|_| CoreError::Internal("ffmpeg stderr reader panicked".into()))??
    } else {
        (Vec::new(), false)
    };

    if stopped_by == Some(crate::ControlSignal::Cancel) {
        let _ = fs::remove_file(&req.output_path).await;
        return Ok(LiveRecordOutcome {
            output_path: req.output_path.clone(),
            stopped_by: Some(crate::ControlSignal::Cancel),
        });
    }

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&err_bytes);
        let safe_err = crate::redact::redact_urls_in_text(stderr_text.trim());
        let suffix = if truncated { " ...[truncated]" } else { "" };
        let _ = fs::remove_file(&req.output_path).await;
        return Err(CoreError::Internal(format!(
            "ffmpeg live record exited with status {status}: {safe_err}{suffix}"
        )));
    }

    let len = std::fs::metadata(&req.output_path)
        .map(|m| m.len())
        .unwrap_or(0);
    if len == 0 {
        let _ = fs::remove_file(&req.output_path).await;
        return Err(CoreError::Internal(
            "ffmpeg live record produced no output".into(),
        ));
    }

    Ok(LiveRecordOutcome {
        output_path: req.output_path.clone(),
        stopped_by,
    })
}

fn build_adaptive_headers(
    headers: &std::collections::BTreeMap<String, String>,
    cookies: Option<&str>,
    referer: Option<&str>,
    user_agent: Option<&str>,
) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in headers {
        let Ok(name) = reqwest::header::HeaderName::from_bytes(k.as_bytes()) else {
            continue;
        };
        let Ok(val) = reqwest::header::HeaderValue::from_str(v) else {
            continue;
        };
        map.insert(name, val);
    }
    if let Some(cookie) = cookies
        && let Ok(val) = reqwest::header::HeaderValue::from_str(cookie)
    {
        map.insert(reqwest::header::COOKIE, val);
    }
    if let Some(ref_val) = referer
        && let Ok(val) = reqwest::header::HeaderValue::from_str(ref_val)
    {
        map.insert(reqwest::header::REFERER, val);
    }
    if let Some(ua) = user_agent
        && let Ok(val) = reqwest::header::HeaderValue::from_str(ua)
    {
        map.insert(reqwest::header::USER_AGENT, val);
    }
    map
}

#[allow(clippy::too_many_arguments)]
async fn stream_direct_track(
    stream_client: &Client,
    url: &str,
    headers: &reqwest::header::HeaderMap,
    credential_origin: &url::Url,
    dest_path: &Path,
    shared_bytes: &std::sync::Arc<std::sync::atomic::AtomicU64>,
    offset: u64,
    progress: Option<&AdaptiveProgressCb>,
    limiter: Option<&crate::limiter::SpeedLimiter>,
) -> Result<u64, CoreError> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let mut current = validate_http_url(url)?;
    let mut resp = None;
    for _ in 0..=10 {
        let mut req = stream_client
            .get(current.clone())
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        let same_origin = current.scheme() == credential_origin.scheme()
            && current.host_str() == credential_origin.host_str()
            && current.port_or_known_default() == credential_origin.port_or_known_default();
        if same_origin {
            for (name, val) in headers {
                req = req.header(name, val);
            }
        } else if let Some(ua) = headers.get(reqwest::header::USER_AGENT) {
            req = req.header(reqwest::header::USER_AGENT, ua);
        }
        let r = req
            .send()
            .await
            .map_err(|e| CoreError::Internal(format!("track request failed: {e}")))?;
        if r.status().is_redirection() {
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| CoreError::InvalidRequest("redirect missing Location".into()))?;
            let resolved = crate::media::resolve_http_ref(&current, loc)?;
            current = validate_http_url(&resolved)?;
            continue;
        }
        resp = Some(r);
        break;
    }
    let resp = resp.ok_or_else(|| CoreError::InvalidRequest("too many redirects".into()))?;
    if !resp.status().is_success() {
        return Err(CoreError::Internal(format!(
            "track download failed with HTTP {}",
            resp.status().as_u16()
        )));
    }
    let mut file = fs::File::create(dest_path).await?;
    let total_hint = resp.content_length().map(|len| len.saturating_add(offset));
    let mut stream = resp.bytes_stream();
    let mut written: u64 = 0;
    let mut last_reported: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| CoreError::Internal(format!("track read error: {e}")))?;
        written = written.saturating_add(bytes.len() as u64);
        if written > MAX_DIRECT_TRACK_BYTES {
            return Err(CoreError::InvalidRequest("track exceeds size limit".into()));
        }
        if let Some(lim) = limiter {
            lim.acquire(bytes.len()).await;
        }
        file.write_all(&bytes).await?;
        let total_done = offset.saturating_add(written);
        shared_bytes.fetch_max(total_done, std::sync::atomic::Ordering::Relaxed);
        if let Some(cb) = &progress
            && written.saturating_sub(last_reported) >= 256 * 1024
        {
            last_reported = written;
            cb(total_done, total_hint);
        }
    }
    let final_done = offset.saturating_add(written);
    shared_bytes.fetch_max(final_done, std::sync::atomic::Ordering::Relaxed);
    if let Some(cb) = &progress {
        cb(final_done, total_hint);
    }
    file.flush().await?;
    Ok(written)
}

/// Optional live progress callback invoked as adaptive segments finish:
/// `(downloaded_bytes, estimated_total_bytes)`.
pub type AdaptiveProgressCb = std::sync::Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// Computes the sanitized final output filename for an adaptive request.
pub fn adaptive_output_filename(req: &AdaptiveDownloadRequest) -> String {
    pick_adaptive_output_name(req, req.audio_only && req.audio_url.is_none())
}

fn make_seg_progress_cb(
    shared_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    offset: u64,
    cb: Option<AdaptiveProgressCb>,
) -> Option<std::sync::Arc<impl Fn(crate::media::SegmentDownloadProgress) + Send + Sync + 'static>>
{
    let cb = cb?;
    Some(std::sync::Arc::new(
        move |p: crate::media::SegmentDownloadProgress| {
            let total_done = offset.saturating_add(p.downloaded_bytes);
            let monotonic_done = shared_bytes
                .fetch_max(total_done, std::sync::atomic::Ordering::Relaxed)
                .max(total_done);
            let est_total = if p.completed_segments > 0 && p.total_segments > p.completed_segments {
                Some(
                    p.downloaded_bytes
                        .saturating_mul(p.total_segments as u64)
                        .checked_div(p.completed_segments as u64)
                        .unwrap_or(0)
                        .saturating_add(offset)
                        .max(monotonic_done),
                )
            } else {
                None
            };
            cb(monotonic_done, est_total);
        },
    ))
}

#[allow(clippy::too_many_arguments)]
async fn download_track_source(
    client: &Client,
    stream_client: &Client,
    cfg: &MediaDownloaderConfig,
    raw_url: &str,
    headers: &reqwest::header::HeaderMap,
    credential_origin: &url::Url,
    audio_only_hint: bool,
    work_dir: &Path,
    tag: &str,
    shared_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    progress: Option<AdaptiveProgressCb>,
    limiter: Option<crate::limiter::SpeedLimiter>,
) -> Result<(PathBuf, Option<PathBuf>, bool), CoreError> {
    use crate::media::dash::{DashManifest, parse_mpd, select_dash_tracks};
    use crate::media::hls::{HlsMediaType, HlsPlaylist, parse_m3u8, select_variant};
    use crate::media::{QualitySelector, fetch_manifest_text_with_origin};

    let parsed = validate_http_url(raw_url)?;
    let lower_path = parsed.path().to_ascii_lowercase();
    let is_hls = lower_path.ends_with(".m3u8");
    let is_dash = lower_path.ends_with(".mpd");

    if !is_hls && !is_dash {
        let dest = work_dir.join(format!("{tag}.bin"));
        let offset = shared_bytes.load(std::sync::atomic::Ordering::Relaxed);
        stream_direct_track(
            stream_client,
            parsed.as_str(),
            headers,
            credential_origin,
            &dest,
            &shared_bytes,
            offset,
            progress.as_ref(),
            limiter.as_ref(),
        )
        .await?;
        return Ok((dest, None, audio_only_hint));
    }

    let (text, final_manifest_url) =
        fetch_manifest_text_with_origin(client, cfg, parsed.as_str(), Some(credential_origin))
            .await?;
    if is_hls || text.trim_start().starts_with("#EXTM3U") {
        let playlist = parse_m3u8(&text, final_manifest_url.as_str())?;
        match playlist {
            HlsPlaylist::Media(media) => {
                let dest = work_dir.join(format!("{tag}.ts"));
                let offset = shared_bytes.load(std::sync::atomic::Ordering::Relaxed);
                let seg_cb = make_seg_progress_cb(shared_bytes, offset, progress);
                crate::media::hls::download_hls_playlist(
                    client,
                    cfg,
                    &media,
                    &work_dir.join(format!("{tag}-segs")),
                    &dest,
                    Some(credential_origin),
                    seg_cb,
                )
                .await?;
                Ok((dest, None, audio_only_hint))
            }
            HlsPlaylist::Master(master) => {
                let selector = if audio_only_hint {
                    QualitySelector::AudioOnly
                } else {
                    QualitySelector::Best
                };
                let variant = select_variant(&master, &selector).ok_or_else(|| {
                    CoreError::InvalidRequest("no playable HLS variant found".into())
                })?;
                let v_url = validate_http_url(&variant.uri)?;
                // Scope child manifest credentials strictly to the trusted manifest origin.
                let (v_text, v_final_url) = fetch_manifest_text_with_origin(
                    client,
                    cfg,
                    v_url.as_str(),
                    Some(credential_origin),
                )
                .await?;
                let HlsPlaylist::Media(v_media) = parse_m3u8(&v_text, v_final_url.as_str())? else {
                    return Err(CoreError::InvalidRequest(
                        "nested HLS master playlists are not supported".into(),
                    ));
                };
                let v_dest = work_dir.join(format!("{tag}-video.ts"));
                let offset = shared_bytes.load(std::sync::atomic::Ordering::Relaxed);
                let v_cb = make_seg_progress_cb(shared_bytes.clone(), offset, progress.clone());
                crate::media::hls::download_hls_playlist(
                    client,
                    cfg,
                    &v_media,
                    &work_dir.join(format!("{tag}-vsegs")),
                    &v_dest,
                    Some(credential_origin),
                    v_cb,
                )
                .await?;

                let mut audio_dest = None;
                if !audio_only_hint && let Some(group) = &variant.audio_group {
                    let rendition = master
                        .renditions
                        .iter()
                        .find(|r| {
                            r.media_type == HlsMediaType::Audio
                                && r.group_id == *group
                                && r.uri.is_some()
                                && r.is_default
                        })
                        .or_else(|| {
                            master.renditions.iter().find(|r| {
                                r.media_type == HlsMediaType::Audio
                                    && r.group_id == *group
                                    && r.uri.is_some()
                            })
                        });
                    if let Some(uri) = rendition.and_then(|r| r.uri.as_deref()) {
                        let a_url = validate_http_url(uri)?;
                        let (a_text, a_final_url) = fetch_manifest_text_with_origin(
                            client,
                            cfg,
                            a_url.as_str(),
                            Some(credential_origin),
                        )
                        .await?;
                        if let HlsPlaylist::Media(a_media) =
                            parse_m3u8(&a_text, a_final_url.as_str())?
                        {
                            let a_path = work_dir.join(format!("{tag}-audio.ts"));
                            let offset = shared_bytes.load(std::sync::atomic::Ordering::Relaxed);
                            let a_cb = make_seg_progress_cb(shared_bytes, offset, progress);
                            crate::media::hls::download_hls_playlist(
                                client,
                                cfg,
                                &a_media,
                                &work_dir.join(format!("{tag}-asegs")),
                                &a_path,
                                Some(credential_origin),
                                a_cb,
                            )
                            .await?;
                            audio_dest = Some(a_path);
                        }
                    }
                }
                Ok((v_dest, audio_dest, audio_only_hint))
            }
        }
    } else {
        let manifest: DashManifest = parse_mpd(&text, final_manifest_url.as_str())?;
        let selector = if audio_only_hint {
            QualitySelector::AudioOnly
        } else {
            QualitySelector::Best
        };
        let (video_opt, audio_opt) = select_dash_tracks(&manifest, &selector);
        let effective_audio_only = video_opt.is_none();
        let Some(primary_rep) = video_opt.or(audio_opt) else {
            return Err(CoreError::InvalidRequest(
                "no playable DASH representation".into(),
            ));
        };
        let v_dest = work_dir.join(if effective_audio_only {
            format!("{tag}-audio.m4a")
        } else {
            format!("{tag}-video.m4v")
        });
        let offset = shared_bytes.load(std::sync::atomic::Ordering::Relaxed);
        let v_cb = make_seg_progress_cb(shared_bytes.clone(), offset, progress.clone());
        crate::media::dash::download_dash_representation(
            client,
            cfg,
            primary_rep,
            &work_dir.join(format!("{tag}-vsegs")),
            &v_dest,
            Some(credential_origin),
            v_cb,
        )
        .await?;
        let mut audio_dest = None;
        if video_opt.is_some()
            && let Some(audio_rep) = audio_opt
        {
            let a_dest = work_dir.join(format!("{tag}-audio.m4a"));
            let offset = shared_bytes.load(std::sync::atomic::Ordering::Relaxed);
            let a_cb = make_seg_progress_cb(shared_bytes, offset, progress);
            crate::media::dash::download_dash_representation(
                client,
                cfg,
                audio_rep,
                &work_dir.join(format!("{tag}-asegs")),
                &a_dest,
                Some(credential_origin),
                a_cb,
            )
            .await?;
            audio_dest = Some(a_dest);
        }
        Ok((v_dest, audio_dest, effective_audio_only))
    }
}

fn pick_adaptive_output_name(req: &AdaptiveDownloadRequest, audio_only: bool) -> String {
    let target_ext = if audio_only {
        "m4a"
    } else if req.save_as_mkv {
        "mkv"
    } else {
        "mp4"
    };
    let ensure_ext = |raw: &str| -> String {
        let lower = raw.to_ascii_lowercase();
        let stem = if let Some((s, ext)) = raw.rsplit_once('.') {
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "m4a" | "mkv" | "webm" | "ts" | "m3u8" | "mpd" | "mov" | "flv" | "mp3"
            ) {
                s
            } else {
                raw
            }
        } else {
            raw
        };
        if !audio_only && !req.save_as_mkv && lower.ends_with(".mp4") {
            return raw.to_string();
        }
        if !audio_only && req.save_as_mkv && lower.ends_with(".mkv") {
            return raw.to_string();
        }
        if audio_only && lower.ends_with(".m4a") {
            return raw.to_string();
        }
        format!("{stem}.{target_ext}")
    };

    if let Some(name) = req
        .filename
        .as_deref()
        .and_then(crate::http_parse::sanitize_filename)
        && let Some(clean) = crate::http_parse::sanitize_filename(&ensure_ext(&name))
    {
        return clean;
    }
    if let Ok(u) = url::Url::parse(&req.video_url)
        && let Some(raw) = u.path_segments().and_then(|mut s| s.next_back())
        && !raw.is_empty()
        && let Some(clean) = crate::http_parse::sanitize_filename(&ensure_ext(raw))
    {
        return clean;
    }
    format!("afflux-media.{target_ext}")
}

/// Publishes `staged_out` into `output_dir` using `desired_name` with collision-safe
/// atomic `hard_link` (never overwrites an existing file on Unix or Windows).
pub fn publish_no_replace(
    output_dir: &Path,
    staged_out: &Path,
    desired_name: &str,
) -> Result<PathBuf, CoreError> {
    let base_clean = crate::http_parse::sanitize_filename(desired_name)
        .ok_or_else(|| CoreError::InvalidRequest("invalid output filename".into()))?;
    let (stem, ext) = match base_clean.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (base_clean.clone(), String::new()),
    };
    std::fs::create_dir_all(output_dir)?;
    for attempt in 0..1000u32 {
        let name = if attempt == 0 {
            base_clean.clone()
        } else {
            format!("{stem} ({attempt}){ext}")
        };
        let candidate = output_dir.join(&name);
        match std::fs::hard_link(staged_out, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(staged_out);
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(CoreError::Internal(format!(
                    "failed to publish muxed output: {e}"
                )));
            }
        }
    }
    Err(CoreError::Internal(
        "could not find a free output filename".into(),
    ))
}

/// Downloads an adaptive HLS/DASH stream (or explicit video+audio pair) and muxes it
/// with the verified `ffmpeg` sidecar into `req.output_dir`, cleaning up temp segments.
pub async fn download_and_mux_adaptive(
    mgr: &SidecarManager,
    req: &AdaptiveDownloadRequest,
) -> Result<PathBuf, CoreError> {
    download_and_mux_adaptive_tracked(mgr, req, None, None).await
}

/// Same as [`download_and_mux_adaptive`], reporting live byte progress via `progress`
/// and honoring an optional global [`crate::limiter::SpeedLimiter`] on direct tracks.
pub async fn download_and_mux_adaptive_tracked(
    mgr: &SidecarManager,
    req: &AdaptiveDownloadRequest,
    progress: Option<AdaptiveProgressCb>,
    limiter: Option<crate::limiter::SpeedLimiter>,
) -> Result<PathBuf, CoreError> {
    download_and_mux_adaptive_cancellable(mgr, req, progress, limiter, None).await
}

/// Cancellation-aware variant of [`download_and_mux_adaptive_tracked`] that terminates
/// the entire `ffmpeg` mux process tree when `stop_rx` receives `Cancel` or `Shutdown`.
pub async fn download_and_mux_adaptive_cancellable(
    mgr: &SidecarManager,
    req: &AdaptiveDownloadRequest,
    progress: Option<AdaptiveProgressCb>,
    limiter: Option<crate::limiter::SpeedLimiter>,
    mut stop_rx: Option<tokio::sync::watch::Receiver<crate::ControlSignal>>,
) -> Result<PathBuf, CoreError> {
    let _ = mgr.resolve_verified(SidecarKind::Ffmpeg)?;
    let video_origin = validate_http_url(&req.video_url)?;
    let audio_origin = match &req.audio_url {
        Some(a) => Some(validate_http_url(a)?),
        None => None,
    };

    let video_cfg = MediaDownloaderConfig {
        headers: req.headers.clone(),
        cookies: req.cookies.clone(),
        referer: req.referer.clone(),
        user_agent: req.user_agent.clone(),
        proxy_url: req.proxy_url.clone(),
        ..MediaDownloaderConfig::default()
    };
    let video_client = build_media_http_client(&video_cfg)?;
    let video_stream_client = build_media_stream_client(&video_cfg)?;
    let video_headers = build_adaptive_headers(
        &req.headers,
        req.cookies.as_deref(),
        req.referer.as_deref(),
        req.user_agent.as_deref(),
    );

    let work_dir = match &req.stage_dir {
        Some(dir) => dir.clone(),
        None => {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            req.output_dir.join(format!(".afflux-media-{unique}"))
        }
    };
    fs::create_dir_all(&work_dir).await?;
    let is_persistent_stage = req.stage_dir.is_some();
    let guard = StagingDirGuard::new(work_dir.clone());
    let shared_bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

    let (video_path, auto_audio, effective_audio_only) = tokio::select! {
        res = download_track_source(
            &video_client,
            &video_stream_client,
            &video_cfg,
            &req.video_url,
            &video_headers,
            &video_origin,
            req.audio_only,
            &work_dir,
            "main",
            shared_bytes.clone(),
            progress.clone(),
            limiter.clone(),
        ) => match res {
            Ok(v) => v,
            Err(err) => {
                if is_persistent_stage {
                    guard.disarm();
                }
                return Err(err);
            }
        },
        sig = wait_stop_signal(stop_rx.as_mut()) => {
            if sig == crate::ControlSignal::Cancel {
                guard.cleanup().await;
                return Err(CoreError::Internal("canceled".into()));
            }
            if is_persistent_stage {
                guard.disarm();
            }
            return Err(CoreError::Internal(if sig == crate::ControlSignal::Pause {
                "paused".into()
            } else {
                "daemon stopped before mux completed".into()
            }));
        }
    };

    let audio_path = if let (Some(explicit_audio), Some(a_origin)) = (&req.audio_url, &audio_origin)
    {
        // Use separate audio headers/origin so video credentials never leak to another host.
        let audio_cfg = MediaDownloaderConfig {
            headers: req.audio_headers.clone(),
            cookies: None,
            referer: req.referer.clone(),
            user_agent: req.user_agent.clone(),
            proxy_url: req.proxy_url.clone(),
            ..MediaDownloaderConfig::default()
        };
        let audio_client = build_media_http_client(&audio_cfg)?;
        let audio_stream_client = build_media_stream_client(&audio_cfg)?;
        let audio_headers = build_adaptive_headers(
            &req.audio_headers,
            None,
            req.referer.as_deref(),
            req.user_agent.as_deref(),
        );
        let (a_path, _, _) = tokio::select! {
            res = download_track_source(
                &audio_client,
                &audio_stream_client,
                &audio_cfg,
                explicit_audio,
                &audio_headers,
                a_origin,
                true,
                &work_dir,
                "audio",
                shared_bytes,
                progress,
                limiter,
            ) => match res {
                Ok(v) => v,
                Err(err) => {
                    if is_persistent_stage {
                        guard.disarm();
                    }
                    return Err(err);
                }
            },
            sig = wait_stop_signal(stop_rx.as_mut()) => {
                if sig == crate::ControlSignal::Cancel {
                    guard.cleanup().await;
                    return Err(CoreError::Internal("canceled".into()));
                }
                if is_persistent_stage {
                    guard.disarm();
                }
                return Err(CoreError::Internal(if sig == crate::ControlSignal::Pause {
                    "paused".into()
                } else {
                    "daemon stopped before mux completed".into()
                }));
            }
        };
        Some(a_path)
    } else {
        auto_audio
    };

    // Fetch selected subtitles (stop-aware, bounded count + aggregate byte budget).
    const MAX_SUBTITLE_COUNT: usize = 16;
    const MAX_SINGLE_SUBTITLE_BYTES: usize = 5 * 1024 * 1024;
    const MAX_TOTAL_SUBTITLE_BYTES: usize = 20 * 1024 * 1024;
    let mut remaining_sub_budget = MAX_TOTAL_SUBTITLE_BYTES;
    let mut downloaded_subs: Vec<(PathBuf, String, String)> = Vec::new();
    for (idx, sub) in req.subtitles.iter().take(MAX_SUBTITLE_COUNT).enumerate() {
        if remaining_sub_budget == 0 {
            tracing::warn!("subtitle aggregate byte budget reached; skipping remaining tracks");
            break;
        }
        let Ok(sub_url) = validate_http_url(&sub.url) else {
            continue;
        };
        let safe_ext = match sub.ext.trim().to_ascii_lowercase().as_str() {
            "srt" => "srt",
            "ass" => "ass",
            "sub" => "sub",
            _ => "vtt",
        };
        let safe_lang: String = sub
            .language
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(16)
            .collect();
        let lang = if safe_lang.is_empty() {
            format!("sub{idx}")
        } else {
            safe_lang
        };
        let sub_path = work_dir.join(format!("sub-{idx}-{lang}.{safe_ext}"));
        let cap = remaining_sub_budget.min(MAX_SINGLE_SUBTITLE_BYTES);
        let fetched = tokio::select! {
            res = fetch_bounded_asset(&video_client, sub_url.as_str(), cap) => res,
            sig = wait_stop_signal(stop_rx.as_mut()) => {
                if sig == crate::ControlSignal::Cancel {
                    guard.cleanup().await;
                    return Err(CoreError::Internal("canceled".into()));
                }
                if is_persistent_stage {
                    guard.disarm();
                }
                return Err(CoreError::Internal(if sig == crate::ControlSignal::Pause {
                    "paused".into()
                } else {
                    "daemon stopped before mux completed".into()
                }));
            }
        };
        match fetched {
            Ok(bytes) if !bytes.is_empty() => {
                remaining_sub_budget = remaining_sub_budget.saturating_sub(bytes.len());
                if fs::write(&sub_path, &bytes).await.is_ok() {
                    downloaded_subs.push((sub_path, lang, safe_ext.to_string()));
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(lang, error = %e, "subtitle fetch skipped");
            }
        }
    }

    // Fetch optional thumbnail (stop-aware, bounded 10 MiB, sniff JPEG/PNG magic bytes;
    // unsupported formats like WebP or fetch errors are skipped without failing the video).
    let thumbnail_path = if let Some(ref thumb_raw) = req.thumbnail_url {
        match validate_http_url(thumb_raw) {
            Ok(thumb_url) => {
                let fetched = tokio::select! {
                    res = fetch_bounded_asset(&video_client, thumb_url.as_str(), 10 * 1024 * 1024) => res,
                    sig = wait_stop_signal(stop_rx.as_mut()) => {
                        if sig == crate::ControlSignal::Cancel {
                            guard.cleanup().await;
                            return Err(CoreError::Internal("canceled".into()));
                        }
                        if is_persistent_stage {
                            guard.disarm();
                        }
                        return Err(CoreError::Internal(if sig == crate::ControlSignal::Pause {
                            "paused".into()
                        } else {
                            "daemon stopped before mux completed".into()
                        }));
                    }
                };
                match fetched {
                    Ok(bytes) if !bytes.is_empty() => {
                        let sniffed_ext = if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
                            Some("jpg")
                        } else if bytes
                            .starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'])
                        {
                            Some("png")
                        } else {
                            None
                        };
                        if let Some(ext) = sniffed_ext {
                            let t_path = work_dir.join(format!("thumb.{ext}"));
                            if fs::write(&t_path, &bytes).await.is_ok() {
                                Some(t_path)
                            } else {
                                None
                            }
                        } else {
                            tracing::warn!(
                                "thumbnail format unsupported for embed (only JPEG/PNG); skipping"
                            );
                            None
                        }
                    }
                    Ok(_) => None,
                    Err(e) => {
                        tracing::warn!(error = %e, "thumbnail fetch failed; skipping embed");
                        None
                    }
                }
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let final_audio_only = effective_audio_only && audio_path.is_none();
    let desired_name = pick_adaptive_output_name(req, final_audio_only);
    let out_ext = if final_audio_only {
        "m4a"
    } else if req.save_as_mkv {
        "mkv"
    } else {
        "mp4"
    };
    let staged_out = work_dir.join(format!("muxed.{out_ext}"));
    let mux_subs = if req.save_as_mkv && !final_audio_only {
        downloaded_subs
            .iter()
            .map(|(p, lang, _)| (p.clone(), Some(lang.clone())))
            .collect()
    } else {
        Vec::new()
    };
    let has_thumb = thumbnail_path.is_some();
    let mux_req = MuxRequest {
        video_path,
        audio_path,
        subtitles: mux_subs,
        thumbnail_path,
        title: req.filename.clone(),
        artist: None,
        output_path: staged_out.clone(),
        overwrite: true,
        audio_only: final_audio_only,
    };
    let mut mux_res = run_ffmpeg_mux_cancellable(mgr, &mux_req, stop_rx.as_mut()).await;
    // Best-effort thumbnail retry: if mux fails with a thumbnail attached and no stop signal
    // arrived, retry once without the thumbnail so cover-art quirks never fail the video.
    if mux_res.is_err()
        && has_thumb
        && stop_rx
            .as_ref()
            .is_none_or(|r| *r.borrow() == crate::ControlSignal::Run)
    {
        tracing::warn!("ffmpeg mux failed with thumbnail attached; retrying without thumbnail");
        let mut fallback = mux_req;
        fallback.thumbnail_path = None;
        mux_res = run_ffmpeg_mux_cancellable(mgr, &fallback, stop_rx.as_mut()).await;
    }
    if let Err(err) = mux_res {
        let sig = stop_rx.as_ref().map(|r| *r.borrow());
        if sig == Some(crate::ControlSignal::Cancel) {
            guard.cleanup().await;
        } else if is_persistent_stage {
            guard.disarm();
        }
        return Err(err);
    }

    // Re-check control signal right before publishing so a late Cancel/Pause never publishes.
    if let Some(sig) = stop_rx.as_ref().map(|r| *r.borrow())
        && sig != crate::ControlSignal::Run
    {
        if sig == crate::ControlSignal::Cancel {
            guard.cleanup().await;
            return Err(CoreError::Internal("canceled".into()));
        }
        if is_persistent_stage {
            guard.disarm();
        }
        return Err(CoreError::Internal(if sig == crate::ControlSignal::Pause {
            "paused".into()
        } else {
            "daemon stopped before publish".into()
        }));
    }

    let published = publish_no_replace(&req.output_dir, &staged_out, &desired_name);
    if let Ok(ref video_out) = published
        && !req.save_as_mkv
        && !downloaded_subs.is_empty()
    {
        let stem = video_out
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("afflux-media");
        for (sub_path, lang, ext) in downloaded_subs {
            let sidecar_name = format!("{stem}.{lang}.{ext}");
            if let Err(e) = publish_no_replace(&req.output_dir, &sub_path, &sidecar_name) {
                tracing::warn!(lang, error = %e, "failed to save sidecar subtitle");
            }
        }
    }
    guard.cleanup().await;
    published
}

async fn fetch_bounded_asset(
    client: &Client,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, CoreError> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| CoreError::from_reqwest(&e))?;
    if !resp.status().is_success() {
        return Err(CoreError::Internal(format!(
            "asset fetch returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(CoreError::InvalidRequest("asset exceeds size limit".into()));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CoreError::from_reqwest(&e))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CoreError::InvalidRequest("asset exceeds size limit".into()));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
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
            let mut cmd = Command::new(taskkill);
            apply_no_window_tokio(&mut cmd);
            let _ = cmd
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
    let mut cmd = Command::new(tar_path);
    apply_no_window_tokio(&mut cmd);
    let status = cmd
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
    fn adaptive_checkpoint_roundtrips_indices_without_urls() {
        let dir = tempfile::tempdir().unwrap();
        let stage = adaptive_staging_dir(dir.path(), 42);
        let cp = AdaptiveCheckpoint {
            total_video: 10,
            total_audio: 5,
            completed_video: vec![0, 1, 2],
            completed_audio: vec![0],
        };
        cp.save(&stage).unwrap();
        let raw = std::fs::read_to_string(stage.join("adaptive-state.json")).unwrap();
        assert!(!raw.contains("http"));
        let loaded = AdaptiveCheckpoint::load(&stage);
        assert_eq!(loaded, cp);
        assert!(loaded.is_video_done(1));
        assert!(!loaded.is_video_done(9));
        assert!(loaded.is_audio_done(0));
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

    #[test]
    fn remove_sidecars_cleans_only_managed_artifacts_and_preserves_other_files() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = UpstreamSidecarManifest::embedded().unwrap();
        let empty = remove_sidecars(tmp.path(), &manifest, Some("windows-x86_64")).unwrap();
        assert!(!empty.ready);

        let art = manifest
            .artifacts_for_platform("windows-x86_64")
            .into_iter()
            .find(|a| a.kind == SidecarKind::YtDlp)
            .unwrap();
        let managed = tmp.path().join(&art.install_rel_path);
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(&managed, b"stub").unwrap();
        std::fs::write(tmp.path().join(LOCAL_MANIFEST_FILENAME), b"{}").unwrap();
        let unrelated = tmp.path().join("keep.txt");
        std::fs::write(&unrelated, b"user-file").unwrap();

        let after = remove_sidecars(tmp.path(), &manifest, Some("windows-x86_64")).unwrap();
        assert!(!after.ready);
        assert!(!managed.exists());
        assert!(!tmp.path().join(LOCAL_MANIFEST_FILENAME).exists());
        assert!(unrelated.is_file());
    }

    #[test]
    fn adaptive_output_name_handles_dotted_titles_and_audio_only() {
        let base = |filename: Option<&str>, audio_only: bool| AdaptiveDownloadRequest {
            source_url: "https://example.com/watch".into(),
            video_url: "https://cdn.example.com/master.m3u8".into(),
            audio_url: None,
            output_dir: PathBuf::from("."),
            filename: filename.map(str::to_string),
            audio_only,
            headers: std::collections::BTreeMap::new(),
            audio_headers: std::collections::BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
            proxy_url: None,
            stage_dir: None,
            save_as_mkv: false,
            subtitles: Vec::new(),
            thumbnail_url: None,
        };
        assert_eq!(
            pick_adaptive_output_name(&base(Some("Lecture 1.2 - Intro"), false), false),
            "Lecture 1.2 - Intro.mp4"
        );
        assert_eq!(
            pick_adaptive_output_name(&base(Some("clip.mkv"), false), false),
            "clip.mp4"
        );
        let mut mkv_req = base(Some("clip.mp4"), false);
        mkv_req.save_as_mkv = true;
        assert_eq!(pick_adaptive_output_name(&mkv_req, false), "clip.mkv");
        assert_eq!(
            pick_adaptive_output_name(&base(Some("podcast.ep1"), true), true),
            "podcast.ep1.m4a"
        );
    }

    #[test]
    fn publish_no_replace_renames_on_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("video.mp4");
        std::fs::write(&existing, b"original").unwrap();
        let staged = tmp.path().join("staged.mp4");
        std::fs::write(&staged, b"new-content").unwrap();

        let published = publish_no_replace(tmp.path(), &staged, "video.mp4").unwrap();
        assert_eq!(published.file_name().unwrap(), "video (1).mp4");
        assert_eq!(std::fs::read(&existing).unwrap(), b"original");
        assert_eq!(std::fs::read(&published).unwrap(), b"new-content");
        assert!(!staged.exists());
    }

    #[test]
    fn sweep_stale_adaptive_dirs_removes_only_staging_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let stale = tmp.path().join(".afflux-media-12345");
        let orphan_stage = tmp.path().join(".afflux-stage-99");
        let kept_stage = tmp.path().join(".afflux-stage-42");
        let keep = tmp.path().join("my-folder");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&orphan_stage).unwrap();
        std::fs::create_dir_all(&kept_stage).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        let keep_ids = std::collections::HashSet::from([42u64]);
        assert_eq!(sweep_orphaned_adaptive_dirs(tmp.path(), &keep_ids), 2);
        assert!(!stale.exists());
        assert!(!orphan_stage.exists());
        assert!(kept_stage.is_dir());
        assert!(keep.is_dir());
    }

    #[tokio::test]
    async fn read_drain_bounded_drains_past_cap_and_marks_truncated() {
        let data = vec![b'x'; 20_000];
        let (retained, truncated) = read_drain_bounded(data.as_slice(), 1024).await.unwrap();
        assert_eq!(retained.len(), 1024);
        assert!(truncated);
    }

    #[tokio::test]
    async fn fetch_bounded_asset_rejects_oversized_chunked_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                      400\r\n",
                )
                .await;
            let _ = sock.write_all(&vec![b'a'; 1024]).await;
            let _ = sock.write_all(b"\r\n400\r\n").await;
            let _ = sock.write_all(&vec![b'b'; 1024]).await;
            let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let client = Client::new();
        let err = fetch_bounded_asset(&client, &format!("http://{addr}/big.vtt"), 1500)
            .await
            .unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::InvalidRequest);
    }
}
