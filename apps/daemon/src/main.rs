use afflux_core::media::extractor::{
    DEFAULT_LIVE_MAX_BYTES, DEFAULT_LIVE_MAX_SECS, ExtractOptions, LiveRecordRequest, SidecarKind,
};
use afflux_core::media::sidecar_provision::{
    AdaptiveDownloadRequest, SidecarStatusReport, UpstreamSidecarManifest,
    adaptive_output_filename, adaptive_staging_dir, check_github_release_update,
    current_platform_key, download_and_mux_adaptive_cancellable, inspect_sidecar_status,
    install_sidecars, open_local_sidecar_manager, publish_no_replace, record_live_stream_mkv,
    remove_sidecars, run_yt_dlp_extract_cancellable, run_yt_dlp_extract_playlist_cancellable,
    sweep_orphaned_adaptive_dirs, unique_live_staging_path,
};
use afflux_core::media::{
    MediaDownloaderConfig, MediaInfo, build_media_http_client, is_adaptive_manifest_url,
};
use afflux_core::{
    AdaptiveAuthState, AdaptivePauseOutcome, AdaptiveResumeStart, AdaptiveSubtitleSpec,
    AddDownloadOptions, AuthBlob, CategoryRecord, ControlSignal, CoreError, DbDurability,
    DownloadEngine, DownloadRecord, DownloadState as CoreState, EngineConfig, EngineEvent,
    ErrorCode as CoreErrorCode, ExtractArchiveOptions, LinkAvailability, LinkGrabberItemRecord,
    OsPowerExecutor, POWER_ACTION_COUNTDOWN_SECS, PackageRecord, PackagizerCandidate,
    PackagizerRuleRecord, PostAction, PowerExecutor, ProbeTarget, QueueRecord, RefreshLinkRequest,
    ScheduleEndAction, ScheduleRecord, ScheduleStartAction, SlotScheduler, apply_rules,
    build_probe_client, current_local_weekday_minute, delete_os_archive_passwords,
    delete_os_proxy_secret, execute_non_power_action, extract_archive_safe, infer_package_name,
    is_schedule_active, load_os_archive_passwords, load_os_proxy_secret, probe_links_batch,
    redact_urls_in_text, safe_grabber_url, save_os_archive_passwords, save_os_proxy_secret,
};
use afflux_ipc::{
    ArchiveExtractResultInfo, ArchivePasswordStatus, CategoryInfo, ClientKind, Command,
    DEFAULT_MAX_FRAME_SIZE, DaemonSettings, DaemonStatus, DownloadEvent, DownloadInfo,
    DownloadState, Envelope, ErrorCode, HandshakeResponse, IpcListener, IpcStream,
    LinkAvailabilitySpec, LinkGrabberItemInfo, MediaInfoView, MediaSidecarItem, MediaSidecarStatus,
    MediaTrackView, PROTOCOL_VERSION, PackageInfo, PackagizerRuleInfo, PlaylistEntryView,
    PlaylistInfoView, PostActionSpec, ProxyStatusInfo, QueueInfo, ResponsePayload,
    ScheduleEndActionSpec, ScheduleInfo, ScheduleStartActionSpec, SegmentInfo, SubtitleTrackView,
    UpdateCheckInfo, UpsertPackageRequest, default_endpoint, is_allowed_for_nmh, read_json,
    sanitize_browser_add_request, write_json,
};

const UPDATE_REPO: &str = "rockerrishabh/afflux";
use clap::Parser;
use directories::{ProjectDirs, UserDirs};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, watch};
use tracing_subscriber::fmt::MakeWriter;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const MAX_ROTATED_LOGS: usize = 3;

#[derive(Debug, Parser)]
#[command(
    name = "affluxd",
    version,
    about = "Headless background download daemon for Afflux"
)]
struct Args {
    /// Override the per-user IPC endpoint (named pipe on Windows, Unix socket on Linux).
    #[arg(long)]
    endpoint: Option<String>,

    /// Override the data directory holding afflux.db, afflux.lock, and logs.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Override the default download output directory.
    #[arg(long)]
    download_dir: Option<PathBuf>,

    /// Maximum concurrent active downloads. Overrides saved settings when given.
    #[arg(long)]
    max_concurrent: Option<usize>,

    /// Global speed limit in bytes per second (0 = unlimited). Overrides saved settings when given.
    #[arg(long)]
    speed_limit: Option<u64>,

    /// Optional proxy URL (http://, https://, or socks5://). Credentials in
    /// this URL are kept in memory only and are never saved to settings.json.
    #[arg(long)]
    proxy: Option<String>,

    /// Use SQLite synchronous = FULL for maximum crash durability.
    #[arg(long)]
    full_sync: bool,

    /// Use in-memory/ephemeral session-only auth (skip OS keyring lookup).
    #[arg(long)]
    session_only_auth: bool,
}

/// Redacting rotating file writer so logs never store unredacted URL tokens or credentials.
#[derive(Clone)]
struct RedactingRotatingLog {
    path: PathBuf,
    inner: Arc<Mutex<File>>,
}

impl RedactingRotatingLog {
    fn open(dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("affluxd.log");
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            inner: Arc::new(Mutex::new(file)),
        })
    }

    fn rotate_if_needed(&self, file: &mut File) {
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len < MAX_LOG_BYTES {
            return;
        }
        for i in (1..MAX_ROTATED_LOGS).rev() {
            let src = self.path.with_extension(format!("log.{i}"));
            let dst = self.path.with_extension(format!("log.{}", i + 1));
            if src.exists() {
                let _ = fs::rename(src, dst);
            }
        }
        let rotated = self.path.with_extension("log.1");
        let _ = fs::rename(&self.path, rotated);
        if let Ok(fresh) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            *file = fresh;
        }
    }
}

struct RedactingWriter {
    log: RedactingRotatingLog,
}

impl Write for RedactingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let safe = redact_urls_in_text(&text);
        let mut file = self
            .log
            .inner
            .lock()
            .map_err(|_| std::io::Error::other("log mutex poisoned"))?;
        self.log.rotate_if_needed(&mut file);
        file.write_all(safe.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut file) = self.log.inner.lock() {
            file.flush()?;
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RedactingRotatingLog {
    type Writer = RedactingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter { log: self.clone() }
    }
}

fn default_data_dir() -> PathBuf {
    ProjectDirs::from("io", "afflux", "afflux")
        .map(|p| p.data_local_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("afflux"))
}

fn default_download_dir() -> PathBuf {
    UserDirs::new()
        .and_then(|u| u.download_dir().map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::temp_dir().join("afflux-downloads"))
}

/// Validates a proxy URL the same way engine startup will (`reqwest::Proxy::all`):
/// parseable, an http/https/socks5/socks5h scheme, and a host present. Error
/// strings stay generic so a credential-bearing proxy URL is never echoed.
fn validate_proxy_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|_| "proxy URL is not parseable".to_string())?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") {
        return Err("proxy URL scheme must be http, https, socks5 or socks5h".to_string());
    }
    if url.host_str().is_none() {
        return Err("proxy URL must include a host".to_string());
    }
    // settings.json is plaintext: credentialed proxy URLs must never be
    // persisted there. A --proxy CLI flag still works (kept in memory only).
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "proxy URL must not contain credentials when saved to settings; \
             pass credentials via the --proxy startup flag instead"
                .to_string(),
        );
    }
    Ok(())
}

fn proxy_has_credentials(raw: &str) -> bool {
    url::Url::parse(raw).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
}

fn validate_proxy_url_allow_creds(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|_| "proxy URL is not parseable".to_string())?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") {
        return Err("proxy URL scheme must be http, https, socks5 or socks5h".to_string());
    }
    if url.host_str().is_none() {
        return Err("proxy URL must include a host".to_string());
    }
    Ok(())
}

fn validate_settings(settings: &DaemonSettings) -> Result<(), String> {
    let dir = settings.default_download_dir.trim();
    if dir.is_empty() || !Path::new(dir).is_absolute() {
        return Err("default_download_dir must be a non-empty absolute path".to_string());
    }
    if let Some(proxy) = &settings.proxy_url {
        validate_proxy_url(proxy)?;
    }
    Ok(())
}

#[derive(Clone)]
struct PowerCoordinator {
    cancel_tx: watch::Sender<u64>,
    events_tx: broadcast::Sender<DownloadEvent>,
    generation: Arc<std::sync::atomic::AtomicU64>,
}

impl PowerCoordinator {
    fn new(events_tx: broadcast::Sender<DownloadEvent>) -> Self {
        let (cancel_tx, _) = watch::channel(0u64);
        Self {
            cancel_tx,
            events_tx,
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    fn cancel(&self) {
        let next = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let _ = self.cancel_tx.send(next);
    }

    fn schedule(&self, download_id: u64, action: PostAction) {
        let Some(kind) = action.power_kind() else {
            return;
        };
        // Subscribe BEFORE publishing the new generation and emitting PowerCountdown
        // so a fast CancelPowerAction between broadcast and task poll cannot be lost.
        let mut rx = self.cancel_tx.subscribe();
        let prev_gen = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        let my_gen = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let _ = self.cancel_tx.send(my_gen);
        let events_tx = self.events_tx.clone();
        if prev_gen > 0 {
            let _ = events_tx.send(DownloadEvent::Warning {
                id: download_id,
                message: format!(
                    "Replacing earlier pending power action with {kind} ({POWER_ACTION_COUNTDOWN_SECS}s countdown)"
                ),
            });
        }
        let _ = events_tx.send(DownloadEvent::PowerCountdown {
            id: download_id,
            action: kind.to_string(),
            seconds: POWER_ACTION_COUNTDOWN_SECS,
        });
        tracing::info!(
            id = download_id,
            action = kind,
            seconds = POWER_ACTION_COUNTDOWN_SECS,
            "starting cancellable power post-action countdown"
        );
        let generation = self.generation.clone();
        tokio::spawn(async move {
            let sleep =
                tokio::time::sleep(std::time::Duration::from_secs(POWER_ACTION_COUNTDOWN_SECS));
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = &mut sleep => {
                        if generation.load(std::sync::atomic::Ordering::SeqCst) != my_gen {
                            tracing::info!(id = download_id, action = kind, "power post-action superseded or canceled");
                            break;
                        }
                        let executor = OsPowerExecutor;
                        let res = match action {
                            PostAction::Sleep => executor.sleep(),
                            PostAction::Shutdown => executor.shutdown(),
                            _ => Ok(()),
                        };
                        if let Err(err) = res {
                            tracing::warn!(error = %err, "power post-action failed");
                        }
                        break;
                    }
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() != my_gen {
                            tracing::info!(id = download_id, action = kind, "power post-action canceled");
                            break;
                        }
                    }
                }
            }
        });
    }
}

#[derive(Clone)]
struct SettingsState {
    path: PathBuf,
    settings: Arc<Mutex<DaemonSettings>>,
    // (proxy, max_concurrent) as loaded from settings.json (or defaults) --
    // the baseline restart_required() compares saved changes against. CLI
    // overrides are intentionally NOT seeded here (see main).
    initial: Arc<Mutex<(Option<String>, u32)>>,
    keyring_dirty: Arc<std::sync::atomic::AtomicBool>,
    /// Private runtime proxy URL (CLI `--proxy` > OS keyring > `settings.json`).
    /// Never persisted to `settings.json` or returned by `GetSettings`.
    effective_proxy: Arc<Mutex<Option<String>>>,
}

impl SettingsState {
    fn load(data_dir: &Path, fallback: DaemonSettings) -> Self {
        let path = data_dir.join("settings.json");
        // A hand-edited settings.json that no longer validates must not brick
        // startup: fall back to the CLI/default settings instead. Credentialed
        // proxy URLs (written by older builds) are the one soft case: drop
        // only the proxy, keep every other saved setting.
        let loaded = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<DaemonSettings>(&raw).ok())
            .map(|mut s| {
                if s.proxy_url.as_deref().is_some_and(proxy_has_credentials) {
                    tracing::warn!(
                        "settings.json proxy URL contains credentials; dropping it \
                         (use SetProxySecret / OS keyring or --proxy instead)"
                    );
                    s.proxy_url = None;
                }
                s
            })
            .filter(|s| validate_settings(s).is_ok())
            .unwrap_or(fallback);
        Self {
            initial: Arc::new(Mutex::new((
                loaded.proxy_url.clone(),
                loaded.max_concurrent,
            ))),
            path,
            settings: Arc::new(Mutex::new(loaded)),
            keyring_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            effective_proxy: Arc::new(Mutex::new(None)),
        }
    }

    fn set_effective_proxy(&self, proxy: Option<String>) {
        if let Ok(mut g) = self.effective_proxy.lock() {
            *g = proxy;
        }
    }

    fn effective_proxy(&self) -> Option<String> {
        self.effective_proxy
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.snapshot().proxy_url)
    }

    fn snapshot(&self) -> DaemonSettings {
        self.settings
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn mark_keyring_dirty(&self) {
        self.keyring_dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn save(&self, next: DaemonSettings) -> std::io::Result<DaemonSettings> {
        let normalized = DaemonSettings {
            default_download_dir: next.default_download_dir.trim().to_string(),
            global_speed_limit_bps: next.global_speed_limit_bps,
            proxy_url: next
                .proxy_url
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty()),
            // Preserve the range the CLI historically allowed (no silent 16 cap).
            max_concurrent: next.max_concurrent.max(1),
            max_per_host: next.max_per_host.max(1),
            default_connections: next.default_connections.clamp(1, 16),
            check_updates_enabled: next.check_updates_enabled,
            default_conflict_mode: next.default_conflict_mode,
            default_post_action: match next.default_post_action {
                PostActionSpec::OpenFile | PostActionSpec::OpenFolder | PostActionSpec::Notify => {
                    next.default_post_action
                }
                _ => PostActionSpec::None,
            },
        };
        // Reject before persisting: an invalid proxy or download dir saved now
        // would otherwise fail engine construction on the next daemon start.
        validate_settings(&normalized)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        // Hold the settings lock across write+rename+memory update so concurrent
        // saves cannot interleave on the shared temp file or lose each other's
        // in-memory update.
        let mut guard = self
            .settings
            .lock()
            .map_err(|_| std::io::Error::other("settings mutex poisoned"))?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&normalized)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_data()?;
        }
        fs::rename(&tmp, &self.path)?;
        *guard = normalized.clone();
        Ok(normalized)
    }

    fn restart_required(&self) -> bool {
        let cur = self.snapshot();
        let (initial_proxy, initial_max_concurrent) = self
            .initial
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone());
        cur.proxy_url != initial_proxy
            || cur.max_concurrent != initial_max_concurrent
            || self.keyring_dirty.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let args = Args::parse();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    let download_dir = args
        .download_dir
        .clone()
        .unwrap_or_else(default_download_dir);
    let endpoint = args.endpoint.unwrap_or_else(default_endpoint);

    if let Ok(log_writer) = RedactingRotatingLog::open(&data_dir.join("logs")) {
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log_writer)
            .try_init();
    }

    let settings_state = SettingsState::load(
        &data_dir,
        DaemonSettings {
            default_download_dir: download_dir.to_string_lossy().into_owned(),
            global_speed_limit_bps: args.speed_limit.unwrap_or(0),
            // The CLI proxy (possibly credentialed) stays in EngineConfig /
            // `initial` only: seeding it into persisted settings would make
            // every later desktop save reject (plain-text credential rule).
            proxy_url: None,
            max_concurrent: args.max_concurrent.unwrap_or(3).max(1) as u32,
            max_per_host: afflux_core::DEFAULT_MAX_PER_HOST as u32,
            default_connections: 4,
            check_updates_enabled: true,
            default_conflict_mode: afflux_ipc::OverwriteMode::AutoRename,
            default_post_action: PostActionSpec::None,
        },
    );
    let active_settings = settings_state.snapshot();
    let sidecar_dir = data_dir.join("sidecars");

    // Precedence: explicit CLI flags win over saved settings.json values.
    let mut config = EngineConfig::new(
        data_dir,
        match &args.download_dir {
            Some(p) => p.clone(),
            None => PathBuf::from(&active_settings.default_download_dir),
        },
    );
    config.max_concurrent = args
        .max_concurrent
        .map(|v| v.max(1))
        .unwrap_or_else(|| active_settings.max_concurrent.max(1) as usize);
    config.max_per_host = active_settings.max_per_host.max(1) as usize;
    config.default_connections = active_settings.default_connections.clamp(1, 16);
    config.global_speed_limit_bps = args
        .speed_limit
        .unwrap_or(active_settings.global_speed_limit_bps);
    // Precedence: CLI --proxy > OS keyring proxy-url-v1 > settings.json proxy_url.
    let keyring_proxy = if args.session_only_auth {
        None
    } else {
        match load_os_proxy_secret() {
            Ok(p) => p,
            Err(err) => {
                tracing::debug!("OS keyring proxy lookup unavailable: {err}");
                None
            }
        }
    };
    config.proxy_url = args
        .proxy
        .clone()
        .or(keyring_proxy)
        .or(active_settings.proxy_url.clone());
    settings_state.set_effective_proxy(config.proxy_url.clone());
    let base_global_speed_override = args.speed_limit;
    // NOTE: `initial` deliberately stays at the loaded settings snapshot.
    // restart_required() compares saved-settings changes against that
    // baseline; seeding it with CLI overrides would make the desktop show a
    // false "restart required" banner whenever --proxy/--max-concurrent
    // differ from settings.json.
    config.durability = if args.full_sync {
        DbDurability::Full
    } else {
        DbDurability::Normal
    };
    let startup_output_dir = config.default_output_dir.clone();

    let engine = if args.session_only_auth {
        DownloadEngine::open_with_auth(
            config,
            afflux_core::AuthStore::from_provider(&afflux_core::UnavailableKeyProvider),
        )
    } else {
        DownloadEngine::open(config)
    };
    let engine = match engine {
        Ok(e) => e,
        Err(err) => {
            tracing::error!("Failed to start affluxd engine: {err}");
            eprintln!("affluxd failed to start: {err}");
            std::process::exit(1);
        }
    };

    if let Some(notice) = engine.session_only_notice() {
        tracing::warn!("{notice}");
    }

    let mut listener = match IpcListener::bind(&endpoint) {
        Ok(l) => l,
        Err(err) => {
            tracing::error!("Failed to bind IPC endpoint {endpoint}: {err}");
            eprintln!("affluxd failed to bind IPC endpoint {endpoint}: {err}");
            engine.shutdown().await;
            std::process::exit(1);
        }
    };

    if let Err(err) = engine.sync_queues().await {
        tracing::warn!("Failed to sync queue limits from SQLite: {err}");
    }

    let keep_adaptive: std::collections::HashSet<u64> = engine
        .list_adaptive_ids(true)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let swept = sweep_orphaned_adaptive_dirs(&startup_output_dir, &keep_adaptive);
    if swept > 0 {
        tracing::info!("Swept {swept} orphaned adaptive media staging dir(s)");
    }
    let adaptive_scheduler = engine.scheduler();
    let (daemon_events_tx, _) = broadcast::channel::<DownloadEvent>(64);
    let power_coord = PowerCoordinator::new(daemon_events_tx.clone());

    // Subscribe and spawn the post-download action runner BEFORE resuming pending
    // downloads so fast completions at startup can never miss their action.
    {
        let eng_post = engine.clone();
        let pcoord = power_coord.clone();
        let dev_tx = daemon_events_tx;
        let mut rx = engine.subscribe();
        tokio::spawn(async move {
            let mut fired_empty_queues = std::collections::HashSet::<u64>::new();
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "post-download action runner lagged; continuing to process future completions"
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                match ev {
                    EngineEvent::Added { id, .. } => {
                        if let Ok(Some(rec)) = eng_post.get(id).await {
                            fired_empty_queues.remove(&rec.queue_id);
                        }
                    }
                    EngineEvent::Completed { id, final_path, .. } => {
                        if let Ok(Some(rec)) = eng_post.get(id).await {
                            let path = PathBuf::from(&final_path);
                            if let Some(action) = rec.post_action {
                                match action {
                                    PostAction::Notify => {
                                        tracing::info!(id, filename = %rec.filename, "post-download notify");
                                        let _ = dev_tx.send(DownloadEvent::Warning {
                                            id,
                                            message: format!("Completed: {}", rec.filename),
                                        });
                                    }
                                    a if a.is_power_action() => {
                                        pcoord.schedule(id, a);
                                    }
                                    other => {
                                        if let Err(err) = execute_non_power_action(&other, &path) {
                                            tracing::warn!(id, error = %err, "post-download action failed");
                                        }
                                    }
                                }
                            }
                            // Auto-extract completed archives belonging to packages with `auto_extract = true`.
                            if let Some(pkg_id) = rec.package_id
                                && afflux_core::detect_archive_format(&path).is_some()
                                && let Ok(pkgs) = eng_post.db().list_packages().await
                                && let Some(pkg) = pkgs.into_iter().find(|p| p.id == pkg_id)
                                && pkg.auto_extract
                                && !pkg.archive_extracted
                                && let Some(extract_guard) = try_acquire_extraction(id)
                            {
                                let eng_ex = eng_post.clone();
                                let dev_ex = dev_tx.clone();
                                let archive_path = path.clone();
                                tokio::spawn(async move {
                                    let _guard = extract_guard;
                                    let passwords = load_os_archive_passwords().unwrap_or_default();
                                    let opts = ExtractArchiveOptions {
                                        delete_after: false,
                                        passwords,
                                        ..ExtractArchiveOptions::default()
                                    };
                                    let res = tokio::task::spawn_blocking(move || {
                                        extract_archive_safe(&archive_path, &opts)
                                    })
                                    .await;
                                    match res {
                                        Ok(Ok(ex)) => {
                                            let _ =
                                                eng_ex.db().mark_package_extracted(pkg_id).await;
                                            let _ = dev_ex.send(DownloadEvent::Warning {
                                                id,
                                                message: format!(
                                                    "Extracted {} file(s) to {}",
                                                    ex.extracted_files,
                                                    ex.output_dir.display()
                                                ),
                                            });
                                        }
                                        Ok(Err(err)) => {
                                            tracing::warn!(id, error = %err, "auto-extract failed");
                                            let _ = dev_ex.send(DownloadEvent::Warning {
                                                id,
                                                message: format!("Auto-extract failed: {err}"),
                                            });
                                        }
                                        Err(_) => {
                                            tracing::warn!(id, "auto-extract worker panicked");
                                        }
                                    }
                                });
                            }
                            // Only fire a queue's post-action once per nonempty -> empty transition.
                            if let Ok(remaining) = eng_post
                                .db()
                                .list_queue_download_ids(
                                    rec.queue_id,
                                    vec![
                                        CoreState::Queued,
                                        CoreState::Probing,
                                        CoreState::Downloading,
                                    ],
                                )
                                .await
                                && remaining.is_empty()
                                && fired_empty_queues.insert(rec.queue_id)
                                && let Ok(queues) = eng_post.db().list_queues().await
                                && let Some(q) = queues.into_iter().find(|q| q.id == rec.queue_id)
                                && let Some(q_action) = q.post_action
                            {
                                match q_action {
                                    PostAction::Notify => {
                                        let _ = dev_tx.send(DownloadEvent::Warning {
                                            id,
                                            message: format!("Queue '{}' completed", q.name),
                                        });
                                    }
                                    a if a.is_power_action() => {
                                        pcoord.schedule(id, a);
                                    }
                                    other => {
                                        if let Err(err) = execute_non_power_action(&other, &path) {
                                            tracing::warn!(
                                                queue_id = rec.queue_id,
                                                error = %err,
                                                "queue post-download action failed"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    match engine.resume_pending_on_startup().await {
        Ok(n) if n > 0 => tracing::info!("Auto-resumed {n} pending download(s) on startup"),
        Ok(_) => {}
        Err(err) => tracing::warn!("Failed to auto-resume pending downloads: {err}"),
    }
    if let Ok(adapt_ids) = engine.list_adaptive_ids(false).await {
        let mut resumed_adapt = 0usize;
        for aid in adapt_ids {
            match resume_adaptive_download(
                aid,
                &engine,
                &settings_state,
                &sidecar_dir,
                &adaptive_scheduler,
            )
            .await
            {
                Ok(true) => resumed_adapt += 1,
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        id = aid,
                        error = %redact_urls_in_text(&err.to_string()),
                        "Failed to auto-resume interrupted adaptive download"
                    );
                }
            }
        }
        if resumed_adapt > 0 {
            tracing::info!("Auto-resumed {resumed_adapt} interrupted adaptive download(s)");
        }
    }

    // Background time-window scheduler tick (evaluates every 30s).
    {
        let eng_sched = engine.clone();
        let sst_sched = settings_state.clone();
        let sc_dir_sched = sidecar_dir.clone();
        let sched_slot = adaptive_scheduler.clone();
        tokio::spawn(async move {
            #[derive(PartialEq, Eq)]
            struct ActiveSchedMeta {
                queue_id: Option<u64>,
                action_on_start: ScheduleStartAction,
                action_on_end: ScheduleEndAction,
            }
            let mut prev_active = std::collections::HashMap::<u64, ActiveSchedMeta>::new();
            let mut last_global_cap: Option<u64> = None;
            let mut last_queue_caps = std::collections::HashMap::<u64, u64>::new();
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                interval.tick().await;
                let Ok(schedules) = eng_sched.db().list_schedules().await else {
                    continue;
                };
                let (weekday, minute) = current_local_weekday_minute();
                let mut now_active = std::collections::HashMap::<u64, ActiveSchedMeta>::new();
                let mut global_cap: Option<u64> = None;
                let mut queue_caps = std::collections::HashMap::<u64, u64>::new();

                for s in &schedules {
                    let is_on = is_schedule_active(
                        s.enabled,
                        s.start_minute,
                        s.end_minute,
                        s.days_mask,
                        weekday,
                        minute,
                    );
                    if is_on {
                        let meta = ActiveSchedMeta {
                            queue_id: s.queue_id,
                            action_on_start: s.action_on_start,
                            action_on_end: s.action_on_end,
                        };
                        if s.speed_limit_bps > 0 {
                            match s.queue_id {
                                None => {
                                    global_cap =
                                        Some(global_cap.map_or(s.speed_limit_bps, |p| {
                                            p.min(s.speed_limit_bps)
                                        }));
                                }
                                Some(qid) => {
                                    queue_caps
                                        .entry(qid)
                                        .and_modify(|p| *p = (*p).min(s.speed_limit_bps))
                                        .or_insert(s.speed_limit_bps);
                                }
                            }
                        }
                        let newly_effective = prev_active.get(&s.id) != Some(&meta);
                        if newly_effective && s.action_on_start == ScheduleStartAction::Resume {
                            match s.queue_id {
                                Some(qid) => {
                                    let _ = eng_sched.resume_queue(qid).await;
                                }
                                None => {
                                    let _ = resume_all_including_adaptive(
                                        &eng_sched,
                                        &sst_sched,
                                        &sc_dir_sched,
                                        &sched_slot,
                                    )
                                    .await;
                                }
                            }
                        }
                        now_active.insert(s.id, meta);
                    } else if let Some(prev) = prev_active.get(&s.id)
                        && prev.action_on_end == ScheduleEndAction::Pause
                    {
                        match prev.queue_id {
                            Some(qid) => {
                                let _ = eng_sched.pause_queue(qid).await;
                            }
                            None => {
                                let _ = eng_sched.pause_all().await;
                            }
                        }
                    }
                }
                if global_cap != last_global_cap {
                    let effective = global_cap.unwrap_or_else(|| {
                        base_global_speed_override
                            .unwrap_or_else(|| sst_sched.snapshot().global_speed_limit_bps)
                    });
                    eng_sched.set_global_speed_limit(effective);
                    last_global_cap = global_cap;
                }
                for (qid, cap) in &queue_caps {
                    if last_queue_caps.get(qid) != Some(cap) {
                        eng_sched.set_queue_speed_limit(*qid, *cap);
                    }
                }
                for qid in last_queue_caps.keys() {
                    if !queue_caps.contains_key(qid) {
                        let base = eng_sched.queue_base_speed_limit(*qid);
                        eng_sched.set_queue_speed_limit(*qid, base);
                    }
                }
                last_queue_caps = queue_caps;
                prev_active = now_active;
            }
        });
    }

    tracing::info!(
        "affluxd listening on {endpoint} (engine={}, ipc=v{PROTOCOL_VERSION})",
        afflux_core::ENGINE_NAME
    );

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = signal_tx.send(true);
    });

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        let eng = engine.clone();
                        let stx = shutdown_tx.clone();
                        let sst = settings_state.clone();
                        let scd = sidecar_dir.clone();
                        let asched = adaptive_scheduler.clone();
                        let pc = power_coord.clone();
                        tokio::spawn(handle_client(stream, eng, sst, scd, asched, pc, stx));
                    }
                    Err(err) => {
                        tracing::warn!("IPC accept error: {err}");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    tracing::info!("affluxd shutting down gracefully");
    drop(listener);
    engine.shutdown().await;
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_client(
    stream: IpcStream,
    engine: DownloadEngine,
    settings: SettingsState,
    sidecar_dir: PathBuf,
    adaptive_scheduler: SlotScheduler,
    power_coord: PowerCoordinator,
    shutdown_tx: watch::Sender<bool>,
) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<Envelope>(32);
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel::<Envelope>(32);

    // Dedicated reader task ensures `read_json` is NEVER dropped mid-frame inside `tokio::select!`.
    let reader_task = tokio::spawn(async move {
        while let Ok(Some(env)) =
            read_json::<_, Envelope>(&mut reader, DEFAULT_MAX_FRAME_SIZE).await
        {
            if cmd_tx.send(env).await.is_err() {
                break;
            }
        }
    });

    let mut client_kind: Option<ClientKind> = None;
    let mut event_rx: Option<broadcast::Receiver<EngineEvent>> = None;
    let mut daemon_event_rx: broadcast::Receiver<DownloadEvent> = power_coord.events_tx.subscribe();

    loop {
        if let Some(ref mut rx) = event_rx {
            tokio::select! {
                ev_res = rx.recv() => {
                    match ev_res {
                        Ok(ev) => {
                            if let Some(ipc_ev) = map_event(&ev, &engine).await {
                                let env = Envelope::event(ipc_ev);
                                if write_json(&mut writer, &env, DEFAULT_MAX_FRAME_SIZE).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "IPC event subscriber lagged; sending resync_required");
                            let env = Envelope::event(DownloadEvent::ResyncRequired { skipped });
                            if write_json(&mut writer, &env, DEFAULT_MAX_FRAME_SIZE).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                dev_res = daemon_event_rx.recv() => {
                    match dev_res {
                        Ok(dev) => {
                            let env = Envelope::event(dev);
                            if write_json(&mut writer, &env, DEFAULT_MAX_FRAME_SIZE).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                maybe_reply = reply_rx.recv() => {
                    let Some(reply) = maybe_reply else {
                        break;
                    };
                    if write_json(&mut writer, &reply, DEFAULT_MAX_FRAME_SIZE).await.is_err() {
                        break;
                    }
                }
                maybe_env = cmd_rx.recv() => {
                    match maybe_env {
                        Some(env) => {
                            let Some(reply) = process_envelope(
                                env,
                                &mut client_kind,
                                &mut event_rx,
                                &engine,
                                &settings,
                                &sidecar_dir,
                                &adaptive_scheduler,
                                &power_coord,
                                &reply_tx,
                                &shutdown_tx,
                            ).await else {
                                continue;
                            };
                            if write_json(&mut writer, &reply, DEFAULT_MAX_FRAME_SIZE).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        } else {
            tokio::select! {
                maybe_reply = reply_rx.recv() => {
                    let Some(reply) = maybe_reply else {
                        break;
                    };
                    if write_json(&mut writer, &reply, DEFAULT_MAX_FRAME_SIZE).await.is_err() {
                        break;
                    }
                }
                maybe_env = cmd_rx.recv() => {
                    match maybe_env {
                        Some(env) => {
                            if let Some(reply) = process_envelope(
                                env,
                                &mut client_kind,
                                &mut event_rx,
                                &engine,
                                &settings,
                                &sidecar_dir,
                                &adaptive_scheduler,
                                &power_coord,
                                &reply_tx,
                                &shutdown_tx,
                            )
                            .await
                                && write_json(&mut writer, &reply, DEFAULT_MAX_FRAME_SIZE)
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    }

    reader_task.abort();
}

#[allow(clippy::too_many_arguments)]
async fn process_envelope(
    env: Envelope,
    client_kind: &mut Option<ClientKind>,
    event_rx: &mut Option<broadcast::Receiver<EngineEvent>>,
    engine: &DownloadEngine,
    settings: &SettingsState,
    sidecar_dir: &Path,
    adaptive_scheduler: &SlotScheduler,
    power_coord: &PowerCoordinator,
    reply_tx: &tokio::sync::mpsc::Sender<Envelope>,
    shutdown_tx: &watch::Sender<bool>,
) -> Option<Envelope> {
    let Envelope::Request { v, id, command } = env else {
        return None;
    };

    if v != PROTOCOL_VERSION {
        return Some(Envelope::response_err(
            id,
            ErrorCode::VersionMismatch,
            format!("expected protocol v{PROTOCOL_VERSION}, got v{v}"),
        ));
    }

    if let Command::Handshake(hs) = command {
        if hs.protocol_version != PROTOCOL_VERSION {
            return Some(Envelope::response_err(
                id,
                ErrorCode::VersionMismatch,
                format!(
                    "expected protocol v{PROTOCOL_VERSION}, got v{}",
                    hs.protocol_version
                ),
            ));
        }
        *client_kind = Some(hs.client);
        return Some(Envelope::response_ok(
            id,
            ResponsePayload::Handshake(HandshakeResponse {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: env!("CARGO_PKG_VERSION").into(),
            }),
        ));
    }

    let Some(kind) = *client_kind else {
        return Some(Envelope::response_err(
            id,
            ErrorCode::HandshakeRequired,
            "send Handshake before issuing commands",
        ));
    };

    // Defense-in-depth: also enforce the NMH allowlist inside affluxd itself.
    if kind == ClientKind::Nmh && !is_allowed_for_nmh(&command) {
        return Some(Envelope::response_err(
            id,
            ErrorCode::Forbidden,
            "command not permitted for browser extension clients",
        ));
    }

    match command {
        Command::Handshake(_) => unreachable!(),
        Command::Ping => Some(Envelope::response_ok(id, ResponsePayload::Pong)),
        Command::AddDownload(raw_req) => {
            let req = if kind == ClientKind::Nmh {
                sanitize_browser_add_request(raw_req)
            } else {
                raw_req
            };
            let cur_settings = settings.snapshot();
            let expected_checksum = match req.expected_checksum {
                Some(afflux_ipc::ChecksumSpec::Sha256(hex)) => {
                    Some(afflux_core::ExpectedChecksum::Sha256(hex))
                }
                Some(afflux_ipc::ChecksumSpec::Md5(hex)) => {
                    Some(afflux_core::ExpectedChecksum::Md5(hex))
                }
                None => None,
            };
            let effective_conflict = match req.overwrite_mode {
                Some(m) => m,
                None if kind == ClientKind::Nmh
                    && cur_settings.default_conflict_mode
                        == afflux_ipc::OverwriteMode::Overwrite =>
                {
                    afflux_ipc::OverwriteMode::AutoRename
                }
                None => cur_settings.default_conflict_mode,
            };
            let effective_post_action =
                req.post_action
                    .or_else(|| match &cur_settings.default_post_action {
                        PostActionSpec::OpenFile if kind == ClientKind::Nmh => None,
                        PostActionSpec::OpenFile
                        | PostActionSpec::OpenFolder
                        | PostActionSpec::Notify => Some(cur_settings.default_post_action.clone()),
                        _ => None,
                    });
            let opts = AddDownloadOptions {
                url: req.url,
                output_dir: req
                    .output_dir
                    .map(PathBuf::from)
                    .or_else(|| Some(PathBuf::from(cur_settings.default_download_dir))),
                filename: req.filename,
                connections: req.connections.or(Some(cur_settings.default_connections)),
                conflict_mode: map_conflict_mode(Some(effective_conflict)),
                priority: req.priority,
                category: req.category,
                expected_checksum,
                speed_limit_bps: req.speed_limit_bps,
                queue_id: req.queue_id.unwrap_or(1),
                post_action: effective_post_action.map(map_post_action_to_core),
                headers: req.headers,
                cookies: req.cookies,
                referer: req.referer,
                user_agent: req.user_agent,
            };
            match engine.add_download(opts).await {
                Ok(dl_id) => match engine.get(dl_id).await {
                    Ok(Some(rec)) => Some(Envelope::response_ok(
                        id,
                        ResponsePayload::Download(Box::new(map_record(rec))),
                    )),
                    _ => Some(Envelope::response_err(
                        id,
                        ErrorCode::Internal,
                        "download created but could not be loaded",
                    )),
                },
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::EnqueueMedia(req) => {
            if let Err(err) = afflux_core::media::validate_http_url(&req.url) {
                return Some(map_core_err(id, err));
            }
            let mgr = match open_local_sidecar_manager(sidecar_dir) {
                Ok(m) => m,
                Err(_) => {
                    return Some(Envelope::response_err(
                        id,
                        ErrorCode::ExtractorUnavailable,
                        "Media sidecars are not installed yet (open Settings → Install Sidecars)",
                    ));
                }
            };
            let cur_settings = settings.snapshot();
            // Direct HLS/DASH manifests skip yt-dlp and go straight to adaptive download + ffmpeg mux.
            if is_adaptive_manifest_url(&req.url) {
                if mgr.resolve_verified(SidecarKind::Ffmpeg).is_err() {
                    return Some(Envelope::response_err(
                        id,
                        ErrorCode::ExtractorUnavailable,
                        "ffmpeg sidecar is required for adaptive HLS/DASH streams (Settings → Install Sidecars)",
                    ));
                }
                let adaptive_req = AdaptiveDownloadRequest {
                    source_url: req.url.clone(),
                    video_url: req.url,
                    audio_url: None,
                    output_dir: PathBuf::from(cur_settings.default_download_dir),
                    filename: None,
                    audio_only: false,
                    headers: std::collections::BTreeMap::new(),
                    audio_headers: std::collections::BTreeMap::new(),
                    cookies: req.cookies,
                    referer: req.referer,
                    user_agent: req.user_agent,
                    proxy_url: settings.effective_proxy(),
                    stage_dir: None,
                    save_as_mkv: false,
                    subtitles: Vec::new(),
                    thumbnail_url: None,
                };
                return spawn_tracked_adaptive(
                    id,
                    engine,
                    mgr,
                    adaptive_scheduler.clone(),
                    adaptive_req,
                )
                .await;
            }
            let extract_guard = match shared_extract_queue().try_enqueue() {
                Ok(g) => g,
                Err(msg) => {
                    return Some(Envelope::response_err(id, ErrorCode::Internal, msg));
                }
            };
            let out_dir = PathBuf::from(cur_settings.default_download_dir.clone());
            // Return a tracked `Probing` ("Extracting media…") row IMMEDIATELY so the
            // browser popup never hangs 15–60s waiting on yt-dlp. The exact same `#id`
            // transitions in place: Probing → Downloading → Completed (or Failed / Canceled).
            let (dl_id, mut cancel_rx) =
                match engine.register_extracting_job(&req.url, &out_dir).await {
                    Ok(pair) => pair,
                    Err(err) => return Some(map_core_err(id, err)),
                };
            let initial_resp = match engine.get(dl_id).await {
                Ok(Some(rec)) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::Download(Box::new(map_record(rec))),
                )),
                _ => Some(Envelope::response_err(
                    id,
                    ErrorCode::Internal,
                    "media job created but could not be loaded",
                )),
            };

            let eng = engine.clone();
            let scheduler = adaptive_scheduler.clone();
            let eff_proxy = settings.effective_proxy();
            tokio::spawn(async move {
                let _extract_permit = tokio::select! {
                    p = extract_guard.acquire() => match p {
                        Ok(permit) => permit,
                        Err(_) => {
                            eng.finish_adaptive_job(
                                dl_id,
                                Err(CoreError::Internal("extraction queue closed".into())),
                                false,
                            ).await;
                            return;
                        }
                    },
                    sig = wait_control_stop(&mut cancel_rx) => {
                        eng.finish_adaptive_job(
                            dl_id,
                            Err(CoreError::Internal(if sig == ControlSignal::Cancel { "canceled".into() } else { "daemon stopped".into() })),
                            sig == ControlSignal::Cancel,
                        ).await;
                        return;
                    }
                };
                let opts = ExtractOptions {
                    referer: req.referer.clone(),
                    user_agent: req.user_agent.clone(),
                    ..ExtractOptions::default()
                };
                let info =
                    match run_yt_dlp_extract_cancellable(&mgr, &req.url, &opts, cancel_rx.clone())
                        .await
                    {
                        Ok(i) => i,
                        Err(err) => {
                            let canceled = *cancel_rx.borrow() == ControlSignal::Cancel;
                            eng.finish_adaptive_job(dl_id, Err(err), canceled).await;
                            return;
                        }
                    };
                drop(_extract_permit);

                // Live streams record to crash-safe Matroska (`.mkv`) with bounded caps,
                // staging + collision-safe publication, scheduler slot, headers, and proxy.
                if info.is_live {
                    if mgr.resolve_verified(SidecarKind::Ffmpeg).is_err() {
                        eng.finish_adaptive_job(
                            dl_id,
                            Err(CoreError::ExtractorUnavailable(
                                "ffmpeg sidecar is required for live-stream recording (Settings → Media Sidecars)".into(),
                            )),
                            false,
                        ).await;
                        return;
                    }
                    let live_muxed = info
                        .video_tracks
                        .iter()
                        .filter(|t| t.kind == afflux_core::media::MediaStreamKind::Muxed)
                        .max_by_key(|t| (t.height.unwrap_or(0), t.bandwidth_bps.unwrap_or(0)));
                    let live_video = info
                        .video_tracks
                        .iter()
                        .max_by_key(|t| (t.height.unwrap_or(0), t.bandwidth_bps.unwrap_or(0)));
                    let live_audio = info
                        .audio_tracks
                        .iter()
                        .max_by_key(|t| t.bandwidth_bps.unwrap_or(0));
                    let Some(primary) = live_muxed.or(live_video).or(live_audio) else {
                        eng.finish_adaptive_job(
                            dl_id,
                            Err(CoreError::InvalidRequest(
                                "no playable non-DRM format available".into(),
                            )),
                            false,
                        )
                        .await;
                        return;
                    };
                    let audio_pair = if live_muxed.is_none() && live_video.is_some() {
                        live_audio
                    } else {
                        None
                    };
                    let base_title = info
                        .title
                        .as_deref()
                        .and_then(afflux_core::sanitize_filename)
                        .unwrap_or_else(|| format!("live-{dl_id}"));
                    let file_name = if base_title.to_ascii_lowercase().ends_with(".mkv") {
                        base_title
                    } else {
                        format!("{base_title}.mkv")
                    };
                    let host_for_slot = url::Url::parse(&primary.url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or_else(|| "live".into());
                    let staged_path = unique_live_staging_path(&out_dir, dl_id);
                    let rec_req = LiveRecordRequest {
                        stream_url: primary.url.clone(),
                        audio_url: audio_pair.map(|a| a.url.clone()),
                        output_path: staged_path,
                        max_secs: DEFAULT_LIVE_MAX_SECS,
                        max_bytes: DEFAULT_LIVE_MAX_BYTES,
                        overwrite: false,
                        headers: primary.headers.clone(),
                        audio_headers: audio_pair.map(|a| a.headers.clone()).unwrap_or_default(),
                        referer: req.referer,
                        user_agent: req.user_agent,
                        proxy_url: eff_proxy,
                    };
                    run_live_recording_job(
                        dl_id,
                        eng,
                        mgr,
                        scheduler,
                        host_for_slot,
                        out_dir,
                        file_name,
                        rec_req,
                        cancel_rx,
                    )
                    .await;
                    return;
                }

                let best_muxed = info
                    .video_tracks
                    .iter()
                    .filter(|t| {
                        t.kind == afflux_core::media::MediaStreamKind::Muxed
                            && !is_adaptive_manifest_url(&t.url)
                    })
                    .max_by_key(|t| (t.height.unwrap_or(0), t.bandwidth_bps.unwrap_or(0)));
                let best_video = info
                    .video_tracks
                    .iter()
                    .max_by_key(|t| (t.height.unwrap_or(0), t.bandwidth_bps.unwrap_or(0)));
                let best_audio = info
                    .audio_tracks
                    .iter()
                    .max_by_key(|t| t.bandwidth_bps.unwrap_or(0));
                let Some(primary) = best_muxed.or(best_video).or(best_audio) else {
                    eng.finish_adaptive_job(
                        dl_id,
                        Err(CoreError::InvalidRequest(
                            "no playable non-DRM format available".into(),
                        )),
                        false,
                    )
                    .await;
                    return;
                };

                let audio_only = best_muxed.is_none() && best_video.is_none();
                let direct_http =
                    best_muxed.is_some() || (audio_only && !is_adaptive_manifest_url(&primary.url));
                if direct_http {
                    let ext = if audio_only { "m4a" } else { "mp4" };
                    let desired = info
                        .title
                        .as_deref()
                        .and_then(afflux_core::sanitize_filename)
                        .map(|t| {
                            if t.contains('.') {
                                t
                            } else {
                                format!("{t}.{ext}")
                            }
                        })
                        .unwrap_or_else(|| format!("afflux-media.{ext}"));
                    if let Err(err) = eng
                        .promote_extracting_to_http(
                            dl_id,
                            &primary.url,
                            &desired,
                            audio_only,
                            primary.headers.clone(),
                            req.cookies,
                            req.referer,
                            req.user_agent,
                        )
                        .await
                    {
                        eng.finish_adaptive_job(dl_id, Err(err), false).await;
                    }
                    return;
                }

                if mgr.resolve_verified(SidecarKind::Ffmpeg).is_err() {
                    eng.finish_adaptive_job(
                        dl_id,
                        Err(CoreError::ExtractorUnavailable(
                            "ffmpeg sidecar is required for adaptive media muxing (Settings → Media Sidecars)".into(),
                        )),
                        false,
                    ).await;
                    return;
                }

                let audio_pair = if best_muxed.is_none() && best_video.is_some() {
                    best_audio
                } else {
                    None
                };
                let mut adaptive_req = AdaptiveDownloadRequest {
                    source_url: req.url,
                    video_url: primary.url.clone(),
                    audio_url: audio_pair.map(|a| a.url.clone()),
                    output_dir: out_dir.clone(),
                    filename: info.title.clone(),
                    audio_only,
                    headers: primary.headers.clone(),
                    audio_headers: audio_pair.map(|a| a.headers.clone()).unwrap_or_default(),
                    cookies: None,
                    referer: req.referer,
                    user_agent: req.user_agent,
                    proxy_url: eff_proxy,
                    stage_dir: Some(adaptive_staging_dir(&out_dir, dl_id)),
                    save_as_mkv: false,
                    subtitles: Vec::new(),
                    thumbnail_url: None,
                };
                if let Err(err) = save_adaptive_resume_blob(&eng, dl_id, &adaptive_req).await {
                    tracing::warn!(id = dl_id, error = %err, "failed to persist adaptive resume blob");
                }
                adaptive_req.stage_dir = Some(adaptive_staging_dir(&out_dir, dl_id));
                let display_name = adaptive_output_filename(&adaptive_req);
                let _ = eng
                    .transition_extracting_to_downloading(dl_id, &display_name, audio_only)
                    .await;
                spawn_adaptive_worker(dl_id, eng, mgr, scheduler, adaptive_req, cancel_rx).await;
            });
            initial_resp
        }
        Command::ExtractPlaylist { url } => {
            if let Err(err) = afflux_core::media::validate_http_url(&url) {
                return Some(map_core_err(id, err));
            }
            let mgr = match open_local_sidecar_manager(sidecar_dir) {
                Ok(m) => m,
                Err(_) => {
                    return Some(Envelope::response_err(
                        id,
                        ErrorCode::ExtractorUnavailable,
                        "Media sidecars are not installed yet (open Settings → Media Sidecars)",
                    ));
                }
            };
            let extract_guard = match shared_extract_queue().try_enqueue() {
                Ok(g) => g,
                Err(msg) => {
                    return Some(Envelope::response_err(id, ErrorCode::Internal, msg));
                }
            };
            let tx = reply_tx.clone();
            let stop_rx = shutdown_to_control(shutdown_tx.subscribe());
            tokio::spawn(async move {
                let mut stop_wait = stop_rx.clone();
                let _permit = tokio::select! {
                    p = extract_guard.acquire() => match p {
                        Ok(permit) => permit,
                        Err(_) => {
                            let _ = tx.send(Envelope::response_err(id, ErrorCode::Internal, "extraction queue closed")).await;
                            return;
                        }
                    },
                    _ = wait_control_stop(&mut stop_wait) => {
                        let _ = tx.send(Envelope::response_err(id, ErrorCode::Internal, "daemon stopped")).await;
                        return;
                    }
                };
                let resp = match run_yt_dlp_extract_playlist_cancellable(
                    &mgr,
                    &url,
                    &ExtractOptions::default(),
                    stop_rx,
                )
                .await
                {
                    Ok(pl) => Envelope::response_ok(
                        id,
                        ResponsePayload::PlaylistInfo(PlaylistInfoView {
                            source_url: pl.source_url,
                            title: pl.title,
                            items: pl
                                .items
                                .into_iter()
                                .map(|it| PlaylistEntryView {
                                    id: it.id,
                                    title: it.title,
                                    url: it.url,
                                    duration_ms: it.duration_ms,
                                })
                                .collect(),
                        }),
                    ),
                    Err(err) => map_core_err(id, err),
                };
                let _ = tx.send(resp).await;
            });
            None
        }
        Command::RecordLiveStream(req) => {
            if let Err(err) = afflux_core::media::validate_http_url(&req.url) {
                return Some(map_core_err(id, err));
            }
            let mgr = match open_local_sidecar_manager(sidecar_dir) {
                Ok(m) => m,
                Err(_) => {
                    return Some(Envelope::response_err(
                        id,
                        ErrorCode::ExtractorUnavailable,
                        "ffmpeg sidecar is not installed (open Settings → Media Sidecars)",
                    ));
                }
            };
            if mgr.resolve_verified(SidecarKind::Ffmpeg).is_err() {
                return Some(Envelope::response_err(
                    id,
                    ErrorCode::ExtractorUnavailable,
                    "ffmpeg sidecar is required for live-stream recording",
                ));
            }
            let cur_settings = settings.snapshot();
            let out_dir = PathBuf::from(cur_settings.default_download_dir);
            let raw_name = req
                .filename
                .as_deref()
                .and_then(afflux_core::sanitize_filename)
                .unwrap_or_else(|| "live-recording.mkv".into());
            let file_name = if raw_name.to_ascii_lowercase().ends_with(".mkv") {
                raw_name
            } else {
                format!("{raw_name}.mkv")
            };
            let (dl_id, cancel_rx) = match engine
                .register_adaptive_job(&req.url, &file_name, &out_dir, false)
                .await
            {
                Ok(pair) => pair,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let initial_resp = match engine.get(dl_id).await {
                Ok(Some(rec)) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::Download(Box::new(map_record(rec))),
                )),
                _ => Some(Envelope::response_err(
                    id,
                    ErrorCode::Internal,
                    "live recording created but could not be loaded",
                )),
            };
            let host_for_slot = url::Url::parse(&req.url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| "live".into());
            let staged_path = unique_live_staging_path(&out_dir, dl_id);
            let rec_req = LiveRecordRequest {
                stream_url: req.url,
                audio_url: None,
                output_path: staged_path,
                max_secs: req.max_secs.unwrap_or(DEFAULT_LIVE_MAX_SECS),
                max_bytes: req.max_bytes.unwrap_or(DEFAULT_LIVE_MAX_BYTES),
                overwrite: false,
                headers: std::collections::BTreeMap::new(),
                audio_headers: std::collections::BTreeMap::new(),
                referer: req.referer,
                user_agent: req.user_agent,
                proxy_url: settings.effective_proxy(),
            };
            let eng = engine.clone();
            let scheduler = adaptive_scheduler.clone();
            tokio::spawn(async move {
                run_live_recording_job(
                    dl_id,
                    eng,
                    mgr,
                    scheduler,
                    host_for_slot,
                    out_dir,
                    file_name,
                    rec_req,
                    cancel_rx,
                )
                .await;
            });
            initial_resp
        }
        Command::AddMediaDownload(req) => {
            if let Err(err) = afflux_core::media::validate_http_url(&req.source_url) {
                return Some(map_core_err(id, err));
            }
            if let Err(err) = afflux_core::media::validate_http_url(&req.video_url) {
                return Some(map_core_err(id, err));
            }
            if let Some(a) = &req.audio_url
                && let Err(err) = afflux_core::media::validate_http_url(a)
            {
                return Some(map_core_err(id, err));
            }
            let mgr = match open_local_sidecar_manager(sidecar_dir) {
                Ok(m) => m,
                Err(_) => {
                    return Some(Envelope::response_err(
                        id,
                        ErrorCode::ExtractorUnavailable,
                        "ffmpeg sidecar is not installed (open Settings → Install Sidecars)",
                    ));
                }
            };
            if mgr.resolve_verified(SidecarKind::Ffmpeg).is_err() {
                return Some(Envelope::response_err(
                    id,
                    ErrorCode::ExtractorUnavailable,
                    "ffmpeg sidecar is required for adaptive HLS/DASH muxing (Settings → Install Sidecars)",
                ));
            }
            if req.audio_only && req.audio_url.is_some() {
                return Some(Envelope::response_err(
                    id,
                    ErrorCode::InvalidRequest,
                    "audio_only cannot be combined with audio_url",
                ));
            }
            let cur_settings = settings.snapshot();
            let audio_only = req.audio_only
                || (req.audio_url.is_none()
                    && req
                        .headers
                        .get("x-afflux-audio-only")
                        .is_some_and(|v| v == "1"));
            let mut clean_headers = req.headers;
            clean_headers.remove("x-afflux-audio-only");
            let adaptive_req = AdaptiveDownloadRequest {
                source_url: req.source_url,
                video_url: req.video_url,
                audio_url: req.audio_url,
                output_dir: PathBuf::from(cur_settings.default_download_dir),
                filename: req.filename,
                audio_only,
                headers: clean_headers,
                audio_headers: req.audio_headers,
                cookies: req.cookies,
                referer: req.referer,
                user_agent: req.user_agent,
                proxy_url: settings.effective_proxy(),
                stage_dir: None,
                save_as_mkv: req.save_as_mkv,
                subtitles: req
                    .subtitles
                    .into_iter()
                    .map(|s| AdaptiveSubtitleSpec {
                        language: s.language,
                        url: s.url,
                        ext: s.ext,
                    })
                    .collect(),
                thumbnail_url: req.thumbnail_url,
            };
            spawn_tracked_adaptive(id, engine, mgr, adaptive_scheduler.clone(), adaptive_req).await
        }
        Command::ExtractMedia { url } => {
            if let Err(err) = afflux_core::media::validate_http_url(&url) {
                return Some(map_core_err(id, err));
            }
            let mgr = match open_local_sidecar_manager(sidecar_dir) {
                Ok(m) => m,
                Err(_) => {
                    return Some(Envelope::response_err(
                        id,
                        ErrorCode::ExtractorUnavailable,
                        "Media extractor (yt-dlp + yt-dlp-ejs + QuickJS) is not installed yet",
                    ));
                }
            };
            let extract_guard = match shared_extract_queue().try_enqueue() {
                Ok(g) => g,
                Err(msg) => {
                    return Some(Envelope::response_err(id, ErrorCode::Internal, msg));
                }
            };
            let tx = reply_tx.clone();
            let stop_rx = shutdown_to_control(shutdown_tx.subscribe());
            tokio::spawn(async move {
                let mut stop_wait = stop_rx.clone();
                let _permit = tokio::select! {
                    p = extract_guard.acquire() => match p {
                        Ok(permit) => permit,
                        Err(_) => {
                            let _ = tx.send(Envelope::response_err(id, ErrorCode::Internal, "extraction queue closed")).await;
                            return;
                        }
                    },
                    _ = wait_control_stop(&mut stop_wait) => {
                        let _ = tx.send(Envelope::response_err(id, ErrorCode::Internal, "daemon stopped")).await;
                        return;
                    }
                };
                let reply = match run_yt_dlp_extract_cancellable(
                    &mgr,
                    &url,
                    &ExtractOptions::default(),
                    stop_rx,
                )
                .await
                {
                    Ok(info) => {
                        Envelope::response_ok(id, ResponsePayload::MediaInfo(map_media_info(info)))
                    }
                    Err(err) => map_core_err(id, err),
                };
                let _ = tx.send(reply).await;
            });
            None
        }
        Command::GetSidecarStatus => {
            let upstream = match UpstreamSidecarManifest::embedded() {
                Ok(u) => u,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let report = inspect_sidecar_status(sidecar_dir, &upstream, current_platform_key());
            Some(Envelope::response_ok(
                id,
                ResponsePayload::SidecarStatus(map_sidecar_status(report)),
            ))
        }
        Command::InstallSidecars => {
            let Some(plat) = current_platform_key() else {
                return Some(Envelope::response_err(
                    id,
                    ErrorCode::ExtractorUnavailable,
                    "no pinned media sidecars for this platform",
                ));
            };
            let upstream = match UpstreamSidecarManifest::embedded() {
                Ok(u) => u,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let cfg = MediaDownloaderConfig {
                proxy_url: settings.effective_proxy(),
                timeout: std::time::Duration::from_secs(120),
                ..MediaDownloaderConfig::default()
            };
            let client = match build_media_http_client(&cfg) {
                Ok(c) => c,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let dir = sidecar_dir.to_path_buf();
            let tx = reply_tx.clone();
            tokio::spawn(async move {
                let reply = match install_sidecars(&client, &cfg, &dir, &upstream, plat).await {
                    Ok(report) => Envelope::response_ok(
                        id,
                        ResponsePayload::SidecarStatus(map_sidecar_status(report)),
                    ),
                    Err(err) => map_core_err(id, err),
                };
                let _ = tx.send(reply).await;
            });
            None
        }
        Command::RemoveSidecars => {
            let upstream = match UpstreamSidecarManifest::embedded() {
                Ok(u) => u,
                Err(err) => return Some(map_core_err(id, err)),
            };
            match remove_sidecars(sidecar_dir, &upstream, current_platform_key()) {
                Ok(report) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::SidecarStatus(map_sidecar_status(report)),
                )),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::CheckForUpdates { force } => {
            let cur_settings = settings.snapshot();
            if !force && !cur_settings.check_updates_enabled {
                return Some(Envelope::response_ok(
                    id,
                    ResponsePayload::UpdateCheck(UpdateCheckInfo {
                        current_version: env!("CARGO_PKG_VERSION").into(),
                        latest_version: env!("CARGO_PKG_VERSION").into(),
                        update_available: false,
                        release_url: format!("https://github.com/{UPDATE_REPO}/releases"),
                        skipped: true,
                    }),
                ));
            }
            let cfg = MediaDownloaderConfig {
                proxy_url: settings.effective_proxy(),
                timeout: std::time::Duration::from_secs(15),
                ..MediaDownloaderConfig::default()
            };
            let client = match build_media_http_client(&cfg) {
                Ok(c) => c,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let tx = reply_tx.clone();
            tokio::spawn(async move {
                let reply = match check_github_release_update(
                    &client,
                    UPDATE_REPO,
                    env!("CARGO_PKG_VERSION"),
                )
                .await
                {
                    Ok(res) => Envelope::response_ok(
                        id,
                        ResponsePayload::UpdateCheck(UpdateCheckInfo {
                            current_version: res.current_version,
                            latest_version: res.latest_version,
                            update_available: res.update_available,
                            release_url: res.release_url,
                            skipped: false,
                        }),
                    ),
                    Err(err) => map_core_err(id, err),
                };
                let _ = tx.send(reply).await;
            });
            None
        }
        Command::RefreshDownloadUrl(req) => {
            match engine
                .refresh_link(RefreshLinkRequest {
                    id: req.id,
                    url: req.url,
                    headers: req.headers,
                    cookies: req.cookies,
                    referer: req.referer,
                    user_agent: req.user_agent,
                })
                .await
            {
                Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::PauseDownload { id: dl_id } => match engine.pause(dl_id).await {
            Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ResumeDownload { id: dl_id } => {
            if let Ok(Some(rec)) = engine.get(dl_id).await
                && rec.source_kind == "adaptive"
            {
                return match resume_adaptive_download(
                    dl_id,
                    engine,
                    settings,
                    sidecar_dir,
                    adaptive_scheduler,
                )
                .await
                {
                    Ok(_) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
                    Err(err) => Some(map_core_err(id, err)),
                };
            }
            match engine.resume(dl_id).await {
                Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::CancelDownload { id: dl_id } => match engine.cancel(dl_id).await {
            Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::RemoveDownload {
            id: dl_id,
            delete_file,
        } => match engine.remove_download(dl_id, delete_file).await {
            Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::PauseAll => match engine.pause_all().await {
            Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ResumeAll => {
            match resume_all_including_adaptive(engine, settings, sidecar_dir, adaptive_scheduler)
                .await
            {
                Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::GetDownload { id: dl_id } => match engine.get(dl_id).await {
            Ok(Some(rec)) => Some(Envelope::response_ok(
                id,
                ResponsePayload::Download(Box::new(map_record(rec))),
            )),
            Ok(None) => Some(Envelope::response_err(
                id,
                ErrorCode::NotFound,
                format!("download {dl_id} not found"),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ListDownloads(req) => {
            let filter = req.filter.map(map_state_to_core);
            let limit = req.effective_limit();
            let (category, queue_id, search) = if kind == ClientKind::Nmh {
                (None, None, None)
            } else {
                (req.category, req.queue_id, req.search)
            };
            match engine
                .list_filtered(req.cursor, limit, filter, category, queue_id, search)
                .await
            {
                Ok((rows, next_cursor)) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::DownloadList {
                        downloads: rows.into_iter().map(map_record).collect(),
                        next_cursor,
                    },
                )),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::GetDaemonStatus => Some(Envelope::response_ok(
            id,
            ResponsePayload::DaemonStatus(DaemonStatus {
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                protocol_version: PROTOCOL_VERSION,
                session_only_auth: engine.is_session_only_auth(),
                key_corrupt: engine.is_key_corrupt(),
                session_only_notice: engine.session_only_notice().map(str::to_string),
                proxy_restart_required: settings.restart_required(),
            }),
        )),
        Command::GetSettings => Some(Envelope::response_ok(
            id,
            ResponsePayload::Settings(settings.snapshot()),
        )),
        Command::UpdateSettings(next) => match settings.save(next) {
            Ok(saved) => {
                engine.set_global_speed_limit(saved.global_speed_limit_bps);
                engine
                    .scheduler()
                    .set_limits(saved.max_concurrent as usize, saved.max_per_host as usize);
                Some(Envelope::response_ok(id, ResponsePayload::Settings(saved)))
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {
                Some(Envelope::response_err(
                    id,
                    ErrorCode::InvalidRequest,
                    format!("invalid settings: {err}"),
                ))
            }
            Err(err) => Some(Envelope::response_err(
                id,
                ErrorCode::Internal,
                format!("failed saving settings: {err}"),
            )),
        },
        Command::ListQueues => match engine.db().list_queues().await {
            Ok(rows) => Some(Envelope::response_ok(
                id,
                ResponsePayload::QueueList(rows.into_iter().map(map_queue).collect()),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::UpsertQueue(req) => {
            let post_action = req.post_action.map(map_post_action_to_core);
            match engine
                .db()
                .upsert_queue(
                    req.id,
                    req.name,
                    req.max_concurrent,
                    req.speed_limit_bps,
                    req.enabled,
                    post_action,
                )
                .await
            {
                Ok(q) => {
                    let _ = engine.sync_queues().await;
                    Some(Envelope::response_ok(
                        id,
                        ResponsePayload::Queue(map_queue(q)),
                    ))
                }
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::DeleteQueue { id: qid } => match engine.db().delete_queue(qid).await {
            Ok(true) => {
                engine.scheduler().remove_queue_limit(qid);
                Some(Envelope::response_ok(id, ResponsePayload::Ok))
            }
            Ok(false) => Some(Envelope::response_err(
                id,
                ErrorCode::NotFound,
                format!("queue {qid} not found"),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::MoveToQueue {
            id: dl_id,
            queue_id,
        } => match engine.move_to_queue(dl_id, queue_id).await {
            Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::PauseQueue { queue_id } => match engine.pause_queue(queue_id).await {
            Ok(_) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ResumeQueue { queue_id } => match engine.resume_queue(queue_id).await {
            Ok(_) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ListSchedules => match engine.db().list_schedules().await {
            Ok(rows) => Some(Envelope::response_ok(
                id,
                ResponsePayload::ScheduleList(rows.into_iter().map(map_schedule).collect()),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::UpsertSchedule(req) => {
            match engine
                .db()
                .upsert_schedule(
                    req.id,
                    req.queue_id,
                    req.name,
                    req.enabled,
                    req.start_minute,
                    req.end_minute,
                    req.days_mask,
                    req.speed_limit_bps,
                    map_sched_start_to_core(req.action_on_start),
                    map_sched_end_to_core(req.action_on_end),
                )
                .await
            {
                Ok(s) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::Schedule(map_schedule(s)),
                )),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::DeleteSchedule { id: sid } => match engine.db().delete_schedule(sid).await {
            Ok(true) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Ok(false) => Some(Envelope::response_err(
                id,
                ErrorCode::NotFound,
                format!("schedule {sid} not found"),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ListCategories => match engine.db().list_categories().await {
            Ok(rows) => Some(Envelope::response_ok(
                id,
                ResponsePayload::CategoryList(rows.into_iter().map(map_category).collect()),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::UpsertCategory(cat) => {
            match engine
                .db()
                .upsert_category(CategoryRecord {
                    name: cat.name,
                    output_dir: cat.output_dir,
                    extensions: cat.extensions,
                    queue_id: cat.queue_id,
                })
                .await
            {
                Ok(c) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::Category(map_category(c)),
                )),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::DeleteCategory { name } => match engine.db().delete_category(name.clone()).await {
            Ok(true) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Ok(false) => Some(Envelope::response_err(
                id,
                ErrorCode::NotFound,
                format!("category '{name}' not found"),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::SetProxySecret { proxy_url } => match proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(url) => {
                if let Err(msg) = validate_proxy_url_allow_creds(url) {
                    return Some(Envelope::response_err(id, ErrorCode::InvalidRequest, msg));
                }
                match save_os_proxy_secret(url) {
                    Ok(()) => {
                        settings.mark_keyring_dirty();
                        Some(Envelope::response_ok(id, ResponsePayload::Ok))
                    }
                    Err(err) => Some(Envelope::response_err(
                        id,
                        ErrorCode::Internal,
                        err.to_string(),
                    )),
                }
            }
            None => match delete_os_proxy_secret() {
                Ok(()) => {
                    settings.mark_keyring_dirty();
                    Some(Envelope::response_ok(id, ResponsePayload::Ok))
                }
                Err(err) => Some(Envelope::response_err(
                    id,
                    ErrorCode::Internal,
                    err.to_string(),
                )),
            },
        },
        Command::GetProxyStatus => {
            let status = match load_os_proxy_secret() {
                Ok(Some(raw)) => {
                    let parsed = url::Url::parse(&raw).ok();
                    ProxyStatusInfo {
                        configured_in_keyring: true,
                        scheme: parsed.as_ref().map(|u| u.scheme().to_string()),
                        host: parsed
                            .as_ref()
                            .and_then(|u| u.host_str().map(str::to_string)),
                        has_credentials: proxy_has_credentials(&raw),
                        restart_required: settings.restart_required(),
                    }
                }
                _ => {
                    let fallback = settings.snapshot().proxy_url;
                    let parsed = fallback.as_deref().and_then(|r| url::Url::parse(r).ok());
                    ProxyStatusInfo {
                        configured_in_keyring: false,
                        scheme: parsed.as_ref().map(|u| u.scheme().to_string()),
                        host: parsed
                            .as_ref()
                            .and_then(|u| u.host_str().map(str::to_string)),
                        has_credentials: false,
                        restart_required: settings.restart_required(),
                    }
                }
            };
            Some(Envelope::response_ok(
                id,
                ResponsePayload::ProxyStatus(status),
            ))
        }
        Command::ListPackages => match engine.db().list_packages().await {
            Ok(list) => Some(Envelope::response_ok(
                id,
                ResponsePayload::PackageList(list.into_iter().map(map_package).collect()),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::UpsertPackage(UpsertPackageRequest {
            id: pkg_id,
            name,
            output_dir,
            category,
            queue_id,
            auto_extract,
        }) => match engine
            .db()
            .upsert_package(pkg_id, name, output_dir, category, queue_id, auto_extract)
            .await
        {
            Ok(pkg) => Some(Envelope::response_ok(
                id,
                ResponsePayload::Package(map_package(pkg)),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::DeletePackage { id: pkg_id } => match engine.db().delete_package(pkg_id).await {
            Ok(deleted) => Some(Envelope::response_ok(
                id,
                ResponsePayload::Count(u64::from(deleted)),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ExtractArchive {
            download_id,
            delete_after,
            external_tool_path,
        } => {
            let rec = match engine.get(download_id).await {
                Ok(Some(r)) => r,
                Ok(None) => {
                    return Some(Envelope::response_err(
                        id,
                        ErrorCode::NotFound,
                        format!("download {download_id} not found"),
                    ));
                }
                Err(err) => return Some(map_core_err(id, err)),
            };
            if rec.state != CoreState::Completed {
                return Some(Envelope::response_err(
                    id,
                    ErrorCode::InvalidRequest,
                    "download has not completed yet",
                ));
            }
            let Some(final_path) = rec.final_path else {
                return Some(Envelope::response_err(
                    id,
                    ErrorCode::InvalidRequest,
                    "download has not completed yet",
                ));
            };
            let Some(extract_guard) = try_acquire_extraction(download_id) else {
                return Some(Envelope::response_err(
                    id,
                    ErrorCode::InvalidRequest,
                    "extraction already in progress for this download",
                ));
            };
            let passwords = load_os_archive_passwords().unwrap_or_default();
            let opts = ExtractArchiveOptions {
                delete_after,
                passwords,
                external_tool_path: external_tool_path
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from),
                ..ExtractArchiveOptions::default()
            };
            let eng = engine.clone();
            let pkg_id = rec.package_id;
            let tx = reply_tx.clone();
            tokio::spawn(async move {
                let _guard = extract_guard;
                let archive_pb = PathBuf::from(final_path);
                let res =
                    tokio::task::spawn_blocking(move || extract_archive_safe(&archive_pb, &opts))
                        .await;
                let resp = match res {
                    Ok(Ok(extracted)) => {
                        if let Some(pid) = pkg_id {
                            let _ = eng.db().mark_package_extracted(pid).await;
                        }
                        Envelope::response_ok(
                            id,
                            ResponsePayload::ArchiveExtracted(ArchiveExtractResultInfo {
                                output_dir: extracted.output_dir.to_string_lossy().into_owned(),
                                extracted_files: extracted.extracted_files,
                                extracted_bytes: extracted.extracted_bytes,
                                format: format!("{:?}", extracted.format).to_ascii_lowercase(),
                                delete_warning: extracted.delete_warning,
                            }),
                        )
                    }
                    Ok(Err(err)) => map_core_err(id, err),
                    Err(_) => Envelope::response_err(
                        id,
                        ErrorCode::Internal,
                        "archive extraction worker panicked",
                    ),
                };
                let _ = tx.send(resp).await;
            });
            None
        }
        Command::GrabLinks { urls } => {
            let rules = engine
                .db()
                .list_packagizer_rules()
                .await
                .unwrap_or_default();
            let mut added = Vec::new();
            for raw in urls.into_iter().take(500) {
                let trimmed = raw.trim().to_string();
                let Ok(parsed) = url::Url::parse(&trimmed) else {
                    continue;
                };
                if !matches!(parsed.scheme(), "http" | "https") {
                    continue;
                }
                let host = parsed.host_str().unwrap_or("unknown").to_string();
                let clean_url = safe_grabber_url(&trimmed);
                let filename = afflux_core::http_parse::filename_from_url(&parsed)
                    .unwrap_or_else(|| "download".into());
                let rule_out = apply_rules(
                    &rules,
                    &PackagizerCandidate {
                        host: &host,
                        filename: &filename,
                        mime_type: None,
                        size_bytes: None,
                    },
                );
                let pkg_name = rule_out
                    .package_name
                    .unwrap_or_else(|| infer_package_name(&filename, &host));
                let dup = engine
                    .db()
                    .find_duplicate_by_url(clean_url.clone())
                    .await
                    .ok()
                    .flatten();
                let item = LinkGrabberItemRecord {
                    id: 0,
                    sanitized_url: clean_url,
                    host,
                    filename,
                    package_name: pkg_name,
                    availability: LinkAvailability::Unknown,
                    total_bytes: None,
                    mime_type: None,
                    is_duplicate: dup.is_some(),
                    duplicate_download_id: dup.map(|d| d.id),
                    auto_extract: rule_out.auto_extract,
                    target_category: rule_out.category,
                    target_dir: rule_out.output_dir,
                    target_queue_id: rule_out.queue_id,
                    target_priority: rule_out.priority,
                    selected: true,
                    error_message: None,
                    url_blob: None,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                };
                if let Ok(item_id) = engine.db().insert_link_grabber_item(item).await {
                    let _ = engine.save_grabber_url(item_id, &trimmed).await;
                    added.push(item_id);
                }
            }
            Some(Envelope::response_ok(
                id,
                ResponsePayload::Count(added.len() as u64),
            ))
        }
        Command::ListLinkGrabber => match engine.db().list_link_grabber_items().await {
            Ok(items) => Some(Envelope::response_ok(
                id,
                ResponsePayload::LinkGrabberList(items.into_iter().map(map_grabber_item).collect()),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::ProbeLinkGrabber { ids } => {
            let items = match engine.db().list_link_grabber_items().await {
                Ok(list) => list,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let id_filter: std::collections::HashSet<u64> = ids.into_iter().collect();
            let mut targets = Vec::new();
            for it in items {
                if !id_filter.is_empty() && !id_filter.contains(&it.id) {
                    continue;
                }
                let url = engine
                    .load_grabber_url(it.id, it.url_blob.as_deref())
                    .unwrap_or(it.sanitized_url);
                targets.push(ProbeTarget { id: it.id, url });
            }
            let proxy = settings.effective_proxy();
            let client = match build_probe_client(proxy.as_deref()) {
                Ok(c) => c,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let tx = reply_tx.clone();
            let eng = engine.clone();
            let mut shut_rx = shutdown_tx.subscribe();
            let item_meta: std::collections::HashMap<u64, LinkGrabberItemRecord> = eng
                .db()
                .list_link_grabber_items()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|it| (it.id, it))
                .collect();
            tokio::spawn(async move {
                let (cancel_tx, cancel_rx) = watch::channel(false);
                let shut_watcher = tokio::spawn(async move {
                    while !*shut_rx.borrow() {
                        if shut_rx.changed().await.is_err() {
                            return;
                        }
                    }
                    let _ = cancel_tx.send(true);
                });
                let outcomes = probe_links_batch(&client, targets, 4, cancel_rx).await;
                shut_watcher.abort();
                let rules = eng.db().list_packagizer_rules().await.unwrap_or_default();
                let count = outcomes.len() as u64;
                for o in outcomes {
                    let prev = item_meta.get(&o.id);
                    // Preserve duplicate status from GrabLinks (or recompute if absent).
                    let (is_dup, dup_id) = match prev {
                        Some(p) => (p.is_duplicate, p.duplicate_download_id),
                        None => (false, None),
                    };
                    let eff_filename = o
                        .filename
                        .clone()
                        .or_else(|| prev.map(|p| p.filename.clone()));
                    let _ = eng
                        .db()
                        .update_link_grabber_probe(
                            o.id,
                            o.availability,
                            o.total_bytes,
                            o.mime_type.clone(),
                            o.filename,
                            is_dup,
                            dup_id,
                            o.error_message,
                        )
                        .await;
                    // Re-evaluate Packagizer-lite rules now that MIME type & size are known.
                    if o.availability == LinkAvailability::Online
                        && let Some(p) = prev
                        && let Some(ref fname) = eff_filename
                    {
                        let r_out = apply_rules(
                            &rules,
                            &PackagizerCandidate {
                                host: &p.host,
                                filename: fname,
                                mime_type: o.mime_type.as_deref(),
                                size_bytes: o.total_bytes,
                            },
                        );
                        if r_out.matched_rule_name.is_some() {
                            let pkg_name =
                                r_out.package_name.unwrap_or_else(|| p.package_name.clone());
                            let _ = eng
                                .db()
                                .update_link_grabber_rules(
                                    o.id,
                                    pkg_name,
                                    r_out.category.or_else(|| p.target_category.clone()),
                                    r_out.output_dir.or_else(|| p.target_dir.clone()),
                                    r_out.queue_id.or(p.target_queue_id),
                                    r_out.priority.or(p.target_priority),
                                    p.auto_extract || r_out.auto_extract,
                                )
                                .await;
                        }
                    }
                }
                let _ = tx
                    .send(Envelope::response_ok(id, ResponsePayload::Count(count)))
                    .await;
            });
            None
        }
        Command::SetLinkGrabberSelected { ids, selected } => {
            match engine.db().set_link_grabber_selected(ids, selected).await {
                Ok(n) => Some(Envelope::response_ok(id, ResponsePayload::Count(n))),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::RemoveLinkGrabber { ids, offline_only } => {
            let evict_ids: Vec<u64> = if offline_only {
                engine
                    .db()
                    .list_link_grabber_items()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|it| it.availability == LinkAvailability::Offline)
                    .map(|it| it.id)
                    .collect()
            } else {
                ids.clone()
            };
            match engine
                .db()
                .delete_link_grabber_items(ids, offline_only)
                .await
            {
                Ok(n) => {
                    for gid in evict_ids {
                        engine.evict_grabber_url(gid);
                    }
                    Some(Envelope::response_ok(id, ResponsePayload::Count(n)))
                }
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::StartLinkGrabber { ids } => {
            let items = match engine.db().list_link_grabber_items().await {
                Ok(list) => list,
                Err(err) => return Some(map_core_err(id, err)),
            };
            let id_filter: std::collections::HashSet<u64> = ids.into_iter().collect();
            let cur_settings = settings.snapshot();
            let mut pkg_cache = std::collections::HashMap::<String, u64>::new();
            let mut started_ids = Vec::new();
            let mut consumed_ids = Vec::new();
            for it in items {
                let want = if id_filter.is_empty() {
                    it.selected && it.availability != LinkAvailability::Offline
                } else {
                    id_filter.contains(&it.id)
                };
                if !want {
                    continue;
                }
                let Some(full_url) = engine.load_grabber_url(it.id, it.url_blob.as_deref()) else {
                    continue;
                };
                let pkg_id = if let Some(&pid) = pkg_cache.get(&it.package_name) {
                    Some(pid)
                } else if let Ok(pkg) = engine
                    .db()
                    .upsert_package(
                        None,
                        it.package_name.clone(),
                        it.target_dir.clone(),
                        it.target_category.clone(),
                        it.target_queue_id,
                        it.auto_extract,
                    )
                    .await
                {
                    pkg_cache.insert(it.package_name.clone(), pkg.id);
                    Some(pkg.id)
                } else {
                    None
                };
                let mut opts = AddDownloadOptions::simple(full_url);
                opts.output_dir = it
                    .target_dir
                    .map(PathBuf::from)
                    .or_else(|| Some(PathBuf::from(&cur_settings.default_download_dir)));
                opts.filename = Some(it.filename);
                opts.connections = Some(cur_settings.default_connections);
                let safe_conflict =
                    if cur_settings.default_conflict_mode == afflux_ipc::OverwriteMode::Overwrite {
                        afflux_ipc::OverwriteMode::AutoRename
                    } else {
                        cur_settings.default_conflict_mode
                    };
                opts.conflict_mode = map_conflict_mode(Some(safe_conflict));
                if matches!(
                    cur_settings.default_post_action,
                    PostActionSpec::OpenFolder | PostActionSpec::Notify
                ) {
                    opts.post_action = Some(map_post_action_to_core(
                        cur_settings.default_post_action.clone(),
                    ));
                }
                opts.priority = it.target_priority.unwrap_or(0);
                opts.category = it.target_category;
                opts.queue_id = it.target_queue_id.unwrap_or(1);
                if let Ok(dl_id) = engine.add_download(opts).await {
                    if pkg_id.is_some() {
                        let _ = engine.db().set_download_package(dl_id, pkg_id).await;
                    }
                    engine.evict_grabber_url(it.id);
                    started_ids.push(dl_id);
                    consumed_ids.push(it.id);
                }
            }
            if !consumed_ids.is_empty() {
                let _ = engine
                    .db()
                    .delete_link_grabber_items(consumed_ids, false)
                    .await;
            }
            Some(Envelope::response_ok(
                id,
                ResponsePayload::Count(started_ids.len() as u64),
            ))
        }
        Command::ClearLinkGrabber => {
            let evict_ids: Vec<u64> = engine
                .db()
                .list_link_grabber_items()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|it| it.id)
                .collect();
            match engine.db().clear_link_grabber().await {
                Ok(n) => {
                    for gid in evict_ids {
                        engine.evict_grabber_url(gid);
                    }
                    Some(Envelope::response_ok(id, ResponsePayload::Count(n)))
                }
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::ListPackagizerRules => match engine.db().list_packagizer_rules().await {
            Ok(list) => Some(Envelope::response_ok(
                id,
                ResponsePayload::PackagizerRuleList(list.into_iter().map(map_rule).collect()),
            )),
            Err(err) => Some(map_core_err(id, err)),
        },
        Command::UpsertPackagizerRule(r) => {
            let rec = PackagizerRuleRecord {
                id: r.id,
                name: r.name,
                enabled: r.enabled,
                priority: r.priority,
                host_pattern: r.host_pattern,
                glob_pattern: r.glob_pattern,
                extension: r.extension,
                mime_prefix: r.mime_prefix,
                min_size_bytes: r.min_size_bytes,
                target_category: r.target_category,
                target_dir: r.target_dir,
                target_queue_id: r.target_queue_id,
                target_priority: r.target_priority,
                auto_extract: r.auto_extract,
                package_template: r.package_template,
                created_at_ms: 0,
                updated_at_ms: 0,
            };
            match engine.db().upsert_packagizer_rule(rec).await {
                Ok(saved) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::PackagizerRule(map_rule(saved)),
                )),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::DeletePackagizerRule { id: rule_id } => {
            match engine.db().delete_packagizer_rule(rule_id).await {
                Ok(deleted) => Some(Envelope::response_ok(
                    id,
                    ResponsePayload::Count(u64::from(deleted)),
                )),
                Err(err) => Some(map_core_err(id, err)),
            }
        }
        Command::GetArchivePasswordStatus => {
            let status = match load_os_archive_passwords() {
                Ok(list) => ArchivePasswordStatus {
                    count: list.len() as u32,
                    storage: "os_keyring".into(),
                },
                Err(_) => ArchivePasswordStatus {
                    count: 0,
                    storage: "unavailable".into(),
                },
            };
            Some(Envelope::response_ok(
                id,
                ResponsePayload::ArchivePasswordStatus(status),
            ))
        }
        Command::SetArchivePasswords { passwords } => match save_os_archive_passwords(&passwords) {
            Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(Envelope::response_err(
                id,
                ErrorCode::Internal,
                format!("OS keyring error: {err}"),
            )),
        },
        Command::ClearArchivePasswords => match delete_os_archive_passwords() {
            Ok(()) => Some(Envelope::response_ok(id, ResponsePayload::Ok)),
            Err(err) => Some(Envelope::response_err(
                id,
                ErrorCode::Internal,
                format!("OS keyring error: {err}"),
            )),
        },
        Command::CancelPowerAction => {
            power_coord.cancel();
            Some(Envelope::response_ok(id, ResponsePayload::Ok))
        }
        Command::SubscribeEvents => {
            *event_rx = Some(engine.subscribe());
            Some(Envelope::response_ok(id, ResponsePayload::Ok))
        }
        Command::Shutdown => {
            let _ = shutdown_tx.send(true);
            Some(Envelope::response_ok(id, ResponsePayload::Ok))
        }
    }
}

fn map_conflict_mode(mode: Option<afflux_ipc::OverwriteMode>) -> afflux_core::ConflictMode {
    match mode {
        Some(afflux_ipc::OverwriteMode::Overwrite) => afflux_core::ConflictMode::Overwrite,
        Some(afflux_ipc::OverwriteMode::Skip) => afflux_core::ConflictMode::Skip,
        _ => afflux_core::ConflictMode::AutoRename,
    }
}

fn map_state(state: CoreState) -> DownloadState {
    match state {
        CoreState::Queued => DownloadState::Queued,
        CoreState::Probing => DownloadState::Probing,
        CoreState::Downloading => DownloadState::Downloading,
        CoreState::Paused => DownloadState::Paused,
        CoreState::Completed => DownloadState::Completed,
        CoreState::Failed => DownloadState::Failed,
        CoreState::Canceled => DownloadState::Canceled,
        CoreState::RemoteChanged => DownloadState::RemoteChanged,
    }
}

fn map_state_to_core(state: DownloadState) -> CoreState {
    match state {
        DownloadState::Queued => CoreState::Queued,
        DownloadState::Probing => CoreState::Probing,
        DownloadState::Downloading => CoreState::Downloading,
        DownloadState::Paused => CoreState::Paused,
        DownloadState::Completed => CoreState::Completed,
        DownloadState::Failed => CoreState::Failed,
        DownloadState::Canceled => CoreState::Canceled,
        DownloadState::RemoteChanged => CoreState::RemoteChanged,
    }
}

fn map_err_code(code: CoreErrorCode) -> ErrorCode {
    match code {
        CoreErrorCode::ExpiredLink => ErrorCode::ExpiredLink,
        CoreErrorCode::DiskFull => ErrorCode::DiskFull,
        CoreErrorCode::PermissionDenied => ErrorCode::PermissionDenied,
        CoreErrorCode::TlsError => ErrorCode::TlsError,
        CoreErrorCode::RemoteChanged => ErrorCode::RemoteChanged,
        CoreErrorCode::NetworkTimeout => ErrorCode::NetworkTimeout,
        CoreErrorCode::NotFound => ErrorCode::NotFound,
        CoreErrorCode::InvalidRequest => ErrorCode::InvalidRequest,
        CoreErrorCode::DrmUnsupported => ErrorCode::DrmUnsupported,
        CoreErrorCode::ExtractorUnavailable => ErrorCode::ExtractorUnavailable,
        _ => ErrorCode::Internal,
    }
}

fn map_core_err(id: u64, err: CoreError) -> Envelope {
    Envelope::response_err(id, map_err_code(err.code()), err.to_string())
}

fn map_sidecar_status(report: SidecarStatusReport) -> MediaSidecarStatus {
    MediaSidecarStatus {
        platform: report.platform,
        bundle_version: report.bundle_version,
        yt_dlp_pair_tag: report.yt_dlp_pair_tag,
        ready: report.ready,
        items: report
            .items
            .into_iter()
            .map(|i| MediaSidecarItem {
                kind: format!("{:?}", i.kind).to_ascii_lowercase(),
                version: i.version,
                installed: i.installed,
                verified: i.verified,
                installed_version: i.installed_version,
                update_available: i.update_available,
                system_path: i.system_path,
                system_version: i.system_version,
            })
            .collect(),
    }
}

fn map_media_info(info: MediaInfo) -> MediaInfoView {
    let map_track = |t: afflux_core::media::MediaTrack| MediaTrackView {
        id: t.id,
        kind: format!("{:?}", t.kind).to_ascii_lowercase(),
        label: t.label.unwrap_or_else(|| {
            t.height
                .map(|h| format!("{h}p"))
                .unwrap_or_else(|| "track".into())
        }),
        codecs: t.codecs,
        width: t.width,
        height: t.height,
        bandwidth_bps: t.bandwidth_bps,
        url: t.url,
        headers: t.headers,
    };
    let subtitle_tracks: Vec<SubtitleTrackView> = info
        .subtitles
        .iter()
        .map(|s| SubtitleTrackView {
            language: s.language.clone(),
            name: s.label.clone(),
            url: s.url.clone(),
            ext: s.format.clone().unwrap_or_else(|| "vtt".into()),
        })
        .collect();
    let subtitle_languages = info.subtitles.into_iter().map(|s| s.language).collect();
    MediaInfoView {
        source_url: info.source_url,
        title: info.title,
        uploader: info.uploader,
        duration_ms: info.duration_ms,
        is_live: info.is_live,
        thumbnail_url: info.thumbnail_url,
        video_tracks: info.video_tracks.into_iter().map(map_track).collect(),
        audio_tracks: info.audio_tracks.into_iter().map(map_track).collect(),
        subtitle_languages,
        subtitle_tracks,
    }
}

/// Shared concurrency limiter + bounded waiting queue for all `yt-dlp` subprocesses.
struct ExtractQueue {
    sem: Arc<tokio::sync::Semaphore>,
    in_flight_or_queued: Arc<std::sync::atomic::AtomicUsize>,
    max_total: usize,
}

struct ExtractTicket {
    sem: Arc<tokio::sync::Semaphore>,
    in_flight_or_queued: Arc<std::sync::atomic::AtomicUsize>,
}

impl ExtractTicket {
    async fn acquire(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError> {
        self.sem.clone().acquire_owned().await
    }
}

impl Drop for ExtractTicket {
    fn drop(&mut self) {
        self.in_flight_or_queued
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl ExtractQueue {
    fn try_enqueue(&self) -> Result<ExtractTicket, &'static str> {
        loop {
            let cur = self
                .in_flight_or_queued
                .load(std::sync::atomic::Ordering::Acquire);
            if cur >= self.max_total {
                return Err("media extraction queue is full; try again shortly");
            }
            if self
                .in_flight_or_queued
                .compare_exchange(
                    cur,
                    cur + 1,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                )
                .is_ok()
            {
                return Ok(ExtractTicket {
                    sem: self.sem.clone(),
                    in_flight_or_queued: self.in_flight_or_queued.clone(),
                });
            }
        }
    }
}

fn shared_extract_queue() -> &'static ExtractQueue {
    static QUEUE: std::sync::OnceLock<ExtractQueue> = std::sync::OnceLock::new();
    QUEUE.get_or_init(|| ExtractQueue {
        sem: Arc::new(tokio::sync::Semaphore::new(2)),
        in_flight_or_queued: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        max_total: 10,
    })
}

async fn wait_control_stop(cancel_rx: &mut watch::Receiver<ControlSignal>) -> ControlSignal {
    loop {
        let sig = *cancel_rx.borrow();
        if matches!(
            sig,
            ControlSignal::Pause | ControlSignal::Cancel | ControlSignal::Shutdown
        ) {
            return sig;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<ControlSignal>().await;
        }
    }
}

async fn save_adaptive_resume_blob(
    engine: &DownloadEngine,
    dl_id: u64,
    req: &AdaptiveDownloadRequest,
) -> Result<(), CoreError> {
    let blob = AuthBlob {
        url: req.source_url.clone(),
        headers: req.headers.clone(),
        cookies: req.cookies.clone(),
        referer: req.referer.clone(),
        user_agent: req.user_agent.clone(),
        adaptive: Some(AdaptiveAuthState {
            source_url: req.source_url.clone(),
            video_url: req.video_url.clone(),
            audio_url: req.audio_url.clone(),
            filename: req.filename.clone(),
            audio_only: req.audio_only,
            save_as_mkv: req.save_as_mkv,
            audio_headers: req.audio_headers.clone(),
            subtitles: req.subtitles.clone(),
            thumbnail_url: req.thumbnail_url.clone(),
        }),
    };
    engine.save_adaptive_auth(dl_id, blob).await
}

async fn resume_all_including_adaptive(
    engine: &DownloadEngine,
    settings: &SettingsState,
    sidecar_dir: &Path,
    scheduler: &SlotScheduler,
) -> Result<(), CoreError> {
    let res = engine.resume_all().await;
    if let Ok(adapt_ids) = engine.list_adaptive_ids(true).await {
        for aid in adapt_ids {
            if let Ok(Some(rec)) = engine.get(aid).await
                && rec.state == CoreState::Paused
                && let Err(err) =
                    resume_adaptive_download(aid, engine, settings, sidecar_dir, scheduler).await
            {
                tracing::warn!(
                    id = aid,
                    error = %redact_urls_in_text(&err.to_string()),
                    "Failed to resume paused adaptive download"
                );
            }
        }
    }
    res
}

async fn resume_adaptive_download(
    dl_id: u64,
    engine: &DownloadEngine,
    settings: &SettingsState,
    sidecar_dir: &Path,
    scheduler: &SlotScheduler,
) -> Result<bool, CoreError> {
    let mgr = match open_local_sidecar_manager(sidecar_dir) {
        Ok(m) => m,
        Err(err) => {
            let msg = err.to_string();
            engine.finish_adaptive_job(dl_id, Err(err), false).await;
            return Err(CoreError::ExtractorUnavailable(msg));
        }
    };
    if let Err(err) = mgr.resolve_verified(SidecarKind::Ffmpeg) {
        let msg = err.to_string();
        engine.finish_adaptive_job(dl_id, Err(err), false).await;
        return Err(CoreError::ExtractorUnavailable(msg));
    }
    let Some(blob) = engine.load_adaptive_auth(dl_id).await? else {
        let msg = "adaptive credentials unavailable after restart; re-add the stream";
        engine
            .finish_adaptive_job(
                dl_id,
                Err(CoreError::ExpiredLink {
                    status: 401,
                    message: msg.into(),
                }),
                false,
            )
            .await;
        return Err(CoreError::ExpiredLink {
            status: 401,
            message: msg.into(),
        });
    };
    let Some(adapt) = blob.adaptive else {
        let msg = "adaptive resume state missing (legacy job); please re-add the stream";
        engine
            .finish_adaptive_job(dl_id, Err(CoreError::InvalidRequest(msg.into())), false)
            .await;
        return Err(CoreError::InvalidRequest(msg.into()));
    };
    let (rec, cancel_rx) = match engine.begin_adaptive_resume(dl_id).await? {
        AdaptiveResumeStart::Started(rec, rx) => (rec, rx),
        AdaptiveResumeStart::Deferred => return Ok(true),
        AdaptiveResumeStart::NotEligible => return Ok(false),
    };
    let out_dir = PathBuf::from(&rec.output_dir);
    let adaptive_req = AdaptiveDownloadRequest {
        source_url: adapt.source_url,
        video_url: adapt.video_url,
        audio_url: adapt.audio_url,
        output_dir: out_dir.clone(),
        filename: adapt.filename,
        audio_only: adapt.audio_only,
        headers: blob.headers,
        audio_headers: adapt.audio_headers,
        cookies: blob.cookies,
        referer: blob.referer,
        user_agent: blob.user_agent,
        proxy_url: settings.effective_proxy(),
        stage_dir: Some(adaptive_staging_dir(&out_dir, dl_id)),
        save_as_mkv: adapt.save_as_mkv,
        subtitles: adapt.subtitles,
        thumbnail_url: adapt.thumbnail_url,
    };
    let eng = engine.clone();
    let sched = scheduler.clone();
    tokio::spawn(async move {
        spawn_adaptive_worker(dl_id, eng, mgr, sched, adaptive_req, cancel_rx).await;
    });
    Ok(true)
}

async fn spawn_adaptive_worker(
    dl_id: u64,
    eng: DownloadEngine,
    mgr: afflux_core::media::extractor::SidecarManager,
    scheduler: SlotScheduler,
    mut adaptive_req: AdaptiveDownloadRequest,
    mut cancel_rx: watch::Receiver<ControlSignal>,
) {
    loop {
        let host_for_slot = url::Url::parse(&adaptive_req.video_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| "adaptive".into());
        let _permit = tokio::select! {
            p = scheduler.acquire_for(Some(dl_id), &host_for_slot, 1, 0) => p,
            sig = wait_control_stop(&mut cancel_rx) => {
                if sig == ControlSignal::Pause {
                    match eng.pause_adaptive_finished(dl_id).await {
                        AdaptivePauseOutcome::ResumePending => {
                            if let Ok(AdaptiveResumeStart::Started(_, rx)) =
                                eng.begin_adaptive_resume(dl_id).await
                            {
                                cancel_rx = rx;
                                continue;
                            }
                        }
                        AdaptivePauseOutcome::Paused | AdaptivePauseOutcome::Canceled => {}
                    }
                } else {
                    eng.finish_adaptive_job(
                        dl_id,
                        Err(CoreError::Internal(if sig == ControlSignal::Cancel {
                            "canceled".into()
                        } else {
                            "daemon stopped before mux completed".into()
                        })),
                        sig == ControlSignal::Cancel,
                    )
                    .await;
                }
                return;
            }
        };

        let (prog_tx, mut prog_rx) = tokio::sync::watch::channel((0u64, None::<u64>));
        let cb: afflux_core::media::sidecar_provision::AdaptiveProgressCb =
            Arc::new(move |done, total| {
                let _ = prog_tx.send((done, total));
            });
        let eng_prog = eng.clone();
        let prog_task = tokio::spawn(async move {
            let mut last_bytes = 0u64;
            let mut last_at = std::time::Instant::now();
            while prog_rx.changed().await.is_ok() {
                let (done, total) = *prog_rx.borrow_and_update();
                let now = std::time::Instant::now();
                let dt = now.duration_since(last_at).as_secs_f64();
                if dt < 0.25 && done > last_bytes {
                    continue;
                }
                let speed = if dt > 0.0 && done >= last_bytes {
                    ((done - last_bytes) as f64 / dt) as u64
                } else {
                    0
                };
                last_bytes = done;
                last_at = now;
                eng_prog
                    .report_adaptive_progress(dl_id, done, total, speed)
                    .await;
            }
        });

        let limiter = Some(eng.global_limiter());
        let result = download_and_mux_adaptive_cancellable(
            &mgr,
            &adaptive_req,
            Some(cb),
            limiter,
            Some(cancel_rx.clone()),
        )
        .await;
        let sig = *cancel_rx.borrow();
        prog_task.abort();

        if result.is_err() && sig == ControlSignal::Pause {
            match eng.pause_adaptive_finished(dl_id).await {
                AdaptivePauseOutcome::ResumePending => {
                    if let Ok(AdaptiveResumeStart::Started(_, rx)) =
                        eng.begin_adaptive_resume(dl_id).await
                    {
                        cancel_rx = rx;
                        adaptive_req.stage_dir =
                            Some(adaptive_staging_dir(&adaptive_req.output_dir, dl_id));
                        continue;
                    }
                    return;
                }
                AdaptivePauseOutcome::Paused => {
                    tracing::info!(
                        id = dl_id,
                        "adaptive media download paused (staging preserved)"
                    );
                    return;
                }
                AdaptivePauseOutcome::Canceled => {
                    tracing::info!(id = dl_id, "adaptive media download canceled while pausing");
                    return;
                }
            }
        }
        let canceled = result.is_err() && sig == ControlSignal::Cancel;
        match &result {
            Ok(out) => tracing::info!(id = dl_id, path = %out.display(), "adaptive media muxed"),
            Err(_) if canceled => tracing::info!(id = dl_id, "adaptive media download canceled"),
            Err(err) => tracing::warn!(
                id = dl_id,
                error = %redact_urls_in_text(&err.to_string()),
                "adaptive media download failed"
            ),
        }
        eng.finish_adaptive_job(dl_id, result, canceled).await;
        return;
    }
}

fn shutdown_to_control(mut shut_rx: watch::Receiver<bool>) -> watch::Receiver<ControlSignal> {
    let (tx, rx) = watch::channel(ControlSignal::Run);
    tokio::spawn(async move {
        while !*shut_rx.borrow() {
            if shut_rx.changed().await.is_err() {
                return;
            }
        }
        let _ = tx.send(ControlSignal::Shutdown);
    });
    rx
}

#[allow(clippy::too_many_arguments)]
async fn run_live_recording_job(
    dl_id: u64,
    eng: DownloadEngine,
    mgr: afflux_core::media::extractor::SidecarManager,
    scheduler: SlotScheduler,
    host_for_slot: String,
    out_dir: PathBuf,
    desired_name: String,
    rec_req: LiveRecordRequest,
    mut cancel_rx: watch::Receiver<ControlSignal>,
) {
    let _ = eng
        .transition_extracting_to_downloading(dl_id, &desired_name, false)
        .await;
    let _permit = tokio::select! {
        p = scheduler.acquire_for(Some(dl_id), &host_for_slot, 1, 0) => p,
        sig = wait_control_stop(&mut cancel_rx) => {
            eng.finish_adaptive_job(
                dl_id,
                Err(CoreError::Internal(if sig == ControlSignal::Cancel { "canceled".into() } else { "daemon stopped".into() })),
                sig == ControlSignal::Cancel,
            ).await;
            return;
        }
    };
    let staged_path = rec_req.output_path.clone();
    match record_live_stream_mkv(&mgr, &rec_req, cancel_rx).await {
        Ok(outcome) => {
            if outcome.stopped_by == Some(ControlSignal::Cancel) {
                let _ = std::fs::remove_file(&staged_path);
                eng.finish_adaptive_job(dl_id, Err(CoreError::Internal("canceled".into())), true)
                    .await;
                return;
            }
            match publish_no_replace(&out_dir, &outcome.output_path, &desired_name) {
                Ok(published) => {
                    if let Some(final_name) = published.file_name().and_then(|s| s.to_str()) {
                        let _ = eng
                            .db()
                            .update_filename_and_category(
                                dl_id,
                                final_name.to_string(),
                                "Video".into(),
                            )
                            .await;
                    }
                    eng.finish_adaptive_job(dl_id, Ok(published), false).await;
                }
                Err(err) => {
                    let _ = std::fs::remove_file(&outcome.output_path);
                    eng.finish_adaptive_job(dl_id, Err(err), false).await;
                }
            }
        }
        Err(err) => {
            let _ = std::fs::remove_file(&staged_path);
            eng.finish_adaptive_job(dl_id, Err(err), false).await;
        }
    }
}

async fn spawn_tracked_adaptive(
    id: u64,
    engine: &DownloadEngine,
    mgr: afflux_core::media::extractor::SidecarManager,
    scheduler: SlotScheduler,
    mut adaptive_req: AdaptiveDownloadRequest,
) -> Option<Envelope> {
    let display_name = adaptive_output_filename(&adaptive_req);
    let audio_only = adaptive_req.audio_only && adaptive_req.audio_url.is_none();
    let (dl_id, cancel_rx) = match engine
        .register_adaptive_job(
            &adaptive_req.source_url,
            &display_name,
            &adaptive_req.output_dir,
            audio_only,
        )
        .await
    {
        Ok(pair) => pair,
        Err(err) => return Some(map_core_err(id, err)),
    };
    adaptive_req.stage_dir = Some(adaptive_staging_dir(&adaptive_req.output_dir, dl_id));
    if let Err(err) = save_adaptive_resume_blob(engine, dl_id, &adaptive_req).await {
        tracing::warn!(id = dl_id, error = %err, "failed to persist adaptive resume blob");
    }

    let rec_envelope = match engine.get(dl_id).await {
        Ok(Some(rec)) => Some(Envelope::response_ok(
            id,
            ResponsePayload::Download(Box::new(map_record(rec))),
        )),
        _ => Some(Envelope::response_err(
            id,
            ErrorCode::Internal,
            "adaptive download created but could not be loaded",
        )),
    };

    let eng = engine.clone();
    tokio::spawn(async move {
        spawn_adaptive_worker(dl_id, eng, mgr, scheduler, adaptive_req, cancel_rx).await;
    });

    rec_envelope
}

/// Guards archive extractions per `download_id` so concurrent requests cannot collide.
struct ExtractionGuard(u64);

fn active_extractions() -> &'static Mutex<std::collections::HashSet<u64>> {
    static SET: std::sync::OnceLock<Mutex<std::collections::HashSet<u64>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn try_acquire_extraction(download_id: u64) -> Option<ExtractionGuard> {
    let mut set = active_extractions().lock().ok()?;
    set.insert(download_id)
        .then_some(ExtractionGuard(download_id))
}

impl Drop for ExtractionGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = active_extractions().lock() {
            set.remove(&self.0);
        }
    }
}

fn map_package(p: PackageRecord) -> PackageInfo {
    PackageInfo {
        id: p.id,
        name: p.name,
        output_dir: p.output_dir,
        category: p.category,
        queue_id: p.queue_id,
        auto_extract: p.auto_extract,
        archive_extracted: p.archive_extracted,
    }
}

fn map_grabber_item(it: LinkGrabberItemRecord) -> LinkGrabberItemInfo {
    LinkGrabberItemInfo {
        id: it.id,
        host: it.host,
        filename: it.filename,
        package_name: it.package_name,
        availability: match it.availability {
            LinkAvailability::Unknown => LinkAvailabilitySpec::Unknown,
            LinkAvailability::Checking => LinkAvailabilitySpec::Checking,
            LinkAvailability::Online => LinkAvailabilitySpec::Online,
            LinkAvailability::Offline => LinkAvailabilitySpec::Offline,
        },
        total_bytes: it.total_bytes,
        mime_type: it.mime_type,
        is_duplicate: it.is_duplicate,
        duplicate_download_id: it.duplicate_download_id,
        auto_extract: it.auto_extract,
        target_category: it.target_category,
        target_dir: it.target_dir,
        target_queue_id: it.target_queue_id,
        target_priority: it.target_priority,
        selected: it.selected,
        error_message: it.error_message,
    }
}

fn map_rule(r: PackagizerRuleRecord) -> PackagizerRuleInfo {
    PackagizerRuleInfo {
        id: r.id,
        name: r.name,
        enabled: r.enabled,
        priority: r.priority,
        host_pattern: r.host_pattern,
        glob_pattern: r.glob_pattern,
        extension: r.extension,
        mime_prefix: r.mime_prefix,
        min_size_bytes: r.min_size_bytes,
        target_category: r.target_category,
        target_dir: r.target_dir,
        target_queue_id: r.target_queue_id,
        target_priority: r.target_priority,
        auto_extract: r.auto_extract,
        package_template: r.package_template,
    }
}

fn map_record(rec: DownloadRecord) -> DownloadInfo {
    DownloadInfo {
        id: rec.id,
        host: rec.host,
        filename: rec.filename,
        state: map_state(rec.state),
        total_bytes: rec.total_bytes,
        downloaded_bytes: rec.downloaded_bytes,
        speed_bps: 0,
        supports_range: rec.supports_range,
        connections: rec.connections,
        etag: rec.etag,
        last_modified: rec.last_modified,
        error_code: rec.error_code.map(map_err_code),
        error: rec.error_message,
        segments: rec
            .segments
            .into_iter()
            .map(|s| SegmentInfo {
                index: s.index,
                start: s.start,
                end: s.end,
                downloaded: s.downloaded,
                completed: s.completed,
            })
            .collect(),
        category: rec.category,
        queue_id: rec.queue_id,
        post_action: rec.post_action.map(map_post_action_to_ipc),
        priority: rec.priority,
        output_dir: rec.output_dir,
        final_path: rec.final_path,
        source_kind: rec.source_kind,
        speed_limit_bps: rec.speed_limit_bps,
        has_auth_data: rec.has_auth_data,
        package_id: rec.package_id,
        created_at_ms: rec.created_at_ms,
        updated_at_ms: rec.updated_at_ms,
    }
}

fn map_post_action_to_core(spec: PostActionSpec) -> PostAction {
    match spec {
        PostActionSpec::None => PostAction::None,
        PostActionSpec::OpenFile => PostAction::OpenFile,
        PostActionSpec::OpenFolder => PostAction::OpenFolder,
        PostActionSpec::Notify => PostAction::Notify,
        PostActionSpec::Sleep => PostAction::Sleep,
        PostActionSpec::Shutdown => PostAction::Shutdown,
        PostActionSpec::Command { program, args } => PostAction::Command { program, args },
    }
}

fn map_post_action_to_ipc(action: PostAction) -> PostActionSpec {
    match action {
        PostAction::None => PostActionSpec::None,
        PostAction::OpenFile => PostActionSpec::OpenFile,
        PostAction::OpenFolder => PostActionSpec::OpenFolder,
        PostAction::Notify => PostActionSpec::Notify,
        PostAction::Sleep => PostActionSpec::Sleep,
        PostAction::Shutdown => PostActionSpec::Shutdown,
        PostAction::Command { program, args } => PostActionSpec::Command { program, args },
    }
}

fn map_sched_start_to_core(s: ScheduleStartActionSpec) -> ScheduleStartAction {
    match s {
        ScheduleStartActionSpec::Resume => ScheduleStartAction::Resume,
        ScheduleStartActionSpec::SpeedLimit => ScheduleStartAction::SpeedLimit,
    }
}

fn map_sched_start_to_ipc(s: ScheduleStartAction) -> ScheduleStartActionSpec {
    match s {
        ScheduleStartAction::Resume => ScheduleStartActionSpec::Resume,
        ScheduleStartAction::SpeedLimit => ScheduleStartActionSpec::SpeedLimit,
    }
}

fn map_sched_end_to_core(s: ScheduleEndActionSpec) -> ScheduleEndAction {
    match s {
        ScheduleEndActionSpec::Pause => ScheduleEndAction::Pause,
        ScheduleEndActionSpec::None => ScheduleEndAction::None,
    }
}

fn map_sched_end_to_ipc(s: ScheduleEndAction) -> ScheduleEndActionSpec {
    match s {
        ScheduleEndAction::Pause => ScheduleEndActionSpec::Pause,
        ScheduleEndAction::None => ScheduleEndActionSpec::None,
    }
}

fn map_queue(q: QueueRecord) -> QueueInfo {
    QueueInfo {
        id: q.id,
        name: q.name,
        max_concurrent: q.max_concurrent,
        speed_limit_bps: q.speed_limit_bps,
        enabled: q.enabled,
        post_action: q.post_action.map(map_post_action_to_ipc),
    }
}

fn map_schedule(s: ScheduleRecord) -> ScheduleInfo {
    ScheduleInfo {
        id: s.id,
        queue_id: s.queue_id,
        name: s.name,
        enabled: s.enabled,
        start_minute: s.start_minute,
        end_minute: s.end_minute,
        days_mask: s.days_mask,
        speed_limit_bps: s.speed_limit_bps,
        action_on_start: map_sched_start_to_ipc(s.action_on_start),
        action_on_end: map_sched_end_to_ipc(s.action_on_end),
    }
}

fn map_category(c: CategoryRecord) -> CategoryInfo {
    CategoryInfo {
        name: c.name,
        output_dir: c.output_dir,
        extensions: c.extensions,
        queue_id: c.queue_id,
    }
}

async fn map_event(ev: &EngineEvent, engine: &DownloadEngine) -> Option<DownloadEvent> {
    match ev {
        EngineEvent::Added { id, .. } => {
            let rec = engine.get(*id).await.ok()??;
            Some(DownloadEvent::Added {
                download: Box::new(map_record(rec)),
            })
        }
        EngineEvent::Progress {
            id,
            state,
            downloaded_bytes,
            total_bytes,
            speed_bps,
        } => Some(DownloadEvent::Progress {
            id: *id,
            state: map_state(*state),
            downloaded_bytes: *downloaded_bytes,
            total_bytes: *total_bytes,
            speed_bps: *speed_bps,
        }),
        EngineEvent::StateChanged {
            id,
            state,
            error_code,
            error,
        } => Some(DownloadEvent::StateChanged {
            id: *id,
            state: map_state(*state),
            error_code: error_code.map(map_err_code),
            error: error.clone(),
        }),
        EngineEvent::Warning { id, message } => Some(DownloadEvent::Warning {
            id: *id,
            message: message.clone(),
        }),
        EngineEvent::Completed {
            id, total_bytes, ..
        } => Some(DownloadEvent::Completed {
            id: *id,
            total_bytes: *total_bytes,
        }),
        EngineEvent::Removed { id } => Some(DownloadEvent::Removed { id: *id }),
    }
}
