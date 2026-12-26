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
    pub nmh_chrome: bool,
    pub nmh_edge: bool,
    pub nmh_brave: bool,
    pub nmh_firefox: bool,
    pub register_autostart: bool,
    pub create_shortcut: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub add_cli_to_path: bool,
    pub dry_run: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            source_dir: PathBuf::from("."),
            register_nmh: true,
            nmh_chrome: true,
            nmh_edge: true,
            nmh_brave: true,
            nmh_firefox: true,
            register_autostart: true,
            create_shortcut: true,
            add_cli_to_path: false,
            dry_run: false,
        }
    }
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
    #[serde(default)]
    pub cli_path_added: bool,
}

#[derive(Debug, Clone)]
pub struct OpReport {
    pub summary: String,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserInfo {
    pub name: String,
    pub detected: bool,
    pub status_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarCheckInfo {
    pub name: String,
    pub detail: String,
    pub badge: String,
    pub managed_verified: bool,
    pub system_external: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub installed: bool,
    pub ok_count: usize,
    pub missing: Vec<String>,
    pub summary: String,
}

/// Returns the user's Downloads folder path for display on uninstall completion.
pub fn default_downloads_dir() -> String {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    home.map(|h| h.join("Downloads").to_string_lossy().into_owned())
        .unwrap_or_else(|| "Downloads".into())
}

/// Detects standard desktop browser installations without touching `PATH`.
pub fn detect_browsers() -> Vec<BrowserInfo> {
    #[cfg(windows)]
    let candidates: Vec<(&str, Vec<PathBuf>)> = {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default();
        let pf = std::env::var_os("PROGRAMFILES")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        let pf86 = std::env::var_os("PROGRAMFILES(X86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
        vec![
            (
                "Chrome",
                vec![
                    pf.join(r"Google\Chrome\Application\chrome.exe"),
                    pf86.join(r"Google\Chrome\Application\chrome.exe"),
                    local.join(r"Google\Chrome\Application\chrome.exe"),
                ],
            ),
            (
                "Edge",
                vec![
                    pf86.join(r"Microsoft\Edge\Application\msedge.exe"),
                    pf.join(r"Microsoft\Edge\Application\msedge.exe"),
                ],
            ),
            (
                "Brave",
                vec![
                    pf.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
                    pf86.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
                    local.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
                ],
            ),
            (
                "Firefox",
                vec![
                    pf.join(r"Mozilla Firefox\firefox.exe"),
                    pf86.join(r"Mozilla Firefox\firefox.exe"),
                    local.join(r"Mozilla Firefox\firefox.exe"),
                ],
            ),
        ]
    };

    #[cfg(not(windows))]
    let candidates: Vec<(&str, Vec<PathBuf>)> = {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let cfg = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        vec![
            (
                "Chrome",
                vec![
                    PathBuf::from("/usr/bin/google-chrome"),
                    PathBuf::from("/usr/bin/google-chrome-stable"),
                    PathBuf::from("/opt/google/chrome/chrome"),
                    PathBuf::from("/usr/bin/chromium"),
                    PathBuf::from("/usr/bin/chromium-browser"),
                    cfg.join("google-chrome").join("Local State"),
                    cfg.join("chromium").join("Local State"),
                ],
            ),
            (
                "Edge",
                vec![
                    PathBuf::from("/usr/bin/microsoft-edge"),
                    PathBuf::from("/usr/bin/microsoft-edge-stable"),
                    cfg.join("microsoft-edge").join("Local State"),
                ],
            ),
            (
                "Brave",
                vec![
                    PathBuf::from("/usr/bin/brave-browser"),
                    PathBuf::from("/usr/bin/brave-browser-stable"),
                    cfg.join("BraveSoftware")
                        .join("Brave-Browser")
                        .join("Local State"),
                ],
            ),
            (
                "Firefox",
                vec![
                    PathBuf::from("/usr/bin/firefox"),
                    home.join(".mozilla").join("firefox").join("profiles.ini"),
                ],
            ),
        ]
    };

    candidates
        .into_iter()
        .map(|(name, paths)| {
            let detected = paths.iter().any(|p| p.exists());
            BrowserInfo {
                name: name.into(),
                detected,
                status_label: if detected {
                    "Detected".into()
                } else {
                    "Not detected".into()
                },
            }
        })
        .collect()
}

/// Returns the shared managed sidecar directory matching `afflux-core`.
pub fn default_sidecar_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("io", "afflux", "afflux")
        .map(|p| p.data_local_dir().join("sidecars"))
}

const SIDECAR_LOCAL_MANIFEST_FILE: &str = "sidecar-manifest.json";

#[derive(Debug, Deserialize)]
struct LocalSidecarManifestView {
    #[serde(default)]
    entries: Vec<LocalSidecarEntryView>,
}

#[derive(Debug, Deserialize)]
struct LocalSidecarEntryView {
    kind: String,
    rel_path: String,
    sha256_hex: String,
}

/// Checks Afflux-managed sidecars in `managed_dir` against `sidecar-manifest.json`
/// (hashing file bytes via SHA-256) and checks known absolute OS `ffmpeg` paths.
/// OS-detected binaries are always labeled `"System (external)"` and NEVER
/// `"SHA-256 verified"`, which is reserved strictly for hash-verified managed files.
pub fn detect_sidecars_in(managed_dir: Option<&Path>) -> Vec<SidecarCheckInfo> {
    let local_manifest: Option<LocalSidecarManifestView> = managed_dir
        .and_then(|d| fs::read_to_string(d.join(SIDECAR_LOCAL_MANIFEST_FILE)).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let find_entry = |kind: &str| {
        local_manifest
            .as_ref()
            .and_then(|m| m.entries.iter().find(|e| e.kind == kind))
    };
    let system_ffmpeg = {
        #[cfg(windows)]
        let cands: &[&str] = &[
            r"C:\ffmpeg\bin\ffmpeg.exe",
            r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
            r"C:\Tools\ffmpeg\bin\ffmpeg.exe",
        ];
        #[cfg(not(windows))]
        let cands: &[&str] = &["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/bin/ffmpeg"];
        cands.iter().map(PathBuf::from).find(|p| p.is_file())
    };

    let managed_item = |kind: &str, name: &str, desc: &str, default_rel: &str| {
        let entry = find_entry(kind);
        let rel = entry
            .map(|e| e.rel_path.as_str())
            .filter(|r| crate::updater::is_safe_update_rel_path(r))
            .unwrap_or(default_rel);
        let full_path = managed_dir.map(|d| d.join(rel));
        let present = full_path.as_ref().is_some_and(|p| p.is_file());
        let (badge, managed_verified) = if !present {
            ("Not installed".into(), false)
        } else if let Some(ent) = entry {
            let ok = full_path
                .as_ref()
                .is_some_and(|p| crate::updater::verify_file_sha256(p, &ent.sha256_hex).is_ok());
            if ok {
                ("SHA-256 verified".into(), true)
            } else {
                ("Checksum mismatch".into(), false)
            }
        } else {
            ("Managed (unverified)".into(), false)
        };
        SidecarCheckInfo {
            name: name.into(),
            detail: if present {
                format!(
                    "Managed · {}",
                    full_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                )
            } else {
                desc.into()
            },
            badge,
            managed_verified,
            system_external: false,
        }
    };

    let ytdlp_rel = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    let qjs_rel = if cfg!(windows) { "qjs.exe" } else { "qjs" };
    let ffmpeg_rel = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let ffmpeg_managed = managed_item(
        "ffmpeg",
        "ffmpeg",
        "Optional · muxing & live recording",
        ffmpeg_rel,
    );
    let ffmpeg_item = if ffmpeg_managed.badge != "Not installed" {
        ffmpeg_managed
    } else if let Some(sys_path) = system_ffmpeg {
        SidecarCheckInfo {
            name: "ffmpeg".into(),
            detail: format!("Detected · {}", sys_path.display()),
            badge: "System (external)".into(),
            managed_verified: false,
            system_external: true,
        }
    } else {
        ffmpeg_managed
    };

    vec![
        managed_item("yt_dlp", "yt-dlp", "Optional · media extraction", ytdlp_rel),
        managed_item(
            "yt_dlp_ejs",
            "yt-dlp-ejs",
            "Managed · paired with yt-dlp",
            "yt.solver.lib.min.js",
        ),
        managed_item(
            "quick_js",
            "QuickJS",
            "Optional · JavaScript runtime",
            qjs_rel,
        ),
        ffmpeg_item,
    ]
}

pub fn detect_sidecars() -> Vec<SidecarCheckInfo> {
    let dir = default_sidecar_dir();
    detect_sidecars_in(dir.as_deref())
}

/// Verifies every binary and NMH manifest recorded in `install-manifest.json`.
pub fn verify_installation(paths: &InstallPaths) -> VerifyReport {
    let Some(m) = read_manifest(paths) else {
        return VerifyReport {
            installed: false,
            ok_count: 0,
            missing: vec![MANIFEST_FILE.into()],
            summary: "No installation manifest found.".into(),
        };
    };
    let mut ok_count = 0usize;
    let mut missing = Vec::new();
    for bin in &m.binaries {
        let p = paths.install_dir.join(bin);
        if p.is_file() {
            ok_count += 1;
        } else {
            missing.push(bin.clone());
        }
    }
    if let Some(self_bin) = &m.self_installer {
        let p = paths.install_dir.join(self_bin);
        if p.is_file() {
            ok_count += 1;
        } else {
            missing.push(self_bin.clone());
        }
    }
    for doc in &m.docs {
        let p = paths.install_dir.join(doc);
        if p.is_file() {
            ok_count += 1;
        } else {
            missing.push(doc.clone());
        }
    }
    for nmh in &m.nmh_manifests {
        let p = PathBuf::from(nmh);
        if p.is_file() {
            ok_count += 1;
        } else {
            missing.push(nmh.clone());
        }
    }
    let summary = if missing.is_empty() {
        format!("Verified {ok_count} installed file(s). Everything looks healthy.")
    } else {
        format!(
            "{} missing item(s) detected ({ok_count} present). Run Repair to restore.",
            missing.len()
        )
    };
    VerifyReport {
        installed: true,
        ok_count,
        missing,
        summary,
    }
}

/// Tracks replaced files (`.afflux-bak`) and newly created files so a failed
/// install rolls back cleanly to the prior working state.
struct RollbackGuard {
    backups: Vec<(PathBuf, PathBuf)>,
    created: Vec<PathBuf>,
    committed: bool,
}

impl RollbackGuard {
    fn new() -> Self {
        Self {
            backups: Vec::new(),
            created: Vec::new(),
            committed: false,
        }
    }

    fn record_copy(&mut self, src: &Path, dst: &Path) -> Result<(), String> {
        self.backup_or_track(dst)?;
        copy_atomic(src, dst)
    }

    fn record_write(&mut self, dst: &Path, contents: &[u8]) -> Result<(), String> {
        self.backup_or_track(dst)?;
        fs::write(dst, contents).map_err(|e| format!("write {}: {e}", dst.display()))
    }

    fn backup_or_track(&mut self, dst: &Path) -> Result<(), String> {
        if dst.is_file() {
            let bak = dst.with_extension("afflux-bak");
            fs::copy(dst, &bak).map_err(|e| format!("backup {}: {e}", dst.display()))?;
            self.backups.push((dst.to_path_buf(), bak));
        } else {
            self.created.push(dst.to_path_buf());
        }
        Ok(())
    }

    fn commit(&mut self) {
        self.committed = true;
        for (_, bak) in self.backups.drain(..) {
            let _ = fs::remove_file(&bak);
        }
    }
}

impl Drop for RollbackGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (dst, bak) in self.backups.drain(..).rev() {
            if bak.is_file() {
                let _ = fs::rename(&bak, &dst);
            }
        }
        for p in self.created.drain(..).rev() {
            let _ = fs::remove_file(&p);
        }
    }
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
                xdg_config
                    .join("BraveSoftware")
                    .join("Brave-Browser")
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

#[cfg(any(windows, test))]
pub fn build_gui_uninstall_command(installer_exe: &Path, install_dir: &Path) -> String {
    format!(
        "\"{}\" --uninstall-gui --install-dir \"{}\"",
        installer_exe.to_string_lossy(),
        install_dir.to_string_lossy()
    )
}

/// Best-effort bounded invocation of sibling `afflux-cli <arg>` without flashing a console.
fn run_cli_bounded(
    cli: &Path,
    arg: &str,
    timeout: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    let mut cmd = std::process::Command::new(cli);
    cmd.arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd.spawn() else {
        return None;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Best-effort graceful shutdown of a running `affluxd` using the sibling `afflux-cli`,
/// then polls `afflux-cli ping` until the IPC endpoint is gone so Windows releases `.exe`
/// file locks before update/repair/uninstall.
fn stop_running_daemon(install_dir: &Path) {
    let cli = install_dir.join(bin_filename("afflux-cli"));
    if !cli.is_file() {
        return;
    }
    let _ = run_cli_bounded(&cli, "shutdown", std::time::Duration::from_secs(5));
    // Confirm the IPC endpoint has stopped accepting connections (returns immediately if absent).
    let poll_deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        let alive = run_cli_bounded(&cli, "ping", std::time::Duration::from_secs(1))
            .is_some_and(|st| st.success());
        if !alive || std::time::Instant::now() >= poll_deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // Brief pause for Windows to release executable image locks after exit.
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(250));
}

/// Best-effort removal of `start` and up to `levels` ancestors, stopping at the
/// first directory that is missing or non-empty (`remove_dir` semantics).
fn prune_if_afflux_named(dir: &Path) {
    let is_afflux = dir.file_name().and_then(|s| s.to_str()).is_some_and(|n| {
        matches!(
            n.to_ascii_lowercase().as_str(),
            "afflux" | "nmh" | "chromium" | "firefox"
        )
    });
    if is_afflux {
        let _ = fs::remove_dir(dir);
    }
}

/// `%LOCALAPPDATA%\Afflux` — installer-owned NMH manifest tree (Windows only;
/// Linux manifests live inside each browser's own config dir).
#[cfg(windows)]
fn local_afflux_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|local| local.join("Afflux"))
}

/// Removes Afflux per-user app config/history/logs/sidecars (`ProjectDirs`) and
/// the installer NMH tree, then prunes only explicit Afflux-owned empty parent
/// skeletons (never shared OS config/data/home roots). Never touches Downloads.
fn purge_user_data_dirs(dry_run: bool, actions: &mut Vec<String>, failures: &mut Vec<String>) {
    let Some(proj) = directories::ProjectDirs::from("io", "afflux", "afflux") else {
        return;
    };
    let mut dirs = vec![
        proj.config_dir().to_path_buf(),
        proj.data_local_dir().to_path_buf(),
        proj.data_dir().to_path_buf(),
        proj.cache_dir().to_path_buf(),
        proj.config_local_dir().to_path_buf(),
    ];
    dirs.sort();
    dirs.dedup();
    for dir in &dirs {
        if !dir.exists() {
            continue;
        }
        actions.push(format!("Purge app data {}", dir.display()));
        if !dry_run && let Err(e) = fs::remove_dir_all(dir) {
            failures.push(format!("purge {}: {e}", dir.display()));
        }
    }
    #[cfg(windows)]
    if let Some(nmh_root) = local_afflux_dir()
        && nmh_root.exists()
    {
        actions.push(format!("Purge app data {}", nmh_root.display()));
        if !dry_run && let Err(e) = fs::remove_dir_all(&nmh_root) {
            failures.push(format!("purge {}: {e}", nmh_root.display()));
        }
    }
    // Prune only `…\afflux` skeleton dirs — strictly guarded by name so we can
    // never touch shared `~/.config`, `~/.local`, `%APPDATA%`, or `HOME`.
    if !dry_run {
        for base in [
            proj.config_dir(),
            proj.data_local_dir(),
            proj.data_dir(),
            proj.cache_dir(),
            proj.config_local_dir(),
        ] {
            if let Some(p) = base.parent()
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("afflux"))
            {
                prune_if_afflux_named(p);
            }
        }
    }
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
        if prev_manifest.is_some() {
            stop_running_daemon(&paths.install_dir);
        }
        fs::create_dir_all(&paths.install_dir)
            .map_err(|e| format!("create {}: {e}", paths.install_dir.display()))?;
    }

    let mut rollback = RollbackGuard::new();

    for (fname, src) in sources {
        let dst = paths.install_dir.join(&fname);
        actions.push(format!("Install {} -> {}", fname, dst.display()));
        if !opts.dry_run {
            rollback.record_copy(&src, &dst)?;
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
    // Prefer the lean standalone installer from the extracted bundle over the packed self-extractor.
    let candidate_self = {
        let bundled = opts.source_dir.join(&self_bin_name);
        if bundled.is_file() {
            Some(bundled)
        } else {
            std::env::current_exe().ok().filter(|p| p.is_file())
        }
    };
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
                rollback.record_copy(&src_self, &durable_installer)?;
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
                rollback.record_copy(&src, &dst)?;
            }
            installed_docs.push((*doc).to_string());
        }
    }

    let nmh_bin = paths.install_dir.join(bin_filename("afflux-nmh"));
    let any_chromium = opts.nmh_chrome || opts.nmh_edge || opts.nmh_brave;
    if opts.register_nmh && (any_chromium || opts.nmh_firefox) {
        let chromium_json = build_nmh_json(&nmh_bin, false)?;
        let firefox_json = build_nmh_json(&nmh_bin, true)?;
        if any_chromium {
            for dir in &paths.nmh_chromium_dirs {
                // On Windows, `paths.nmh_chromium_dirs` holds one shared dir
                // (`%LOCALAPPDATA%\Afflux\nmh\chromium`) used by Chrome/Edge/Brave.
                // On Linux, match only the browser folder name immediately above
                // `NativeMessagingHosts`, never arbitrary username substrings.
                #[cfg(windows)]
                let wanted = any_chromium;
                #[cfg(not(windows))]
                let wanted = match dir
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|s| s.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("brave-browser") => opts.nmh_brave,
                    Some("microsoft-edge") => opts.nmh_edge,
                    Some("google-chrome") | Some("chromium") => opts.nmh_chrome,
                    _ => true,
                };
                if !wanted {
                    continue;
                }
                let target = dir.join(format!("{NMH_HOST_NAME}.json"));
                actions.push(format!("Write Chromium NMH manifest {}", target.display()));
                if !opts.dry_run {
                    fs::create_dir_all(dir)
                        .map_err(|e| format!("create {}: {e}", dir.display()))?;
                    rollback.record_write(&target, chromium_json.as_bytes())?;
                    #[cfg(windows)]
                    if paths.apply_os_registry {
                        register_win_nmh_keys_selected(
                            &target,
                            opts.nmh_chrome,
                            opts.nmh_edge,
                            opts.nmh_brave,
                            false,
                        )?;
                    }
                }
                nmh_manifests.push(target.to_string_lossy().into_owned());
            }
        }
        if opts.nmh_firefox {
            for dir in &paths.nmh_firefox_dirs {
                let target = dir.join(format!("{NMH_HOST_NAME}.json"));
                actions.push(format!("Write Firefox NMH manifest {}", target.display()));
                if !opts.dry_run {
                    fs::create_dir_all(dir)
                        .map_err(|e| format!("create {}: {e}", dir.display()))?;
                    rollback.record_write(&target, firefox_json.as_bytes())?;
                    #[cfg(windows)]
                    if paths.apply_os_registry {
                        register_win_nmh_keys_selected(&target, false, false, false, true)?;
                    }
                }
                nmh_manifests.push(target.to_string_lossy().into_owned());
            }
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
        for old_nmh in &prev.nmh_manifests {
            let still_active = nmh_manifests.iter().any(|cur| cur == old_nmh);
            if !still_active {
                let p = PathBuf::from(old_nmh);
                if is_owned_nmh_manifest(paths, &p) && p.exists() {
                    actions.push(format!("Remove disabled NMH manifest {}", p.display()));
                    if !opts.dry_run {
                        fs::remove_file(&p)
                            .map_err(|e| format!("remove old NMH {}: {e}", p.display()))?;
                    }
                }
            }
        }
        #[cfg(windows)]
        if paths.apply_os_registry && !opts.dry_run {
            let errs = remove_win_deselected_nmh_keys_if_owned(
                paths,
                &prev.nmh_manifests,
                opts.register_nmh && opts.nmh_chrome,
                opts.register_nmh && opts.nmh_edge,
                opts.register_nmh && opts.nmh_brave,
                opts.register_nmh && opts.nmh_firefox,
            );
            if !errs.is_empty() {
                return Err(format!(
                    "failed removing old NMH registry keys: {}",
                    errs.join("; ")
                ));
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

    let prev_cli_path_added = prev_manifest.as_ref().is_some_and(|p| p.cli_path_added);
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cli_path_added = prev_cli_path_added;
    #[cfg(windows)]
    if paths.apply_os_registry {
        if opts.add_cli_to_path {
            actions.push(format!(
                "Ensure {} is on per-user PATH",
                paths.install_dir.display()
            ));
            if !opts.dry_run {
                let inserted = set_win_user_path_entry(&paths.install_dir, true)?;
                cli_path_added = prev_cli_path_added || inserted;
            }
        } else if prev_cli_path_added {
            // Preserve ownership so a later uninstall cleans up Afflux's own entry.
            cli_path_added = true;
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
        cli_path_added,
    };

    let manifest_path = paths.install_dir.join(MANIFEST_FILE);
    actions.push(format!("Write manifest {}", manifest_path.display()));
    if !opts.dry_run {
        use std::io::Write;
        let json = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        let tmp_path = manifest_path.with_extension("json.tmp");
        let mut f = fs::File::create(&tmp_path)
            .map_err(|e| format!("create {}: {e}", tmp_path.display()))?;
        f.write_all(json.as_bytes())
            .and_then(|()| f.sync_data())
            .map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                format!("write {}: {e}", tmp_path.display())
            })?;
        drop(f);
        fs::rename(&tmp_path, &manifest_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("replace {}: {e}", manifest_path.display())
        })?;
        rollback.commit();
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

#[cfg(test)]
pub fn uninstall(paths: &InstallPaths, dry_run: bool) -> Result<OpReport, String> {
    uninstall_with_options(paths, dry_run, false)
}

pub fn uninstall_with_options(
    paths: &InstallPaths,
    dry_run: bool,
    purge_data: bool,
) -> Result<OpReport, String> {
    if !dry_run {
        stop_running_daemon(&paths.install_dir);
    }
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
    let mut removed_nmh_dirs: Vec<PathBuf> = Vec::new();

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
                if !dry_run {
                    if let Err(e) = fs::remove_file(&p) {
                        failures.push(format!("remove NMH manifest {}: {e}", p.display()));
                        remaining_nmh.push(nmh.clone());
                    } else if let Some(parent) = p.parent() {
                        removed_nmh_dirs.push(parent.to_path_buf());
                    }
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
        } else if let Some(auto_path) = &paths.autostart_file
            && auto_path.is_file()
            && let Ok(content) = fs::read_to_string(auto_path)
            && content.lines().any(|l| {
                l.starts_with("Exec=") && l.contains(paths.install_dir.to_string_lossy().as_ref())
            })
        {
            // Clean up a Linux autostart entry created by the desktop toggle when
            // it points into this install dir (mirrors Windows Run cleanup).
            actions.push(format!("Remove autostart {}", auto_path.display()));
            if !dry_run && let Err(e) = fs::remove_file(auto_path) {
                failures.push(format!("remove autostart {}: {e}", auto_path.display()));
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

    // Prune only installer-owned Windows NMH skeleton dirs (`chromium`/`firefox`,
    // `nmh`, `Afflux`) after removing an owned manifest inside them. Never climb
    // into shared browser or OS configuration directories on Linux.
    #[cfg(windows)]
    if !dry_run {
        for dir in &removed_nmh_dirs {
            prune_if_afflux_named(dir);
            if let Some(p1) = dir.parent() {
                prune_if_afflux_named(p1);
                if let Some(p2) = p1.parent() {
                    prune_if_afflux_named(p2);
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = &removed_nmh_dirs;

    #[cfg(windows)]
    if paths.apply_os_registry
        && let Some(m) = &manifest
    {
        actions.push("Remove owned HKCU NMH, autostart, and Uninstall registry entries".into());
        if !dry_run {
            let reg_errors = remove_win_registry_entries_if_owned(paths, m);
            failures.extend(reg_errors);
            if m.cli_path_added
                && let Err(e) = set_win_user_path_entry(&paths.install_dir, false)
            {
                failures.push(format!("remove PATH entry: {e}"));
            }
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
    if purge_data {
        let mut purge_failures = Vec::new();
        purge_user_data_dirs(dry_run, &mut actions, &mut purge_failures);
        if !purge_failures.is_empty() {
            return Err(format!(
                "Afflux was uninstalled, but purging app data failed ({} error(s)):\n- {}",
                purge_failures.len(),
                purge_failures.join("\n- ")
            ));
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
    let data_note = if purge_data {
        "Your Downloads folder was kept intact; app config, history, logs, and managed sidecars were removed."
    } else {
        "Your downloads and history were kept intact."
    };
    Ok(OpReport {
        summary: format!("{verb} ({} actions). {data_note}", actions.len()),
        actions,
    })
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn win_system_exe(rel: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join(rel)
}

#[cfg(windows)]
fn run_reg(args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let status = std::process::Command::new(win_system_exe("reg.exe"))
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("failed to invoke reg.exe: {e}"))?;
    if !status.success() {
        return Err(format!("reg.exe failed with status {status}"));
    }
    Ok(())
}

#[cfg(windows)]
fn register_win_nmh_keys_selected(
    manifest_path: &Path,
    chrome: bool,
    edge: bool,
    brave: bool,
    firefox: bool,
) -> Result<(), String> {
    let abs = fs::canonicalize(manifest_path).unwrap_or_else(|_| manifest_path.to_path_buf());
    let abs_str = abs.to_string_lossy();
    let mut roots: Vec<&str> = Vec::new();
    if chrome {
        roots.push(r"HKCU\Software\Google\Chrome\NativeMessagingHosts");
    }
    if edge {
        roots.push(r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts");
    }
    if brave {
        roots.push(r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts");
    }
    if firefox {
        roots.push(r"HKCU\Software\Mozilla\NativeMessagingHosts");
    }
    for root in roots {
        let key = format!(r"{root}\{NMH_HOST_NAME}");
        run_reg(&["add", &key, "/ve", "/t", "REG_SZ", "/d", &abs_str, "/f"])?;
    }
    Ok(())
}

/// Updates `HKCU\Environment\Path` preserving `REG_EXPAND_SZ` and `%VAR%` entries,
/// and notifies Windows Explorer via `WM_SETTINGCHANGE`.
/// Returns `Ok(true)` only when this call actually inserted or removed `dir`.
#[cfg(windows)]
fn set_win_user_path_entry(dir: &Path, add: bool) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;
    let dir_str = dir.to_string_lossy().to_string();
    let script = if add {
        r#"
$target = $env:AFFLUX_PATH_ENTRY
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
if (-not $key) { exit 2 }
$raw = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
if ($key.GetValueNames() -contains 'Path') { $kind = $key.GetValueKind('Path') }
$parts = @()
if ($raw) { $parts = $raw -split ';' | Where-Object { $_ -ne '' } }
if ($parts | Where-Object { $_.TrimEnd('\') -ieq $target.TrimEnd('\') }) {
    $key.Close()
    Write-Output 'UNCHANGED'
    exit 0
}
$parts += $target
$key.SetValue('Path', ($parts -join ';'), $kind)
$key.Close()
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class EnvBcast { [DllImport("user32.dll", CharSet=CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr h, uint m, UIntPtr w, string l, uint f, uint t, out UIntPtr r); }'
$r = [UIntPtr]::Zero
[void][EnvBcast]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 2, 2000, [ref]$r)
Write-Output 'CHANGED'
"#
    } else {
        r#"
$target = $env:AFFLUX_PATH_ENTRY
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
if (-not $key) { exit 2 }
if (-not ($key.GetValueNames() -contains 'Path')) {
    $key.Close()
    Write-Output 'UNCHANGED'
    exit 0
}
$raw = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$kind = $key.GetValueKind('Path')
$parts = @()
if ($raw) { $parts = $raw -split ';' | Where-Object { $_ -ne '' } }
$next = @($parts | Where-Object { $_.TrimEnd('\') -ine $target.TrimEnd('\') })
if ($next.Count -eq $parts.Count) {
    $key.Close()
    Write-Output 'UNCHANGED'
    exit 0
}
$key.SetValue('Path', ($next -join ';'), $kind)
$key.Close()
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class EnvBcast { [DllImport("user32.dll", CharSet=CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr h, uint m, UIntPtr w, string l, uint f, uint t, out UIntPtr r); }'
$r = [UIntPtr]::Zero
[void][EnvBcast]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, 'Environment', 2, 2000, [ref]$r)
Write-Output 'CHANGED'
"#
    };
    let out = std::process::Command::new(win_system_exe(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("AFFLUX_PATH_ENTRY", &dir_str)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to update user PATH: {e}"))?;
    if !out.status.success() {
        return Err(format!("PATH update exited with {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim() == "CHANGED")
}

/// Zero-dependency native OS folder picker (no console flash on Windows).
pub fn pick_folder_dialog(initial_dir: &str) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.FolderBrowserDialog
$dlg.Description = 'Select Afflux install folder'
$dlg.ShowNewFolderButton = $true
if ($env:AFFLUX_PICK_INITIAL_DIR -and (Test-Path $env:AFFLUX_PICK_INITIAL_DIR)) {
    $dlg.SelectedPath = $env:AFFLUX_PICK_INITIAL_DIR
}
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    [Console]::Out.Write($dlg.SelectedPath)
}
"#;
        let out =
            std::process::Command::new(win_system_exe(r"WindowsPowerShell\v1.0\powershell.exe"))
                .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
                .env("AFFLUX_PICK_INITIAL_DIR", initial_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
    #[cfg(not(windows))]
    {
        if let Ok(out) = std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                "--title=Select Afflux install folder",
            ])
            .output()
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        if let Ok(out) = std::process::Command::new("kdialog")
            .args(["--getexistingdirectory", initial_dir])
            .output()
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }
}

/// Returns `(label, free_gib, total_gib, used_ratio)` for the drive containing `path`.
pub fn disk_space_info(path: &Path) -> Option<(String, f32, f32, f32)> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let s = path.to_string_lossy();
        let drive = s.chars().next()?.to_ascii_uppercase();
        if !drive.is_ascii_alphabetic() {
            return None;
        }
        let script = format!(
            "$d = Get-PSDrive -Name '{}' -ErrorAction SilentlyContinue; if ($d) {{ \"{{0}}|{{1}}\" -f $d.Free, ($d.Free + $d.Used) }}",
            drive
        );
        let out =
            std::process::Command::new(win_system_exe(r"WindowsPowerShell\v1.0\powershell.exe"))
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .ok()?;
        let txt = String::from_utf8_lossy(&out.stdout);
        let (free_s, total_s) = txt.trim().split_once('|')?;
        let free = free_s.parse::<f64>().ok()?;
        let total = total_s.parse::<f64>().ok()?;
        if total <= 0.0 {
            return None;
        }
        let gib = 1024.0 * 1024.0 * 1024.0;
        let used = ((total - free) / total).clamp(0.0, 1.0) as f32;
        Some((
            format!("{drive}:"),
            (free / gib) as f32,
            (total / gib) as f32,
            used,
        ))
    }
    #[cfg(not(windows))]
    {
        let probe = if path.exists() {
            path
        } else {
            path.parent().unwrap_or_else(|| Path::new("/"))
        };
        let out = std::process::Command::new("df")
            .args(["-B1", "--output=avail,size"])
            .arg(probe)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let txt = String::from_utf8_lossy(&out.stdout);
        let line = txt.lines().nth(1)?;
        let mut cols = line.split_whitespace();
        let free = cols.next()?.parse::<f64>().ok()?;
        let total = cols.next()?.parse::<f64>().ok()?;
        if total <= 0.0 {
            return None;
        }
        let gib = 1024.0 * 1024.0 * 1024.0;
        let used = ((total - free) / total).clamp(0.0, 1.0) as f32;
        Some(("/".into(), (free / gib) as f32, (total / gib) as f32, used))
    }
}

/// Opens a folder or URL in the default desktop handler (no shell injection).
pub fn open_target(target: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new(win_system_exe("explorer.exe"))
            .arg(target)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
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
    let gui_uninstall_cmd = build_gui_uninstall_command(installer_exe, install_dir);
    let quiet_uninstall_cmd = build_uninstall_command(installer_exe, install_dir);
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
        &gui_uninstall_cmd,
        "/f",
    ])?;
    run_reg(&[
        "add",
        key,
        "/v",
        "QuietUninstallString",
        "/t",
        "REG_SZ",
        "/d",
        &quiet_uninstall_cmd,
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
    let out = std::process::Command::new(win_system_exe("reg.exe"))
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
    let out = std::process::Command::new(win_system_exe("reg.exe"))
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
    remove_win_deselected_nmh_keys_if_owned(paths, owned_manifests, false, false, false, false)
}

#[cfg(windows)]
fn remove_win_deselected_nmh_keys_if_owned(
    paths: &InstallPaths,
    owned_manifests: &[String],
    keep_chrome: bool,
    keep_edge: bool,
    keep_brave: bool,
    keep_firefox: bool,
) -> Vec<String> {
    let mut errors = Vec::new();
    let owned_lower: Vec<String> = owned_manifests
        .iter()
        .filter(|m| is_owned_nmh_manifest(paths, Path::new(m)))
        .map(|m| m.to_ascii_lowercase())
        .collect();
    for (keep, key) in [
        (
            keep_chrome,
            format!(r"HKCU\Software\Google\Chrome\NativeMessagingHosts\{NMH_HOST_NAME}"),
        ),
        (
            keep_edge,
            format!(r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\{NMH_HOST_NAME}"),
        ),
        (
            keep_brave,
            format!(
                r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\{NMH_HOST_NAME}"
            ),
        ),
        (
            keep_firefox,
            format!(r"HKCU\Software\Mozilla\NativeMessagingHosts\{NMH_HOST_NAME}"),
        ),
    ] {
        if keep {
            continue;
        }
        let Some(current) = query_reg_value(&key, "/ve") else {
            continue;
        };
        let strip_verbatim = |s: &str| s.strip_prefix(r"\\?\").unwrap_or(s).to_string();
        let cur_norm = strip_verbatim(
            &fs::canonicalize(&current)
                .unwrap_or_else(|_| PathBuf::from(&current))
                .to_string_lossy()
                .to_ascii_lowercase(),
        );
        let matches = owned_lower.iter().any(|o| {
            let o_norm = strip_verbatim(
                &fs::canonicalize(o)
                    .unwrap_or_else(|_| PathBuf::from(o))
                    .to_string_lossy()
                    .to_ascii_lowercase(),
            );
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
    // The uninstaller exe is still locked while this process (and, in GUI mode,
    // the wizard window showing the done screen) is alive, so deletion must
    // retry until exit unlocks the image. Paths go through env vars, never
    // command-line literals: Rust's arg quoting escapes embedded quotes as
    // `\"`, which cmd then treats as part of the filename (the old scheduled
    // `del \"...\"` therefore never matched a real file).
    let script = r"
for ($i = 0; $i -lt 60; $i++) {
    Remove-Item -LiteralPath $env:AFFLUX_SELF_EXE -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $env:AFFLUX_INSTALL_DIR -Force -ErrorAction SilentlyContinue
    if (!(Test-Path -LiteralPath $env:AFFLUX_INSTALL_DIR)) { break }
    Start-Sleep -Seconds 1
}
";
    let _ = std::process::Command::new(win_system_exe(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("AFFLUX_SELF_EXE", self_exe)
        .env("AFFLUX_INSTALL_DIR", install_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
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
    let status =
        std::process::Command::new(win_system_exe(r"WindowsPowerShell\v1.0\powershell.exe"))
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

        let nmh_chrome_dir = tmp.path().join("Afflux").join("nmh").join("chromium");
        let nmh_firefox_dir = tmp.path().join("Afflux").join("nmh").join("firefox");
        let paths = InstallPaths {
            install_dir: install_dir.clone(),
            local_bin_dir: None,
            nmh_chromium_dirs: vec![nmh_chrome_dir.clone()],
            nmh_firefox_dirs: vec![nmh_firefox_dir.clone()],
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
                ..Default::default()
            },
        )
        .expect("install should succeed");
        assert!(!report.actions.is_empty());
        assert!(is_installed(&paths));
        assert!(install_dir.join(bin_filename("affluxd")).is_file());
        assert!(install_dir.join("LICENSE").is_file());

        let chrome_json: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(nmh_chrome_dir.join(format!("{NMH_HOST_NAME}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            chrome_json["allowed_origins"][0],
            format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/")
        );

        let ff_json: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(nmh_firefox_dir.join(format!("{NMH_HOST_NAME}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(ff_json["allowed_extensions"][0], FIREFOX_EXTENSION_ID);

        let un = uninstall(&paths, false).expect("uninstall should succeed");
        assert!(!un.actions.is_empty());
        assert!(!is_installed(&paths));
        assert!(!install_dir.join(bin_filename("affluxd")).exists());
        #[cfg(windows)]
        assert!(
            !tmp.path().join("Afflux").exists(),
            "empty Afflux NMH skeleton must be pruned on Windows uninstall"
        );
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
                ..Default::default()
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
        let gui_cmd = build_gui_uninstall_command(
            Path::new(r"C:\Users\Me\AppData\Local\Programs\Afflux\afflux-installer.exe"),
            Path::new(r"C:\Custom Path\Afflux"),
        );
        assert!(gui_cmd.contains(r#"--install-dir "C:\Custom Path\Afflux""#));
        assert!(gui_cmd.contains("--uninstall-gui"));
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
                ..Default::default()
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
                ..Default::default()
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
            cli_path_added: false,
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

    #[test]
    fn rollback_guard_restores_backup_and_removes_created_file() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("existing.bin");
        let fresh = tmp.path().join("fresh.bin");
        let src = tmp.path().join("src.bin");
        fs::write(&existing, b"old").unwrap();
        fs::write(&src, b"new").unwrap();
        {
            let mut rg = RollbackGuard::new();
            rg.record_copy(&src, &existing).unwrap();
            rg.record_copy(&src, &fresh).unwrap();
            assert_eq!(fs::read(&existing).unwrap(), b"new");
            assert!(fresh.is_file());
            // Dropped without commit -> rollback!
        }
        assert_eq!(fs::read(&existing).unwrap(), b"old");
        assert!(!fresh.exists());
    }

    #[test]
    fn verify_installation_reports_missing_items() {
        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("app");
        fs::create_dir_all(&install_dir).unwrap();
        let ok_bin = install_dir.join(bin_filename("affluxd"));
        fs::write(&ok_bin, b"ok").unwrap();
        let m = InstallManifest {
            version: "0.3.0".into(),
            install_dir: install_dir.to_string_lossy().into_owned(),
            binaries: vec![bin_filename("affluxd"), bin_filename("afflux-desktop")],
            docs: vec![],
            self_installer: None,
            nmh_manifests: vec![],
            autostart_file: None,
            shortcut_path: None,
            local_bin_links: vec![],
            registry_registered: false,
            cli_path_added: false,
        };
        fs::write(
            install_dir.join(MANIFEST_FILE),
            serde_json::to_string_pretty(&m).unwrap(),
        )
        .unwrap();
        let paths = InstallPaths {
            install_dir,
            local_bin_dir: None,
            nmh_chromium_dirs: vec![],
            nmh_firefox_dirs: vec![],
            autostart_file: None,
            shortcut_path: None,
            apply_os_registry: false,
        };
        let rep = verify_installation(&paths);
        assert!(rep.installed);
        assert_eq!(rep.ok_count, 1);
        assert_eq!(rep.missing, vec![bin_filename("afflux-desktop")]);
    }

    #[test]
    fn detect_sidecars_never_marks_external_ffmpeg_as_verified() {
        for item in detect_sidecars() {
            if item.system_external {
                assert_eq!(item.badge, "System (external)");
                assert!(!item.managed_verified);
            }
        }
    }

    #[test]
    fn detect_sidecars_hashes_managed_files_and_flags_tampering() {
        use sha2::{Digest, Sha256};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let ejs_bytes = b"/* solver */";
        let ejs_hash: String = Sha256::digest(ejs_bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let qjs_name = if cfg!(windows) { "qjs.exe" } else { "qjs" };
        fs::write(dir.join("yt.solver.lib.min.js"), ejs_bytes).unwrap();
        fs::write(dir.join(qjs_name), b"tampered").unwrap();
        let manifest = serde_json::json!({
            "bundle_version": "1",
            "yt_dlp_pair_tag": "test",
            "entries": [
                {
                    "kind": "yt_dlp_ejs",
                    "version": "0.9.0",
                    "rel_path": "yt.solver.lib.min.js",
                    "sha256_hex": ejs_hash,
                },
                {
                    "kind": "quick_js",
                    "version": "0.19.0",
                    "rel_path": qjs_name,
                    "sha256_hex": "0".repeat(64),
                }
            ]
        });
        fs::write(
            dir.join(SIDECAR_LOCAL_MANIFEST_FILE),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        let items = detect_sidecars_in(Some(dir));
        let ejs = items.iter().find(|i| i.name == "yt-dlp-ejs").unwrap();
        assert_eq!(ejs.badge, "SHA-256 verified");
        assert!(ejs.managed_verified);
        let qjs = items.iter().find(|i| i.name == "QuickJS").unwrap();
        assert_eq!(qjs.badge, "Checksum mismatch");
        assert!(!qjs.managed_verified);
    }

    #[test]
    fn rollback_guard_restores_written_integration_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let nmh = tmp.path().join("io.afflux.nmh.json");
        fs::write(&nmh, b"old-nmh").unwrap();
        let created = tmp.path().join("new-nmh.json");
        {
            let mut rg = RollbackGuard::new();
            rg.record_write(&nmh, b"new-nmh").unwrap();
            rg.record_write(&created, b"created").unwrap();
        }
        assert_eq!(fs::read(&nmh).unwrap(), b"old-nmh");
        assert!(!created.exists());
    }
}
