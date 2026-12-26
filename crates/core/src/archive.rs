//! Pure-Rust safe archive extraction (`ZIP`, `TAR`, `GZ`, `XZ`, `7z`) plus optional
//! user-configured external extractor (`7z`/`unrar` via explicit absolute path only).
//!
//! Security & safety invariants:
//! - Aggregate extracted cap: `20 GiB` ([`MAX_EXTRACTED_BYTES`]).
//! - Compression ratio cap: `100:1` ([`MAX_COMPRESSION_RATIO`], with `1 MiB` header slack).
//! - Entry count cap: `50,000` ([`MAX_ARCHIVE_ENTRIES`]).
//! - Strict Zip-Slip guard: rejects `..`, absolute paths, drive prefixes, NUL bytes,
//!   and any canonical escape outside the staging directory.
//! - Refuses symlinks, hardlinks, FIFOs, sockets, and device nodes.
//! - Extracts into a unique staging dir and publishes into `<archive-stem>/` (flattening
//!   when the archive wraps a single top-level directory).
//! - Keeps the original archive by default (`delete_after = false`).
//! - External extractor is **never** bundled and **never** looked up on `PATH`.

use crate::error::CoreError;
use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

pub const MAX_EXTRACTED_BYTES: u64 = 20 * 1024 * 1024 * 1024;
pub const MAX_COMPRESSION_RATIO: u64 = 100;
pub const MAX_ARCHIVE_ENTRIES: usize = 50_000;
const RATIO_SLACK_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    TarXz,
    Gz,
    Xz,
    SevenZ,
    Rar,
}

#[derive(Debug, Clone)]
pub struct ExtractArchiveOptions {
    pub delete_after: bool,
    pub passwords: Vec<String>,
    /// Explicit absolute path to user-installed `7z` or `unrar` binary (never `PATH` lookup).
    pub external_tool_path: Option<PathBuf>,
    pub max_extracted_bytes: u64,
    pub max_compression_ratio: u64,
    pub max_entries: usize,
}

impl Default for ExtractArchiveOptions {
    fn default() -> Self {
        Self {
            delete_after: false,
            passwords: Vec::new(),
            external_tool_path: None,
            max_extracted_bytes: MAX_EXTRACTED_BYTES,
            max_compression_ratio: MAX_COMPRESSION_RATIO,
            max_entries: MAX_ARCHIVE_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractResult {
    pub output_dir: PathBuf,
    pub extracted_files: usize,
    pub extracted_bytes: u64,
    pub format: ArchiveFormat,
    #[serde(default)]
    pub delete_warning: Option<String>,
}

/// Detects archive format from filename (compound extensions checked first).
pub fn detect_archive_format(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(ArchiveFormat::TarGz)
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        Some(ArchiveFormat::TarXz)
    } else if name.ends_with(".tar") {
        Some(ArchiveFormat::Tar)
    } else if name.ends_with(".zip") {
        Some(ArchiveFormat::Zip)
    } else if name.ends_with(".7z") {
        Some(ArchiveFormat::SevenZ)
    } else if name.ends_with(".gz") {
        Some(ArchiveFormat::Gz)
    } else if name.ends_with(".xz") {
        Some(ArchiveFormat::Xz)
    } else if name.ends_with(".rar") {
        Some(ArchiveFormat::Rar)
    } else {
        None
    }
}

/// Validates that an optional external extractor path is absolute and points to a regular file.
pub fn validate_external_extractor_path(path: &Path) -> Result<PathBuf, CoreError> {
    if !path.is_absolute() {
        return Err(CoreError::InvalidRequest(
            "external extractor path must be absolute".into(),
        ));
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|e| CoreError::InvalidRequest(format!("external extractor unavailable: {e}")))?;
    if !meta.is_file() {
        return Err(CoreError::InvalidRequest(
            "external extractor path must be a regular file".into(),
        ));
    }
    Ok(path.to_path_buf())
}

/// Extracts `archive_path` safely into a `<archive-stem>/` subfolder beside the archive
/// (flattening if the archive wraps a single top-level directory).
pub fn extract_archive_safe(
    archive_path: &Path,
    opts: &ExtractArchiveOptions,
) -> Result<ExtractResult, CoreError> {
    let format = detect_archive_format(archive_path)
        .ok_or_else(|| CoreError::InvalidRequest("unsupported archive format".into()))?;
    let archive_meta = fs::metadata(archive_path)?;
    if !archive_meta.is_file() {
        return Err(CoreError::InvalidRequest(
            "archive path is not a regular file".into(),
        ));
    }
    let compressed_size = archive_meta.len();
    let parent_dir = archive_path
        .parent()
        .ok_or_else(|| CoreError::InvalidRequest("archive has no parent directory".into()))?;
    let stem = archive_stem(archive_path);

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stage_dir = parent_dir.join(format!(".afflux-extract-{unique}"));
    fs::create_dir_all(&stage_dir)?;
    let stage_canon = stage_dir.canonicalize()?;

    let mut budget = ExtractBudget {
        compressed_size,
        max_bytes: opts.max_extracted_bytes,
        max_ratio: opts.max_compression_ratio,
        max_entries: opts.max_entries,
        extracted_bytes: 0,
        extracted_files: 0,
    };

    let outcome = match format {
        ArchiveFormat::Zip => extract_zip(archive_path, &stage_canon, &opts.passwords, &mut budget),
        ArchiveFormat::Tar => {
            let f = BufReader::new(File::open(archive_path)?);
            extract_tar(f, &stage_canon, &mut budget)
        }
        ArchiveFormat::TarGz => {
            let f = BufReader::new(File::open(archive_path)?);
            extract_tar(GzDecoder::new(f), &stage_canon, &mut budget)
        }
        ArchiveFormat::TarXz => {
            let f = BufReader::new(File::open(archive_path)?);
            extract_tar(XzReader::new(f, true), &stage_canon, &mut budget)
        }
        ArchiveFormat::Gz => {
            let f = BufReader::new(File::open(archive_path)?);
            let inner = single_file_stem(archive_path, "gz");
            extract_single_stream(GzDecoder::new(f), &stage_canon, &inner, &mut budget)
        }
        ArchiveFormat::Xz => {
            let f = BufReader::new(File::open(archive_path)?);
            let inner = single_file_stem(archive_path, "xz");
            extract_single_stream(XzReader::new(f, true), &stage_canon, &inner, &mut budget)
        }
        ArchiveFormat::SevenZ => {
            extract_7z(archive_path, &stage_canon, &opts.passwords, &mut budget)
        }
        ArchiveFormat::Rar => {
            let Some(ref tool) = opts.external_tool_path else {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(CoreError::InvalidRequest(
                    "RAR extraction requires a user-configured absolute path to unrar or 7z".into(),
                ));
            };
            let validated = match validate_external_extractor_path(tool) {
                Ok(p) => p,
                Err(e) => {
                    let _ = fs::remove_dir_all(&stage_dir);
                    return Err(e);
                }
            };
            extract_external_rar(
                &validated,
                archive_path,
                &stage_canon,
                &opts.passwords,
                &mut budget,
            )
        }
    };

    if let Err(err) = outcome {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(err);
    }

    let final_dir = publish_staging_dir(parent_dir, &stage_dir, &stem)?;
    let delete_warning = if opts.delete_after {
        match fs::remove_file(archive_path) {
            Ok(()) => None,
            Err(e) => Some(format!(
                "extracted successfully, but failed to delete original archive: {e}"
            )),
        }
    } else {
        None
    };

    Ok(ExtractResult {
        output_dir: final_dir,
        extracted_files: budget.extracted_files,
        extracted_bytes: budget.extracted_bytes,
        format,
        delete_warning,
    })
}

struct ExtractBudget {
    compressed_size: u64,
    max_bytes: u64,
    max_ratio: u64,
    max_entries: usize,
    extracted_bytes: u64,
    extracted_files: usize,
}

impl ExtractBudget {
    fn next_entry(&mut self) -> Result<(), CoreError> {
        if self.extracted_files >= self.max_entries {
            return Err(CoreError::InvalidRequest(
                "archive exceeds maximum entry count limit".into(),
            ));
        }
        self.extracted_files += 1;
        Ok(())
    }

    fn charge(&mut self, n: u64) -> Result<(), CoreError> {
        self.extracted_bytes = self
            .extracted_bytes
            .checked_add(n)
            .ok_or_else(|| CoreError::InvalidRequest("archive size overflow".into()))?;
        if self.extracted_bytes > self.max_bytes {
            return Err(CoreError::InvalidRequest(
                "archive exceeds maximum extracted size limit".into(),
            ));
        }
        if self.extracted_bytes > RATIO_SLACK_BYTES && self.compressed_size > 0 {
            let cap = self.compressed_size.saturating_mul(self.max_ratio);
            if self.extracted_bytes > cap {
                return Err(CoreError::InvalidRequest(
                    "archive exceeds maximum compression ratio limit (zip-bomb guard)".into(),
                ));
            }
        }
        Ok(())
    }
}

fn sanitize_entry_rel_path(raw: &str) -> Result<PathBuf, CoreError> {
    if raw.contains('\0') {
        return Err(CoreError::InvalidRequest(
            "archive entry contains NUL byte".into(),
        ));
    }
    let normalized = raw.replace('\\', "/");
    let p = Path::new(&normalized);
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| CoreError::InvalidRequest("non-UTF-8 archive path".into()))?;
                if s.contains(':') {
                    return Err(CoreError::InvalidRequest(
                        "archive entry contains forbidden drive/ADS colon".into(),
                    ));
                }
                let trimmed = s.trim_end_matches(['.', ' ']);
                if trimmed.is_empty() {
                    return Err(CoreError::InvalidRequest(
                        "archive entry contains invalid segment".into(),
                    ));
                }
                clean.push(trimmed);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CoreError::InvalidRequest(
                    "archive entry attempts path traversal (Zip-Slip blocked)".into(),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(CoreError::InvalidRequest(
            "archive entry resolved to empty path".into(),
        ));
    }
    Ok(clean)
}

fn ensure_within_root(root_canon: &Path, target: &Path) -> Result<(), CoreError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
        let parent_canon = parent.canonicalize()?;
        if !parent_canon.starts_with(root_canon) {
            return Err(CoreError::InvalidRequest(
                "archive entry escapes destination directory".into(),
            ));
        }
    }
    Ok(())
}

fn copy_with_budget(
    reader: &mut dyn Read,
    dest: &Path,
    budget: &mut ExtractBudget,
) -> Result<(), CoreError> {
    let mut file = File::create(dest)?;
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        budget.charge(n as u64)?;
        file.write_all(&buf[..n])?;
    }
    file.flush()?;
    Ok(())
}

fn extract_zip(
    archive_path: &Path,
    root_canon: &Path,
    passwords: &[String],
    budget: &mut ExtractBudget,
) -> Result<(), CoreError> {
    let file = File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file))
        .map_err(|e| CoreError::InvalidRequest(format!("invalid ZIP archive: {e}")))?;

    for idx in 0..archive.len() {
        let mut entry = try_open_zip_entry(&mut archive, idx, passwords)?;
        if entry.is_symlink() {
            return Err(CoreError::InvalidRequest(
                "archive contains symlink entry (refused)".into(),
            ));
        }
        let raw_name = entry
            .name()
            .map_err(|e| CoreError::InvalidRequest(format!("invalid ZIP entry name: {e}")))?
            .into_owned();
        if entry.is_dir() {
            if raw_name == "/" || raw_name == "./" || raw_name.is_empty() {
                continue;
            }
            budget.next_entry()?;
            let rel = sanitize_entry_rel_path(&raw_name)?;
            let dest = root_canon.join(rel);
            fs::create_dir_all(&dest)?;
            if !dest.canonicalize()?.starts_with(root_canon) {
                return Err(CoreError::InvalidRequest(
                    "archive directory escapes destination root".into(),
                ));
            }
            continue;
        }
        let rel = sanitize_entry_rel_path(&raw_name)?;
        budget.next_entry()?;
        let dest = root_canon.join(rel);
        ensure_within_root(root_canon, &dest)?;
        copy_with_budget(&mut entry, &dest, budget)?;
    }
    Ok(())
}

fn try_open_zip_entry<'a>(
    archive: &'a mut zip::ZipArchive<BufReader<File>>,
    idx: usize,
    passwords: &[String],
) -> Result<zip::read::ZipFile<'a, BufReader<File>>, CoreError> {
    let encrypted = {
        let raw = archive
            .by_index_raw(idx)
            .map_err(|e| CoreError::InvalidRequest(format!("ZIP entry error: {e}")))?;
        raw.encrypted()
    };
    if !encrypted {
        return archive
            .by_index(idx)
            .map_err(|e| CoreError::InvalidRequest(format!("ZIP entry error: {e}")));
    }
    for pw in passwords {
        if archive.by_index_decrypt(idx, pw.as_bytes()).is_ok() {
            return archive
                .by_index_decrypt(idx, pw.as_bytes())
                .map_err(|e| CoreError::InvalidRequest(format!("ZIP decrypt error: {e}")));
        }
    }
    Err(CoreError::InvalidRequest(
        "archive is password-protected; no saved password matched".into(),
    ))
}

fn extract_tar<R: Read>(
    reader: R,
    root_canon: &Path,
    budget: &mut ExtractBudget,
) -> Result<(), CoreError> {
    let mut ar = tar::Archive::new(reader);
    for entry_res in ar
        .entries()
        .map_err(|e| CoreError::InvalidRequest(format!("invalid TAR archive: {e}")))?
    {
        let mut entry =
            entry_res.map_err(|e| CoreError::InvalidRequest(format!("corrupt TAR entry: {e}")))?;
        let etype = entry.header().entry_type();
        if etype.is_symlink()
            || etype.is_hard_link()
            || etype.is_fifo()
            || etype.is_block_special()
            || etype.is_character_special()
        {
            return Err(CoreError::InvalidRequest(
                "TAR archive contains forbidden link or special entry".into(),
            ));
        }
        let raw_path = entry
            .path()
            .map_err(|e| CoreError::InvalidRequest(format!("invalid TAR entry path: {e}")))?
            .to_string_lossy()
            .into_owned();
        if etype.is_dir() {
            if raw_path == "." || raw_path == "./" || raw_path.is_empty() {
                continue;
            }
            budget.next_entry()?;
            let rel = sanitize_entry_rel_path(&raw_path)?;
            let dest = root_canon.join(rel);
            fs::create_dir_all(&dest)?;
            if !dest.canonicalize()?.starts_with(root_canon) {
                return Err(CoreError::InvalidRequest(
                    "TAR directory escapes destination root".into(),
                ));
            }
            continue;
        }
        if !etype.is_file() {
            continue;
        }
        let rel = sanitize_entry_rel_path(&raw_path)?;
        budget.next_entry()?;
        let dest = root_canon.join(rel);
        ensure_within_root(root_canon, &dest)?;
        copy_with_budget(&mut entry, &dest, budget)?;
    }
    Ok(())
}

fn extract_single_stream<R: Read>(
    mut reader: R,
    root_canon: &Path,
    out_name: &str,
    budget: &mut ExtractBudget,
) -> Result<(), CoreError> {
    let rel = sanitize_entry_rel_path(out_name)?;
    budget.next_entry()?;
    let dest = root_canon.join(rel);
    ensure_within_root(root_canon, &dest)?;
    copy_with_budget(&mut reader, &dest, budget)
}

fn clear_dir_contents(dir: &Path) -> Result<(), CoreError> {
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() {
            fs::remove_dir_all(p)?;
        } else {
            fs::remove_file(p)?;
        }
    }
    Ok(())
}

fn extract_7z(
    archive_path: &Path,
    root_canon: &Path,
    passwords: &[String],
    budget: &mut ExtractBudget,
) -> Result<(), CoreError> {
    let mut candidates = vec![sevenz_rust2::Password::empty()];
    for pw in passwords {
        candidates.push(sevenz_rust2::Password::from(pw.as_str()));
    }
    let mut last_err = None;
    for pw in candidates {
        clear_dir_contents(root_canon)?;
        let mut attempt_budget = ExtractBudget {
            compressed_size: budget.compressed_size,
            max_bytes: budget.max_bytes.saturating_sub(budget.extracted_bytes),
            max_ratio: budget.max_ratio,
            max_entries: budget.max_entries.saturating_sub(budget.extracted_files),
            extracted_bytes: 0,
            extracted_files: 0,
        };

        let file = File::open(archive_path)?;
        let mut reader = match sevenz_rust2::ArchiveReader::new(file, pw) {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(e.to_string());
                continue;
            }
        };
        let mut fatal_err: Option<CoreError> = None;
        let mut decrypt_err: Option<String> = None;
        let res = reader.for_each_entries(|entry, data| {
            if entry.is_directory() {
                if !entry.name().is_empty() {
                    if let Err(e) = attempt_budget.next_entry() {
                        fatal_err = Some(e);
                        return Ok(false);
                    }
                    match sanitize_entry_rel_path(entry.name()) {
                        Ok(rel) => {
                            let dest = root_canon.join(rel);
                            if let Err(e) = fs::create_dir_all(&dest) {
                                fatal_err = Some(CoreError::from_io(e));
                                return Ok(false);
                            }
                            match dest.canonicalize() {
                                Ok(c) if c.starts_with(root_canon) => {}
                                _ => {
                                    fatal_err = Some(CoreError::InvalidRequest(
                                        "7z directory escapes destination root".into(),
                                    ));
                                    return Ok(false);
                                }
                            }
                        }
                        Err(e) => {
                            fatal_err = Some(e);
                            return Ok(false);
                        }
                    }
                }
                return Ok(true);
            }
            let rel = match sanitize_entry_rel_path(entry.name()) {
                Ok(r) => r,
                Err(e) => {
                    fatal_err = Some(e);
                    return Ok(false);
                }
            };
            if let Err(e) = attempt_budget.next_entry() {
                fatal_err = Some(e);
                return Ok(false);
            }
            let dest = root_canon.join(rel);
            if let Err(e) = ensure_within_root(root_canon, &dest) {
                fatal_err = Some(e);
                return Ok(false);
            }
            let mut out = match File::create(&dest) {
                Ok(f) => f,
                Err(e) => {
                    fatal_err = Some(CoreError::from_io(e));
                    return Ok(false);
                }
            };
            let mut buf = [0u8; 32 * 1024];
            loop {
                match data.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Err(e) = attempt_budget.charge(n as u64) {
                            fatal_err = Some(e);
                            return Ok(false);
                        }
                        if let Err(e) = out.write_all(&buf[..n]) {
                            fatal_err = Some(CoreError::from_io(e));
                            return Ok(false);
                        }
                    }
                    Err(e) => {
                        decrypt_err = Some(e.to_string());
                        return Ok(false);
                    }
                }
            }
            if let Err(e) = out.flush() {
                fatal_err = Some(CoreError::from_io(e));
                return Ok(false);
            }
            Ok(true)
        });
        if let Some(e) = fatal_err {
            return Err(e);
        }
        if let Some(d) = decrypt_err {
            last_err = Some(d);
            continue;
        }
        match res {
            Ok(()) => {
                budget.extracted_bytes = budget
                    .extracted_bytes
                    .saturating_add(attempt_budget.extracted_bytes);
                budget.extracted_files = budget
                    .extracted_files
                    .saturating_add(attempt_budget.extracted_files);
                return Ok(());
            }
            Err(e) => {
                last_err = Some(e.to_string());
            }
        }
    }
    Err(CoreError::InvalidRequest(format!(
        "failed to extract 7z archive: {}",
        last_err.unwrap_or_else(|| "unknown error".into())
    )))
}

fn extract_external_rar(
    tool: &Path,
    archive_path: &Path,
    stage_canon: &Path,
    passwords: &[String],
    budget: &mut ExtractBudget,
) -> Result<(), CoreError> {
    let tool_name = tool
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_unrar = tool_name.contains("unrar");
    let pw_candidates: Vec<Option<&str>> = if passwords.is_empty() {
        vec![None]
    } else {
        std::iter::once(None)
            .chain(passwords.iter().map(|s| Some(s.as_str())))
            .collect()
    };
    let mut last_status = String::new();
    for pw in pw_candidates {
        clear_dir_contents(stage_canon)?;
        let mut cmd = Command::new(tool);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if is_unrar {
            cmd.arg("x").arg("-o-").arg("-y");
            if pw.is_none() {
                cmd.arg("-p-");
            }
            cmd.arg(archive_path)
                .arg(format!("{}/", stage_canon.to_string_lossy()));
        } else {
            cmd.arg("x").arg("-y").arg("-aos");
            cmd.arg("-p");
            cmd.arg(format!("-o{}", stage_canon.to_string_lossy()))
                .arg(archive_path);
        }
        let mut child = cmd.spawn().map_err(|e| {
            CoreError::Internal(format!("failed to invoke external extractor: {e}"))
        })?;
        if let Some(mut si) = child.stdin.take() {
            if let Some(p) = pw {
                let _ = si.write_all(p.as_bytes());
                let _ = si.write_all(b"\n");
            }
            let _ = si.flush();
        }
        let out = child
            .wait_with_output()
            .map_err(|e| CoreError::Internal(format!("external extractor wait failed: {e}")))?;
        if out.status.success() {
            return validate_staged_tree(stage_canon, stage_canon, budget);
        }
        last_status = format!(
            "exit {}: {}",
            out.status,
            crate::redact::redact_urls_in_text(&String::from_utf8_lossy(&out.stderr))
        );
    }
    Err(CoreError::Internal(format!(
        "external RAR extraction failed ({last_status})"
    )))
}

fn validate_staged_tree(
    root_canon: &Path,
    dir: &Path,
    budget: &mut ExtractBudget,
) -> Result<(), CoreError> {
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(CoreError::InvalidRequest(
                "external extractor produced symlink (refused)".into(),
            ));
        }
        let rel = path
            .strip_prefix(root_canon)
            .map_err(|_| CoreError::InvalidRequest("entry escaped staging directory".into()))?;
        let _ = sanitize_entry_rel_path(&rel.to_string_lossy())?;
        if meta.is_dir() {
            budget.next_entry()?;
            validate_staged_tree(root_canon, &path, budget)?;
        } else if meta.is_file() {
            budget.next_entry()?;
            budget.charge(meta.len())?;
        } else {
            return Err(CoreError::InvalidRequest(
                "external extractor produced unsupported special file (refused)".into(),
            ));
        }
    }
    Ok(())
}

fn publish_staging_dir(
    parent_dir: &Path,
    stage_dir: &Path,
    stem: &str,
) -> Result<PathBuf, CoreError> {
    let safe_stem =
        crate::http_parse::sanitize_filename(stem).unwrap_or_else(|| "extracted".into());
    let mut dest = parent_dir.join(&safe_stem);
    for attempt in 1..1000u32 {
        if !dest.exists() {
            break;
        }
        dest = parent_dir.join(format!("{safe_stem} ({attempt})"));
    }
    if dest.exists() {
        return Err(CoreError::Internal(
            "could not find a free extraction folder".into(),
        ));
    }

    // Flatten if the archive contains a single top-level directory.
    let mut items = Vec::new();
    for entry in fs::read_dir(stage_dir)? {
        items.push(entry?);
    }
    if items.len() == 1 && items[0].file_type()?.is_dir() {
        let inner_dir = items[0].path();
        fs::rename(&inner_dir, &dest)?;
        let _ = fs::remove_dir_all(stage_dir);
    } else {
        fs::rename(stage_dir, &dest)?;
    }
    Ok(dest)
}

fn archive_stem(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("extracted");
    let lower = name.to_ascii_lowercase();
    for ext in [
        ".tar.gz", ".tar.xz", ".tgz", ".txz", ".zip", ".tar", ".7z", ".gz", ".xz", ".rar",
    ] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return name[..name.len() - ext.len()].to_string();
        }
    }
    name.to_string()
}

fn single_file_stem(path: &Path, ext: &str) -> String {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("extracted.bin");
    let suffix = format!(".{ext}");
    if name.to_ascii_lowercase().ends_with(&suffix) && name.len() > suffix.len() {
        name[..name.len() - suffix.len()].to_string()
    } else {
        format!("{name}.out")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    #[test]
    fn sanitize_entry_blocks_zip_slip_and_drive_prefixes() {
        assert!(sanitize_entry_rel_path("../evil.txt").is_err());
        assert!(sanitize_entry_rel_path("a/../../evil.txt").is_err());
        assert!(sanitize_entry_rel_path("/etc/passwd").is_err());
        assert!(sanitize_entry_rel_path("C:\\Windows\\evil.exe").is_err());
        assert!(sanitize_entry_rel_path("foo\0bar").is_err());
        assert_eq!(
            sanitize_entry_rel_path("folder/sub/file.txt").unwrap(),
            PathBuf::from("folder/sub/file.txt")
        );
    }

    #[test]
    fn external_extractor_rejects_relative_and_missing_paths() {
        assert!(validate_external_extractor_path(Path::new("unrar")).is_err());
        assert!(validate_external_extractor_path(Path::new("bin/7z.exe")).is_err());
        let missing = std::env::temp_dir().join("afflux-nonexistent-extractor-bin");
        assert!(validate_external_extractor_path(&missing).is_err());
    }

    #[test]
    fn extracts_zip_flattens_single_root_and_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("demo.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("wrapper/hello.txt", opts).unwrap();
            zw.write_all(b"hello afflux").unwrap();
            zw.finish().unwrap();
        }
        let res = extract_archive_safe(&zip_path, &ExtractArchiveOptions::default()).unwrap();
        assert_eq!(res.format, ArchiveFormat::Zip);
        assert_eq!(res.extracted_files, 1);
        assert!(
            zip_path.exists(),
            "original archive must be kept by default"
        );
        assert_eq!(
            fs::read_to_string(res.output_dir.join("hello.txt")).unwrap(),
            "hello afflux"
        );
    }

    #[test]
    fn extracts_tar_gz_and_blocks_zip_bomb_cap() {
        let dir = tempfile::tempdir().unwrap();
        let tgz_path = dir.path().join("bundle.tar.gz");
        {
            let f = File::create(&tgz_path).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut tw = tar::Builder::new(gz);
            let data = b"payload data".repeat(200);
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tw.append_data(&mut header, "data.txt", &data[..]).unwrap();
            tw.into_inner().unwrap().finish().unwrap();
        }
        let res = extract_archive_safe(&tgz_path, &ExtractArchiveOptions::default()).unwrap();
        assert_eq!(res.format, ArchiveFormat::TarGz);
        assert!(res.output_dir.join("data.txt").is_file());

        let tight = ExtractArchiveOptions {
            max_extracted_bytes: 512,
            ..ExtractArchiveOptions::default()
        };
        let err = extract_archive_safe(&tgz_path, &tight).unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::InvalidRequest);
    }

    #[test]
    fn tar_refuses_symlink_entries() {
        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("evil.tar");
        {
            let f = File::create(&tar_path).unwrap();
            let mut tw = tar::Builder::new(f);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_cksum();
            tw.append_link(&mut header, "link", "/etc/passwd").unwrap();
            tw.finish().unwrap();
        }
        assert!(extract_archive_safe(&tar_path, &ExtractArchiveOptions::default()).is_err());
    }

    #[test]
    fn directory_heavy_zip_hits_entry_cap() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("dirs.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            for i in 0..5 {
                zw.add_directory(format!("d{i}/"), opts).unwrap();
            }
            zw.finish().unwrap();
        }
        let tight = ExtractArchiveOptions {
            max_entries: 3,
            ..ExtractArchiveOptions::default()
        };
        let err = extract_archive_safe(&zip_path, &tight).unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::InvalidRequest);
    }

    #[test]
    fn extracts_standalone_xz_file() {
        let dir = tempfile::tempdir().unwrap();
        let xz_path = dir.path().join("notes.txt.xz");
        {
            let f = File::create(&xz_path).unwrap();
            let mut xw = lzma_rust2::XzWriter::new(f, lzma_rust2::XzOptions::default()).unwrap();
            xw.write_all(b"xz content works").unwrap();
            xw.finish().unwrap();
        }
        let res = extract_archive_safe(&xz_path, &ExtractArchiveOptions::default()).unwrap();
        assert_eq!(res.format, ArchiveFormat::Xz);
        assert_eq!(
            fs::read_to_string(res.output_dir.join("notes.txt")).unwrap(),
            "xz content works"
        );
    }
}
