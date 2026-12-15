use std::path::{Component, Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathSafetyError {
    #[error("empty or invalid filename")]
    InvalidFilename,
    #[error("filename escapes authorized destination directory")]
    PathEscape,
    #[error("symlink or reparse point rejected in destination path: {0}")]
    SymlinkOrReparseRejected(String),
}

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Cleans an untrusted filename from `Content-Disposition` or URL (SEC-01).
pub fn sanitize_filename(raw: &str) -> Result<String, PathSafetyError> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let mut cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();

    cleaned = cleaned.trim_matches([' ', '.']).to_owned();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(PathSafetyError::InvalidFilename);
    }

    let stem = cleaned.split('.').next().unwrap_or(&cleaned);
    if WINDOWS_RESERVED.contains(&stem.to_ascii_uppercase().as_str()) {
        cleaned = format!("_{cleaned}");
    }

    Ok(cleaned)
}

/// Resolves `filename` strictly inside `authorized_dir`, rejecting traversal, UNC, and symlinks/reparse points.
pub fn resolve_authorized_destination(
    authorized_dir: &Path,
    untrusted_filename: &str,
) -> Result<PathBuf, PathSafetyError> {
    let safe_name = sanitize_filename(untrusted_filename)?;
    let rel = Path::new(&safe_name);
    for comp in rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(PathSafetyError::PathEscape);
        }
    }

    let candidate = authorized_dir.join(rel);
    if let Ok(meta) = std::fs::symlink_metadata(authorized_dir)
        && meta.file_type().is_symlink()
    {
        return Err(PathSafetyError::SymlinkOrReparseRejected(
            authorized_dir.display().to_string(),
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&candidate)
        && meta.file_type().is_symlink()
    {
        return Err(PathSafetyError::SymlinkOrReparseRejected(
            candidate.display().to_string(),
        ));
    }
    Ok(candidate)
}

/// Resolves `filename` inside `dir`, renaming (`name (1).ext`) on collision.
/// Never returns a path that escapes `dir` (see `resolve_authorized_destination`).
pub fn resolve_unique_destination(dir: &Path, filename: &str) -> Result<PathBuf, PathSafetyError> {
    std::fs::create_dir_all(dir).map_err(|_| PathSafetyError::InvalidFilename)?;
    let candidate = resolve_authorized_destination(dir, filename)?;
    if !candidate.exists() {
        return Ok(candidate);
    }
    let stem = candidate
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    let ext = candidate
        .extension()
        .map(|s| s.to_string_lossy().into_owned());
    for n in 1..10000u32 {
        let name = match &ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let next = dir.join(&name);
        if !next.exists() {
            return Ok(next);
        }
    }
    Err(PathSafetyError::InvalidFilename)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_traversal_ads_and_windows_reserved_names() {
        assert_eq!(
            sanitize_filename("../../Windows/system32/evil.exe").unwrap(),
            "evil.exe"
        );
        assert_eq!(sanitize_filename("file.txt:zone").unwrap(), "file.txt_zone");
        assert_eq!(sanitize_filename("CON.txt").unwrap(), "_CON.txt");
        assert_eq!(sanitize_filename("nul").unwrap(), "_nul");
        assert!(sanitize_filename("..").is_err());
    }
}
