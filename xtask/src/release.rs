use crate::{repo_root, run_cmd};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const FIREFOX_ADDON_ID: &str = "{c7f8f82a-7b8e-4e43-9b14-31b7d39f4c01}";

pub async fn cmd(args: &[String]) -> Result<(), String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("missing release subcommand".to_owned());
    };
    match sub.as_str() {
        "validate-tag" => cmd_validate_tag(rest),
        "amo-download" => cmd_amo_download(rest).await,
        "package-ext" => cmd_package_ext(rest),
        "package-binaries" => cmd_package_binaries(rest),
        "verify-updates" => cmd_verify_updates(rest),
        "sha256sums" => cmd_sha256sums(rest),
        other => Err(format!("unknown release subcommand: {other}")),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedTag {
    kind: &'static str,
    base_version: String,
    prerelease: bool,
}

fn parse_tag(tag: &str) -> Result<ParsedTag, String> {
    let (kind, stripped) = if let Some(rest) = tag.strip_prefix("ext-v") {
        ("ext", rest)
    } else if let Some(rest) = tag.strip_prefix('v') {
        ("app", rest)
    } else {
        return Err(format!(
            "tag {tag} is not ext-vX.Y.Z[-rc.N] or vX.Y.Z[-rc.N]"
        ));
    };

    let (base, prerelease) = if let Some((b, rc)) = stripped.split_once("-rc.") {
        if rc.is_empty() || !rc.bytes().all(|c| c.is_ascii_digit()) {
            return Err(format!("invalid rc suffix in tag {tag}"));
        }
        (b, true)
    } else {
        (stripped, false)
    };

    let parts: Vec<&str> = base.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()))
    {
        return Err(format!("tag {tag} base version is not X.Y.Z: {base}"));
    }
    Ok(ParsedTag {
        kind,
        base_version: base.to_owned(),
        prerelease,
    })
}

fn read_json_version(path: &Path) -> Result<String, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let val: Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid JSON {}: {e}", path.display()))?;
    val.get("version")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("missing string 'version' in {}", path.display()))
}

fn read_workspace_version(cargo_toml: &Path) -> Result<String, String> {
    let text = fs::read_to_string(cargo_toml)
        .map_err(|e| format!("failed to read {}: {e}", cargo_toml.display()))?;
    let mut in_pkg = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_pkg = trimmed == "[workspace.package]";
            continue;
        }
        if in_pkg
            && let Some(rest) = trimmed.strip_prefix("version")
            && let Some(rhs) = rest.trim_start().strip_prefix('=')
        {
            let v = rhs.trim().trim_matches('"');
            return Ok(v.to_owned());
        }
    }
    Err("missing [workspace.package] version in Cargo.toml".to_owned())
}

fn read_android_versions(gradle_kts: &Path) -> Result<(String, u64), String> {
    let text = fs::read_to_string(gradle_kts)
        .map_err(|e| format!("failed to read {}: {e}", gradle_kts.display()))?;
    parse_android_versions(&text)
}

fn parse_android_versions(text: &str) -> Result<(String, u64), String> {
    let mut version_name = None;
    let mut version_code = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("versionName")
            && let Some(rhs) = rest.trim_start().strip_prefix('=')
        {
            version_name = Some(rhs.trim().trim_matches('"').to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("versionCode")
            && let Some(rhs) = rest.trim_start().strip_prefix('=')
        {
            let code = rhs
                .trim()
                .parse::<u64>()
                .map_err(|e| format!("invalid Android versionCode `{}`: {e}", rhs.trim()))?;
            version_code = Some(code);
        }
    }
    let name = version_name.ok_or("missing versionName in apps/android/app/build.gradle.kts")?;
    let code = version_code.ok_or("missing versionCode in apps/android/app/build.gradle.kts")?;
    Ok((name, code))
}

fn expected_min_android_version_code(base_version: &str) -> Result<u64, String> {
    let mut parts = base_version.split('.');
    let major: u64 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid major version in {base_version}"))?;
    let minor: u64 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid minor version in {base_version}"))?;
    let patch: u64 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid patch version in {base_version}"))?;
    Ok(major * 10_000 + minor * 100 + patch)
}

fn validate_tag_against_repo(root: &Path, tag: &str) -> Result<ParsedTag, String> {
    let parsed = parse_tag(tag)?;
    let check = |label: &str, actual: String| -> Result<(), String> {
        if actual != parsed.base_version {
            Err(format!(
                "{label} version {actual} != tag base {}",
                parsed.base_version
            ))
        } else {
            Ok(())
        }
    };
    if parsed.kind == "ext" {
        check(
            "extension/package.json",
            read_json_version(&root.join("extension/package.json"))?,
        )?;
        check(
            "extension/firefox/manifest.json",
            read_json_version(&root.join("extension/firefox/manifest.json"))?,
        )?;
        check(
            "extension/chromium/manifest.json",
            read_json_version(&root.join("extension/chromium/manifest.json"))?,
        )?;
    } else {
        check(
            "Cargo.toml [workspace.package]",
            read_workspace_version(&root.join("Cargo.toml"))?,
        )?;
        check(
            "apps/desktop/src-tauri/tauri.conf.json",
            read_json_version(&root.join("apps/desktop/src-tauri/tauri.conf.json"))?,
        )?;
        check(
            "apps/desktop/package.json",
            read_json_version(&root.join("apps/desktop/package.json"))?,
        )?;
        let (android_name, android_code) =
            read_android_versions(&root.join("apps/android/app/build.gradle.kts"))?;
        check(
            "apps/android/app/build.gradle.kts versionName",
            android_name,
        )?;
        let min_code = expected_min_android_version_code(&parsed.base_version)?;
        if android_code < min_code {
            return Err(format!(
                "apps/android/app/build.gradle.kts versionCode {android_code} < expected minimum {min_code} for {}",
                parsed.base_version
            ));
        }
    }
    Ok(parsed)
}

fn cmd_validate_tag(args: &[String]) -> Result<(), String> {
    let tag = args
        .first()
        .cloned()
        .or_else(|| std::env::var("GITHUB_REF_NAME").ok())
        .ok_or("usage: release validate-tag <tag>")?;
    let root = repo_root();
    let parsed = validate_tag_against_repo(&root, &tag)?;
    let out = format!(
        "kind={}\nbase_version={}\ntag={}\nprerelease={}\n",
        parsed.kind, parsed.base_version, tag, parsed.prerelease
    );
    if let Ok(gh_out) = std::env::var("GITHUB_OUTPUT") {
        let mut fh = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&gh_out)
            .map_err(|e| format!("failed to open GITHUB_OUTPUT: {e}"))?;
        fh.write_all(out.as_bytes()).map_err(|e| e.to_string())?;
    }
    println!(
        "validated kind={} base={} prerelease={}",
        parsed.kind, parsed.base_version, parsed.prerelease
    );
    Ok(())
}

fn b64url(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        }
    }
    out
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut padded = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        padded[..32].copy_from_slice(&hashed);
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= padded[i];
        opad[i] ^= padded[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn build_amo_jwt(api_key: &str, api_secret: &str, now_secs: u64, jti: &str) -> String {
    let header = b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload_json = serde_json::json!({
        "iss": api_key,
        "iat": now_secs,
        "exp": now_secs + 60,
        "jti": jti,
    });
    let body = b64url(payload_json.to_string().as_bytes());
    let signing_input = format!("{header}.{body}");
    let sig = b64url(&hmac_sha256(
        api_secret.as_bytes(),
        signing_input.as_bytes(),
    ));
    format!("{signing_input}.{sig}")
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn cmd_amo_download(args: &[String]) -> Result<(), String> {
    let mut version = None;
    let mut out_dir = PathBuf::from("extension/dist/signed");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                i += 1;
                version = args.get(i).cloned();
            }
            "--out-dir" => {
                i += 1;
                out_dir = PathBuf::from(args.get(i).ok_or("--out-dir requires a path")?);
            }
            other => return Err(format!("unknown amo-download flag: {other}")),
        }
        i += 1;
    }
    let version = version.ok_or("--version is required")?;
    let key = std::env::var("WEB_EXT_API_KEY").map_err(|_| "WEB_EXT_API_KEY not set")?;
    let secret = std::env::var("WEB_EXT_API_SECRET").map_err(|_| "WEB_EXT_API_SECRET not set")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let jti = format!("{now}-{}", rand::random::<u64>());
    let token = build_amo_jwt(&key, &secret, now, &jti);

    let client = reqwest::Client::new();
    let addon = pct_encode(FIREFOX_ADDON_ID);
    let base = format!("https://addons.mozilla.org/api/v5/addons/addon/{addon}/versions");

    let fetch_json = |url: String| {
        let client = client.clone();
        let token = token.clone();
        async move {
            let resp = client
                .get(&url)
                .header("Authorization", format!("JWT {token}"))
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(|e| format!("GET {url} failed: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("GET {url} returned {}", resp.status()));
            }
            let body = resp
                .bytes()
                .await
                .map_err(|e| format!("failed to read {url}: {e}"))?;
            serde_json::from_slice::<Value>(&body)
                .map_err(|e| format!("invalid JSON from {url}: {e}"))
        }
    };

    let mut detail = fetch_json(format!("{base}/{}/", pct_encode(&version)))
        .await
        .ok();
    if detail.as_ref().and_then(|d| d.get("file")).is_none() {
        let listing = fetch_json(format!("{base}/")).await?;
        let results = listing
            .get("results")
            .and_then(Value::as_array)
            .or_else(|| listing.as_array())
            .ok_or("unexpected AMO versions listing response")?;
        let ver_id = results
            .iter()
            .find(|v| v.get("version").and_then(Value::as_str) == Some(version.as_str()))
            .and_then(|v| v.get("id"))
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("version {version} not found on AMO"))?;
        detail = Some(fetch_json(format!("{base}/{ver_id}/")).await?);
    }

    let file_url = detail
        .as_ref()
        .and_then(|d| d.get("file"))
        .and_then(|f| f.get("url"))
        .and_then(Value::as_str)
        .ok_or("AMO version detail missing file.url")?;

    let bytes = client
        .get(file_url)
        .header("Authorization", format!("JWT {token}"))
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("download status error: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("download body error: {e}"))?;

    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let name = file_url
        .split('/')
        .next_back()
        .unwrap_or("signed.xpi")
        .split('?')
        .next()
        .unwrap_or("signed.xpi");
    let dest = out_dir.join(name);
    fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
    println!("downloaded signed XPI {name} ({} bytes)", bytes.len());
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn generate_updates_json(
    template_path: &Path,
    version: &str,
    tag: &str,
    repo: &str,
    xpi_sha256: &str,
) -> Result<String, String> {
    let raw = fs::read_to_string(template_path)
        .map_err(|e| format!("failed to read {}: {e}", template_path.display()))?;
    let mut updates: Value =
        serde_json::from_str(&raw).map_err(|e| format!("invalid updates.json: {e}"))?;
    let addons = updates
        .get_mut("addons")
        .and_then(Value::as_object_mut)
        .ok_or("updates.json missing 'addons' object")?;
    let first_addon = addons
        .values_mut()
        .next()
        .ok_or("updates.json 'addons' is empty")?;
    let entry = first_addon
        .get_mut("updates")
        .and_then(Value::as_array_mut)
        .and_then(|arr| arr.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("updates.json missing updates[0] object")?;
    entry.insert("version".into(), Value::String(version.to_owned()));
    entry.insert(
        "update_link".into(),
        Value::String(format!(
            "https://github.com/{repo}/releases/download/{tag}/afflux-firefox-{version}.xpi"
        )),
    );
    entry.insert(
        "update_hash".into(),
        Value::String(format!("sha256:{xpi_sha256}")),
    );
    let mut json = serde_json::to_string_pretty(&updates).map_err(|e| e.to_string())?;
    json.push('\n');
    Ok(json)
}

fn cmd_package_ext(args: &[String]) -> Result<(), String> {
    let mut version = None;
    let mut tag = None;
    let mut repo = None;
    let mut signed_dir = PathBuf::from("extension/dist/signed");
    let mut out_dir = PathBuf::from("dist/release-out");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                i += 1;
                version = args.get(i).cloned();
            }
            "--tag" => {
                i += 1;
                tag = args.get(i).cloned();
            }
            "--repo" => {
                i += 1;
                repo = args.get(i).cloned();
            }
            "--signed-dir" => {
                i += 1;
                signed_dir = PathBuf::from(args.get(i).ok_or("--signed-dir requires path")?);
            }
            "--out-dir" => {
                i += 1;
                out_dir = PathBuf::from(args.get(i).ok_or("--out-dir requires path")?);
            }
            other => return Err(format!("unknown package-ext flag: {other}")),
        }
        i += 1;
    }
    let version = version.ok_or("--version is required")?;
    let tag = tag.unwrap_or_else(|| format!("ext-v{version}"));
    let repo = repo.ok_or("--repo is required")?;

    let root = repo_root();
    let signed_xpi = fs::read_dir(&signed_dir)
        .map_err(|e| format!("failed to read {}: {e}", signed_dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("xpi"))
        .ok_or_else(|| format!("no .xpi found in {}", signed_dir.display()))?;

    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let out_xpi = out_dir.join(format!("afflux-firefox-{version}.xpi"));
    fs::copy(&signed_xpi, &out_xpi).map_err(|e| e.to_string())?;

    let bytes = fs::read(&out_xpi).map_err(|e| e.to_string())?;
    let digest = sha256_hex(&bytes);
    let updates_json = generate_updates_json(
        &root.join("extension/firefox/updates.json"),
        &version,
        &tag,
        &repo,
        &digest,
    )?;
    fs::write(out_dir.join("updates.json"), updates_json).map_err(|e| e.to_string())?;
    println!("updates.json generated for {version} sha256:{digest}");
    Ok(())
}

fn validate_updates_json_str(raw: &str, version: &str) -> Result<String, String> {
    let updates: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let entry = updates
        .get("addons")
        .and_then(Value::as_object)
        .and_then(|a| a.values().next())
        .and_then(|a| a.get("updates"))
        .and_then(Value::as_array)
        .and_then(|u| u.first())
        .ok_or("malformed updates.json")?;
    let actual_ver = entry
        .get("version")
        .and_then(Value::as_str)
        .ok_or("missing version")?;
    if actual_ver != version {
        return Err(format!("updates.json version {actual_ver} != {version}"));
    }
    let link = entry
        .get("update_link")
        .and_then(Value::as_str)
        .ok_or("missing update_link")?;
    let expected_suffix = format!("/afflux-firefox-{version}.xpi");
    if !link.starts_with("https://") || !link.ends_with(&expected_suffix) {
        return Err(format!("invalid update_link: {link}"));
    }
    let hash = entry
        .get("update_hash")
        .and_then(Value::as_str)
        .ok_or("missing update_hash")?;
    let Some(digest) = hash.strip_prefix("sha256:") else {
        return Err(format!("invalid update_hash: {hash}"));
    };
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid update_hash digest: {hash}"));
    }
    Ok(hash.to_owned())
}

fn cmd_verify_updates(args: &[String]) -> Result<(), String> {
    let mut path = PathBuf::from("updates.json");
    let mut version = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--path" => {
                i += 1;
                path = PathBuf::from(args.get(i).ok_or("--path requires path")?);
            }
            "--version" => {
                i += 1;
                version = args.get(i).cloned();
            }
            other => return Err(format!("unknown verify-updates flag: {other}")),
        }
        i += 1;
    }
    let version = version.ok_or("--version is required")?;
    let raw = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let hash = validate_updates_json_str(&raw, &version)?;
    println!("updates.json ok: {version} {hash}");
    Ok(())
}

fn cmd_package_binaries(args: &[String]) -> Result<(), String> {
    let mut version = None;
    let mut runner_os = std::env::var("RUNNER_OS").ok();
    let mut out_dir = PathBuf::from("dist/release-out");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                i += 1;
                version = args.get(i).cloned();
            }
            "--runner-os" => {
                i += 1;
                runner_os = args.get(i).cloned();
            }
            "--out-dir" => {
                i += 1;
                out_dir = PathBuf::from(args.get(i).ok_or("--out-dir requires path")?);
            }
            other => return Err(format!("unknown package-binaries flag: {other}")),
        }
        i += 1;
    }
    let version = version.ok_or("--version is required")?;
    let runner_os = runner_os.ok_or("--runner-os or RUNNER_OS is required")?;
    let root = repo_root();
    let rel_dir = root.join("target").join("release");
    let stage = out_dir.join("stage");
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;

    let bins = ["afflux", "affluxd", "afflux-native-host"];
    if runner_os == "Windows" {
        for b in bins {
            let name = format!("{b}.exe");
            fs::copy(rel_dir.join(&name), stage.join(&name))
                .map_err(|e| format!("failed to copy {name}: {e}"))?;
        }
        let archive = out_dir.join(format!("afflux-{version}-windows-x86_64.zip"));
        if archive.exists() {
            let _ = fs::remove_file(&archive);
        }
        let mut cmd = Command::new("tar");
        cmd.args(["-a", "-c", "-f"])
            .arg(&archive)
            .arg("-C")
            .arg(&stage)
            .args(["afflux.exe", "affluxd.exe", "afflux-native-host.exe"]);
        run_cmd(&mut cmd)?;

        let list = Command::new("tar")
            .args(["-tf"])
            .arg(&archive)
            .output()
            .map_err(|e| e.to_string())?;
        let listing = String::from_utf8_lossy(&list.stdout);
        for b in bins {
            let expected = format!("{b}.exe");
            if !listing.lines().any(|l| l.trim() == expected) {
                return Err(format!("archive missing {expected}"));
            }
        }
    } else {
        for b in bins {
            fs::copy(rel_dir.join(b), stage.join(b))
                .map_err(|e| format!("failed to copy {b}: {e}"))?;
        }
        let archive = out_dir.join(format!("afflux-{version}-{runner_os}.tar.gz"));
        let mut cmd = Command::new("tar");
        cmd.args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&stage)
            .args(bins);
        run_cmd(&mut cmd)?;

        let list = Command::new("tar")
            .args(["-tzf"])
            .arg(&archive)
            .output()
            .map_err(|e| e.to_string())?;
        let listing = String::from_utf8_lossy(&list.stdout);
        for b in bins {
            if !listing.lines().any(|l| l.trim() == b) {
                return Err(format!("archive missing {b}"));
            }
        }
    }
    let _ = fs::remove_dir_all(&stage);
    Ok(())
}

fn cmd_sha256sums(args: &[String]) -> Result<(), String> {
    let dir = args
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            p.is_file()
                && name != "SHA256SUMS"
                && (name.starts_with("afflux-")
                    || name.ends_with(".apk")
                    || name.ends_with(".exe")
                    || name.ends_with(".msi")
                    || name.ends_with(".AppImage")
                    || name.ends_with(".deb"))
        })
        .collect();
    entries.sort();

    let mut out = String::new();
    for path in entries {
        let bytes = fs::read(&path).map_err(|e| e.to_string())?;
        let hex = sha256_hex(&bytes);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        out.push_str(&format!("{hex}  {name}\n"));
    }
    fs::write(dir.join("SHA256SUMS"), &out).map_err(|e| e.to_string())?;
    print!("{out}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_invalid_release_tags() {
        assert_eq!(
            parse_tag("ext-v0.1.0").unwrap(),
            ParsedTag {
                kind: "ext",
                base_version: "0.1.0".into(),
                prerelease: false,
            }
        );
        assert_eq!(
            parse_tag("v0.2.0-rc.1").unwrap(),
            ParsedTag {
                kind: "app",
                base_version: "0.2.0".into(),
                prerelease: true,
            }
        );
        assert!(parse_tag("0.1.0").is_err());
        assert!(parse_tag("v0.1.0-beta.1").is_err());
        assert!(parse_tag("ext-v0.1").is_err());
    }

    #[test]
    fn validates_current_repo_versions_for_v012_and_ext() {
        let root = repo_root();
        assert_eq!(
            validate_tag_against_repo(&root, "v0.1.2").unwrap().kind,
            "app"
        );
        assert_eq!(
            validate_tag_against_repo(&root, "ext-v0.1.2").unwrap().kind,
            "ext"
        );
        assert_eq!(expected_min_android_version_code("0.1.0").unwrap(), 100);
        assert_eq!(expected_min_android_version_code("0.2.3").unwrap(), 203);
        assert_eq!(
            parse_android_versions("versionCode = 200\nversionName = \"0.2.0\"").unwrap(),
            ("0.2.0".to_owned(), 200)
        );
    }

    #[test]
    fn amo_jwt_and_updates_json_generation_are_well_formed() {
        let jwt = build_amo_jwt("key", "secret", 1_700_000_000, "jti-1");
        assert_eq!(jwt.split('.').count(), 3);

        let root = repo_root();
        let digest = "a".repeat(64);
        let json = generate_updates_json(
            &root.join("extension/firefox/updates.json"),
            "0.2.0",
            "ext-v0.2.0-rc.1",
            "rockerrishabh/afflux",
            &digest,
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        let entry = &parsed["addons"][FIREFOX_ADDON_ID]["updates"][0];
        assert_eq!(entry["version"], "0.2.0");
        assert_eq!(entry["update_hash"], format!("sha256:{digest}"));
        assert_eq!(
            entry["update_link"],
            "https://github.com/rockerrishabh/afflux/releases/download/ext-v0.2.0-rc.1/afflux-firefox-0.2.0.xpi"
        );
        validate_updates_json_str(&json, "0.2.0").expect("generated updates.json must verify");
        let template = fs::read_to_string(root.join("extension/firefox/updates.json")).unwrap();
        assert!(validate_updates_json_str(&template, "0.1.2").is_err());
    }
}
