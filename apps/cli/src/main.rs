use afflux_ipc::{
    AddDownloadRequest, AddMediaDownloadRequest, CategoryInfo, ChecksumSpec, ClientKind, Command,
    DEFAULT_MAX_FRAME_SIZE, DownloadState, EnqueueMediaRequest, Envelope, HandshakeRequest,
    IpcStream, ListDownloadsRequest, MediaInfoView, PROTOCOL_VERSION, PostActionSpec,
    RefreshDownloadUrlRequest, ResponsePayload, ScheduleEndActionSpec, ScheduleStartActionSpec,
    UpsertQueueRequest, UpsertScheduleRequest, default_endpoint, read_json, write_json,
};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::path::PathBuf;

const NMH_HOST_NAME: &str = "io.afflux.nmh";

#[derive(Debug, Parser)]
#[command(
    name = "afflux-cli",
    version,
    about = "Command-line IPC client for affluxd"
)]
struct Cli {
    /// Override the IPC endpoint (named pipe on Windows, Unix socket on Linux).
    #[arg(long, global = true)]
    endpoint: Option<String>,

    /// Emit raw JSON responses.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Check daemon connectivity.
    Ping,
    /// Add a new HTTP/HTTPS download.
    Add {
        url: String,
        #[arg(long)]
        output_dir: Option<PathBuf>,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        connections: Option<u8>,
        /// Optional expected checksum: sha256:<hex> or md5:<hex>.
        #[arg(long)]
        checksum: Option<String>,
        /// Optional per-download speed limit in bytes/sec (0 = unlimited).
        #[arg(long, default_value_t = 0)]
        speed_limit: u64,
        /// Optional category override (e.g. Video, Audio, Compressed).
        #[arg(long)]
        category: Option<String>,
        /// Target queue ID (defaults to Main Queue = 1).
        #[arg(long)]
        queue: Option<u64>,
        /// Post-download action: none, open_file, open_folder, notify, sleep, or shutdown.
        #[arg(long)]
        post_action: Option<String>,
        /// Queue priority (higher starts sooner).
        #[arg(long, default_value_t = 0)]
        priority: i32,
        #[arg(long)]
        cookie: Option<String>,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        user_agent: Option<String>,
    },
    /// List downloads (paginated, filterable by state/category/queue/search).
    List {
        #[arg(long)]
        cursor: Option<u64>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        queue: Option<u64>,
        #[arg(long)]
        search: Option<String>,
    },
    /// Show status for a single download ID.
    Status { id: u64 },
    /// Pause a download.
    Pause { id: u64 },
    /// Resume a download.
    Resume { id: u64 },
    /// Cancel a download and remove its `.part` file.
    Cancel { id: u64 },
    /// Remove a non-active download record from history (optionally deleting the file).
    Remove {
        id: u64,
        #[arg(long)]
        delete_file: bool,
    },
    /// Enqueue a media page or adaptive manifest URL (same path as browser handoff).
    EnqueueMedia {
        url: String,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        user_agent: Option<String>,
    },
    /// Download and mux an adaptive HLS/DASH stream or video+audio track pair.
    AddMedia {
        video_url: String,
        #[arg(long)]
        source_url: Option<String>,
        #[arg(long)]
        audio_url: Option<String>,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        audio_only: bool,
    },
    /// Show daemon status (version, IPC version, keyring state).
    DaemonStatus,
    /// Show current daemon settings.
    Settings,
    /// Replace the URL/credentials of an expired paused or failed download.
    RefreshLink {
        id: u64,
        url: String,
        #[arg(long)]
        cookie: Option<String>,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        user_agent: Option<String>,
    },
    /// Pause all active downloads.
    PauseAll,
    /// Resume all paused downloads.
    ResumeAll,
    /// Manage named download queues.
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },
    /// Manage time-window download schedules.
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Manage download categories and destination folders.
    Category {
        #[command(subcommand)]
        action: CategoryAction,
    },
    /// Store or delete a credentialed proxy URL in the OS keyring (never plaintext).
    ProxySecret {
        /// Proxy URL with optional credentials, or omit with --clear to remove.
        url: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Inspect non-sensitive proxy configuration status.
    ProxyStatus,
    /// Cancel any active 30s sleep/shutdown post-download countdown.
    CancelPower,
    /// Add one or more URLs into LinkGrabber with Packagizer-lite evaluation.
    Grab { urls: Vec<String> },
    /// List LinkGrabber items.
    GrabList,
    /// Probe LinkGrabber items for availability (online/offline/size).
    GrabProbe {
        #[arg(long)]
        ids: Vec<u64>,
    },
    /// Start selected (or specified) LinkGrabber items as tracked downloads/packages.
    GrabStart {
        #[arg(long)]
        ids: Vec<u64>,
    },
    /// Clear LinkGrabber items.
    GrabClear,
    /// List download packages.
    Packages,
    /// Safely extract a completed archive download (ZIP, TAR, GZ, XZ, 7z; optional external RAR).
    ExtractArchive {
        download_id: u64,
        #[arg(long)]
        delete_after: bool,
        /// Optional explicit absolute path to user-installed 7z/unrar binary.
        #[arg(long)]
        external_tool: Option<PathBuf>,
    },
    /// Manage Packagizer-lite rules.
    Rules {
        #[command(subcommand)]
        action: RuleAction,
    },
    /// Manage encrypted archive passwords in OS keyring.
    ArchivePasswords {
        #[command(subcommand)]
        action: ArchivePasswordAction,
    },
    /// Gracefully shut down affluxd.
    Shutdown,
    /// Inspect or install SHA-256-verified media sidecars (yt-dlp + yt-dlp-ejs + QuickJS + ffmpeg).
    Sidecars {
        #[command(subcommand)]
        action: SidecarAction,
    },
    /// Extract media metadata (formats, tracks, subtitles) via provisioned yt-dlp sidecar.
    Extract { url: String },
    /// Extract flat playlist entries via provisioned yt-dlp sidecar.
    Playlist { url: String },
    /// Check GitHub Releases for a newer Afflux version (opt-outable, no telemetry).
    CheckUpdate {
        #[arg(long)]
        force: bool,
    },
    /// Generate/register Native Messaging host manifests for Chrome, Edge, and Firefox.
    RegisterNmh {
        #[arg(long)]
        nmh_bin: Option<PathBuf>,
        #[arg(long)]
        chrome_id: Option<String>,
        #[arg(long)]
        edge_id: Option<String>,
        #[arg(long)]
        firefox_id: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum RuleAction {
    List,
    Delete { id: u64 },
}

#[derive(Debug, Subcommand)]
enum ArchivePasswordAction {
    Status,
    /// Read archive passwords line-by-line from stdin (never passed via argv/command history).
    Set,
    Clear,
}

#[derive(Debug, Subcommand)]
enum QueueAction {
    List,
    Upsert {
        #[arg(long)]
        id: Option<u64>,
        name: Option<String>,
        #[arg(long)]
        max_concurrent: Option<u32>,
        #[arg(long)]
        speed_limit: Option<u64>,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: Option<bool>,
        #[arg(long)]
        post_action: Option<String>,
    },
    Delete {
        id: u64,
    },
    Move {
        download_id: u64,
        queue_id: u64,
    },
    Pause {
        queue_id: u64,
    },
    Resume {
        queue_id: u64,
    },
}

#[derive(Debug, Subcommand)]
enum ScheduleAction {
    List,
    Upsert {
        #[arg(long)]
        id: Option<u64>,
        #[arg(long)]
        queue_id: Option<u64>,
        name: String,
        /// Start time as HH:MM (24-hour local time).
        #[arg(long)]
        start: String,
        /// End time as HH:MM (24-hour local time).
        #[arg(long)]
        end: String,
        /// Bitmask Mon=1..Sun=64 (default 127 = every day).
        #[arg(long, default_value_t = 127)]
        days_mask: u8,
        #[arg(long, default_value_t = 0)]
        speed_limit: u64,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        enabled: bool,
    },
    Delete {
        id: u64,
    },
}

#[derive(Debug, Subcommand)]
enum CategoryAction {
    List,
    Upsert {
        name: String,
        #[arg(long)]
        output_dir: Option<PathBuf>,
        #[arg(long, default_value = "")]
        extensions: String,
        #[arg(long)]
        queue_id: Option<u64>,
    },
    Delete {
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum SidecarAction {
    Status,
    Install,
    Remove,
}

fn parse_checksum(raw: &str) -> Result<ChecksumSpec, String> {
    let (algo, hex) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| "expected checksum format sha256:<hex> or md5:<hex>".to_string())?;
    let hex = hex.trim().to_ascii_lowercase();
    match algo.trim().to_ascii_lowercase().as_str() {
        "sha256" if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(ChecksumSpec::Sha256(hex))
        }
        "md5" if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(ChecksumSpec::Md5(hex))
        }
        _ => Err(format!(
            "invalid checksum '{raw}' (expected sha256:<64 hex> or md5:<32 hex>)"
        )),
    }
}

fn absolutize_path(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p)
    }
}

fn parse_state(s: &str) -> Result<DownloadState, String> {
    match s.to_ascii_lowercase().as_str() {
        "queued" => Ok(DownloadState::Queued),
        "probing" => Ok(DownloadState::Probing),
        "downloading" => Ok(DownloadState::Downloading),
        "paused" => Ok(DownloadState::Paused),
        "completed" => Ok(DownloadState::Completed),
        "failed" => Ok(DownloadState::Failed),
        "canceled" => Ok(DownloadState::Canceled),
        "remote_changed" => Ok(DownloadState::RemoteChanged),
        _ => Err(format!("unknown download state: {s}")),
    }
}

async fn send_command(endpoint: &str, command: Command) -> Result<ResponsePayload, String> {
    let mut stream = IpcStream::connect(endpoint)
        .await
        .map_err(|e| format!("failed to connect to affluxd at {endpoint}: {e}"))?;

    let hs = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 1,
        command: Command::Handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            client: ClientKind::Cli,
            client_version: env!("CARGO_PKG_VERSION").into(),
        }),
    };
    write_json(&mut stream, &hs, DEFAULT_MAX_FRAME_SIZE)
        .await
        .map_err(|e| format!("handshake write failed: {e}"))?;
    match read_json::<_, Envelope>(&mut stream, DEFAULT_MAX_FRAME_SIZE)
        .await
        .map_err(|e| format!("handshake read failed: {e}"))?
    {
        Some(Envelope::Response {
            payload: ResponsePayload::Handshake(_),
            ..
        }) => {}
        Some(Envelope::Response {
            payload: ResponsePayload::Error(err),
            ..
        }) => {
            return Err(format!(
                "handshake rejected ({:?}): {}",
                err.code, err.message
            ));
        }
        _ => return Err("unexpected handshake response".into()),
    }

    let req = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 2,
        command,
    };
    write_json(&mut stream, &req, DEFAULT_MAX_FRAME_SIZE)
        .await
        .map_err(|e| format!("request write failed: {e}"))?;
    match read_json::<_, Envelope>(&mut stream, DEFAULT_MAX_FRAME_SIZE)
        .await
        .map_err(|e| format!("response read failed: {e}"))?
    {
        Some(Envelope::Response { payload, .. }) => Ok(payload),
        _ => Err("daemon closed connection without responding".into()),
    }
}

fn default_nmh_bin() -> PathBuf {
    let name = if cfg!(windows) {
        "afflux-nmh.exe"
    } else {
        "afflux-nmh"
    };
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

fn register_nmh(
    nmh_bin: PathBuf,
    chrome_id: Option<String>,
    edge_id: Option<String>,
    firefox_id: Option<String>,
    dry_run: bool,
) -> Result<(), String> {
    let mut chromium_origins = Vec::new();
    if let Some(id) = chrome_id {
        chromium_origins.push(format!("chrome-extension://{id}/"));
    }
    if let Some(id) = edge_id {
        chromium_origins.push(format!("chrome-extension://{id}/"));
    }

    if !chromium_origins.is_empty() {
        let manifest = serde_json::json!({
            "name": NMH_HOST_NAME,
            "description": "Afflux Download Manager Native Messaging Host",
            "path": nmh_bin.to_string_lossy(),
            "type": "stdio",
            "allowed_origins": chromium_origins,
        });
        let pretty = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        if dry_run {
            println!("=== Chromium NMH manifest ===\n{pretty}");
        } else {
            write_nmh_manifest_targets("chromium", &pretty)?;
        }
    }

    let has_firefox = firefox_id.is_some();
    if let Some(gecko_id) = firefox_id {
        let manifest = serde_json::json!({
            "name": NMH_HOST_NAME,
            "description": "Afflux Download Manager Native Messaging Host",
            "path": nmh_bin.to_string_lossy(),
            "type": "stdio",
            "allowed_extensions": [gecko_id],
        });
        let pretty = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        if dry_run {
            println!("=== Firefox NMH manifest ===\n{pretty}");
        } else {
            write_nmh_manifest_targets("firefox", &pretty)?;
        }
    }

    if chromium_origins.is_empty() && !has_firefox && !dry_run {
        println!(
            "Tip: pass --chrome-id / --edge-id / --firefox-id to generate browser-specific manifests."
        );
    }
    Ok(())
}

fn write_nmh_manifest_targets(browser: &str, json: &str) -> Result<(), String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "could not determine home directory".to_string())?;

    #[cfg(unix)]
    let targets = match browser {
        "firefox" => vec![home.join(".mozilla/native-messaging-hosts")],
        _ => vec![
            home.join(".config/google-chrome/NativeMessagingHosts"),
            home.join(".config/chromium/NativeMessagingHosts"),
            home.join(".config/microsoft-edge/NativeMessagingHosts"),
        ],
    };
    #[cfg(windows)]
    let targets = vec![home.join("AppData/Local/Afflux/nmh").join(browser)];

    for dir in targets {
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let path = dir.join(format!("{NMH_HOST_NAME}.json"));
        std::fs::write(&path, json).map_err(|e| format!("write {}: {e}", path.display()))?;
        println!("Wrote NMH manifest: {}", path.display());
        #[cfg(windows)]
        register_windows_registry_keys(browser, &path)?;
    }
    Ok(())
}

#[cfg(windows)]
fn register_windows_registry_keys(
    browser: &str,
    manifest_path: &std::path::Path,
) -> Result<(), String> {
    let abs = std::fs::canonicalize(manifest_path).unwrap_or_else(|_| manifest_path.to_path_buf());
    let abs_str = abs.to_string_lossy();
    let keys: &[&str] = match browser {
        "firefox" => &[r"HKCU\Software\Mozilla\NativeMessagingHosts"],
        _ => &[
            r"HKCU\Software\Google\Chrome\NativeMessagingHosts",
            r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts",
        ],
    };
    for root in keys {
        let full_key = format!(r"{root}\{NMH_HOST_NAME}");
        let mut cmd = std::process::Command::new("reg");
        cmd.args([
            "add", &full_key, "/ve", "/t", "REG_SZ", "/d", &abs_str, "/f",
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let status = cmd
            .status()
            .map_err(|e| format!("failed to run reg.exe for {full_key}: {e}"))?;
        if !status.success() {
            return Err(format!("reg add failed for {full_key} (status {status})"));
        }
        println!("Registered HKCU key: {full_key}");
    }
    Ok(())
}

fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key"
    ) || lower.contains("token")
        || lower.contains("auth")
        || lower.contains("secret")
        || lower.contains("cookie")
        || lower.contains("signature")
        || lower.contains("session")
        || lower.contains("api-key")
}

fn redact_media_info(mut info: MediaInfoView) -> MediaInfoView {
    for track in info
        .video_tracks
        .iter_mut()
        .chain(info.audio_tracks.iter_mut())
    {
        for (name, value) in track.headers.iter_mut() {
            if is_sensitive_header_name(name) {
                *value = "[REDACTED]".into();
            }
        }
    }
    info
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    let endpoint = cli.endpoint.unwrap_or_else(default_endpoint);

    let command = match cli.cmd {
        Cmd::Ping => Command::Ping,
        Cmd::Add {
            url,
            output_dir,
            filename,
            connections,
            checksum,
            speed_limit,
            category,
            queue,
            post_action,
            priority,
            cookie,
            referer,
            user_agent,
        } => {
            let expected_checksum = match checksum {
                Some(raw) => match parse_checksum(&raw) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            let post_action = match post_action {
                Some(raw) => match parse_post_action(&raw) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            Command::AddDownload(AddDownloadRequest {
                url,
                // Resolve against the CLI's working directory, not the daemon's:
                // the daemon would otherwise interpret "." relative to its own cwd.
                output_dir: output_dir.map(|p| absolutize_path(p).to_string_lossy().into_owned()),
                filename,
                connections,
                overwrite_mode: None,
                post_action,
                expected_checksum,
                speed_limit_bps: speed_limit,
                category,
                queue_id: queue,
                priority,
                headers: BTreeMap::new(),
                cookies: cookie,
                referer,
                user_agent,
            })
        }
        Cmd::List {
            cursor,
            limit,
            state,
            category,
            queue,
            search,
        } => {
            let filter = match state {
                Some(s) => match parse_state(&s) {
                    Ok(st) => Some(st),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            Command::ListDownloads(ListDownloadsRequest {
                cursor,
                limit: Some(limit),
                filter,
                category,
                queue_id: queue,
                search,
            })
        }
        Cmd::Status { id } => Command::GetDownload { id },
        Cmd::Pause { id } => Command::PauseDownload { id },
        Cmd::Resume { id } => Command::ResumeDownload { id },
        Cmd::Cancel { id } => Command::CancelDownload { id },
        Cmd::Remove { id, delete_file } => Command::RemoveDownload { id, delete_file },
        Cmd::EnqueueMedia {
            url,
            referer,
            user_agent,
        } => Command::EnqueueMedia(EnqueueMediaRequest {
            url,
            cookies: None,
            referer,
            user_agent,
        }),
        Cmd::AddMedia {
            video_url,
            source_url,
            audio_url,
            filename,
            audio_only,
        } => Command::AddMediaDownload(AddMediaDownloadRequest {
            source_url: source_url.unwrap_or_else(|| video_url.clone()),
            video_url,
            audio_url,
            filename,
            audio_only,
            headers: BTreeMap::new(),
            audio_headers: BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
            save_as_mkv: false,
            subtitles: Vec::new(),
            thumbnail_url: None,
        }),
        Cmd::DaemonStatus => Command::GetDaemonStatus,
        Cmd::Settings => Command::GetSettings,
        Cmd::RefreshLink {
            id,
            url,
            cookie,
            referer,
            user_agent,
        } => Command::RefreshDownloadUrl(RefreshDownloadUrlRequest {
            id,
            url,
            headers: BTreeMap::new(),
            cookies: cookie,
            referer,
            user_agent,
        }),
        Cmd::PauseAll => Command::PauseAll,
        Cmd::ResumeAll => Command::ResumeAll,
        Cmd::Queue { action } => match action {
            QueueAction::List => Command::ListQueues,
            QueueAction::Upsert {
                id,
                name,
                max_concurrent,
                speed_limit,
                enabled,
                post_action,
            } => {
                let parsed_post = match post_action {
                    Some(raw) => match parse_post_action(&raw) {
                        Ok(p) => Some(p),
                        Err(e) => {
                            eprintln!("{e}");
                            std::process::exit(2);
                        }
                    },
                    None => None,
                };
                if let Some(target_id) = id {
                    let existing = match send_command(&endpoint, Command::ListQueues).await {
                        Ok(ResponsePayload::QueueList(list)) => {
                            list.into_iter().find(|q| q.id == target_id)
                        }
                        Ok(ResponsePayload::Error(err)) => {
                            eprintln!("error ({:?}): {}", err.code, err.message);
                            std::process::exit(1);
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            std::process::exit(1);
                        }
                        _ => None,
                    };
                    let Some(base) = existing else {
                        eprintln!("queue {target_id} not found");
                        std::process::exit(1);
                    };
                    Command::UpsertQueue(UpsertQueueRequest {
                        id: Some(target_id),
                        name: name.unwrap_or(base.name),
                        max_concurrent: max_concurrent.unwrap_or(base.max_concurrent),
                        speed_limit_bps: speed_limit.unwrap_or(base.speed_limit_bps),
                        enabled: enabled.unwrap_or(base.enabled),
                        post_action: parsed_post.or(base.post_action),
                    })
                } else {
                    let Some(q_name) = name else {
                        eprintln!("queue name is required when creating a new queue");
                        std::process::exit(2);
                    };
                    Command::UpsertQueue(UpsertQueueRequest {
                        id: None,
                        name: q_name,
                        max_concurrent: max_concurrent.unwrap_or(3),
                        speed_limit_bps: speed_limit.unwrap_or(0),
                        enabled: enabled.unwrap_or(true),
                        post_action: parsed_post,
                    })
                }
            }
            QueueAction::Delete { id } => Command::DeleteQueue { id },
            QueueAction::Move {
                download_id,
                queue_id,
            } => Command::MoveToQueue {
                id: download_id,
                queue_id,
            },
            QueueAction::Pause { queue_id } => Command::PauseQueue { queue_id },
            QueueAction::Resume { queue_id } => Command::ResumeQueue { queue_id },
        },
        Cmd::Schedule { action } => match action {
            ScheduleAction::List => Command::ListSchedules,
            ScheduleAction::Upsert {
                id,
                queue_id,
                name,
                start,
                end,
                days_mask,
                speed_limit,
                enabled,
            } => {
                let start_minute = match parse_hhmm(&start) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                };
                let end_minute = match parse_hhmm(&end) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                };
                Command::UpsertSchedule(UpsertScheduleRequest {
                    id,
                    queue_id,
                    name,
                    enabled,
                    start_minute,
                    end_minute,
                    days_mask,
                    speed_limit_bps: speed_limit,
                    action_on_start: ScheduleStartActionSpec::Resume,
                    action_on_end: ScheduleEndActionSpec::Pause,
                })
            }
            ScheduleAction::Delete { id } => Command::DeleteSchedule { id },
        },
        Cmd::Category { action } => match action {
            CategoryAction::List => Command::ListCategories,
            CategoryAction::Upsert {
                name,
                output_dir,
                extensions,
                queue_id,
            } => Command::UpsertCategory(CategoryInfo {
                name,
                output_dir: output_dir.map(|p| absolutize_path(p).to_string_lossy().into_owned()),
                extensions,
                queue_id,
            }),
            CategoryAction::Delete { name } => Command::DeleteCategory { name },
        },
        Cmd::ProxySecret { url, clear } => {
            if clear {
                Command::SetProxySecret { proxy_url: None }
            } else if let Some(u) = url {
                Command::SetProxySecret { proxy_url: Some(u) }
            } else {
                eprintln!("provide a proxy URL or pass --clear");
                std::process::exit(2);
            }
        }
        Cmd::ProxyStatus => Command::GetProxyStatus,
        Cmd::CancelPower => Command::CancelPowerAction,
        Cmd::Grab { urls } => Command::GrabLinks { urls },
        Cmd::GrabList => Command::ListLinkGrabber,
        Cmd::GrabProbe { ids } => Command::ProbeLinkGrabber { ids },
        Cmd::GrabStart { ids } => Command::StartLinkGrabber { ids },
        Cmd::GrabClear => Command::ClearLinkGrabber,
        Cmd::Packages => Command::ListPackages,
        Cmd::ExtractArchive {
            download_id,
            delete_after,
            external_tool,
        } => Command::ExtractArchive {
            download_id,
            delete_after,
            external_tool_path: external_tool.map(|p| p.to_string_lossy().into_owned()),
        },
        Cmd::Rules { action } => match action {
            RuleAction::List => Command::ListPackagizerRules,
            RuleAction::Delete { id } => Command::DeletePackagizerRule { id },
        },
        Cmd::ArchivePasswords { action } => match action {
            ArchivePasswordAction::Status => Command::GetArchivePasswordStatus,
            ArchivePasswordAction::Set => {
                use std::io::BufRead;
                let stdin = std::io::stdin();
                let passwords: Vec<String> = stdin
                    .lock()
                    .lines()
                    .map_while(Result::ok)
                    .map(|l| l.trim_end_matches(['\r', '\n']).to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                if passwords.is_empty() {
                    eprintln!("no passwords provided on stdin (pipe one password per line)");
                    std::process::exit(2);
                }
                Command::SetArchivePasswords { passwords }
            }
            ArchivePasswordAction::Clear => Command::ClearArchivePasswords,
        },
        Cmd::Shutdown => Command::Shutdown,
        Cmd::Sidecars { action } => match action {
            SidecarAction::Status => Command::GetSidecarStatus,
            SidecarAction::Install => Command::InstallSidecars,
            SidecarAction::Remove => Command::RemoveSidecars,
        },
        Cmd::Extract { url } => Command::ExtractMedia { url },
        Cmd::Playlist { url } => Command::ExtractPlaylist { url },
        Cmd::CheckUpdate { force } => Command::CheckForUpdates { force },
        Cmd::RegisterNmh {
            nmh_bin,
            chrome_id,
            edge_id,
            firefox_id,
            dry_run,
        } => {
            let bin = nmh_bin.unwrap_or_else(default_nmh_bin);
            if let Err(err) = register_nmh(bin, chrome_id, edge_id, firefox_id, dry_run) {
                eprintln!("{err}");
                std::process::exit(1);
            }
            return;
        }
    };

    let payload = match send_command(&endpoint, command).await {
        Ok(ResponsePayload::MediaInfo(info)) => ResponsePayload::MediaInfo(redact_media_info(info)),
        Ok(p) => p,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        if matches!(payload, ResponsePayload::Error(_)) {
            std::process::exit(1);
        }
        return;
    }

    match payload {
        ResponsePayload::Pong => println!("pong"),
        ResponsePayload::Ok => println!("ok"),
        ResponsePayload::Handshake(hs) => {
            println!(
                "connected (affluxd {}, ipc=v{})",
                hs.daemon_version, hs.protocol_version
            )
        }
        ResponsePayload::Download(info) => {
            let total = info
                .total_bytes
                .map(|t| format!("{t} B"))
                .unwrap_or_else(|| "unknown".into());
            println!(
                "#{} [{:?}] {} ({}) — {}/{}",
                info.id, info.state, info.filename, info.host, info.downloaded_bytes, total
            );
        }
        ResponsePayload::DownloadList {
            downloads,
            next_cursor,
        } => {
            if downloads.is_empty() {
                println!("(no downloads)");
            }
            for info in downloads {
                let total = info
                    .total_bytes
                    .map(|t| format!("{t}"))
                    .unwrap_or_else(|| "?".into());
                println!(
                    "#{} [{:?}] {} ({}) {}/{}",
                    info.id, info.state, info.filename, info.host, info.downloaded_bytes, total
                );
            }
            if let Some(next) = next_cursor {
                println!("next_cursor={next}");
            }
        }
        ResponsePayload::DaemonStatus(st) => {
            println!(
                "affluxd {} (ipc=v{}, session_only_auth={}, key_corrupt={})",
                st.daemon_version, st.protocol_version, st.session_only_auth, st.key_corrupt
            );
            if let Some(notice) = st.session_only_notice {
                println!("notice: {notice}");
            }
        }
        ResponsePayload::Settings(cfg) => {
            println!("{}", serde_json::to_string_pretty(&cfg).unwrap_or_default());
        }
        ResponsePayload::Queue(q) => {
            println!("{}", serde_json::to_string_pretty(&q).unwrap_or_default());
        }
        ResponsePayload::QueueList(list) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        }
        ResponsePayload::Schedule(s) => {
            println!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
        }
        ResponsePayload::ScheduleList(list) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        }
        ResponsePayload::Category(c) => {
            println!("{}", serde_json::to_string_pretty(&c).unwrap_or_default());
        }
        ResponsePayload::CategoryList(list) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        }
        ResponsePayload::ProxyStatus(st) => {
            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
        }
        ResponsePayload::SidecarStatus(st) => {
            println!(
                "sidecars ready={} (platform={}, pair={})",
                st.ready,
                st.platform.as_deref().unwrap_or("unsupported"),
                st.yt_dlp_pair_tag
            );
            for item in st.items {
                println!(
                    "  - {} {} installed={} verified={}",
                    item.kind, item.version, item.installed, item.verified
                );
            }
        }
        ResponsePayload::UpdateCheck(info) => {
            if info.skipped {
                println!("update check skipped (disabled in settings)");
            } else if info.update_available {
                println!(
                    "update available: {} -> {} ({})",
                    info.current_version, info.latest_version, info.release_url
                );
            } else {
                println!("up to date ({})", info.current_version);
            }
        }
        ResponsePayload::MediaInfo(info) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&info).unwrap_or_default()
            );
        }
        ResponsePayload::PlaylistInfo(pl) => {
            println!("{}", serde_json::to_string_pretty(&pl).unwrap_or_default());
        }
        ResponsePayload::Package(p) => {
            println!("{}", serde_json::to_string_pretty(&p).unwrap_or_default());
        }
        ResponsePayload::PackageList(list) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        }
        ResponsePayload::ArchiveExtracted(res) => {
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
        }
        ResponsePayload::LinkGrabberList(list) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        }
        ResponsePayload::PackagizerRule(r) => {
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        ResponsePayload::PackagizerRuleList(list) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&list).unwrap_or_default()
            );
        }
        ResponsePayload::ArchivePasswordStatus(st) => {
            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
        }
        ResponsePayload::Count(n) => {
            println!("{n}");
        }
        ResponsePayload::Error(err) => {
            eprintln!("error ({:?}): {}", err.code, err.message);
            std::process::exit(1);
        }
    }
}

fn parse_post_action(raw: &str) -> Result<PostActionSpec, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(PostActionSpec::None),
        "open_file" | "open-file" | "open" => Ok(PostActionSpec::OpenFile),
        "open_folder" | "open-folder" | "folder" => Ok(PostActionSpec::OpenFolder),
        "notify" => Ok(PostActionSpec::Notify),
        "sleep" => Ok(PostActionSpec::Sleep),
        "shutdown" => Ok(PostActionSpec::Shutdown),
        other => Err(format!(
            "unknown post-action '{other}' (expected none, open_file, open_folder, notify, sleep, shutdown)"
        )),
    }
}

fn parse_hhmm(raw: &str) -> Result<u16, String> {
    let (h_str, m_str) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| format!("invalid time '{raw}' (expected HH:MM)"))?;
    let h: u16 = h_str
        .parse()
        .map_err(|_| format!("invalid hour in '{raw}'"))?;
    let m: u16 = m_str
        .parse()
        .map_err(|_| format!("invalid minute in '{raw}'"))?;
    if h >= 24 || m >= 60 {
        return Err(format!("time '{raw}' out of range (00:00..23:59)"));
    }
    Ok(h * 60 + m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use afflux_ipc::MediaTrackView;

    #[test]
    fn redact_media_info_masks_sensitive_headers_only() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer secret".into());
        headers.insert("Cookie".into(), "sid=abc".into());
        headers.insert("X-Custom-Token".into(), "tok".into());
        headers.insert("User-Agent".into(), "Afflux/0.1".into());
        headers.insert("Referer".into(), "https://example.com/watch".into());

        let info = MediaInfoView {
            source_url: "https://example.com/watch".into(),
            title: Some("Sample".into()),
            uploader: None,
            duration_ms: Some(1000),
            is_live: false,
            thumbnail_url: None,
            video_tracks: vec![MediaTrackView {
                id: "v1".into(),
                kind: "muxed".into(),
                label: "720p".into(),
                codecs: None,
                width: Some(1280),
                height: Some(720),
                bandwidth_bps: None,
                url: "https://cdn.example.com/v.mp4".into(),
                headers,
            }],
            audio_tracks: Vec::new(),
            subtitle_languages: Vec::new(),
            subtitle_tracks: Vec::new(),
        };

        let redacted = redact_media_info(info);
        let h = &redacted.video_tracks[0].headers;
        assert_eq!(
            h.get("Authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(h.get("Cookie").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(
            h.get("X-Custom-Token").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(h.get("User-Agent").map(String::as_str), Some("Afflux/0.1"));
        assert_eq!(
            h.get("Referer").map(String::as_str),
            Some("https://example.com/watch")
        );
    }
}
