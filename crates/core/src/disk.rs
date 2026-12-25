//! Best-effort cross-platform free disk space checks (zero external crates).

use crate::error::CoreError;
use std::path::Path;

/// Returns available bytes for the current user on the volume containing `path`,
/// or `None` if the OS query fails or is unsupported.
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let target = if path.exists() {
        path
    } else {
        path.ancestors().find(|p| p.exists())?
    };
    available_disk_bytes_os(target)
}

/// Checks that `path`'s filesystem has at least `required_bytes` available (with a
/// small 1 MiB safety margin when `required_bytes > 0`).
pub fn ensure_disk_space(path: &Path, required_bytes: u64) -> Result<(), CoreError> {
    if required_bytes == 0 {
        return Ok(());
    }
    let Some(free) = available_disk_bytes(path) else {
        // Fail open when filesystem cannot be queried (e.g., unusual network mounts);
        // write errors still surface as CoreError::DiskFull reactively.
        return Ok(());
    };
    let needed = required_bytes.saturating_add(1024 * 1024);
    if free < needed {
        return Err(CoreError::DiskFull(format!(
            "need at least {:.1} MiB free in {}, only {:.1} MiB available",
            needed as f64 / (1024.0 * 1024.0),
            path.display(),
            free as f64 / (1024.0 * 1024.0),
        )));
    }
    Ok(())
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn available_disk_bytes_os(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `libc::statvfs` is a plain C struct where zero-initialization is valid.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated path and `stat` is a writable stack struct.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    #[allow(clippy::useless_conversion)]
    let avail: u64 = stat.f_bavail.into();
    #[allow(clippy::useless_conversion)]
    let frsize: u64 = stat.f_frsize.into();
    #[allow(clippy::useless_conversion)]
    let bsize: u64 = if frsize > 0 {
        frsize
    } else {
        stat.f_bsize.into()
    };
    Some(avail.saturating_mul(bsize))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn available_disk_bytes_os(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut free_available: u64 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `free_available` is a valid writable pointer.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free_available)
}

#[cfg(not(any(unix, windows)))]
fn available_disk_bytes_os(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_nonzero_free_space_for_tempdir_and_rejects_absurd_size() {
        let tmp = tempfile::tempdir().unwrap();
        let free = available_disk_bytes(tmp.path()).expect("free bytes");
        assert!(free > 0);
        assert!(ensure_disk_space(tmp.path(), 0).is_ok());
        assert!(matches!(
            ensure_disk_space(tmp.path(), u64::MAX / 2),
            Err(CoreError::DiskFull(_))
        ));
    }
}
