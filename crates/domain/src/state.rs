use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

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

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Probing => "Probing",
            Self::Downloading => "Downloading",
            Self::Verifying => "Verifying",
            Self::Finalizing => "Finalizing",
            Self::Complete => "Complete",
            Self::Pausing => "Pausing",
            Self::Paused => "Paused",
            Self::RetryScheduled => "RetryScheduled",
            Self::WaitingForNetwork => "WaitingForNetwork",
            Self::WaitingForCredentials => "WaitingForCredentials",
            Self::WaitingForAndroidOs(_) => "WaitingForAndroidOs",
            Self::DestinationConflict => "DestinationConflict",
            Self::Failed => "Failed",
        }
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JobState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Queued" => Ok(Self::Queued),
            "Probing" => Ok(Self::Probing),
            "Downloading" => Ok(Self::Downloading),
            "Verifying" => Ok(Self::Verifying),
            "Finalizing" => Ok(Self::Finalizing),
            "Complete" => Ok(Self::Complete),
            "Pausing" => Ok(Self::Pausing),
            "Paused" => Ok(Self::Paused),
            "RetryScheduled" => Ok(Self::RetryScheduled),
            "WaitingForNetwork" => Ok(Self::WaitingForNetwork),
            "WaitingForCredentials" => Ok(Self::WaitingForCredentials),
            "DestinationConflict" => Ok(Self::DestinationConflict),
            "Failed" => Ok(Self::Failed),
            other => Err(other.to_owned()),
        }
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
