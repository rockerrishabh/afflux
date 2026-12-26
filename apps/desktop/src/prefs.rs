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
