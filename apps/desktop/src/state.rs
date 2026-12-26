use afflux_ipc::{
    ArchivePasswordStatus, DaemonSettings, DownloadInfo, LinkGrabberItemInfo, MediaSubtitleSpec,
    PackageInfo, PackagizerRuleInfo, QueueInfo, ScheduleInfo, UpsertScheduleRequest,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub(crate) const SPARKLINE_LEN: usize = 40;
pub(crate) const MAX_BATCH_URLS: usize = 500;

pub(crate) enum UiCmd {
    Reconnect,
    AddDownload {
        url: String,
        filename: Option<String>,
        headers: BTreeMap<String, String>,
    },
    AddBatch(Vec<String>),
    AddMediaDownload {
        source_url: String,
        video_url: String,
        audio_url: Option<String>,
        filename: Option<String>,
        audio_only: bool,
        headers: BTreeMap<String, String>,
        audio_headers: BTreeMap<String, String>,
        save_as_mkv: bool,
        subtitles: Vec<MediaSubtitleSpec>,
        thumbnail_url: Option<String>,
    },
    EnqueueMediaBatch(Vec<String>),
    ExtractPlaylist(String),
    RecordLiveStream {
        url: String,
        max_secs: u64,
        max_bytes: u64,
    },
    Pause(u64),
    Resume(u64),
    Cancel(u64),
    Remove {
        id: u64,
        delete_file: bool,
    },
    PauseAll,
    ResumeAll,
    RefreshLink {
        id: u64,
        url: String,
        cookies: Option<String>,
        referer: Option<String>,
        user_agent: Option<String>,
    },
    FetchSettings,
    SaveSettings(DaemonSettings),
    SaveProxySecret(Option<String>),
    FetchQueues,
    CreateQueue(String),
    PauseQueue(u64),
    ResumeQueue(u64),
    DeleteQueue(u64),
    InstallSidecars,
    RemoveSidecars,
    CheckForUpdates,
    ExtractMedia(String),
    GrabLinks(Vec<String>),
    RefreshGrabber,
    ProbeGrabber,
    SetGrabberSelected {
        ids: Vec<u64>,
        selected: bool,
    },
    StartGrabberSelected,
    RemoveGrabberOffline,
    ClearGrabber,
    RefreshPackages,
    ExtractArchive {
        download_id: u64,
        delete_after: bool,
        external_tool_path: Option<String>,
    },
    RefreshScheduler,
    UpsertSchedule(UpsertScheduleRequest),
    DeleteSchedule(u64),
    FetchArchiveSettings,
    SetArchivePasswords(Vec<String>),
    ClearArchivePasswords,
    UpsertPackagizerRule(PackagizerRuleInfo),
    DeletePackagizerRule(u64),
    ShutdownAndQuit,
}

#[derive(Clone)]
pub(crate) struct MediaTrackMeta {
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) kind: String,
    pub(crate) is_manifest: bool,
}

#[derive(Clone)]
pub(crate) struct MediaSubtitleChoice {
    pub(crate) language: String,
    pub(crate) label: String,
    pub(crate) url: String,
    pub(crate) ext: String,
    pub(crate) selected: bool,
}

#[derive(Clone)]
pub(crate) struct PlaylistChoice {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) duration: String,
    pub(crate) selected: bool,
}

#[derive(Clone)]
pub(crate) struct SharedViewState {
    pub(crate) downloads: BTreeMap<u64, DownloadInfo>,
    pub(crate) queues: Vec<QueueInfo>,
    pub(crate) media_track_meta: BTreeMap<String, MediaTrackMeta>,
    pub(crate) media_source_url: String,
    pub(crate) media_title: Option<String>,
    pub(crate) media_best_audio_url: Option<String>,
    pub(crate) media_thumbnail_url: Option<String>,
    pub(crate) media_subtitle_options: Vec<MediaSubtitleChoice>,
    pub(crate) playlist_items: Vec<PlaylistChoice>,
    pub(crate) speeds: VecDeque<u64>,
    pub(crate) selected_id: Option<u64>,
    pub(crate) active_filter: String,
    pub(crate) active_category: String,
    pub(crate) active_queue_id: Option<u64>,
    pub(crate) search_query: String,
    pub(crate) sort_column: String,
    pub(crate) sort_ascending: bool,
    pub(crate) max_per_host: u32,
    pub(crate) grabber_items: Vec<LinkGrabberItemInfo>,
    pub(crate) expanded_grabber_groups: BTreeSet<String>,
    pub(crate) packages: Vec<PackageInfo>,
    pub(crate) expanded_packages: BTreeSet<u64>,
    pub(crate) extracted_outputs: BTreeMap<u64, String>,
    pub(crate) schedules: Vec<ScheduleInfo>,
    pub(crate) packagizer_rules: Vec<PackagizerRuleInfo>,
    pub(crate) archive_password_status: Option<ArchivePasswordStatus>,
}

impl Default for SharedViewState {
    fn default() -> Self {
        Self {
            downloads: BTreeMap::new(),
            queues: Vec::new(),
            media_track_meta: BTreeMap::new(),
            media_source_url: String::new(),
            media_title: None,
            media_best_audio_url: None,
            media_thumbnail_url: None,
            media_subtitle_options: Vec::new(),
            playlist_items: Vec::new(),
            speeds: VecDeque::from(vec![0u64; SPARKLINE_LEN]),
            selected_id: None,
            active_filter: "all".into(),
            active_category: String::new(),
            active_queue_id: None,
            search_query: String::new(),
            sort_column: "id".into(),
            sort_ascending: false,
            max_per_host: 4,
            grabber_items: Vec::new(),
            expanded_grabber_groups: BTreeSet::new(),
            packages: Vec::new(),
            expanded_packages: BTreeSet::new(),
            extracted_outputs: BTreeMap::new(),
            schedules: Vec::new(),
            packagizer_rules: Vec::new(),
            archive_password_status: None,
        }
    }
}
