//! Afflux desktop host: embeds `afflux-service` in-process (ADR-0001) and
//! bridges its coalesced event stream to the Svelte window over Tauri events.
//!
//! The desktop app is the single owner of the data directory while running
//! (exclusive `DataDirLock`, same as `affluxd`). If the lock is held — e.g.
//! a daemon is already running — startup reports the conflict and retries
//! until the owner exits, then starts automatically; attaching to a running
//! daemon over IPC is a later milestone. While the embedded service runs it
//! also serves the daemon IPC endpoint, so the CLI and the bundled native
//! host (registered on first run) can hand captures to whichever process
//! owns the data dir.

use afflux_ipc::{DataDirLock, IpcJobView, LockError, data_dir, download_dir};
use afflux_service::{AddSpec, ServiceEvent, ServiceHandle};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, State};

struct AppState {
    // Arc so the startup task can own a clone outside the setup closure.
    service: Arc<Mutex<Option<ServiceHandle>>>,
    // Last startup failure, kept so commands report the real cause (e.g. the
    // data dir is owned by a running `affluxd`) instead of a generic message,
    // even when the `service-error` event raced ahead of the UI listener.
    startup_error: Arc<Mutex<Option<String>>>,
}

impl AppState {
    fn handle(&self) -> Result<ServiceHandle, String> {
        let service = self
            .service
            .lock()
            .map_err(|_| "desktop state poisoned".to_owned())?
            .clone();
        if let Some(service) = service {
            return Ok(service);
        }
        if let Ok(guard) = self.startup_error.lock()
            && let Some(error) = guard.as_ref()
        {
            return Err(error.clone());
        }
        Err("service not ready (another Afflux process may own the data dir)".to_owned())
    }
}

/// Wire DTO for `ServiceHandle::subscribe()` events. `JobProgress` is lossy
/// by design; `Resync` tells the UI to re-list after a broadcast lag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EventDto {
    JobUpdated {
        view: IpcJobView,
    },
    JobProgress {
        id: u64,
        bytes_committed: u64,
        total_len: Option<u64>,
    },
    JobRemoved {
        id: u64,
    },
    Resync,
}

impl From<&ServiceEvent> for EventDto {
    fn from(event: &ServiceEvent) -> Self {
        match event {
            ServiceEvent::JobUpdated { view } => Self::JobUpdated { view: view.clone() },
            ServiceEvent::JobProgress {
                id,
                bytes_committed,
                total_len,
            } => Self::JobProgress {
                id: *id,
                bytes_committed: *bytes_committed,
                total_len: *total_len,
            },
            ServiceEvent::JobRemoved { id } => Self::JobRemoved { id: *id },
        }
    }
}

#[tauri::command]
async fn list_downloads(state: State<'_, AppState>) -> Result<Vec<IpcJobView>, String> {
    state.handle()?.list().await
}

/// Queues a download and returns immediately; the waiter in `service.add`
/// resolves only at completion, so the actual call runs detached and the UI
/// learns about the job through the event stream (+ a timed re-list).
fn parse_header_pair(header: Option<&Vec<String>>) -> Result<Vec<(String, String)>, String> {
    match header {
        None => Ok(Vec::new()),
        Some(pair) if pair.len() == 2 => Ok(vec![(pair[0].clone(), pair[1].clone())]),
        Some(_) => Err("header must be a [name, value] pair".to_owned()),
    }
}

#[tauri::command]
async fn add_download(
    state: State<'_, AppState>,
    url: String,
    name: Option<String>,
    segments: Option<u32>,
    // Optional single `[name, value]` request header pair. Sealed at
    // rest by the service; never sent back to the UI.
    header: Option<Vec<String>>,
) -> Result<(), String> {
    let handle = state.handle()?;
    let request_headers = parse_header_pair(header.as_ref())?;
    let spec = AddSpec {
        url,
        dir: None,
        name,
        segments: segments.unwrap_or(afflux_service::DEFAULT_SEGMENTS),
        rate_limit_bps: None,
        expected_hash: None,
        request_headers,
    };
    tauri::async_runtime::spawn(async move {
        if let Err(e) = handle.add(spec).await {
            eprintln!("afflux-desktop: add failed: {e}");
        }
    });
    Ok(())
}

#[tauri::command]
async fn pause_download(state: State<'_, AppState>, id: u64) -> Result<IpcJobView, String> {
    state.handle()?.pause(id).await
}

/// Fire-and-forget like `add_download`: the service resume call resolves at
/// completion; state changes reach the UI via events.
#[tauri::command]
async fn resume_download(state: State<'_, AppState>, id: u64) -> Result<(), String> {
    let handle = state.handle()?;
    tauri::async_runtime::spawn(async move {
        if let Err(e) = handle.resume(id, None, None, None).await {
            eprintln!("afflux-desktop: resume {id} failed: {e}");
        }
    });
    Ok(())
}

#[tauri::command]
async fn remove_download(state: State<'_, AppState>, id: u64) -> Result<IpcJobView, String> {
    state.handle()?.remove(id).await
}

/// Startup failure split by whether retrying can help: `Locked` means a
/// running `affluxd` (or another desktop instance that slipped past the
/// single-instance plugin) owns the data dir and may exit at any moment,
/// while `Fatal` errors (unwritable dir, corrupt store) will not heal.
enum StartError {
    Locked(String),
    Fatal(String),
}

async fn start_service() -> Result<ServiceHandle, StartError> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| StartError::Fatal(format!("cannot create data dir {}: {e}", dir.display())))?;
    let lock = DataDirLock::try_acquire(&dir).map_err(|e| match e {
        LockError::AlreadyOwned(_) => StartError::Locked(e.to_string()),
        other => StartError::Fatal(other.to_string()),
    })?;
    // Same env-driven policy as the daemon (proxy/headers/limits opt-in
    // via AFFLUX_PROXY_URL / AFFLUX_REQUEST_HEADERS in the launch env).
    ServiceHandle::start_with_policy(
        dir,
        download_dir(),
        lock,
        afflux_service::RetryPolicy::from_env(),
    )
    .await
    .map_err(|e| StartError::Fatal(e.to_string()))
}

/// File names the bundled `afflux-native-host` sidecar may arrive under:
/// plain (installed next to the app) and Tauri `externalBin`-suffixed forms.
const NATIVE_HOST_NAMES: [&str; 6] = [
    "afflux-native-host.exe",
    "afflux-native-host",
    "afflux-native-host-x86_64-pc-windows-msvc.exe",
    "afflux-native-host-x86_64-unknown-linux-gnu",
    "afflux-native-host-aarch64-apple-darwin",
    "afflux-native-host-x86_64-apple-darwin",
];

/// First non-empty native-host binary found under any of `dirs`. Empty files
/// are the committed build placeholders (see `src-tauri/binaries/`), never a
/// usable host.
fn find_native_host(dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        for name in NATIVE_HOST_NAMES {
            let candidate = dir.join(name);
            if candidate.is_file()
                && std::fs::metadata(&candidate).map(|m| m.len()).unwrap_or(0) > 0
            {
                return Some(candidate);
            }
        }
    }
    None
}

/// Registers the bundled native host with Firefox/Chromium-family browsers
/// so the extension can hand captures to this app's embedded service (via
/// the IPC endpoint it serves). Best-effort: headless/dev builds without a
/// real sidecar simply skip registration.
fn register_bundled_native_host(resource_dir: Option<&Path>) {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.to_path_buf());
    }
    if let Some(dir) = resource_dir {
        dirs.push(dir.to_path_buf());
    }
    let Some(host) = find_native_host(&dirs) else {
        return;
    };
    match afflux_native_host::install::install_native_host(
        &host,
        &data_dir(),
        afflux_native_host::install::BrowserTarget::All,
        None,
        None,
    ) {
        Ok(report) => eprintln!(
            "afflux-desktop: registered native host ({} manifest(s))",
            report.written_manifests.len()
        ),
        Err(e) => eprintln!("afflux-desktop: native host registration failed: {e}"),
    }
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

pub fn run() {
    tauri::Builder::default()
        // Must be the first plugin: a second launch focuses the existing
        // window instead of fighting over the data-dir lock.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        // Closing the window hides it to the tray (the in-process service —
        // and every download — keeps running). Quit lives in the tray menu.
        // NOTE: the window is hidden, not destroyed yet; destroying and
        // recreating the WebView on tray-close is the ADR-0001 end state
        // for the ≤150 MiB minimized working-set target.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .manage(AppState {
            service: Arc::new(Mutex::new(None)),
            startup_error: Arc::new(Mutex::new(None)),
        })
        .setup(|app| {
            let slot = app.state::<AppState>().service.clone();
            let app_handle = app.handle().clone();
            {
                let show_item = MenuItem::with_id(app, "show", "Show Afflux", true, None::<&str>)?;
                let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
                let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
                let tray_slot = slot.clone();
                let tray_handle = app_handle.clone();
                let tray_builder =
                    TrayIconBuilder::new().icon(tauri::include_image!("icons/tray.png"));
                let _tray = tray_builder
                    .menu(&menu)
                    // Left-click toggles the window (below); the menu opens
                    // on right-click.
                    .show_menu_on_left_click(false)
                    .on_menu_event(move |app, event| match event.id.as_ref() {
                        "show" => show_main_window(app),
                        "quit" => {
                            let app = app.clone();
                            let slot = tray_slot.clone();
                            tauri::async_runtime::spawn(async move {
                                // Clone the handle out of the lock so no
                                // MutexGuard is held across the await.
                                let service =
                                    slot.lock().ok().and_then(|guard| guard.as_ref().cloned());
                                if let Some(service) = service {
                                    service.shutdown().await;
                                }
                                app.exit(0);
                            });
                        }
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            let app = tray.app_handle();
                            match app.get_webview_window("main") {
                                Some(window) if window.is_visible().unwrap_or(false) => {
                                    let _ = window.hide();
                                }
                                _ => show_main_window(app),
                            }
                        }
                    })
                    .build(app)?;
                let _ = tray_handle;
            }
            let error_slot = app.state::<AppState>().startup_error.clone();
            let resource_dir = app_handle.path().resource_dir().ok();
            tauri::async_runtime::spawn(async move {
                // Retry while another Afflux process owns the data dir so the
                // app recovers on its own once that process exits, instead of
                // staying broken until the user quits and relaunches it.
                loop {
                    match start_service().await {
                        Ok(service) => {
                            if let Ok(mut guard) = error_slot.lock() {
                                *guard = None;
                            }
                            let mut rx = service.subscribe();
                            let mut shutdown_watch = service.shutdown_watch();
                            if let Ok(mut guard) = slot.lock() {
                                *guard = Some(service.clone());
                            }
                            // Serve the same IPC endpoint `affluxd` would, so
                            // the CLI and native host reach this embedded
                            // service while the desktop owns the data dir.
                            let endpoint = afflux_ipc::paths::daemon_endpoint(&data_dir());
                            let ipc_service = service.clone();
                            tauri::async_runtime::spawn(async move {
                                if let Err(e) = afflux_ipc::serve_ipc_endpoint(
                                    &endpoint,
                                    afflux_service::ipc_handler(ipc_service),
                                )
                                .await
                                {
                                    eprintln!("afflux-desktop: IPC endpoint failed: {e}");
                                }
                            });
                            register_bundled_native_host(resource_dir.as_deref());
                            // Re-list so the UI clears any stale startup error.
                            let _ = app_handle.emit("service-event", EventDto::Resync);
                            // Bridge the service event stream into the window.
                            // A lagged receiver resyncs from `list_downloads`.
                            loop {
                                tokio::select! {
                                    event = rx.recv() => match event {
                                        Ok(event) => {
                                            let _ = app_handle
                                                .emit("service-event", EventDto::from(&event));
                                        }
                                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                            let _ = app_handle.emit("service-event", EventDto::Resync);
                                        }
                                        Err(_) => break,
                                    },
                                    changed = shutdown_watch.changed() => {
                                        let _ = changed;
                                        break;
                                    }
                                }
                            }
                            // Service was shut down (e.g. `afflux stop` over
                            // IPC): exit instead of idling as a zombie UI.
                            app_handle.exit(0);
                            break;
                        }
                        Err(StartError::Locked(message)) => {
                            eprintln!("afflux-desktop: service start blocked, retrying: {message}");
                            if let Ok(mut guard) = error_slot.lock() {
                                *guard = Some(message.clone());
                            }
                            let _ = app_handle
                                .emit("service-error", serde_json::json!({ "message": message }));
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                        Err(StartError::Fatal(message)) => {
                            eprintln!("afflux-desktop: service failed to start: {message}");
                            if let Ok(mut guard) = error_slot.lock() {
                                *guard = Some(message.clone());
                            }
                            let _ = app_handle
                                .emit("service-error", serde_json::json!({ "message": message }));
                            break;
                        }
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_downloads,
            add_download,
            pause_download,
            resume_download,
            remove_download
        ])
        .run(tauri::generate_context!())
        .expect("error while running Afflux desktop");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_header_pair_validates_shape() {
        assert_eq!(parse_header_pair(None).unwrap(), Vec::new());
        let ok = vec!["Authorization".to_owned(), "Bearer tok".to_owned()];
        assert_eq!(
            parse_header_pair(Some(&ok)).unwrap(),
            vec![("Authorization".to_owned(), "Bearer tok".to_owned())]
        );
        assert!(parse_header_pair(Some(&vec!["only-one".to_owned()])).is_err());
    }

    #[test]
    fn event_dto_serializes_tagged_service_events() {
        let ev = ServiceEvent::JobProgress {
            id: 42,
            bytes_committed: 512,
            total_len: Some(1024),
        };
        let dto = EventDto::from(&ev);
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["type"], "job_progress");
        assert_eq!(json["id"], 42);
        assert_eq!(json["bytes_committed"], 512);
        assert_eq!(json["total_len"], 1024);

        let resync = serde_json::to_value(EventDto::Resync).unwrap();
        assert_eq!(resync["type"], "resync");
    }

    #[test]
    fn app_state_reports_error_before_service_ready() {
        let state = AppState {
            service: Arc::new(Mutex::new(None)),
            startup_error: Arc::new(Mutex::new(None)),
        };
        assert!(state.handle().is_err());
    }

    #[test]
    fn app_state_surfaces_startup_error() {
        let state = AppState {
            service: Arc::new(Mutex::new(None)),
            startup_error: Arc::new(Mutex::new(Some(
                "data directory C:\\afflux is already owned by another active Afflux process"
                    .to_owned(),
            ))),
        };
        assert_eq!(
            state.handle().map(|_| ()).unwrap_err(),
            "data directory C:\\afflux is already owned by another active Afflux process"
        );
    }

    #[test]
    fn find_native_host_skips_empty_placeholders() {
        let base = std::env::temp_dir().join(format!(
            "afflux-desktop-native-host-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a")).unwrap();
        std::fs::create_dir_all(base.join("b")).unwrap();
        std::fs::write(base.join("a/afflux-native-host.exe"), b"").unwrap();
        std::fs::write(base.join("b/afflux-native-host"), b"real").unwrap();
        assert_eq!(
            find_native_host(&[base.join("a"), base.join("b")]),
            Some(base.join("b/afflux-native-host"))
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
