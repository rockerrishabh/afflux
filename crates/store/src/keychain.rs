use crate::crypto::KeyId;
#[cfg(not(target_os = "android"))]
use crate::repo::Store;
use crate::types::StoreError;
use sha2::{Digest, Sha256};
use thiserror::Error;

#[cfg(not(target_os = "android"))]
const SETTING_MASTER_KEY_ID: &str = "master_key_id";

#[derive(Debug, Error)]
pub enum MasterKeyError {
    #[error("keychain entry missing or locked for existing key_id {0} (fail-closed)")]
    KeychainMissingOrLocked(String),
    #[error("keychain key_id mismatch: expected {expected}, got {actual}")]
    KeyMismatch { expected: String, actual: String },
    #[error("malformed master key in keychain")]
    MalformedKey,
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[cfg(not(target_os = "android"))]
    #[error("keyring error: {0}")]
    Keyring(#[from] keyring::Error),
}

#[must_use]
pub fn derive_key_id(key: &[u8; 32]) -> KeyId {
    let digest = Sha256::digest(key);
    let mut id = [0u8; 8];
    id.copy_from_slice(&digest[..8]);
    id
}

#[must_use]
pub fn key_id_hex(id: KeyId) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// Loads or initializes the 256-bit master key from the desktop OS keychain (`keyring`),
/// failing closed if SQLite already records a `master_key_id` that cannot be retrieved.
#[cfg(not(target_os = "android"))]
pub fn load_or_init_desktop_key(
    store: &mut Store,
    service: &str,
    account: &str,
) -> Result<([u8; 32], KeyId), MasterKeyError> {
    let entry = keyring::Entry::new(service, account)?;
    let recorded_id = store.get_setting(SETTING_MASTER_KEY_ID)?;

    match entry.get_secret() {
        Ok(bytes) => {
            let key: [u8; 32] = bytes.try_into().map_err(|_| MasterKeyError::MalformedKey)?;
            let actual_id = derive_key_id(&key);
            let actual_hex = key_id_hex(actual_id);
            if let Some(expected_hex) = recorded_id {
                if expected_hex != actual_hex {
                    return Err(MasterKeyError::KeyMismatch {
                        expected: expected_hex,
                        actual: actual_hex,
                    });
                }
            } else {
                store.set_setting(SETTING_MASTER_KEY_ID, &actual_hex)?;
            }
            Ok((key, actual_id))
        }
        Err(keyring::Error::NoEntry) => {
            if let Some(expected_hex) = recorded_id {
                return Err(MasterKeyError::KeychainMissingOrLocked(expected_hex));
            }
            let mut key = [0u8; 32];
            rand::fill(&mut key);
            let id = derive_key_id(&key);
            let id_hex = key_id_hex(id);
            entry.set_secret(&key)?;
            store.set_setting(SETTING_MASTER_KEY_ID, &id_hex)?;
            Ok((key, id))
        }
        Err(err) => Err(MasterKeyError::Keyring(err)),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::crypto::{open_secret, seal_secret};

    #[test]
    fn live_desktop_keyring_roundtrip_and_fail_closed() {
        let mut store = Store::open_in_memory().unwrap();
        let service = "dev.afflux.test";
        let account = format!("afflux-keyring-test-{}", std::process::id());

        // Ensure clean initial state
        if let Ok(entry) = keyring::Entry::new(service, &account) {
            let _ = entry.delete_credential();
        }

        let (key, key_id) = load_or_init_desktop_key(&mut store, service, &account).unwrap();
        let sealed = seal_secret(&key, key_id, 1, "cookie", b"sid=wincred").unwrap();

        let (reloaded_key, reloaded_id) =
            load_or_init_desktop_key(&mut store, service, &account).unwrap();
        assert_eq!(reloaded_key, key);
        assert_eq!(reloaded_id, key_id);
        assert_eq!(
            open_secret(&reloaded_key, reloaded_id, 1, "cookie", &sealed).unwrap(),
            b"sid=wincred"
        );

        // Delete keychain credential while DB still expects `master_key_id`: must fail closed
        keyring::Entry::new(service, &account)
            .unwrap()
            .delete_credential()
            .unwrap();
        assert!(matches!(
            load_or_init_desktop_key(&mut store, service, &account),
            Err(MasterKeyError::KeychainMissingOrLocked(_))
        ));
    }
}
