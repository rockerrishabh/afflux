use crate::repo_root;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangedSurfaces {
    pub rust: bool,
    pub android: bool,
    pub extension: bool,
    pub desktop: bool,
}

impl ChangedSurfaces {
    const fn all() -> Self {
        Self {
            rust: true,
            android: true,
            extension: true,
            desktop: true,
        }
    }

    const fn none() -> Self {
        Self {
            rust: false,
            android: false,
            extension: false,
            desktop: false,
        }
    }
}

pub fn classify_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> ChangedSurfaces {
    let mut out = ChangedSurfaces::none();
    for raw in paths {
        let p = raw.trim().replace('\\', "/");
        if p.is_empty() {
            continue;
        }
        // Workspace-wide manifests, tooling, or CI workflow edits trigger all surfaces.
        if matches!(
            p.as_str(),
            "Cargo.toml"
                | "Cargo.lock"
                | "deny.toml"
                | ".cargo/config.toml"
                | ".github/workflows/ci.yml"
        ) || p.starts_with("xtask/")
        {
            return ChangedSurfaces::all();
        }
        if p == "package.json" || p == "pnpm-lock.yaml" || p == "pnpm-workspace.yaml" {
            out.extension = true;
            out.desktop = true;
            continue;
        }
        if p.starts_with("crates/") || p.starts_with("testserver/") {
            out.rust = true;
        }
        if p.starts_with("apps/android/")
            || p.starts_with("crates/android-ffi/")
            || p.starts_with("crates/domain/")
            || p.starts_with("crates/store/")
            || p.starts_with("crates/core/")
            || p.starts_with("crates/ipc/")
            || p.starts_with("crates/service/")
        {
            out.android = true;
        }
        if p.starts_with("extension/") {
            out.extension = true;
        }
        if p.starts_with("apps/desktop/")
            || p.starts_with("crates/domain/")
            || p.starts_with("crates/store/")
            || p.starts_with("crates/core/")
            || p.starts_with("crates/ipc/")
            || p.starts_with("crates/service/")
        {
            out.desktop = true;
        }
    }
    out
}

fn git_diff_paths(root: &Path, range: &str) -> Option<Vec<String>> {
    let output = Command::new("git")
        .args(["diff", "--name-only", range])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    Some(stdout.lines().map(ToOwned::to_owned).collect())
}

fn detect_surfaces(root: &Path) -> ChangedSurfaces {
    let event = std::env::var("GITHUB_EVENT_NAME").unwrap_or_default();
    let changed = match event.as_str() {
        "pull_request" | "pull_request_target" => {
            let base = std::env::var("GITHUB_BASE_REF").unwrap_or_else(|_| "master".to_owned());
            git_diff_paths(root, &format!("origin/{base}...HEAD"))
                .or_else(|| git_diff_paths(root, &format!("{base}...HEAD")))
        }
        "push" => {
            let before = std::env::var("GITHUB_EVENT_BEFORE").unwrap_or_default();
            let sha = std::env::var("GITHUB_SHA").unwrap_or_else(|_| "HEAD".to_owned());
            if before.is_empty() || before.chars().all(|c| c == '0') {
                None
            } else {
                git_diff_paths(root, &format!("{before}..{sha}"))
            }
        }
        _ => None,
    };

    match changed {
        Some(paths) => classify_paths(paths.iter().map(String::as_str)),
        None => ChangedSurfaces::all(),
    }
}

pub fn cmd(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err("ci-changes takes no arguments".to_owned());
    }
    let root = repo_root();
    let s = detect_surfaces(&root);
    let out = format!(
        "rust={}\nandroid={}\nextension={}\ndesktop={}\n",
        s.rust, s.android, s.extension, s.desktop
    );
    if let Ok(gh_out) = std::env::var("GITHUB_OUTPUT") {
        let mut fh = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&gh_out)
            .map_err(|e| format!("failed to open GITHUB_OUTPUT: {e}"))?;
        fh.write_all(out.as_bytes()).map_err(|e| e.to_string())?;
    }
    print!("{out}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_only_skips_all_build_surfaces() {
        assert_eq!(
            classify_paths(["README.md", "docs/Roadmap.md", ".github/CODEOWNERS"]),
            ChangedSurfaces::none()
        );
    }

    #[test]
    fn extension_only_triggers_only_extension() {
        assert_eq!(
            classify_paths(["extension/src/handoff.ts"]),
            ChangedSurfaces {
                rust: false,
                android: false,
                extension: true,
                desktop: false,
            }
        );
    }

    #[test]
    fn core_service_change_triggers_rust_android_and_desktop() {
        assert_eq!(
            classify_paths(["crates/service/src/actor.rs"]),
            ChangedSurfaces {
                rust: true,
                android: true,
                extension: false,
                desktop: true,
            }
        );
    }

    #[test]
    fn cli_only_triggers_only_rust_headless() {
        assert_eq!(
            classify_paths(["crates/cli/src/main.rs"]),
            ChangedSurfaces {
                rust: true,
                android: false,
                extension: false,
                desktop: false,
            }
        );
    }

    #[test]
    fn root_package_json_triggers_js_and_desktop() {
        assert_eq!(
            classify_paths(["pnpm-lock.yaml"]),
            ChangedSurfaces {
                rust: false,
                android: false,
                extension: true,
                desktop: true,
            }
        );
    }

    #[test]
    fn cargo_toml_triggers_everything() {
        assert_eq!(classify_paths(["Cargo.toml"]), ChangedSurfaces::all());
    }
}
