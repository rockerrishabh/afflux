use afflux_cli::{
    AddRequest, CliError, DownloadOptions, JobView, add_download, daemon_endpoint, data_dir,
    download_dir, list_jobs, open_store, open_store_exclusive, pause_job, reconcile, remove_job,
    resume_download,
};
use afflux_domain::DownloadId;
use afflux_ipc::{IpcJobView, IpcRequest, IpcResponse, client_roundtrip};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const USAGE: &str = "\
afflux — Afflux download manager (Phase 1 CLI)

USAGE:
  afflux add <url> [--dir DIR] [--name NAME] [--segments N] [--limit-rate RATE] [--sha256 HEX|--sha1 HEX|--md5 HEX|--blake3 HEX] [--json]
  afflux list [--json]
  afflux resume <id> [--url NEW_URL] [--limit-rate RATE] [--sha256 HEX|--sha1 HEX|--md5 HEX|--blake3 HEX] [--json]
  afflux pause <id> [--json]
  afflux remove <id> [--json]
  afflux stop

The affluxd daemon is auto-started when needed; downloads continue in the
daemon after this CLI exits — use `afflux pause <id>` to pause a running
download. Without a daemon, downloads run in-process (Ctrl-C pauses).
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

fn view_from_ipc(job: &IpcJobView) -> JobView {
    JobView {
        id: job.id,
        state: job.state.clone(),
        generation: job.generation,
        url: job.url.clone(),
        total_len: job.total_len,
        bytes_committed: job.bytes_committed,
        staging_path: job.staging_path.clone(),
        destination_path: job.destination_path.clone(),
    }
}

async fn daemon_ping(dir: &Path) -> bool {
    matches!(
        client_roundtrip(&daemon_endpoint(dir), &IpcRequest::Ping).await,
        Ok(IpcResponse::Pong)
    )
}

/// Ensures the affluxd daemon is serving on this data dir, spawning the sibling
/// `affluxd` binary detached if necessary. Returns false if no daemon is reachable.
async fn ensure_daemon(dir: &Path) -> bool {
    if daemon_ping(dir).await {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let sibling = exe.with_file_name(if cfg!(windows) {
        "affluxd.exe"
    } else {
        "affluxd"
    });
    if !sibling.is_file() {
        return false;
    }
    let log_path = dir.join("affluxd.log");
    let Ok(log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    else {
        return false;
    };
    let mut cmd = std::process::Command::new(&sibling);
    cmd.env("AFFLUX_DATA_DIR", dir)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The daemon must not inherit our stdio handles — otherwise a parent
        // capturing this CLI's stdout (e.g. a test harness) never observes EOF
        // while the daemon lives. Clear HANDLE_FLAG_INHERIT on our own
        // stdout/stderr before spawning; DETACHED_PROCESS additionally keeps
        // the daemon out of our console control events.
        unsafe {
            use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
            use windows_sys::Win32::System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
            };
            for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let handle = GetStdHandle(id);
                if !handle.is_null() {
                    // SAFETY: clearing the inherit flag on our own std handles.
                    let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    if cmd.spawn().is_err() {
        return false;
    }
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if daemon_ping(dir).await {
            return true;
        }
    }
    false
}

async fn daemon_job(dir: &Path, req: IpcRequest) -> Result<JobView, CliError> {
    match client_roundtrip(&daemon_endpoint(dir), &req).await {
        Ok(IpcResponse::ServiceJob { job }) => Ok(view_from_ipc(&job)),
        Ok(IpcResponse::ServiceError { reason }) => Err(CliError::Message(reason)),
        Ok(other) => Err(CliError::Message(format!(
            "unexpected daemon response: {other:?}"
        ))),
        Err(err) => Err(CliError::Message(format!("daemon IPC failed: {err}"))),
    }
}

/// Parses a byte-per-second rate: plain integer, or K/M/G (×1024^n) / KB/MB/GB (×1000^n).
fn parse_rate(raw: &str) -> Result<u64, CliError> {
    let upper = raw.trim().to_ascii_uppercase();
    let (num, mult) = if let Some(n) = upper.strip_suffix("KIB") {
        (n, 1024)
    } else if let Some(n) = upper.strip_suffix("KB") {
        (n, 1000)
    } else if let Some(n) = upper.strip_suffix('K') {
        (n, 1024)
    } else if let Some(n) = upper.strip_suffix("MIB") {
        (n, 1024 * 1024)
    } else if let Some(n) = upper.strip_suffix("MB") {
        (n, 1000 * 1000)
    } else if let Some(n) = upper.strip_suffix('M') {
        (n, 1024 * 1024)
    } else if let Some(n) = upper.strip_suffix("GIB") {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = upper.strip_suffix("GB") {
        (n, 1000 * 1000 * 1000)
    } else if let Some(n) = upper.strip_suffix('G') {
        (n, 1024 * 1024 * 1024)
    } else {
        (upper.as_str(), 1)
    };
    num.trim()
        .parse::<u64>()
        .map(|v| v.saturating_mul(mult))
        .map_err(|_| CliError::Message(format!("invalid rate: {raw}")))
}

struct ParsedAdd {
    url: String,
    dir: Option<PathBuf>,
    name: Option<String>,
    segments: u32,
    rate_limit_bps: Option<u64>,
    expected_hash: Option<(afflux_core::HashKind, String)>,
    headers: Vec<(String, String)>,
}

fn hash_flag_kind(flag: &str) -> Option<afflux_core::HashKind> {
    afflux_core::HashKind::from_name(flag.strip_prefix("--")?)
}

fn parse_resume_url(args: &[String]) -> Result<Option<String>, CliError> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--url" {
            let raw = iter
                .next()
                .ok_or_else(|| CliError::Message("--url requires a value".to_owned()))?;
            return Ok(Some(raw.clone()));
        }
    }
    Ok(None)
}

fn parse_resume_hash(args: &[String]) -> Result<Option<(afflux_core::HashKind, String)>, CliError> {
    let mut found: Option<(afflux_core::HashKind, String)> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(kind) = hash_flag_kind(arg) {
            if found.is_some() {
                return Err(CliError::Message(
                    "hash flags are mutually exclusive".to_owned(),
                ));
            }
            let raw = iter
                .next()
                .ok_or_else(|| CliError::Message(format!("{arg} requires a value")))?;
            found = Some((kind, raw.clone()));
        }
    }
    Ok(found)
}

fn parse_add(args: &[String]) -> Result<ParsedAdd, CliError> {
    let mut url = None;
    let mut dir = None;
    let mut name = None;
    let mut segments = 8u32;
    let mut rate_limit_bps = None;
    let mut expected_hash: Option<(afflux_core::HashKind, String)> = None;
    let mut headers: Vec<(String, String)> = Vec::new();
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
            "--limit-rate" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Message("--limit-rate requires a value".into()))?;
                rate_limit_bps = Some(parse_rate(raw)?);
            }
            "--header" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Message("--header requires a value".into()))?;
                let (name, value) = raw.split_once(':').ok_or_else(|| {
                    CliError::Message("--header value must be 'Name: Value'".into())
                })?;
                headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
            flag if hash_flag_kind(flag).is_some() => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Message(format!("{flag} requires a value")))?;
                if expected_hash.is_some() {
                    return Err(CliError::Message(
                        "hash flags are mutually exclusive".to_owned(),
                    ));
                }
                expected_hash = Some((hash_flag_kind(flag).expect("checked"), raw.clone()));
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
    if !headers.is_empty() {
        let encoded = serde_json::to_string(&headers)
            .map_err(|e| CliError::Message(format!("invalid --header value: {e}")))?;
        afflux_core::parse_header_pairs_json(&encoded).map_err(CliError::Message)?;
    }
    Ok(ParsedAdd {
        url: url.ok_or_else(|| CliError::Message("add requires a URL".into()))?,
        dir,
        name,
        segments,
        rate_limit_bps,
        expected_hash,
        headers,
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

fn parse_resume_rate(args: &[String]) -> Result<Option<u64>, CliError> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--limit-rate" {
            let raw = iter
                .next()
                .ok_or_else(|| CliError::Message("--limit-rate requires a value".into()))?;
            return parse_rate(raw).map(Some);
        }
    }
    Ok(None)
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
    if !matches!(
        cmd.as_str(),
        "add" | "list" | "resume" | "pause" | "remove" | "stop"
    ) {
        eprintln!("error: unknown command {cmd}\n\n{USAGE}");
        return Ok(2);
    }
    let rest: Vec<String> = args[1..].to_vec();
    let dir = data_dir();

    if cmd == "stop" {
        match client_roundtrip(&daemon_endpoint(&dir), &IpcRequest::Shutdown).await {
            Ok(IpcResponse::ShutdownOk) => println!("affluxd stopped"),
            Ok(_) => println!("affluxd not running"),
            Err(_) => println!("affluxd not running"),
        }
        return Ok(0);
    }

    // Fast path: talk to the daemon when one is (or can be) running.
    // `list` never spawns a daemon just to read.
    let daemon_reachable = if cmd == "list" {
        daemon_ping(&dir).await
    } else {
        ensure_daemon(&dir).await
    };
    if daemon_reachable {
        match cmd.as_str() {
            "list" => {
                match client_roundtrip(&daemon_endpoint(&dir), &IpcRequest::ListDownloads).await {
                    Ok(IpcResponse::ServiceJobList { jobs }) => {
                        let views: Vec<JobView> = jobs.iter().map(view_from_ipc).collect();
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
                        return Ok(0);
                    }
                    Ok(IpcResponse::ServiceError { reason }) => {
                        return Err(CliError::Message(reason));
                    }
                    Ok(other) => {
                        return Err(CliError::Message(format!(
                            "unexpected daemon response: {other:?}"
                        )));
                    }
                    Err(err) => {
                        return Err(CliError::Message(format!("daemon IPC failed: {err}")));
                    }
                }
            }
            "add" => {
                let parsed = parse_add(&rest)?;
                let view = daemon_job(
                    &dir,
                    IpcRequest::AddDownload {
                        url: parsed.url,
                        dir: parsed.dir.map(|p| p.to_string_lossy().into_owned()),
                        name: parsed.name,
                        segments: parsed.segments.max(1),
                        rate_limit_bps: parsed.rate_limit_bps,
                        hash_kind: parsed
                            .expected_hash
                            .as_ref()
                            .map(|(kind, _)| kind.as_str().to_owned()),
                        hash_value: parsed.expected_hash.as_ref().map(|(_, hex)| hex.clone()),
                        headers: parsed.headers,
                    },
                )
                .await?;
                print_view(&view, json)?;
                return Ok(0);
            }
            "resume" => {
                let id = parse_id(&rest, "resume")?;
                let rate_limit_bps = parse_resume_rate(&rest)?;
                let hash = parse_resume_hash(&rest)?;
                let view = daemon_job(
                    &dir,
                    IpcRequest::ResumeDownload {
                        id: id.0,
                        rate_limit_bps,
                        hash_kind: hash.as_ref().map(|(kind, _)| kind.as_str().to_owned()),
                        hash_value: hash.as_ref().map(|(_, hex)| hex.clone()),
                        url: parse_resume_url(&rest)?,
                    },
                )
                .await?;
                print_view(&view, json)?;
                return Ok(0);
            }
            "pause" => {
                let id = parse_id(&rest, "pause")?;
                let view = daemon_job(&dir, IpcRequest::PauseDownload { id: id.0 }).await?;
                print_view(&view, json)?;
                return Ok(0);
            }
            "remove" => {
                let id = parse_id(&rest, "remove")?;
                let view = daemon_job(&dir, IpcRequest::RemoveDownload { id: id.0 }).await?;
                print_view(&view, json)?;
                return Ok(0);
            }
            _ => unreachable!(),
        }
    }

    // Direct fallback: no daemon available — run in-process against the store.
    let mut _lock_holder = None;
    let (mut store, data_dir_path) = if cmd == "list" {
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
                rate_limit_bps: parsed.rate_limit_bps,
                expected_hash: parsed.expected_hash,
                headers: parsed.headers,
            };
            let (view, _outcome) =
                add_download(&mut store, &data_dir_path, &req, &mut opts).await?;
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
            if let Some(rate) = parse_resume_rate(&rest)?.filter(|r| *r > 0) {
                opts.rate_limiter = Some(Arc::new(afflux_core::TokenBucket::new(rate)));
            }
            if let Some(hash) = parse_resume_hash(&rest)? {
                opts.expected_hash = Some(hash);
            }
            let url_override = parse_resume_url(&rest)?;
            let (view, _outcome) = resume_download(
                &mut store,
                &data_dir_path,
                id,
                url_override.as_deref(),
                &mut opts,
            )
            .await?;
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
