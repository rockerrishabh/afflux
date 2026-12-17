use crate::crypto::{KeyId, open_secret, seal_secret};
use crate::schema::MIGRATIONS;
use afflux_domain::{
    CollisionPolicy, DownloadId, FinalizationIntent, Generation, JobState, RepresentationIdentity,
    SegmentId, SegmentLease,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stale generation for {download_id}: expected {expected:?}, got {actual:?}")]
    StaleGeneration {
        download_id: DownloadId,
        expected: Generation,
        actual: Generation,
    },
    #[error("cursor moved backwards for {download_id} {segment_id}: db={db}, incoming={incoming}")]
    BackwardCursor {
        download_id: DownloadId,
        segment_id: SegmentId,
        db: u64,
        incoming: u64,
    },
    #[error("missing segment {segment_id} for {download_id}")]
    MissingSegment {
        download_id: DownloadId,
        segment_id: SegmentId,
    },
    #[error("invalid state serialization: {0}")]
    InvalidState(String),
    #[error("secret decryption failed (fail-closed): {0}")]
    Secret(String),
}

/// `credentials.field_type` for sealed per-download request headers.
pub const HEADERS_FIELD_TYPE: &str = "request_headers";

/// `scheme://authority` origin of a URL (no path/query/userinfo), used to
/// scope credential records. Falls back to the raw URL when unparseable.
#[must_use]
pub fn origin_of_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{authority}")
}

pub struct Store {
    conn: Connection,
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn state_to_str(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "Queued",
        JobState::Probing => "Probing",
        JobState::Downloading => "Downloading",
        JobState::Verifying => "Verifying",
        JobState::Finalizing => "Finalizing",
        JobState::Complete => "Complete",
        JobState::Pausing => "Pausing",
        JobState::Paused => "Paused",
        JobState::RetryScheduled => "RetryScheduled",
        JobState::WaitingForNetwork => "WaitingForNetwork",
        JobState::WaitingForCredentials => "WaitingForCredentials",
        JobState::WaitingForAndroidOs(_) => "WaitingForAndroidOs",
        JobState::DestinationConflict => "DestinationConflict",
        JobState::Failed => "Failed",
    }
}

fn str_to_state(s: &str) -> Result<JobState, StoreError> {
    match s {
        "Queued" => Ok(JobState::Queued),
        "Probing" => Ok(JobState::Probing),
        "Downloading" => Ok(JobState::Downloading),
        "Verifying" => Ok(JobState::Verifying),
        "Finalizing" => Ok(JobState::Finalizing),
        "Complete" => Ok(JobState::Complete),
        "Pausing" => Ok(JobState::Pausing),
        "Paused" => Ok(JobState::Paused),
        "RetryScheduled" => Ok(JobState::RetryScheduled),
        "WaitingForNetwork" => Ok(JobState::WaitingForNetwork),
        "WaitingForCredentials" => Ok(JobState::WaitingForCredentials),
        "DestinationConflict" => Ok(JobState::DestinationConflict),
        "Failed" => Ok(JobState::Failed),
        other => Err(StoreError::InvalidState(other.to_owned())),
    }
}

fn policy_to_str(policy: CollisionPolicy) -> &'static str {
    match policy {
        CollisionPolicy::Rename => "Rename",
        CollisionPolicy::OverwriteAuthorized => "OverwriteAuthorized",
        CollisionPolicy::Skip => "Skip",
        CollisionPolicy::FailOnConflict => "FailOnConflict",
    }
}

fn str_to_policy(s: &str) -> Result<CollisionPolicy, StoreError> {
    match s {
        "Rename" => Ok(CollisionPolicy::Rename),
        "OverwriteAuthorized" => Ok(CollisionPolicy::OverwriteAuthorized),
        "Skip" => Ok(CollisionPolicy::Skip),
        "FailOnConflict" => Ok(CollisionPolicy::FailOnConflict),
        other => Err(StoreError::InvalidState(other.to_owned())),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSummary {
    pub download_id: DownloadId,
    pub state: JobState,
    pub generation: Generation,
    pub url: String,
    pub total_len: Option<u64>,
    pub staging_path: String,
    pub destination_path: String,
    pub bytes_committed: u64,
    /// False after an explicit user pause: startup must not auto-resume.
    pub auto_resume: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredJob {
    pub download_id: DownloadId,
    pub state: JobState,
    pub generation: Generation,
    pub url: String,
    pub identity: RepresentationIdentity,
    /// Optional `(kind, hex)` expected content hash verified after download.
    pub expected_hash: Option<(String, String)>,
    pub staging_path: String,
    pub destination_path: String,
    pub segments: Vec<SegmentLease>,
}

pub struct NewHttpJob<'a> {
    pub download_id: DownloadId,
    pub generation: Generation,
    pub url: &'a str,
    pub identity: &'a RepresentationIdentity,
    pub expected_hash: Option<(&'a str, &'a str)>,
    pub staging_path: &'a str,
    pub destination_path: &'a str,
    pub segments: &'a [SegmentLease],
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        Self::init_conn(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> Result<Self, StoreError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let mut store = Self { conn };
        store.run_migrations()?;
        Ok(store)
    }

    fn run_migrations(&mut self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
        )?;
        for &(version, sql) in MIGRATIONS {
            let applied: Option<u32> = self
                .conn
                .query_row(
                    "SELECT version FROM schema_migrations WHERE version = ?1",
                    params![version],
                    |row| row.get(0),
                )
                .optional()?;
            if applied.is_none() {
                let tx = self.conn.transaction()?;
                tx.execute_batch(sql)?;
                tx.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                    params![version, now_epoch_secs()],
                )?;
                tx.commit()?;
            }
        }
        Ok(())
    }

    pub fn create_http_job(&mut self, job: &NewHttpJob<'_>) -> Result<(), StoreError> {
        let now = now_epoch_secs();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO jobs (id, state, priority, backend, generation, created_at, updated_at)
             VALUES (?1, ?2, 0, 'native_http', ?3, ?4, ?4)",
            params![
                job.download_id.0 as i64,
                state_to_str(JobState::Downloading),
                job.generation.0 as i64,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO http_transfers (download_id, url, etag, last_modified, total_len, expected_hash_kind, expected_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                job.download_id.0 as i64,
                job.url,
                job.identity.etag,
                job.identity.last_modified,
                job.identity.total_len.map(|v| v as i64),
                job.expected_hash.map(|(kind, _)| kind),
                job.expected_hash.map(|(_, hex)| hex),
            ],
        )?;
        tx.execute(
            "INSERT INTO destinations (download_id, staging_path, destination_path, collision_policy)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                job.download_id.0 as i64,
                job.staging_path,
                job.destination_path,
                policy_to_str(CollisionPolicy::Rename)
            ],
        )?;
        for seg in job.segments {
            tx.execute(
                "INSERT INTO segments (download_id, segment_id, generation, start_offset, end_exclusive, committed_cursor)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    job.download_id.0 as i64,
                    seg.segment_id.0 as i64,
                    seg.generation.0 as i64,
                    seg.start as i64,
                    seg.end_exclusive as i64,
                    seg.committed_cursor as i64,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn allocate_download_id(&self) -> Result<DownloadId, StoreError> {
        let next: i64 =
            self.conn
                .query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM jobs", [], |row| {
                    row.get(0)
                })?;
        Ok(DownloadId(next as u64))
    }

    pub fn list_jobs(&self) -> Result<Vec<JobSummary>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT j.id, j.state, j.generation, h.url, h.total_len, d.staging_path,
                    d.destination_path, COALESCE(SUM(s.committed_cursor - s.start_offset), 0), j.auto_resume
             FROM jobs j
             JOIN http_transfers h ON h.download_id = j.id
             JOIN destinations d ON d.download_id = j.id
             LEFT JOIN segments s ON s.download_id = j.id
             GROUP BY j.id ORDER BY j.id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                DownloadId(row.get::<_, i64>(0)? as u64),
                row.get::<_, String>(1)?,
                Generation(row.get::<_, i64>(2)? as u64),
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)? as u64,
                row.get::<_, i64>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (
                download_id,
                state_s,
                generation,
                url,
                total,
                staging,
                destination,
                bytes,
                auto_resume,
            ) = item?;
            out.push(JobSummary {
                download_id,
                state: str_to_state(&state_s)?,
                generation,
                url,
                total_len: total.map(|v| v as u64),
                staging_path: staging,
                destination_path: destination,
                bytes_committed: bytes,
                auto_resume: auto_resume != 0,
            });
        }
        Ok(out)
    }

    pub fn load_job(&self, download_id: DownloadId) -> Result<Option<StoredJob>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT j.state, j.generation, h.url, h.etag, h.last_modified, h.total_len,
                        d.staging_path, d.destination_path, h.expected_hash_kind, h.expected_hash
                 FROM jobs j
                 JOIN http_transfers h ON h.download_id = j.id
                 JOIN destinations d ON d.download_id = j.id
                 WHERE j.id = ?1",
                params![download_id.0 as i64],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        Generation(row.get::<_, i64>(1)? as u64),
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            state_s,
            generation,
            url,
            etag,
            last_modified,
            total,
            staging,
            destination,
            hash_kind,
            hash_value,
        )) = row
        else {
            return Ok(None);
        };
        Ok(Some(StoredJob {
            download_id,
            state: str_to_state(&state_s)?,
            generation,
            url,
            identity: RepresentationIdentity {
                etag,
                last_modified,
                total_len: total.map(|v| v as u64),
            },
            expected_hash: match (hash_kind, hash_value) {
                (Some(kind), Some(hex)) => Some((kind, hex)),
                _ => None,
            },
            staging_path: staging,
            destination_path: destination,
            segments: self.load_segments(download_id)?,
        }))
    }

    pub fn delete_job(&mut self, download_id: DownloadId) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM jobs WHERE id = ?1",
            params![download_id.0 as i64],
        )?;
        Ok(changed > 0)
    }

    /// Records the final total length for transfers probed without `Content-Length`.
    pub fn record_total_len(
        &mut self,
        download_id: DownloadId,
        total_len: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE http_transfers SET total_len = ?1 WHERE download_id = ?2",
            params![total_len as i64, download_id.0 as i64],
        )?;
        Ok(())
    }

    /// Atomically replaces transfer identity + segments and bumps generation (resume/restart).
    pub fn reset_http_job(
        &mut self,
        download_id: DownloadId,
        generation: Generation,
        identity: &RepresentationIdentity,
        expected_hash: Option<&(String, String)>,
        segments: &[SegmentLease],
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE jobs SET generation = ?1, state = ?2, updated_at = ?3 WHERE id = ?4",
            params![
                generation.0 as i64,
                state_to_str(JobState::Downloading),
                now_epoch_secs(),
                download_id.0 as i64,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::StaleGeneration {
                download_id,
                expected: generation,
                actual: generation,
            });
        }
        tx.execute(
            "UPDATE http_transfers SET etag = ?1, last_modified = ?2, total_len = ?3,
                    expected_hash_kind = ?4, expected_hash = ?5
             WHERE download_id = ?6",
            params![
                identity.etag,
                identity.last_modified,
                identity.total_len.map(|v| v as i64),
                expected_hash.map(|(kind, _)| kind.as_str()),
                expected_hash.map(|(_, hex)| hex.as_str()),
                download_id.0 as i64,
            ],
        )?;
        tx.execute(
            "DELETE FROM finalization_intents WHERE download_id = ?1",
            params![download_id.0 as i64],
        )?;
        tx.execute(
            "DELETE FROM segments WHERE download_id = ?1",
            params![download_id.0 as i64],
        )?;
        for seg in segments {
            tx.execute(
                "INSERT INTO segments (download_id, segment_id, generation, start_offset, end_exclusive, committed_cursor)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    download_id.0 as i64,
                    seg.segment_id.0 as i64,
                    generation.0 as i64,
                    seg.start as i64,
                    seg.end_exclusive as i64,
                    seg.committed_cursor as i64,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically commits durably-synced cursors in a single transaction, enforcing generation and monotonicity.
    pub fn commit_segment_cursors(
        &mut self,
        download_id: DownloadId,
        generation: Generation,
        updates: &[(SegmentId, u64)],
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let db_gen: i64 = tx.query_row(
            "SELECT generation FROM jobs WHERE id = ?1",
            params![download_id.0 as i64],
            |row| row.get(0),
        )?;
        let expected_gen = Generation(db_gen as u64);
        if expected_gen != generation {
            return Err(StoreError::StaleGeneration {
                download_id,
                expected: expected_gen,
                actual: generation,
            });
        }

        for &(segment_id, new_cursor) in updates {
            let current: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT committed_cursor, end_exclusive FROM segments
                     WHERE download_id = ?1 AND segment_id = ?2 AND generation = ?3",
                    params![
                        download_id.0 as i64,
                        segment_id.0 as i64,
                        generation.0 as i64
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((db_cursor, _end)) = current else {
                return Err(StoreError::MissingSegment {
                    download_id,
                    segment_id,
                });
            };
            let db_cursor_u64 = db_cursor as u64;
            if new_cursor < db_cursor_u64 {
                return Err(StoreError::BackwardCursor {
                    download_id,
                    segment_id,
                    db: db_cursor_u64,
                    incoming: new_cursor,
                });
            }
            tx.execute(
                "UPDATE segments SET committed_cursor = ?1
                 WHERE download_id = ?2 AND segment_id = ?3 AND generation = ?4",
                params![
                    new_cursor as i64,
                    download_id.0 as i64,
                    segment_id.0 as i64,
                    generation.0 as i64,
                ],
            )?;
        }
        tx.execute(
            "UPDATE jobs SET updated_at = ?1 WHERE id = ?2",
            params![now_epoch_secs(), download_id.0 as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Dynamic segmentation: atomically shrink the donor lease to
    /// `donor_new_end` and insert the carved-off tail lease, in one
    /// generation-fenced transaction. Crash-safe by construction: either
    /// both changes land (resume sees the split) or neither does (resume
    /// re-downloads the tail idempotently at absolute offsets).
    pub fn split_segment_lease(
        &mut self,
        download_id: DownloadId,
        generation: Generation,
        donor_segment_id: SegmentId,
        donor_new_end: u64,
        new_lease: &SegmentLease,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let db_gen: i64 = tx.query_row(
            "SELECT generation FROM jobs WHERE id = ?1",
            params![download_id.0 as i64],
            |row| row.get(0),
        )?;
        let expected_gen = Generation(db_gen as u64);
        if expected_gen != generation {
            return Err(StoreError::StaleGeneration {
                download_id,
                expected: expected_gen,
                actual: generation,
            });
        }
        let updated = tx.execute(
            "UPDATE segments SET end_exclusive = ?1
             WHERE download_id = ?2 AND segment_id = ?3 AND generation = ?4",
            params![
                donor_new_end as i64,
                download_id.0 as i64,
                donor_segment_id.0 as i64,
                generation.0 as i64,
            ],
        )?;
        if updated != 1 {
            return Err(StoreError::MissingSegment {
                download_id,
                segment_id: donor_segment_id,
            });
        }
        tx.execute(
            "INSERT INTO segments (download_id, segment_id, generation, start_offset, end_exclusive, committed_cursor)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                download_id.0 as i64,
                new_lease.segment_id.0 as i64,
                new_lease.generation.0 as i64,
                new_lease.start as i64,
                new_lease.end_exclusive as i64,
                new_lease.committed_cursor as i64,
            ],
        )?;
        tx.execute(
            "UPDATE jobs SET updated_at = ?1 WHERE id = ?2",
            params![now_epoch_secs(), download_id.0 as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Seals and persists per-download request headers (replacing any
    /// previous record). The job row must already exist (FK). Header
    /// values never leave the sealed blob.
    pub fn put_download_headers(
        &mut self,
        key: &[u8; 32],
        key_id: KeyId,
        download_id: DownloadId,
        origin: &str,
        headers: &[(String, String)],
    ) -> Result<(), StoreError> {
        let plaintext = serde_json::to_vec(headers)
            .map_err(|e| StoreError::Secret(format!("header serialization failed: {e}")))?;
        let sealed = seal_secret(key, key_id, download_id.0, HEADERS_FIELD_TYPE, &plaintext)
            .map_err(|e| StoreError::Secret(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM credentials WHERE download_id = ?1 AND field_type = ?2",
            params![download_id.0 as i64, HEADERS_FIELD_TYPE],
        )?;
        tx.execute(
            "INSERT INTO credentials (download_id, origin, field_type, payload, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                download_id.0 as i64,
                origin,
                HEADERS_FIELD_TYPE,
                sealed,
                now_epoch_secs(),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Opens sealed per-download headers. `Ok(None)` = no record.
    /// Decryption/key mismatch is an error (fail-closed, ADR-0008).
    pub fn load_download_headers(
        &self,
        key: &[u8; 32],
        key_id: KeyId,
        download_id: DownloadId,
    ) -> Result<Option<Vec<(String, String)>>, StoreError> {
        let payload: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT payload FROM credentials
                 WHERE download_id = ?1 AND field_type = ?2 ORDER BY id DESC LIMIT 1",
                params![download_id.0 as i64, HEADERS_FIELD_TYPE],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let plaintext = open_secret(key, key_id, download_id.0, HEADERS_FIELD_TYPE, &payload)
            .map_err(|e| StoreError::Secret(e.to_string()))?;
        let headers: Vec<(String, String)> = serde_json::from_slice(&plaintext)
            .map_err(|e| StoreError::Secret(format!("sealed headers are corrupt: {e}")))?;
        Ok(Some(headers))
    }

    pub fn has_download_headers(&self, download_id: DownloadId) -> Result<bool, StoreError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM credentials WHERE download_id = ?1 AND field_type = ?2",
            params![download_id.0 as i64, HEADERS_FIELD_TYPE],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Purges sealed headers (on completion/removal, per ADR-0008 lifecycle).
    pub fn delete_download_headers(&mut self, download_id: DownloadId) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM credentials WHERE download_id = ?1 AND field_type = ?2",
            params![download_id.0 as i64, HEADERS_FIELD_TYPE],
        )?;
        Ok(())
    }

    pub fn load_segments(&self, download_id: DownloadId) -> Result<Vec<SegmentLease>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT segment_id, generation, start_offset, end_exclusive, committed_cursor
             FROM segments WHERE download_id = ?1 ORDER BY segment_id ASC",
        )?;
        let rows = stmt.query_map(params![download_id.0 as i64], |row| {
            Ok(SegmentLease {
                download_id,
                segment_id: SegmentId(row.get::<_, i64>(0)? as u32),
                generation: Generation(row.get::<_, i64>(1)? as u64),
                start: row.get::<_, i64>(2)? as u64,
                end_exclusive: row.get::<_, i64>(3)? as u64,
                committed_cursor: row.get::<_, i64>(4)? as u64,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn record_finalization_intent(
        &mut self,
        intent: &FinalizationIntent,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE jobs SET state = ?1, updated_at = ?2 WHERE id = ?3 AND generation = ?4",
            params![
                state_to_str(JobState::Finalizing),
                now_epoch_secs(),
                intent.download_id.0 as i64,
                intent.generation.0 as i64,
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO finalization_intents
             (download_id, generation, staging_path, destination_path, expected_len, sha256_hex, collision_policy)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                intent.download_id.0 as i64,
                intent.generation.0 as i64,
                intent.staging_path,
                intent.destination_path,
                intent.expected_len as i64,
                intent.sha256_hex,
                policy_to_str(intent.collision_policy),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_job_state(
        &mut self,
        download_id: DownloadId,
        generation: Generation,
        state: JobState,
    ) -> Result<(), StoreError> {
        let changed = self.conn.execute(
            "UPDATE jobs SET state = ?1, updated_at = ?2 WHERE id = ?3 AND generation = ?4",
            params![
                state_to_str(state),
                now_epoch_secs(),
                download_id.0 as i64,
                generation.0 as i64,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::StaleGeneration {
                download_id,
                expected: generation,
                actual: generation,
            });
        }
        Ok(())
    }

    /// Sets whether startup may auto-resume this job (false after explicit user pause).
    pub fn set_auto_resume(
        &mut self,
        download_id: DownloadId,
        generation: Generation,
        auto_resume: bool,
    ) -> Result<(), StoreError> {
        let changed = self.conn.execute(
            "UPDATE jobs SET auto_resume = ?1, updated_at = ?2 WHERE id = ?3 AND generation = ?4",
            params![
                if auto_resume { 1 } else { 0 },
                now_epoch_secs(),
                download_id.0 as i64,
                generation.0 as i64,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::StaleGeneration {
                download_id,
                expected: generation,
                actual: generation,
            });
        }
        Ok(())
    }

    /// Replaces the download URL (expired-link refresh on resume).
    pub fn set_http_url(&mut self, download_id: DownloadId, url: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE http_transfers SET url = ?1 WHERE download_id = ?2",
            params![url, download_id.0 as i64],
        )?;
        Ok(())
    }

    pub fn job_state(&self, download_id: DownloadId) -> Result<Option<JobState>, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT state FROM jobs WHERE id = ?1",
                params![download_id.0 as i64],
                |row| row.get(0),
            )
            .optional()?;
        raw.as_deref().map(str_to_state).transpose()
    }

    pub fn pending_finalization_intents(&self) -> Result<Vec<FinalizationIntent>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT f.download_id, f.generation, f.staging_path, f.destination_path,
                    f.expected_len, f.sha256_hex, f.collision_policy
             FROM finalization_intents f
             JOIN jobs j ON j.id = f.download_id
             WHERE j.state = 'Finalizing'",
        )?;
        let rows = stmt.query_map([], |row| {
            let policy_s: String = row.get(6)?;
            Ok((
                DownloadId(row.get::<_, i64>(0)? as u64),
                Generation(row.get::<_, i64>(1)? as u64),
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? as u64,
                row.get::<_, Option<String>>(5)?,
                policy_s,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (
                download_id,
                generation,
                staging_path,
                destination_path,
                expected_len,
                sha256_hex,
                policy_s,
            ) = item?;
            out.push(FinalizationIntent {
                download_id,
                generation,
                staging_path,
                destination_path,
                expected_len,
                sha256_hex,
                collision_policy: str_to_policy(&policy_s)?,
            });
        }
        Ok(out)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afflux_domain::segment::partition_static;

    #[test]
    fn rejects_backward_cursor_and_stale_generation() {
        let mut store = Store::open_in_memory().unwrap();
        let dl = DownloadId(1);
        let generation = Generation(1);
        let segs = partition_static(dl, generation, 1000, 2);
        let id = RepresentationIdentity {
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            total_len: Some(1000),
        };
        store
            .create_http_job(&NewHttpJob {
                download_id: dl,
                generation,
                url: "http://example/file",
                identity: &id,
                expected_hash: None,
                staging_path: "a.part",
                destination_path: "a",
                segments: &segs,
            })
            .unwrap();

        store
            .commit_segment_cursors(dl, generation, &[(SegmentId(0), 250)])
            .unwrap();

        assert!(matches!(
            store.commit_segment_cursors(dl, generation, &[(SegmentId(0), 200)]),
            Err(StoreError::BackwardCursor { .. })
        ));
        assert!(matches!(
            store.commit_segment_cursors(dl, Generation(2), &[(SegmentId(0), 300)]),
            Err(StoreError::StaleGeneration { .. })
        ));
    }

    #[test]
    fn download_headers_seal_roundtrip_replace_and_purge() {
        let mut store = Store::open_in_memory().unwrap();
        let dl = DownloadId(7);
        let generation = Generation(1);
        let segs = partition_static(dl, generation, 100, 1);
        let id = RepresentationIdentity {
            etag: None,
            last_modified: None,
            total_len: Some(100),
        };
        store
            .create_http_job(&NewHttpJob {
                download_id: dl,
                generation,
                url: "http://example/file",
                identity: &id,
                expected_hash: None,
                staging_path: "a.part",
                destination_path: "a",
                segments: &segs,
            })
            .unwrap();

        let key = [9u8; 32];
        let key_id = crate::crypto::KeyId::from([3u8; 8]);
        let wrong_key = [8u8; 32];

        assert!(!store.has_download_headers(dl).unwrap());
        assert!(
            store
                .load_download_headers(&key, key_id, dl)
                .unwrap()
                .is_none()
        );

        let headers = vec![("Authorization".to_owned(), "Bearer secret".to_owned())];
        store
            .put_download_headers(&key, key_id, dl, "http://example", &headers)
            .unwrap();
        assert!(store.has_download_headers(dl).unwrap());
        assert_eq!(
            store.load_download_headers(&key, key_id, dl).unwrap(),
            Some(headers)
        );
        // Wrong key fails closed.
        assert!(matches!(
            store.load_download_headers(&wrong_key, key_id, dl),
            Err(StoreError::Secret(_))
        ));

        // Replace semantics: second put wins, single record.
        let headers2 = vec![("Cookie".to_owned(), "sid=1".to_owned())];
        store
            .put_download_headers(&key, key_id, dl, "http://example", &headers2)
            .unwrap();
        assert_eq!(
            store.load_download_headers(&key, key_id, dl).unwrap(),
            Some(headers2)
        );

        store.delete_download_headers(dl).unwrap();
        assert!(!store.has_download_headers(dl).unwrap());
        assert_eq!(
            origin_of_url("https://user:pw@ex.com:8443/a?b=1"),
            "https://ex.com:8443"
        );
    }
}
