mod android;
mod changes;
mod guardrails;
mod release;

use std::path::{Path, PathBuf};
use std::process::Command;

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives directly under workspace root")
        .to_path_buf()
}

pub fn run_cmd(cmd: &mut Command) -> Result<(), String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    println!("+ {program} {}", args.join(" "));
    let status = cmd
        .status()
        .map_err(|e| format!("failed to spawn {program}: {e}"))?;
    if !status.success() {
        return Err(format!("{program} exited with {status}"));
    }
    Ok(())
}

fn print_usage() {
    eprintln!(
        "\
Usage: cargo xtask <command> [args]

Commands:
  check-guardrails       Check 1,000-line file ratchet and crate dependency boundaries
  ci-changes             Detect changed surfaces (rust/android/extension/desktop) for CI
  build-android          Build Android JNI libs, UniFFI Kotlin bindings, and APKs
  init-android-keystore  Generate a self-signed Android release keystore via keytool
  release <subcommand>   CI release helpers (validate-tag, amo-download, package-ext,
                         package-binaries, verify-updates, sha256sums)"
    );
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        print_usage();
        std::process::exit(2);
    };
    let rest: Vec<String> = args.collect();
    let res = match cmd.as_str() {
        "check-guardrails" => guardrails::cmd(&rest),
        "ci-changes" => changes::cmd(&rest),
        "build-android" => android::cmd_build(&rest),
        "init-android-keystore" => android::cmd_init_keystore(&rest),
        "release" => release::cmd(&rest).await,
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(format!("unknown xtask command: {other}")),
    };
    if let Err(err) = res {
        eprintln!("xtask error: {err}");
        std::process::exit(1);
    }
}
