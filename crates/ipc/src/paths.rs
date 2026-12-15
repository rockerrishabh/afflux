use crate::IpcEndpoint;
use std::path::{Path, PathBuf};

/// Data directory holding `afflux.db` and the staging `.part` files.
#[must_use]
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("AFFLUX_DATA_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("afflux");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("afflux");
        }
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("afflux");
    }
    PathBuf::from(".afflux")
}

/// Default destination directory for new downloads.
#[must_use]
pub fn download_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("AFFLUX_DOWNLOAD_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
        && !home.trim().is_empty()
    {
        let downloads = PathBuf::from(home).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    data_dir().join("downloads")
}

/// IPC endpoint for the daemon serving `dir`. The instance tag embeds a hash of
/// the absolute data-dir path so distinct data dirs (and parallel tests) never
/// collide on the OS pipe/socket name.
#[must_use]
pub fn daemon_endpoint(dir: &Path) -> IpcEndpoint {
    use std::hash::{Hash, Hasher};
    let absolute = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    absolute.hash(&mut hasher);
    IpcEndpoint::for_data_dir(dir, &format!("daemon-{:x}", hasher.finish()))
}
