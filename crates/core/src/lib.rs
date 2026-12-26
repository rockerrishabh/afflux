//! Core download engine, SQLite persistence, and protocol traits for Afflux.

pub mod archive;
pub mod auth;
pub mod checksum;
pub mod db;
pub mod disk;
pub mod engine;
pub mod error;
pub mod http_parse;
pub mod limiter;
pub mod linkgrabber;
#[cfg(feature = "media")]
pub mod media;
pub mod packagizer;
pub mod post_action;
pub mod redact;
pub mod scheduler;
pub mod segments;

pub const ENGINE_NAME: &str = "afflux-core";

pub use archive::{
    ArchiveFormat, ExtractArchiveOptions, ExtractResult, MAX_ARCHIVE_ENTRIES,
    MAX_COMPRESSION_RATIO, MAX_EXTRACTED_BYTES, detect_archive_format, extract_archive_safe,
    validate_external_extractor_path,
};
pub use auth::{
    AdaptiveAuthState, AdaptiveSubtitleSpec, AuthBlob, AuthStore, KeyError, KeyProvider,
    MemoryKeyProvider, OsKeyringProvider, UnavailableKeyProvider, delete_os_archive_passwords,
    delete_os_proxy_secret, load_os_archive_passwords, load_os_proxy_secret,
    save_os_archive_passwords, save_os_proxy_secret,
};
pub use checksum::{ExpectedChecksum, file_md5_hex, file_sha256_hex, verify_file_checksum};
pub use db::{
    CURRENT_SCHEMA_VERSION, CategoryRecord, Database, DbDurability, DownloadRecord, DownloadState,
    DuplicateMatch, LinkGrabberItemRecord, PackageRecord, QueueRecord, ScheduleRecord,
};
pub use disk::{available_disk_bytes, ensure_disk_space};
pub use engine::{
    AdaptivePauseOutcome, AdaptiveResumeStart, AddDownloadOptions, ControlSignal, DownloadEngine,
    EngineConfig, EngineEvent, RefreshLinkRequest,
};
pub use error::{CoreError, ErrorCode};
pub use http_parse::{
    ConflictMode, ContentRange, ParsedEtag, category_for_filename, parse_content_disposition,
    parse_content_range, parse_etag, parse_retry_after, resolve_safe_output_path,
    sanitize_filename, select_if_range,
};
pub use limiter::SpeedLimiter;
pub use linkgrabber::{
    LinkAvailability, LinkProbeOutcome, ProbeTarget, build_probe_client, probe_links_batch,
    probe_single_link, safe_grabber_url,
};
pub use packagizer::{
    PackagizerCandidate, PackagizerOutcome, PackagizerRuleRecord, apply_rules, glob_matches,
    infer_package_name,
};
pub use post_action::{
    OsPowerExecutor, POWER_ACTION_COUNTDOWN_SECS, PostAction, PowerExecutor,
    execute_non_power_action,
};
pub use redact::{
    is_auth_marker_segment, is_probable_token_segment, is_sensitive_header, redact_header_value,
    redact_url_for_log, redact_urls_in_text, sanitize_url_for_storage, secret_absence_probe,
};
pub use scheduler::{
    DEFAULT_MAX_PER_HOST, ScheduleEndAction, ScheduleStartAction, SlotPermit, SlotScheduler,
    current_local_weekday_minute, is_schedule_active,
};
pub use segments::{
    DEFAULT_MIN_SEGMENT_SIZE, IN_SESSION_OVERLAP_BYTES, REFRESH_OVERLAP_BYTES, SegmentRecord,
    all_segments_complete, overlap_range, plan_initial_segments, steal_work, total_downloaded,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_name_is_set() {
        assert_eq!(ENGINE_NAME, "afflux-core");
    }
}
