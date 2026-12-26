#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use afflux_ipc::{
    AddDownloadRequest, ClientKind, Command, DEFAULT_MAX_FRAME_SIZE, Envelope, HandshakeRequest,
    IpcStream, PROTOCOL_VERSION, default_endpoint, read_json, write_json,
};
use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use url::Url;

#[derive(Debug, Parser)]
#[command(
    name = "afflux-tray",
    version,
    about = "Lightweight tray helper for Afflux (tray-icon on Windows, ksni on Linux)"
)]
struct Args {
    /// Print detected display/tray capabilities and exit (for diagnostics and CI).
    #[arg(long)]
    check_env: bool,

    /// Start with opt-in clipboard URL monitoring enabled (Windows only).
    #[arg(long)]
    clipboard_monitor: bool,

    /// Override the IPC endpoint used to talk to affluxd.
    #[arg(long)]
    endpoint: Option<String>,
}

#[derive(Debug)]
struct TrayCapabilities {
    session_type: String,
    desktop: String,
    clipboard_monitor_supported: bool,
    drop_target_supported: bool,
    tray_note: &'static str,
}

fn detect_capabilities() -> TrayCapabilities {
    #[cfg(windows)]
    {
        TrayCapabilities {
            session_type: "win32".into(),
            desktop: "windows".into(),
            clipboard_monitor_supported: true,
            drop_target_supported: false,
            tray_note: "Using native Windows tray-icon with opt-in clipboard URL monitor. Floating drop target is planned for a later update to keep idle RSS minimal.",
        }
    }
    #[cfg(target_os = "linux")]
    {
        let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
        let is_wayland = session_type.eq_ignore_ascii_case("wayland");
        let is_gnome = desktop.to_ascii_lowercase().contains("gnome");
        let tray_note = if is_wayland && is_gnome {
            "GNOME Wayland: background clipboard monitoring and always-on-top drop targets are restricted; use 'Add URL from Clipboard' or open Afflux directly. Tray icon requires AppIndicator/StatusNotifier extension."
        } else if is_wayland {
            "Wayland: background clipboard monitoring is disabled; use tray menu 'Add URL from Clipboard' or open Afflux directly."
        } else {
            "Using pure-Rust ksni (StatusNotifierItem DBus). Use tray menu 'Add URL from Clipboard' (opt-in background watch is Windows-only for now)."
        };
        TrayCapabilities {
            session_type,
            desktop,
            clipboard_monitor_supported: false,
            drop_target_supported: false,
            tray_note,
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        TrayCapabilities {
            session_type: "other".into(),
            desktop: "unknown".into(),
            clipboard_monitor_supported: false,
            drop_target_supported: false,
            tray_note: "Tray icon backend not enabled on this platform.",
        }
    }
}

/// Validates a clipboard string as a single clean HTTP/HTTPS URL suitable for queueing.
/// Rejects prose, multi-line text, non-HTTP schemes, embedded credentials, and empty hosts.
fn extract_clipboard_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return None;
    }
    if trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    Some(parsed.into())
}

fn sibling_bin(name: &str) -> PathBuf {
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(&exe_name)))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from(exe_name))
}

#[allow(dead_code)]
fn launch_desktop() {
    let _ = std::process::Command::new(sibling_bin("afflux-desktop"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[allow(dead_code)]
fn spawn_daemon_detached(endpoint: &str) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(sibling_bin("affluxd"));
    cmd.arg("--endpoint")
        .arg(endpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    #[allow(unsafe_code)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches affluxd into a new session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let child = cmd.spawn()?;
    #[cfg(unix)]
    let _ = std::thread::Builder::new()
        .name("afflux-tray-reap".into())
        .spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
    #[cfg(not(unix))]
    drop(child);

    Ok(())
}

#[allow(dead_code)]
const MAX_CLIPBOARD_BYTES: usize = 8192;
#[allow(dead_code)]
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
#[allow(dead_code)]
const AUTOSTART_TIMEOUT: Duration = Duration::from_secs(5);

#[allow(dead_code)]
fn read_bounded_bytes<R: std::io::Read>(reader: R, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::with_capacity(max_bytes.min(1024));
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

#[allow(dead_code)]
async fn connect_with_autostart(endpoint: &str) -> Option<IpcStream> {
    if let Ok(stream) = IpcStream::connect(endpoint).await {
        return Some(stream);
    }
    if spawn_daemon_detached(endpoint).is_err() {
        return None;
    }
    let deadline = tokio::time::Instant::now() + AUTOSTART_TIMEOUT;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(stream) = IpcStream::connect(endpoint).await {
            return Some(stream);
        }
    }
}

#[allow(dead_code)]
async fn send_daemon_command(endpoint: &str, command: Command) {
    let Some(mut stream) = connect_with_autostart(endpoint).await else {
        return;
    };
    let hs = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 1,
        command: Command::Handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            client: ClientKind::Tray,
            client_version: env!("CARGO_PKG_VERSION").into(),
        }),
    };
    if !matches!(
        tokio::time::timeout(
            IPC_IO_TIMEOUT,
            write_json(&mut stream, &hs, DEFAULT_MAX_FRAME_SIZE),
        )
        .await,
        Ok(Ok(()))
    ) {
        return;
    }
    if !matches!(
        tokio::time::timeout(
            IPC_IO_TIMEOUT,
            read_json::<_, Envelope>(&mut stream, DEFAULT_MAX_FRAME_SIZE),
        )
        .await,
        Ok(Ok(Some(_)))
    ) {
        return;
    }
    let req = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 2,
        command,
    };
    let _ = tokio::time::timeout(
        IPC_IO_TIMEOUT,
        write_json(&mut stream, &req, DEFAULT_MAX_FRAME_SIZE),
    )
    .await;
}

async fn send_shutdown_command(endpoint: &str) {
    // Never auto-start affluxd just to shut it down, and bound the initial connect
    // so a busy named pipe cannot hang Tray exit.
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(IPC_IO_TIMEOUT, IpcStream::connect(endpoint)).await
    else {
        return;
    };
    let hs = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 1,
        command: Command::Handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            client: ClientKind::Tray,
            client_version: env!("CARGO_PKG_VERSION").into(),
        }),
    };
    if !matches!(
        tokio::time::timeout(
            IPC_IO_TIMEOUT,
            write_json(&mut stream, &hs, DEFAULT_MAX_FRAME_SIZE),
        )
        .await,
        Ok(Ok(()))
    ) {
        return;
    }
    if !matches!(
        tokio::time::timeout(
            IPC_IO_TIMEOUT,
            read_json::<_, Envelope>(&mut stream, DEFAULT_MAX_FRAME_SIZE),
        )
        .await,
        Ok(Ok(Some(_)))
    ) {
        return;
    }
    let req = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 2,
        command: Command::Shutdown,
    };
    let _ = tokio::time::timeout(
        IPC_IO_TIMEOUT,
        write_json(&mut stream, &req, DEFAULT_MAX_FRAME_SIZE),
    )
    .await;
}

#[allow(dead_code)]
fn add_url_command(url: String) -> Command {
    Command::AddDownload(AddDownloadRequest {
        url,
        output_dir: None,
        filename: None,
        connections: None,
        overwrite_mode: None,
        post_action: None,
        expected_checksum: None,
        speed_limit_bps: 0,
        category: None,
        queue_id: None,
        priority: 0,
        headers: BTreeMap::new(),
        cookies: None,
        referer: None,
        user_agent: None,
    })
}

#[cfg(windows)]
fn tray_tooltip(clipboard_watching: bool) -> &'static str {
    if clipboard_watching {
        "Afflux — Clipboard monitor active"
    } else {
        "Afflux Download Manager"
    }
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use super::*;
    use ksni::TrayMethods;
    use ksni::menu::{MenuItem, StandardItem};

    struct AffluxTray {
        endpoint: String,
    }

    fn find_clipboard_helper(name: &str) -> Option<PathBuf> {
        for dir in ["/usr/bin", "/usr/local/bin", "/bin"] {
            let candidate = PathBuf::from(dir).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    fn read_linux_clipboard_text() -> Option<String> {
        // Explicit system directories (never rely on PATH) for Wayland wl-paste / X11 xclip.
        let candidates: &[(&str, &[&str])] = &[
            ("wl-paste", &["--no-newline"]),
            ("xclip", &["-o", "-selection", "clipboard"]),
        ];
        for (name, args) in candidates {
            let Some(bin) = find_clipboard_helper(name) else {
                continue;
            };
            let Ok(mut child) = std::process::Command::new(bin)
                .args(*args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let stdout = child.stdout.take()?;
            let bytes = read_bounded_bytes(stdout, MAX_CLIPBOARD_BYTES);
            if bytes.is_none() {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            let status = child.wait().ok()?;
            if status.success() {
                return bytes.and_then(|b| String::from_utf8(b).ok());
            }
        }
        None
    }

    impl ksni::Tray for AffluxTray {
        fn id(&self) -> String {
            "io.afflux.tray".into()
        }

        fn title(&self) -> String {
            "Afflux".into()
        }

        fn icon_name(&self) -> String {
            "folder-download".into()
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let ep_clip = self.endpoint.clone();
            let ep_pause = self.endpoint.clone();
            let ep_resume = self.endpoint.clone();
            let ep_quit = self.endpoint.clone();
            vec![
                StandardItem {
                    label: "Open Desktop".into(),
                    activate: Box::new(|_, _| launch_desktop()),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Add URL from Clipboard".into(),
                    activate: Box::new(move |_, _| {
                        if let Some(raw) = read_linux_clipboard_text()
                            && let Some(url) = extract_clipboard_http_url(&raw)
                        {
                            let ep = ep_clip.clone();
                            tokio::spawn(async move {
                                send_daemon_command(&ep, add_url_command(url)).await;
                            });
                        }
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Pause All".into(),
                    activate: Box::new(move |_, _| {
                        let ep = ep_pause.clone();
                        tokio::spawn(async move {
                            send_daemon_command(&ep, Command::PauseAll).await;
                        });
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Resume All".into(),
                    activate: Box::new(move |_, _| {
                        let ep = ep_resume.clone();
                        tokio::spawn(async move {
                            send_daemon_command(&ep, Command::ResumeAll).await;
                        });
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Quit Afflux (stop daemon)".into(),
                    activate: Box::new(move |_, _| {
                        let ep = ep_quit.clone();
                        tokio::spawn(async move {
                            send_shutdown_command(&ep).await;
                            std::process::exit(0);
                        });
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Quit Tray".into(),
                    activate: Box::new(|_, _| std::process::exit(0)),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub async fn run(endpoint: String, caps: &TrayCapabilities) {
        let tray = AffluxTray { endpoint };
        if let Err(err) = tray.spawn().await {
            eprintln!("ksni tray unavailable ({err}). {}", caps.tray_note);
            return;
        }
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(windows)]
mod win_tray {
    use super::*;
    use std::time::Instant;
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, TrayIconBuilder};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    const CF_UNICODETEXT: u32 = 13;
    const MAX_UTF16_UNITS: usize = 8192;

    #[allow(unsafe_code)]
    fn clipboard_sequence_number() -> u32 {
        // SAFETY: Querying the global clipboard sequence counter does not lock the clipboard.
        unsafe { GetClipboardSequenceNumber() }
    }

    #[allow(unsafe_code)]
    fn read_win32_clipboard_text() -> Option<String> {
        // SAFETY: Opens the clipboard for read-only CF_UNICODETEXT inspection,
        // bounds-checks the NUL scan, and always unlocks/closes before returning.
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            let result = if !handle.is_null() {
                let ptr = GlobalLock(handle) as *const u16;
                if !ptr.is_null() {
                    let mut len = 0usize;
                    while len < MAX_UTF16_UNITS && *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let text = String::from_utf16(slice).ok();
                    let _ = GlobalUnlock(handle);
                    text
                } else {
                    None
                }
            } else {
                None
            };
            let _ = CloseClipboard();
            result
        }
    }

    fn make_icon() -> Icon {
        const RGBA: &[u8] = include_bytes!("../../../assets/icons/afflux-32.rgba");
        Icon::from_rgba(RGBA.to_vec(), 32, 32).expect("valid afflux-32.rgba icon")
    }

    #[allow(unsafe_code)]
    pub async fn run(endpoint: String, start_watching: bool) {
        let menu = Menu::new();
        let open_item = MenuItem::new("Open Desktop", true, None);
        let add_clip_item = MenuItem::new("Add URL from Clipboard", true, None);
        let watch_item = CheckMenuItem::new("Clipboard monitor", true, start_watching, None);
        let pause_item = MenuItem::new("Pause All", true, None);
        let resume_item = MenuItem::new("Resume All", true, None);
        let quit_all_item = MenuItem::new("Quit Afflux (stop daemon)", true, None);
        let quit_item = MenuItem::new("Quit Tray", true, None);
        let _ = menu.append(&open_item);
        let _ = menu.append(&add_clip_item);
        let _ = menu.append(&watch_item);
        let _ = menu.append(&pause_item);
        let _ = menu.append(&resume_item);
        let _ = menu.append(&quit_all_item);
        let _ = menu.append(&quit_item);

        let _tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(tray_tooltip(start_watching))
            .with_icon(make_icon())
            .build()
        {
            Ok(t) => t,
            Err(err) => {
                eprintln!("failed to create Windows tray icon: {err}");
                return;
            }
        };

        let rx = MenuEvent::receiver();
        // SAFETY: Win32 `MSG` is a plain-old-data struct valid when zero-initialized.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        let mut watching = start_watching;
        // Seed with current sequence number so toggling on never re-queues old text,
        // and idle polling never calls OpenClipboard until another app changes it.
        let mut last_seq: Option<u32> = watching.then(clipboard_sequence_number);
        let mut last_poll = Instant::now();

        loop {
            // SAFETY: Standard Win32 non-blocking message pump for the calling thread.
            unsafe {
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            while let Ok(ev) = rx.try_recv() {
                if ev.id == open_item.id() {
                    launch_desktop();
                } else if ev.id == add_clip_item.id() {
                    if let Some(raw) = read_win32_clipboard_text()
                        && let Some(url) = extract_clipboard_http_url(&raw)
                    {
                        last_seq = Some(clipboard_sequence_number());
                        let ep = endpoint.clone();
                        tokio::spawn(async move {
                            send_daemon_command(&ep, add_url_command(url)).await;
                        });
                    }
                } else if ev.id == watch_item.id() {
                    watching = watch_item.is_checked();
                    let _ = _tray.set_tooltip(Some(tray_tooltip(watching)));
                    last_seq = watching.then(clipboard_sequence_number);
                } else if ev.id == pause_item.id() {
                    let ep = endpoint.clone();
                    tokio::spawn(async move {
                        send_daemon_command(&ep, Command::PauseAll).await;
                    });
                } else if ev.id == resume_item.id() {
                    let ep = endpoint.clone();
                    tokio::spawn(async move {
                        send_daemon_command(&ep, Command::ResumeAll).await;
                    });
                } else if ev.id == quit_all_item.id() {
                    send_shutdown_command(&endpoint).await;
                    return;
                } else if ev.id == quit_item.id() {
                    return;
                }
            }

            if watching && last_poll.elapsed() >= Duration::from_millis(800) {
                last_poll = Instant::now();
                let seq = clipboard_sequence_number();
                if seq != 0 && last_seq != Some(seq) {
                    last_seq = Some(seq);
                    if let Some(url) =
                        read_win32_clipboard_text().and_then(|s| extract_clipboard_http_url(&s))
                    {
                        let ep = endpoint.clone();
                        tokio::spawn(async move {
                            send_daemon_command(&ep, add_url_command(url)).await;
                        });
                    }
                }
            }

            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// With the GUI subsystem, a release tray launched from a terminal has no
/// console of its own: `--check-env`/`--help`/errors would print nowhere.
/// Attach to the parent console when there is one (no-op when launched
/// without one, e.g. from Explorer or an autostart entry).
#[cfg(windows)]
#[allow(unsafe_code)]
fn attach_parent_console() {
    // SAFETY: AttachConsole only links this process to the parent console;
    // failure (no parent console) is harmless and ignored.
    unsafe {
        let _ = windows_sys::Win32::System::Console::AttachConsole(
            windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    attach_parent_console();
    let args = Args::parse();
    let caps = detect_capabilities();
    if args.check_env {
        println!(
            "session={} desktop={} clipboard_monitor={} drop_target={}\n{}",
            caps.session_type,
            caps.desktop,
            caps.clipboard_monitor_supported,
            caps.drop_target_supported,
            caps.tray_note
        );
        return;
    }

    let endpoint = args.endpoint.unwrap_or_else(default_endpoint);
    #[cfg(target_os = "linux")]
    linux_tray::run(endpoint, &caps).await;
    #[cfg(windows)]
    win_tray::run(endpoint, args.clipboard_monitor).await;
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (endpoint, args.clipboard_monitor);
        println!("{}", caps.tray_note);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_url_filter_accepts_only_clean_http_urls() {
        assert_eq!(
            extract_clipboard_http_url("  https://example.com/file.zip  ").as_deref(),
            Some("https://example.com/file.zip")
        );
        assert_eq!(
            extract_clipboard_http_url("http://127.0.0.1:8080/a.bin").as_deref(),
            Some("http://127.0.0.1:8080/a.bin")
        );
        assert_eq!(extract_clipboard_http_url("not a url"), None);
        assert_eq!(extract_clipboard_http_url("file:///etc/passwd"), None);
        assert_eq!(extract_clipboard_http_url("javascript:alert(1)"), None);
        assert_eq!(
            extract_clipboard_http_url("https://user:pass@example.com/a"),
            None
        );
        assert_eq!(
            extract_clipboard_http_url("https://example.com/a\nhttps://example.com/b"),
            None
        );
    }

    #[test]
    fn bounded_reader_enforces_byte_limit() {
        let ok = read_bounded_bytes(&b"https://example.com/a"[..], 64);
        assert_eq!(ok.as_deref(), Some(&b"https://example.com/a"[..]));
        let exact = read_bounded_bytes(&[b'a'; 16][..], 16);
        assert_eq!(exact.as_ref().map(Vec::len), Some(16));
        assert_eq!(read_bounded_bytes(&[b'a'; 17][..], 16), None);
    }
}
