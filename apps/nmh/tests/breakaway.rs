use afflux_ipc::{
    ClientKind, Command, DEFAULT_MAX_FRAME_SIZE, Envelope, HandshakeRequest, IpcStream,
    NMH_MAX_RESPONSE_SIZE, PROTOCOL_VERSION, ResponsePayload, read_json, write_json,
};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command as TokioCommand;

fn test_endpoint(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\afflux-nmh-{tag}-{nanos}")
    }
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("afflux-nmh-{tag}-{nanos}"))
            .join("afflux.sock")
            .to_string_lossy()
            .into_owned()
    }
}

fn find_affluxd_bin() -> PathBuf {
    let nmh_bin = PathBuf::from(env!("CARGO_BIN_EXE_afflux-nmh"));
    let name = if cfg!(windows) {
        "affluxd.exe"
    } else {
        "affluxd"
    };
    let sibling = nmh_bin.parent().unwrap().join(name);
    if sibling.exists() {
        return sibling;
    }
    // In cargo test, affluxd might need to be built first; fall back clearly.
    sibling
}

#[tokio::test]
async fn daemon_launched_by_nmh_survives_port_close() {
    let daemon_bin = find_affluxd_bin();
    if !daemon_bin.exists() {
        eprintln!(
            "Skipping breakaway test because {} is not built yet (build with cargo build -p affluxd)",
            daemon_bin.display()
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let dl_dir = tmp.path().join("downloads");
    let endpoint = test_endpoint("breakaway");

    let mut nmh = TokioCommand::new(env!("CARGO_BIN_EXE_afflux-nmh"))
        .arg("--endpoint")
        .arg(&endpoint)
        .arg("--daemon-bin")
        .arg(&daemon_bin)
        .arg(format!("--daemon-arg=--data-dir={}", data_dir.display()))
        .arg(format!("--daemon-arg=--download-dir={}", dl_dir.display()))
        .arg("--daemon-arg=--session-only-auth")
        // Verify Chrome/Edge browser-passed positional origin and --parent-window flags are accepted.
        .arg("chrome-extension://abcdefghijklmnopabcdefghijklmnop/")
        .arg("--parent-window=12345")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn afflux-nmh");

    let mut nmh_in = nmh.stdin.take().unwrap();
    let mut nmh_out = nmh.stdout.take().unwrap();

    // Send Ping through NMH -> triggers auto-start of affluxd with breakaway + null stdio.
    let ping = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 1,
        command: Command::Ping,
    };
    write_json(&mut nmh_in, &ping, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap();

    let resp: serde_json::Value = read_json(&mut nmh_out, NMH_MAX_RESPONSE_SIZE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp["kind"], "response");

    // In restricted Windows job objects (such as some CI/IDE runners) that deny
    // CREATE_BREAKAWAY_FROM_JOB, afflux-nmh MUST refuse to spawn a killable daemon
    // and return an error cleanly.
    if resp["payload"]["status"] == "error" && cfg!(windows) {
        assert_eq!(resp["payload"]["code"], "internal");
        assert!(
            IpcStream::connect(&endpoint).await.is_err(),
            "afflux-nmh must not spawn a daemon when breakaway is refused"
        );
        // Verify NMH still enforces the command allowlist on Shutdown.
        let shutdown_req = Envelope::Request {
            v: PROTOCOL_VERSION,
            id: 2,
            command: Command::Shutdown,
        };
        write_json(&mut nmh_in, &shutdown_req, DEFAULT_MAX_FRAME_SIZE)
            .await
            .unwrap();
        let denied: serde_json::Value = read_json(&mut nmh_out, NMH_MAX_RESPONSE_SIZE)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(denied["payload"]["code"], "forbidden");
        drop(nmh_in);
        drop(nmh_out);
        let _ = tokio::time::timeout(Duration::from_secs(5), nmh.wait()).await;
        // Safe refusal is correct product behavior, but a green test here
        // proves nothing about daemon survival. Fail unless the environment
        // explicitly opts into accepting refusal (AFFLUX_ALLOW_BREAKAWAY_REFUSAL=1).
        if std::env::var("AFFLUX_ALLOW_BREAKAWAY_REFUSAL").is_ok_and(|v| v == "1") {
            eprintln!(
                "Host Windows job object denied CREATE_BREAKAWAY_FROM_JOB; verified safe refusal + allowlist (opted in via AFFLUX_ALLOW_BREAKAWAY_REFUSAL)"
            );
            return;
        }
        panic!(
            "CREATE_BREAKAWAY_FROM_JOB was refused by the host job object, so \
             daemon survival after NMH close was NOT proven. Run the test \
             outside a restrictive job, or set AFFLUX_ALLOW_BREAKAWAY_REFUSAL=1 \
             to accept the safe-refusal path."
        );
    }

    assert_eq!(resp["payload"]["status"], "pong");

    // Verify NMH rejects privileged command (Shutdown).
    let shutdown_req = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 2,
        command: Command::Shutdown,
    };
    write_json(&mut nmh_in, &shutdown_req, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap();
    let denied: serde_json::Value = read_json(&mut nmh_out, NMH_MAX_RESPONSE_SIZE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(denied["payload"]["status"], "error");
    assert_eq!(denied["payload"]["code"], "forbidden");

    // Close the NMH port and wait for afflux-nmh to exit.
    drop(nmh_in);
    drop(nmh_out);
    let _ = tokio::time::timeout(Duration::from_secs(5), nmh.wait())
        .await
        .expect("afflux-nmh should exit cleanly");

    // affluxd MUST still be alive and responding!
    let mut direct = IpcStream::connect(&endpoint)
        .await
        .expect("affluxd must survive NMH closing");
    let hs = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 10,
        command: Command::Handshake(HandshakeRequest {
            protocol_version: PROTOCOL_VERSION,
            client: ClientKind::Cli,
            client_version: "test".into(),
        }),
    };
    write_json(&mut direct, &hs, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap();
    let _hs_resp: Envelope = read_json(&mut direct, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap()
        .unwrap();

    let ping2 = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 11,
        command: Command::Ping,
    };
    write_json(&mut direct, &ping2, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap();
    let pong: Envelope = read_json(&mut direct, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        pong,
        Envelope::Response {
            id: 11,
            payload: ResponsePayload::Pong,
            ..
        }
    ));

    // Cleanly shut down the detached affluxd instance.
    let stop = Envelope::Request {
        v: PROTOCOL_VERSION,
        id: 12,
        command: Command::Shutdown,
    };
    write_json(&mut direct, &stop, DEFAULT_MAX_FRAME_SIZE)
        .await
        .unwrap();
    let _ = read_json::<_, Envelope>(&mut direct, DEFAULT_MAX_FRAME_SIZE).await;
}
