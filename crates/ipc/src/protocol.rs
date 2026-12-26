use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use url::Url;

/// Current wire protocol version. Bump on breaking envelope/command changes.
/// Bumped to 8 for LinkGrabber, Packages, Packagizer-lite, archive extraction, and keyring archive passwords.
pub const PROTOCOL_VERSION: u32 = 8;

/// Default page size for paginated `ListDownloads`.
pub const DEFAULT_LIST_LIMIT: u32 = 50;

/// Hard maximum page size for paginated `ListDownloads` so responses stay well below frame caps.
pub const MAX_LIST_LIMIT: u32 = 200;

/// Envelope carried in every IPC frame.
///
/// INVARIANT: Never apply `#[serde(flatten)]` to `Response::payload` — inner types
/// like `DownloadInfo` also contain an `id` field, which would emit duplicate JSON keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Envelope {
    Request {
        v: u32,
        id: u64,
        command: Command,
    },
    Response {
        v: u32,
        id: u64,
        payload: ResponsePayload,
    },
    Event {
        v: u32,
        event: DownloadEvent,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Cli,
    Desktop,
    Tray,
    Nmh,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeRequest {
    pub protocol_version: u32,
    pub client: ClientKind,
    #[serde(default)]
    pub client_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub protocol_version: u32,
    pub daemon_version: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverwriteMode {
    #[default]
    AutoRename,
    Overwrite,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "algo", content = "hex", rename_all = "snake_case")]
pub enum ChecksumSpec {
    Sha256(String),
    Md5(String),
}

/// Typed post-download action accepted from trusted Desktop/CLI clients only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PostActionSpec {
    #[default]
    None,
    OpenFile,
    OpenFolder,
    Notify,
    Sleep,
    Shutdown,
    Command {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStartActionSpec {
    #[default]
    Resume,
    SpeedLimit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleEndActionSpec {
    #[default]
    Pause,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueInfo {
    pub id: u64,
    pub name: String,
    pub max_concurrent: u32,
    pub speed_limit_bps: u64,
    pub enabled: bool,
    #[serde(default)]
    pub post_action: Option<PostActionSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertQueueRequest {
    #[serde(default)]
    pub id: Option<u64>,
    pub name: String,
    pub max_concurrent: u32,
    #[serde(default)]
    pub speed_limit_bps: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub post_action: Option<PostActionSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleInfo {
    pub id: u64,
    #[serde(default)]
    pub queue_id: Option<u64>,
    pub name: String,
    pub enabled: bool,
    pub start_minute: u16,
    pub end_minute: u16,
    pub days_mask: u8,
    pub speed_limit_bps: u64,
    pub action_on_start: ScheduleStartActionSpec,
    pub action_on_end: ScheduleEndActionSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertScheduleRequest {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub queue_id: Option<u64>,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub start_minute: u16,
    pub end_minute: u16,
    #[serde(default = "default_all_days")]
    pub days_mask: u8,
    #[serde(default)]
    pub speed_limit_bps: u64,
    #[serde(default)]
    pub action_on_start: ScheduleStartActionSpec,
    #[serde(default)]
    pub action_on_end: ScheduleEndActionSpec,
}

fn default_all_days() -> u8 {
    127
}

fn default_max_per_host() -> u32 {
    4
}

fn default_queue_id() -> u64 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryInfo {
    pub name: String,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub extensions: String,
    #[serde(default)]
    pub queue_id: Option<u64>,
}

/// Non-sensitive proxy status returned to trusted Desktop/CLI clients (never exposes password).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyStatusInfo {
    pub configured_in_keyring: bool,
    #[serde(default)]
    pub scheme: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    pub has_credentials: bool,
    pub restart_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddDownloadRequest {
    pub url: String,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub connections: Option<u8>,
    #[serde(default)]
    pub overwrite_mode: Option<OverwriteMode>,
    #[serde(default)]
    pub post_action: Option<PostActionSpec>,
    #[serde(default)]
    pub expected_checksum: Option<ChecksumSpec>,
    #[serde(default)]
    pub speed_limit_bps: u64,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub queue_id: Option<u64>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

/// Replaces the URL/credentials of an expired paused or failed download.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshDownloadUrlRequest {
    pub id: u64,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

/// Hands a media page URL (e.g. YouTube) or direct HLS/DASH manifest URL to `affluxd`.
/// Deliberately carries no output directory, overwrite mode, or post-download action.
/// Optional `cookies` are scoped strictly to the source URL's origin inside `affluxd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnqueueMediaRequest {
    pub url: String,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

/// Trusted desktop/CLI request to record a bounded live stream to crash-safe `.mkv`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordLiveStreamRequest {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    /// Maximum duration in seconds (defaults to 7200 = 2 hours).
    #[serde(default)]
    pub max_secs: Option<u64>,
    /// Maximum output size in bytes (defaults to 10 GiB).
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistEntryView {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub url: String,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistInfoView {
    pub source_url: String,
    #[serde(default)]
    pub title: Option<String>,
    pub items: Vec<PlaylistEntryView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSubtitleSpec {
    pub language: String,
    pub url: String,
    #[serde(default = "default_subtitle_ext")]
    pub ext: String,
}

fn default_subtitle_ext() -> String {
    "vtt".to_string()
}

/// Trusted desktop/CLI request to download and mux an adaptive HLS/DASH stream or
/// explicit video + audio track pair using the provisioned `ffmpeg` sidecar.
/// Excluded from the `afflux-nmh` allowlist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddMediaDownloadRequest {
    pub source_url: String,
    pub video_url: String,
    #[serde(default)]
    pub audio_url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub audio_only: bool,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub audio_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// When `true` and not `audio_only`, mux output (and selected subtitles) into `.mkv`.
    #[serde(default)]
    pub save_as_mkv: bool,
    /// Optional subtitle tracks to mux into `.mkv` or save as sidecar `.srt`/`.vtt` files.
    #[serde(default)]
    pub subtitles: Vec<MediaSubtitleSpec>,
    /// Optional thumbnail URL to embed as cover art (best-effort; skipped on error).
    #[serde(default)]
    pub thumbnail_url: Option<String>,
}

/// Paginated query for `ListDownloads` so responses stay bounded under frame size limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListDownloadsRequest {
    /// Exclusive download ID cursor from the previous page's `next_cursor`.
    #[serde(default)]
    pub cursor: Option<u64>,
    /// Requested page size (clamped to `1..=MAX_LIST_LIMIT`; defaults to `DEFAULT_LIST_LIMIT`).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub filter: Option<DownloadState>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub queue_id: Option<u64>,
    #[serde(default)]
    pub search: Option<String>,
}

impl ListDownloadsRequest {
    pub fn effective_limit(&self) -> u32 {
        self.limit
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT)
    }
}

/// Commands accepted by `affluxd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    Handshake(HandshakeRequest),
    Ping,
    AddDownload(AddDownloadRequest),
    EnqueueMedia(EnqueueMediaRequest),
    AddMediaDownload(AddMediaDownloadRequest),
    ExtractMedia {
        url: String,
    },
    ExtractPlaylist {
        url: String,
    },
    RecordLiveStream(RecordLiveStreamRequest),
    GetSidecarStatus,
    InstallSidecars,
    RemoveSidecars,
    CheckForUpdates {
        #[serde(default)]
        force: bool,
    },
    RefreshDownloadUrl(RefreshDownloadUrlRequest),
    PauseDownload {
        id: u64,
    },
    ResumeDownload {
        id: u64,
    },
    CancelDownload {
        id: u64,
    },
    /// Desktop/CLI-only removal of a non-active record (optionally deleting the file on disk).
    RemoveDownload {
        id: u64,
        #[serde(default)]
        delete_file: bool,
    },
    PauseAll,
    ResumeAll,
    GetDownload {
        id: u64,
    },
    ListDownloads(ListDownloadsRequest),
    GetDaemonStatus,
    GetSettings,
    UpdateSettings(DaemonSettings),
    ListQueues,
    UpsertQueue(UpsertQueueRequest),
    DeleteQueue {
        id: u64,
    },
    MoveToQueue {
        id: u64,
        queue_id: u64,
    },
    PauseQueue {
        queue_id: u64,
    },
    ResumeQueue {
        queue_id: u64,
    },
    ListSchedules,
    UpsertSchedule(UpsertScheduleRequest),
    DeleteSchedule {
        id: u64,
    },
    ListCategories,
    UpsertCategory(CategoryInfo),
    DeleteCategory {
        name: String,
    },
    SetProxySecret {
        #[serde(default)]
        proxy_url: Option<String>,
    },
    GetProxyStatus,
    ListPackages,
    UpsertPackage(UpsertPackageRequest),
    DeletePackage {
        id: u64,
    },
    ExtractArchive {
        download_id: u64,
        #[serde(default)]
        delete_after: bool,
        /// Optional explicit absolute path to user-installed `7z` or `unrar` binary (never `PATH`).
        #[serde(default)]
        external_tool_path: Option<String>,
    },
    GrabLinks {
        urls: Vec<String>,
    },
    ListLinkGrabber,
    ProbeLinkGrabber {
        #[serde(default)]
        ids: Vec<u64>,
    },
    SetLinkGrabberSelected {
        #[serde(default)]
        ids: Vec<u64>,
        selected: bool,
    },
    RemoveLinkGrabber {
        #[serde(default)]
        ids: Vec<u64>,
        #[serde(default)]
        offline_only: bool,
    },
    StartLinkGrabber {
        #[serde(default)]
        ids: Vec<u64>,
    },
    ClearLinkGrabber,
    ListPackagizerRules,
    UpsertPackagizerRule(PackagizerRuleInfo),
    DeletePackagizerRule {
        id: u64,
    },
    GetArchivePasswordStatus,
    SetArchivePasswords {
        passwords: Vec<String>,
    },
    ClearArchivePasswords,
    CancelPowerAction,
    SubscribeEvents,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageInfo {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub queue_id: Option<u64>,
    #[serde(default)]
    pub auto_extract: bool,
    #[serde(default)]
    pub archive_extracted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertPackageRequest {
    #[serde(default)]
    pub id: Option<u64>,
    pub name: String,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub queue_id: Option<u64>,
    #[serde(default)]
    pub auto_extract: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkAvailabilitySpec {
    Unknown,
    Checking,
    Online,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkGrabberItemInfo {
    pub id: u64,
    pub host: String,
    pub filename: String,
    pub package_name: String,
    pub availability: LinkAvailabilitySpec,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub is_duplicate: bool,
    #[serde(default)]
    pub duplicate_download_id: Option<u64>,
    #[serde(default)]
    pub auto_extract: bool,
    #[serde(default)]
    pub target_category: Option<String>,
    #[serde(default)]
    pub target_dir: Option<String>,
    #[serde(default)]
    pub target_queue_id: Option<u64>,
    #[serde(default)]
    pub target_priority: Option<i32>,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackagizerRuleInfo {
    #[serde(default)]
    pub id: u64,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub host_pattern: Option<String>,
    #[serde(default)]
    pub glob_pattern: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
    #[serde(default)]
    pub mime_prefix: Option<String>,
    #[serde(default)]
    pub min_size_bytes: Option<u64>,
    #[serde(default)]
    pub target_category: Option<String>,
    #[serde(default)]
    pub target_dir: Option<String>,
    #[serde(default)]
    pub target_queue_id: Option<u64>,
    #[serde(default)]
    pub target_priority: Option<i32>,
    #[serde(default)]
    pub auto_extract: bool,
    #[serde(default)]
    pub package_template: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivePasswordStatus {
    pub count: u32,
    pub storage: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveExtractResultInfo {
    pub output_dir: String,
    pub extracted_files: usize,
    pub extracted_bytes: u64,
    pub format: String,
    #[serde(default)]
    pub delete_warning: Option<String>,
}

/// Runtime status reported by `affluxd` to trusted desktop/CLI clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub daemon_version: String,
    pub protocol_version: u32,
    pub session_only_auth: bool,
    pub key_corrupt: bool,
    #[serde(default)]
    pub session_only_notice: Option<String>,
    pub proxy_restart_required: bool,
}

fn default_true() -> bool {
    true
}

/// Persisted daemon settings editable from desktop/CLI (never allowed from NMH).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonSettings {
    pub default_download_dir: String,
    pub global_speed_limit_bps: u64,
    #[serde(default)]
    pub proxy_url: Option<String>,
    pub max_concurrent: u32,
    #[serde(default = "default_max_per_host")]
    pub max_per_host: u32,
    pub default_connections: u8,
    #[serde(default = "default_true")]
    pub check_updates_enabled: bool,
    #[serde(default)]
    pub default_conflict_mode: OverwriteMode,
    #[serde(default)]
    pub default_post_action: PostActionSpec,
}

/// Verification status for one desktop media sidecar (`yt-dlp`, `yt-dlp-ejs`, `quick_js`, `ffmpeg`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSidecarItem {
    pub kind: String,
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

/// Aggregate desktop sidecar status returned by `GetSidecarStatus` / `InstallSidecars`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSidecarStatus {
    pub platform: Option<String>,
    pub bundle_version: String,
    pub yt_dlp_pair_tag: String,
    pub ready: bool,
    pub items: Vec<MediaSidecarItem>,
}

/// Result of an opt-outable GitHub Releases update check (no telemetry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    #[serde(default)]
    pub skipped: bool,
}

/// Selectable media track summary returned to desktop/CLI by `ExtractMedia`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTrackView {
    pub id: String,
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub codecs: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub bandwidth_bps: Option<u64>,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// Subtitle track metadata returned to desktop/CLI by `ExtractMedia` (never NMH).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleTrackView {
    pub language: String,
    #[serde(default)]
    pub name: Option<String>,
    pub url: String,
    #[serde(default = "default_subtitle_ext")]
    pub ext: String,
}

/// Media metadata summary returned to desktop/CLI by `ExtractMedia` (never NMH).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInfoView {
    pub source_url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    pub is_live: bool,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    pub video_tracks: Vec<MediaTrackView>,
    pub audio_tracks: Vec<MediaTrackView>,
    pub subtitle_languages: Vec<String>,
    #[serde(default)]
    pub subtitle_tracks: Vec<SubtitleTrackView>,
}

/// Strict allowlist of commands that `afflux-nmh` (browser extension host) may relay.
/// Privileged commands (`Shutdown`, `RefreshDownloadUrl`, settings, post-download
/// actions, bulk controls) are rejected at the NMH boundary. Single-item ID-only
/// `PauseDownload`, `ResumeDownload`, and `CancelDownload` (which discards partial
/// files for that transfer) are permitted so the browser popup can control
/// individual transfers without exposing paths or secrets.
pub fn is_allowed_for_nmh(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Handshake(_)
            | Command::Ping
            | Command::AddDownload(_)
            | Command::EnqueueMedia(_)
            | Command::GetDownload { .. }
            | Command::ListDownloads(_)
            | Command::PauseDownload { .. }
            | Command::ResumeDownload { .. }
            | Command::CancelDownload { .. }
            | Command::SubscribeEvents
    )
}

/// Strips privileged fields from a browser-originated `AddDownloadRequest`.
///
/// The browser extension must never dictate the output directory, overwrite mode,
/// or post-download action, and filename hints are reduced to a single safe basename.
pub fn sanitize_browser_add_request(mut req: AddDownloadRequest) -> AddDownloadRequest {
    req.output_dir = None;
    req.overwrite_mode = None;
    req.post_action = None;
    req.expected_checksum = None;
    req.speed_limit_bps = 0;
    req.category = None;
    req.queue_id = None;
    req.priority = 0;
    req.filename = req.filename.as_deref().and_then(sanitize_filename_hint);
    req
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "CLOCK$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_filename_hint(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next()?.trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    if is_windows_reserved_name(trimmed) {
        Some(format!("_{trimmed}"))
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    Queued,
    Probing,
    Downloading,
    Paused,
    Completed,
    Failed,
    Canceled,
    RemoteChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentInfo {
    pub index: u32,
    pub start: u64,
    pub end: Option<u64>,
    pub downloaded: u64,
    pub completed: bool,
}

/// Trusted internal/desktop/CLI download view.
///
/// Deliberately holds only `host` and `filename` (no cookies, headers, query string,
/// or embedded credentials).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadInfo {
    pub id: u64,
    pub host: String,
    pub filename: String,
    pub state: DownloadState,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    pub supports_range: bool,
    pub connections: u8,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub error_code: Option<ErrorCode>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub segments: Vec<SegmentInfo>,
    #[serde(default)]
    pub category: String,
    #[serde(default = "default_queue_id")]
    pub queue_id: u64,
    #[serde(default)]
    pub post_action: Option<PostActionSpec>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub output_dir: String,
    #[serde(default)]
    pub final_path: Option<String>,
    #[serde(default)]
    pub source_kind: String,
    #[serde(default)]
    pub speed_limit_bps: u64,
    #[serde(default)]
    pub has_auth_data: bool,
    #[serde(default)]
    pub package_id: Option<u64>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

/// Browser-safe DTO returned by `afflux-nmh` for `GetDownload`, `ListDownloads`, and events.
///
/// Exposes **only `host` and `filename`** (never full URL, query string, URL path,
/// cookies, headers, validators, or filesystem paths) because signed tokens can live in
/// URL paths as well as query strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserDownloadView {
    pub id: u64,
    pub host: String,
    pub filename: String,
    pub state: DownloadState,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    #[serde(default)]
    pub error_code: Option<ErrorCode>,
}

impl From<&DownloadInfo> for BrowserDownloadView {
    fn from(info: &DownloadInfo) -> Self {
        Self {
            id: info.id,
            host: extract_host_only(&info.host),
            filename: sanitize_filename_hint(&info.filename).unwrap_or_else(|| "download".into()),
            state: info.state,
            total_bytes: info.total_bytes,
            downloaded_bytes: info.downloaded_bytes,
            speed_bps: info.speed_bps,
            error_code: info.error_code,
        }
    }
}

/// Extracts only a validated hostname from either a bare host string or a full URL,
/// dropping scheme, userinfo, path, query string, and fragment.
/// Returns an empty string if the input is malformed or contains unexpected delimiters.
pub fn extract_host_only(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("://") {
        return Url::parse(trimmed)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default();
    }
    // Reject bare values that contain path, query, fragment, backslash, userinfo, or whitespace.
    if trimmed.contains(['/', '\\', '?', '#', '@']) || trimmed.chars().any(char::is_whitespace) {
        return String::new();
    }
    Url::parse(&format!("http://{trimmed}"))
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DownloadEvent {
    Added {
        download: Box<DownloadInfo>,
    },
    Progress {
        id: u64,
        state: DownloadState,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: u64,
    },
    StateChanged {
        id: u64,
        state: DownloadState,
        error_code: Option<ErrorCode>,
        error: Option<String>,
    },
    Completed {
        id: u64,
        total_bytes: u64,
    },
    Warning {
        id: u64,
        message: String,
    },
    Removed {
        id: u64,
    },
    /// Mandatory 30s cancellable countdown emitted before a Sleep/Shutdown post-action.
    PowerCountdown {
        id: u64,
        action: String,
        seconds: u64,
    },
    /// Emitted when a subscriber's bounded broadcast queue lags and drops events;
    /// clients should refresh their view via paginated `ListDownloads`.
    ResyncRequired {
        skipped: u64,
    },
}

/// Browser-safe event pushed by `afflux-nmh` (omits filesystem paths and detailed error strings).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrowserEvent {
    Added {
        download: BrowserDownloadView,
    },
    Progress {
        id: u64,
        state: DownloadState,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: u64,
    },
    StateChanged {
        id: u64,
        state: DownloadState,
        error_code: Option<ErrorCode>,
    },
    Completed {
        id: u64,
        total_bytes: u64,
    },
    /// Safe browser projection of a warning: never exposes daemon message text.
    Warning {
        id: u64,
    },
    Removed {
        id: u64,
    },
    ResyncRequired {
        skipped: u64,
    },
}

impl From<&DownloadEvent> for BrowserEvent {
    fn from(event: &DownloadEvent) -> Self {
        match event {
            DownloadEvent::Added { download } => Self::Added {
                download: BrowserDownloadView::from(download.as_ref()),
            },
            DownloadEvent::Progress {
                id,
                state,
                downloaded_bytes,
                total_bytes,
                speed_bps,
            } => Self::Progress {
                id: *id,
                state: *state,
                downloaded_bytes: *downloaded_bytes,
                total_bytes: *total_bytes,
                speed_bps: *speed_bps,
            },
            DownloadEvent::StateChanged {
                id,
                state,
                error_code,
                ..
            } => Self::StateChanged {
                id: *id,
                state: *state,
                error_code: *error_code,
            },
            DownloadEvent::Completed { id, total_bytes } => Self::Completed {
                id: *id,
                total_bytes: *total_bytes,
            },
            DownloadEvent::Warning { id, .. } => Self::Warning { id: *id },
            DownloadEvent::Removed { id } => Self::Removed { id: *id },
            DownloadEvent::PowerCountdown { id, .. } => Self::Warning { id: *id },
            DownloadEvent::ResyncRequired { skipped } => Self::ResyncRequired { skipped: *skipped },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ResponsePayload {
    Handshake(HandshakeResponse),
    Pong,
    Download(Box<DownloadInfo>),
    DownloadList {
        downloads: Vec<DownloadInfo>,
        next_cursor: Option<u64>,
    },
    DaemonStatus(DaemonStatus),
    Settings(DaemonSettings),
    Queue(QueueInfo),
    QueueList(Vec<QueueInfo>),
    Schedule(ScheduleInfo),
    ScheduleList(Vec<ScheduleInfo>),
    Category(CategoryInfo),
    CategoryList(Vec<CategoryInfo>),
    ProxyStatus(ProxyStatusInfo),
    SidecarStatus(MediaSidecarStatus),
    UpdateCheck(UpdateCheckInfo),
    MediaInfo(MediaInfoView),
    PlaylistInfo(PlaylistInfoView),
    Package(PackageInfo),
    PackageList(Vec<PackageInfo>),
    ArchiveExtracted(ArchiveExtractResultInfo),
    LinkGrabberList(Vec<LinkGrabberItemInfo>),
    PackagizerRule(PackagizerRuleInfo),
    PackagizerRuleList(Vec<PackagizerRuleInfo>),
    ArchivePasswordStatus(ArchivePasswordStatus),
    Count(u64),
    Ok,
    Error(ErrorPayload),
}

/// Browser-safe error payload that preserves the structured [`ErrorCode`] while
/// replacing unrestricted daemon error messages with approved static text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserErrorPayload {
    pub code: ErrorCode,
    pub message: String,
}

impl From<ErrorCode> for BrowserErrorPayload {
    fn from(code: ErrorCode) -> Self {
        Self {
            code,
            message: code.browser_message().to_string(),
        }
    }
}

/// Browser-safe response payload emitted by `afflux-nmh`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BrowserResponsePayload {
    Handshake(HandshakeResponse),
    Pong,
    Download(BrowserDownloadView),
    DownloadList {
        downloads: Vec<BrowserDownloadView>,
        next_cursor: Option<u64>,
    },
    Ok,
    Error(BrowserErrorPayload),
}

impl From<&ResponsePayload> for BrowserResponsePayload {
    fn from(payload: &ResponsePayload) -> Self {
        match payload {
            ResponsePayload::Handshake(hs) => Self::Handshake(hs.clone()),
            ResponsePayload::Pong => Self::Pong,
            ResponsePayload::Download(info) => {
                Self::Download(BrowserDownloadView::from(info.as_ref()))
            }
            ResponsePayload::DownloadList {
                downloads,
                next_cursor,
            } => Self::DownloadList {
                downloads: downloads.iter().map(BrowserDownloadView::from).collect(),
                next_cursor: *next_cursor,
            },
            ResponsePayload::DaemonStatus(_)
            | ResponsePayload::Settings(_)
            | ResponsePayload::Queue(_)
            | ResponsePayload::QueueList(_)
            | ResponsePayload::Schedule(_)
            | ResponsePayload::ScheduleList(_)
            | ResponsePayload::Category(_)
            | ResponsePayload::CategoryList(_)
            | ResponsePayload::ProxyStatus(_)
            | ResponsePayload::SidecarStatus(_)
            | ResponsePayload::UpdateCheck(_)
            | ResponsePayload::MediaInfo(_)
            | ResponsePayload::PlaylistInfo(_)
            | ResponsePayload::Package(_)
            | ResponsePayload::PackageList(_)
            | ResponsePayload::ArchiveExtracted(_)
            | ResponsePayload::LinkGrabberList(_)
            | ResponsePayload::PackagizerRule(_)
            | ResponsePayload::PackagizerRuleList(_)
            | ResponsePayload::ArchivePasswordStatus(_)
            | ResponsePayload::Count(_) => {
                Self::Error(BrowserErrorPayload::from(ErrorCode::Forbidden))
            }
            ResponsePayload::Ok => Self::Ok,
            ResponsePayload::Error(err) => Self::Error(BrowserErrorPayload::from(err.code)),
        }
    }
}

/// Structured error codes shared across engine, daemon, CLI, desktop, and browsers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    VersionMismatch,
    HandshakeRequired,
    NotFound,
    InvalidRequest,
    Forbidden,
    ExpiredLink,
    DiskFull,
    PermissionDenied,
    TlsError,
    RemoteChanged,
    NetworkTimeout,
    DrmUnsupported,
    ExtractorUnavailable,
    Internal,
}

impl ErrorCode {
    /// Approved non-sensitive description safe to expose to browser extensions.
    pub const fn browser_message(self) -> &'static str {
        match self {
            Self::VersionMismatch => "Protocol version mismatch",
            Self::HandshakeRequired => "Handshake required",
            Self::NotFound => "Download not found",
            Self::InvalidRequest => "Invalid request",
            Self::Forbidden => "Command not permitted",
            Self::ExpiredLink => "Download link has expired",
            Self::DiskFull => "Insufficient disk space",
            Self::PermissionDenied => "Permission denied",
            Self::TlsError => "TLS connection failed",
            Self::RemoteChanged => "Remote file changed",
            Self::NetworkTimeout => "Network timeout",
            Self::DrmUnsupported => "DRM-protected media is not supported",
            Self::ExtractorUnavailable => "Media extractor is not installed on this device",
            Self::Internal => "Internal error",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub code: ErrorCode,
    pub message: String,
}

impl Envelope {
    pub fn response_ok(id: u64, payload: ResponsePayload) -> Self {
        Self::Response {
            v: PROTOCOL_VERSION,
            id,
            payload,
        }
    }

    pub fn response_err(id: u64, code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Response {
            v: PROTOCOL_VERSION,
            id,
            payload: ResponsePayload::Error(ErrorPayload {
                code,
                message: message.into(),
            }),
        }
    }

    pub fn event(event: DownloadEvent) -> Self {
        Self::Event {
            v: PROTOCOL_VERSION,
            event,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nmh_allowlist_blocks_privileged_commands() {
        assert!(is_allowed_for_nmh(&Command::Ping));
        assert!(is_allowed_for_nmh(&Command::EnqueueMedia(
            EnqueueMediaRequest {
                url: "https://www.youtube.com/watch?v=abc123".into(),
                cookies: None,
                referer: None,
                user_agent: None,
            }
        )));
        assert!(is_allowed_for_nmh(&Command::GetDownload { id: 1 }));
        assert!(is_allowed_for_nmh(&Command::ListDownloads(
            ListDownloadsRequest::default()
        )));
        assert!(is_allowed_for_nmh(&Command::SubscribeEvents));

        assert!(!is_allowed_for_nmh(&Command::Shutdown));
        assert!(!is_allowed_for_nmh(&Command::GetDaemonStatus));
        assert!(!is_allowed_for_nmh(&Command::GetSettings));
        assert!(!is_allowed_for_nmh(&Command::GetSidecarStatus));
        assert!(!is_allowed_for_nmh(&Command::InstallSidecars));
        assert!(!is_allowed_for_nmh(&Command::RemoveSidecars));
        assert!(!is_allowed_for_nmh(&Command::CheckForUpdates {
            force: false
        }));
        assert!(!is_allowed_for_nmh(&Command::ExtractMedia {
            url: "https://www.youtube.com/watch?v=abc".into()
        }));
        assert!(!is_allowed_for_nmh(&Command::ExtractPlaylist {
            url: "https://www.youtube.com/playlist?list=PL1".into()
        }));
        assert!(!is_allowed_for_nmh(&Command::RecordLiveStream(
            RecordLiveStreamRequest {
                url: "https://example.com/live.m3u8".into(),
                filename: None,
                max_secs: None,
                max_bytes: None,
                referer: None,
                user_agent: None,
            }
        )));
        assert!(!is_allowed_for_nmh(&Command::AddMediaDownload(
            AddMediaDownloadRequest {
                source_url: "https://example.com/watch".into(),
                video_url: "https://cdn.example.com/v.m3u8".into(),
                audio_url: None,
                filename: Some("video.mp4".into()),
                audio_only: false,
                headers: BTreeMap::new(),
                audio_headers: BTreeMap::new(),
                cookies: None,
                referer: None,
                user_agent: None,
                save_as_mkv: false,
                subtitles: Vec::new(),
                thumbnail_url: None,
            }
        )));
        assert!(!is_allowed_for_nmh(&Command::ListPackages));
        assert!(!is_allowed_for_nmh(&Command::ListLinkGrabber));
        assert!(!is_allowed_for_nmh(&Command::GrabLinks {
            urls: vec!["https://example.com/a.zip".into()]
        }));
        assert!(!is_allowed_for_nmh(&Command::ExtractArchive {
            download_id: 1,
            delete_after: false,
            external_tool_path: None,
        }));
        assert!(!is_allowed_for_nmh(&Command::ListPackagizerRules));
        assert!(!is_allowed_for_nmh(&Command::GetArchivePasswordStatus));
        assert!(!is_allowed_for_nmh(&Command::ClearArchivePasswords));
        assert!(!is_allowed_for_nmh(&Command::PauseAll));
        assert!(!is_allowed_for_nmh(&Command::ResumeAll));
        assert!(is_allowed_for_nmh(&Command::PauseDownload { id: 1 }));
        assert!(is_allowed_for_nmh(&Command::ResumeDownload { id: 1 }));
        assert!(is_allowed_for_nmh(&Command::CancelDownload { id: 1 }));
        assert!(!is_allowed_for_nmh(&Command::ListQueues));
        assert!(!is_allowed_for_nmh(&Command::DeleteQueue { id: 2 }));
        assert!(!is_allowed_for_nmh(&Command::MoveToQueue {
            id: 1,
            queue_id: 2
        }));
        assert!(!is_allowed_for_nmh(&Command::PauseQueue { queue_id: 1 }));
        assert!(!is_allowed_for_nmh(&Command::ResumeQueue { queue_id: 1 }));
        assert!(!is_allowed_for_nmh(&Command::ListSchedules));
        assert!(!is_allowed_for_nmh(&Command::DeleteSchedule { id: 1 }));
        assert!(!is_allowed_for_nmh(&Command::ListCategories));
        assert!(!is_allowed_for_nmh(&Command::DeleteCategory {
            name: "Video".into()
        }));
        assert!(!is_allowed_for_nmh(&Command::SetProxySecret {
            proxy_url: None
        }));
        assert!(!is_allowed_for_nmh(&Command::GetProxyStatus));
        assert!(!is_allowed_for_nmh(&Command::CancelPowerAction));
        assert!(!is_allowed_for_nmh(&Command::RemoveDownload {
            id: 1,
            delete_file: true
        }));
        assert!(!is_allowed_for_nmh(&Command::RefreshDownloadUrl(
            RefreshDownloadUrlRequest {
                id: 1,
                url: "https://example.com/a".into(),
                headers: BTreeMap::new(),
                cookies: None,
                referer: None,
                user_agent: None,
            }
        )));
    }

    #[test]
    fn sanitize_browser_add_strips_path_overwrite_and_post_action() {
        let raw = AddDownloadRequest {
            url: "https://cdn.example.com/secret-token/file.zip?sig=abc".into(),
            output_dir: Some("C:\\Windows\\System32".into()),
            filename: Some("../../evil/file:name?.zip".into()),
            connections: Some(4),
            overwrite_mode: Some(OverwriteMode::Overwrite),
            post_action: Some(PostActionSpec::Shutdown),
            expected_checksum: Some(ChecksumSpec::Sha256("a".repeat(64))),
            speed_limit_bps: 1024,
            category: Some("Video".into()),
            queue_id: Some(2),
            priority: 5,
            headers: BTreeMap::new(),
            cookies: Some("sid=secret".into()),
            referer: None,
            user_agent: None,
        };
        let clean = sanitize_browser_add_request(raw);
        assert_eq!(clean.output_dir, None);
        assert_eq!(clean.overwrite_mode, None);
        assert_eq!(clean.post_action, None);
        assert_eq!(clean.expected_checksum, None);
        assert_eq!(clean.speed_limit_bps, 0);
        assert_eq!(clean.category, None);
        assert_eq!(clean.queue_id, None);
        assert_eq!(clean.priority, 0);
        assert_eq!(clean.filename.as_deref(), Some("file_name_.zip"));
    }

    #[test]
    fn browser_view_exposes_only_host_and_filename() {
        let info = DownloadInfo {
            id: 9,
            host:
                "https://user:pass@cdn.example.com/super-secret-path-token/archive.tar.zst?sig=xyz"
                    .into(),
            filename: "/tmp/archive.tar.zst".into(),
            state: DownloadState::Downloading,
            total_bytes: Some(4096),
            downloaded_bytes: 1024,
            speed_bps: 512,
            supports_range: true,
            connections: 4,
            etag: Some("\"secret-etag\"".into()),
            last_modified: Some("Wed, 23 Dec 2026 00:00:00 GMT".into()),
            error_code: None,
            error: Some("internal path /secret".into()),
            segments: vec![],
            category: "Compressed".into(),
            queue_id: 1,
            post_action: None,
            priority: 0,
            output_dir: "/secret/dir".into(),
            final_path: Some("/secret/dir/archive.tar.zst".into()),
            source_kind: "http".into(),
            speed_limit_bps: 0,
            has_auth_data: true,
            package_id: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let view = BrowserDownloadView::from(&info);
        assert_eq!(view.host, "cdn.example.com");
        assert_eq!(view.filename, "archive.tar.zst");

        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("super-secret-path-token"));
        assert!(!json.contains("sig=xyz"));
        assert!(!json.contains("user:pass"));
        assert!(!json.contains("secret-etag"));
        assert!(!json.contains("/tmp/"));
    }

    #[test]
    fn browser_error_payload_redacts_daemon_message() {
        let daemon_err = ResponsePayload::Error(ErrorPayload {
            code: ErrorCode::PermissionDenied,
            message:
                "open C:\\Users\\alice\\secret.bin failed for https://user:pass@cdn.example.com/tok?sig=1"
                    .into(),
        });
        let browser_resp = BrowserResponsePayload::from(&daemon_err);
        let json = serde_json::to_string(&browser_resp).unwrap();
        assert!(json.contains("permission_denied"));
        assert!(json.contains("Permission denied"));
        assert!(!json.contains("alice"));
        assert!(!json.contains("cdn.example.com"));
        assert!(!json.contains("user:pass"));
        assert!(!json.contains("sig=1"));
    }

    #[test]
    fn extract_host_only_rejects_backslash_and_malformed_hosts() {
        assert_eq!(extract_host_only("example.com"), "example.com");
        assert_eq!(extract_host_only("example.com:8443"), "example.com");
        assert_eq!(extract_host_only("[::1]:8080"), "[::1]");
        assert_eq!(
            extract_host_only("https://example.com\\secret-token"),
            "example.com"
        );
        assert_eq!(extract_host_only("example.com\\secret-token"), "");
        assert_eq!(extract_host_only("user:pass@example.com"), "");
        assert_eq!(extract_host_only("example.com/secret"), "");
        assert_eq!(extract_host_only("not a host"), "");
    }

    #[test]
    fn sanitize_filename_handles_windows_device_names_and_trailing_dots() {
        assert_eq!(
            sanitize_filename_hint("CON.txt").as_deref(),
            Some("_CON.txt")
        );
        assert_eq!(sanitize_filename_hint("NUL").as_deref(), Some("_NUL"));
        assert_eq!(
            sanitize_filename_hint("com1.tar.gz").as_deref(),
            Some("_com1.tar.gz")
        );
        assert_eq!(
            sanitize_filename_hint("CON .txt").as_deref(),
            Some("_CON .txt")
        );
        assert_eq!(
            sanitize_filename_hint("report.pdf... ").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(sanitize_filename_hint("..."), None);
    }

    #[test]
    fn browser_event_projects_resync_required() {
        let ev = DownloadEvent::ResyncRequired { skipped: 42 };
        let projected = BrowserEvent::from(&ev);
        let json = serde_json::to_string(&projected).unwrap();
        assert!(json.contains("resync_required"));
        assert!(json.contains("42"));
    }

    #[test]
    fn pagination_limit_clamps_properly() {
        assert_eq!(
            ListDownloadsRequest::default().effective_limit(),
            DEFAULT_LIST_LIMIT
        );
        assert_eq!(
            ListDownloadsRequest {
                limit: Some(0),
                ..Default::default()
            }
            .effective_limit(),
            1
        );
        assert_eq!(
            ListDownloadsRequest {
                limit: Some(9999),
                ..Default::default()
            }
            .effective_limit(),
            MAX_LIST_LIMIT
        );
    }
}
