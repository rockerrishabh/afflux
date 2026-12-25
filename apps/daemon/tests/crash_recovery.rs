use afflux_ipc::{
    AddDownloadRequest, ClientKind, Command, DEFAULT_MAX_FRAME_SIZE, DownloadState, Envelope,
    HandshakeRequest, IpcStream, OverwriteMode, PROTOCOL_VERSION, ResponsePayload, read_json,
    write_json,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::process::{Child, Command as StdCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

fn test_endpoint(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\afflux-daemon-{tag}-{nanos}")
    }
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("afflux-daemon-{tag}-{nanos}"))
            .join("afflux.sock")
            .to_string_lossy()
            .into_owned()
    }
}

fn spawn_daemon(
    data_dir: &std::path::Path,
    download_dir: &std::path::Path,
    endpoint: &str,
) -> Child {
    let bin = env!("CARGO_BIN_EXE_affluxd");
    StdCommand::new(bin)
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--download-dir")
        .arg(download_dir)
        .arg("--endpoint")
        .arg(endpoint)
        .arg("--session-only-auth")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn affluxd")
}

async fn connect_and_handshake(endpoint: &str) -> IpcStream {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match IpcStream::connect(endpoint).await {
            Ok(s) => break s,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => panic!("failed connecting to affluxd at {endpoint}: {e}"),
        }
    };
    let hs = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 1,
        command: Command::Handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            client: ClientKind::Cli,
            client_version: "test".into(),
        }),
    };
    write_json(&mut stream, &hs, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap();
    let resp: Envelope = read_json(&mut stream, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        resp,
        Envelope::Response {
            payload: ResponsePayload::Handshake(_),
            ..
        }
    ));
    stream
}

async fn send_cmd(stream: &mut IpcStream, id: u64, command: Command) -> ResponsePayload {
    let env = Envelope::Request {
        v: PROTOCOL_VERSION,
        id,
        command,
    };
    write_json(stream, &env, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap();
    match read_json(stream, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap()
        .unwrap()
    {
        Envelope::Response { payload, .. } => payload,
        other => panic!("unexpected envelope: {other:?}"),
    }
}

struct StallServer {
    data: Vec<u8>,
    stall_after: usize,
    released: AtomicBool,
    notify: Notify,
}

async fn spawn_stall_server(state: Arc<StallServer>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let st = state.clone();
            tokio::spawn(async move {
                let _ = handle_stall_conn(stream, st).await;
            });
        }
    });
    addr
}

async fn handle_stall_conn(mut stream: TcpStream, state: Arc<StallServer>) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let req = String::from_utf8_lossy(&buf);
    let mut range_hdr = None;
    for line in req.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("range")
        {
            range_hdr = Some(v.trim().to_string());
        }
    }
    let total = state.data.len();
    let (start, end) = if let Some(r) = range_hdr
        && let Some(spec) = r.strip_prefix("bytes=")
        && let Some((s, e)) = spec.split_once('-')
    {
        let s: usize = s.parse().unwrap_or(0);
        let e: usize = if e.is_empty() {
            total - 1
        } else {
            e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
        };
        (s, e)
    } else {
        (0, total - 1)
    };
    let slice = &state.data[start..=end];
    let resp = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"crash-test-v1\"\r\nConnection: close\r\n\r\n",
        slice.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    if slice.len() == 1 || state.released.load(Ordering::SeqCst) {
        stream.write_all(slice).await?;
        stream.flush().await?;
        return Ok(());
    }
    let first = state.stall_after.min(slice.len());
    stream.write_all(&slice[..first]).await?;
    stream.flush().await?;
    // Hold connection open until killed & released for restart.
    state.notify.notified().await;
    Ok(())
}

#[tokio::test]
async fn hard_kill_and_restart_resumes_to_matching_sha256() {
    // Multi-connection on purpose: checkpoint integrity must hold when
    // several segment workers write concurrently (not just the 1-conn path).
    let payload: Vec<u8> = (0..6 * 1024 * 1024 + 512 * 1024)
        .map(|i| ((i * 17) % 251) as u8)
        .collect();
    let expected_sha = Sha256::digest(&payload);

    let state = Arc::new(StallServer {
        data: payload.clone(),
        stall_after: 1024 * 1024 + 1024, // > 1 MiB triggers durable checkpoint!
        released: AtomicBool::new(false),
        notify: Notify::new(),
    });
    let addr = spawn_stall_server(state.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let dl_dir = tmp.path().join("downloads");
    let ep1 = test_endpoint("crash1");
    let mut daemon1 = spawn_daemon(&data_dir, &dl_dir, &ep1);
    let mut client1 = connect_and_handshake(&ep1).await;

    let resp = send_cmd(
        &mut client1,
        2,
        Command::AddDownload(AddDownloadRequest {
            url: format!("http://{addr}/crash.bin"),
            output_dir: None,
            filename: Some("crash.bin".into()),
            connections: Some(4),
            overwrite_mode: Some(OverwriteMode::Overwrite),
            post_action: None,
            expected_checksum: None,
            speed_limit_bps: 0,
            category: None,
            queue_id: None,
            priority: 0,
            headers: BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
        }),
    )
    .await;
    let dl_id = match resp {
        ResponsePayload::Download(info) => info.id,
        other => panic!("unexpected add response: {other:?}"),
    };

    // Wait until > 1 MiB has been durably checkpointed to SQLite.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let ResponsePayload::Download(info) =
            send_cmd(&mut client1, 3, Command::GetDownload { id: dl_id }).await
            && info.downloaded_bytes >= 1024 * 1024
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "checkpoint never reached 1 MiB"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Hard kill affluxd! (TerminateProcess on Windows / SIGKILL on Unix).
    let _ = daemon1.kill();
    let _ = daemon1.wait();

    // Release server so restarted affluxd can finish downloading cleanly.
    state.released.store(true, Ordering::SeqCst);
    state.notify.notify_waiters();

    let ep2 = test_endpoint("crash2");
    let mut daemon2 = spawn_daemon(&data_dir, &dl_dir, &ep2);
    let mut client2 = connect_and_handshake(&ep2).await;

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let ResponsePayload::Download(info) =
            send_cmd(&mut client2, 4, Command::GetDownload { id: dl_id }).await
            && info.state == DownloadState::Completed
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "restarted affluxd did not finish download"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let _ = send_cmd(&mut client2, 5, Command::Shutdown).await;
    let _ = daemon2.wait();

    let actual = std::fs::read(dl_dir.join("crash.bin")).expect("final file exists");
    assert_eq!(actual.len(), payload.len());
    let actual_sha = Sha256::digest(&actual);
    assert_eq!(actual_sha.as_slice(), expected_sha.as_slice());
}
