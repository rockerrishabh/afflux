use crate::repo::Store;
use crate::types::{StoreError, now_epoch_secs};
use afflux_domain::{CollisionPolicy, DownloadId, FinalizationIntent, Generation, JobState};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

impl Store {
    pub fn record_finalization_intent(
        &mut self,
        intent: &FinalizationIntent,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE jobs SET state = ?1, updated_at = ?2 WHERE id = ?3 AND generation = ?4",
            params![
                JobState::Finalizing.as_str(),
                now_epoch_secs(),
                intent.download_id.0 as i64,
                intent.generation.0 as i64,
            ],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO finalization_intents
             (download_id, generation, staging_path, destination_path, expected_len, sha256_hex, collision_policy)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                intent.download_id.0 as i64,
                intent.generation.0 as i64,
                intent.staging_path,
                intent.destination_path,
                intent.expected_len as i64,
                intent.sha256_hex,
                intent.collision_policy.as_str(),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn pending_finalization_intents(&self) -> Result<Vec<FinalizationIntent>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT f.download_id, f.generation, f.staging_path, f.destination_path,
                    f.expected_len, f.sha256_hex, f.collision_policy
             FROM finalization_intents f
             JOIN jobs j ON j.id = f.download_id
             WHERE j.state = 'Finalizing'",
        )?;
        let rows = stmt.query_map([], |row| {
            let policy_s: String = row.get(6)?;
            Ok((
                DownloadId(row.get::<_, i64>(0)? as u64),
                Generation(row.get::<_, i64>(1)? as u64),
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? as u64,
                row.get::<_, Option<String>>(5)?,
                policy_s,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (
                download_id,
                generation,
                staging_path,
                destination_path,
                expected_len,
                sha256_hex,
                policy_s,
            ) = item?;
            let collision_policy: CollisionPolicy =
                policy_s.parse().map_err(StoreError::InvalidState)?;
            out.push(FinalizationIntent {
                download_id,
                generation,
                staging_path,
                destination_path,
                expected_len,
                sha256_hex,
                collision_policy,
            });
        }
        Ok(out)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }
}
