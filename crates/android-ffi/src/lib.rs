use afflux_ipc::{DataDirLock, IpcJobView};
use afflux_service::{AddSpec, RetryPolicy, ServiceHandle};
use std::path::PathBuf;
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
    data_dir: PathBuf,
    service: Mutex<Option<ServiceHandle>>,
    /// Download dir from the last successful `start_service`, retained so a
    /// stopped actor can be restarted transparently by later calls.
    download_dir: Mutex<Option<String>>,
}

fn transfer_err(reason: String) -> FfiError {
    FfiError::Transfer { reason }
}

/// Writes one line to Android logcat (tag `afflux`); stderr is a /dev/null
/// sink in release app processes, so `eprintln!` alone loses diagnostics.
fn log_error(tag: &str, msg: &str) {
    #[cfg(target_os = "android")]
    {
        // `__android_log_write` from <android/log.h> (liblog), not bound in
        // the `libc` crate. Priority 6 is ANDROID_LOG_ERROR.
        unsafe extern "C" {
            fn __android_log_write(prio: i32, tag: *const u8, text: *const u8) -> i32;
        }
        if let (Ok(tag_c), Ok(msg_c)) = (std::ffi::CString::new(tag), std::ffi::CString::new(msg)) {
            // SAFETY: tag_c/msg_c are NUL-terminated C strings owned by this
            // frame; their pointers stay valid for the synchronous call.
            unsafe { __android_log_write(6, tag_c.as_ptr().cast(), msg_c.as_ptr().cast()) };
        }
    }
    #[cfg(not(target_os = "android"))]
    eprintln!("{tag}: {msg}");
}

/// Forwards Rust panics (e.g. inside the service actor task, which would
/// otherwise vanish with the task and surface only as a dropped reply) to
/// logcat and appends them to `<data_dir>/panic.log`.
fn install_panic_hook(data_dir: PathBuf) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            default_hook(info);
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_owned()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "Box<dyn Any>".to_owned()
            };
            let loc = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_default();
            let msg = format!(
                "panic in thread '{}': {payload} at {loc}",
                std::thread::current().name().unwrap_or("<unnamed>")
            );
            log_error("afflux", &msg);
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(data_dir.join("panic.log"))
            {
                use std::io::Write;
                let _ = writeln!(file, "{msg}");
            }
        }));
    });
}

#[uniffi::export]
impl AndroidEngine {
    #[uniffi::constructor]
    pub fn new(data_dir: String) -> Result<Self, FfiError> {
        let data_dir = PathBuf::from(data_dir);
        install_panic_hook(data_dir.clone());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| transfer_err(e.to_string()))?;
        Ok(Self {
            runtime,
            data_dir,
            service: Mutex::new(None),
            download_dir: Mutex::new(None),
        })
    }

    /// Starts the embedded `afflux-service` actor (ADR-0011 hosting model),
    /// acquiring the exclusive data-dir lock. Idempotent while the actor is
    /// alive; if it has stopped (shutdown, panic, runtime teardown) it is
    /// restarted from the retained `download_dir`. Must be called from a
    /// non-runtime thread (it block_on's startup).
    pub fn start_service(&self, download_dir: String) -> Result<(), FfiError> {
        self.ensure_service(&download_dir)?;
        Ok(())
    }

    pub fn list_jobs(&self) -> Result<Vec<JobViewRecord>, FfiError> {
        let handle = self.service_handle()?;
        self.runtime
            .block_on(handle.list())
            .map(|views| views.into_iter().map(JobViewRecord::from).collect())
            .map_err(transfer_err)
    }

    /// Queues a download in the service. Returns after the job has been
    /// probed and created, so probe/creation failures surface to the UI
    /// as errors instead of vanishing into a detached thread; the UI
    /// observes progress via `list_jobs` polling. Blocks for the probe
    /// duration — callers use a background thread.
    pub fn add_download(&self, url: String, name: Option<String>) -> Result<(), FfiError> {
        let handle = self.service_handle()?;
        self.runtime
            .block_on(handle.queue(AddSpec {
                url,
                dir: None,
                name,
                segments: afflux_service::DEFAULT_SEGMENTS,
                rate_limit_bps: None,
                expected_hash: None,
                request_headers: Vec::new(),
            }))
            .map(|_| ())
            .map_err(transfer_err)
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
                log_error("afflux", &format!("resume_job {id} failed: {e}"));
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

/// A cached handle only counts as usable while its actor is alive: the
/// shutdown watch reads `true` after an explicit shutdown, and its sender
/// disappearing (`has_changed` error) means the actor task ended early
/// (panic or teardown) without setting it.
fn handle_is_alive(handle: &ServiceHandle) -> bool {
    let watch = handle.shutdown_watch();
    match watch.has_changed() {
        Ok(_) => !*watch.borrow(),
        Err(_) => false,
    }
}

// Non-exported helper (must stay out of the #[uniffi::export] impl block).
impl AndroidEngine {
    /// Returns the live service handle, (re)starting the actor with
    /// `download_dir` when it is not running yet or has stopped. The lock
    /// from a stopped actor is released as its task ends, so a restart that
    /// races that teardown can briefly fail with `AlreadyOwned`; callers
    /// (the UI polls every second) simply retry.
    fn ensure_service(&self, download_dir: &str) -> Result<ServiceHandle, FfiError> {
        let mut guard = self
            .service
            .lock()
            .map_err(|e| transfer_err(e.to_string()))?;
        if let Some(handle) = guard.as_ref().filter(|h| handle_is_alive(h)) {
            return Ok(handle.clone());
        }
        *guard = None;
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
        *guard = Some(handle.clone());
        if let Ok(mut slot) = self.download_dir.lock() {
            *slot = Some(download_dir.to_owned());
        }
        Ok(handle)
    }

    fn service_handle(&self) -> Result<ServiceHandle, FfiError> {
        {
            let guard = self
                .service
                .lock()
                .map_err(|e| transfer_err(e.to_string()))?;
            if let Some(handle) = guard.as_ref().filter(|h| handle_is_alive(h)) {
                return Ok(handle.clone());
            }
        }
        let download_dir = self
            .download_dir
            .lock()
            .map_err(|e| transfer_err(e.to_string()))?
            .clone()
            .ok_or_else(|| {
                transfer_err("service not started; call startService first".to_owned())
            })?;
        self.ensure_service(&download_dir)
    }
}

/// Probes whether a duplicated Unix/Android FD supports seekable random-access `pwrite` and `sync_data`.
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
        // SAFETY: `raw_fd` is a valid non-negative descriptor borrowed only for `try_clone_to_owned`.
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
        let dup_fd = borrowed
            .try_clone_to_owned()
            .map_err(|e| FfiError::StorageProbe {
                reason: e.to_string(),
            })?;
        // SAFETY: `dup_fd` is a freshly duplicated owned FD; ownership transfers cleanly to `File`.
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
    fn service_starts_lists_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("afflux-ffi-svc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        let engine = AndroidEngine::new(dir.to_string_lossy().into_owned()).unwrap();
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

    #[test]
    fn service_restarts_after_actor_stops() {
        use std::time::{Duration, Instant};

        let dir =
            std::env::temp_dir().join(format!("afflux-ffi-svc-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        let engine = AndroidEngine::new(dir.to_string_lossy().into_owned()).unwrap();
        engine
            .start_service(dir.join("downloads").to_string_lossy().into_owned())
            .unwrap();
        assert_eq!(engine.list_jobs().unwrap(), Vec::<JobViewRecord>::new());

        // Stop the actor the way a service shutdown would; the cached handle
        // is now dead and must not be handed out again.
        let handle = engine.service.lock().unwrap().clone().unwrap();
        engine.runtime.block_on(handle.shutdown());

        // Listing restarts the actor transparently. The stopped actor
        // releases the data-dir lock as its task ends, so allow a brief
        // retry window (the Android UI polls every second).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match engine.list_jobs() {
                Ok(jobs) => {
                    assert_eq!(jobs, Vec::<JobViewRecord>::new());
                    break;
                }
                Err(e) => {
                    assert!(
                        Instant::now() < deadline,
                        "service did not restart after actor stopped: {e}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        // Still fully functional after the restart.
        assert!(engine.pause_job(999).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
