use crate::error::CoreError;
use md5::{Digest as _, Md5};
use sha2::Sha256;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "algo", content = "hex", rename_all = "snake_case")]
pub enum ExpectedChecksum {
    Sha256(String),
    Md5(String),
}

fn to_lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Computes lowercase SHA-256 hex digest of a file using streaming reads.
pub fn file_sha256_hex(path: &Path) -> Result<String, CoreError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_lower_hex(&hasher.finalize()))
}

/// Computes lowercase MD5 hex digest of a file using streaming reads.
pub fn file_md5_hex(path: &Path) -> Result<String, CoreError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_lower_hex(&hasher.finalize()))
}

/// Verifies a file matches `expected`, returning `CoreError::ChecksumMismatch` on mismatch.
pub fn verify_file_checksum(path: &Path, expected: &ExpectedChecksum) -> Result<(), CoreError> {
    let (want, actual) = match expected {
        ExpectedChecksum::Sha256(hex) => (hex.trim().to_ascii_lowercase(), file_sha256_hex(path)?),
        ExpectedChecksum::Md5(hex) => (hex.trim().to_ascii_lowercase(), file_md5_hex(path)?),
    };
    if want != actual {
        return Err(CoreError::ChecksumMismatch {
            expected: want,
            actual,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_sha256_and_md5() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut tmp, b"afflux").unwrap();

        let sha = file_sha256_hex(tmp.path()).unwrap();
        verify_file_checksum(tmp.path(), &ExpectedChecksum::Sha256(sha.to_uppercase())).unwrap();

        let md5 = file_md5_hex(tmp.path()).unwrap();
        verify_file_checksum(tmp.path(), &ExpectedChecksum::Md5(md5)).unwrap();

        let err =
            verify_file_checksum(tmp.path(), &ExpectedChecksum::Sha256("00".into())).unwrap_err();
        assert!(matches!(err, CoreError::ChecksumMismatch { .. }));
    }
}
