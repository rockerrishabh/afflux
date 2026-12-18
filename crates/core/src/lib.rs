pub mod finalize;
pub mod http;
pub mod options;
pub mod path_safety;
pub mod probe;
pub mod rate_limit;
pub(crate) mod segment;
pub mod storage;

pub use finalize::{HashKind, compute_hash_file, finalize_intent};
pub use http::{
    download_segmented, download_static_segmented, probe_representation, resume_segmented,
};
pub use options::{
    CursorCommit, CursorSink, DownloadOptions, DownloadOutcome, EngineError, ProgressCallback,
    SegmentedDownloadRequest, UNBOUNDED_END,
};
pub use path_safety::{
    PathSafetyError, resolve_authorized_destination, resolve_unique_destination, sanitize_filename,
};
pub use probe::{
    IpFamily, ProbeResult, build_http1_client, build_http1_client_with, build_http2_client,
    build_http2_client_with, parse_header_pairs_json, probe, probe_with,
};
pub use rate_limit::TokenBucket;
pub use storage::{
    FencedWriter, OsFileTarget, PowerCutSimTarget, PublishOutcome, SplitInfo, WriteTarget,
    WriterError, free_space_bytes, publish_no_clobber,
};
