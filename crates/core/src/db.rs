use crate::checksum::ExpectedChecksum;
use crate::error::{CoreError, ErrorCode};
use crate::http_parse::ConflictMode;
use crate::post_action::PostAction;
use crate::scheduler::{ScheduleEndAction, ScheduleStartAction};
use crate::segments::SegmentRecord;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

pub const CURRENT_SCHEMA_VERSION: u32 = 6;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageRecord {
    pub id: u64,
    pub name: String,
    pub output_dir: Option<String>,
    pub category: Option<String>,
    pub queue_id: Option<u64>,
    pub auto_extract: bool,
    pub archive_extracted: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkGrabberItemRecord {
    pub id: u64,
    pub sanitized_url: String,
    pub host: String,
    pub filename: String,
    pub package_name: String,
    pub availability: crate::linkgrabber::LinkAvailability,
    pub total_bytes: Option<u64>,
    pub mime_type: Option<String>,
    pub is_duplicate: bool,
    pub duplicate_download_id: Option<u64>,
    pub auto_extract: bool,
    pub target_category: Option<String>,
    pub target_dir: Option<String>,
    pub target_queue_id: Option<u64>,
    pub target_priority: Option<i32>,
    pub selected: bool,
    pub error_message: Option<String>,
    pub url_blob: Option<Vec<u8>>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRecord {
    pub id: u64,
    pub name: String,
    pub max_concurrent: u32,
    pub speed_limit_bps: u64,
    pub enabled: bool,
    pub post_action: Option<PostAction>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub id: u64,
    pub queue_id: Option<u64>,
    pub name: String,
    pub enabled: bool,
    pub start_minute: u16,
    pub end_minute: u16,
    pub days_mask: u8,
    pub speed_limit_bps: u64,
    pub action_on_start: ScheduleStartAction,
    pub action_on_end: ScheduleEndAction,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRecord {
    pub name: String,
    pub output_dir: Option<String>,
    pub extensions: String,
    pub queue_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateMatch {
    pub id: u64,
    pub state: DownloadState,
    pub filename: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DbDurability {
    #[default]
    Normal,
    Full,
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

impl DownloadState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Probing => "probing",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::RemoteChanged => "remote_changed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "queued" => Self::Queued,
            "probing" => Self::Probing,
            "downloading" => Self::Downloading,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "canceled" => Self::Canceled,
            "remote_changed" => Self::RemoteChanged,
            _ => Self::Failed,
        }
    }

    pub fn is_resumable_on_startup(self) -> bool {
        matches!(self, Self::Queued | Self::Probing | Self::Downloading)
    }
}

/// Full persisted record for a single download.
///
/// INVARIANT: `sanitized_url` never contains query strings, fragments, or `user:pass@`.
/// Full signed URLs, cookies, and auth headers live only in `auth_blob` (encrypted) or RAM.
#[derive(Debug, Clone)]
pub struct DownloadRecord {
    pub id: u64,
    pub sanitized_url: String,
    pub host: String,
    pub filename: String,
    pub filename_locked: bool,
    pub output_dir: String,
    pub final_path: Option<String>,
    pub part_path: Option<String>,
    pub category: String,
    pub conflict_mode: ConflictMode,
    pub state: DownloadState,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub supports_range: bool,
    pub connections: u8,
    pub priority: i32,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub server_date: Option<String>,
    pub expected_checksum: Option<ExpectedChecksum>,
    pub error_code: Option<ErrorCode>,
    pub error_message: Option<String>,
    pub speed_limit_bps: u64,
    pub auth_blob: Option<Vec<u8>>,
    pub has_auth_data: bool,
    pub source_kind: String,
    pub overlap_verified: bool,
    pub queue_id: u64,
    pub post_action: Option<PostAction>,
    pub package_id: Option<u64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub segments: Vec<SegmentRecord>,
}

pub struct NewDownloadRow {
    pub sanitized_url: String,
    pub host: String,
    pub filename: String,
    pub filename_locked: bool,
    pub output_dir: String,
    pub category: String,
    pub conflict_mode: ConflictMode,
    pub connections: u8,
    pub priority: i32,
    pub expected_checksum: Option<ExpectedChecksum>,
    pub speed_limit_bps: u64,
    pub has_auth_data: bool,
    pub source_kind: String,
    pub queue_id: u64,
    pub post_action: Option<PostAction>,
}

pub struct ProbeMetadataUpdate {
    pub id: u64,
    pub filename: String,
    pub final_path: Option<String>,
    pub part_path: Option<String>,
    pub category: String,
    pub total_bytes: Option<u64>,
    pub supports_range: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub server_date: Option<String>,
    pub segments: Vec<SegmentRecord>,
}

pub struct RefreshValidatorsUpdate {
    pub id: u64,
    pub sanitized_url: String,
    pub host: String,
    pub auth_blob: Option<Vec<u8>>,
    pub has_auth_data: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub server_date: Option<String>,
}

type ListDownloadsPage = (Vec<DownloadRecord>, Option<u64>);

enum DbCmd {
    InsertDownload {
        row: Box<NewDownloadRow>,
        reply: oneshot::Sender<Result<u64, CoreError>>,
    },
    SetAuthBlob {
        id: u64,
        auth_blob: Option<Vec<u8>>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    GetDownload {
        id: u64,
        reply: oneshot::Sender<Result<Option<DownloadRecord>, CoreError>>,
    },
    ListDownloads {
        cursor: Option<u64>,
        limit: u32,
        filter: Option<DownloadState>,
        category: Option<String>,
        queue_id: Option<u64>,
        search: Option<String>,
        reply: oneshot::Sender<Result<ListDownloadsPage, CoreError>>,
    },
    DeleteDownload {
        id: u64,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    },
    SetOverlapVerified {
        id: u64,
        verified: bool,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    ListResumableIds {
        reply: oneshot::Sender<Result<Vec<u64>, CoreError>>,
    },
    ListAdaptiveIds {
        include_paused: bool,
        reply: oneshot::Sender<Result<Vec<u64>, CoreError>>,
    },
    FailInterruptedAdaptive {
        reply: oneshot::Sender<Result<u64, CoreError>>,
    },
    UpdateProgress {
        id: u64,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    SaveProbeAndSegments {
        update: Box<ProbeMetadataUpdate>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    CheckpointSegments {
        id: u64,
        downloaded_bytes: u64,
        segments: Vec<SegmentRecord>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    SetState {
        id: u64,
        state: DownloadState,
        error_code: Option<ErrorCode>,
        error_message: Option<String>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    UpdateMetadata {
        id: u64,
        filename: String,
        category: String,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    PromoteToHttp {
        id: u64,
        sanitized_url: String,
        host: String,
        filename: String,
        category: String,
        has_auth_data: bool,
        auth_blob: Option<Vec<u8>>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    MarkCompleted {
        id: u64,
        final_path: String,
        total_bytes: u64,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    UpdateRefreshedLink {
        update: Box<RefreshValidatorsUpdate>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    SchemaVersion {
        reply: oneshot::Sender<Result<u32, CoreError>>,
    },
    FindDuplicateByUrl {
        sanitized_url: String,
        reply: oneshot::Sender<Result<Option<DuplicateMatch>, CoreError>>,
    },
    SetDownloadQueue {
        id: u64,
        queue_id: u64,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    SetDownloadPackage {
        id: u64,
        package_id: Option<u64>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    ListPackages {
        reply: oneshot::Sender<Result<Vec<PackageRecord>, CoreError>>,
    },
    UpsertPackage {
        id: Option<u64>,
        name: String,
        output_dir: Option<String>,
        category: Option<String>,
        queue_id: Option<u64>,
        auto_extract: bool,
        reply: oneshot::Sender<Result<PackageRecord, CoreError>>,
    },
    MarkPackageExtracted {
        id: u64,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    DeletePackage {
        id: u64,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    },
    InsertLinkGrabberItem {
        item: Box<LinkGrabberItemRecord>,
        reply: oneshot::Sender<Result<u64, CoreError>>,
    },
    SetLinkGrabberUrlBlob {
        id: u64,
        url_blob: Option<Vec<u8>>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    ListLinkGrabberItems {
        reply: oneshot::Sender<Result<Vec<LinkGrabberItemRecord>, CoreError>>,
    },
    UpdateLinkGrabberProbe {
        id: u64,
        availability: crate::linkgrabber::LinkAvailability,
        total_bytes: Option<u64>,
        mime_type: Option<String>,
        filename: Option<String>,
        is_duplicate: bool,
        duplicate_download_id: Option<u64>,
        error_message: Option<String>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    UpdateLinkGrabberRules {
        id: u64,
        package_name: String,
        target_category: Option<String>,
        target_dir: Option<String>,
        target_queue_id: Option<u64>,
        target_priority: Option<i32>,
        auto_extract: bool,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    SetLinkGrabberSelected {
        ids: Vec<u64>,
        selected: bool,
        reply: oneshot::Sender<Result<u64, CoreError>>,
    },
    DeleteLinkGrabberItems {
        ids: Vec<u64>,
        offline_only: bool,
        reply: oneshot::Sender<Result<u64, CoreError>>,
    },
    ClearLinkGrabber {
        reply: oneshot::Sender<Result<u64, CoreError>>,
    },
    ListPackagizerRules {
        reply: oneshot::Sender<Result<Vec<crate::packagizer::PackagizerRuleRecord>, CoreError>>,
    },
    UpsertPackagizerRule {
        rule: Box<crate::packagizer::PackagizerRuleRecord>,
        reply: oneshot::Sender<Result<crate::packagizer::PackagizerRuleRecord, CoreError>>,
    },
    DeletePackagizerRule {
        id: u64,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    },
    ListQueues {
        reply: oneshot::Sender<Result<Vec<QueueRecord>, CoreError>>,
    },
    UpsertQueue {
        id: Option<u64>,
        name: String,
        max_concurrent: u32,
        speed_limit_bps: u64,
        enabled: bool,
        post_action: Option<PostAction>,
        reply: oneshot::Sender<Result<QueueRecord, CoreError>>,
    },
    DeleteQueue {
        id: u64,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    },
    ListSchedules {
        reply: oneshot::Sender<Result<Vec<ScheduleRecord>, CoreError>>,
    },
    UpsertSchedule {
        id: Option<u64>,
        queue_id: Option<u64>,
        name: String,
        enabled: bool,
        start_minute: u16,
        end_minute: u16,
        days_mask: u8,
        speed_limit_bps: u64,
        action_on_start: ScheduleStartAction,
        action_on_end: ScheduleEndAction,
        reply: oneshot::Sender<Result<ScheduleRecord, CoreError>>,
    },
    DeleteSchedule {
        id: u64,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    },
    ListCategories {
        reply: oneshot::Sender<Result<Vec<CategoryRecord>, CoreError>>,
    },
    UpsertCategory {
        category: CategoryRecord,
        reply: oneshot::Sender<Result<CategoryRecord, CoreError>>,
    },
    DeleteCategory {
        name: String,
        reply: oneshot::Sender<Result<bool, CoreError>>,
    },
    ListQueueDownloadIds {
        queue_id: u64,
        states: Vec<DownloadState>,
        reply: oneshot::Sender<Result<Vec<u64>, CoreError>>,
    },
    Shutdown,
}

/// Thread-safe handle to the dedicated `afflux-db` SQLite OS thread.
///
/// Holds the exclusive `afflux.lock` OS lock file for the entire lifetime of the handle.
#[derive(Clone)]
pub struct Database {
    tx: Sender<DbCmd>,
    _lock: std::sync::Arc<LockGuard>,
}

struct LockGuard {
    _file: File,
    _thread: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Database {
    /// Acquires `afflux.lock` exclusively, opens/migrates `afflux.db`, and spawns `afflux-db`.
    pub fn open(dir: &Path, durability: DbDurability) -> Result<Self, CoreError> {
        std::fs::create_dir_all(dir)?;
        let lock_path = dir.join("afflux.lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file
            .try_lock()
            .map_err(|_| CoreError::EngineLocked(lock_path.display().to_string()))?;

        let db_path = dir.join("afflux.db");
        let conn = open_and_migrate(&db_path, durability)?;

        let (tx, rx) = mpsc::channel::<DbCmd>();
        let handle = std::thread::Builder::new()
            .name("afflux-db".into())
            .spawn(move || db_loop(conn, rx))
            .map_err(|e| CoreError::Internal(format!("failed to spawn afflux-db thread: {e}")))?;

        Ok(Self {
            tx,
            _lock: std::sync::Arc::new(LockGuard {
                _file: lock_file,
                _thread: std::sync::Mutex::new(Some(handle)),
            }),
        })
    }

    pub async fn insert_download(&self, row: NewDownloadRow) -> Result<u64, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::InsertDownload {
                row: Box::new(row),
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn set_auth_blob(
        &self,
        id: u64,
        auth_blob: Option<Vec<u8>>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetAuthBlob {
                id,
                auth_blob,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn get_download(&self, id: u64) -> Result<Option<DownloadRecord>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::GetDownload { id, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_downloads(
        &self,
        cursor: Option<u64>,
        limit: u32,
        filter: Option<DownloadState>,
    ) -> Result<(Vec<DownloadRecord>, Option<u64>), CoreError> {
        self.list_downloads_filtered(cursor, limit, filter, None, None, None)
            .await
    }

    pub async fn list_downloads_filtered(
        &self,
        cursor: Option<u64>,
        limit: u32,
        filter: Option<DownloadState>,
        category: Option<String>,
        queue_id: Option<u64>,
        search: Option<String>,
    ) -> Result<(Vec<DownloadRecord>, Option<u64>), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListDownloads {
                cursor,
                limit: limit.clamp(1, 200),
                filter,
                category,
                queue_id,
                search,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn delete_download(&self, id: u64) -> Result<bool, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteDownload { id, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn set_overlap_verified(&self, id: u64, verified: bool) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetOverlapVerified {
                id,
                verified,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_resumable_ids(&self) -> Result<Vec<u64>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListResumableIds { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_adaptive_ids(&self, include_paused: bool) -> Result<Vec<u64>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListAdaptiveIds {
                include_paused,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn fail_interrupted_adaptive(&self) -> Result<u64, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::FailInterruptedAdaptive { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn update_progress(
        &self,
        id: u64,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateProgress {
                id,
                downloaded_bytes,
                total_bytes,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn save_probe_and_segments(
        &self,
        update: ProbeMetadataUpdate,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SaveProbeAndSegments {
                update: Box::new(update),
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn checkpoint_segments(
        &self,
        id: u64,
        downloaded_bytes: u64,
        segments: Vec<SegmentRecord>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::CheckpointSegments {
                id,
                downloaded_bytes,
                segments,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn set_state(
        &self,
        id: u64,
        state: DownloadState,
        error_code: Option<ErrorCode>,
        error_message: Option<String>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetState {
                id,
                state,
                error_code,
                error_message,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn update_filename_and_category(
        &self,
        id: u64,
        filename: String,
        category: String,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateMetadata {
                id,
                filename,
                category,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn promote_to_http(
        &self,
        id: u64,
        sanitized_url: String,
        host: String,
        filename: String,
        category: String,
        has_auth_data: bool,
        auth_blob: Option<Vec<u8>>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::PromoteToHttp {
                id,
                sanitized_url,
                host,
                filename,
                category,
                has_auth_data,
                auth_blob,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn mark_completed(
        &self,
        id: u64,
        final_path: String,
        total_bytes: u64,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::MarkCompleted {
                id,
                final_path,
                total_bytes,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn update_refreshed_link(
        &self,
        update: RefreshValidatorsUpdate,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateRefreshedLink {
                update: Box::new(update),
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn schema_version(&self) -> Result<u32, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SchemaVersion { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn find_duplicate_by_url(
        &self,
        sanitized_url: String,
    ) -> Result<Option<DuplicateMatch>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::FindDuplicateByUrl {
                sanitized_url,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn set_download_queue(&self, id: u64, queue_id: u64) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetDownloadQueue {
                id,
                queue_id,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn set_download_package(
        &self,
        id: u64,
        package_id: Option<u64>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetDownloadPackage {
                id,
                package_id,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_packages(&self) -> Result<Vec<PackageRecord>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListPackages { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn upsert_package(
        &self,
        id: Option<u64>,
        name: String,
        output_dir: Option<String>,
        category: Option<String>,
        queue_id: Option<u64>,
        auto_extract: bool,
    ) -> Result<PackageRecord, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertPackage {
                id,
                name,
                output_dir,
                category,
                queue_id,
                auto_extract,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn mark_package_extracted(&self, id: u64) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::MarkPackageExtracted { id, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn delete_package(&self, id: u64) -> Result<bool, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeletePackage { id, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn insert_link_grabber_item(
        &self,
        item: LinkGrabberItemRecord,
    ) -> Result<u64, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::InsertLinkGrabberItem {
                item: Box::new(item),
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn set_link_grabber_url_blob(
        &self,
        id: u64,
        url_blob: Option<Vec<u8>>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetLinkGrabberUrlBlob {
                id,
                url_blob,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_link_grabber_items(&self) -> Result<Vec<LinkGrabberItemRecord>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListLinkGrabberItems { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_link_grabber_probe(
        &self,
        id: u64,
        availability: crate::linkgrabber::LinkAvailability,
        total_bytes: Option<u64>,
        mime_type: Option<String>,
        filename: Option<String>,
        is_duplicate: bool,
        duplicate_download_id: Option<u64>,
        error_message: Option<String>,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateLinkGrabberProbe {
                id,
                availability,
                total_bytes,
                mime_type,
                filename,
                is_duplicate,
                duplicate_download_id,
                error_message,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_link_grabber_rules(
        &self,
        id: u64,
        package_name: String,
        target_category: Option<String>,
        target_dir: Option<String>,
        target_queue_id: Option<u64>,
        target_priority: Option<i32>,
        auto_extract: bool,
    ) -> Result<(), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateLinkGrabberRules {
                id,
                package_name,
                target_category,
                target_dir,
                target_queue_id,
                target_priority,
                auto_extract,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn set_link_grabber_selected(
        &self,
        ids: Vec<u64>,
        selected: bool,
    ) -> Result<u64, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetLinkGrabberSelected {
                ids,
                selected,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn delete_link_grabber_items(
        &self,
        ids: Vec<u64>,
        offline_only: bool,
    ) -> Result<u64, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteLinkGrabberItems {
                ids,
                offline_only,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn clear_link_grabber(&self) -> Result<u64, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ClearLinkGrabber { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_packagizer_rules(
        &self,
    ) -> Result<Vec<crate::packagizer::PackagizerRuleRecord>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListPackagizerRules { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn upsert_packagizer_rule(
        &self,
        rule: crate::packagizer::PackagizerRuleRecord,
    ) -> Result<crate::packagizer::PackagizerRuleRecord, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertPackagizerRule {
                rule: Box::new(rule),
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn delete_packagizer_rule(&self, id: u64) -> Result<bool, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeletePackagizerRule { id, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_queues(&self) -> Result<Vec<QueueRecord>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListQueues { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn upsert_queue(
        &self,
        id: Option<u64>,
        name: String,
        max_concurrent: u32,
        speed_limit_bps: u64,
        enabled: bool,
        post_action: Option<PostAction>,
    ) -> Result<QueueRecord, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertQueue {
                id,
                name,
                max_concurrent,
                speed_limit_bps,
                enabled,
                post_action,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn delete_queue(&self, id: u64) -> Result<bool, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteQueue { id, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_schedules(&self) -> Result<Vec<ScheduleRecord>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListSchedules { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_schedule(
        &self,
        id: Option<u64>,
        queue_id: Option<u64>,
        name: String,
        enabled: bool,
        start_minute: u16,
        end_minute: u16,
        days_mask: u8,
        speed_limit_bps: u64,
        action_on_start: ScheduleStartAction,
        action_on_end: ScheduleEndAction,
    ) -> Result<ScheduleRecord, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertSchedule {
                id,
                queue_id,
                name,
                enabled,
                start_minute,
                end_minute,
                days_mask,
                speed_limit_bps,
                action_on_start,
                action_on_end,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn delete_schedule(&self, id: u64) -> Result<bool, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteSchedule { id, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_categories(&self) -> Result<Vec<CategoryRecord>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListCategories { reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn upsert_category(
        &self,
        category: CategoryRecord,
    ) -> Result<CategoryRecord, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertCategory { category, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn delete_category(&self, name: String) -> Result<bool, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteCategory { name, reply })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub async fn list_queue_download_ids(
        &self,
        queue_id: u64,
        states: Vec<DownloadState>,
    ) -> Result<Vec<u64>, CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListQueueDownloadIds {
                queue_id,
                states,
                reply,
            })
            .map_err(|_| CoreError::Database("afflux-db thread stopped".into()))?;
        rx.await
            .map_err(|_| CoreError::Database("afflux-db dropped reply".into()))?
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(DbCmd::Shutdown);
        if let Ok(mut guard) = self._lock._thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self._thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn open_and_migrate(path: &Path, durability: DbDurability) -> Result<Connection, CoreError> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    let sync_mode = match durability {
        DbDurability::Normal => "NORMAL",
        DbDurability::Full => "FULL",
    };
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = {sync_mode};
         PRAGMA foreign_keys = ON;"
    ))?;

    migrate_connection(&conn)?;
    Ok(conn)
}

const V5_EXTRA_TABLES_AND_SEEDS: &str = "
CREATE TABLE IF NOT EXISTS queues (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    max_concurrent INTEGER NOT NULL DEFAULT 3,
    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    post_action TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS schedules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    queue_id INTEGER REFERENCES queues(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    start_minute INTEGER NOT NULL,
    end_minute INTEGER NOT NULL,
    days_mask INTEGER NOT NULL DEFAULT 127,
    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
    action_on_start TEXT NOT NULL DEFAULT 'resume',
    action_on_end TEXT NOT NULL DEFAULT 'pause',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS categories (
    name TEXT PRIMARY KEY,
    output_dir TEXT,
    extensions TEXT NOT NULL DEFAULT '',
    queue_id INTEGER REFERENCES queues(id) ON DELETE SET NULL
);
INSERT OR IGNORE INTO queues (id, name, max_concurrent, speed_limit_bps, enabled, created_at_ms, updated_at_ms)
    VALUES (1, 'Main Queue', 3, 0, 1, 0, 0);
INSERT OR IGNORE INTO categories (name, output_dir, extensions, queue_id) VALUES
    ('Compressed', NULL, 'zip,rar,7z,tar,gz,xz,bz2,zst', 1),
    ('Videos', NULL, 'mp4,mkv,webm,mov,avi,m4v,flv,ts', 1),
    ('Music', NULL, 'mp3,flac,aac,ogg,opus,m4a,wav', 1),
    ('Documents', NULL, 'pdf,doc,docx,xls,xlsx,ppt,pptx,txt,md,csv,epub', 1),
    ('Programs', NULL, 'exe,msi,deb,rpm,appimage,dmg,pkg,apk,iso', 1),
    ('Images', NULL, 'png,jpg,jpeg,webp,gif,svg,bmp,avif', 1),
    ('Other', NULL, '', 1);
";

const V6_EXTRA_TABLES: &str = "
CREATE TABLE IF NOT EXISTS packages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    output_dir TEXT,
    category TEXT,
    queue_id INTEGER REFERENCES queues(id) ON DELETE SET NULL,
    auto_extract INTEGER NOT NULL DEFAULT 0,
    archive_extracted INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS link_grabber_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sanitized_url TEXT NOT NULL,
    host TEXT NOT NULL,
    filename TEXT NOT NULL,
    package_name TEXT NOT NULL,
    availability TEXT NOT NULL DEFAULT 'unknown',
    total_bytes INTEGER,
    mime_type TEXT,
    is_duplicate INTEGER NOT NULL DEFAULT 0,
    duplicate_download_id INTEGER,
    auto_extract INTEGER NOT NULL DEFAULT 0,
    target_category TEXT,
    target_dir TEXT,
    target_queue_id INTEGER,
    target_priority INTEGER,
    selected INTEGER NOT NULL DEFAULT 1,
    error_message TEXT,
    url_blob BLOB,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS packagizer_rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 0,
    host_pattern TEXT,
    glob_pattern TEXT,
    extension TEXT,
    mime_prefix TEXT,
    min_size_bytes INTEGER,
    target_category TEXT,
    target_dir TEXT,
    target_queue_id INTEGER,
    target_priority INTEGER,
    auto_extract INTEGER NOT NULL DEFAULT 0,
    package_template TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_downloads_package ON downloads(package_id);
CREATE INDEX IF NOT EXISTS idx_grabber_package ON link_grabber_items(package_name);
";

fn migrate_connection(conn: &Connection) -> Result<(), CoreError> {
    let version: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(CoreError::SchemaTooNew {
            found: version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if version == 0 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS downloads (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                url TEXT NOT NULL,
                host TEXT NOT NULL,
                filename TEXT NOT NULL,
                filename_locked INTEGER NOT NULL DEFAULT 0,
                output_dir TEXT NOT NULL,
                final_path TEXT,
                part_path TEXT,
                category TEXT NOT NULL,
                conflict_mode TEXT NOT NULL,
                state TEXT NOT NULL,
                total_bytes INTEGER,
                downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                supports_range INTEGER NOT NULL DEFAULT 0,
                connections INTEGER NOT NULL DEFAULT 4,
                priority INTEGER NOT NULL DEFAULT 0,
                etag TEXT,
                last_modified TEXT,
                server_date TEXT,
                expected_checksum TEXT,
                error_code TEXT,
                error_message TEXT,
                speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                auth_blob BLOB,
                has_auth_data INTEGER NOT NULL DEFAULT 0,
                source_kind TEXT NOT NULL DEFAULT 'http',
                overlap_verified INTEGER NOT NULL DEFAULT 0,
                queue_id INTEGER NOT NULL DEFAULT 1,
                post_action TEXT,
                package_id INTEGER,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS segments (
                download_id INTEGER NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                idx INTEGER NOT NULL,
                start_offset INTEGER NOT NULL,
                end_offset INTEGER,
                downloaded INTEGER NOT NULL DEFAULT 0,
                completed INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (download_id, idx)
            );
            CREATE INDEX IF NOT EXISTS idx_downloads_state ON downloads(state);
            {V5_EXTRA_TABLES_AND_SEEDS}
            {V6_EXTRA_TABLES}
            CREATE INDEX IF NOT EXISTS idx_downloads_queue_state ON downloads(queue_id, state);
            CREATE INDEX IF NOT EXISTS idx_downloads_url ON downloads(url);
            PRAGMA user_version = 6;"
        ))?;
        tx.commit()?;
    } else if version == 1 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(&format!(
            "ALTER TABLE downloads ADD COLUMN has_auth_data INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE downloads ADD COLUMN source_kind TEXT NOT NULL DEFAULT 'http';
             ALTER TABLE downloads ADD COLUMN overlap_verified INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE downloads ADD COLUMN queue_id INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE downloads ADD COLUMN post_action TEXT;
             ALTER TABLE downloads ADD COLUMN package_id INTEGER;
             {V5_EXTRA_TABLES_AND_SEEDS}
             {V6_EXTRA_TABLES}
             CREATE INDEX IF NOT EXISTS idx_downloads_queue_state ON downloads(queue_id, state);
             CREATE INDEX IF NOT EXISTS idx_downloads_url ON downloads(url);
             PRAGMA user_version = 6;"
        ))?;
        tx.commit()?;
    } else if version == 2 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(&format!(
            "ALTER TABLE downloads ADD COLUMN source_kind TEXT NOT NULL DEFAULT 'http';
             ALTER TABLE downloads ADD COLUMN overlap_verified INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE downloads ADD COLUMN queue_id INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE downloads ADD COLUMN post_action TEXT;
             ALTER TABLE downloads ADD COLUMN package_id INTEGER;
             {V5_EXTRA_TABLES_AND_SEEDS}
             {V6_EXTRA_TABLES}
             CREATE INDEX IF NOT EXISTS idx_downloads_queue_state ON downloads(queue_id, state);
             CREATE INDEX IF NOT EXISTS idx_downloads_url ON downloads(url);
             PRAGMA user_version = 6;"
        ))?;
        tx.commit()?;
    } else if version == 3 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(&format!(
            "ALTER TABLE downloads ADD COLUMN overlap_verified INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE downloads ADD COLUMN queue_id INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE downloads ADD COLUMN post_action TEXT;
             ALTER TABLE downloads ADD COLUMN package_id INTEGER;
             {V5_EXTRA_TABLES_AND_SEEDS}
             {V6_EXTRA_TABLES}
             CREATE INDEX IF NOT EXISTS idx_downloads_queue_state ON downloads(queue_id, state);
             CREATE INDEX IF NOT EXISTS idx_downloads_url ON downloads(url);
             PRAGMA user_version = 6;"
        ))?;
        tx.commit()?;
    } else if version == 4 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(&format!(
            "ALTER TABLE downloads ADD COLUMN queue_id INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE downloads ADD COLUMN post_action TEXT;
             ALTER TABLE downloads ADD COLUMN package_id INTEGER;
             {V5_EXTRA_TABLES_AND_SEEDS}
             {V6_EXTRA_TABLES}
             CREATE INDEX IF NOT EXISTS idx_downloads_queue_state ON downloads(queue_id, state);
             CREATE INDEX IF NOT EXISTS idx_downloads_url ON downloads(url);
             PRAGMA user_version = 6;"
        ))?;
        tx.commit()?;
    } else if version == 5 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(&format!(
            "ALTER TABLE downloads ADD COLUMN package_id INTEGER;
             {V6_EXTRA_TABLES}
             PRAGMA user_version = 6;"
        ))?;
        tx.commit()?;
    }
    Ok(())
}

fn db_loop(mut conn: Connection, rx: mpsc::Receiver<DbCmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            DbCmd::InsertDownload { row, reply } => {
                let _ = reply.send(exec_insert(&conn, &row));
            }
            DbCmd::SetAuthBlob {
                id,
                auth_blob,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads SET auth_blob = ?1, updated_at_ms = ?2 WHERE id = ?3",
                        params![auth_blob, now_ms(), id as i64],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::GetDownload { id, reply } => {
                let _ = reply.send(exec_get(&conn, id));
            }
            DbCmd::ListDownloads {
                cursor,
                limit,
                filter,
                category,
                queue_id,
                search,
                reply,
            } => {
                let _ = reply.send(exec_list(
                    &conn,
                    cursor,
                    limit,
                    filter,
                    category.as_deref(),
                    queue_id,
                    search.as_deref(),
                ));
            }
            DbCmd::DeleteDownload { id, reply } => {
                let _ = reply.send(
                    conn.execute("DELETE FROM downloads WHERE id = ?1", [id as i64])
                        .map(|n| n > 0)
                        .map_err(CoreError::from),
                );
            }
            DbCmd::SetOverlapVerified {
                id,
                verified,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads SET overlap_verified = ?1, updated_at_ms = ?2 WHERE id = ?3",
                        params![i64::from(verified), now_ms(), id as i64],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::ListResumableIds { reply } => {
                let _ = reply.send(exec_list_resumable(&conn));
            }
            DbCmd::ListAdaptiveIds {
                include_paused,
                reply,
            } => {
                let _ = reply.send(exec_list_adaptive(&conn, include_paused));
            }
            DbCmd::FailInterruptedAdaptive { reply } => {
                let err_code = serde_json::to_string(&ErrorCode::Internal).ok();
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads
                         SET state = 'failed', error_code = ?1, error_message = ?2, updated_at_ms = ?3
                         WHERE source_kind = 'adaptive' AND state IN ('queued', 'probing', 'downloading')",
                        params![
                            err_code,
                            "Adaptive download interrupted before mux completed",
                            now_ms()
                        ],
                    )
                    .map(|n| n as u64)
                    .map_err(CoreError::from),
                );
            }
            DbCmd::UpdateProgress {
                id,
                downloaded_bytes,
                total_bytes,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads SET downloaded_bytes = ?1, total_bytes = ?2, updated_at_ms = ?3 WHERE id = ?4",
                        params![
                            downloaded_bytes as i64,
                            total_bytes.map(|v| v as i64),
                            now_ms(),
                            id as i64
                        ],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::SaveProbeAndSegments { update, reply } => {
                let _ = reply.send(exec_save_probe(&mut conn, &update));
            }
            DbCmd::CheckpointSegments {
                id,
                downloaded_bytes,
                segments,
                reply,
            } => {
                let _ = reply.send(exec_checkpoint(&mut conn, id, downloaded_bytes, &segments));
            }
            DbCmd::SetState {
                id,
                state,
                error_code,
                error_message,
                reply,
            } => {
                let code_json = error_code.and_then(|c| serde_json::to_string(&c).ok());
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads SET state = ?1, error_code = ?2, error_message = ?3, updated_at_ms = ?4 WHERE id = ?5",
                        params![state.as_str(), code_json, error_message, now_ms(), id as i64],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::UpdateMetadata {
                id,
                filename,
                category,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads SET filename = ?1, category = ?2, updated_at_ms = ?3 WHERE id = ?4",
                        params![filename, category, now_ms(), id as i64],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::PromoteToHttp {
                id,
                sanitized_url,
                host,
                filename,
                category,
                has_auth_data,
                auth_blob,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads SET url = ?1, host = ?2, filename = ?3, category = ?4, \
                         source_kind = 'http', has_auth_data = ?5, auth_blob = ?6, \
                         state = 'queued', error_code = NULL, error_message = NULL, updated_at_ms = ?7 \
                         WHERE id = ?8",
                        params![
                            sanitized_url,
                            host,
                            filename,
                            category,
                            i64::from(has_auth_data),
                            auth_blob,
                            now_ms(),
                            id as i64
                        ],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::MarkCompleted {
                id,
                final_path,
                total_bytes,
                reply,
            } => {
                let _ = reply.send(exec_mark_completed(&mut conn, id, &final_path, total_bytes));
            }
            DbCmd::UpdateRefreshedLink { update, reply } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads
                         SET url = ?1, host = ?2, auth_blob = ?3, has_auth_data = ?4, etag = ?5, last_modified = ?6, server_date = ?7, updated_at_ms = ?8
                         WHERE id = ?9",
                        params![
                            crate::redact::sanitize_url_for_storage(&update.sanitized_url),
                            update.host,
                            update.auth_blob,
                            i64::from(update.has_auth_data),
                            update.etag,
                            update.last_modified,
                            update.server_date,
                            now_ms(),
                            update.id as i64
                        ],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::SchemaVersion { reply } => {
                let _ = reply.send(
                    conn.query_row("PRAGMA user_version;", [], |r| r.get::<_, u32>(0))
                        .map_err(CoreError::from),
                );
            }
            DbCmd::FindDuplicateByUrl {
                sanitized_url,
                reply,
            } => {
                let _ = reply.send(exec_find_duplicate(&conn, &sanitized_url));
            }
            DbCmd::SetDownloadQueue {
                id,
                queue_id,
                reply,
            } => {
                let _ = reply.send(exec_set_download_queue(&conn, id, queue_id));
            }
            DbCmd::ListQueues { reply } => {
                let _ = reply.send(exec_list_queues(&conn));
            }
            DbCmd::UpsertQueue {
                id,
                name,
                max_concurrent,
                speed_limit_bps,
                enabled,
                post_action,
                reply,
            } => {
                let _ = reply.send(exec_upsert_queue(
                    &conn,
                    id,
                    &name,
                    max_concurrent,
                    speed_limit_bps,
                    enabled,
                    post_action.as_ref(),
                ));
            }
            DbCmd::DeleteQueue { id, reply } => {
                let _ = reply.send(exec_delete_queue(&mut conn, id));
            }
            DbCmd::ListSchedules { reply } => {
                let _ = reply.send(exec_list_schedules(&conn));
            }
            DbCmd::UpsertSchedule {
                id,
                queue_id,
                name,
                enabled,
                start_minute,
                end_minute,
                days_mask,
                speed_limit_bps,
                action_on_start,
                action_on_end,
                reply,
            } => {
                let _ = reply.send(exec_upsert_schedule(
                    &conn,
                    id,
                    queue_id,
                    &name,
                    enabled,
                    start_minute,
                    end_minute,
                    days_mask,
                    speed_limit_bps,
                    action_on_start,
                    action_on_end,
                ));
            }
            DbCmd::DeleteSchedule { id, reply } => {
                let _ = reply.send(
                    conn.execute("DELETE FROM schedules WHERE id = ?1", [id as i64])
                        .map(|n| n > 0)
                        .map_err(CoreError::from),
                );
            }
            DbCmd::ListCategories { reply } => {
                let _ = reply.send(exec_list_categories(&conn));
            }
            DbCmd::UpsertCategory { category, reply } => {
                let _ = reply.send(exec_upsert_category(&conn, &category));
            }
            DbCmd::DeleteCategory { name, reply } => {
                let _ = reply.send(exec_delete_category(&conn, &name));
            }
            DbCmd::ListQueueDownloadIds {
                queue_id,
                states,
                reply,
            } => {
                let _ = reply.send(exec_list_queue_download_ids(&conn, queue_id, &states));
            }
            DbCmd::SetDownloadPackage {
                id,
                package_id,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE downloads SET package_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                        params![package_id.map(|v| v as i64), now_ms(), id as i64],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::ListPackages { reply } => {
                let _ = reply.send(exec_list_packages(&conn));
            }
            DbCmd::UpsertPackage {
                id,
                name,
                output_dir,
                category,
                queue_id,
                auto_extract,
                reply,
            } => {
                let _ = reply.send(exec_upsert_package(
                    &conn,
                    id,
                    &name,
                    output_dir.as_deref(),
                    category.as_deref(),
                    queue_id,
                    auto_extract,
                ));
            }
            DbCmd::MarkPackageExtracted { id, reply } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE packages SET archive_extracted = 1, updated_at_ms = ?1 WHERE id = ?2",
                        params![now_ms(), id as i64],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::DeletePackage { id, reply } => {
                let _ = reply.send(exec_delete_package(&conn, id));
            }
            DbCmd::InsertLinkGrabberItem { item, reply } => {
                let _ = reply.send(exec_insert_grabber_item(&conn, &item));
            }
            DbCmd::SetLinkGrabberUrlBlob {
                id,
                url_blob,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE link_grabber_items SET url_blob = ?1, updated_at_ms = ?2 WHERE id = ?3",
                        params![url_blob, now_ms(), id as i64],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::ListLinkGrabberItems { reply } => {
                let _ = reply.send(exec_list_grabber_items(&conn));
            }
            DbCmd::UpdateLinkGrabberProbe {
                id,
                availability,
                total_bytes,
                mime_type,
                filename,
                is_duplicate,
                duplicate_download_id,
                error_message,
                reply,
            } => {
                let _ = reply.send(exec_update_grabber_probe(
                    &conn,
                    id,
                    availability,
                    total_bytes,
                    mime_type.as_deref(),
                    filename.as_deref(),
                    is_duplicate,
                    duplicate_download_id,
                    error_message.as_deref(),
                ));
            }
            DbCmd::UpdateLinkGrabberRules {
                id,
                package_name,
                target_category,
                target_dir,
                target_queue_id,
                target_priority,
                auto_extract,
                reply,
            } => {
                let _ = reply.send(
                    conn.execute(
                        "UPDATE link_grabber_items
                         SET package_name = ?1, target_category = ?2, target_dir = ?3,
                             target_queue_id = ?4, target_priority = ?5, auto_extract = ?6,
                             updated_at_ms = ?7
                         WHERE id = ?8",
                        params![
                            package_name,
                            target_category,
                            target_dir,
                            target_queue_id.map(|v| v as i64),
                            target_priority,
                            i64::from(auto_extract),
                            now_ms(),
                            id as i64
                        ],
                    )
                    .map(|_| ())
                    .map_err(CoreError::from),
                );
            }
            DbCmd::SetLinkGrabberSelected {
                ids,
                selected,
                reply,
            } => {
                let _ = reply.send(exec_set_grabber_selected(&conn, &ids, selected));
            }
            DbCmd::DeleteLinkGrabberItems {
                ids,
                offline_only,
                reply,
            } => {
                let _ = reply.send(exec_delete_grabber_items(&conn, &ids, offline_only));
            }
            DbCmd::ClearLinkGrabber { reply } => {
                let _ = reply.send(
                    conn.execute("DELETE FROM link_grabber_items", [])
                        .map(|n| n as u64)
                        .map_err(CoreError::from),
                );
            }
            DbCmd::ListPackagizerRules { reply } => {
                let _ = reply.send(exec_list_packagizer_rules(&conn));
            }
            DbCmd::UpsertPackagizerRule { rule, reply } => {
                let _ = reply.send(exec_upsert_packagizer_rule(&conn, &rule));
            }
            DbCmd::DeletePackagizerRule { id, reply } => {
                let _ = reply.send(
                    conn.execute("DELETE FROM packagizer_rules WHERE id = ?1", [id as i64])
                        .map(|n| n > 0)
                        .map_err(CoreError::from),
                );
            }
            DbCmd::Shutdown => break,
        }
    }
}

fn exec_list_packages(conn: &Connection) -> Result<Vec<PackageRecord>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, output_dir, category, queue_id, auto_extract, archive_extracted,
                created_at_ms, updated_at_ms
         FROM packages ORDER BY id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(PackageRecord {
            id: r.get::<_, i64>(0)? as u64,
            name: r.get(1)?,
            output_dir: r.get(2)?,
            category: r.get(3)?,
            queue_id: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
            auto_extract: r.get::<_, i64>(5)? != 0,
            archive_extracted: r.get::<_, i64>(6)? != 0,
            created_at_ms: r.get(7)?,
            updated_at_ms: r.get(8)?,
        })
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

fn exec_upsert_package(
    conn: &Connection,
    id: Option<u64>,
    name: &str,
    output_dir: Option<&str>,
    category: Option<&str>,
    queue_id: Option<u64>,
    auto_extract: bool,
) -> Result<PackageRecord, CoreError> {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return Err(CoreError::InvalidRequest("package name is required".into()));
    }
    let ts = now_ms();
    let pkg_id = if let Some(existing_id) = id {
        let updated = conn.execute(
            "UPDATE packages SET name = ?1, output_dir = ?2, category = ?3, queue_id = ?4,
                    auto_extract = ?5, updated_at_ms = ?6
             WHERE id = ?7",
            params![
                clean_name,
                output_dir,
                category,
                queue_id.map(|v| v as i64),
                i64::from(auto_extract),
                ts,
                existing_id as i64
            ],
        )?;
        if updated == 0 {
            return Err(CoreError::NotFound(existing_id));
        }
        existing_id
    } else {
        conn.execute(
            "INSERT INTO packages (name, output_dir, category, queue_id, auto_extract, archive_extracted,
                                   created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)",
            params![
                clean_name,
                output_dir,
                category,
                queue_id.map(|v| v as i64),
                i64::from(auto_extract),
                ts
            ],
        )?;
        conn.last_insert_rowid() as u64
    };
    exec_list_packages(conn)?
        .into_iter()
        .find(|p| p.id == pkg_id)
        .ok_or(CoreError::NotFound(pkg_id))
}

fn exec_delete_package(conn: &Connection, id: u64) -> Result<bool, CoreError> {
    let _ = conn.execute(
        "UPDATE downloads SET package_id = NULL WHERE package_id = ?1",
        [id as i64],
    );
    Ok(conn.execute("DELETE FROM packages WHERE id = ?1", [id as i64])? > 0)
}

fn exec_insert_grabber_item(
    conn: &Connection,
    item: &LinkGrabberItemRecord,
) -> Result<u64, CoreError> {
    let ts = now_ms();
    conn.execute(
        "INSERT INTO link_grabber_items (
            sanitized_url, host, filename, package_name, availability, total_bytes, mime_type,
            is_duplicate, duplicate_download_id, auto_extract, target_category, target_dir,
            target_queue_id, target_priority, selected, error_message, url_blob,
            created_at_ms, updated_at_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)",
        params![
            crate::redact::sanitize_url_for_storage(&item.sanitized_url),
            item.host,
            item.filename,
            item.package_name,
            item.availability.as_str(),
            item.total_bytes.map(|v| v as i64),
            item.mime_type,
            i64::from(item.is_duplicate),
            item.duplicate_download_id.map(|v| v as i64),
            i64::from(item.auto_extract),
            item.target_category,
            item.target_dir,
            item.target_queue_id.map(|v| v as i64),
            item.target_priority,
            i64::from(item.selected),
            item.error_message,
            item.url_blob,
            ts
        ],
    )?;
    Ok(conn.last_insert_rowid() as u64)
}

fn exec_list_grabber_items(conn: &Connection) -> Result<Vec<LinkGrabberItemRecord>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, sanitized_url, host, filename, package_name, availability, total_bytes,
                mime_type, is_duplicate, duplicate_download_id, auto_extract, target_category,
                target_dir, target_queue_id, target_priority, selected, error_message, url_blob,
                created_at_ms, updated_at_ms
         FROM link_grabber_items ORDER BY package_name ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(LinkGrabberItemRecord {
            id: r.get::<_, i64>(0)? as u64,
            sanitized_url: r.get(1)?,
            host: r.get(2)?,
            filename: r.get(3)?,
            package_name: r.get(4)?,
            availability: crate::linkgrabber::LinkAvailability::parse(&r.get::<_, String>(5)?),
            total_bytes: r.get::<_, Option<i64>>(6)?.map(|v| v as u64),
            mime_type: r.get(7)?,
            is_duplicate: r.get::<_, i64>(8)? != 0,
            duplicate_download_id: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
            auto_extract: r.get::<_, i64>(10)? != 0,
            target_category: r.get(11)?,
            target_dir: r.get(12)?,
            target_queue_id: r.get::<_, Option<i64>>(13)?.map(|v| v as u64),
            target_priority: r.get(14)?,
            selected: r.get::<_, i64>(15)? != 0,
            error_message: r.get(16)?,
            url_blob: r.get(17)?,
            created_at_ms: r.get(18)?,
            updated_at_ms: r.get(19)?,
        })
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn exec_update_grabber_probe(
    conn: &Connection,
    id: u64,
    availability: crate::linkgrabber::LinkAvailability,
    total_bytes: Option<u64>,
    mime_type: Option<&str>,
    filename: Option<&str>,
    is_duplicate: bool,
    duplicate_download_id: Option<u64>,
    error_message: Option<&str>,
) -> Result<(), CoreError> {
    let ts = now_ms();
    if availability == crate::linkgrabber::LinkAvailability::Offline {
        conn.execute(
            "UPDATE link_grabber_items
             SET availability = ?1,
                 total_bytes = NULL,
                 mime_type = NULL,
                 is_duplicate = ?2,
                 duplicate_download_id = ?3,
                 error_message = ?4,
                 updated_at_ms = ?5
             WHERE id = ?6",
            params![
                availability.as_str(),
                i64::from(is_duplicate),
                duplicate_download_id.map(|v| v as i64),
                error_message,
                ts,
                id as i64
            ],
        )?;
    } else {
        conn.execute(
            "UPDATE link_grabber_items
             SET availability = ?1,
                 total_bytes = ?2,
                 mime_type = ?3,
                 filename = COALESCE(?4, filename),
                 is_duplicate = ?5,
                 duplicate_download_id = ?6,
                 error_message = ?7,
                 updated_at_ms = ?8
             WHERE id = ?9",
            params![
                availability.as_str(),
                total_bytes.map(|v| v as i64),
                mime_type,
                filename,
                i64::from(is_duplicate),
                duplicate_download_id.map(|v| v as i64),
                error_message,
                ts,
                id as i64
            ],
        )?;
    }
    Ok(())
}

fn exec_set_grabber_selected(
    conn: &Connection,
    ids: &[u64],
    selected: bool,
) -> Result<u64, CoreError> {
    if ids.is_empty() {
        return Ok(conn.execute(
            "UPDATE link_grabber_items SET selected = ?1, updated_at_ms = ?2",
            params![i64::from(selected), now_ms()],
        )? as u64);
    }
    let mut count = 0u64;
    let ts = now_ms();
    for id in ids {
        count += conn.execute(
            "UPDATE link_grabber_items SET selected = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![i64::from(selected), ts, *id as i64],
        )? as u64;
    }
    Ok(count)
}

fn exec_delete_grabber_items(
    conn: &Connection,
    ids: &[u64],
    offline_only: bool,
) -> Result<u64, CoreError> {
    if offline_only {
        return Ok(conn.execute(
            "DELETE FROM link_grabber_items WHERE availability = 'offline'",
            [],
        )? as u64);
    }
    let mut count = 0u64;
    for id in ids {
        count += conn.execute("DELETE FROM link_grabber_items WHERE id = ?1", [*id as i64])? as u64;
    }
    Ok(count)
}

fn exec_list_packagizer_rules(
    conn: &Connection,
) -> Result<Vec<crate::packagizer::PackagizerRuleRecord>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, enabled, priority, host_pattern, glob_pattern, extension, mime_prefix,
                min_size_bytes, target_category, target_dir, target_queue_id, target_priority,
                auto_extract, package_template, created_at_ms, updated_at_ms
         FROM packagizer_rules ORDER BY priority DESC, id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(crate::packagizer::PackagizerRuleRecord {
            id: r.get::<_, i64>(0)? as u64,
            name: r.get(1)?,
            enabled: r.get::<_, i64>(2)? != 0,
            priority: r.get(3)?,
            host_pattern: r.get(4)?,
            glob_pattern: r.get(5)?,
            extension: r.get(6)?,
            mime_prefix: r.get(7)?,
            min_size_bytes: r.get::<_, Option<i64>>(8)?.map(|v| v as u64),
            target_category: r.get(9)?,
            target_dir: r.get(10)?,
            target_queue_id: r.get::<_, Option<i64>>(11)?.map(|v| v as u64),
            target_priority: r.get(12)?,
            auto_extract: r.get::<_, i64>(13)? != 0,
            package_template: r.get(14)?,
            created_at_ms: r.get(15)?,
            updated_at_ms: r.get(16)?,
        })
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

fn exec_upsert_packagizer_rule(
    conn: &Connection,
    rule: &crate::packagizer::PackagizerRuleRecord,
) -> Result<crate::packagizer::PackagizerRuleRecord, CoreError> {
    let clean_name = rule.name.trim();
    if clean_name.is_empty() {
        return Err(CoreError::InvalidRequest("rule name is required".into()));
    }
    let ts = now_ms();
    let rule_id = if rule.id > 0 {
        let updated = conn.execute(
            "UPDATE packagizer_rules SET
                name = ?1, enabled = ?2, priority = ?3, host_pattern = ?4, glob_pattern = ?5,
                extension = ?6, mime_prefix = ?7, min_size_bytes = ?8, target_category = ?9,
                target_dir = ?10, target_queue_id = ?11, target_priority = ?12, auto_extract = ?13,
                package_template = ?14, updated_at_ms = ?15
             WHERE id = ?16",
            params![
                clean_name,
                i64::from(rule.enabled),
                rule.priority,
                rule.host_pattern,
                rule.glob_pattern,
                rule.extension,
                rule.mime_prefix,
                rule.min_size_bytes.map(|v| v as i64),
                rule.target_category,
                rule.target_dir,
                rule.target_queue_id.map(|v| v as i64),
                rule.target_priority,
                i64::from(rule.auto_extract),
                rule.package_template,
                ts,
                rule.id as i64
            ],
        )?;
        if updated == 0 {
            return Err(CoreError::NotFound(rule.id));
        }
        rule.id
    } else {
        conn.execute(
            "INSERT INTO packagizer_rules (
                name, enabled, priority, host_pattern, glob_pattern, extension, mime_prefix,
                min_size_bytes, target_category, target_dir, target_queue_id, target_priority,
                auto_extract, package_template, created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
            params![
                clean_name,
                i64::from(rule.enabled),
                rule.priority,
                rule.host_pattern,
                rule.glob_pattern,
                rule.extension,
                rule.mime_prefix,
                rule.min_size_bytes.map(|v| v as i64),
                rule.target_category,
                rule.target_dir,
                rule.target_queue_id.map(|v| v as i64),
                rule.target_priority,
                i64::from(rule.auto_extract),
                rule.package_template,
                ts
            ],
        )?;
        conn.last_insert_rowid() as u64
    };
    exec_list_packagizer_rules(conn)?
        .into_iter()
        .find(|r| r.id == rule_id)
        .ok_or(CoreError::NotFound(rule_id))
}

fn exec_insert(conn: &Connection, row: &NewDownloadRow) -> Result<u64, CoreError> {
    let ts = now_ms();
    let conflict =
        serde_json::to_string(&row.conflict_mode).unwrap_or_else(|_| "\"auto_rename\"".into());
    let checksum = row
        .expected_checksum
        .as_ref()
        .and_then(|c| serde_json::to_string(c).ok());
    let clean_url = crate::redact::sanitize_url_for_storage(&row.sanitized_url);
    let post_action_json = match row.post_action.as_ref() {
        Some(action) => action.to_json_option()?,
        None => None,
    };
    let queue_id = row.queue_id.max(1);

    conn.execute(
        "INSERT INTO downloads (
            url, host, filename, filename_locked, output_dir, category, conflict_mode, state,
            connections, priority, expected_checksum, speed_limit_bps, has_auth_data, source_kind,
            queue_id, post_action, created_at_ms, updated_at_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?17)",
        params![
            clean_url,
            row.host,
            row.filename,
            i64::from(row.filename_locked),
            row.output_dir,
            row.category,
            conflict,
            DownloadState::Queued.as_str(),
            i64::from(row.connections),
            row.priority,
            checksum,
            row.speed_limit_bps as i64,
            i64::from(row.has_auth_data),
            row.source_kind,
            queue_id as i64,
            post_action_json,
            ts
        ],
    )?;
    Ok(conn.last_insert_rowid() as u64)
}

fn read_segments(conn: &Connection, id: u64) -> Result<Vec<SegmentRecord>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT idx, start_offset, end_offset, downloaded, completed
         FROM segments WHERE download_id = ?1 ORDER BY idx ASC",
    )?;
    let rows = stmt.query_map([id as i64], |r| {
        Ok(SegmentRecord {
            index: r.get::<_, u32>(0)?,
            start: r.get::<_, i64>(1)? as u64,
            end: r.get::<_, Option<i64>>(2)?.map(|v| v as u64),
            downloaded: r.get::<_, i64>(3)? as u64,
            completed: r.get::<_, i64>(4)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

fn map_download_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
    let conflict_str: String = r.get(9)?;
    let conflict_mode = serde_json::from_str(&conflict_str).unwrap_or(ConflictMode::AutoRename);
    let checksum_str: Option<String> = r.get(19)?;
    let expected_checksum = checksum_str.and_then(|s| serde_json::from_str(&s).ok());
    let err_code_str: Option<String> = r.get(20)?;
    let error_code = err_code_str.and_then(|s| serde_json::from_str(&s).ok());

    Ok(DownloadRecord {
        id: r.get::<_, i64>(0)? as u64,
        sanitized_url: r.get(1)?,
        host: r.get(2)?,
        filename: r.get(3)?,
        filename_locked: r.get::<_, i64>(4)? != 0,
        output_dir: r.get(5)?,
        final_path: r.get(6)?,
        part_path: r.get(7)?,
        category: r.get(8)?,
        conflict_mode,
        state: DownloadState::parse(&r.get::<_, String>(10)?),
        total_bytes: r.get::<_, Option<i64>>(11)?.map(|v| v as u64),
        downloaded_bytes: r.get::<_, i64>(12)? as u64,
        supports_range: r.get::<_, i64>(13)? != 0,
        connections: r.get::<_, i64>(14)? as u8,
        priority: r.get(15)?,
        etag: r.get(16)?,
        last_modified: r.get(17)?,
        server_date: r.get(18)?,
        expected_checksum,
        error_code,
        error_message: r.get(21)?,
        speed_limit_bps: r.get::<_, i64>(22)? as u64,
        auth_blob: r.get(23)?,
        has_auth_data: r.get::<_, i64>(24)? != 0,
        source_kind: r.get(25)?,
        overlap_verified: r.get::<_, i64>(26)? != 0,
        queue_id: r.get::<_, i64>(27)?.max(1) as u64,
        post_action: PostAction::from_json_option(r.get::<_, Option<String>>(28)?.as_deref()),
        package_id: r.get::<_, Option<i64>>(31)?.map(|v| v as u64),
        created_at_ms: r.get(29)?,
        updated_at_ms: r.get(30)?,
        segments: Vec::new(),
    })
}

const SELECT_DOWNLOAD_COLS: &str =
    "id, url, host, filename, filename_locked, output_dir, final_path, part_path,
    category, conflict_mode, state, total_bytes, downloaded_bytes, supports_range, connections,
    priority, etag, last_modified, server_date, expected_checksum, error_code, error_message,
    speed_limit_bps, auth_blob, has_auth_data, source_kind, overlap_verified, queue_id, post_action,
    created_at_ms, updated_at_ms, package_id";

fn exec_get(conn: &Connection, id: u64) -> Result<Option<DownloadRecord>, CoreError> {
    let sql = format!("SELECT {SELECT_DOWNLOAD_COLS} FROM downloads WHERE id = ?1");
    let mut rec = conn
        .query_row(&sql, [id as i64], map_download_row)
        .optional()?;
    if let Some(ref mut r) = rec {
        r.segments = read_segments(conn, r.id)?;
    }
    Ok(rec)
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn exec_list(
    conn: &Connection,
    cursor: Option<u64>,
    limit: u32,
    filter: Option<DownloadState>,
    category: Option<&str>,
    queue_id: Option<u64>,
    search: Option<&str>,
) -> Result<(Vec<DownloadRecord>, Option<u64>), CoreError> {
    let fetch = limit as i64 + 1;
    let cursor_id = cursor.unwrap_or(0) as i64;
    let mut out = Vec::new();
    let mut clauses = vec!["id > ?1".to_string()];
    let mut values: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Integer(cursor_id)];

    if let Some(state) = filter {
        values.push(rusqlite::types::Value::Text(state.as_str().to_string()));
        clauses.push(format!("state = ?{}", values.len()));
    }
    if let Some(cat) = category.map(str::trim).filter(|s| !s.is_empty()) {
        values.push(rusqlite::types::Value::Text(cat.to_string()));
        clauses.push(format!("LOWER(category) = LOWER(?{})", values.len()));
    }
    if let Some(qid) = queue_id {
        values.push(rusqlite::types::Value::Integer(qid as i64));
        clauses.push(format!("queue_id = ?{}", values.len()));
    }
    if let Some(q) = search.map(str::trim).filter(|s| !s.is_empty()) {
        let pat = format!("%{}%", escape_like(&q.to_ascii_lowercase()));
        values.push(rusqlite::types::Value::Text(pat));
        let idx = values.len();
        clauses.push(format!(
            "(LOWER(filename) LIKE ?{idx} ESCAPE '\\' OR LOWER(host) LIKE ?{idx} ESCAPE '\\')"
        ));
    }
    values.push(rusqlite::types::Value::Integer(fetch));
    let limit_idx = values.len();
    let sql = format!(
        "SELECT {SELECT_DOWNLOAD_COLS} FROM downloads WHERE {} ORDER BY id ASC LIMIT ?{limit_idx}",
        clauses.join(" AND ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(values), map_download_row)?;
    for item in rows {
        out.push(item?);
    }

    let next_cursor = if out.len() > limit as usize {
        out.pop();
        out.last().map(|r| r.id)
    } else {
        None
    };

    for rec in &mut out {
        rec.segments = read_segments(conn, rec.id)?;
    }
    Ok((out, next_cursor))
}

fn exec_list_resumable(conn: &Connection) -> Result<Vec<u64>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT id FROM downloads
         WHERE state IN ('queued', 'probing', 'downloading') AND source_kind != 'adaptive'
         ORDER BY priority DESC, id ASC",
    )?;
    let rows = stmt.query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

fn exec_list_adaptive(conn: &Connection, include_paused: bool) -> Result<Vec<u64>, CoreError> {
    let sql = if include_paused {
        "SELECT id FROM downloads
         WHERE source_kind = 'adaptive' AND state IN ('queued', 'probing', 'downloading', 'paused')
         ORDER BY id ASC"
    } else {
        "SELECT id FROM downloads
         WHERE source_kind = 'adaptive' AND state IN ('queued', 'probing', 'downloading')
         ORDER BY id ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

fn exec_save_probe(conn: &mut Connection, update: &ProbeMetadataUpdate) -> Result<(), CoreError> {
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE downloads SET
            filename = ?1, final_path = ?2, part_path = ?3, category = ?4,
            total_bytes = ?5, supports_range = ?6, etag = ?7, last_modified = ?8,
            server_date = ?9, updated_at_ms = ?10
         WHERE id = ?11",
        params![
            update.filename,
            update.final_path,
            update.part_path,
            update.category,
            update.total_bytes.map(|v| v as i64),
            i64::from(update.supports_range),
            update.etag,
            update.last_modified,
            update.server_date,
            now_ms(),
            update.id as i64
        ],
    )?;
    tx.execute(
        "DELETE FROM segments WHERE download_id = ?1",
        [update.id as i64],
    )?;
    for seg in &update.segments {
        tx.execute(
            "INSERT INTO segments (download_id, idx, start_offset, end_offset, downloaded, completed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                update.id as i64,
                seg.index,
                seg.start as i64,
                seg.end.map(|v| v as i64),
                seg.downloaded as i64,
                i64::from(seg.completed)
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn exec_checkpoint(
    conn: &mut Connection,
    id: u64,
    downloaded_bytes: u64,
    segments: &[SegmentRecord],
) -> Result<(), CoreError> {
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE downloads SET downloaded_bytes = ?1, updated_at_ms = ?2 WHERE id = ?3",
        params![downloaded_bytes as i64, now_ms(), id as i64],
    )?;
    tx.execute("DELETE FROM segments WHERE download_id = ?1", [id as i64])?;
    for seg in segments {
        tx.execute(
            "INSERT INTO segments (download_id, idx, start_offset, end_offset, downloaded, completed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id as i64,
                seg.index,
                seg.start as i64,
                seg.end.map(|v| v as i64),
                seg.downloaded as i64,
                i64::from(seg.completed)
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn exec_mark_completed(
    conn: &mut Connection,
    id: u64,
    final_path: &str,
    total_bytes: u64,
) -> Result<(), CoreError> {
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE downloads SET
            state = 'completed', final_path = ?1, total_bytes = ?2, downloaded_bytes = ?2,
            error_code = NULL, error_message = NULL, updated_at_ms = ?3
         WHERE id = ?4",
        params![final_path, total_bytes as i64, now_ms(), id as i64],
    )?;
    tx.execute(
        "UPDATE segments SET completed = 1 WHERE download_id = ?1",
        [id as i64],
    )?;
    tx.commit()?;
    Ok(())
}

fn exec_find_duplicate(
    conn: &Connection,
    sanitized_url: &str,
) -> Result<Option<DuplicateMatch>, CoreError> {
    let clean = crate::redact::sanitize_url_for_storage(sanitized_url);
    let row = conn
        .query_row(
            "SELECT id, state, filename FROM downloads
             WHERE url = ?1 AND state != 'canceled'
             ORDER BY id DESC LIMIT 1",
            [clean],
            |r| {
                Ok(DuplicateMatch {
                    id: r.get::<_, i64>(0)? as u64,
                    state: DownloadState::parse(&r.get::<_, String>(1)?),
                    filename: r.get(2)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn exec_set_download_queue(conn: &Connection, id: u64, queue_id: u64) -> Result<(), CoreError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM queues WHERE id = ?1",
            [queue_id as i64],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(CoreError::InvalidRequest(format!(
            "queue {queue_id} does not exist"
        )));
    }
    let updated = conn.execute(
        "UPDATE downloads SET queue_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
        params![queue_id as i64, now_ms(), id as i64],
    )?;
    if updated == 0 {
        return Err(CoreError::NotFound(id));
    }
    Ok(())
}

fn map_queue_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueueRecord> {
    Ok(QueueRecord {
        id: r.get::<_, i64>(0)? as u64,
        name: r.get(1)?,
        max_concurrent: r.get::<_, i64>(2)?.max(1) as u32,
        speed_limit_bps: r.get::<_, i64>(3)?.max(0) as u64,
        enabled: r.get::<_, i64>(4)? != 0,
        post_action: PostAction::from_json_option(r.get::<_, Option<String>>(5)?.as_deref()),
        created_at_ms: r.get(6)?,
        updated_at_ms: r.get(7)?,
    })
}

fn exec_list_queues(conn: &Connection) -> Result<Vec<QueueRecord>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, max_concurrent, speed_limit_bps, enabled, post_action, created_at_ms, updated_at_ms
         FROM queues ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], map_queue_row)?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

fn exec_upsert_queue(
    conn: &Connection,
    id: Option<u64>,
    name: &str,
    max_concurrent: u32,
    speed_limit_bps: u64,
    enabled: bool,
    post_action: Option<&PostAction>,
) -> Result<QueueRecord, CoreError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidRequest(
            "queue name must not be empty".into(),
        ));
    }
    let post_json = match post_action {
        Some(a) => a.to_json_option()?,
        None => None,
    };
    let conc = max_concurrent.max(1) as i64;
    let ts = now_ms();
    let target_id = if let Some(qid) = id {
        let updated = conn.execute(
            "UPDATE queues
             SET name = ?1, max_concurrent = ?2, speed_limit_bps = ?3, enabled = ?4, post_action = ?5, updated_at_ms = ?6
             WHERE id = ?7",
            params![
                trimmed,
                conc,
                speed_limit_bps as i64,
                i64::from(enabled),
                post_json,
                ts,
                qid as i64
            ],
        )?;
        if updated == 0 {
            return Err(CoreError::InvalidRequest(format!(
                "queue {qid} does not exist"
            )));
        }
        qid as i64
    } else {
        conn.execute(
            "INSERT INTO queues (name, max_concurrent, speed_limit_bps, enabled, post_action, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![
                trimmed,
                conc,
                speed_limit_bps as i64,
                i64::from(enabled),
                post_json,
                ts
            ],
        )?;
        conn.last_insert_rowid()
    };
    conn.query_row(
        "SELECT id, name, max_concurrent, speed_limit_bps, enabled, post_action, created_at_ms, updated_at_ms
         FROM queues WHERE id = ?1",
        [target_id],
        map_queue_row,
    )
    .map_err(CoreError::from)
}

fn exec_delete_queue(conn: &mut Connection, id: u64) -> Result<bool, CoreError> {
    if id == 1 {
        return Err(CoreError::InvalidRequest(
            "cannot delete the default Main Queue".into(),
        ));
    }
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE downloads SET queue_id = 1, updated_at_ms = ?1 WHERE queue_id = ?2",
        params![now_ms(), id as i64],
    )?;
    let deleted = tx.execute("DELETE FROM queues WHERE id = ?1", [id as i64])?;
    tx.commit()?;
    Ok(deleted > 0)
}

fn map_schedule_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRecord> {
    Ok(ScheduleRecord {
        id: r.get::<_, i64>(0)? as u64,
        queue_id: r.get::<_, Option<i64>>(1)?.map(|v| v as u64),
        name: r.get(2)?,
        enabled: r.get::<_, i64>(3)? != 0,
        start_minute: r.get::<_, i64>(4)?.clamp(0, 1439) as u16,
        end_minute: r.get::<_, i64>(5)?.clamp(0, 1439) as u16,
        days_mask: r.get::<_, i64>(6)?.clamp(0, 127) as u8,
        speed_limit_bps: r.get::<_, i64>(7)?.max(0) as u64,
        action_on_start: ScheduleStartAction::parse(&r.get::<_, String>(8)?),
        action_on_end: ScheduleEndAction::parse(&r.get::<_, String>(9)?),
        created_at_ms: r.get(10)?,
        updated_at_ms: r.get(11)?,
    })
}

fn exec_list_schedules(conn: &Connection) -> Result<Vec<ScheduleRecord>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, queue_id, name, enabled, start_minute, end_minute, days_mask, speed_limit_bps,
                action_on_start, action_on_end, created_at_ms, updated_at_ms
         FROM schedules ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], map_schedule_row)?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn exec_upsert_schedule(
    conn: &Connection,
    id: Option<u64>,
    queue_id: Option<u64>,
    name: &str,
    enabled: bool,
    start_minute: u16,
    end_minute: u16,
    days_mask: u8,
    speed_limit_bps: u64,
    action_on_start: ScheduleStartAction,
    action_on_end: ScheduleEndAction,
) -> Result<ScheduleRecord, CoreError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidRequest(
            "schedule name must not be empty".into(),
        ));
    }
    if start_minute >= 1440 || end_minute >= 1440 {
        return Err(CoreError::InvalidRequest(
            "schedule minutes must be in 0..1440".into(),
        ));
    }
    if days_mask > 127 {
        return Err(CoreError::InvalidRequest(
            "schedule days_mask must be in 0..=127".into(),
        ));
    }
    let ts = now_ms();
    let target_id = if let Some(sid) = id {
        let updated = conn.execute(
            "UPDATE schedules
             SET queue_id = ?1, name = ?2, enabled = ?3, start_minute = ?4, end_minute = ?5,
                 days_mask = ?6, speed_limit_bps = ?7, action_on_start = ?8, action_on_end = ?9, updated_at_ms = ?10
             WHERE id = ?11",
            params![
                queue_id.map(|v| v as i64),
                trimmed,
                i64::from(enabled),
                i64::from(start_minute),
                i64::from(end_minute),
                i64::from(days_mask),
                speed_limit_bps as i64,
                action_on_start.as_str(),
                action_on_end.as_str(),
                ts,
                sid as i64
            ],
        )?;
        if updated == 0 {
            return Err(CoreError::InvalidRequest(format!(
                "schedule {sid} does not exist"
            )));
        }
        sid as i64
    } else {
        conn.execute(
            "INSERT INTO schedules (queue_id, name, enabled, start_minute, end_minute, days_mask,
                speed_limit_bps, action_on_start, action_on_end, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![
                queue_id.map(|v| v as i64),
                trimmed,
                i64::from(enabled),
                i64::from(start_minute),
                i64::from(end_minute),
                i64::from(days_mask),
                speed_limit_bps as i64,
                action_on_start.as_str(),
                action_on_end.as_str(),
                ts
            ],
        )?;
        conn.last_insert_rowid()
    };
    conn.query_row(
        "SELECT id, queue_id, name, enabled, start_minute, end_minute, days_mask, speed_limit_bps,
                action_on_start, action_on_end, created_at_ms, updated_at_ms
         FROM schedules WHERE id = ?1",
        [target_id],
        map_schedule_row,
    )
    .map_err(CoreError::from)
}

fn exec_list_categories(conn: &Connection) -> Result<Vec<CategoryRecord>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT name, output_dir, extensions, queue_id FROM categories ORDER BY name ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(CategoryRecord {
            name: r.get(0)?,
            output_dir: r.get(1)?,
            extensions: r.get(2)?,
            queue_id: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
        })
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

fn exec_upsert_category(
    conn: &Connection,
    cat: &CategoryRecord,
) -> Result<CategoryRecord, CoreError> {
    let trimmed = cat.name.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidRequest(
            "category name must not be empty".into(),
        ));
    }
    let output_dir = cat
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref dir) = output_dir
        && !Path::new(dir).is_absolute()
    {
        return Err(CoreError::InvalidRequest(
            "category output_dir must be an absolute path".into(),
        ));
    }
    let exts = cat
        .extensions
        .split(',')
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    conn.execute(
        "INSERT INTO categories (name, output_dir, extensions, queue_id)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(name) DO UPDATE SET
            output_dir = excluded.output_dir,
            extensions = excluded.extensions,
            queue_id = excluded.queue_id",
        params![trimmed, output_dir, exts, cat.queue_id.map(|v| v as i64)],
    )?;
    Ok(CategoryRecord {
        name: trimmed.to_string(),
        output_dir,
        extensions: exts,
        queue_id: cat.queue_id,
    })
}

fn exec_delete_category(conn: &Connection, name: &str) -> Result<bool, CoreError> {
    let trimmed = name.trim();
    if trimmed.eq_ignore_ascii_case("Other") {
        return Err(CoreError::InvalidRequest(
            "cannot delete the default Other category".into(),
        ));
    }
    conn.execute("DELETE FROM categories WHERE name = ?1", [trimmed])
        .map(|n| n > 0)
        .map_err(CoreError::from)
}

fn exec_list_queue_download_ids(
    conn: &Connection,
    queue_id: u64,
    states: &[DownloadState],
) -> Result<Vec<u64>, CoreError> {
    if states.is_empty() {
        return Ok(Vec::new());
    }
    let mut placeholders = Vec::with_capacity(states.len());
    let mut params_vec: Vec<rusqlite::types::Value> =
        vec![rusqlite::types::Value::Integer(queue_id as i64)];
    for (i, st) in states.iter().enumerate() {
        placeholders.push(format!("?{}", i + 2));
        params_vec.push(rusqlite::types::Value::Text(st.as_str().to_string()));
    }
    let sql = format!(
        "SELECT id FROM downloads WHERE queue_id = ?1 AND state IN ({}) ORDER BY priority DESC, id ASC",
        placeholders.join(", ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params_vec), |r| {
        Ok(r.get::<_, i64>(0)? as u64)
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exclusive_lock_rejects_second_instance() {
        let dir = tempfile::tempdir().unwrap();
        let db1 = Database::open(dir.path(), DbDurability::Normal).expect("first open");
        let err = Database::open(dir.path(), DbDurability::Normal)
            .err()
            .expect("second open must fail");
        assert!(matches!(err, CoreError::EngineLocked(_)));
        assert_eq!(db1.schema_version().await.unwrap(), CURRENT_SCHEMA_VERSION);
        db1.shutdown();
    }

    #[test]
    fn rejects_newer_schema_version() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("afflux.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        }
        let err = Database::open(dir.path(), DbDurability::Normal)
            .err()
            .expect("must reject newer schema");
        assert!(matches!(
            err,
            CoreError::SchemaTooNew {
                found: 99,
                supported: CURRENT_SCHEMA_VERSION
            }
        ));
    }

    #[tokio::test]
    async fn migrates_v1_database_adding_has_auth_data_default_true() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("afflux.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE downloads (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    url TEXT NOT NULL,
                    host TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    filename_locked INTEGER NOT NULL DEFAULT 0,
                    output_dir TEXT NOT NULL,
                    final_path TEXT,
                    part_path TEXT,
                    category TEXT NOT NULL,
                    conflict_mode TEXT NOT NULL,
                    state TEXT NOT NULL,
                    total_bytes INTEGER,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    supports_range INTEGER NOT NULL DEFAULT 0,
                    connections INTEGER NOT NULL DEFAULT 4,
                    priority INTEGER NOT NULL DEFAULT 0,
                    etag TEXT,
                    last_modified TEXT,
                    server_date TEXT,
                    expected_checksum TEXT,
                    error_code TEXT,
                    error_message TEXT,
                    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                    auth_blob BLOB,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE segments (
                    download_id INTEGER NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                    idx INTEGER NOT NULL,
                    start_offset INTEGER NOT NULL,
                    end_offset INTEGER,
                    downloaded INTEGER NOT NULL DEFAULT 0,
                    completed INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (download_id, idx)
                );
                INSERT INTO downloads (url, host, filename, output_dir, category, conflict_mode, state, created_at_ms, updated_at_ms)
                VALUES ('https://example.com/old.bin', 'example.com', 'old.bin', '/tmp', 'General', '\"auto_rename\"', 'paused', 0, 0);
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let db = Database::open(dir.path(), DbDurability::Normal).unwrap();
        assert_eq!(db.schema_version().await.unwrap(), CURRENT_SCHEMA_VERSION);
        let rec = db.get_download(1).await.unwrap().unwrap();
        assert!(
            rec.has_auth_data,
            "migrated v1 rows must fail closed (has_auth_data = true)"
        );
        db.shutdown();
    }

    #[tokio::test]
    async fn url_column_strips_query_and_userinfo_and_paginates() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path(), DbDurability::Normal).unwrap();

        let id1 = db
            .insert_download(NewDownloadRow {
                sanitized_url: "https://user:pass@cdn.example.com/a.zip?sig=secret".into(),
                host: "cdn.example.com".into(),
                filename: "a.zip".into(),
                filename_locked: false,
                output_dir: dir.path().to_string_lossy().into_owned(),
                category: "Compressed".into(),
                conflict_mode: ConflictMode::AutoRename,
                connections: 4,
                priority: 0,
                expected_checksum: None,
                speed_limit_bps: 0,
                has_auth_data: true,
                source_kind: "http".into(),
                queue_id: 1,
                post_action: None,
            })
            .await
            .unwrap();
        let _id2 = db
            .insert_download(NewDownloadRow {
                sanitized_url: "https://cdn.example.com/b.bin".into(),
                host: "cdn.example.com".into(),
                filename: "b.bin".into(),
                filename_locked: false,
                output_dir: dir.path().to_string_lossy().into_owned(),
                category: "General".into(),
                conflict_mode: ConflictMode::AutoRename,
                connections: 4,
                priority: 0,
                expected_checksum: None,
                speed_limit_bps: 0,
                has_auth_data: false,
                source_kind: "http".into(),
                queue_id: 1,
                post_action: None,
            })
            .await
            .unwrap();

        let rec = db.get_download(id1).await.unwrap().unwrap();
        assert_eq!(rec.sanitized_url, "https://cdn.example.com/a.zip");
        assert!(!rec.sanitized_url.contains("secret"));
        assert!(!rec.sanitized_url.contains("user:pass"));

        let (page1, next) = db.list_downloads(None, 1, None).await.unwrap();
        assert_eq!(page1.len(), 1);
        assert_eq!(next, Some(id1));
        let (page2, next2) = db.list_downloads(next, 1, None).await.unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(next2, None);

        let resumable = db.list_resumable_ids().await.unwrap();
        assert_eq!(resumable.len(), 2);
    }

    #[tokio::test]
    async fn migrates_v2_database_adding_source_kind_and_skips_adaptive_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("afflux.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE downloads (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    url TEXT NOT NULL,
                    host TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    filename_locked INTEGER NOT NULL DEFAULT 0,
                    output_dir TEXT NOT NULL,
                    final_path TEXT,
                    part_path TEXT,
                    category TEXT NOT NULL,
                    conflict_mode TEXT NOT NULL,
                    state TEXT NOT NULL,
                    total_bytes INTEGER,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    supports_range INTEGER NOT NULL DEFAULT 0,
                    connections INTEGER NOT NULL DEFAULT 4,
                    priority INTEGER NOT NULL DEFAULT 0,
                    etag TEXT,
                    last_modified TEXT,
                    server_date TEXT,
                    expected_checksum TEXT,
                    error_code TEXT,
                    error_message TEXT,
                    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                    auth_blob BLOB,
                    has_auth_data INTEGER NOT NULL DEFAULT 0,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE segments (
                    download_id INTEGER NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                    idx INTEGER NOT NULL,
                    start_offset INTEGER NOT NULL,
                    end_offset INTEGER,
                    downloaded INTEGER NOT NULL DEFAULT 0,
                    completed INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (download_id, idx)
                );
                INSERT INTO downloads (url, host, filename, output_dir, category, conflict_mode, state, created_at_ms, updated_at_ms)
                VALUES ('https://example.com/v2.bin', 'example.com', 'v2.bin', '/tmp', 'General', '\"auto_rename\"', 'downloading', 0, 0);
                PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let db = Database::open(dir.path(), DbDurability::Normal).unwrap();
        assert_eq!(db.schema_version().await.unwrap(), CURRENT_SCHEMA_VERSION);
        let http_rec = db.get_download(1).await.unwrap().unwrap();
        assert_eq!(http_rec.source_kind, "http");

        let adapt_id = db
            .insert_download(NewDownloadRow {
                sanitized_url: "https://example.com/stream.m3u8".into(),
                host: "example.com".into(),
                filename: "stream.mp4".into(),
                filename_locked: true,
                output_dir: dir.path().to_string_lossy().into_owned(),
                category: "Video".into(),
                conflict_mode: ConflictMode::AutoRename,
                connections: 1,
                priority: 0,
                expected_checksum: None,
                speed_limit_bps: 0,
                has_auth_data: false,
                source_kind: "adaptive".into(),
                queue_id: 1,
                post_action: None,
            })
            .await
            .unwrap();
        db.set_state(adapt_id, DownloadState::Downloading, None, None)
            .await
            .unwrap();

        let resumable = db.list_resumable_ids().await.unwrap();
        assert_eq!(resumable, vec![1]);

        let failed_count = db.fail_interrupted_adaptive().await.unwrap();
        assert_eq!(failed_count, 1);
        let after = db.get_download(adapt_id).await.unwrap().unwrap();
        assert_eq!(after.state, DownloadState::Failed);
        db.shutdown();
    }

    #[tokio::test]
    async fn migrates_v3_and_supports_category_search_overlap_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("afflux.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE downloads (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    url TEXT NOT NULL,
                    host TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    filename_locked INTEGER NOT NULL DEFAULT 0,
                    output_dir TEXT NOT NULL,
                    final_path TEXT,
                    part_path TEXT,
                    category TEXT NOT NULL,
                    conflict_mode TEXT NOT NULL,
                    state TEXT NOT NULL,
                    total_bytes INTEGER,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    supports_range INTEGER NOT NULL DEFAULT 0,
                    connections INTEGER NOT NULL DEFAULT 4,
                    priority INTEGER NOT NULL DEFAULT 0,
                    etag TEXT,
                    last_modified TEXT,
                    server_date TEXT,
                    expected_checksum TEXT,
                    error_code TEXT,
                    error_message TEXT,
                    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                    auth_blob BLOB,
                    has_auth_data INTEGER NOT NULL DEFAULT 0,
                    source_kind TEXT NOT NULL DEFAULT 'http',
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE segments (
                    download_id INTEGER NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                    idx INTEGER NOT NULL,
                    start_offset INTEGER NOT NULL,
                    end_offset INTEGER,
                    downloaded INTEGER NOT NULL DEFAULT 0,
                    completed INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (download_id, idx)
                );
                INSERT INTO downloads (url, host, filename, output_dir, category, conflict_mode, state, created_at_ms, updated_at_ms)
                VALUES ('https://cdn.example.com/archive_100%.zip', 'cdn.example.com', 'archive_100%.zip', '/tmp', 'Compressed', '\"auto_rename\"', 'paused', 0, 0);
                PRAGMA user_version = 3;",
            )
            .unwrap();
        }
        let db = Database::open(dir.path(), DbDurability::Normal).unwrap();
        assert_eq!(db.schema_version().await.unwrap(), CURRENT_SCHEMA_VERSION);
        let rec = db.get_download(1).await.unwrap().unwrap();
        assert!(!rec.overlap_verified);

        db.set_overlap_verified(1, true).await.unwrap();
        assert!(db.get_download(1).await.unwrap().unwrap().overlap_verified);

        let (found, _) = db
            .list_downloads_filtered(
                None,
                10,
                None,
                Some("compressed".into()),
                None,
                Some("100%".into()),
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        let (miss, _) = db
            .list_downloads_filtered(None, 10, None, Some("Video".into()), None, None)
            .await
            .unwrap();
        assert!(miss.is_empty());

        assert!(db.delete_download(1).await.unwrap());
        assert!(db.get_download(1).await.unwrap().is_none());
        db.shutdown();
    }

    #[tokio::test]
    async fn migrates_v4_and_supports_queues_schedules_categories_and_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("afflux.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE downloads (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    url TEXT NOT NULL,
                    host TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    filename_locked INTEGER NOT NULL DEFAULT 0,
                    output_dir TEXT NOT NULL,
                    final_path TEXT,
                    part_path TEXT,
                    category TEXT NOT NULL,
                    conflict_mode TEXT NOT NULL,
                    state TEXT NOT NULL,
                    total_bytes INTEGER,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    supports_range INTEGER NOT NULL DEFAULT 0,
                    connections INTEGER NOT NULL DEFAULT 4,
                    priority INTEGER NOT NULL DEFAULT 0,
                    etag TEXT,
                    last_modified TEXT,
                    server_date TEXT,
                    expected_checksum TEXT,
                    error_code TEXT,
                    error_message TEXT,
                    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                    auth_blob BLOB,
                    has_auth_data INTEGER NOT NULL DEFAULT 0,
                    source_kind TEXT NOT NULL DEFAULT 'http',
                    overlap_verified INTEGER NOT NULL DEFAULT 0,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE segments (
                    download_id INTEGER NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                    idx INTEGER NOT NULL,
                    start_offset INTEGER NOT NULL,
                    end_offset INTEGER,
                    downloaded INTEGER NOT NULL DEFAULT 0,
                    completed INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (download_id, idx)
                );
                INSERT INTO downloads (url, host, filename, output_dir, category, conflict_mode, state, created_at_ms, updated_at_ms)
                VALUES ('https://cdn.example.com/v4.iso', 'cdn.example.com', 'v4.iso', '/tmp', 'Programs', '\"auto_rename\"', 'completed', 0, 0);
                PRAGMA user_version = 4;",
            )
            .unwrap();
        }
        let db = Database::open(dir.path(), DbDurability::Normal).unwrap();
        assert_eq!(db.schema_version().await.unwrap(), CURRENT_SCHEMA_VERSION);
        let rec = db.get_download(1).await.unwrap().unwrap();
        assert_eq!(rec.queue_id, 1);
        assert!(rec.post_action.is_none());

        let queues = db.list_queues().await.unwrap();
        assert_eq!(queues.len(), 1);
        assert_eq!(queues[0].name, "Main Queue");
        assert!(db.delete_queue(1).await.is_err());

        let q = db
            .upsert_queue(
                None,
                "Night Batch".into(),
                2,
                512_000,
                false,
                Some(PostAction::Notify),
            )
            .await
            .unwrap();
        db.set_download_queue(1, q.id).await.unwrap();
        assert_eq!(db.get_download(1).await.unwrap().unwrap().queue_id, q.id);

        let sched = db
            .upsert_schedule(
                None,
                Some(q.id),
                "Overnight".into(),
                true,
                23 * 60,
                6 * 60,
                127,
                256_000,
                ScheduleStartAction::Resume,
                ScheduleEndAction::Pause,
            )
            .await
            .unwrap();
        assert_eq!(db.list_schedules().await.unwrap().len(), 1);
        assert!(db.delete_schedule(sched.id).await.unwrap());

        let cats = db.list_categories().await.unwrap();
        assert!(cats.iter().any(|c| c.name == "Compressed"));
        db.upsert_category(CategoryRecord {
            name: "Datasets".into(),
            output_dir: Some(dir.path().to_string_lossy().into_owned()),
            extensions: "parquet, csv".into(),
            queue_id: Some(q.id),
        })
        .await
        .unwrap();
        assert!(db.delete_category("Datasets".into()).await.unwrap());

        // Deleting non-default queue moves downloads back to Main Queue (1).
        assert!(db.delete_queue(q.id).await.unwrap());
        assert_eq!(db.get_download(1).await.unwrap().unwrap().queue_id, 1);

        let dup = db
            .find_duplicate_by_url("https://cdn.example.com/v4.iso?token=abc".into())
            .await
            .unwrap()
            .expect("should match sanitized URL");
        assert_eq!(dup.id, 1);
        db.shutdown();
    }

    #[tokio::test]
    async fn migrates_v5_to_v6_and_manages_packages_grabber_and_rules() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("afflux.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE downloads (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    url TEXT NOT NULL,
                    host TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    filename_locked INTEGER NOT NULL DEFAULT 0,
                    output_dir TEXT NOT NULL,
                    final_path TEXT,
                    part_path TEXT,
                    category TEXT NOT NULL,
                    conflict_mode TEXT NOT NULL,
                    state TEXT NOT NULL,
                    total_bytes INTEGER,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    supports_range INTEGER NOT NULL DEFAULT 0,
                    connections INTEGER NOT NULL DEFAULT 4,
                    priority INTEGER NOT NULL DEFAULT 0,
                    etag TEXT,
                    last_modified TEXT,
                    server_date TEXT,
                    expected_checksum TEXT,
                    error_code TEXT,
                    error_message TEXT,
                    speed_limit_bps INTEGER NOT NULL DEFAULT 0,
                    auth_blob BLOB,
                    has_auth_data INTEGER NOT NULL DEFAULT 0,
                    source_kind TEXT NOT NULL DEFAULT 'http',
                    overlap_verified INTEGER NOT NULL DEFAULT 0,
                    queue_id INTEGER NOT NULL DEFAULT 1,
                    post_action TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                {V5_EXTRA_TABLES_AND_SEEDS}
                PRAGMA user_version = 5;"
            ))
            .unwrap();
        }
        let db = Database::open(dir.path(), DbDurability::Normal).unwrap();
        assert_eq!(db.schema_version().await.unwrap(), 6);

        let pkg = db
            .upsert_package(
                None,
                "Blender Keynote".into(),
                None,
                Some("Videos".into()),
                Some(1),
                true,
            )
            .await
            .unwrap();
        assert!(pkg.auto_extract);
        db.mark_package_extracted(pkg.id).await.unwrap();
        let pkgs = db.list_packages().await.unwrap();
        assert_eq!(pkgs.len(), 1);
        assert!(pkgs[0].archive_extracted);

        let item_id = db
            .insert_link_grabber_item(LinkGrabberItemRecord {
                id: 0,
                sanitized_url: "https://example.org/demo.zip".into(),
                host: "example.org".into(),
                filename: "demo.zip".into(),
                package_name: "demo".into(),
                availability: crate::linkgrabber::LinkAvailability::Unknown,
                total_bytes: None,
                mime_type: None,
                is_duplicate: false,
                duplicate_download_id: None,
                auto_extract: true,
                target_category: Some("Compressed".into()),
                target_dir: None,
                target_queue_id: Some(1),
                target_priority: None,
                selected: true,
                error_message: None,
                url_blob: None,
                created_at_ms: 0,
                updated_at_ms: 0,
            })
            .await
            .unwrap();
        db.update_link_grabber_probe(
            item_id,
            crate::linkgrabber::LinkAvailability::Online,
            Some(4096),
            Some("application/zip".into()),
            Some("demo-real.zip".into()),
            false,
            None,
            None,
        )
        .await
        .unwrap();
        let items = db.list_link_grabber_items().await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].filename, "demo-real.zip");
        assert_eq!(items[0].total_bytes, Some(4096));
        assert_eq!(db.clear_link_grabber().await.unwrap(), 1);

        let rule = db
            .upsert_packagizer_rule(crate::packagizer::PackagizerRuleRecord {
                id: 0,
                name: "Auto-extract zips".into(),
                enabled: true,
                priority: 10,
                host_pattern: None,
                glob_pattern: None,
                extension: Some("zip,7z".into()),
                mime_prefix: None,
                min_size_bytes: None,
                target_category: Some("Compressed".into()),
                target_dir: None,
                target_queue_id: None,
                target_priority: None,
                auto_extract: true,
                package_template: None,
                created_at_ms: 0,
                updated_at_ms: 0,
            })
            .await
            .unwrap();
        assert_eq!(db.list_packagizer_rules().await.unwrap().len(), 1);
        assert!(db.delete_packagizer_rule(rule.id).await.unwrap());
        assert!(db.delete_package(pkg.id).await.unwrap());
        db.shutdown();
    }
}
