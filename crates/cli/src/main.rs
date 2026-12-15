use afflux_cli::{
    AddRequest, CliError, DownloadOptions, JobView, add_download, download_dir, list_jobs,
    open_store, open_store_exclusive, pause_job, reconcile, remove_job, resume_download,
};
use afflux_domain::DownloadId;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const USAGE: &str = "\
afflux — Afflux download manager (standalone Phase 1 CLI)

USAGE:
  afflux add <url> [--dir DIR] [--name NAME] [--segments N] [--json]
  afflux list [--json]
  afflux resume <id> [--json]
  afflux pause <id> [--json]
  afflux remove <id> [--json]

Notes:
  Downloads run in-process; Ctrl-C pauses at the last SQLite checkpoint.
  Data dir: $AFFLUX_DATA_DIR (OS app-data dir by default).
  Destination dir: $AFFLUX_DOWNLOAD_DIR or ~/Downloads by default.";

fn print_view(view: &JobView, json: bool) -> Result<(), CliError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(view).map_err(CliError::from)?
        );
    } else {
        match view.total_len {
            Some(total) => println!(
                "#{} {} {}/{} {}",
                view.id, view.state, view.bytes_committed, total, view.destination_path
            ),
            None => println!(
                "#{} {} {} bytes {}",
                view.id, view.state, view.bytes_committed, view.destination_path
            ),
        }
    }
    Ok(())
}

struct ParsedAdd {
    url: String,
    dir: Option<PathBuf>,
    name: Option<String>,
    segments: u32,
}

fn parse_add(args: &[String]) -> Result<ParsedAdd, CliError> {
    let mut url = None;
    let mut dir = None;
    let mut name = None;
    let mut segments = 8u32;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                dir = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    CliError::Message("--dir requires a value".into())
                })?));
            }
            "--name" => {
                i += 1;
                name = Some(
                    args.get(i)
                        .ok_or_else(|| CliError::Message("--name requires a value".into()))?
                        .clone(),
                );
            }
            "--segments" => {
                i += 1;
                segments = args
                    .get(i)
                    .ok_or_else(|| CliError::Message("--segments requires a value".into()))?
                    .parse()
                    .map_err(|_| CliError::Message("--segments must be a number".into()))?;
            }
            other if other.starts_with("--") => {
                return Err(CliError::Message(format!("unknown flag {other}")));
            }
            other => {
                if url.is_some() {
                    return Err(CliError::Message("add takes exactly one URL".into()));
                }
                url = Some(other.to_owned());
            }
        }
        i += 1;
    }
    Ok(ParsedAdd {
        url: url.ok_or_else(|| CliError::Message("add requires a URL".into()))?,
        dir,
        name,
        segments,
    })
}

fn parse_id(args: &[String], cmd: &str) -> Result<DownloadId, CliError> {
    let raw = args
        .first()
        .ok_or_else(|| CliError::Message(format!("{cmd} requires a job id")))?;
    raw.parse::<u64>()
        .map(DownloadId)
        .map_err(|_| CliError::Message(format!("invalid job id: {raw}")))
}

#[tokio::main]
async fn main() {
    std::process::exit(match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    });
}

async fn run() -> Result<i32, CliError> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let json = {
        let mut found = false;
        args.retain(|a| {
            if a == "--json" {
                found = true;
                false
            } else {
                true
            }
        });
        found
    };
    let Some(cmd) = args.first().cloned() else {
        println!("{USAGE}");
        return Ok(2);
    };
    if cmd == "help" || cmd == "--help" || cmd == "-h" {
        println!("{USAGE}");
        return Ok(0);
    }
    if !matches!(cmd.as_str(), "add" | "list" | "resume" | "pause" | "remove") {
        eprintln!("error: unknown command {cmd}\n\n{USAGE}");
        return Ok(2);
    }
    let rest: Vec<String> = args[1..].to_vec();

    // Mutating commands take the exclusive data-dir lock; `list` is read-only and lock-free.
    // Note: `pause` from a second process therefore fails cleanly while a download is
    // running in-process (it cannot safely cancel another process's engine yet).
    let mut _lock_holder = None;
    let (mut store, data_dir) = if cmd == "list" {
        open_store()?
    } else {
        let (store, dir, lock) = open_store_exclusive()?;
        _lock_holder = Some(lock);
        (store, dir)
    };
    let report = reconcile(&mut store)?;
    if !json && (report.finalized > 0 || report.stale_paused > 0) {
        eprintln!(
            "reconciled: {} finalized, {} stale paused",
            report.finalized, report.stale_paused
        );
    }

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = Arc::clone(&cancel);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.store(true, Ordering::Relaxed);
            }
        });
    }
    let mut opts = DownloadOptions {
        checkpoint_interval: Duration::from_millis(250),
        cancel: Arc::clone(&cancel),
        on_progress: if json {
            Some(Arc::new(|_, _| {}))
        } else {
            None
        },
        ..DownloadOptions::default()
    };

    match cmd.as_str() {
        "add" => {
            let parsed = parse_add(&rest)?;
            opts.segments_count = parsed.segments.max(1);
            let default_dir = download_dir();
            let req = AddRequest {
                url: parsed.url,
                dir: parsed.dir.or(Some(default_dir)),
                name: parsed.name,
            };
            let (view, _outcome) = add_download(&mut store, &data_dir, &req, &mut opts).await?;
            print_view(&view, json)?;
            let _ = std::io::stdout().flush();
        }
        "list" => {
            let views = list_jobs(&store)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&views).map_err(CliError::from)?
                );
            } else if views.is_empty() {
                println!("no downloads");
            } else {
                for view in &views {
                    print_view(view, false)?;
                }
            }
        }
        "resume" => {
            let id = parse_id(&rest, "resume")?;
            let (view, _outcome) = resume_download(&mut store, id, &mut opts).await?;
            print_view(&view, json)?;
        }
        "pause" => {
            let id = parse_id(&rest, "pause")?;
            let view = pause_job(&mut store, id)?;
            print_view(&view, json)?;
        }
        "remove" => {
            let id = parse_id(&rest, "remove")?;
            let view = remove_job(&mut store, id)?;
            print_view(&view, json)?;
        }
        _ => unreachable!(),
    }
    Ok(0)
}
