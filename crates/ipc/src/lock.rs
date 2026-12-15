use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LockError {
    #[error("data directory {0} is already owned by another active Afflux process")]
    AlreadyOwned(PathBuf),
    #[error("failed to lock data directory: {0}")]
    Io(#[from] io::Error),
}

/// Exclusive OS file lock enforcing `I-08` (single database/transfer owner per data directory).
pub struct DataDirLock {
    _file: File,
    path: PathBuf,
}

impl DataDirLock {
    pub fn try_acquire(data_dir: &Path) -> Result<Self, LockError> {
        std::fs::create_dir_all(data_dir)?;
        let lock_path = data_dir.join("afflux.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        match file.try_lock() {
            Ok(()) => Ok(Self {
                _file: file,
                path: lock_path,
            }),
            Err(TryLockError::WouldBlock) => Err(LockError::AlreadyOwned(data_dir.to_path_buf())),
            Err(TryLockError::Error(err)) => Err(LockError::Io(err)),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn gate4_exclusive_data_dir_lock_blocks_second_owner_until_exit() {
        let dir = tempdir().unwrap();
        let owner1 = DataDirLock::try_acquire(dir.path()).unwrap();
        assert!(matches!(
            DataDirLock::try_acquire(dir.path()),
            Err(LockError::AlreadyOwned(_))
        ));

        drop(owner1);
        let _owner2 = DataDirLock::try_acquire(dir.path()).unwrap();
    }
}
