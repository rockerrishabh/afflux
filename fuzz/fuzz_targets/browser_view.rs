#![no_main]

use afflux_ipc::{
    AddDownloadRequest, BrowserDownloadView, DownloadInfo, DownloadState,
    sanitize_browser_add_request,
};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeMap;

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };

    let req = AddDownloadRequest {
        url: s.to_string(),
        output_dir: Some(s.to_string()),
        filename: Some(s.to_string()),
        connections: Some(4),
        overwrite_mode: None,
        post_action: Some(s.to_string()),
        headers: BTreeMap::new(),
        cookies: Some(s.to_string()),
        referer: Some(s.to_string()),
        user_agent: Some(s.to_string()),
    };
    let clean = sanitize_browser_add_request(req);
    assert!(clean.output_dir.is_none());
    assert!(clean.overwrite_mode.is_none());
    assert!(clean.post_action.is_none());

    let info = DownloadInfo {
        id: 1,
        host: s.to_string(),
        filename: s.to_string(),
        state: DownloadState::Downloading,
        total_bytes: None,
        downloaded_bytes: 0,
        speed_bps: 0,
        supports_range: false,
        connections: 1,
        etag: Some(s.to_string()),
        last_modified: Some(s.to_string()),
        error_code: None,
        error: Some(s.to_string()),
        segments: vec![],
    };
    let view = BrowserDownloadView::from(&info);
    assert!(!view.filename.contains('/'));
    assert!(!view.filename.contains('\\'));
});
