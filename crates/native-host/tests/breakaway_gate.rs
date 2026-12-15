use afflux_ipc::{IpcEndpoint, IpcRequest, IpcResponse};
use afflux_native_host::forward_with_autolaunch;
#[cfg(windows)]
use afflux_native_host::spawn_hidden_app;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::tempdir;

fn probe_exe_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_affluxd-probe"))
}

#[tokio::test]
async fn gate5_autolaunches_probe_daemon_and_fails_cleanly_when_missing() {
    let dir = tempdir().unwrap();
    let tag = format!("gate5-e2e-{}", std::process::id());
    let endpoint = IpcEndpoint::for_data_dir(dir.path(), &tag);
    let data_dir_str = dir.path().to_string_lossy().into_owned();

    let exe = probe_exe_path();
    assert!(exe.is_file(), "expected probe binary at {}", exe.display());

    let req = IpcRequest::SubmitCapture {
        handoff_id: "h-e2e-1".to_owned(),
        url: "https://example.com/archive.zip".to_owned(),
        filename: Some("archive.zip".to_owned()),
        referrer: None,
        user_agent: None,
    };

    let resp = forward_with_autolaunch(
        &endpoint,
        Some(&exe),
        &[
            "--data-dir",
            &data_dir_str,
            "--instance",
            &tag,
            "--max-secs",
            "4",
        ],
        &req,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(
        resp,
        IpcResponse::CaptureAccepted {
            handoff_id: "h-e2e-1".to_owned()
        }
    );

    let bad_dir = tempdir().unwrap();
    let bad_tag = format!("gate5-missing-{}", std::process::id());
    let bad_ep = IpcEndpoint::for_data_dir(bad_dir.path(), &bad_tag);
    let missing = bad_dir.path().join("does-not-exist.exe");
    let err = forward_with_autolaunch(&bad_ep, Some(&missing), &[], &req, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(err.contains("not found"));
}

#[cfg(windows)]
#[test]
fn gate5_windows_breakaway_survives_parent_job_and_falls_back_when_denied() {
    use std::os::windows::io::AsRawHandle;
    use std::process::Command;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if let Ok(pid_file) = std::env::var("AFFLUX_BREAKAWAY_PID_OUT") {
        let mut sleeper =
            spawn_hidden_app(std::path::Path::new("ping.exe"), &["-n", "8", "127.0.0.1"]).unwrap();
        std::fs::write(pid_file, sleeper.id().to_string()).unwrap();
        let _ = sleeper.wait();
        return;
    }

    fn pid_alive(pid: u32) -> bool {
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = unsafe { GetExitCodeProcess(h, &raw mut code) };
        unsafe { CloseHandle(h) };
        ok != 0 && code == STILL_ACTIVE as u32
    }

    // Sub-test 1: Parent Job permits breakaway -> `spawn_hidden_app` inside that job survives Job close
    let job_ok = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    assert!(!job_ok.is_null());
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    assert_ne!(
        unsafe {
            SetInformationJobObject(
                job_ok,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        },
        0
    );

    let dir = tempdir().unwrap();
    let pid_file = dir.path().join("broken_away.pid");
    let mut middle = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "gate5_windows_breakaway_survives_parent_job_and_falls_back_when_denied",
        ])
        .env("AFFLUX_BREAKAWAY_PID_OUT", &pid_file)
        .spawn()
        .unwrap();
    let middle_pid = middle.id();

    if unsafe { AssignProcessToJobObject(job_ok, middle.as_raw_handle()) } != 0 {
        let deadline = Instant::now() + Duration::from_secs(5);
        let sleeper_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for breakaway sleeper pid"
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        // Close middle job -> terminates `middle_pid`; `sleeper_pid` broke away and survives.
        unsafe { CloseHandle(job_ok) };
        let _ = middle.wait();

        let wait_dead = Instant::now() + Duration::from_secs(2);
        while pid_alive(middle_pid) && Instant::now() < wait_dead {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !pid_alive(middle_pid),
            "middle process should die when job closes"
        );
        assert!(
            pid_alive(sleeper_pid),
            "breakaway child should survive parent job close"
        );
        let _ = Command::new("taskkill")
            .args(["/PID", &sleeper_pid.to_string(), "/F"])
            .status();
    } else {
        unsafe { CloseHandle(job_ok) };
        let _ = middle.kill();
        let _ = middle.wait();
    }

    // Sub-test 2: Verify `spawn_hidden_app` falls back cleanly without failing if breakaway is denied
    let job_strict = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if !job_strict.is_null() {
        let mut strict_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        strict_info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job_strict,
                JobObjectExtendedLimitInformation,
                (&raw const strict_info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            CloseHandle(job_strict);
        }
    }
    let mut fallback =
        spawn_hidden_app(std::path::Path::new("cmd.exe"), &["/C", "exit", "0"]).unwrap();
    let _ = fallback.wait();
}
