#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bundle;
mod ops;
mod updater;

use bundle::{extract_bundle_if_present, pack_bundle};
use clap::Parser;
use ops::{
    InstallOptions, bin_filename, default_downloads_dir, default_paths, detect_browsers,
    detect_sidecars, disk_space_info, install, is_installed, open_target, pick_folder_dialog,
    read_manifest, uninstall_with_options, verify_installation,
};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;

#[allow(clippy::todo)]
mod ui {
    slint::include_modules!();
}

use ui::{BrowserStatusRow, InstallerWindow, SidecarCheckRow};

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

    /// Launch the interactive Uninstall confirmation screen (Screen 11).
    #[arg(long)]
    uninstall_gui: bool,

    /// Also remove app config, SQLite history, logs, and managed sidecars (never Downloads).
    #[arg(long)]
    purge_data: bool,

    /// Verify installed files and NMH manifests, then exit.
    #[arg(long)]
    verify: bool,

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

    /// Verify a signed update manifest (requires --update-sig and --update-key).
    #[arg(long)]
    verify_update: Option<PathBuf>,

    /// Detached 64-byte Ed25519 signature file for --verify-update.
    #[arg(long)]
    update_sig: Option<PathBuf>,

    /// 32-byte raw Ed25519 public key file for --verify-update.
    #[arg(long)]
    update_key: Option<PathBuf>,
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

fn apply_disk_space(win: &InstallerWindow, info: Option<(String, f32, f32, f32)>) {
    if let Some((label, free_gib, total_gib, used_ratio)) = info {
        win.set_disk_label(label.into());
        win.set_disk_summary(format!("{free_gib:.1} GB free of {total_gib:.0} GB").into());
        win.set_disk_used_ratio(used_ratio);
    } else {
        win.set_disk_summary("Space check unavailable".into());
    }
}

fn populate_checks(win: &InstallerWindow) {
    let detected_list = detect_browsers();
    let mut detected_count = 0i32;
    for b in &detected_list {
        if b.detected {
            detected_count += 1;
        }
        let low = b.name.to_ascii_lowercase();
        if low.contains("chrome") {
            win.set_chrome_status(b.status_label.clone().into());
            win.set_chrome_detected(b.detected);
        } else if low.contains("edge") {
            win.set_edge_status(b.status_label.clone().into());
            win.set_edge_detected(b.detected);
        } else if low.contains("brave") {
            win.set_brave_status(b.status_label.clone().into());
            win.set_brave_detected(b.detected);
        } else if low.contains("firefox") {
            win.set_firefox_status(b.status_label.clone().into());
            win.set_firefox_detected(b.detected);
        }
    }
    win.set_browsers_detected_count(detected_count);
    let browsers: Vec<BrowserStatusRow> = detected_list
        .into_iter()
        .map(|b| BrowserStatusRow {
            name: b.name.into(),
            status: b.status_label.into(),
            detected: b.detected,
        })
        .collect();
    win.set_browsers(ModelRc::from(Rc::new(VecModel::from(browsers))));

    let sidecars: Vec<SidecarCheckRow> = detect_sidecars()
        .into_iter()
        .map(|s| SidecarCheckRow {
            name: s.name.into(),
            detail: s.detail.into(),
            badge: s.badge.into(),
            verified: s.managed_verified,
            external: s.system_external,
        })
        .collect();
    win.set_sidecars(ModelRc::from(Rc::new(VecModel::from(sidecars))));
}

fn resolve_wizard_paths(
    win: &InstallerWindow,
    fallback: &ops::InstallPaths,
) -> Result<ops::InstallPaths, String> {
    let raw = win.get_install_dir();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Install location cannot be empty.".into());
    }
    let dir = PathBuf::from(trimmed);
    if !dir.is_absolute() {
        return Err("Install location must be an absolute path.".into());
    }
    let mut p = fallback.clone();
    p.install_dir = dir;
    Ok(p)
}

fn populate_verify(win: &InstallerWindow, paths: &ops::InstallPaths) {
    let rep = verify_installation(paths);
    win.set_verify_missing_count(rep.missing.len() as i32);
    win.set_verify_summary(rep.summary.into());
}

fn main() {
    attach_parent_console();
    let args = Args::parse();
    if let Some(manifest_path) = &args.verify_update {
        let (Some(sig_path), Some(key_path)) = (&args.update_sig, &args.update_key) else {
            eprintln!("--verify-update requires --update-sig <path> and --update-key <path>");
            std::process::exit(1);
        };
        let manifest_bytes = std::fs::read(manifest_path).unwrap_or_else(|e| {
            eprintln!("read {}: {e}", manifest_path.display());
            std::process::exit(1);
        });
        let sig_bytes = std::fs::read(sig_path).unwrap_or_else(|e| {
            eprintln!("read {}: {e}", sig_path.display());
            std::process::exit(1);
        });
        let key_bytes = std::fs::read(key_path).unwrap_or_else(|e| {
            eprintln!("read {}: {e}", key_path.display());
            std::process::exit(1);
        });
        match updater::verify_update_manifest(&manifest_bytes, &sig_bytes, &key_bytes) {
            Ok(m) => {
                println!(
                    "Ed25519 verified update manifest v{} ({}, {} file(s))",
                    m.version,
                    m.channel,
                    m.files.len()
                );
                return;
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }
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

    if args.verify {
        let rep = verify_installation(&paths);
        println!("{}", rep.summary);
        for m in &rep.missing {
            println!("  missing: {m}");
        }
        if !rep.missing.is_empty() {
            std::process::exit(1);
        }
        return;
    }

    if args.uninstall {
        match uninstall_with_options(&paths, args.dry_run, args.purge_data) {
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
            ..Default::default()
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

    // Launch 12-screen Signal Mint Slint GUI wizard.
    let window = InstallerWindow::new().expect("create InstallerWindow");
    let installed = is_installed(&paths);
    let prev_ver = read_manifest(&paths).map(|m| m.version).unwrap_or_default();
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_install_dir(paths.install_dir.to_string_lossy().as_ref().into());
    window.set_downloads_dir(default_downloads_dir().into());
    window.set_already_installed(installed);
    window.set_installed_version(prev_ver.clone().into());
    window.set_register_nmh(!args.no_nmh);
    window.set_nmh_chrome(!args.no_nmh);
    window.set_nmh_edge(!args.no_nmh);
    window.set_nmh_brave(!args.no_nmh);
    window.set_nmh_firefox(!args.no_nmh);
    window.set_register_autostart(!args.no_autostart);
    window.set_create_shortcut(!args.no_shortcut);
    populate_checks(&window);
    {
        let w = window.as_weak();
        let initial_dir = paths.install_dir.clone();
        std::thread::spawn(move || {
            let info = disk_space_info(&initial_dir);
            let _ = w.upgrade_in_event_loop(move |win| apply_disk_space(&win, info));
        });
    }
    if args.uninstall_gui {
        window.set_purge_data(args.purge_data);
        window.set_preserve_data(!args.purge_data);
        window.set_screen(11);
    } else if installed {
        populate_verify(&window, &paths);
        if !prev_ver.is_empty() && updater::is_newer_version(env!("CARGO_PKG_VERSION"), &prev_ver) {
            window.set_screen(9); // Update screen (strictly newer package only)
        } else {
            window.set_screen(10); // Maintenance (Repair / Uninstall)
        }
    }

    {
        let w = window.as_weak();
        window.on_browse_install_dir(move || {
            let initial = w
                .upgrade()
                .map(|win| win.get_install_dir().to_string())
                .unwrap_or_default();
            let w_bg = w.clone();
            std::thread::spawn(move || {
                if let Some(chosen) = pick_folder_dialog(&initial) {
                    let info = disk_space_info(Path::new(&chosen));
                    let _ = w_bg.upgrade_in_event_loop(move |win| {
                        win.set_install_dir(chosen.into());
                        apply_disk_space(&win, info);
                    });
                }
            });
        });
    }

    {
        let w = window.as_weak();
        window.on_open_downloads(move || {
            if let Some(win) = w.upgrade() {
                open_target(win.get_downloads_dir().as_str());
            }
        });
    }

    {
        window.on_open_extension_guide(move || {
            open_target("https://github.com/rockerrishabh/afflux#browser-extensions");
        });
    }

    {
        let w = window.as_weak();
        let p = paths.clone();
        window.on_refresh_checks(move || {
            if let Some(win) = w.upgrade() {
                populate_checks(&win);
                if let Ok(resolved) = resolve_wizard_paths(&win, &p) {
                    populate_verify(&win, &resolved);
                }
            }
        });
    }

    {
        let w = window.as_weak();
        let p = paths.clone();
        window.on_verify_clicked(move || {
            if let Some(win) = w.upgrade() {
                match resolve_wizard_paths(&win, &p) {
                    Ok(resolved) => populate_verify(&win, &resolved),
                    Err(err) => {
                        win.set_verify_missing_count(1);
                        win.set_verify_summary(err.into());
                    }
                }
            }
        });
    }

    {
        let w = window.as_weak();
        let p = paths.clone();
        let src = source_dir.clone();
        window.on_install_clicked(move || {
            let Some(win) = w.upgrade() else { return };
            let p_bg = match resolve_wizard_paths(&win, &p) {
                Ok(resolved) => resolved,
                Err(err) => {
                    win.set_screen(7);
                    win.set_is_error(true);
                    win.set_status_text(err.into());
                    return;
                }
            };
            if win.get_screen() == 9
                && let Some(existing) = read_manifest(&p_bg)
                && !updater::is_newer_version(env!("CARGO_PKG_VERSION"), &existing.version)
            {
                win.set_is_error(true);
                win.set_update_status_text(
                    format!(
                        "Refusing downgrade: package v{} is not newer than installed v{}.",
                        env!("CARGO_PKG_VERSION"),
                        existing.version
                    )
                    .into(),
                );
                return;
            }
            win.set_screen(7);
            win.set_busy(true);
            win.set_progress(0.2);
            win.set_is_error(false);
            win.set_step_manifest("Done".into());
            win.set_step_bins("Working".into());
            win.set_step_nmh("Pending".into());
            win.set_step_shortcuts("Pending".into());
            win.set_step_verify("Pending".into());
            win.set_step_finalize("Pending".into());
            win.set_live_log("Starting installation…\n".into());
            win.set_status_text("Installing binaries and registering browsers…".into());
            let any_nmh = win.get_nmh_chrome()
                || win.get_nmh_edge()
                || win.get_nmh_brave()
                || win.get_nmh_firefox();
            let opts = InstallOptions {
                source_dir: src.clone(),
                register_nmh: any_nmh,
                nmh_chrome: win.get_nmh_chrome(),
                nmh_edge: win.get_nmh_edge(),
                nmh_brave: win.get_nmh_brave(),
                nmh_firefox: win.get_nmh_firefox(),
                register_autostart: win.get_register_autostart() && win.get_opt_tray(),
                create_shortcut: win.get_create_shortcut(),
                add_cli_to_path: win.get_add_cli_path(),
                dry_run: false,
            };
            let w_bg = w.clone();
            std::thread::spawn(move || {
                let result = install(&p_bg, &opts);
                let _ = w_bg.upgrade_in_event_loop(move |win| {
                    match result {
                        Ok(report) => {
                            win.set_progress(1.0);
                            win.set_already_installed(true);
                            win.set_installed_version(env!("CARGO_PKG_VERSION").into());
                            win.set_is_error(false);
                            win.set_step_manifest("Done".into());
                            win.set_step_bins("Done".into());
                            win.set_step_nmh(if opts.register_nmh {
                                "Done".into()
                            } else {
                                "Skipped".into()
                            });
                            win.set_step_shortcuts(
                                if opts.create_shortcut || opts.register_autostart {
                                    "Done".into()
                                } else {
                                    "Skipped".into()
                                },
                            );
                            win.set_step_verify("Done".into());
                            win.set_step_finalize("Done".into());
                            let log_txt = report.actions.join("\n");
                            win.set_live_log(log_txt.into());
                            win.set_status_text(report.summary.into());
                            populate_verify(&win, &p_bg);
                            win.set_screen(8);
                        }
                        Err(err) => {
                            win.set_is_error(true);
                            win.set_step_bins("Error".into());
                            win.set_live_log(err.clone().into());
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
            let p_bg = match resolve_wizard_paths(&win, &p) {
                Ok(resolved) => resolved,
                Err(err) => {
                    win.set_is_error(true);
                    win.set_status_text(err.into());
                    return;
                }
            };
            if !is_installed(&p_bg) {
                win.set_is_error(true);
                win.set_status_text(
                    "No Afflux installation manifest found at that location.".into(),
                );
                return;
            }
            let purge_data = !win.get_preserve_data();
            win.set_busy(true);
            win.set_is_error(false);
            win.set_status_text("Removing Afflux binaries and integrations…".into());
            let w_bg = w.clone();
            std::thread::spawn(move || {
                let result = uninstall_with_options(&p_bg, false, purge_data);
                let _ = w_bg.upgrade_in_event_loop(move |win| {
                    match result {
                        Ok(report) => {
                            win.set_already_installed(false);
                            win.set_is_error(false);
                            win.set_status_text(report.summary.into());
                            win.set_screen(12);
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
        window.on_launch_clicked(move || {
            let target_dir = w
                .upgrade()
                .map(|win| PathBuf::from(win.get_install_dir().as_str()))
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| p.install_dir.clone());
            let desktop = target_dir.join(bin_filename("afflux-desktop"));
            let _ = std::process::Command::new(desktop)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if let Some(win) = w.upgrade() {
                let _ = win.hide();
            }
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
