use afflux_core::{SegmentedDownloadRequest, build_http1_client, download_static_segmented};
use afflux_domain::{DownloadId, Generation};
use afflux_store::Store;
use std::path::Path;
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

#[derive(uniffi::Object)]
pub struct AndroidEngine {
    runtime: tokio::runtime::Runtime,
    store: Mutex<Store>,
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
        Ok(Self {
            runtime,
            store: Mutex::new(store),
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
