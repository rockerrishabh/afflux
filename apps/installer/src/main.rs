#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bundle;
mod ops;

use bundle::{extract_bundle_if_present, pack_bundle};
use clap::Parser;
use ops::{InstallOptions, default_paths, install, is_installed, uninstall};
use slint::ComponentHandle;
use std::path::{Path, PathBuf};

#[allow(clippy::todo)]
mod ui {
    slint::include_modules!();
}

use ui::InstallerWindow;

#[derive(Debug, Parser)]
#[command(
    name = "afflux-installer",
    version,
    about = "Per-user installer and uninstaller for Afflux (zero UAC/sudo)"
)]
struct Args {
    /// Install or update Afflux headlessly (without launching the GUI).
    #[arg(long)]
    install: bool,

    /// Uninstall Afflux (keeps downloads and user history intact).
    #[arg(long)]
    uninstall: bool,

    /// Print installation status and exit.
    #[arg(long)]
    status: bool,

    /// Run headless (implies no GUI popup; prints actions/summary to stdout).
    #[arg(long)]
    silent: bool,

    /// Print planned actions without modifying files or registry entries.
    #[arg(long)]
    dry_run: bool,

    /// Directory containing compiled Afflux binaries (defaults to installer directory).
    #[arg(long)]
    source_dir: Option<PathBuf>,

    /// Pack binaries from this directory into a single self-extracting installer binary.
    #[arg(long)]
    pack_bundle: Option<PathBuf>,

    /// Output path used with --pack-bundle.
    #[arg(long)]
    output: Option<PathBuf>,

    /// Override the target per-user installation directory.
    #[arg(long)]
    install_dir: Option<PathBuf>,

    /// Skip registering browser Native Messaging host manifests.
    #[arg(long)]
    no_nmh: bool,

    /// Skip registering afflux-tray autostart at login.
    #[arg(long)]
    no_autostart: bool,

    /// Skip creating an application menu shortcut.
    #[arg(long)]
    no_shortcut: bool,
}

fn default_source_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// With the GUI subsystem, a release installer run from a terminal would print
/// `--status`/`--silent`/`--dry-run` nowhere unless attached to the parent console.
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

fn main() {
    attach_parent_console();
    let args = Args::parse();
    if let Some(bundle_dir) = &args.pack_bundle {
        let Some(out_path) = &args.output else {
            eprintln!("--pack-bundle requires --output <path>");
            std::process::exit(1);
        };
        let stub = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("locate current exe: {err}");
                std::process::exit(1);
            }
        };
        match pack_bundle(&stub, bundle_dir, out_path) {
            Ok(bytes) => {
                println!(
                    "Packed self-extracting installer {} ({bytes} bytes)",
                    out_path.display()
                );
                return;
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }

    let paths = match default_paths(args.install_dir) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };
    let _embedded_guard = if args.source_dir.is_none() && !args.status && !args.uninstall {
        match std::env::current_exe()
            .ok()
            .map(|p| extract_bundle_if_present(&p))
        {
            Some(Ok(g)) => g,
            Some(Err(err)) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
            None => None,
        }
    } else {
        None
    };
    let source_dir = args
        .source_dir
        .or_else(|| _embedded_guard.as_ref().map(|g| g.path().to_path_buf()))
        .unwrap_or_else(default_source_dir);

    if args.status {
        println!(
            "installed={} dir={}",
            is_installed(&paths),
            paths.install_dir.display()
        );
        return;
    }

    if args.uninstall {
        match uninstall(&paths, args.dry_run) {
            Ok(report) => {
                if args.silent || args.dry_run {
                    for a in &report.actions {
                        println!("  - {a}");
                    }
                }
                println!("{}", report.summary);
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if args.install || args.silent || args.dry_run {
        let opts = InstallOptions {
            source_dir,
            register_nmh: !args.no_nmh,
            register_autostart: !args.no_autostart,
            create_shortcut: !args.no_shortcut,
            dry_run: args.dry_run,
        };
        match install(&paths, &opts) {
            Ok(report) => {
                for a in &report.actions {
                    println!("  - {a}");
                }
                println!("{}", report.summary);
                return;
            }
            Err(err) => {
                eprintln!("{err}");
                drop(_embedded_guard);
                std::process::exit(1);
            }
        }
    }

    // Launch Slint GUI wizard.
    let window = InstallerWindow::new().expect("create InstallerWindow");
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_install_dir(paths.install_dir.to_string_lossy().as_ref().into());
    window.set_already_installed(is_installed(&paths));
    window.set_register_nmh(!args.no_nmh);
    window.set_register_autostart(!args.no_autostart);
    window.set_create_shortcut(!args.no_shortcut);

    {
        let w = window.as_weak();
        let p = paths.clone();
        let src = source_dir.clone();
        window.on_install_clicked(move || {
            let Some(win) = w.upgrade() else { return };
            win.set_uninstalling(false);
            win.set_busy(true);
            win.set_progress(0.25);
            win.set_is_error(false);
            win.set_status_text("Installing binaries and updating integrations…".into());
            let opts = InstallOptions {
                source_dir: src.clone(),
                register_nmh: win.get_register_nmh(),
                register_autostart: win.get_register_autostart(),
                create_shortcut: win.get_create_shortcut(),
                dry_run: false,
            };
            let p_bg = p.clone();
            let w_bg = w.clone();
            std::thread::spawn(move || {
                let result = install(&p_bg, &opts);
                let _ = w_bg.upgrade_in_event_loop(move |win| {
                    match result {
                        Ok(report) => {
                            win.set_progress(1.0);
                            win.set_already_installed(true);
                            win.set_finished(true);
                            win.set_is_error(false);
                            win.set_status_text(report.summary.into());
                        }
                        Err(err) => {
                            win.set_is_error(true);
                            win.set_status_text(err.into());
                        }
                    }
                    win.set_busy(false);
                });
            });
        });
    }

    {
        let w = window.as_weak();
        let p = paths.clone();
        window.on_uninstall_clicked(move || {
            let Some(win) = w.upgrade() else { return };
            win.set_uninstalling(true);
            win.set_busy(true);
            win.set_progress(0.35);
            win.set_is_error(false);
            win.set_status_text("Removing Afflux binaries and integrations…".into());
            let p_bg = p.clone();
            let w_bg = w.clone();
            std::thread::spawn(move || {
                let result = uninstall(&p_bg, false);
                let _ = w_bg.upgrade_in_event_loop(move |win| {
                    match result {
                        Ok(report) => {
                            win.set_already_installed(false);
                            win.set_finished(true);
                            win.set_is_error(false);
                            win.set_status_text(report.summary.into());
                        }
                        Err(err) => {
                            win.set_is_error(true);
                            win.set_status_text(err.into());
                        }
                    }
                    win.set_busy(false);
                });
            });
        });
    }

    {
        let w = window.as_weak();
        window.on_close_clicked(move || {
            if let Some(win) = w.upgrade() {
                let _ = win.hide();
            }
        });
    }

    let _ = window.run();
}
