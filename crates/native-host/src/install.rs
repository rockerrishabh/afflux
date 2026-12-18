use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const NATIVE_HOST_NAME: &str = "dev.afflux.host";
pub const DEFAULT_FIREFOX_EXTENSION_ID: &str = "{c7f8f82a-7b8e-4e43-9b14-31b7d39f4c01}";
pub const DEFAULT_CHROMIUM_PUBLIC_KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAz7oEz9AVD3nmIEijRjVnIO0uq9cM6oxnljx4xudF7s0s3p9rT/3oXuVOY8Al+obHiLr7X6l9afIiUHEprKrYebdZ606pxZQY2jW2q4Jjh6PIq3ksuC8CkUJNw6uzAbIwVG/E4jqxpZy2PcGGW7ky62EzDBv+c0DInr809r63eBKdn7pjhWNGD/x6dhYpIc1E2TK1uQtM5o025k93cSSVIcbA8U19o3STCgX0mnh+EjljtNUdySUHFjl8y9eqRynFHSkVvT2dqYCXM9dTth0/T7UwDYavCy2NwxnRssjs3hjq1gKc11gSOJvGhcY4iQbVUX9KPmI/Bo2b02FT8VMRrwIDAQAB";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserTarget {
    All,
    Chromium,
    Firefox,
}

#[derive(Debug, Clone)]
pub struct InstallReport {
    pub host_executable: PathBuf,
    pub chromium_extension_id: Option<String>,
    pub firefox_extension_id: Option<String>,
    pub written_manifests: Vec<PathBuf>,
    pub registered_targets: Vec<String>,
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 byte: {}", b as char)),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

/// Derives the deterministic 32-character Chromium extension ID from a base64
/// DER public key (`manifest.json` `"key"` field).
pub fn derive_chromium_extension_id(public_key_b64: &str) -> Result<String, String> {
    let der = decode_base64(public_key_b64)?;
    let hash = Sha256::digest(&der);
    let mut id = String::with_capacity(32);
    for byte in &hash[..16] {
        id.push((b'a' + (byte >> 4)) as char);
        id.push((b'a' + (byte & 0x0f)) as char);
    }
    Ok(id)
}

pub fn build_chromium_manifest(host_exe: &Path, extension_id: &str) -> String {
    let obj = json!({
        "name": NATIVE_HOST_NAME,
        "description": "Afflux native messaging host",
        "path": host_exe.display().to_string(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{extension_id}/")],
    });
    serde_json::to_string_pretty(&obj).expect("static JSON value serializes")
}

pub fn build_firefox_manifest(host_exe: &Path, extension_id: &str) -> String {
    let obj = json!({
        "name": NATIVE_HOST_NAME,
        "description": "Afflux native messaging host",
        "path": host_exe.display().to_string(),
        "type": "stdio",
        "allowed_extensions": [extension_id],
    });
    serde_json::to_string_pretty(&obj).expect("static JSON value serializes")
}

pub fn install_native_host(
    host_exe: &Path,
    data_dir: &Path,
    target: BrowserTarget,
    chromium_id_override: Option<&str>,
    firefox_id_override: Option<&str>,
) -> Result<InstallReport, String> {
    let host_exe = fs::canonicalize(host_exe).map_err(|e| {
        format!(
            "native host binary not found at {}: {e}",
            host_exe.display()
        )
    })?;
    if !host_exe.is_file() {
        return Err(format!("not a file: {}", host_exe.display()));
    }

    let do_chromium = matches!(target, BrowserTarget::All | BrowserTarget::Chromium);
    let do_firefox = matches!(target, BrowserTarget::All | BrowserTarget::Firefox);

    let chromium_id = if do_chromium {
        Some(match chromium_id_override {
            Some(id) => id.to_owned(),
            None => derive_chromium_extension_id(DEFAULT_CHROMIUM_PUBLIC_KEY)?,
        })
    } else {
        None
    };
    let firefox_id = if do_firefox {
        Some(
            firefox_id_override
                .unwrap_or(DEFAULT_FIREFOX_EXTENSION_ID)
                .to_owned(),
        )
    } else {
        None
    };

    let mut written_manifests = Vec::new();
    let mut registered_targets = Vec::new();

    #[cfg(windows)]
    {
        let out_dir = data_dir.join("native-host");
        fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
        if let Some(ref cid) = chromium_id {
            let path = out_dir.join(format!("{NATIVE_HOST_NAME}.chromium.json"));
            fs::write(&path, build_chromium_manifest(&host_exe, cid)).map_err(|e| e.to_string())?;
            written_manifests.push(path.clone());
            for key in [
                format!(r"HKCU\Software\Google\Chrome\NativeMessagingHosts\{NATIVE_HOST_NAME}"),
                format!(r"HKCU\Software\Chromium\NativeMessagingHosts\{NATIVE_HOST_NAME}"),
                format!(r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\{NATIVE_HOST_NAME}"),
                format!(
                    r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\{NATIVE_HOST_NAME}"
                ),
            ] {
                set_windows_registry_default(&key, &path)?;
                registered_targets.push(key);
            }
        }
        if let Some(ref fid) = firefox_id {
            let path = out_dir.join(format!("{NATIVE_HOST_NAME}.firefox.json"));
            fs::write(&path, build_firefox_manifest(&host_exe, fid)).map_err(|e| e.to_string())?;
            written_manifests.push(path.clone());
            let key = format!(r"HKCU\Software\Mozilla\NativeMessagingHosts\{NATIVE_HOST_NAME}");
            set_windows_registry_default(&key, &path)?;
            registered_targets.push(key);
        }
    }

    #[cfg(not(windows))]
    {
        let _ = data_dir;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or("HOME environment variable is not set")?;
        if let Some(ref cid) = chromium_id {
            let json = build_chromium_manifest(&host_exe, cid);
            for dir in unix_chromium_host_dirs(&home) {
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let path = dir.join(format!("{NATIVE_HOST_NAME}.json"));
                fs::write(&path, &json).map_err(|e| e.to_string())?;
                registered_targets.push(path.display().to_string());
                written_manifests.push(path);
            }
        }
        if let Some(ref fid) = firefox_id {
            let json = build_firefox_manifest(&host_exe, fid);
            let dir = unix_firefox_host_dir(&home);
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(format!("{NATIVE_HOST_NAME}.json"));
            fs::write(&path, &json).map_err(|e| e.to_string())?;
            registered_targets.push(path.display().to_string());
            written_manifests.push(path);
        }
    }

    Ok(InstallReport {
        host_executable: host_exe,
        chromium_extension_id: chromium_id,
        firefox_extension_id: firefox_id,
        written_manifests,
        registered_targets,
    })
}

#[cfg(windows)]
fn set_windows_registry_default(key: &str, value_path: &Path) -> Result<(), String> {
    let status = std::process::Command::new("reg.exe")
        .args([
            "add",
            key,
            "/ve",
            "/t",
            "REG_SZ",
            "/d",
            &value_path.display().to_string(),
            "/f",
        ])
        .status()
        .map_err(|e| format!("failed to run reg.exe: {e}"))?;
    if !status.success() {
        return Err(format!("reg.exe failed for {key} ({status})"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn unix_chromium_host_dirs(home: &Path) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let base = home.join("Library/Application Support");
        vec![
            base.join("Google/Chrome/NativeMessagingHosts"),
            base.join("Chromium/NativeMessagingHosts"),
            base.join("Microsoft Edge/NativeMessagingHosts"),
            base.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        vec![
            base.join("google-chrome/NativeMessagingHosts"),
            base.join("chromium/NativeMessagingHosts"),
            base.join("microsoft-edge/NativeMessagingHosts"),
            base.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
        ]
    }
}

#[cfg(not(windows))]
fn unix_firefox_host_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Application Support/Mozilla/NativeMessagingHosts")
    }
    #[cfg(not(target_os = "macos"))]
    {
        home.join(".mozilla/native-messaging-hosts")
    }
}

pub fn default_host_exe_sibling() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let name = if cfg!(windows) {
        "afflux-native-host.exe"
    } else {
        "afflux-native-host"
    };
    Ok(exe.with_file_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_32_char_chromium_id_and_builds_manifests() {
        let id = derive_chromium_extension_id(DEFAULT_CHROMIUM_PUBLIC_KEY).unwrap();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| (b'a'..=b'p').contains(&b)));

        let exe = Path::new("/tmp/afflux-native-host");
        let chrome: serde_json::Value =
            serde_json::from_str(&build_chromium_manifest(exe, &id)).unwrap();
        assert_eq!(chrome["name"], NATIVE_HOST_NAME);
        assert_eq!(
            chrome["allowed_origins"][0],
            format!("chrome-extension://{id}/")
        );

        let ff: serde_json::Value =
            serde_json::from_str(&build_firefox_manifest(exe, DEFAULT_FIREFOX_EXTENSION_ID))
                .unwrap();
        assert_eq!(ff["allowed_extensions"][0], DEFAULT_FIREFOX_EXTENSION_ID);
    }
}
