#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use afflux_ipc::PROTOCOL_VERSION;
use slint::ComponentHandle;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[allow(clippy::todo)]
mod ui {
    slint::include_modules!();
}

mod callbacks;
mod ipc;
mod models;
mod prefs;
mod state;

use ipc::ipc_worker;
use prefs::{is_launch_on_login_enabled, load_prefs, normalize_theme_mode};
use state::{SharedViewState, UiCmd};
use ui::MainWindow;

fn main() {
    let prefs = load_prefs();
    let initial_theme = normalize_theme_mode(&prefs.theme_mode, prefs.dark_mode);
    let window = MainWindow::new().expect("create Slint MainWindow");
    window.set_theme_mode(initial_theme.clone().into());
    window.set_dark_mode(initial_theme != "light");
    window.set_compact_mode(prefs.compact_mode);
    window.set_show_details(prefs.show_details);
    window.set_keep_original_archive(prefs.keep_original_archive);
    window.set_external_archive_tool_path(prefs.external_archive_tool_path.clone().into());
    window.set_settings_launch_on_login(is_launch_on_login_enabled());
    window.set_settings_minimize_to_tray(prefs.minimize_to_tray);
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_protocol_version_label(format!("IPC v{PROTOCOL_VERSION}").into());

    let view_state = Arc::new(Mutex::new(SharedViewState::default()));
    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCmd>(64);

    let weak = window.as_weak();
    let state_for_worker = view_state.clone();
    std::thread::Builder::new()
        .name("afflux-desktop-ipc".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio current_thread runtime");
            rt.block_on(ipc_worker(weak, state_for_worker, cmd_rx));
        })
        .expect("spawn IPC worker thread");

    callbacks::wire_all(&window, &view_state, &cmd_tx);

    window.run().expect("run Slint event loop");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        build_schedule_request, compute_today_segments, expand_batch_urls, format_bytes,
        format_eta, format_speed, is_extracting_download, matches_filter, parse_speed_kbps,
    };
    use crate::prefs::UiPrefs;
    use afflux_ipc::{
        DownloadInfo, DownloadState, ScheduleEndActionSpec, ScheduleInfo, ScheduleStartActionSpec,
    };

    #[test]
    fn legacy_light_mode_pref_stays_light() {
        let prefs: UiPrefs = serde_json::from_str(r#"{"dark_mode":false}"#).unwrap();
        assert_eq!(
            normalize_theme_mode(&prefs.theme_mode, prefs.dark_mode),
            "light"
        );
        assert_eq!(UiPrefs::default().theme_mode, "dark");
    }

    #[test]
    fn batch_import_expands_ranges_and_enforces_cap() {
        let urls = expand_batch_urls(
            "https://example.com/part[01-03].zip ftp://ignored.example/x https://example.com/b.iso",
            10,
        );
        assert_eq!(
            urls,
            vec![
                "https://example.com/part01.zip",
                "https://example.com/part02.zip",
                "https://example.com/part03.zip",
                "https://example.com/b.iso",
            ]
        );
        let capped = expand_batch_urls("https://example.com/f[1-50].bin", 5);
        assert_eq!(capped.len(), 5);
    }

    #[test]
    fn eta_formats_cleanly() {
        let mut info = DownloadInfo {
            id: 1,
            host: "example.com".into(),
            filename: "a.bin".into(),
            state: DownloadState::Downloading,
            total_bytes: Some(125_000),
            downloaded_bytes: 0,
            speed_bps: 1_000,
            supports_range: true,
            connections: 4,
            etag: None,
            last_modified: None,
            error_code: None,
            error: None,
            segments: vec![],
            category: "General".into(),
            queue_id: 1,
            post_action: None,
            priority: 0,
            output_dir: "/tmp".into(),
            final_path: None,
            source_kind: "http".into(),
            speed_limit_bps: 0,
            has_auth_data: false,
            package_id: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        assert_eq!(format_eta(&info), "2m 05s");
        info.speed_bps = 10_000;
        assert_eq!(format_eta(&info), "12s");
        info.state = DownloadState::Paused;
        assert_eq!(format_eta(&info), "—");
    }

    #[test]
    fn formats_bytes_and_speed() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_speed(1024 * 1024), "1.0 MB/s");
    }

    #[test]
    fn parse_speed_limit_accepts_suffixes_and_rejects_garbage() {
        assert_eq!(parse_speed_kbps("500"), Some(500));
        assert_eq!(parse_speed_kbps("500k"), Some(500));
        assert_eq!(parse_speed_kbps("500KB"), Some(500));
        assert_eq!(parse_speed_kbps("2m"), Some(2048));
        assert_eq!(parse_speed_kbps("1gb"), Some(1024 * 1024));
        assert_eq!(parse_speed_kbps(" 42 "), Some(42));
        assert_eq!(parse_speed_kbps(""), Some(0));
        assert_eq!(parse_speed_kbps("abc"), None);
        assert_eq!(parse_speed_kbps("12x"), None);
        assert_eq!(parse_speed_kbps("-5"), None);
        assert_eq!(parse_speed_kbps("1.5m"), None);
        assert_eq!(parse_speed_kbps("18446744073709551615g"), None);
        assert_eq!(parse_speed_kbps("18446744073709551615"), None);
    }

    #[test]
    fn filter_matching_groups_related_states() {
        let base = DownloadInfo {
            id: 1,
            host: "example.com".into(),
            filename: "a.bin".into(),
            state: DownloadState::Probing,
            total_bytes: None,
            downloaded_bytes: 0,
            speed_bps: 0,
            supports_range: false,
            connections: 1,
            etag: None,
            last_modified: None,
            error_code: None,
            error: None,
            segments: vec![],
            category: "General".into(),
            queue_id: 1,
            post_action: None,
            priority: 0,
            output_dir: "/tmp".into(),
            final_path: None,
            source_kind: "http".into(),
            speed_limit_bps: 0,
            has_auth_data: false,
            package_id: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        assert!(matches_filter(&base, "downloading"));
        assert!(matches_filter(&base, "all"));
        assert!(!matches_filter(&base, "completed"));
    }

    #[test]
    fn schedule_request_resumes_even_when_speed_capped() {
        let req = build_schedule_request(Some(2), "Night".into(), 22 * 60, 6 * 60, 127, 500, true);
        assert_eq!(req.action_on_start, ScheduleStartActionSpec::Resume);
        assert_eq!(req.action_on_end, ScheduleEndActionSpec::Pause);
        assert_eq!(req.speed_limit_bps, 500 * 1024);
    }

    #[test]
    fn today_timeline_filters_by_weekday_and_midnight_wrap() {
        let schedules = vec![
            // Monday only (bit 0): 09:00 -> 12:00
            ScheduleInfo {
                id: 1,
                queue_id: Some(1),
                name: "MonDay".into(),
                enabled: true,
                start_minute: 9 * 60,
                end_minute: 12 * 60,
                days_mask: 0b000_0001,
                speed_limit_bps: 0,
                action_on_start: ScheduleStartActionSpec::Resume,
                action_on_end: ScheduleEndActionSpec::Pause,
            },
            // Sunday only (bit 6): 22:00 -> 06:00 (spills into Monday morning)
            ScheduleInfo {
                id: 2,
                queue_id: Some(2),
                name: "SunNight".into(),
                enabled: true,
                start_minute: 22 * 60,
                end_minute: 6 * 60,
                days_mask: 0b100_0000,
                speed_limit_bps: 0,
                action_on_start: ScheduleStartActionSpec::Resume,
                action_on_end: ScheduleEndActionSpec::Pause,
            },
            // Disabled schedule should never show
            ScheduleInfo {
                id: 3,
                queue_id: None,
                name: "Off".into(),
                enabled: false,
                start_minute: 0,
                end_minute: 12 * 60,
                days_mask: 127,
                speed_limit_bps: 0,
                action_on_start: ScheduleStartActionSpec::Resume,
                action_on_end: ScheduleEndActionSpec::None,
            },
        ];
        // On Monday (0): expect SunNight morning tail (0.0..0.25) + MonDay (0.375..0.5)
        let mon = compute_today_segments(&schedules, 0);
        assert_eq!(mon.len(), 2);
        assert!((mon[0].0 - 0.375).abs() < 1e-4 && (mon[0].1 - 0.5).abs() < 1e-4);
        assert!((mon[1].0 - 0.0).abs() < 1e-4 && (mon[1].1 - 0.25).abs() < 1e-4);
        // On Wednesday (2): neither window applies
        assert!(compute_today_segments(&schedules, 2).is_empty());
    }

    #[test]
    fn extracting_banner_matches_probing_media_jobs() {
        let mut info = DownloadInfo {
            id: 1,
            host: "youtube.com".into(),
            filename: "Extracting media…".into(),
            state: DownloadState::Probing,
            total_bytes: None,
            downloaded_bytes: 0,
            speed_bps: 0,
            supports_range: false,
            connections: 1,
            etag: None,
            last_modified: None,
            error_code: None,
            error: None,
            segments: vec![],
            category: "Videos".into(),
            queue_id: 1,
            post_action: None,
            priority: 0,
            output_dir: "/tmp".into(),
            final_path: None,
            source_kind: "http".into(),
            speed_limit_bps: 0,
            has_auth_data: false,
            package_id: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        assert!(is_extracting_download(&info));
        info.state = DownloadState::Downloading;
        assert!(!is_extracting_download(&info));
    }
}
