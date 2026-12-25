use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    slint_build::compile("ui/installer.slint").expect("compile installer.slint");
    embed_windows_icon("../../assets/icons/afflux.ico");
}

fn embed_windows_icon(rel_ico_path: &str) {
    println!("cargo:rerun-if-changed={rel_ico_path}");
    println!("cargo:rerun-if-env-changed=PATH");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }
    for root in [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ] {
        if Path::new(root).exists() {
            println!("cargo:rerun-if-changed={root}");
        }
    }

    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir
        .join(rel_ico_path)
        .canonicalize()
        .expect("afflux.ico must exist");
    let raw = ico_path.to_string_lossy();
    let ico_rc = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.replace('\\', "/")
    } else {
        raw.replace('\\', "/")
    };

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("afflux.rc");
    let res_path = out_dir.join("afflux.res");
    std::fs::write(&rc_path, format!("1 ICON \"{ico_rc}\"\n")).expect("write afflux.rc");

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found; skipping Windows executable icon embedding");
        return;
    };

    let output = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .unwrap_or_else(|err| panic!("failed to run {}: {err}", rc_exe.display()));
    if !output.status.success() {
        panic!(
            "rc.exe failed ({}): {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else {
        "x64"
    };

    for root in [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ] {
        let root_path = Path::new(root);
        let Ok(entries) = std::fs::read_dir(root_path) else {
            continue;
        };
        let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let parts: Option<Vec<u32>> = name.split('.').map(|p| p.parse().ok()).collect();
                let candidate = entry.path().join(arch).join("rc.exe");
                parts
                    .filter(|_| candidate.is_file())
                    .map(|v| (v, candidate))
            })
            .collect();
        versions.sort_by(|a, b| b.0.cmp(&a.0));
        if let Some((_, path)) = versions.into_iter().next() {
            return Some(path);
        }
    }

    None
}
