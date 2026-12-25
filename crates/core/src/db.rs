use crate::checksum::ExpectedChecksum;
use crate::error::{CoreError, ErrorCode};
use crate::http_parse::ConflictMode;
use crate::segments::SegmentRecord;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

pub const CURRENT_SCHEMA_VERSION: u32 = 4;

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
        self.list_downloads_filtered(cursor, limit, filter, None, None)
            .await
    }

    pub async fn list_downloads_filtered(
        &self,
        cursor: Option<u64>,
        limit: u32,
        filter: Option<DownloadState>,
        category: Option<String>,
        search: Option<String>,
    ) -> Result<(Vec<DownloadRecord>, Option<u64>), CoreError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ListDownloads {
                cursor,
                limit: limit.clamp(1, 200),
                filter,
                category,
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
        tx.execute_batch(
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
            PRAGMA user_version = 4;",
        )?;
        tx.commit()?;
    } else if version == 1 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "ALTER TABLE downloads ADD COLUMN has_auth_data INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE downloads ADD COLUMN source_kind TEXT NOT NULL DEFAULT 'http';
             ALTER TABLE downloads ADD COLUMN overlap_verified INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 4;",
        )?;
        tx.commit()?;
    } else if version == 2 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "ALTER TABLE downloads ADD COLUMN source_kind TEXT NOT NULL DEFAULT 'http';
             ALTER TABLE downloads ADD COLUMN overlap_verified INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 4;",
        )?;
        tx.commit()?;
    } else if version == 3 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "ALTER TABLE downloads ADD COLUMN overlap_verified INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 4;",
        )?;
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
                search,
                reply,
            } => {
                let _ = reply.send(exec_list(
                    &conn,
                    cursor,
                    limit,
                    filter,
                    category.as_deref(),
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
            DbCmd::Shutdown => break,
        }
    }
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

    conn.execute(
        "INSERT INTO downloads (
            url, host, filename, filename_locked, output_dir, category, conflict_mode, state,
            connections, priority, expected_checksum, speed_limit_bps, has_auth_data, source_kind, created_at_ms, updated_at_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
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
        created_at_ms: r.get(27)?,
        updated_at_ms: r.get(28)?,
        segments: Vec::new(),
    })
}

const SELECT_DOWNLOAD_COLS: &str =
    "id, url, host, filename, filename_locked, output_dir, final_path, part_path,
    category, conflict_mode, state, total_bytes, downloaded_bytes, supports_range, connections,
    priority, etag, last_modified, server_date, expected_checksum, error_code, error_message,
    speed_limit_bps, auth_blob, has_auth_data, source_kind, overlap_verified, created_at_ms, updated_at_ms";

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
                Some("100%".into()),
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        let (miss, _) = db
            .list_downloads_filtered(None, 10, None, Some("Video".into()), None)
            .await
            .unwrap();
        assert!(miss.is_empty());

        assert!(db.delete_download(1).await.unwrap());
        assert!(db.get_download(1).await.unwrap().is_none());
        db.shutdown();
    }
}
