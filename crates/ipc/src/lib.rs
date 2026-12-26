//! Shared IPC wire protocol, security boundary helpers, and local transport for Afflux.
//!
//! Wire format: 4-byte little-endian length-prefixed JSON matching Chrome/Edge/Firefox
//! Native Messaging framing.
//!
//! Deliberately has zero dependency on `afflux-core`.

pub mod codec;
pub mod protocol;
pub mod transport;

pub use codec::{
    CodecError, DEFAULT_MAX_FRAME_SIZE, NMH_MAX_RESPONSE_SIZE, read_frame, read_json, write_frame,
    write_json,
};
pub use protocol::{
    AddDownloadRequest, AddMediaDownloadRequest, ArchiveExtractResultInfo, ArchivePasswordStatus,
    BrowserDownloadView, BrowserErrorPayload, BrowserEvent, BrowserResponsePayload, CategoryInfo,
    ChecksumSpec, ClientKind, Command, DEFAULT_LIST_LIMIT, DaemonSettings, DaemonStatus,
    DownloadEvent, DownloadInfo, DownloadState, EnqueueMediaRequest, Envelope, ErrorCode,
    ErrorPayload, HandshakeRequest, HandshakeResponse, LinkAvailabilitySpec, LinkGrabberItemInfo,
    ListDownloadsRequest, MAX_LIST_LIMIT, MediaInfoView, MediaSidecarItem, MediaSidecarStatus,
    MediaSubtitleSpec, MediaTrackView, OverwriteMode, PROTOCOL_VERSION, PackageInfo,
    PackagizerRuleInfo, PlaylistEntryView, PlaylistInfoView, PostActionSpec, ProxyStatusInfo,
    QueueInfo, RecordLiveStreamRequest, RefreshDownloadUrlRequest, ResponsePayload,
    ScheduleEndActionSpec, ScheduleInfo, ScheduleStartActionSpec, SegmentInfo, SubtitleTrackView,
    UpdateCheckInfo, UpsertPackageRequest, UpsertQueueRequest, UpsertScheduleRequest,
    is_allowed_for_nmh, sanitize_browser_add_request,
};
pub use transport::{IpcListener, IpcStream, default_endpoint};
