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
const AUTH_BLOB_FIELD_TAG: &[u8] = b"auth_blob";
const NONCE_LEN: usize = 24;

fn build_aad(download_id: u64, field_tag: &[u8], version: u8) -> Vec<u8> {
    let mut aad = Vec::with_capacity(1 + 4 + field_tag.len() + 8);
    aad.push(version);
    aad.extend_from_slice(&(field_tag.len() as u32).to_le_bytes());
    aad.extend_from_slice(field_tag);
    aad.extend_from_slice(&download_id.to_le_bytes());
    aad
}
#[cfg(any(windows, target_os = "linux"))]
const KEYRING_SERVICE: &str = "afflux";
#[cfg(any(windows, target_os = "linux"))]
const KEYRING_USER: &str = "master-key-v1";
#[cfg(any(windows, target_os = "linux"))]
const KEYRING_PROXY_USER: &str = "proxy-url-v1";
#[cfg(any(windows, target_os = "linux"))]
const KEYRING_ARCHIVE_PASSWORDS_USER: &str = "archive-passwords-v1";

/// Loads encrypted archive extraction passwords from the OS keyring.
/// Never falls back to plaintext files on disk.
pub fn load_os_archive_passwords() -> Result<Vec<String>, KeyError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ARCHIVE_PASSWORDS_USER)
            .map_err(|e| KeyError::Unavailable(e.to_string()))?;
        match entry.get_password() {
            Ok(raw) if !raw.trim().is_empty() => serde_json::from_str::<Vec<String>>(&raw)
                .map_err(|e| KeyError::Corrupt(format!("corrupt archive passwords entry: {e}"))),
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(Vec::new()),
            Err(e) => Err(KeyError::Unavailable(e.to_string())),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(Vec::new())
    }
}

/// Saves archive extraction passwords into the OS keyring (deduplicated, capped at 64 entries).
pub fn save_os_archive_passwords(passwords: &[String]) -> Result<(), KeyError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let mut clean = Vec::new();
        for pw in passwords.iter().take(64) {
            if !pw.is_empty() && !clean.contains(pw) {
                clean.push(pw.clone());
            }
        }
        let json = serde_json::to_string(&clean)
            .map_err(|e| KeyError::Unavailable(format!("serialize failed: {e}")))?;
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ARCHIVE_PASSWORDS_USER)
            .map_err(|e| KeyError::Unavailable(e.to_string()))?;
        entry
            .set_password(&json)
            .map_err(|e| KeyError::Unavailable(e.to_string()))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = passwords;
        Err(KeyError::Unavailable(
            "OS keyring not supported on this platform".into(),
        ))
    }
}

/// Deletes all saved archive extraction passwords from the OS keyring.
pub fn delete_os_archive_passwords() -> Result<(), KeyError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ARCHIVE_PASSWORDS_USER)
            .map_err(|e| KeyError::Unavailable(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(KeyError::Unavailable(e.to_string())),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(())
    }
}

/// Loads a credentialed proxy URL from the OS keyring, if configured.
/// Never falls back to plaintext files on disk.
pub fn load_os_proxy_secret() -> Result<Option<String>, KeyError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_PROXY_USER)
            .map_err(|e| KeyError::Unavailable(e.to_string()))?;
        match entry.get_password() {
            Ok(secret) if !secret.trim().is_empty() => Ok(Some(secret)),
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(KeyError::Unavailable(e.to_string())),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(None)
    }
}

/// Saves a credentialed proxy URL into the OS keyring.
pub fn save_os_proxy_secret(proxy_url: &str) -> Result<(), KeyError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_PROXY_USER)
            .map_err(|e| KeyError::Unavailable(e.to_string()))?;
        entry
            .set_password(proxy_url.trim())
            .map_err(|e| KeyError::Unavailable(e.to_string()))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = proxy_url;
        Err(KeyError::Unavailable(
            "OS keyring not supported on this platform".into(),
        ))
    }
}

/// Removes any stored proxy URL from the OS keyring.
pub fn delete_os_proxy_secret() -> Result<(), KeyError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_PROXY_USER)
            .map_err(|e| KeyError::Unavailable(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(KeyError::Unavailable(e.to_string())),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(())
    }
}

/// Selected subtitle track persisted inside encrypted [`AdaptiveAuthState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveSubtitleSpec {
    pub language: String,
    pub url: String,
    #[serde(default = "default_sub_ext")]
    pub ext: String,
}

fn default_sub_ext() -> String {
    "vtt".to_string()
}

/// Adaptive HLS/DASH resume state stored exclusively inside encrypted [`AuthBlob`]
/// (or session-only RAM when no OS keyring is available). Never plaintext on disk.
#[derive(Clone, Serialize, Deserialize)]
pub struct AdaptiveAuthState {
    pub source_url: String,
    pub video_url: String,
    #[serde(default)]
    pub audio_url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub audio_only: bool,
    #[serde(default)]
    pub save_as_mkv: bool,
    #[serde(default)]
    pub audio_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub subtitles: Vec<AdaptiveSubtitleSpec>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
}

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
    #[serde(default)]
    pub adaptive: Option<AdaptiveAuthState>,
}

impl fmt::Debug for AuthBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthBlob")
            .field("url", &crate::redact::redact_url_for_log(&self.url))
            .field("header_count", &self.headers.len())
            .field("has_cookies", &self.cookies.is_some())
            .field("has_referer", &self.referer.is_some())
            .field("has_user_agent", &self.user_agent.is_some())
            .field("has_adaptive", &self.adaptive.is_some())
            .finish()
    }
}

impl AuthBlob {
    pub fn has_sensitive_data(&self) -> bool {
        !self.headers.is_empty()
            || self.cookies.is_some()
            || self.referer.is_some()
            || self.user_agent.is_some()
            || self.adaptive.is_some()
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
    key_corrupt: bool,
}

impl AuthStore {
    pub fn from_provider(provider: &dyn KeyProvider) -> Self {
        match provider.load_or_create_key() {
            Ok(bytes) => Self {
                key: Some(Arc::new(MasterKey(bytes))),
                session_cache: Arc::new(RwLock::new(HashMap::new())),
                session_notice: None,
                key_corrupt: false,
            },
            Err(KeyError::Corrupt(msg)) => {
                tracing::error!(
                    "OS keyring master key is corrupt ({msg}); refusing to overwrite it and falling back to session-only mode"
                );
                Self {
                    key: None,
                    session_cache: Arc::new(RwLock::new(HashMap::new())),
                    session_notice: Some(format!(
                        "Saved OS keyring key is corrupt ({msg}). Existing encrypted logins cannot be decrypted until repaired; new credentials are kept in memory only."
                    )),
                    key_corrupt: true,
                }
            }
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
                    key_corrupt: false,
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

    /// Returns `true` when an existing keyring key was present but corrupt/unreadable.
    pub fn is_key_corrupt(&self) -> bool {
        self.key_corrupt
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
        let aad = build_aad(download_id, AUTH_BLOB_FIELD_TAG, AUTH_BLOB_VERSION);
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
        let aad = build_aad(download_id, AUTH_BLOB_FIELD_TAG, data[0]);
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
        let provider = MemoryKeyProvider::random().unwrap();
        let raw_key = provider.load_or_create_key().unwrap();
        let store = AuthStore::from_provider(&provider);
        assert!(!store.is_session_only());

        let blob = AuthBlob {
            url: "https://cdn.example.com/file.bin?sig=secret".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer tok".into())]),
            cookies: Some("sid=123".into()),
            referer: Some("https://example.com".into()),
            user_agent: Some("Afflux/0.1".into()),
            adaptive: None,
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

        // Tampered version byte fails AAD verification on a fresh store (bypassing RAM cache).
        let mut tampered = encrypted.clone();
        tampered[0] = AUTH_BLOB_VERSION + 1;
        let fresh = AuthStore::from_provider(&provider);
        assert!(fresh.load(7, Some(&tampered)).is_none());

        // Wrong field tag fails AAD verification.
        let cipher = XChaCha20Poly1305::new((&raw_key).into());
        let nonce = XNonce::try_from(&encrypted[1..1 + NONCE_LEN]).unwrap();
        let wrong_aad = build_aad(7, b"other_field", AUTH_BLOB_VERSION);
        assert!(
            cipher
                .decrypt(
                    &nonce,
                    Payload {
                        msg: &encrypted[1 + NONCE_LEN..],
                        aad: &wrong_aad,
                    },
                )
                .is_err()
        );
    }

    #[test]
    fn corrupt_key_sets_distinct_flag_and_notice() {
        struct CorruptKeyProvider;
        impl KeyProvider for CorruptKeyProvider {
            fn load_or_create_key(&self) -> Result<[u8; 32], KeyError> {
                Err(KeyError::Corrupt("bad hex length".into()))
            }
        }
        let store = AuthStore::from_provider(&CorruptKeyProvider);
        assert!(store.is_session_only());
        assert!(store.is_key_corrupt());
        assert!(
            store
                .session_only_notice()
                .unwrap()
                .to_ascii_lowercase()
                .contains("corrupt")
        );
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
            adaptive: None,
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
            adaptive: None,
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

    #[test]
    fn adaptive_auth_state_encrypts_and_redacts_urls() {
        let provider = MemoryKeyProvider::random().unwrap();
        let store = AuthStore::from_provider(&provider);
        let blob = AuthBlob {
            url: "https://example.com/watch?v=abc".into(),
            headers: BTreeMap::from([("X-Stream".into(), "tok-video".into())]),
            cookies: None,
            referer: Some("https://example.com".into()),
            user_agent: None,
            adaptive: Some(AdaptiveAuthState {
                source_url: "https://example.com/watch?v=abc".into(),
                video_url: "https://cdn.example.com/seg.m3u8?sig=secret-vid".into(),
                audio_url: Some("https://cdn.example.com/aud.m3u8?sig=secret-aud".into()),
                filename: Some("clip".into()),
                audio_only: false,
                save_as_mkv: true,
                audio_headers: BTreeMap::from([("X-Audio".into(), "tok-aud".into())]),
                subtitles: vec![AdaptiveSubtitleSpec {
                    language: "en".into(),
                    url: "https://cdn.example.com/en.vtt?sig=sub-tok".into(),
                    ext: "vtt".into(),
                }],
                thumbnail_url: Some("https://img.example.com/t.jpg?sig=thumb".into()),
            }),
        };
        assert!(blob.has_sensitive_data());
        let dbg = format!("{blob:?}");
        assert!(!dbg.contains("secret-vid"));
        assert!(!dbg.contains("secret-aud"));
        assert!(!dbg.contains("sub-tok"));

        let enc = store.protect(42, &blob).unwrap().expect("encrypted");
        let raw = String::from_utf8_lossy(&enc);
        assert!(!raw.contains("secret-vid"));
        assert!(!raw.contains("secret-aud"));
        assert!(!raw.contains("tok-aud"));

        let reloaded = AuthStore::from_provider(&provider);
        let dec = reloaded.load(42, Some(&enc)).expect("decrypts");
        let adapt = dec.adaptive.expect("adaptive state preserved");
        assert!(adapt.save_as_mkv);
        assert_eq!(adapt.subtitles.len(), 1);
        assert_eq!(adapt.subtitles[0].language, "en");
        assert!(reloaded.load(43, Some(&enc)).is_none());
    }
}
