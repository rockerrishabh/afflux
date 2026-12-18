use crate::{repo_root, run_cmd};
use rand::RngExt;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEBUG_ABIS: &[&str] = &["arm64-v8a", "x86_64"];
const RELEASE_ABIS: &[&str] = &["arm64-v8a"];
const CLIPPY_PACKAGES: &[&str] = &[
    "afflux-android-ffi",
    "afflux-core",
    "afflux-store",
    "afflux-domain",
    "afflux-media",
];

struct BuildArgs {
    mode: String,
    abis: Vec<String>,
    skip_rust: bool,
    lint: bool,
    install: bool,
    allow_unsigned: bool,
    ndk_version: Option<String>,
}

fn parse_build_args(args: &[String]) -> Result<BuildArgs, String> {
    let mut mode = "debug".to_owned();
    let mut abis: Vec<String> = Vec::new();
    let mut skip_rust = false;
    let mut lint = false;
    let mut install = false;
    let mut allow_unsigned = false;
    let mut ndk_version = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                let val = args.get(i).ok_or("--mode requires debug|release")?;
                if val != "debug" && val != "release" {
                    return Err(format!("invalid --mode: {val}"));
                }
                mode = val.clone();
            }
            "--abi" => {
                i += 1;
                let val = args.get(i).ok_or("--abi requires a value")?;
                for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    abis.push(item.to_owned());
                }
            }
            "--skip-rust" => skip_rust = true,
            "--lint" => lint = true,
            "--install" => install = true,
            "--allow-unsigned" => allow_unsigned = true,
            "--ndk-version" => {
                i += 1;
                let val = args.get(i).ok_or("--ndk-version requires a value")?;
                ndk_version = Some(val.clone());
            }
            other => return Err(format!("unknown build-android flag: {other}")),
        }
        i += 1;
    }
    if abis.is_empty() {
        let defaults = if mode == "release" {
            RELEASE_ABIS
        } else {
            DEBUG_ABIS
        };
        abis = defaults.iter().map(|s| (*s).to_owned()).collect();
    }
    Ok(BuildArgs {
        mode,
        abis,
        skip_rust,
        lint,
        install,
        allow_unsigned,
        ndk_version,
    })
}

fn signing_configured(android_dir: &Path) -> bool {
    let env_ok = [
        "AFFLUX_KEYSTORE_PATH",
        "AFFLUX_KEYSTORE_PASSWORD",
        "AFFLUX_KEYSTORE_ALIAS",
        "AFFLUX_KEY_PASSWORD",
    ]
    .iter()
    .all(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()));
    env_ok || android_dir.join("keystore.properties").is_file()
}

fn resolve_ndk(ndk_version: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    let chosen = if let Some(ver) = ndk_version {
        let home = env
            .get("ANDROID_HOME")
            .ok_or("--ndk-version requires ANDROID_HOME to be set")?;
        let ndk = PathBuf::from(home).join("ndk").join(ver);
        if !ndk.is_dir() {
            return Err(format!("Android NDK not found at {}", ndk.display()));
        }
        Some(ndk.to_string_lossy().into_owned())
    } else {
        ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "NDK_HOME"]
            .into_iter()
            .find_map(|k| env.get(k).filter(|v| Path::new(v).is_dir()).cloned())
    };
    if let Some(dir) = chosen {
        env.insert("ANDROID_NDK_HOME".into(), dir.clone());
        env.insert("ANDROID_NDK_ROOT".into(), dir.clone());
        env.insert("NDK_HOME".into(), dir);
    }
    Ok(env)
}

fn which_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let candidates: Vec<String> = if cfg!(windows) {
        vec![format!("{bin}.exe"), format!("{bin}.cmd"), bin.to_owned()]
    } else {
        vec![bin.to_owned()]
    };
    for dir in std::env::split_paths(&path_var) {
        for cand in &candidates {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn java_major(env: &BTreeMap<String, String>) -> Option<u32> {
    let java = if let Some(home) = env.get("JAVA_HOME") {
        PathBuf::from(home)
            .join("bin")
            .join(if cfg!(windows) { "java.exe" } else { "java" })
    } else {
        PathBuf::from("java")
    };
    let out = Command::new(java).arg("-version").envs(env).output().ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let idx = combined.find("version \"")?;
    let rest = &combined[idx + 9..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn gradle_args_for_build<'a>(mode: &str, lint: bool, abis_prop: &'a str) -> Vec<&'a str> {
    let mut gradle_args = Vec::new();
    if lint {
        gradle_args.push(if mode == "debug" {
            "lintDebug"
        } else {
            "lintRelease"
        });
        if mode == "debug" {
            gradle_args.push("testDebugUnitTest");
        }
        // AGP LintModelWriterTask can fail configuration-cache serialization on newer Compose artifacts.
        gradle_args.push("--no-configuration-cache");
    }
    gradle_args.push(if mode == "debug" {
        "assembleDebug"
    } else {
        "assembleRelease"
    });
    gradle_args.push(abis_prop);
    gradle_args.push("--no-daemon");
    gradle_args
}

pub fn cmd_build(args: &[String]) -> Result<(), String> {
    let parsed = parse_build_args(args)?;
    let root = repo_root();
    let android_dir = root.join("apps").join("android");
    let jni_libs = android_dir
        .join("app")
        .join("src")
        .join("main")
        .join("jniLibs");
    let kotlin_out = android_dir
        .join("app")
        .join("src")
        .join("main")
        .join("java");
    let mut env = resolve_ndk(parsed.ndk_version.as_deref())?;

    if parsed.mode == "release" && !parsed.allow_unsigned && !signing_configured(&android_dir) {
        return Err(
            "Release signing is not configured. Provide AFFLUX_KEYSTORE_PATH, \
             AFFLUX_KEYSTORE_PASSWORD, AFFLUX_KEYSTORE_ALIAS and AFFLUX_KEY_PASSWORD \
             env vars (or apps/android/keystore.properties), or pass --allow-unsigned."
                .to_owned(),
        );
    }

    if !parsed.skip_rust {
        let mut ndk_base: Vec<String> = vec!["ndk".into()];
        for abi in &parsed.abis {
            ndk_base.push("-t".into());
            ndk_base.push(abi.clone());
        }

        if parsed.lint {
            let mut cmd = Command::new("cargo");
            cmd.current_dir(&root).envs(&env);
            cmd.args(&ndk_base).arg("clippy");
            for pkg in CLIPPY_PACKAGES {
                cmd.args(["-p", pkg]);
            }
            cmd.args(["--all-targets", "--", "-D", "warnings"]);
            run_cmd(&mut cmd)?;
        }

        if jni_libs.exists() {
            fs::remove_dir_all(&jni_libs)
                .map_err(|e| format!("failed to clear {}: {e}", jni_libs.display()))?;
        }
        fs::create_dir_all(&jni_libs)
            .map_err(|e| format!("failed to create {}: {e}", jni_libs.display()))?;

        let mut build_cmd = Command::new("cargo");
        build_cmd.current_dir(&root).envs(&env);
        build_cmd.args(&ndk_base).arg("-o").arg(&jni_libs).args([
            "build",
            "--lib",
            "-p",
            "afflux-android-ffi",
        ]);
        if parsed.mode == "release" {
            build_cmd.arg("--release");
        }
        run_cmd(&mut build_cmd)?;

        let so_path = jni_libs
            .join(&parsed.abis[0])
            .join("libafflux_android_ffi.so");
        if !so_path.is_file() {
            return Err(format!(
                "expected native library not found at {}",
                so_path.display()
            ));
        }

        let mut uniffi_cmd = Command::new("cargo");
        uniffi_cmd
            .current_dir(&root)
            .envs(&env)
            .args([
                "run",
                "-p",
                "afflux-android-ffi",
                "--bin",
                "uniffi-bindgen",
                "--",
                "generate",
            ])
            .arg(&so_path)
            .arg("--language")
            .arg("kotlin")
            .arg("--out-dir")
            .arg(&kotlin_out);
        if which_on_path("ktlint").is_none() {
            uniffi_cmd.arg("--no-format");
        }
        run_cmd(&mut uniffi_cmd)?;

        let generated = kotlin_out
            .join("uniffi")
            .join("afflux_android_ffi")
            .join("afflux_android_ffi.kt");
        if generated.is_file() {
            let text = fs::read_to_string(&generated)
                .map_err(|e| format!("failed to read {}: {e}", generated.display()))?;
            let updated = text.replace(
                "@file:Suppress(\"NAME_SHADOWING\")",
                "@file:Suppress(\"ALL\")",
            );
            fs::write(&generated, updated)
                .map_err(|e| format!("failed to write {}: {e}", generated.display()))?;
        }
    }

    let abis_prop = format!("-PaffluxAbis={}", parsed.abis.join(","));
    let gradle_args = gradle_args_for_build(&parsed.mode, parsed.lint, &abis_prop);

    if java_major(&env).is_some_and(|m| m >= 22) {
        let opts = env.get("GRADLE_OPTS").cloned().unwrap_or_default();
        if !opts.contains("enable-native-access") {
            let next = format!("{opts} --enable-native-access=ALL-UNNAMED")
                .trim()
                .to_owned();
            env.insert("GRADLE_OPTS".into(), next);
        }
    }

    let gradlew = android_dir.join(if cfg!(windows) {
        "gradlew.bat"
    } else {
        "gradlew"
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(&gradlew) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = fs::set_permissions(&gradlew, perms);
        }
    }
    let mut gradle_cmd = Command::new(&gradlew);
    gradle_cmd
        .current_dir(&android_dir)
        .envs(&env)
        .args(&gradle_args);
    run_cmd(&mut gradle_cmd)?;

    let apk_dir = android_dir
        .join("app")
        .join("build")
        .join("outputs")
        .join("apk")
        .join(&parsed.mode);
    if apk_dir.is_dir() {
        for entry in fs::read_dir(&apk_dir).map_err(|e| e.to_string())? {
            let p = entry.map_err(|e| e.to_string())?.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".apk") && !parsed.abis.iter().any(|abi| name.contains(abi)) {
                let _ = fs::remove_file(&p);
            }
        }
    }

    let mut apks: Vec<PathBuf> = Vec::new();
    if apk_dir.is_dir() {
        for entry in fs::read_dir(&apk_dir).map_err(|e| e.to_string())? {
            let p = entry.map_err(|e| e.to_string())?.path();
            if p.extension().and_then(|e| e.to_str()) == Some("apk") {
                apks.push(p);
            }
        }
    }
    apks.sort();
    println!("\nBuilt APKs:");
    for apk in &apks {
        let size = fs::metadata(apk).map(|m| m.len()).unwrap_or(0);
        println!(
            "  {} ({size} bytes)",
            apk.file_name().and_then(|n| n.to_str()).unwrap_or("")
        );
    }

    if parsed.install {
        let android_home = env
            .get("ANDROID_HOME")
            .ok_or("ANDROID_HOME is required for --install")?;
        let adb = PathBuf::from(android_home)
            .join("platform-tools")
            .join(if cfg!(windows) { "adb.exe" } else { "adb" });
        let target = apks
            .iter()
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains("arm64-v8a"))
            })
            .or_else(|| apks.first())
            .ok_or_else(|| format!("no APK found to install in {}", apk_dir.display()))?;
        let mut adb_cmd = Command::new(&adb);
        adb_cmd.envs(&env).args(["install", "-r"]).arg(target);
        run_cmd(&mut adb_cmd)?;
    }

    Ok(())
}

fn find_keytool() -> Result<PathBuf, String> {
    if let Some(p) = which_on_path("keytool") {
        return Ok(p);
    }
    if let Ok(home) = std::env::var("JAVA_HOME") {
        let cand = PathBuf::from(home).join("bin").join(if cfg!(windows) {
            "keytool.exe"
        } else {
            "keytool"
        });
        if cand.is_file() {
            return Ok(cand);
        }
    }
    Err("keytool not found on PATH or in JAVA_HOME".to_owned())
}

fn generate_password() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut rng = rand::rng();
    (0..32)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

pub fn cmd_init_keystore(args: &[String]) -> Result<(), String> {
    let root = repo_root();
    let android_dir = root.join("apps").join("android");
    let mut keystore_path = android_dir.join("afflux-release.jks");
    let mut alias = "afflux".to_owned();
    let mut dname = "CN=Afflux, O=Afflux Project, C=IN".to_owned();
    let mut validity_days = "10000".to_owned();
    let mut force = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--keystore" => {
                i += 1;
                let p = PathBuf::from(args.get(i).ok_or("--keystore requires a path")?);
                keystore_path = if p.is_absolute() { p } else { root.join(p) };
            }
            "--alias" => {
                i += 1;
                alias = args.get(i).ok_or("--alias requires a value")?.clone();
            }
            "--dname" => {
                i += 1;
                dname = args.get(i).ok_or("--dname requires a value")?.clone();
            }
            "--validity-days" => {
                i += 1;
                validity_days = args
                    .get(i)
                    .ok_or("--validity-days requires a value")?
                    .clone();
            }
            "--force" => force = true,
            other => return Err(format!("unknown init-android-keystore flag: {other}")),
        }
        i += 1;
    }

    let props_path = android_dir.join("keystore.properties");
    if keystore_path.exists() && !force {
        return Err(format!(
            "keystore already exists at {} (pass --force to overwrite)",
            keystore_path.display()
        ));
    }
    if props_path.exists() && !force {
        return Err(format!(
            "keystore.properties already exists at {} (pass --force to overwrite)",
            props_path.display()
        ));
    }

    let keytool = find_keytool()?;
    let password = generate_password();
    let temp_keystore = PathBuf::from(format!("{}.new", keystore_path.display()));
    if temp_keystore.exists() {
        let _ = fs::remove_file(&temp_keystore);
    }

    let mut keytool_cmd = Command::new(&keytool);
    keytool_cmd
        .args(["-genkeypair", "-v", "-storetype", "PKCS12", "-keystore"])
        .arg(&temp_keystore)
        .args([
            "-alias",
            &alias,
            "-keyalg",
            "RSA",
            "-keysize",
            "4096",
            "-sigalg",
            "SHA256withRSA",
            "-validity",
            &validity_days,
            "-dname",
            &dname,
            "-storepass",
            &password,
            "-keypass",
            &password,
        ]);
    run_cmd(&mut keytool_cmd)?;

    let verify = Command::new(&keytool)
        .args(["-list", "-keystore"])
        .arg(&temp_keystore)
        .args(["-alias", &alias, "-storepass", &password])
        .output()
        .map_err(|e| format!("keytool verify failed: {e}"))?;
    if !verify.status.success() {
        let _ = fs::remove_file(&temp_keystore);
        return Err("generated keystore failed verification; existing files untouched".to_owned());
    }

    if keystore_path.exists() {
        let bak = PathBuf::from(format!("{}.bak", keystore_path.display()));
        fs::rename(&keystore_path, bak).map_err(|e| e.to_string())?;
    }
    fs::rename(&temp_keystore, &keystore_path).map_err(|e| e.to_string())?;
    if props_path.exists() {
        let bak = PathBuf::from(format!("{}.bak", props_path.display()));
        fs::rename(&props_path, bak).map_err(|e| e.to_string())?;
    }

    let store_file = keystore_path
        .strip_prefix(&android_dir)
        .unwrap_or(&keystore_path)
        .to_string_lossy()
        .replace('\\', "/");
    let props_content = format!(
        "storeFile={store_file}\nstorePassword={password}\nkeyAlias={alias}\nkeyPassword={password}\n"
    );
    fs::write(&props_path, props_content).map_err(|e| e.to_string())?;

    println!(
        "\nGenerated self-signed keystore: {}",
        keystore_path.display()
    );
    println!("Wrote gitignored signing config: {}", props_path.display());
    println!("Back up both files offline before distributing APKs.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_build_args_defaults_release_to_arm64_only() {
        let debug = parse_build_args(&["--mode".into(), "debug".into()]).expect("debug args");
        assert_eq!(debug.abis, vec!["arm64-v8a", "x86_64"]);

        let release = parse_build_args(&["--mode".into(), "release".into()]).expect("release args");
        assert_eq!(release.abis, vec!["arm64-v8a"]);

        let explicit = parse_build_args(&[
            "--mode".into(),
            "release".into(),
            "--abi".into(),
            "arm64-v8a,x86_64".into(),
        ])
        .expect("explicit abi args");
        assert_eq!(explicit.abis, vec!["arm64-v8a", "x86_64"]);
    }

    #[test]
    fn gradle_args_disable_config_cache_only_when_lint_enabled() {
        let lint_args = gradle_args_for_build("debug", true, "-PaffluxAbis=arm64-v8a,x86_64");
        assert!(lint_args.contains(&"--no-configuration-cache"));
        assert!(lint_args.contains(&"lintDebug"));

        let release_args = gradle_args_for_build("release", false, "-PaffluxAbis=arm64-v8a");
        assert!(!release_args.contains(&"--no-configuration-cache"));
        assert!(release_args.contains(&"assembleRelease"));
    }
}
