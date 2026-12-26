use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFileEntry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedUpdateManifest {
    pub version: String,
    pub channel: String,
    pub files: Vec<UpdateFileEntry>,
}

/// Parses a `MAJOR.MINOR.PATCH` semantic version string (optional leading `v`).
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `true` only when `candidate` is strictly newer than `installed`.
pub fn is_newer_version(candidate: &str, installed: &str) -> bool {
    match (parse_semver(candidate), parse_semver(installed)) {
        (Some(c), Some(i)) => c > i,
        _ => false,
    }
}

/// Accepts only relative paths made solely of normal components with no drive/colon prefix.
pub fn is_safe_update_rel_path(raw: &str) -> bool {
    if raw.is_empty() || raw.contains(':') {
        return false;
    }
    let mut saw_normal = false;
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(_) => saw_normal = true,
            _ => return false,
        }
    }
    saw_normal
}

/// Verifies a detached Ed25519 signature over the exact manifest bytes and
/// parses the manifest JSON only after signature verification succeeds.
pub fn verify_update_manifest(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    public_key_bytes: &[u8],
) -> Result<SignedUpdateManifest, String> {
    if public_key_bytes.len() != 32 {
        return Err("Ed25519 public key must be 32 bytes".into());
    }
    if signature_bytes.len() != 64 {
        return Err("Ed25519 signature must be 64 bytes".into());
    }
    let pk = UnparsedPublicKey::new(&ED25519, public_key_bytes);
    pk.verify(manifest_bytes, signature_bytes)
        .map_err(|_| "Update manifest Ed25519 signature verification failed".to_string())?;
    let manifest: SignedUpdateManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("Invalid update manifest JSON: {e}"))?;
    if parse_semver(&manifest.version).is_none() {
        return Err(format!(
            "Invalid semantic version '{}' in update manifest",
            manifest.version
        ));
    }
    for entry in &manifest.files {
        if !is_safe_update_rel_path(&entry.path) {
            return Err(format!(
                "Refusing unsafe update entry path '{}'",
                entry.path
            ));
        }
        if entry.sha256.len() != 64 || !entry.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "Invalid SHA-256 digest for update entry '{}'",
                entry.path
            ));
        }
    }
    Ok(manifest)
}

/// Verifies a signed update manifest and rejects downgrades / same-version replays.
#[allow(dead_code)]
pub fn verify_update_manifest_for_installed(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    public_key_bytes: &[u8],
    installed_version: &str,
) -> Result<SignedUpdateManifest, String> {
    let manifest = verify_update_manifest(manifest_bytes, signature_bytes, public_key_bytes)?;
    if !is_newer_version(&manifest.version, installed_version) {
        return Err(format!(
            "Refusing update manifest v{}: not newer than installed v{installed_version}",
            manifest.version
        ));
    }
    Ok(manifest)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Streams `path` and verifies its SHA-256 matches `expected_hex` (case-insensitive).
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got = to_hex(&hasher.finalize());
    if !got.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(format!(
            "SHA-256 mismatch for {} (expected {}, got {got})",
            path.display(),
            expected_hex.trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn test_manifest_json(version: &str, path: &str) -> Vec<u8> {
        let m = SignedUpdateManifest {
            version: version.into(),
            channel: "stable".into(),
            files: vec![UpdateFileEntry {
                path: path.into(),
                sha256: "a".repeat(64),
                size: 1234,
            }],
        };
        serde_json::to_vec(&m).unwrap()
    }

    #[test]
    fn ed25519_verifier_accepts_valid_and_rejects_tampered_or_wrong_key() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let bytes = test_manifest_json("0.4.0", "affluxd.exe");
        let sig = kp.sign(&bytes);

        let parsed = verify_update_manifest(&bytes, sig.as_ref(), kp.public_key().as_ref())
            .expect("valid signature should verify");
        assert_eq!(parsed.version, "0.4.0");
        assert!(
            verify_update_manifest_for_installed(
                &bytes,
                sig.as_ref(),
                kp.public_key().as_ref(),
                "0.3.0"
            )
            .is_ok()
        );
        // Same-version replay and downgrade must be rejected.
        assert!(
            verify_update_manifest_for_installed(
                &bytes,
                sig.as_ref(),
                kp.public_key().as_ref(),
                "0.4.0"
            )
            .is_err()
        );
        assert!(
            verify_update_manifest_for_installed(
                &bytes,
                sig.as_ref(),
                kp.public_key().as_ref(),
                "0.5.0"
            )
            .is_err()
        );

        let mut tampered = bytes.clone();
        tampered[0] = b' ';
        assert!(verify_update_manifest(&tampered, sig.as_ref(), kp.public_key().as_ref()).is_err());

        let other_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let other_kp = Ed25519KeyPair::from_pkcs8(other_pkcs8.as_ref()).unwrap();
        assert!(
            verify_update_manifest(&bytes, sig.as_ref(), other_kp.public_key().as_ref()).is_err()
        );
    }

    #[test]
    fn update_rel_path_rejects_escape_and_drive_prefixes() {
        assert!(is_safe_update_rel_path("affluxd.exe"));
        assert!(is_safe_update_rel_path("sub/file..name.bin"));
        assert!(!is_safe_update_rel_path(""));
        assert!(!is_safe_update_rel_path("../affluxd.exe"));
        assert!(!is_safe_update_rel_path("/etc/passwd"));
        assert!(!is_safe_update_rel_path("C:evil.exe"));
        assert!(!is_safe_update_rel_path("./affluxd.exe"));
    }

    #[test]
    fn semver_ordering_handles_upgrades_and_downgrades() {
        assert!(is_newer_version("0.4.0", "0.3.9"));
        assert!(is_newer_version("v1.0.0", "0.99.99"));
        assert!(!is_newer_version("0.3.0", "0.3.0"));
        assert!(!is_newer_version("0.2.9", "0.3.0"));
        assert!(!is_newer_version("bad", "0.3.0"));
    }

    #[test]
    fn sha256_verifier_checks_file_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("bin");
        std::fs::write(&p, b"afflux-update-payload").unwrap();
        let expected = to_hex(&Sha256::digest(b"afflux-update-payload"));
        assert!(verify_file_sha256(&p, &expected).is_ok());
        assert!(verify_file_sha256(&p, &"0".repeat(64)).is_err());
    }
}
