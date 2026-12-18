use crate::http::EngineError;
use crate::storage::{PublishOutcome, publish_no_clobber};
use afflux_domain::{FinalizationIntent, JobState, ReconciliationDecision, reconcile_finalizing};
use afflux_store::Store;
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashKind {
    Sha256,
    Sha1,
    Md5,
    Blake3,
}

impl HashKind {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha1 => "sha1",
            Self::Md5 => "md5",
            Self::Blake3 => "blake3",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "sha256" | "sha-256" => Some(Self::Sha256),
            "sha1" | "sha-1" => Some(Self::Sha1),
            "md5" => Some(Self::Md5),
            "blake3" => Some(Self::Blake3),
            _ => None,
        }
    }
}

/// Streams `path` through the selected hash algorithm, returning lowercase hex.
pub fn compute_hash_file(kind: HashKind, path: &Path) -> Result<String, EngineError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    Ok(match kind {
        HashKind::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hex(&hasher.finalize())
        }
        HashKind::Sha1 => {
            use sha1::Digest as _;
            let mut hasher = sha1::Sha1::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hex(&hasher.finalize())
        }
        HashKind::Md5 => {
            let mut ctx = md5::Context::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                ctx.consume(&buf[..n]);
            }
            hex(&ctx.finalize().0)
        }
        HashKind::Blake3 => {
            let mut hasher = blake3::Hasher::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hasher.finalize().to_hex().to_string()
        }
    })
}

pub fn finalize_intent(store: &mut Store, intent: &FinalizationIntent) -> Result<(), EngineError> {
    match finalize_intent_inner(store, intent) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Never strand the job in `Finalizing`: later applies (runner
            // retries, startup reconciliation) only resume from a terminal
            // or resumable state, so an errored finalize must land in
            // `Failed` where the user can see and retry it.
            let _ = store.set_job_state(intent.download_id, intent.generation, JobState::Failed);
            Err(e)
        }
    }
}

fn finalize_intent_inner(
    store: &mut Store,
    intent: &FinalizationIntent,
) -> Result<(), EngineError> {
    let staging = Path::new(&intent.staging_path);
    let dest = Path::new(&intent.destination_path);

    let partial_exists = staging.exists();
    let dest_exists = dest.exists();
    let dest_matches = if dest_exists {
        verify_file(dest, intent.expected_len, intent.sha256_hex.as_deref())?
    } else {
        false
    };

    match reconcile_finalizing(partial_exists, dest_exists, dest_matches) {
        ReconciliationDecision::RetryFinalization => {
            if !verify_file(staging, intent.expected_len, intent.sha256_hex.as_deref())? {
                store.set_job_state(intent.download_id, intent.generation, JobState::Failed)?;
                return Err(EngineError::ChecksumMismatch);
            }
            // Atomic no-clobber publication: a destination that appears in the
            // gap is preserved and reported as a conflict, never overwritten.
            match publish_no_clobber(staging, dest) {
                Ok(PublishOutcome::Published) => {}
                Ok(PublishOutcome::Conflict) => {
                    store.set_job_state(
                        intent.download_id,
                        intent.generation,
                        JobState::DestinationConflict,
                    )?;
                    return Ok(());
                }
                Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                    // Different volumes: copy to a unique temp file on the
                    // destination volume, sync + verify, then publish.
                    let parent = dest.parent().unwrap_or(Path::new("."));
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let tmp = parent.join(format!(
                        ".afflux-tmp-{}-{}-{nanos}",
                        std::process::id(),
                        intent.download_id.0
                    ));
                    let copied = (|| -> std::io::Result<bool> {
                        std::fs::copy(staging, &tmp)?;
                        // Sync through a writable handle: `fsync` on a
                        // read-only fd fails on Android/FUSE external
                        // storage, which aborted every cross-device publish.
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&tmp)?
                            .sync_all()?;
                        verify_file(&tmp, intent.expected_len, intent.sha256_hex.as_deref())
                    })();
                    match copied {
                        Ok(true) => {}
                        Ok(false) => {
                            let _ = std::fs::remove_file(&tmp);
                            store.set_job_state(
                                intent.download_id,
                                intent.generation,
                                JobState::Failed,
                            )?;
                            return Err(EngineError::ChecksumMismatch);
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp);
                            return Err(e.into());
                        }
                    }
                    match publish_no_clobber(&tmp, dest) {
                        Ok(PublishOutcome::Published) => {
                            std::fs::remove_file(staging)?;
                        }
                        Ok(PublishOutcome::Conflict) => {
                            let _ = std::fs::remove_file(&tmp);
                            store.set_job_state(
                                intent.download_id,
                                intent.generation,
                                JobState::DestinationConflict,
                            )?;
                            return Ok(());
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp);
                            return Err(e.into());
                        }
                    }
                }
                Err(e) => return Err(e.into()),
            }
            store.set_job_state(intent.download_id, intent.generation, JobState::Complete)?;
        }
        ReconciliationDecision::MarkComplete => {
            store.set_job_state(intent.download_id, intent.generation, JobState::Complete)?;
        }
        ReconciliationDecision::EnterDestinationConflict => {
            store.set_job_state(
                intent.download_id,
                intent.generation,
                JobState::DestinationConflict,
            )?;
        }
        ReconciliationDecision::InvestigateOrFail | ReconciliationDecision::MarkMissingOrFailed => {
            store.set_job_state(intent.download_id, intent.generation, JobState::Failed)?;
        }
    }
    Ok(())
}

fn verify_file(path: &Path, expected_len: u64, sha256_hex: Option<&str>) -> std::io::Result<bool> {
    let meta = std::fs::metadata(path)?;
    if meta.len() != expected_len {
        return Ok(false);
    }
    if let Some(expected_hex) = sha256_hex {
        use std::io::Read;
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
        let digest = hasher.finalize();
        let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        return Ok(actual.eq_ignore_ascii_case(expected_hex));
    }
    Ok(true)
}
