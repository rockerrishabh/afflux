use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use thiserror::Error;

pub const FORMAT_VERSION_V1: u8 = 1;
pub type KeyId = [u8; 8];

#[derive(Debug, Error)]
pub enum SecretError {
    #[error("unsupported secret format version: {0}")]
    UnsupportedVersion(u8),
    #[error("malformed secret record")]
    MalformedRecord,
    #[error("key mismatch: expected {expected:?}, got {actual:?}")]
    KeyMismatch { expected: KeyId, actual: KeyId },
    #[error("decryption failed (fail-closed)")]
    DecryptionFailed,
    #[error("kdf failed")]
    KdfFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretBlob {
    pub format_version: u8,
    pub key_id: KeyId,
    pub nonce: [u8; 24],
    pub ciphertext_and_tag: Vec<u8>,
}

impl SecretBlob {
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 8 + 24 + self.ciphertext_and_tag.len());
        out.push(self.format_version);
        out.extend_from_slice(&self.key_id);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.ciphertext_and_tag);
        out
    }

    pub fn from_bytes(raw: &[u8]) -> Result<Self, SecretError> {
        if raw.len() < 1 + 8 + 24 + 16 {
            return Err(SecretError::MalformedRecord);
        }
        let format_version = raw[0];
        if format_version != FORMAT_VERSION_V1 {
            return Err(SecretError::UnsupportedVersion(format_version));
        }
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&raw[1..9]);
        let mut nonce = [0u8; 24];
        nonce.copy_from_slice(&raw[9..33]);
        Ok(Self {
            format_version,
            key_id,
            nonce,
            ciphertext_and_tag: raw[33..].to_vec(),
        })
    }
}

fn build_aad(record_id: u64, field_type: &str, format_version: u8) -> Vec<u8> {
    let mut aad = Vec::with_capacity(8 + 1 + field_type.len() + 1);
    aad.extend_from_slice(&record_id.to_be_bytes());
    aad.push(format_version);
    aad.extend_from_slice(field_type.as_bytes());
    aad
}

pub fn seal_secret(
    key: &[u8; 32],
    key_id: KeyId,
    record_id: u64,
    field_type: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, SecretError> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let mut nonce = [0u8; 24];
    rand::fill(&mut nonce);
    let aad = build_aad(record_id, field_type, FORMAT_VERSION_V1);

    let ciphertext_and_tag = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| SecretError::DecryptionFailed)?;

    Ok(SecretBlob {
        format_version: FORMAT_VERSION_V1,
        key_id,
        nonce,
        ciphertext_and_tag,
    }
    .to_bytes())
}

pub fn open_secret(
    key: &[u8; 32],
    expected_key_id: KeyId,
    record_id: u64,
    field_type: &str,
    raw: &[u8],
) -> Result<Vec<u8>, SecretError> {
    let blob = SecretBlob::from_bytes(raw)?;
    if blob.key_id != expected_key_id {
        return Err(SecretError::KeyMismatch {
            expected: expected_key_id,
            actual: blob.key_id,
        });
    }
    let cipher = XChaCha20Poly1305::new(key.into());
    let aad = build_aad(record_id, field_type, blob.format_version);
    cipher
        .decrypt(
            &XNonce::from(blob.nonce),
            Payload {
                msg: &blob.ciphertext_and_tag,
                aad: &aad,
            },
        )
        .map_err(|_| SecretError::DecryptionFailed)
}

/// Derives a 256-bit portable vault key from a user passphrase using Argon2id.
pub fn derive_portable_key(passphrase: &[u8], salt: &[u8; 16]) -> Result<[u8; 32], SecretError> {
    let params = Params::new(19 * 1024, 2, 1, Some(32)).map_err(|_| SecretError::KdfFailed)?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon2
        .hash_password_into(passphrase, salt, &mut out)
        .map_err(|_| SecretError::KdfFailed)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_binds_aad_and_fails_closed() {
        let salt = [7u8; 16];
        let key = derive_portable_key(b"correct horse battery staple", &salt).unwrap();
        let wrong_key = derive_portable_key(b"wrong passphrase", &salt).unwrap();
        let key_id: KeyId = *b"k0000001";

        let sealed = seal_secret(&key, key_id, 42, "cookie", b"session=secret123").unwrap();
        let opened = open_secret(&key, key_id, 42, "cookie", &sealed).unwrap();
        assert_eq!(opened, b"session=secret123");

        // Wrong record_id or field_type fails AAD verification (fail-closed)
        assert!(matches!(
            open_secret(&key, key_id, 43, "cookie", &sealed),
            Err(SecretError::DecryptionFailed)
        ));
        assert!(matches!(
            open_secret(&key, key_id, 42, "bearer", &sealed),
            Err(SecretError::DecryptionFailed)
        ));
        assert!(matches!(
            open_secret(&wrong_key, key_id, 42, "cookie", &sealed),
            Err(SecretError::DecryptionFailed)
        ));
    }
}
