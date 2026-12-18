use crate::crypto::{KeyId, open_secret, seal_secret};
use crate::repo::Store;
use crate::types::{HEADERS_FIELD_TYPE, StoreError, now_epoch_secs};
use afflux_domain::DownloadId;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

impl Store {
    /// Seals and persists per-download request headers (replacing any
    /// previous record). The job row must already exist (FK). Header
    /// values never leave the sealed blob.
    pub fn put_download_headers(
        &mut self,
        key: &[u8; 32],
        key_id: KeyId,
        download_id: DownloadId,
        origin: &str,
        headers: &[(String, String)],
    ) -> Result<(), StoreError> {
        let plaintext = serde_json::to_vec(headers)
            .map_err(|e| StoreError::Secret(format!("header serialization failed: {e}")))?;
        let sealed = seal_secret(key, key_id, download_id.0, HEADERS_FIELD_TYPE, &plaintext)
            .map_err(|e| StoreError::Secret(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM credentials WHERE download_id = ?1 AND field_type = ?2",
            params![download_id.0 as i64, HEADERS_FIELD_TYPE],
        )?;
        tx.execute(
            "INSERT INTO credentials (download_id, origin, field_type, payload, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                download_id.0 as i64,
                origin,
                HEADERS_FIELD_TYPE,
                sealed,
                now_epoch_secs(),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Opens sealed per-download headers. `Ok(None)` = no record.
    /// Decryption/key mismatch is an error (fail-closed, ADR-0008).
    pub fn load_download_headers(
        &self,
        key: &[u8; 32],
        key_id: KeyId,
        download_id: DownloadId,
    ) -> Result<Option<Vec<(String, String)>>, StoreError> {
        let payload: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT payload FROM credentials
                 WHERE download_id = ?1 AND field_type = ?2 ORDER BY id DESC LIMIT 1",
                params![download_id.0 as i64, HEADERS_FIELD_TYPE],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let plaintext = open_secret(key, key_id, download_id.0, HEADERS_FIELD_TYPE, &payload)
            .map_err(|e| StoreError::Secret(e.to_string()))?;
        let headers: Vec<(String, String)> = serde_json::from_slice(&plaintext)
            .map_err(|e| StoreError::Secret(format!("sealed headers are corrupt: {e}")))?;
        Ok(Some(headers))
    }

    pub fn has_download_headers(&self, download_id: DownloadId) -> Result<bool, StoreError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM credentials WHERE download_id = ?1 AND field_type = ?2",
            params![download_id.0 as i64, HEADERS_FIELD_TYPE],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Purges sealed headers (on completion/removal, per ADR-0008 lifecycle).
    pub fn delete_download_headers(&mut self, download_id: DownloadId) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM credentials WHERE download_id = ?1 AND field_type = ?2",
            params![download_id.0 as i64, HEADERS_FIELD_TYPE],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{NewHttpJob, origin_of_url};
    use afflux_domain::segment::partition_static;
    use afflux_domain::{Generation, RepresentationIdentity};

    #[test]
    fn download_headers_seal_roundtrip_replace_and_purge() {
        let mut store = Store::open_in_memory().unwrap();
        let dl = DownloadId(7);
        let generation = Generation(1);
        let segs = partition_static(dl, generation, 100, 1);
        let id = RepresentationIdentity {
            etag: None,
            last_modified: None,
            total_len: Some(100),
        };
        store
            .create_http_job(&NewHttpJob {
                download_id: dl,
                generation,
                url: "http://example/file",
                identity: &id,
                expected_hash: None,
                staging_path: "a.part",
                destination_path: "a",
                segments: &segs,
            })
            .unwrap();

        let key = [9u8; 32];
        let key_id = crate::crypto::KeyId::from([3u8; 8]);
        let wrong_key = [8u8; 32];

        assert!(!store.has_download_headers(dl).unwrap());
        assert!(
            store
                .load_download_headers(&key, key_id, dl)
                .unwrap()
                .is_none()
        );

        let headers = vec![("Authorization".to_owned(), "Bearer secret".to_owned())];
        store
            .put_download_headers(&key, key_id, dl, "http://example", &headers)
            .unwrap();
        assert!(store.has_download_headers(dl).unwrap());
        assert_eq!(
            store.load_download_headers(&key, key_id, dl).unwrap(),
            Some(headers)
        );
        assert!(matches!(
            store.load_download_headers(&wrong_key, key_id, dl),
            Err(StoreError::Secret(_))
        ));

        let headers2 = vec![("Cookie".to_owned(), "sid=1".to_owned())];
        store
            .put_download_headers(&key, key_id, dl, "http://example", &headers2)
            .unwrap();
        assert_eq!(
            store.load_download_headers(&key, key_id, dl).unwrap(),
            Some(headers2)
        );

        store.delete_download_headers(dl).unwrap();
        assert!(!store.has_download_headers(dl).unwrap());
        assert_eq!(
            origin_of_url("https://user:pw@ex.com:8443/a?b=1"),
            "https://ex.com:8443"
        );
    }
}
