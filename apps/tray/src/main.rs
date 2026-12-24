#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use afflux_ipc::{
    ClientKind, Command, DEFAULT_MAX_FRAME_SIZE, Envelope, HandshakeRequest, IpcStream,
    PROTOCOL_VERSION, default_endpoint, read_json, write_json,
};
use clap::Parser;
use std::path::PathBuf;
use std::process::Stdio;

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
            // Not implemented yet on any platform; --check-env must not claim
            // capabilities the tray does not actually have.
            clipboard_monitor_supported: false,
            drop_target_supported: false,
            tray_note: "Using native Windows tray-icon. Clipboard monitor and drop target are not implemented yet.",
        }
    }
    #[cfg(target_os = "linux")]
    {
        let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
        let is_wayland = session_type.eq_ignore_ascii_case("wayland");
        let is_gnome = desktop.to_ascii_lowercase().contains("gnome");
        let tray_note = if is_wayland && is_gnome {
            "GNOME Wayland: clipboard monitor and drop target are not implemented yet on any platform. Tray icon requires AppIndicator/StatusNotifier extension."
        } else if is_wayland {
            "Wayland: clipboard monitor and drop target are not implemented yet; use tray menu."
        } else {
            "Using pure-Rust ksni (StatusNotifierItem DBus). Clipboard monitor and drop target are not implemented yet."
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
async fn send_daemon_command(endpoint: &str, command: Command) {
    let Ok(mut stream) = IpcStream::connect(endpoint).await else {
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
    if write_json(&mut stream, &hs, DEFAULT_MAX_FRAME_SIZE)
        .await
        .is_err()
    {
        return;
    }
    let _ = read_json::<_, Envelope>(&mut stream, DEFAULT_MAX_FRAME_SIZE).await;
    let req = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 2,
        command,
    };
    let _ = write_json(&mut stream, &req, DEFAULT_MAX_FRAME_SIZE).await;
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use super::*;
    use ksni::TrayMethods;
    use ksni::menu::{MenuItem, StandardItem};

    struct AffluxTray {
        endpoint: String,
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
            let ep_pause = self.endpoint.clone();
            let ep_resume = self.endpoint.clone();
            vec![
                StandardItem {
                    label: "Open Afflux".into(),
                    activate: Box::new(|_| launch_desktop()),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Pause All".into(),
                    activate: Box::new(move |_| {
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
                    activate: Box::new(move |_| {
                        let ep = ep_resume.clone();
                        tokio::spawn(async move {
                            send_daemon_command(&ep, Command::ResumeAll).await;
                        });
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Quit".into(),
                    activate: Box::new(|_| std::process::exit(0)),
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
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, TrayIconBuilder};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    fn make_icon() -> Icon {
        // Simple 16x16 blue circle/arrow RGBA icon.
        let size = 16usize;
        let mut rgba = Vec::with_capacity(size * size * 4);
        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 - 7.5;
                let dy = y as f32 - 7.5;
                if dx * dx + dy * dy <= 49.0 {
                    rgba.extend_from_slice(&[38, 132, 255, 255]);
                } else {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        Icon::from_rgba(rgba, size as u32, size as u32).expect("valid icon")
    }

    #[allow(unsafe_code)]
    pub async fn run(endpoint: String) {
        let menu = Menu::new();
        let open_item = MenuItem::new("Open Afflux", true, None);
        let pause_item = MenuItem::new("Pause All", true, None);
        let resume_item = MenuItem::new("Resume All", true, None);
        let quit_item = MenuItem::new("Quit", true, None);
        let _ = menu.append(&open_item);
        let _ = menu.append(&pause_item);
        let _ = menu.append(&resume_item);
        let _ = menu.append(&quit_item);

        let _tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Afflux Download Manager")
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
                } else if ev.id == pause_item.id() {
                    send_daemon_command(&endpoint, Command::PauseAll).await;
                } else if ev.id == resume_item.id() {
                    send_daemon_command(&endpoint, Command::ResumeAll).await;
                } else if ev.id == quit_item.id() {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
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
    win_tray::run(endpoint).await;
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = endpoint;
        println!("{}", caps.tray_note);
    }
}
