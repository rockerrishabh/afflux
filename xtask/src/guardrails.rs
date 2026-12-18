use crate::repo_root;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;

const MAX_LINES: usize = 1000;

#[derive(Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
}

#[derive(Deserialize)]
struct CargoPackage {
    name: String,
    dependencies: Vec<CargoDep>,
}

#[derive(Deserialize)]
struct CargoDep {
    name: String,
}

pub fn cmd(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err("check-guardrails takes no arguments".to_owned());
    }
    let root = repo_root();
    let mut violations = check_line_counts(&root)?;
    if root.join("Cargo.toml").is_file() {
        violations |= check_boundaries(&root)?;
    }
    if violations {
        return Err("guardrail check failed".to_owned());
    }
    println!("Guardrails passed.");
    Ok(())
}

fn check_line_counts(root: &Path) -> Result<bool, String> {
    let mut roots = vec![
        root.join("crates"),
        root.join("apps")
            .join("desktop")
            .join("src-tauri")
            .join("src"),
        root.join("xtask").join("src"),
    ];
    let mut files = Vec::new();
    while let Some(dir) = roots.pop() {
        if !dir.exists() {
            continue;
        }
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name != "target" && name != "tests" {
                    roots.push(path);
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !name.ends_with("_test.rs") {
                    files.push(path);
                }
            }
        }
    }
    files.sort();

    let mut violated = false;
    for path in files {
        let content = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let lines = content.lines().count();
        if lines > MAX_LINES {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            eprintln!(
                "Line-count ratchet violation: {} ({lines} > {MAX_LINES})",
                rel.display()
            );
            violated = true;
        }
    }
    Ok(violated)
}

fn forbidden_for(pkg: &str) -> HashSet<&'static str> {
    match pkg {
        "afflux-domain" => ["tokio", "rusqlite", "tauri", "uniffi", "reqwest"]
            .into_iter()
            .collect(),
        "afflux-service" => ["tauri", "uniffi", "jni"].into_iter().collect(),
        "afflux-desktop" => ["afflux-core", "afflux-store", "rusqlite", "reqwest"]
            .into_iter()
            .collect(),
        _ => HashSet::new(),
    }
}

fn check_boundaries(root: &Path) -> Result<bool, String> {
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("failed to invoke cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let meta: CargoMetadata = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid cargo metadata JSON: {e}"))?;
    validate_package_boundaries(&meta)
}

fn validate_package_boundaries(meta: &CargoMetadata) -> Result<bool, String> {
    let mut violated = false;
    for pkg in &meta.packages {
        let bad = forbidden_for(&pkg.name);
        for dep in &pkg.dependencies {
            if bad.contains(dep.name.as_str()) {
                eprintln!(
                    "Boundary violation: {} must not depend on {}",
                    pkg.name, dep.name
                );
                violated = true;
            }
        }
    }
    Ok(violated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_check_rejects_forbidden_deps_and_allows_valid_ones() {
        let good = CargoMetadata {
            packages: vec![
                CargoPackage {
                    name: "afflux-domain".into(),
                    dependencies: vec![CargoDep {
                        name: "serde".into(),
                    }],
                },
                CargoPackage {
                    name: "afflux-desktop".into(),
                    dependencies: vec![
                        CargoDep {
                            name: "afflux-service".into(),
                        },
                        CargoDep {
                            name: "afflux-ipc".into(),
                        },
                    ],
                },
            ],
        };
        assert!(!validate_package_boundaries(&good).unwrap());

        let bad = CargoMetadata {
            packages: vec![CargoPackage {
                name: "afflux-domain".into(),
                dependencies: vec![CargoDep {
                    name: "tokio".into(),
                }],
            }],
        };
        assert!(validate_package_boundaries(&bad).unwrap());
    }
}
