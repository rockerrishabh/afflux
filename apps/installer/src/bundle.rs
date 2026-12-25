//! Pure-Rust self-extracting bundle trailer for single-file `Afflux-Setup-*.exe`.
//!
//! Layout appended to the end of `afflux-installer`:
//! - `[compressed_payload]` (deflate-encoded sequence of `(u32 name_len, name_utf8, u64 data_len, raw_bytes)`)
//! - `[u64 payload_offset LE]`
//! - `[u64 payload_len LE]`
//! - `[8-byte magic: b"AFFLXBD1"]`
//! - `[32-byte SHA-256 digest of compressed_payload]`

use crate::ops::{DESKTOP_BINARIES, bin_filename};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const FOOTER_MAGIC: &[u8; 8] = b"AFFLXBD1";
const FOOTER_LEN: u64 = 8 + 8 + 8 + 32; // offset + len + magic + sha256
const MAX_PAYLOAD_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB safety cap
const MAX_ENTRY_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB per extracted file
const MAX_ENTRIES: usize = 32;

const BUNDLE_DOCS: &[&str] = &["LICENSE", "THIRD-PARTY-NOTICES.md"];

/// Removes the temporary extracted bundle directory when dropped.
pub struct TempBundleGuard {
    dir: PathBuf,
}

impl TempBundleGuard {
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempBundleGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn is_safe_bundle_entry(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains(['/', '\\', ':', '\0'])
        && name != "."
        && name != ".."
        && (DESKTOP_BINARIES.iter().any(|b| bin_filename(b) == name)
            || name == bin_filename("afflux-installer")
            || BUNDLE_DOCS.contains(&name))
}

/// Packs `stub_exe` + binaries/docs in `bundle_dir` into a single self-extracting `out_exe`.
pub fn pack_bundle(stub_exe: &Path, bundle_dir: &Path, out_exe: &Path) -> Result<u64, String> {
    let mut stub_bytes =
        fs::read(stub_exe).map_err(|e| format!("read stub {}: {e}", stub_exe.display()))?;
    // Guard against double-packing an already packed stub.
    if has_footer(&stub_bytes) {
        return Err("stub executable already contains an embedded Afflux bundle".into());
    }

    let mut names: Vec<String> = DESKTOP_BINARIES.iter().map(|b| bin_filename(b)).collect();
    let installer_name = bin_filename("afflux-installer");
    if bundle_dir.join(&installer_name).is_file() {
        names.push(installer_name);
    }
    for doc in BUNDLE_DOCS {
        if bundle_dir.join(doc).is_file() {
            names.push((*doc).to_string());
        }
    }

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    for name in &names {
        let src = bundle_dir.join(name);
        let data = fs::read(&src).map_err(|e| format!("read {}: {e}", src.display()))?;
        let name_bytes = name.as_bytes();
        let name_len = u32::try_from(name_bytes.len()).map_err(|_| "entry name too long")?;
        encoder
            .write_all(&name_len.to_le_bytes())
            .map_err(|e| format!("encode name_len: {e}"))?;
        encoder
            .write_all(name_bytes)
            .map_err(|e| format!("encode name: {e}"))?;
        encoder
            .write_all(&(data.len() as u64).to_le_bytes())
            .map_err(|e| format!("encode data_len: {e}"))?;
        encoder
            .write_all(&data)
            .map_err(|e| format!("encode data: {e}"))?;
    }
    let payload = encoder
        .finish()
        .map_err(|e| format!("finalize deflate payload: {e}"))?;

    let payload_offset = stub_bytes.len() as u64;
    let payload_len = payload.len() as u64;
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err("compressed bundle exceeds safety cap".into());
    }
    let digest: [u8; 32] = Sha256::digest(&payload).into();

    stub_bytes.extend_from_slice(&payload);
    stub_bytes.extend_from_slice(&payload_offset.to_le_bytes());
    stub_bytes.extend_from_slice(&payload_len.to_le_bytes());
    stub_bytes.extend_from_slice(FOOTER_MAGIC);
    stub_bytes.extend_from_slice(&digest);

    if let Some(parent) = out_exe.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    fs::write(out_exe, &stub_bytes).map_err(|e| format!("write {}: {e}", out_exe.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(out_exe) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = fs::set_permissions(out_exe, perms);
        }
    }
    Ok(stub_bytes.len() as u64)
}

fn has_footer(bytes: &[u8]) -> bool {
    if (bytes.len() as u64) < FOOTER_LEN {
        return false;
    }
    let start = bytes.len() - FOOTER_LEN as usize;
    &bytes[start + 16..start + 24] == FOOTER_MAGIC
}

/// Checks `exe_path` for an embedded Afflux bundle trailer, verifies its SHA-256
/// digest before decompressing, and extracts into a temporary directory.
pub fn extract_bundle_if_present(exe_path: &Path) -> Result<Option<TempBundleGuard>, String> {
    let mut f = File::open(exe_path).map_err(|e| format!("open {}: {e}", exe_path.display()))?;
    let file_len = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", exe_path.display()))?
        .len();
    if file_len < FOOTER_LEN {
        return Ok(None);
    }

    f.seek(SeekFrom::End(-(FOOTER_LEN as i64)))
        .map_err(|e| format!("seek footer: {e}"))?;
    let mut footer = [0u8; FOOTER_LEN as usize];
    f.read_exact(&mut footer)
        .map_err(|e| format!("read footer: {e}"))?;
    if &footer[16..24] != FOOTER_MAGIC {
        return Ok(None);
    }

    let payload_offset = u64::from_le_bytes(
        footer[0..8]
            .try_into()
            .map_err(|_| "corrupt bundle offset")?,
    );
    let payload_len = u64::from_le_bytes(
        footer[8..16]
            .try_into()
            .map_err(|_| "corrupt bundle length")?,
    );
    let expected_sha = &footer[24..56];

    if payload_len == 0
        || payload_len > MAX_PAYLOAD_BYTES
        || payload_offset
            .saturating_add(payload_len)
            .saturating_add(FOOTER_LEN)
            != file_len
    {
        return Err("embedded Afflux bundle trailer is corrupt or truncated".into());
    }

    f.seek(SeekFrom::Start(payload_offset))
        .map_err(|e| format!("seek payload: {e}"))?;
    let mut payload = vec![0u8; payload_len as usize];
    f.read_exact(&mut payload)
        .map_err(|e| format!("read payload: {e}"))?;

    let actual_sha: [u8; 32] = Sha256::digest(&payload).into();
    if actual_sha.as_slice() != expected_sha {
        return Err("embedded Afflux bundle failed SHA-256 integrity verification".into());
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dest = std::env::temp_dir().join(format!("afflux-setup-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&dest).map_err(|e| format!("create temp dir {}: {e}", dest.display()))?;
    let guard = TempBundleGuard { dir: dest.clone() };

    let mut decoder = ZlibDecoder::new(payload.as_slice());
    let mut count = 0usize;
    let mut len_buf = [0u8; 4];
    loop {
        match decoder.read(&mut len_buf) {
            Ok(0) => break,
            Ok(n) if n < 4 => {
                decoder
                    .read_exact(&mut len_buf[n..])
                    .map_err(|e| format!("truncated entry name length: {e}"))?;
            }
            Ok(_) => {}
            Err(e) => return Err(format!("corrupt bundle stream: {e}")),
        }
        count += 1;
        if count > MAX_ENTRIES {
            return Err("embedded bundle contains too many entries".into());
        }
        let name_len = u32::from_le_bytes(len_buf) as usize;
        if name_len == 0 || name_len > 128 {
            return Err("embedded bundle contains invalid entry name length".into());
        }
        let mut name_bytes = vec![0u8; name_len];
        decoder
            .read_exact(&mut name_bytes)
            .map_err(|e| format!("truncated entry name: {e}"))?;
        let name = String::from_utf8(name_bytes)
            .map_err(|_| "embedded bundle entry name is not valid UTF-8".to_string())?;
        if !is_safe_bundle_entry(&name) {
            return Err(format!(
                "embedded bundle contains disallowed entry '{name}'"
            ));
        }

        let mut data_len_buf = [0u8; 8];
        decoder
            .read_exact(&mut data_len_buf)
            .map_err(|e| format!("truncated entry size: {e}"))?;
        let data_len = u64::from_le_bytes(data_len_buf);
        if data_len > MAX_ENTRY_BYTES {
            return Err(format!("embedded bundle entry '{name}' exceeds size limit"));
        }

        let out_path = dest.join(&name);
        let mut out_file =
            File::create(&out_path).map_err(|e| format!("create {}: {e}", out_path.display()))?;
        let copied = std::io::copy(&mut (&mut decoder).take(data_len), &mut out_file)
            .map_err(|e| format!("extract {}: {e}", name))?;
        if copied != data_len {
            return Err(format!("embedded bundle entry '{name}' truncated"));
        }
        #[cfg(unix)]
        if !BUNDLE_DOCS.contains(&name.as_str()) {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = out_file
                .metadata()
                .map_err(|e| format!("stat {}: {e}", name))?
                .permissions();
            perms.set_mode(0o755);
            let _ = out_file.set_permissions(perms);
        }
    }

    if count == 0 {
        return Err("embedded Afflux bundle is empty".into());
    }
    Ok(Some(guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_extract_roundtrip_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = tmp.path().join("stub.bin");
        fs::write(&stub, b"STUB-HEADER-BYTES").unwrap();

        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for b in DESKTOP_BINARIES {
            fs::write(src.join(bin_filename(b)), format!("payload-for-{b}")).unwrap();
        }
        fs::write(
            src.join(bin_filename("afflux-installer")),
            b"lean-installer",
        )
        .unwrap();
        fs::write(src.join("LICENSE"), b"GPL-3.0").unwrap();
        fs::write(src.join("THIRD-PARTY-NOTICES.md"), b"Slint").unwrap();

        let packed = tmp.path().join("Afflux-Setup.bin");
        let size = pack_bundle(&stub, &src, &packed).unwrap();
        assert!(size > 17 + FOOTER_LEN);

        // Regular stub without footer returns None.
        assert!(extract_bundle_if_present(&stub).unwrap().is_none());

        let extracted_path;
        {
            let guard = extract_bundle_if_present(&packed).unwrap().unwrap();
            extracted_path = guard.path().to_path_buf();
            assert_eq!(
                fs::read_to_string(guard.path().join(bin_filename("affluxd"))).unwrap(),
                "payload-for-affluxd"
            );
            assert_eq!(
                fs::read_to_string(guard.path().join(bin_filename("afflux-installer"))).unwrap(),
                "lean-installer"
            );
            assert_eq!(
                fs::read_to_string(guard.path().join("LICENSE")).unwrap(),
                "GPL-3.0"
            );
        }
        assert!(!extracted_path.exists());
    }

    #[test]
    fn tampered_payload_fails_sha256_check() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = tmp.path().join("stub.bin");
        fs::write(&stub, b"STUB").unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for b in DESKTOP_BINARIES {
            fs::write(src.join(bin_filename(b)), b"bin").unwrap();
        }
        let packed = tmp.path().join("setup.bin");
        pack_bundle(&stub, &src, &packed).unwrap();

        let mut bytes = fs::read(&packed).unwrap();
        bytes[5] ^= 0xff;
        fs::write(&packed, bytes).unwrap();
        let err = extract_bundle_if_present(&packed).err().unwrap();
        assert!(err.contains("SHA-256"));
    }
}
