use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, RwLock};
use zeroize::{Zeroize, ZeroizeOnDrop};

const AUTH_BLOB_VERSION: u8 = 1;
const NONCE_LEN: usize = 24;
#[cfg(any(windows, target_os = "linux"))]
const KEYRING_SERVICE: &str = "afflux";
#[cfg(any(windows, target_os = "linux"))]
const KEYRING_USER: &str = "master-key-v1";

/// Sensitive request credentials stored exclusively in encrypted `auth_blob`
/// (or session-only RAM when no OS keyring is available).
#[derive(Clone, Serialize, Deserialize)]
pub struct AuthBlob {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

impl fmt::Debug for AuthBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthBlob")
            .field("url", &crate::redact::redact_url_for_log(&self.url))
            .field("header_count", &self.headers.len())
            .field("has_cookies", &self.cookies.is_some())
            .field("has_referer", &self.referer.is_some())
            .field("has_user_agent", &self.user_agent.is_some())
            .finish()
    }
}

impl AuthBlob {
    pub fn has_sensitive_data(&self) -> bool {
        !self.headers.is_empty()
            || self.cookies.is_some()
            || self.referer.is_some()
            || self.user_agent.is_some()
            || self.url != crate::redact::sanitize_url_for_storage(&self.url)
    }
}

#[derive(Debug, Clone)]
pub enum KeyError {
    Unavailable(String),
    Corrupt(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "OS keyring unavailable: {msg}"),
            Self::Corrupt(msg) => write!(f, "OS keyring key corrupt: {msg}"),
        }
    }
}

/// Platform key provider for encrypting `auth_blob` at rest.
///
/// Desktop uses [`OsKeyringProvider`]; Android injects an Android Keystore provider;
/// tests inject [`MemoryKeyProvider`].
pub trait KeyProvider: Send + Sync {
    fn load_or_create_key(&self) -> Result<[u8; 32], KeyError>;
}

/// In-memory key provider for unit/integration tests.
pub struct MemoryKeyProvider {
    key: [u8; 32],
}

impl MemoryKeyProvider {
    pub fn from_bytes(key: [u8; 32]) -> Self {
        Self { key }
    }

    pub fn random() -> Result<Self, KeyError> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| KeyError::Unavailable(e.to_string()))?;
        Ok(Self { key })
    }
}

impl KeyProvider for MemoryKeyProvider {
    fn load_or_create_key(&self) -> Result<[u8; 32], KeyError> {
        Ok(self.key)
    }
}

/// Always-unavailable provider used to test session-only fallback mode.
pub struct UnavailableKeyProvider;

impl KeyProvider for UnavailableKeyProvider {
    fn load_or_create_key(&self) -> Result<[u8; 32], KeyError> {
        Err(KeyError::Unavailable(
            "no secret service configured".to_string(),
        ))
    }
}

/// Desktop OS keyring provider (Windows Credential Manager / Linux Secret Service).
#[cfg(any(windows, target_os = "linux"))]
pub struct OsKeyringProvider;

#[cfg(any(windows, target_os = "linux"))]
impl KeyProvider for OsKeyringProvider {
    fn load_or_create_key(&self) -> Result<[u8; 32], KeyError> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
            .map_err(|e| KeyError::Unavailable(e.to_string()))?;
        match entry.get_password() {
            Ok(hex) => decode_key_hex(&hex),
            Err(keyring::Error::NoEntry) => {
                let mut key = [0u8; 32];
                getrandom::fill(&mut key).map_err(|e| KeyError::Unavailable(e.to_string()))?;
                let hex = encode_key_hex(&key);
                entry
                    .set_password(&hex)
                    .map_err(|e| KeyError::Unavailable(e.to_string()))?;
                Ok(key)
            }
            Err(e) => Err(KeyError::Unavailable(e.to_string())),
        }
    }
}

/// Fallback constructor for non-desktop platforms (e.g. Android until Keystore provider is injected).
#[cfg(not(any(windows, target_os = "linux")))]
pub struct OsKeyringProvider;

#[cfg(not(any(windows, target_os = "linux")))]
impl KeyProvider for OsKeyringProvider {
    fn load_or_create_key(&self) -> Result<[u8; 32], KeyError> {
        Err(KeyError::Unavailable(
            "platform must inject a KeyProvider (e.g. Android Keystore)".to_string(),
        ))
    }
}

#[cfg(any(windows, target_os = "linux", test))]
fn encode_key_hex(key: &[u8; 32]) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(any(windows, target_os = "linux", test))]
fn decode_key_hex(hex: &str) -> Result<[u8; 32], KeyError> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return Err(KeyError::Corrupt("expected 64-character hex key".into()));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16)
            .map_err(|e| KeyError::Corrupt(e.to_string()))?;
    }
    Ok(out)
}

struct MasterKey([u8; 32]);

impl Drop for MasterKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for MasterKey {}

/// Manages credential encryption at rest with automatic session-only RAM fallback
/// when no OS keyring is available. **Never writes plaintext secrets to disk.**
#[derive(Clone)]
pub struct AuthStore {
    key: Option<Arc<MasterKey>>,
    session_cache: Arc<RwLock<HashMap<u64, AuthBlob>>>,
    session_notice: Option<String>,
}

impl AuthStore {
    pub fn from_provider(provider: &dyn KeyProvider) -> Self {
        match provider.load_or_create_key() {
            Ok(bytes) => Self {
                key: Some(Arc::new(MasterKey(bytes))),
                session_cache: Arc::new(RwLock::new(HashMap::new())),
                session_notice: None,
            },
            Err(err) => {
                tracing::warn!(
                    "No OS keyring available ({err}); running in session-only credential mode"
                );
                Self {
                    key: None,
                    session_cache: Arc::new(RwLock::new(HashMap::new())),
                    session_notice: Some(format!(
                        "OS keyring unavailable ({err}); cookies, auth headers, and signed URLs are kept in memory only and will require link refresh after restart."
                    )),
                }
            }
        }
    }

    pub fn from_os_keyring() -> Self {
        Self::from_provider(&OsKeyringProvider)
    }

    /// Returns `true` when credentials are kept in RAM only (no persistent keyring key).
    pub fn is_session_only(&self) -> bool {
        self.key.is_none()
    }

    /// Human-readable status notice when running in session-only mode.
    pub fn session_only_notice(&self) -> Option<&str> {
        self.session_notice.as_deref()
    }

    /// Stores `blob` in RAM cache and returns an encrypted DB blob if a persistent key is active.
    /// Returns `Ok(None)` in session-only mode (never plaintext!).
    pub fn protect(&self, download_id: u64, blob: &AuthBlob) -> Result<Option<Vec<u8>>, String> {
        if let Ok(mut cache) = self.session_cache.write() {
            cache.insert(download_id, blob.clone());
        }
        let Some(ref key) = self.key else {
            return Ok(None);
        };
        let plaintext = serde_json::to_vec(blob).map_err(|e| e.to_string())?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes).map_err(|e| e.to_string())?;
        let cipher = XChaCha20Poly1305::new((&key.0).into());
        let aad = download_id.to_le_bytes();
        let nonce = XNonce::try_from(nonce_bytes.as_slice()).map_err(|e| e.to_string())?;
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|e| e.to_string())?;

        let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
        out.push(AUTH_BLOB_VERSION);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(Some(out))
    }

    /// Retrieves `AuthBlob` from RAM cache or decrypts `encrypted_blob` from SQLite.
    pub fn load(&self, download_id: u64, encrypted_blob: Option<&[u8]>) -> Option<AuthBlob> {
        if let Ok(cache) = self.session_cache.read()
            && let Some(cached) = cache.get(&download_id)
        {
            return Some(cached.clone());
        }
        let data = encrypted_blob?;
        let key = self.key.as_ref()?;
        if data.len() < 1 + NONCE_LEN + 16 || data[0] != AUTH_BLOB_VERSION {
            return None;
        }
        let nonce = XNonce::try_from(&data[1..1 + NONCE_LEN]).ok()?;
        let ciphertext = &data[1 + NONCE_LEN..];
        let cipher = XChaCha20Poly1305::new((&key.0).into());
        let aad = download_id.to_le_bytes();
        let plaintext = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .ok()?;
        let blob: AuthBlob = serde_json::from_slice(&plaintext).ok()?;
        if let Ok(mut cache) = self.session_cache.write() {
            cache.insert(download_id, blob.clone());
        }
        Some(blob)
    }

    /// Removes cached in-memory credentials for a download (e.g. after cancel/delete).
    pub fn evict(&self, download_id: u64) {
        if let Ok(mut cache) = self.session_cache.write() {
            cache.remove(&download_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_encrypted_auth_blob_and_aad_binding() {
        let provider = MemoryKeyProvider::from_bytes([0x42u8; 32]);
        let store = AuthStore::from_provider(&provider);
        assert!(!store.is_session_only());

        let blob = AuthBlob {
            url: "https://cdn.example.com/file.bin?sig=secret".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer tok".into())]),
            cookies: Some("sid=123".into()),
            referer: Some("https://example.com".into()),
            user_agent: Some("Afflux/0.1".into()),
        };

        let encrypted = store.protect(7, &blob).unwrap().expect("should encrypt");
        let raw_text = String::from_utf8_lossy(&encrypted);
        assert!(!raw_text.contains("secret"));
        assert!(!raw_text.contains("Bearer tok"));
        assert!(!raw_text.contains("sid=123"));

        // Fresh store with same key decrypts cleanly.
        let reloaded = AuthStore::from_provider(&provider);
        let decoded = reloaded.load(7, Some(&encrypted)).expect("should decrypt");
        assert_eq!(decoded.url, blob.url);
        assert_eq!(decoded.cookies, blob.cookies);

        // Wrong download ID fails AAD verification.
        assert!(reloaded.load(8, Some(&encrypted)).is_none());
    }

    #[test]
    fn session_only_mode_never_persists_blob() {
        let store = AuthStore::from_provider(&UnavailableKeyProvider);
        assert!(store.is_session_only());
        assert!(store.session_only_notice().is_some());

        let blob = AuthBlob {
            url: "https://cdn.example.com/file.bin?sig=secret".into(),
            headers: BTreeMap::new(),
            cookies: Some("sid=topsecret".into()),
            referer: None,
            user_agent: None,
        };
        assert_eq!(store.protect(1, &blob).unwrap(), None);
        assert_eq!(store.load(1, None).unwrap().cookies, blob.cookies);

        // After simulated restart (fresh store), RAM credentials are gone.
        let after_restart = AuthStore::from_provider(&UnavailableKeyProvider);
        assert!(after_restart.load(1, None).is_none());
    }

    #[test]
    fn debug_redacts_secrets() {
        let blob = AuthBlob {
            url: "https://user:pw@cdn.example.com/f?sig=secret".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer supersecret".into())]),
            cookies: Some("sid=topsecretval".into()),
            referer: None,
            user_agent: None,
        };
        let dbg = format!("{blob:?}");
        assert!(!dbg.contains("supersecret"));
        assert!(!dbg.contains("topsecretval"));
        assert!(!dbg.contains("user:pw"));
        assert!(!dbg.contains("sig=secret"));
    }

    #[test]
    fn key_hex_roundtrip() {
        let key = [0xABu8; 32];
        let hex = encode_key_hex(&key);
        assert_eq!(hex.len(), 64);
        assert_eq!(decode_key_hex(&hex).unwrap(), key);
        assert!(decode_key_hex("short").is_err());
    }
}
