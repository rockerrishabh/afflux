use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UiPrefs {
    pub(crate) dark_mode: bool,
    #[serde(default)]
    pub(crate) theme_mode: String,
    #[serde(default)]
    pub(crate) compact_mode: bool,
    #[serde(default = "default_true")]
    pub(crate) show_details: bool,
    #[serde(default)]
    pub(crate) external_archive_tool_path: String,
    #[serde(default = "default_true")]
    pub(crate) keep_original_archive: bool,
    #[serde(default)]
    pub(crate) minimize_to_tray: bool,
    #[serde(default)]
    pub(crate) launch_on_login: bool,
}

pub(crate) fn default_true() -> bool {
    true
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            dark_mode: true,
            theme_mode: "dark".into(),
            compact_mode: false,
            show_details: true,
            external_archive_tool_path: String::new(),
            keep_original_archive: true,
            minimize_to_tray: false,
            launch_on_login: false,
        }
    }
}

pub(crate) fn normalize_theme_mode(raw: &str, dark_fallback: bool) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dark" => "dark".into(),
        "amoled" => "amoled".into(),
        "light" => "light".into(),
        _ => {
            if dark_fallback {
                "dark".into()
            } else {
                "light".into()
            }
        }
    }
}

pub(crate) fn prefs_path() -> PathBuf {
    ProjectDirs::from("io", "afflux", "afflux")
        .map(|p| p.config_dir().join("ui-prefs.json"))
        .unwrap_or_else(|| std::env::temp_dir().join("afflux-ui-prefs.json"))
}

pub(crate) fn load_prefs() -> UiPrefs {
    fs::read_to_string(prefs_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(crate) fn save_prefs(prefs: &UiPrefs) {
    let path = prefs_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(prefs) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

#[cfg(windows)]
fn win_system_exe(rel: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join(rel)
}

/// Zero-dependency native OS folder picker (no console flash on Windows).
pub(crate) fn pick_folder_dialog(initial_dir: &str) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.FolderBrowserDialog
$dlg.Description = 'Select download folder'
$dlg.ShowNewFolderButton = $true
if ($env:AFFLUX_PICK_INITIAL_DIR -and (Test-Path $env:AFFLUX_PICK_INITIAL_DIR)) {
    $dlg.SelectedPath = $env:AFFLUX_PICK_INITIAL_DIR
}
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    [Console]::Out.Write($dlg.SelectedPath)
}
"#;
        let ps = win_system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
        let out = std::process::Command::new(ps)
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
                "--title=Select download folder",
            ])
            .env("GTK_THEME", "Adwaita:dark")
            .arg(format!("--filename={}/", initial_dir.trim_end_matches('/')))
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

/// Checks whether login autostart for `afflux-tray` is currently registered with the OS.
pub(crate) fn is_launch_on_login_enabled() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let reg = win_system_exe("reg.exe");
        std::process::Command::new(reg)
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "AffluxTray",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .is_ok_and(|st| st.success())
    }
    #[cfg(not(windows))]
    {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return false;
        };
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        xdg.join("autostart").join("afflux-tray.desktop").is_file()
    }
}

/// Registers or removes per-user login autostart for `afflux-tray` (no elevation required).
pub(crate) fn set_launch_on_login(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let reg = win_system_exe("reg.exe");
        if enabled {
            let tray_exe = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("afflux-tray.exe")))
                .filter(|p| p.is_file())
                .ok_or_else(|| "afflux-tray.exe not found beside afflux-desktop.exe".to_string())?;
            let val = format!("\"{}\"", tray_exe.to_string_lossy());
            let status = std::process::Command::new(reg)
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "AffluxTray",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &val,
                    "/f",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .map_err(|e| format!("failed to invoke reg.exe: {e}"))?;
            if !status.success() {
                return Err(format!("reg.exe add exited with {status}"));
            }
        } else {
            // Treat absent entry as success; surface real failures so the toggle reverts.
            if !is_launch_on_login_enabled() {
                return Ok(());
            }
            let status = std::process::Command::new(reg)
                .args([
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "AffluxTray",
                    "/f",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .map_err(|e| format!("failed to invoke reg.exe: {e}"))?;
            if !status.success() {
                return Err(format!("reg.exe delete exited with {status}"));
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "HOME not set".to_string())?;
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let entry = xdg.join("autostart").join("afflux-tray.desktop");
        if enabled {
            let tray = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("afflux-tray")))
                .filter(|p| p.is_file())
                .ok_or_else(|| "afflux-tray not found beside afflux-desktop".to_string())?;
            if let Some(parent) = entry.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let body = format!(
                "[Desktop Entry]\nType=Application\nName=Afflux Tray\nExec=\"{}\"\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
                tray.to_string_lossy()
            );
            fs::write(&entry, body).map_err(|e| e.to_string())?;
        } else if let Err(e) = fs::remove_file(&entry)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("remove {}: {e}", entry.display()));
        }
        Ok(())
    }
}

/// Writes a redacted diagnostics report to the user's Downloads/data folder (never includes secrets).
pub(crate) fn export_diagnostics_file(report: &str) -> Result<PathBuf, String> {
    let base = directories::UserDirs::new()
        .and_then(|u| u.download_dir().map(|d| d.to_path_buf()))
        .or_else(|| {
            ProjectDirs::from("io", "afflux", "afflux").map(|p| p.data_local_dir().to_path_buf())
        })
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).map_err(|e| format!("create {}: {e}", base.display()))?;
    let path = base.join("afflux-diagnostics.txt");
    fs::write(&path, report).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}
