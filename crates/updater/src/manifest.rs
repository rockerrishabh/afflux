use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;
use thiserror::Error;

pub const MANIFEST_FORMAT_VERSION: u32 = 1;
const SIGNATURE_DOMAIN_PREFIX: &[u8] = b"afflux-update-manifest-v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Prerelease,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseArtifact {
    pub name: String,
    pub url: String,
    pub sha256_hex: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub format_version: u32,
    pub key_id: String,
    pub channel: Channel,
    pub platform: String,
    pub arch: String,
    pub min_app_version: String,
    pub app_version: String,
    pub release_seq: u64,
    pub artifacts: Vec<ReleaseArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedManifestEnvelope {
    pub format_version: u32,
    pub key_id: String,
    pub manifest_json: String,
    pub signature_base64: String,
}

#[derive(Debug, Clone)]
pub struct TrustedPublicKey {
    pub key_id: String,
    pub public_key: [u8; 32],
    pub revoked: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TrustedKeySet {
    pub keys: Vec<TrustedPublicKey>,
}

impl TrustedKeySet {
    #[must_use]
    pub fn find_active(&self, key_id: &str) -> Option<&TrustedPublicKey> {
        self.keys.iter().find(|k| k.key_id == key_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateContext {
    pub channel: Channel,
    pub platform: String,
    pub arch: String,
    pub installed_app_version: String,
    pub installed_release_seq: u64,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManifestTrustError {
    #[error("unsupported manifest format version {0}")]
    UnsupportedFormatVersion(u32),
    #[error("unknown signing key_id: {0}")]
    UnknownKeyId(String),
    #[error("signing key_id is revoked: {0}")]
    RevokedKey(String),
    #[error("invalid public key encoding")]
    InvalidPublicKey,
    #[error("invalid signature encoding")]
    InvalidSignatureEncoding,
    #[error("signature verification failed")]
    InvalidSignature,
    #[error("malformed manifest JSON: {0}")]
    MalformedManifest(String),
    #[error("envelope key_id {envelope} does not match manifest key_id {manifest}")]
    KeyIdMismatch { envelope: String, manifest: String },
    #[error("channel mismatch: expected {expected:?}, got {actual:?}")]
    ChannelMismatch { expected: Channel, actual: Channel },
    #[error(
        "target mismatch: expected {expected_platform}/{expected_arch}, got {actual_platform}/{actual_arch}"
    )]
    TargetMismatch {
        expected_platform: String,
        expected_arch: String,
        actual_platform: String,
        actual_arch: String,
    },
    #[error("invalid semantic version string: {0}")]
    InvalidVersion(String),
    #[error("installed app version {installed} is below minimum required {minimum}")]
    BelowMinimumAppVersion { installed: String, minimum: String },
    #[error(
        "remote release sequence {incoming} is not newer than installed {installed} (downgrade/replay rejected)"
    )]
    SequenceDowngrade { installed: u64, incoming: u64 },
    #[error(
        "remote app version {incoming} is older than installed {installed} (downgrade rejected)"
    )]
    VersionDowngrade { installed: String, incoming: String },
    #[error("manifest has no valid HTTPS artifacts with SHA-256 digests")]
    InvalidArtifacts,
}

#[derive(Debug, Error)]
pub enum ArtifactVerificationError {
    #[error("invalid expected SHA-256 hex digest")]
    InvalidExpectedDigest,
    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

fn signed_payload(manifest_json: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(SIGNATURE_DOMAIN_PREFIX.len() + manifest_json.len());
    msg.extend_from_slice(SIGNATURE_DOMAIN_PREFIX);
    msg.extend_from_slice(manifest_json.as_bytes());
    msg
}

pub fn sign_manifest(
    signing_key: &SigningKey,
    key_id: &str,
    manifest: &ReleaseManifest,
) -> Result<SignedManifestEnvelope, ManifestTrustError> {
    let manifest_json = serde_json::to_string(manifest)
        .map_err(|e| ManifestTrustError::MalformedManifest(e.to_string()))?;
    let payload = signed_payload(&manifest_json);
    let sig: Signature = signing_key.sign(&payload);
    Ok(SignedManifestEnvelope {
        format_version: manifest.format_version,
        key_id: key_id.to_owned(),
        manifest_json,
        signature_base64: BASE64.encode(sig.to_bytes()),
    })
}

pub fn verify_signed_manifest(
    envelope: &SignedManifestEnvelope,
    trusted_keys: &TrustedKeySet,
    ctx: &UpdateContext,
) -> Result<ReleaseManifest, ManifestTrustError> {
    if envelope.format_version != MANIFEST_FORMAT_VERSION {
        return Err(ManifestTrustError::UnsupportedFormatVersion(
            envelope.format_version,
        ));
    }

    let key_record = trusted_keys
        .find_active(&envelope.key_id)
        .ok_or_else(|| ManifestTrustError::UnknownKeyId(envelope.key_id.clone()))?;
    if key_record.revoked {
        return Err(ManifestTrustError::RevokedKey(envelope.key_id.clone()));
    }

    let verifying_key = VerifyingKey::from_bytes(&key_record.public_key)
        .map_err(|_| ManifestTrustError::InvalidPublicKey)?;
    let sig_bytes = BASE64
        .decode(envelope.signature_base64.trim())
        .map_err(|_| ManifestTrustError::InvalidSignatureEncoding)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| ManifestTrustError::InvalidSignatureEncoding)?;
    let signature = Signature::from_bytes(&sig_arr);

    let payload = signed_payload(&envelope.manifest_json);
    verifying_key
        .verify_strict(&payload, &signature)
        .map_err(|_| ManifestTrustError::InvalidSignature)?;

    let manifest: ReleaseManifest = serde_json::from_str(&envelope.manifest_json)
        .map_err(|e| ManifestTrustError::MalformedManifest(e.to_string()))?;

    if manifest.format_version != envelope.format_version {
        return Err(ManifestTrustError::UnsupportedFormatVersion(
            manifest.format_version,
        ));
    }
    if manifest.key_id != envelope.key_id {
        return Err(ManifestTrustError::KeyIdMismatch {
            envelope: envelope.key_id.clone(),
            manifest: manifest.key_id,
        });
    }
    if manifest.channel != ctx.channel {
        return Err(ManifestTrustError::ChannelMismatch {
            expected: ctx.channel,
            actual: manifest.channel,
        });
    }
    if manifest.platform != ctx.platform || manifest.arch != ctx.arch {
        return Err(ManifestTrustError::TargetMismatch {
            expected_platform: ctx.platform.clone(),
            expected_arch: ctx.arch.clone(),
            actual_platform: manifest.platform,
            actual_arch: manifest.arch,
        });
    }

    let installed_ver = parse_semver3(&ctx.installed_app_version)?;
    let min_ver = parse_semver3(&manifest.min_app_version)?;
    let incoming_ver = parse_semver3(&manifest.app_version)?;

    if installed_ver < min_ver {
        return Err(ManifestTrustError::BelowMinimumAppVersion {
            installed: ctx.installed_app_version.clone(),
            minimum: manifest.min_app_version,
        });
    }
    if manifest.release_seq <= ctx.installed_release_seq {
        return Err(ManifestTrustError::SequenceDowngrade {
            installed: ctx.installed_release_seq,
            incoming: manifest.release_seq,
        });
    }
    if incoming_ver < installed_ver {
        return Err(ManifestTrustError::VersionDowngrade {
            installed: ctx.installed_app_version.clone(),
            incoming: manifest.app_version,
        });
    }

    if manifest.artifacts.is_empty()
        || manifest.artifacts.iter().any(|a| {
            !a.url.starts_with("https://")
                || a.sha256_hex.len() != 64
                || !a.sha256_hex.bytes().all(|b| b.is_ascii_hexdigit())
        })
    {
        return Err(ManifestTrustError::InvalidArtifacts);
    }

    Ok(manifest)
}

pub fn verify_artifact_sha256(
    path: &Path,
    expected_sha256_hex: &str,
) -> Result<(), ArtifactVerificationError> {
    if expected_sha256_hex.len() != 64
        || !expected_sha256_hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ArtifactVerificationError::InvalidExpectedDigest);
    }
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if !actual.eq_ignore_ascii_case(expected_sha256_hex) {
        return Err(ArtifactVerificationError::DigestMismatch {
            expected: expected_sha256_hex.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(())
}

fn parse_semver3(v: &str) -> Result<(u64, u64, u64), ManifestTrustError> {
    let core = v.split('-').next().unwrap_or(v);
    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| ManifestTrustError::InvalidVersion(v.to_owned()))?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| ManifestTrustError::InvalidVersion(v.to_owned()))?;
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| ManifestTrustError::InvalidVersion(v.to_owned()))?;
    if parts.next().is_some() {
        return Err(ManifestTrustError::InvalidVersion(v.to_owned()));
    }
    Ok((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn signing_key_from_seed(seed_byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed_byte; 32])
    }

    fn base_manifest(key_id: &str) -> ReleaseManifest {
        ReleaseManifest {
            format_version: MANIFEST_FORMAT_VERSION,
            key_id: key_id.to_owned(),
            channel: Channel::Stable,
            platform: "windows".to_owned(),
            arch: "x86_64".to_owned(),
            min_app_version: "0.0.1".to_owned(),
            app_version: "0.2.0".to_owned(),
            release_seq: 12,
            artifacts: vec![ReleaseArtifact {
                name: "afflux-0.2.0-windows-x86_64.zip".to_owned(),
                url: "https://github.com/rockerrishabh/afflux/releases/download/v0.2.0/afflux.zip"
                    .to_owned(),
                sha256_hex: "a".repeat(64),
                size_bytes: 1024,
            }],
        }
    }

    fn base_ctx() -> UpdateContext {
        UpdateContext {
            channel: Channel::Stable,
            platform: "windows".to_owned(),
            arch: "x86_64".to_owned(),
            installed_app_version: "0.1.0".to_owned(),
            installed_release_seq: 10,
        }
    }

    #[test]
    fn gate10_valid_signed_manifest_and_key_rotation_succeeds() {
        let old_key = signing_key_from_seed(1);
        let new_key = signing_key_from_seed(2);
        let keys = TrustedKeySet {
            keys: vec![
                TrustedPublicKey {
                    key_id: "desktop-2026-01".to_owned(),
                    public_key: old_key.verifying_key().to_bytes(),
                    revoked: true,
                },
                TrustedPublicKey {
                    key_id: "desktop-2026-12".to_owned(),
                    public_key: new_key.verifying_key().to_bytes(),
                    revoked: false,
                },
            ],
        };

        let manifest = base_manifest("desktop-2026-12");
        let env = sign_manifest(&new_key, "desktop-2026-12", &manifest).unwrap();
        let verified = verify_signed_manifest(&env, &keys, &base_ctx()).unwrap();
        assert_eq!(verified, manifest);

        let revoked_manifest = base_manifest("desktop-2026-01");
        let revoked_env = sign_manifest(&old_key, "desktop-2026-01", &revoked_manifest).unwrap();
        assert_eq!(
            verify_signed_manifest(&revoked_env, &keys, &base_ctx()).unwrap_err(),
            ManifestTrustError::RevokedKey("desktop-2026-01".to_owned())
        );
    }

    #[test]
    fn gate10_rejects_tampered_payload_wrong_channel_arch_and_downgrade() {
        let key = signing_key_from_seed(7);
        let keys = TrustedKeySet {
            keys: vec![TrustedPublicKey {
                key_id: "desktop-k1".to_owned(),
                public_key: key.verifying_key().to_bytes(),
                revoked: false,
            }],
        };

        // 1. Tampered JSON after signing
        let mut tampered_env =
            sign_manifest(&key, "desktop-k1", &base_manifest("desktop-k1")).unwrap();
        tampered_env.manifest_json = tampered_env.manifest_json.replace("0.2.0", "9.9.9");
        assert_eq!(
            verify_signed_manifest(&tampered_env, &keys, &base_ctx()).unwrap_err(),
            ManifestTrustError::InvalidSignature
        );

        // 2. Cross-channel substitution
        let mut prerelease = base_manifest("desktop-k1");
        prerelease.channel = Channel::Prerelease;
        let pre_env = sign_manifest(&key, "desktop-k1", &prerelease).unwrap();
        assert!(matches!(
            verify_signed_manifest(&pre_env, &keys, &base_ctx()).unwrap_err(),
            ManifestTrustError::ChannelMismatch { .. }
        ));

        // 3. Cross-arch substitution
        let mut arm_manifest = base_manifest("desktop-k1");
        arm_manifest.arch = "aarch64".to_owned();
        let arm_env = sign_manifest(&key, "desktop-k1", &arm_manifest).unwrap();
        assert!(matches!(
            verify_signed_manifest(&arm_env, &keys, &base_ctx()).unwrap_err(),
            ManifestTrustError::TargetMismatch { .. }
        ));

        // 4. Remote downgrade / replay rejected
        let mut old_seq = base_manifest("desktop-k1");
        old_seq.release_seq = 10;
        let old_seq_env = sign_manifest(&key, "desktop-k1", &old_seq).unwrap();
        assert!(matches!(
            verify_signed_manifest(&old_seq_env, &keys, &base_ctx()).unwrap_err(),
            ManifestTrustError::SequenceDowngrade { .. }
        ));

        // 5. Minimum compatible app version check
        let mut high_min = base_manifest("desktop-k1");
        high_min.min_app_version = "0.1.5".to_owned();
        let high_min_env = sign_manifest(&key, "desktop-k1", &high_min).unwrap();
        assert!(matches!(
            verify_signed_manifest(&high_min_env, &keys, &base_ctx()).unwrap_err(),
            ManifestTrustError::BelowMinimumAppVersion { .. }
        ));
    }

    #[test]
    fn gate10_artifact_sha256_verification_fails_on_tampered_bytes() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("afflux-gate10-{unique}.bin"));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(b"afflux-signed-binary-payload").unwrap();
        }
        let expected: String = Sha256::digest(b"afflux-signed-binary-payload")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        verify_artifact_sha256(&path, &expected).unwrap();

        std::fs::write(&path, b"corrupted-binary-payload").unwrap();
        let err = verify_artifact_sha256(&path, &expected).unwrap_err();
        assert!(matches!(
            err,
            ArtifactVerificationError::DigestMismatch { .. }
        ));
        let _ = std::fs::remove_file(path);
    }
}
