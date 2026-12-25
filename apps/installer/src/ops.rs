use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const NMH_HOST_NAME: &str = "io.afflux.nmh";
pub const CHROMIUM_EXTENSION_ID: &str = "ofaldcikemkgclnjoeahegfohnaeoakp";
pub const FIREFOX_EXTENSION_ID: &str = "{e4e3d1b1-a732-4909-b3e4-888d7a20f7de}";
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
    #[serde(default)]
    pub self_installer: Option<String>,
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

#[cfg(any(windows, test))]
pub fn build_uninstall_command(installer_exe: &Path, install_dir: &Path) -> String {
    format!(
        "\"{}\" --uninstall --silent --install-dir \"{}\"",
        installer_exe.to_string_lossy(),
        install_dir.to_string_lossy()
    )
}

fn is_allowed_binary_name(name: &str) -> bool {
    DESKTOP_BINARIES.iter().any(|b| bin_filename(b) == name)
        || name == bin_filename("afflux-installer")
}

fn is_allowed_doc_name(name: &str) -> bool {
    EXTRA_DOCS.contains(&name) || name == "io.afflux.png"
}

fn is_safe_child_path(parent: &Path, candidate: &Path, expected_filename: Option<&str>) -> bool {
    if !candidate.is_absolute() || !parent.is_absolute() {
        return false;
    }
    if candidate.parent() != Some(parent) {
        return false;
    }
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    if let Some(expected) = expected_filename
        && candidate.file_name().and_then(|s| s.to_str()) != Some(expected)
    {
        return false;
    }
    if let Ok(meta) = fs::symlink_metadata(parent)
        && meta.file_type().is_symlink()
    {
        return false;
    }
    true
}

fn is_owned_nmh_manifest(paths: &InstallPaths, candidate: &Path) -> bool {
    let expected = format!("{NMH_HOST_NAME}.json");
    paths
        .nmh_chromium_dirs
        .iter()
        .chain(paths.nmh_firefox_dirs.iter())
        .any(|dir| is_safe_child_path(dir, candidate, Some(&expected)))
}

fn is_owned_local_bin_link(paths: &InstallPaths, candidate: &Path) -> bool {
    let Some(bin_dir) = &paths.local_bin_dir else {
        return false;
    };
    let Some(fname) = candidate.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !is_allowed_binary_name(fname) || !is_safe_child_path(bin_dir, candidate, Some(fname)) {
        return false;
    }
    if let Ok(meta) = fs::symlink_metadata(candidate)
        && meta.file_type().is_symlink()
        && let Ok(target) = fs::read_link(candidate)
    {
        return target == paths.install_dir.join(fname);
    }
    false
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
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/afflux-256.png");

#[cfg(not(windows))]
fn ensure_linux_icon(
    install_dir: &Path,
    installed_docs: &mut Vec<String>,
) -> Result<String, String> {
    let icon_path = install_dir.join("io.afflux.png");
    if !icon_path.exists() {
        fs::write(&icon_path, APP_ICON_PNG)
            .map_err(|e| format!("write {}: {e}", icon_path.display()))?;
    }
    if !installed_docs.iter().any(|d| d == "io.afflux.png") {
        installed_docs.push("io.afflux.png".into());
    }
    Ok(icon_path.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
fn build_linux_desktop_entry(
    name: &str,
    exec_path: &Path,
    icon: &str,
    comment: &str,
    no_display: bool,
) -> String {
    let exec_escaped = exec_path.to_string_lossy().replace('"', "\\\"");
    let mut text = format!(
        "[Desktop Entry]\nType=Application\nName={name}\nComment={comment}\nExec=\"{exec_escaped}\"\nIcon={icon}\nTerminal=false\nCategories=Network;FileTransfer;\n"
    );
    if no_display {
        text.push_str("X-GNOME-Autostart-enabled=true\n");
    }
    text
}

pub fn install(paths: &InstallPaths, opts: &InstallOptions) -> Result<OpReport, String> {
    let prev_manifest = read_manifest(paths);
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

    // Verify local_bin_dir ownership up front before writing or deleting anything.
    #[cfg(unix)]
    if let Some(bin_dir) = &paths.local_bin_dir {
        for (fname, _) in &sources {
            let link = bin_dir.join(fname);
            let dst = paths.install_dir.join(fname);
            if let Ok(meta) = fs::symlink_metadata(&link) {
                let owned = meta.file_type().is_symlink()
                    && fs::read_link(&link).ok().as_deref() == Some(dst.as_path());
                if !owned {
                    return Err(format!(
                        "Refusing to overwrite '{}' because it is not a symlink owned by this Afflux installation.",
                        link.display()
                    ));
                }
            }
        }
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
                if fs::symlink_metadata(&link).is_ok() {
                    fs::remove_file(&link)
                        .map_err(|e| format!("remove old symlink {}: {e}", link.display()))?;
                }
                std::os::unix::fs::symlink(&dst, &link)
                    .map_err(|e| format!("symlink {}: {e}", link.display()))?;
            }
            local_bin_links.push(link.to_string_lossy().into_owned());
        }
    }

    // Install a durable copy of the installer itself for reliable later uninstall.
    let self_bin_name = bin_filename("afflux-installer");
    let durable_installer = paths.install_dir.join(&self_bin_name);
    let mut self_installer_recorded = None;
    let candidate_self = std::env::current_exe()
        .ok()
        .filter(|p| p.is_file())
        .or_else(|| {
            let s = opts.source_dir.join(&self_bin_name);
            s.is_file().then_some(s)
        });
    if let Some(src_self) = candidate_self {
        let same_file = fs::canonicalize(&src_self).ok()
            == fs::canonicalize(&durable_installer).ok()
            && durable_installer.exists();
        if !same_file {
            actions.push(format!(
                "Install durable uninstaller {} -> {}",
                self_bin_name,
                durable_installer.display()
            ));
            if !opts.dry_run {
                copy_atomic(&src_self, &durable_installer)?;
            }
        }
        self_installer_recorded = Some(self_bin_name);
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
                    let icon_str = ensure_linux_icon(&paths.install_dir, &mut installed_docs)?;
                    let entry = build_linux_desktop_entry(
                        "Afflux Tray",
                        &tray_bin,
                        &icon_str,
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
                let icon_str = ensure_linux_icon(&paths.install_dir, &mut installed_docs)?;
                let entry = build_linux_desktop_entry(
                    "Afflux",
                    &desktop_bin,
                    &icon_str,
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
            let uninstall_exe = if self_installer_recorded.is_some() {
                durable_installer.clone()
            } else {
                std::env::current_exe().unwrap_or_else(|_| desktop_bin.clone())
            };
            register_win_uninstall_entry(
                &paths.install_dir,
                &uninstall_exe,
                env!("CARGO_PKG_VERSION"),
            )?;
        }
    }

    // Reconcile previously owned integrations that were turned off during this update.
    if let Some(prev) = &prev_manifest {
        if !opts.register_nmh {
            for old_nmh in &prev.nmh_manifests {
                let p = PathBuf::from(old_nmh);
                if is_owned_nmh_manifest(paths, &p) && p.exists() {
                    actions.push(format!("Remove disabled NMH manifest {}", p.display()));
                    if !opts.dry_run {
                        fs::remove_file(&p)
                            .map_err(|e| format!("remove old NMH {}: {e}", p.display()))?;
                    }
                }
            }
            #[cfg(windows)]
            if paths.apply_os_registry && !opts.dry_run {
                let errs = remove_win_nmh_keys_if_owned(paths, &prev.nmh_manifests);
                if !errs.is_empty() {
                    return Err(format!(
                        "failed removing old NMH registry keys: {}",
                        errs.join("; ")
                    ));
                }
            }
        }
        if !opts.register_autostart {
            if let Some(old_auto) = &prev.autostart_file {
                let p = PathBuf::from(old_auto);
                if paths
                    .autostart_file
                    .as_deref()
                    .and_then(Path::parent)
                    .is_some_and(|dir| is_safe_child_path(dir, &p, Some("afflux-tray.desktop")))
                    && p.exists()
                {
                    actions.push(format!("Remove disabled autostart {}", p.display()));
                    if !opts.dry_run {
                        fs::remove_file(&p)
                            .map_err(|e| format!("remove old autostart {}: {e}", p.display()))?;
                    }
                }
            }
            #[cfg(windows)]
            if paths.apply_os_registry && !opts.dry_run {
                let errs = remove_win_autostart_if_owned(&paths.install_dir);
                if !errs.is_empty() {
                    return Err(format!(
                        "failed removing old autostart key: {}",
                        errs.join("; ")
                    ));
                }
            }
        }
        if !opts.create_shortcut
            && let Some(old_sc) = &prev.shortcut_path
        {
            let p = PathBuf::from(old_sc);
            let expected_name = if cfg!(windows) {
                "Afflux.lnk"
            } else {
                "io.afflux.desktop"
            };
            if paths
                .shortcut_path
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(|dir| is_safe_child_path(dir, &p, Some(expected_name)))
                && p.exists()
            {
                actions.push(format!("Remove disabled shortcut {}", p.display()));
                if !opts.dry_run {
                    fs::remove_file(&p)
                        .map_err(|e| format!("remove old shortcut {}: {e}", p.display()))?;
                }
            }
        }
        #[cfg(not(windows))]
        if !opts.register_autostart
            && !opts.create_shortcut
            && prev.docs.iter().any(|d| d == "io.afflux.png")
        {
            let p = paths.install_dir.join("io.afflux.png");
            if is_safe_child_path(&paths.install_dir, &p, Some("io.afflux.png")) && p.exists() {
                actions.push(format!("Remove unused icon {}", p.display()));
                if !opts.dry_run {
                    fs::remove_file(&p)
                        .map_err(|e| format!("remove old icon {}: {e}", p.display()))?;
                }
            }
        }
    }

    let manifest = InstallManifest {
        version: env!("CARGO_PKG_VERSION").into(),
        install_dir: paths.install_dir.to_string_lossy().into_owned(),
        binaries: installed_bins,
        docs: installed_docs,
        self_installer: self_installer_recorded,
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
    let mut failures = Vec::new();
    let mut remaining_bins = Vec::new();
    let mut remaining_docs = Vec::new();
    let mut remaining_links = Vec::new();
    let mut remaining_nmh = Vec::new();
    let mut remaining_autostart = None;
    let mut remaining_shortcut = None;
    let mut remaining_self = None;
    let mut deferred_self_delete: Option<PathBuf> = None;

    if let Some(m) = &manifest {
        for bin in &m.binaries {
            if !is_allowed_binary_name(bin) {
                continue;
            }
            let p = paths.install_dir.join(bin);
            if is_safe_child_path(&paths.install_dir, &p, Some(bin)) && p.exists() {
                actions.push(format!("Remove {}", p.display()));
                if !dry_run && let Err(e) = fs::remove_file(&p) {
                    failures.push(format!("remove {}: {e}", p.display()));
                    remaining_bins.push(bin.clone());
                }
            }
        }
        for doc in &m.docs {
            if !is_allowed_doc_name(doc) {
                continue;
            }
            let p = paths.install_dir.join(doc);
            if is_safe_child_path(&paths.install_dir, &p, Some(doc)) && p.exists() {
                actions.push(format!("Remove {}", p.display()));
                if !dry_run && let Err(e) = fs::remove_file(&p) {
                    failures.push(format!("remove {}: {e}", p.display()));
                    remaining_docs.push(doc.clone());
                }
            }
        }
        for link in &m.local_bin_links {
            let p = PathBuf::from(link);
            if is_owned_local_bin_link(paths, &p) {
                actions.push(format!("Remove symlink {}", p.display()));
                if !dry_run && let Err(e) = fs::remove_file(&p) {
                    failures.push(format!("remove symlink {}: {e}", p.display()));
                    remaining_links.push(link.clone());
                }
            }
        }
        for nmh in &m.nmh_manifests {
            let p = PathBuf::from(nmh);
            if is_owned_nmh_manifest(paths, &p) && p.exists() {
                actions.push(format!("Remove NMH manifest {}", p.display()));
                if !dry_run && let Err(e) = fs::remove_file(&p) {
                    failures.push(format!("remove NMH manifest {}: {e}", p.display()));
                    remaining_nmh.push(nmh.clone());
                }
            }
        }
        if let Some(auto) = &m.autostart_file {
            let p = PathBuf::from(auto);
            let allowed = paths
                .autostart_file
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(|dir| is_safe_child_path(dir, &p, Some("afflux-tray.desktop")));
            if allowed && p.exists() {
                actions.push(format!("Remove autostart {}", p.display()));
                if !dry_run && let Err(e) = fs::remove_file(&p) {
                    failures.push(format!("remove autostart {}: {e}", p.display()));
                    remaining_autostart = Some(auto.clone());
                }
            }
        }
        if let Some(sc) = &m.shortcut_path {
            let p = PathBuf::from(sc);
            let expected_name = if cfg!(windows) {
                "Afflux.lnk"
            } else {
                "io.afflux.desktop"
            };
            let allowed = paths
                .shortcut_path
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(|dir| is_safe_child_path(dir, &p, Some(expected_name)));
            if allowed && p.exists() {
                actions.push(format!("Remove shortcut {}", p.display()));
                if !dry_run && let Err(e) = fs::remove_file(&p) {
                    failures.push(format!("remove shortcut {}: {e}", p.display()));
                    remaining_shortcut = Some(sc.clone());
                }
            }
        }
        if let Some(self_name) = &m.self_installer
            && self_name == &bin_filename("afflux-installer")
        {
            let p = paths.install_dir.join(self_name);
            if is_safe_child_path(&paths.install_dir, &p, Some(self_name)) && p.exists() {
                let running_self = std::env::current_exe()
                    .ok()
                    .and_then(|c| fs::canonicalize(c).ok())
                    == fs::canonicalize(&p).ok();
                actions.push(format!("Remove {}", p.display()));
                if !dry_run {
                    if cfg!(windows) && running_self {
                        deferred_self_delete = Some(p);
                    } else if let Err(e) = fs::remove_file(&p) {
                        failures.push(format!("remove {}: {e}", p.display()));
                        remaining_self = Some(self_name.clone());
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    if paths.apply_os_registry
        && let Some(m) = &manifest
    {
        actions.push("Remove owned HKCU NMH, autostart, and Uninstall registry entries".into());
        if !dry_run {
            let reg_errors = remove_win_registry_entries_if_owned(paths, m);
            failures.extend(reg_errors);
        }
    }

    let manifest_path = paths.install_dir.join(MANIFEST_FILE);
    if !failures.is_empty() {
        if let Some(mut updated) = manifest
            && !dry_run
        {
            updated.binaries = remaining_bins;
            updated.docs = remaining_docs;
            updated.self_installer = remaining_self;
            updated.nmh_manifests = remaining_nmh;
            updated.autostart_file = remaining_autostart;
            updated.shortcut_path = remaining_shortcut;
            updated.local_bin_links = remaining_links;
            if let Ok(json) = serde_json::to_string_pretty(&updated) {
                let _ = fs::write(&manifest_path, json);
            }
        }
        return Err(format!(
            "Uninstall incomplete ({} error(s)); manifest retained:\n- {}",
            failures.len(),
            failures.join("\n- ")
        ));
    }

    if manifest_path.exists() {
        actions.push(format!("Remove {}", manifest_path.display()));
        if !dry_run && let Err(e) = fs::remove_file(&manifest_path) {
            return Err(format!("remove {}: {e}", manifest_path.display()));
        }
    }
    if !dry_run {
        if let Some(self_exe) = deferred_self_delete {
            #[cfg(windows)]
            schedule_win_self_delete(&self_exe, &paths.install_dir);
            #[cfg(not(windows))]
            let _ = self_exe;
        } else {
            // Only succeeds if empty — preserves any unexpected user files safely.
            let _ = fs::remove_dir(&paths.install_dir);
        }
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
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn run_reg(args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let status = std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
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
    let uninstall_cmd = build_uninstall_command(installer_exe, install_dir);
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
fn query_reg_value(key: &str, value_arg: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("reg")
        .args(["query", key, value_arg])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(pos) = line.find("REG_SZ") {
            return Some(line[pos + "REG_SZ".len()..].trim().to_string());
        }
    }
    None
}

#[cfg(windows)]
fn query_reg_named_value(key: &str, name: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("reg")
        .args(["query", key, "/v", name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(pos) = line.find("REG_SZ") {
            return Some(line[pos + "REG_SZ".len()..].trim().to_string());
        }
    }
    None
}

#[cfg(windows)]
fn remove_win_nmh_keys_if_owned(paths: &InstallPaths, owned_manifests: &[String]) -> Vec<String> {
    let mut errors = Vec::new();
    let owned_lower: Vec<String> = owned_manifests
        .iter()
        .filter(|m| is_owned_nmh_manifest(paths, Path::new(m)))
        .map(|m| m.to_ascii_lowercase())
        .collect();
    for key in [
        format!(r"HKCU\Software\Google\Chrome\NativeMessagingHosts\{NMH_HOST_NAME}"),
        format!(r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\{NMH_HOST_NAME}"),
        format!(r"HKCU\Software\Mozilla\NativeMessagingHosts\{NMH_HOST_NAME}"),
    ] {
        let Some(current) = query_reg_value(&key, "/ve") else {
            continue;
        };
        let cur_norm = fs::canonicalize(&current)
            .unwrap_or_else(|_| PathBuf::from(&current))
            .to_string_lossy()
            .to_ascii_lowercase();
        let matches = owned_lower.iter().any(|o| {
            let o_norm = fs::canonicalize(o)
                .unwrap_or_else(|_| PathBuf::from(o))
                .to_string_lossy()
                .to_ascii_lowercase();
            cur_norm == o_norm || cur_norm == *o
        });
        if matches && let Err(e) = run_reg(&["delete", &key, "/f"]) {
            errors.push(format!("delete {key}: {e}"));
        }
    }
    errors
}

#[cfg(windows)]
fn remove_win_autostart_if_owned(install_dir: &Path) -> Vec<String> {
    let mut errors = Vec::new();
    let run_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    let expected = format!(
        "\"{}\"",
        install_dir
            .join(bin_filename("afflux-tray"))
            .to_string_lossy()
    );
    if let Some(current) = query_reg_named_value(run_key, "AffluxTray")
        && current.eq_ignore_ascii_case(&expected)
        && let Err(e) = run_reg(&["delete", run_key, "/v", "AffluxTray", "/f"])
    {
        errors.push(format!("delete {run_key}\\AffluxTray: {e}"));
    }
    errors
}

#[cfg(windows)]
fn remove_win_registry_entries_if_owned(paths: &InstallPaths, m: &InstallManifest) -> Vec<String> {
    let mut errors = Vec::new();
    errors.extend(remove_win_nmh_keys_if_owned(paths, &m.nmh_manifests));
    errors.extend(remove_win_autostart_if_owned(&paths.install_dir));
    let un_key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Afflux";
    if let Some(loc) = query_reg_named_value(un_key, "InstallLocation")
        && loc.eq_ignore_ascii_case(&paths.install_dir.to_string_lossy())
        && let Err(e) = run_reg(&["delete", un_key, "/f"])
    {
        errors.push(format!("delete {un_key}: {e}"));
    }
    errors
}

#[cfg(windows)]
fn schedule_win_self_delete(self_exe: &Path, install_dir: &Path) {
    use std::os::windows::process::CommandExt;
    let exe = self_exe.to_string_lossy().replace('"', "");
    let dir = install_dir.to_string_lossy().replace('"', "");
    let cmd = format!("ping -n 2 127.0.0.1 >nul & del /f /q \"{exe}\" & rmdir \"{dir}\"");
    let _ = std::process::Command::new("cmd")
        .args(["/C", &cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(windows)]
fn create_win_shortcut(target: &Path, shortcut_path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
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
        .creation_flags(CREATE_NO_WINDOW)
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

    #[test]
    fn uninstall_command_includes_quoted_install_dir() {
        let cmd = build_uninstall_command(
            Path::new(r"C:\Users\Me\AppData\Local\Programs\Afflux\afflux-installer.exe"),
            Path::new(r"C:\Custom Path\Afflux"),
        );
        assert!(cmd.contains(r#"--install-dir "C:\Custom Path\Afflux""#));
        assert!(cmd.contains("--uninstall --silent"));
    }

    #[test]
    fn update_removes_disabled_integrations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = tmp.path().join("src");
        let install_dir = tmp.path().join("custom install");
        let chrome_dir = tmp.path().join("nmh-chrome");
        fs::create_dir_all(&source).unwrap();
        for name in DESKTOP_BINARIES {
            fs::write(source.join(bin_filename(name)), b"fake-binary").unwrap();
        }
        let paths = InstallPaths {
            install_dir: install_dir.clone(),
            local_bin_dir: None,
            nmh_chromium_dirs: vec![chrome_dir.clone()],
            nmh_firefox_dirs: vec![],
            autostart_file: None,
            shortcut_path: None,
            apply_os_registry: false,
        };
        install(
            &paths,
            &InstallOptions {
                source_dir: source.clone(),
                register_nmh: true,
                register_autostart: false,
                create_shortcut: false,
                dry_run: false,
            },
        )
        .unwrap();
        let nmh_file = chrome_dir.join(format!("{NMH_HOST_NAME}.json"));
        assert!(nmh_file.is_file());

        install(
            &paths,
            &InstallOptions {
                source_dir: source,
                register_nmh: false,
                register_autostart: false,
                create_shortcut: false,
                dry_run: false,
            },
        )
        .unwrap();
        assert!(
            !nmh_file.exists(),
            "disabled NMH manifest must be removed on update"
        );
    }

    #[test]
    fn manifest_rejects_unowned_traversal_paths_on_uninstall() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let install_dir = tmp.path().join("installed");
        let outside = tmp.path().join("outside.txt");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(&outside, b"do-not-delete").unwrap();

        let bad_manifest = InstallManifest {
            version: "0.1.0".into(),
            install_dir: install_dir.to_string_lossy().into_owned(),
            binaries: vec!["../outside.txt".into()],
            docs: vec![],
            self_installer: None,
            nmh_manifests: vec![outside.to_string_lossy().into_owned()],
            autostart_file: None,
            shortcut_path: None,
            local_bin_links: vec![],
            registry_registered: false,
        };
        fs::write(
            install_dir.join(MANIFEST_FILE),
            serde_json::to_string_pretty(&bad_manifest).unwrap(),
        )
        .unwrap();

        let paths = InstallPaths {
            install_dir,
            local_bin_dir: None,
            nmh_chromium_dirs: vec![tmp.path().join("nmh-chrome")],
            nmh_firefox_dirs: vec![],
            autostart_file: None,
            shortcut_path: None,
            apply_os_registry: false,
        };
        uninstall(&paths, false).unwrap();
        assert!(
            outside.is_file(),
            "unowned path outside allowlist must survive uninstall"
        );
    }
}
