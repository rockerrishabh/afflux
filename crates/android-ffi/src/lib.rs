use afflux_core::{SegmentedDownloadRequest, build_http1_client, download_static_segmented};
use afflux_domain::{DownloadId, Generation};
use afflux_ipc::{DataDirLock, IpcJobView};
use afflux_service::{AddSpec, RetryPolicy, ServiceHandle};
use afflux_store::Store;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;

uniffi::setup_scaffolding!();

#[derive(Debug, Error, uniffi::Error)]
pub enum FfiError {
    #[error("storage capability check failed: {reason}")]
    StorageProbe { reason: String },
    #[error("download failed: {reason}")]
    Transfer { reason: String },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct StorageCapabilityReport {
    pub seekable_random_access: bool,
    pub sync_data_supported: bool,
    pub requires_app_staging: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Gate6Checkpoint {
    pub tick: u32,
    pub total: u32,
    pub state: String,
    pub generation: u64,
    pub network_drops: u32,
}

const GATE6_CHECKPOINT_KEY: &str = "gate6_checkpoint";

/// Job snapshot for the Android UI (mirrors `afflux_ipc::IpcJobView`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct JobViewRecord {
    pub id: u64,
    pub state: String,
    pub generation: u64,
    pub url: String,
    pub total_len: Option<u64>,
    pub bytes_committed: u64,
    pub staging_path: String,
    pub destination_path: String,
}

impl From<IpcJobView> for JobViewRecord {
    fn from(view: IpcJobView) -> Self {
        Self {
            id: view.id,
            state: view.state,
            generation: view.generation,
            url: view.url,
            total_len: view.total_len,
            bytes_committed: view.bytes_committed,
            staging_path: view.staging_path,
            destination_path: view.destination_path,
        }
    }
}

#[derive(uniffi::Object)]
pub struct AndroidEngine {
    runtime: tokio::runtime::Runtime,
    store: Mutex<Store>,
    data_dir: PathBuf,
    service: Mutex<Option<ServiceHandle>>,
}

fn transfer_err(reason: String) -> FfiError {
    FfiError::Transfer { reason }
}

#[uniffi::export]
impl AndroidEngine {
    #[uniffi::constructor]
    pub fn new(db_path: String) -> Result<Self, FfiError> {
        let store = Store::open(Path::new(&db_path)).map_err(|e| FfiError::Transfer {
            reason: e.to_string(),
        })?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| FfiError::Transfer {
                reason: e.to_string(),
            })?;
        let data_dir = Path::new(&db_path)
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        Ok(Self {
            runtime,
            store: Mutex::new(store),
            data_dir,
            service: Mutex::new(None),
        })
    }

    pub fn download_to_staging(
        &self,
        download_id: u64,
        url: String,
        staging_path: String,
        destination_path: String,
    ) -> Result<(), FfiError> {
        let client = build_http1_client().map_err(|e| FfiError::Transfer {
            reason: e.to_string(),
        })?;
        let mut store = self.store.lock().map_err(|e| FfiError::Transfer {
            reason: e.to_string(),
        })?;
        self.runtime
            .block_on(download_static_segmented(
                &client,
                &mut store,
                &SegmentedDownloadRequest {
                    download_id: DownloadId(download_id),
                    generation: Generation(1),
                    url: &url,
                    staging_path: Path::new(&staging_path),
                    destination_path: Path::new(&destination_path),
                    segments_count: 4,
                    per_origin_limit: 4,
                },
            ))
            .map_err(|e| FfiError::Transfer {
                reason: e.to_string(),
            })
    }

    pub fn record_gate6_checkpoint(
        &self,
        tick: u32,
        total: u32,
        state: String,
        generation: u64,
        network_drops: u32,
    ) -> Result<(), FfiError> {
        let sanitized_state = state.replace('|', "_");
        let encoded = format!("{tick}|{total}|{generation}|{network_drops}|{sanitized_state}");
        let mut store = self.store.lock().map_err(|e| FfiError::Transfer {
            reason: e.to_string(),
        })?;
        store
            .set_setting(GATE6_CHECKPOINT_KEY, &encoded)
            .map_err(|e| FfiError::Transfer {
                reason: e.to_string(),
            })
    }

    pub fn load_gate6_checkpoint(&self) -> Result<Option<Gate6Checkpoint>, FfiError> {
        let store = self.store.lock().map_err(|e| FfiError::Transfer {
            reason: e.to_string(),
        })?;
        let raw = store
            .get_setting(GATE6_CHECKPOINT_KEY)
            .map_err(|e| FfiError::Transfer {
                reason: e.to_string(),
            })?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut parts = raw.splitn(5, '|');
        let (Some(tick), Some(total), Some(generation), Some(network_drops), Some(state)) = (
            parts.next().and_then(|s| s.parse().ok()),
            parts.next().and_then(|s| s.parse().ok()),
            parts.next().and_then(|s| s.parse().ok()),
            parts.next().and_then(|s| s.parse().ok()),
            parts.next(),
        ) else {
            return Ok(None);
        };
        Ok(Some(Gate6Checkpoint {
            tick,
            total,
            state: state.to_owned(),
            generation,
            network_drops,
        }))
    }

    pub fn reset_gate6_checkpoint(&self) -> Result<(), FfiError> {
        let mut store = self.store.lock().map_err(|e| FfiError::Transfer {
            reason: e.to_string(),
        })?;
        store
            .set_setting(GATE6_CHECKPOINT_KEY, "")
            .map_err(|e| FfiError::Transfer {
                reason: e.to_string(),
            })
    }

    /// Starts the embedded `afflux-service` actor (ADR-0011 hosting model),
    /// acquiring the exclusive data-dir lock. Idempotent: later calls are
    /// no-ops. `download_dir` is the default destination for new jobs.
    /// Must be called from a non-runtime thread (it block_on's startup).
    pub fn start_service(&self, download_dir: String) -> Result<(), FfiError> {
        {
            let guard = self
                .service
                .lock()
                .map_err(|e| transfer_err(e.to_string()))?;
            if guard.is_some() {
                return Ok(());
            }
        }
        let lock =
            DataDirLock::try_acquire(&self.data_dir).map_err(|e| transfer_err(e.to_string()))?;
        let handle = self
            .runtime
            .block_on(ServiceHandle::start_with_policy(
                self.data_dir.clone(),
                PathBuf::from(download_dir),
                lock,
                RetryPolicy::default(),
            ))
            .map_err(|e| transfer_err(e.to_string()))?;
        let mut guard = self
            .service
            .lock()
            .map_err(|e| transfer_err(e.to_string()))?;
        *guard = Some(handle);
        Ok(())
    }

    pub fn list_jobs(&self) -> Result<Vec<JobViewRecord>, FfiError> {
        let handle = self.service_handle()?;
        self.runtime
            .block_on(handle.list())
            .map(|views| views.into_iter().map(JobViewRecord::from).collect())
            .map_err(transfer_err)
    }

    /// Queues a download in the service and returns immediately. The
    /// service `add` call resolves only at completion, so it runs on a
    /// detached thread; the UI observes the job via `list_jobs` polling.
    pub fn add_download(&self, url: String, name: Option<String>) -> Result<(), FfiError> {
        let handle = self.service_handle()?;
        let runtime_handle = self.runtime.handle().clone();
        std::thread::spawn(move || {
            let result = runtime_handle.block_on(handle.add(AddSpec {
                url,
                dir: None,
                name,
                segments: afflux_service::DEFAULT_SEGMENTS,
                rate_limit_bps: None,
                expected_hash: None,
                request_headers: Vec::new(),
            }));
            if let Err(e) = result {
                eprintln!("afflux-android: add_download failed: {e}");
            }
        });
        Ok(())
    }

    pub fn pause_job(&self, id: u64) -> Result<JobViewRecord, FfiError> {
        let handle = self.service_handle()?;
        self.runtime
            .block_on(handle.pause(id))
            .map(JobViewRecord::from)
            .map_err(transfer_err)
    }

    /// Fire-and-forget like `add_download` (service resume resolves at
    /// completion); the UI observes state via `list_jobs` polling.
    pub fn resume_job(&self, id: u64) -> Result<(), FfiError> {
        let handle = self.service_handle()?;
        let runtime_handle = self.runtime.handle().clone();
        std::thread::spawn(move || {
            if let Err(e) = runtime_handle.block_on(handle.resume(id, None, None, None)) {
                eprintln!("afflux-android: resume_job {id} failed: {e}");
            }
        });
        Ok(())
    }

    pub fn remove_job(&self, id: u64) -> Result<JobViewRecord, FfiError> {
        let handle = self.service_handle()?;
        self.runtime
            .block_on(handle.remove(id))
            .map(JobViewRecord::from)
            .map_err(transfer_err)
    }
}

// Non-exported helper (must stay out of the #[uniffi::export] impl block).
impl AndroidEngine {
    fn service_handle(&self) -> Result<ServiceHandle, FfiError> {
        self.service
            .lock()
            .map_err(|e| transfer_err(e.to_string()))?
            .clone()
            .ok_or_else(|| transfer_err("service not started; call startService first".to_owned()))
    }
}

/// Probes whether a duplicated Unix/Android FD supports seekable random-access `pwrite` and `sync_data` (Gate 7).
#[uniffi::export]
pub fn probe_fd_capabilities(raw_fd: i32) -> Result<StorageCapabilityReport, FfiError> {
    if raw_fd < 0 {
        return Err(FfiError::StorageProbe {
            reason: "negative file descriptor".to_owned(),
        });
    }

    #[cfg(unix)]
    {
        use std::os::fd::{BorrowedFd, FromRawFd};
        use std::os::unix::fs::FileExt;
        // Duplicate the FD so Rust owns an independent descriptor without closing Kotlin's FD.
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
        let dup_fd = borrowed
            .try_clone_to_owned()
            .map_err(|e| FfiError::StorageProbe {
                reason: e.to_string(),
            })?;
        let file =
            unsafe { std::fs::File::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(dup_fd)) };

        let seekable_random_access = file.write_all_at(&[0u8], 0).is_ok();
        let sync_data_supported = file.sync_data().is_ok();
        let requires_app_staging = !(seekable_random_access && sync_data_supported);

        Ok(StorageCapabilityReport {
            seekable_random_access,
            sync_data_supported,
            requires_app_staging,
        })
    }

    #[cfg(not(unix))]
    {
        let _ = raw_fd;
        Ok(StorageCapabilityReport {
            seekable_random_access: false,
            sync_data_supported: false,
            requires_app_staging: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate6_checkpoint_persists_across_engine_reopen() {
        let dir = std::env::temp_dir().join(format!("afflux-ffi-g6-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("gate6.db");
        let _ = std::fs::remove_file(&db_path);

        {
            let engine = AndroidEngine::new(db_path.to_string_lossy().into_owned()).unwrap();
            assert_eq!(engine.load_gate6_checkpoint().unwrap(), None);
            engine
                .record_gate6_checkpoint(14, 30, "paused_os".to_owned(), 2, 1)
                .unwrap();
        }

        let reopened = AndroidEngine::new(db_path.to_string_lossy().into_owned()).unwrap();
        let cp = reopened.load_gate6_checkpoint().unwrap().unwrap();
        assert_eq!(
            cp,
            Gate6Checkpoint {
                tick: 14,
                total: 30,
                state: "paused_os".to_owned(),
                generation: 2,
                network_drops: 1,
            }
        );
        reopened.reset_gate6_checkpoint().unwrap();
        assert_eq!(reopened.load_gate6_checkpoint().unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_starts_lists_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("afflux-ffi-svc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join("afflux.db"));
        let db_path = dir.join("afflux.db");

        let engine = AndroidEngine::new(db_path.to_string_lossy().into_owned()).unwrap();
        // list before start must fail cleanly.
        assert!(engine.list_jobs().is_err());

        engine
            .start_service(dir.join("downloads").to_string_lossy().into_owned())
            .unwrap();
        // Idempotent second start.
        engine
            .start_service(dir.join("downloads").to_string_lossy().into_owned())
            .unwrap();

        assert_eq!(engine.list_jobs().unwrap(), Vec::<JobViewRecord>::new());
        // Unknown job errors surface, not panics.
        assert!(engine.pause_job(999).is_err());
        assert!(engine.remove_job(999).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
