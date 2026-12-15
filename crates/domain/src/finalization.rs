use crate::ids::{DownloadId, Generation};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollisionPolicy {
    Rename,
    OverwriteAuthorized,
    Skip,
    FailOnConflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizationIntent {
    pub download_id: DownloadId,
    pub generation: Generation,
    pub staging_path: String,
    pub destination_path: String,
    pub expected_len: u64,
    pub sha256_hex: Option<String>,
    pub collision_policy: CollisionPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationDecision {
    RetryFinalization,
    MarkComplete,
    EnterDestinationConflict,
    InvestigateOrFail,
    MarkMissingOrFailed,
}

/// Deterministic 5-case startup reconciliation table for jobs interrupted during `Finalizing` (P0-04).
#[must_use]
pub fn reconcile_finalizing(
    partial_exists: bool,
    destination_exists: bool,
    destination_verified_matches_expected: bool,
) -> ReconciliationDecision {
    match (
        partial_exists,
        destination_exists,
        destination_verified_matches_expected,
    ) {
        (true, false, _) => ReconciliationDecision::RetryFinalization,
        (false, true, true) => ReconciliationDecision::MarkComplete,
        (true, true, _) => ReconciliationDecision::EnterDestinationConflict,
        (false, true, false) => ReconciliationDecision::InvestigateOrFail,
        (false, false, _) => ReconciliationDecision::MarkMissingOrFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconciliation_covers_all_five_states() {
        assert_eq!(
            reconcile_finalizing(true, false, false),
            ReconciliationDecision::RetryFinalization
        );
        assert_eq!(
            reconcile_finalizing(false, true, true),
            ReconciliationDecision::MarkComplete
        );
        assert_eq!(
            reconcile_finalizing(true, true, true),
            ReconciliationDecision::EnterDestinationConflict
        );
        assert_eq!(
            reconcile_finalizing(false, true, false),
            ReconciliationDecision::InvestigateOrFail
        );
        assert_eq!(
            reconcile_finalizing(false, false, false),
            ReconciliationDecision::MarkMissingOrFailed
        );
    }
}
