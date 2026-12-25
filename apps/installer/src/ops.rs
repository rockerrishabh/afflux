use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const NMH_HOST_NAME: &str = "io.afflux.nmh";
pub const CHROMIUM_EXTENSION_ID: &str = "ofaldcikemkgclnjoeahegfohnaeoakp";
pub const FIREFOX_EXTENSION_ID: &str = "io.afflux.extension";
pub const MANIFEST_FILE: &str = "install-manifest.json";

pub const DESKTOP_BINARIES: &[&str] = &[
    "affluxd",
    "afflux-desktop",
    "afflux-tray",
    "afflux-cli",
    "afflux-nmh",
];

pub const EXTRA_DOCS: &[&str] = &["LICENSE", "THIRD-PARTY-NOTICES.md"];

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub source_dir: PathBuf,
    pub register_nmh: bool,
    pub register_autostart: bool,
    pub create_shortcut: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct InstallPaths {
    pub install_dir: PathBuf,
    #[allow(dead_code)]
    pub local_bin_dir: Option<PathBuf>,
    pub nmh_chromium_dirs: Vec<PathBuf>,
    pub nmh_firefox_dirs: Vec<PathBuf>,
    pub autostart_file: Option<PathBuf>,
    pub shortcut_path: Option<PathBuf>,
    pub apply_os_registry: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallManifest {
    pub version: String,
    pub install_dir: String,
    pub binaries: Vec<String>,
    pub docs: Vec<String>,
    pub nmh_manifests: Vec<String>,
    pub autostart_file: Option<String>,
    pub shortcut_path: Option<String>,
    pub local_bin_links: Vec<String>,
    pub registry_registered: bool,
}

#[derive(Debug, Clone)]
pub struct OpReport {
    pub summary: String,
    pub actions: Vec<String>,
}

pub fn bin_filename(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

pub fn default_paths(override_install_dir: Option<PathBuf>) -> Result<InstallPaths, String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "Could not determine user home directory".to_string())?;

    #[cfg(windows)]
    {
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        let app_data = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"));
        let install_dir =
            override_install_dir.unwrap_or_else(|| local_app_data.join("Programs").join("Afflux"));
        let nmh_base = local_app_data.join("Afflux").join("nmh");
        Ok(InstallPaths {
            install_dir,
            local_bin_dir: None,
            nmh_chromium_dirs: vec![nmh_base.join("chromium")],
            nmh_firefox_dirs: vec![nmh_base.join("firefox")],
            autostart_file: None,
            shortcut_path: Some(
                app_data
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs")
                    .join("Afflux.lnk"),
            ),
            apply_os_registry: true,
        })
    }

    #[cfg(not(windows))]
    {
        let xdg_data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"));
        let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let install_dir = override_install_dir.unwrap_or_else(|| xdg_data.join("afflux"));
        Ok(InstallPaths {
            install_dir,
            local_bin_dir: Some(home.join(".local").join("bin")),
            nmh_chromium_dirs: vec![
                xdg_config
                    .join("google-chrome")
                    .join("NativeMessagingHosts"),
                xdg_config.join("chromium").join("NativeMessagingHosts"),
                xdg_config
                    .join("microsoft-edge")
                    .join("NativeMessagingHosts"),
            ],
            nmh_firefox_dirs: vec![home.join(".mozilla").join("native-messaging-hosts")],
            autostart_file: Some(xdg_config.join("autostart").join("afflux-tray.desktop")),
            shortcut_path: Some(xdg_data.join("applications").join("io.afflux.desktop")),
            apply_os_registry: false,
        })
    }
}

pub fn read_manifest(paths: &InstallPaths) -> Option<InstallManifest> {
    let raw = fs::read_to_string(paths.install_dir.join(MANIFEST_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn is_installed(paths: &InstallPaths) -> bool {
    paths.install_dir.join(MANIFEST_FILE).is_file()
}

fn copy_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("Invalid destination path: {}", dst.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let tmp = dst.with_extension("afflux-tmp");
    fs::copy(src, &tmp).map_err(|e| format!("copy {} -> {}: {e}", src.display(), tmp.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(&tmp) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = fs::set_permissions(&tmp, perms);
        }
    }

    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), dst.display())
    })?;
    Ok(())
}

fn build_nmh_json(nmh_path: &Path, firefox: bool) -> Result<String, String> {
    let val = if firefox {
        serde_json::json!({
            "name": NMH_HOST_NAME,
            "description": "Afflux Download Manager Native Messaging Host",
            "path": nmh_path.to_string_lossy(),
            "type": "stdio",
            "allowed_extensions": [FIREFOX_EXTENSION_ID],
        })
    } else {
        serde_json::json!({
            "name": NMH_HOST_NAME,
            "description": "Afflux Download Manager Native Messaging Host",
            "path": nmh_path.to_string_lossy(),
            "type": "stdio",
            "allowed_origins": [format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/")],
        })
    };
    serde_json::to_string_pretty(&val).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn build_linux_desktop_entry(
    name: &str,
    exec_path: &Path,
    comment: &str,
    no_display: bool,
) -> String {
    let exec_escaped = exec_path.to_string_lossy().replace('"', "\\\"");
    let mut text = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nComment={comment}\nExec=\"{exec_escaped}\"\nIcon=folder-download\nTerminal=false\nCategories=Network;FileTransfer;\n"
    );
    if no_display {
        text.push_str("X-GNOME-Autostart-enabled=true\n");
    }
    text
}

pub fn install(paths: &InstallPaths, opts: &InstallOptions) -> Result<OpReport, String> {
    let mut actions = Vec::new();
    let mut installed_bins = Vec::new();
    let mut installed_docs = Vec::new();
    let mut nmh_manifests = Vec::new();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut local_bin_links = Vec::new();

    // Ensure every expected binary exists in source_dir before mutating anything.
    let mut sources = Vec::new();
    for base in DESKTOP_BINARIES {
        let fname = bin_filename(base);
        let src = opts.source_dir.join(&fname);
        if !src.is_file() {
            return Err(format!(
                "Missing binary '{}' in source directory '{}'. Build or extract all Afflux desktop binaries beside the installer.",
                fname,
                opts.source_dir.display()
            ));
        }
        sources.push((fname, src));
    }

    if !opts.dry_run {
        fs::create_dir_all(&paths.install_dir)
            .map_err(|e| format!("create {}: {e}", paths.install_dir.display()))?;
    }

    for (fname, src) in sources {
        let dst = paths.install_dir.join(&fname);
        actions.push(format!("Install {} -> {}", fname, dst.display()));
        if !opts.dry_run {
            copy_atomic(&src, &dst)?;
        }
        installed_bins.push(fname.clone());

        #[cfg(unix)]
        if let Some(bin_dir) = &paths.local_bin_dir {
            let link = bin_dir.join(&fname);
            actions.push(format!("Symlink {} -> {}", link.display(), dst.display()));
            if !opts.dry_run {
                fs::create_dir_all(bin_dir)
                    .map_err(|e| format!("create {}: {e}", bin_dir.display()))?;
                if link.exists() || link.symlink_metadata().is_ok() {
                    let _ = fs::remove_file(&link);
                }
                std::os::unix::fs::symlink(&dst, &link)
                    .map_err(|e| format!("symlink {}: {e}", link.display()))?;
            }
            local_bin_links.push(link.to_string_lossy().into_owned());
        }
    }

    for doc in EXTRA_DOCS {
        let src = opts.source_dir.join(doc);
        if src.is_file() {
            let dst = paths.install_dir.join(doc);
            actions.push(format!("Copy {doc} -> {}", dst.display()));
            if !opts.dry_run {
                copy_atomic(&src, &dst)?;
            }
            installed_docs.push((*doc).to_string());
        }
    }

    let nmh_bin = paths.install_dir.join(bin_filename("afflux-nmh"));
    if opts.register_nmh {
        let chromium_json = build_nmh_json(&nmh_bin, false)?;
        let firefox_json = build_nmh_json(&nmh_bin, true)?;
        for dir in &paths.nmh_chromium_dirs {
            let target = dir.join(format!("{NMH_HOST_NAME}.json"));
            actions.push(format!("Write Chromium NMH manifest {}", target.display()));
            if !opts.dry_run {
                fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
                fs::write(&target, &chromium_json)
                    .map_err(|e| format!("write {}: {e}", target.display()))?;
                #[cfg(windows)]
                if paths.apply_os_registry {
                    register_win_nmh_keys(&target, false)?;
                }
            }
            nmh_manifests.push(target.to_string_lossy().into_owned());
        }
        for dir in &paths.nmh_firefox_dirs {
            let target = dir.join(format!("{NMH_HOST_NAME}.json"));
            actions.push(format!("Write Firefox NMH manifest {}", target.display()));
            if !opts.dry_run {
                fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
                fs::write(&target, &firefox_json)
                    .map_err(|e| format!("write {}: {e}", target.display()))?;
                #[cfg(windows)]
                if paths.apply_os_registry {
                    register_win_nmh_keys(&target, true)?;
                }
            }
            nmh_manifests.push(target.to_string_lossy().into_owned());
        }
    }

    let tray_bin = paths.install_dir.join(bin_filename("afflux-tray"));
    let desktop_bin = paths.install_dir.join(bin_filename("afflux-desktop"));
    let mut autostart_recorded = None;
    if opts.register_autostart {
        #[cfg(windows)]
        if paths.apply_os_registry {
            actions.push("Register HKCU Run autostart for AffluxTray".into());
            if !opts.dry_run {
                register_win_autostart(&tray_bin)?;
            }
        }
        if let Some(auto_path) = &paths.autostart_file {
            actions.push(format!("Write autostart entry {}", auto_path.display()));
            if !opts.dry_run {
                if let Some(p) = auto_path.parent() {
                    fs::create_dir_all(p).map_err(|e| format!("create {}: {e}", p.display()))?;
                }
                #[cfg(not(windows))]
                {
                    let entry = build_linux_desktop_entry(
                        "Afflux Tray",
                        &tray_bin,
                        "Afflux download manager tray helper",
                        true,
                    );
                    fs::write(auto_path, entry)
                        .map_err(|e| format!("write {}: {e}", auto_path.display()))?;
                }
            }
            autostart_recorded = Some(auto_path.to_string_lossy().into_owned());
        }
    }

    let mut shortcut_recorded = None;
    if opts.create_shortcut
        && let Some(shortcut_path) = &paths.shortcut_path
    {
        actions.push(format!("Create shortcut {}", shortcut_path.display()));
        if !opts.dry_run {
            #[cfg(windows)]
            if paths.apply_os_registry {
                create_win_shortcut(&desktop_bin, shortcut_path)?;
            }
            #[cfg(not(windows))]
            {
                if let Some(p) = shortcut_path.parent() {
                    fs::create_dir_all(p).map_err(|e| format!("create {}: {e}", p.display()))?;
                }
                let entry = build_linux_desktop_entry(
                    "Afflux",
                    &desktop_bin,
                    "Cross-platform download manager",
                    false,
                );
                fs::write(shortcut_path, entry)
                    .map_err(|e| format!("write {}: {e}", shortcut_path.display()))?;
            }
        }
        shortcut_recorded = Some(shortcut_path.to_string_lossy().into_owned());
    }

    #[cfg(windows)]
    if paths.apply_os_registry {
        actions.push("Register per-user HKCU Uninstall entry".into());
        if !opts.dry_run {
            let installer_exe = std::env::current_exe().unwrap_or_else(|_| desktop_bin.clone());
            register_win_uninstall_entry(
                &paths.install_dir,
                &installer_exe,
                env!("CARGO_PKG_VERSION"),
            )?;
        }
    }

    let manifest = InstallManifest {
        version: env!("CARGO_PKG_VERSION").into(),
        install_dir: paths.install_dir.to_string_lossy().into_owned(),
        binaries: installed_bins,
        docs: installed_docs,
        nmh_manifests,
        autostart_file: autostart_recorded,
        shortcut_path: shortcut_recorded,
        local_bin_links,
        registry_registered: cfg!(windows) && paths.apply_os_registry,
    };
    let manifest_path = paths.install_dir.join(MANIFEST_FILE);
    actions.push(format!("Write manifest {}", manifest_path.display()));
    if !opts.dry_run {
        let json = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        fs::write(&manifest_path, json)
            .map_err(|e| format!("write {}: {e}", manifest_path.display()))?;
    }

    let verb = if opts.dry_run {
        "Dry run complete"
    } else {
        "Installed Afflux successfully"
    };
    Ok(OpReport {
        summary: format!(
            "{verb} at {} ({} actions). User downloads and settings remain separate.",
            paths.install_dir.display(),
            actions.len()
        ),
        actions,
    })
}

pub fn uninstall(paths: &InstallPaths, dry_run: bool) -> Result<OpReport, String> {
    let manifest = read_manifest(paths);
    let mut actions = Vec::new();

    if let Some(m) = &manifest {
        for bin in &m.binaries {
            let p = paths.install_dir.join(bin);
            if p.exists() {
                actions.push(format!("Remove {}", p.display()));
                if !dry_run {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        for doc in &m.docs {
            let p = paths.install_dir.join(doc);
            if p.exists() {
                actions.push(format!("Remove {}", p.display()));
                if !dry_run {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        for link in &m.local_bin_links {
            let p = PathBuf::from(link);
            if p.exists() || p.symlink_metadata().is_ok() {
                actions.push(format!("Remove symlink {}", p.display()));
                if !dry_run {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        for nmh in &m.nmh_manifests {
            let p = PathBuf::from(nmh);
            if p.exists() {
                actions.push(format!("Remove NMH manifest {}", p.display()));
                if !dry_run {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        if let Some(auto) = &m.autostart_file {
            let p = PathBuf::from(auto);
            if p.exists() {
                actions.push(format!("Remove autostart {}", p.display()));
                if !dry_run {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        if let Some(sc) = &m.shortcut_path {
            let p = PathBuf::from(sc);
            if p.exists() {
                actions.push(format!("Remove shortcut {}", p.display()));
                if !dry_run {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }

    #[cfg(windows)]
    if paths.apply_os_registry {
        actions.push("Remove HKCU NMH, autostart, and Uninstall registry entries".into());
        if !dry_run {
            remove_win_registry_entries();
        }
    }

    let manifest_path = paths.install_dir.join(MANIFEST_FILE);
    if manifest_path.exists() {
        actions.push(format!("Remove {}", manifest_path.display()));
        if !dry_run {
            let _ = fs::remove_file(&manifest_path);
        }
    }
    if !dry_run {
        // Only succeeds if empty — preserves any unexpected user files safely.
        let _ = fs::remove_dir(&paths.install_dir);
    }

    let verb = if dry_run {
        "Dry run uninstall complete"
    } else {
        "Uninstalled Afflux"
    };
    Ok(OpReport {
        summary: format!(
            "{verb} ({} actions). Your downloads and history were kept intact.",
            actions.len()
        ),
        actions,
    })
}

#[cfg(windows)]
fn run_reg(args: &[&str]) -> Result<(), String> {
    let status = std::process::Command::new("reg")
        .args(args)
        .status()
        .map_err(|e| format!("failed to invoke reg.exe: {e}"))?;
    if !status.success() {
        return Err(format!("reg.exe failed with status {status}"));
    }
    Ok(())
}

#[cfg(windows)]
fn register_win_nmh_keys(manifest_path: &Path, firefox: bool) -> Result<(), String> {
    let abs = fs::canonicalize(manifest_path).unwrap_or_else(|_| manifest_path.to_path_buf());
    let abs_str = abs.to_string_lossy();
    let roots: &[&str] = if firefox {
        &[r"HKCU\Software\Mozilla\NativeMessagingHosts"]
    } else {
        &[
            r"HKCU\Software\Google\Chrome\NativeMessagingHosts",
            r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts",
        ]
    };
    for root in roots {
        let key = format!(r"{root}\{NMH_HOST_NAME}");
        run_reg(&["add", &key, "/ve", "/t", "REG_SZ", "/d", &abs_str, "/f"])?;
    }
    Ok(())
}

#[cfg(windows)]
fn register_win_autostart(tray_bin: &Path) -> Result<(), String> {
    let value = format!("\"{}\"", tray_bin.to_string_lossy());
    run_reg(&[
        "add",
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
        "/v",
        "AffluxTray",
        "/t",
        "REG_SZ",
        "/d",
        &value,
        "/f",
    ])
}

#[cfg(windows)]
fn register_win_uninstall_entry(
    install_dir: &Path,
    installer_exe: &Path,
    version: &str,
) -> Result<(), String> {
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Afflux";
    let uninstall_cmd = format!(
        "\"{}\" --uninstall --silent",
        installer_exe.to_string_lossy()
    );
    let loc = install_dir.to_string_lossy();
    run_reg(&[
        "add",
        key,
        "/v",
        "DisplayName",
        "/t",
        "REG_SZ",
        "/d",
        "Afflux Download Manager",
        "/f",
    ])?;
    run_reg(&[
        "add",
        key,
        "/v",
        "DisplayVersion",
        "/t",
        "REG_SZ",
        "/d",
        version,
        "/f",
    ])?;
    run_reg(&[
        "add",
        key,
        "/v",
        "Publisher",
        "/t",
        "REG_SZ",
        "/d",
        "Afflux Contributors",
        "/f",
    ])?;
    run_reg(&[
        "add",
        key,
        "/v",
        "InstallLocation",
        "/t",
        "REG_SZ",
        "/d",
        &loc,
        "/f",
    ])?;
    run_reg(&[
        "add",
        key,
        "/v",
        "UninstallString",
        "/t",
        "REG_SZ",
        "/d",
        &uninstall_cmd,
        "/f",
    ])?;
    run_reg(&[
        "add",
        key,
        "/v",
        "NoModify",
        "/t",
        "REG_DWORD",
        "/d",
        "1",
        "/f",
    ])?;
    run_reg(&[
        "add",
        key,
        "/v",
        "NoRepair",
        "/t",
        "REG_DWORD",
        "/d",
        "1",
        "/f",
    ])?;
    Ok(())
}

#[cfg(windows)]
fn remove_win_registry_entries() {
    for key in [
        format!(r"HKCU\Software\Google\Chrome\NativeMessagingHosts\{NMH_HOST_NAME}"),
        format!(r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\{NMH_HOST_NAME}"),
        format!(r"HKCU\Software\Mozilla\NativeMessagingHosts\{NMH_HOST_NAME}"),
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Afflux".to_string(),
    ] {
        let _ = std::process::Command::new("reg")
            .args(["delete", &key, "/f"])
            .status();
    }
    let _ = std::process::Command::new("reg")
        .args([
            "delete",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "AffluxTray",
            "/f",
        ])
        .status();
}

#[cfg(windows)]
fn create_win_shortcut(target: &Path, shortcut_path: &Path) -> Result<(), String> {
    if let Some(parent) = shortcut_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; $s = $ws.CreateShortcut('{}'); $s.TargetPath = '{}'; $s.Description = 'Afflux Download Manager'; $s.Save()",
        esc(shortcut_path),
        esc(target),
    );
    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .map_err(|e| format!("create shortcut via PowerShell: {e}"))?;
    if !status.success() {
        return Err(format!("shortcut creation failed with status {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_and_uninstall_roundtrip_preserves_downloads() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = tmp.path().join("src");
        let install_dir = tmp.path().join("installed");
        let downloads_dir = tmp.path().join("downloads");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&downloads_dir).unwrap();

        let sentinel = downloads_dir.join("important.iso");
        fs::write(&sentinel, b"keep-me").unwrap();

        for name in DESKTOP_BINARIES {
            fs::write(source.join(bin_filename(name)), b"fake-binary").unwrap();
        }
        fs::write(source.join("LICENSE"), b"GPL-3.0-only").unwrap();

        let paths = InstallPaths {
            install_dir: install_dir.clone(),
            local_bin_dir: None,
            nmh_chromium_dirs: vec![tmp.path().join("nmh-chrome")],
            nmh_firefox_dirs: vec![tmp.path().join("nmh-firefox")],
            autostart_file: Some(tmp.path().join("autostart").join("afflux-tray.desktop")),
            shortcut_path: None,
            apply_os_registry: false,
        };

        let report = install(
            &paths,
            &InstallOptions {
                source_dir: source,
                register_nmh: true,
                register_autostart: true,
                create_shortcut: false,
                dry_run: false,
            },
        )
        .expect("install should succeed");
        assert!(!report.actions.is_empty());
        assert!(is_installed(&paths));
        assert!(install_dir.join(bin_filename("affluxd")).is_file());
        assert!(install_dir.join("LICENSE").is_file());

        let chrome_json: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(
                tmp.path()
                    .join("nmh-chrome")
                    .join(format!("{NMH_HOST_NAME}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            chrome_json["allowed_origins"][0],
            format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/")
        );

        let ff_json: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(
                tmp.path()
                    .join("nmh-firefox")
                    .join(format!("{NMH_HOST_NAME}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(ff_json["allowed_extensions"][0], FIREFOX_EXTENSION_ID);

        let un = uninstall(&paths, false).expect("uninstall should succeed");
        assert!(!un.actions.is_empty());
        assert!(!is_installed(&paths));
        assert!(!install_dir.join(bin_filename("affluxd")).exists());
        assert!(sentinel.is_file(), "user downloads must never be deleted");
    }

    #[test]
    fn install_fails_cleanly_when_binary_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = tmp.path().join("empty");
        fs::create_dir_all(&source).unwrap();
        let paths = InstallPaths {
            install_dir: tmp.path().join("installed"),
            local_bin_dir: None,
            nmh_chromium_dirs: vec![],
            nmh_firefox_dirs: vec![],
            autostart_file: None,
            shortcut_path: None,
            apply_os_registry: false,
        };
        let err = install(
            &paths,
            &InstallOptions {
                source_dir: source,
                register_nmh: false,
                register_autostart: false,
                create_shortcut: false,
                dry_run: false,
            },
        )
        .unwrap_err();
        assert!(err.contains("Missing binary"));
        assert!(!paths.install_dir.exists());
    }
}
