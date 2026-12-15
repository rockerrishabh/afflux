use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AndroidWaitReason {
    WaitingForOsExecutionPermission,
    PausedByOs,
    InterruptedByProcessDeath,
    WaitingForUserInteraction,
    WaitingForStoragePermission,
    ForegroundBudgetExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Queued,
    Probing,
    Downloading,
    Verifying,
    Finalizing,
    Complete,
    Pausing,
    Paused,
    RetryScheduled,
    WaitingForNetwork,
    WaitingForCredentials,
    WaitingForAndroidOs(AndroidWaitReason),
    DestinationConflict,
    Failed,
}

impl JobState {
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete | Self::Failed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCapabilities {
    pub supports_pause_resume: bool,
    pub exact_byte_progress: bool,
    pub rate_limit_precision: RateLimitPrecision,
    pub crash_safe_checkpoints: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateLimitPrecision {
    EngineTokenBucket,
    ExternalApproximate,
}

impl BackendCapabilities {
    #[must_use]
    pub const fn native_http() -> Self {
        Self {
            supports_pause_resume: true,
            exact_byte_progress: true,
            rate_limit_precision: RateLimitPrecision::EngineTokenBucket,
            crash_safe_checkpoints: true,
        }
    }

    #[must_use]
    pub const fn external_media_helper() -> Self {
        Self {
            supports_pause_resume: true,
            exact_byte_progress: false,
            rate_limit_precision: RateLimitPrecision::ExternalApproximate,
            crash_safe_checkpoints: false,
        }
    }
}
