use afflux_core::EngineError;
use afflux_ipc::{DataDirLock, LockError};
pub use afflux_ipc::{IpcJobView, daemon_endpoint, data_dir, download_dir};
pub use afflux_service::{ReconcileReport, reconcile, view_from_summary};
use afflux_store::{Store, StoreError};
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Lock(#[from] LockError),
    #[error("service error: {0}")]
    Service(#[from] afflux_service::ServiceError),
    #[error("{0}")]
    Message(String),
}

pub fn open_store() -> Result<(Store, PathBuf), CliError> {
    let dir = data_dir();
    std::fs::create_dir_all(dir.join("staging"))?;
    let store = Store::open(&dir.join("afflux.db"))?;
    Ok((store, dir))
}

/// Opens the store holding the exclusive data-dir lock.
pub fn open_store_exclusive() -> Result<(Store, PathBuf, DataDirLock), CliError> {
    let dir = data_dir();
    std::fs::create_dir_all(dir.join("staging"))?;
    let lock = DataDirLock::try_acquire(&dir)?;
    let store = Store::open(&dir.join("afflux.db"))?;
    Ok((store, dir, lock))
}
