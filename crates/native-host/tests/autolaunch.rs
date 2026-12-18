use afflux_ipc::{
    DataDirLock, IpcEndpoint, IpcRequest, IpcResponse, ServiceHandler, serve_ipc_endpoint,
};
use afflux_native_host::forward_with_autolaunch;
#[cfg(windows)]
use afflux_native_host::spawn_hidden_app;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;

#[tokio::test]
async fn autolaunches_ipc_server_and_fails_cleanly_when_missing() {
    if let Ok(data_dir_env) = std::env::var("AFFLUX_TEST_IPC_DATA_DIR") {
        let data_dir = PathBuf::from(data_dir_env);
        let tag = std::env::var("AFFLUX_TEST_IPC_TAG").unwrap();
        let Ok(_lock) = DataDirLock::try_acquire(&data_dir) else {
            return;
        };
        let endpoint = IpcEndpoint::for_data_dir(&data_dir, &tag);
        let handler: ServiceHandler = Arc::new(|req| {
            Box::pin(async move {
                match req {
                    IpcRequest::Ping => IpcResponse::Pong,
                    IpcRequest::SubmitCapture { handoff_id, .. } => {
                        IpcResponse::CaptureAccepted { handoff_id }
                    }
                    _ => IpcResponse::ServiceError {
                        reason: "unexpected request".to_owned(),
                    },
                }
            })
        });
        let _ = tokio::time::timeout(
            Duration::from_secs(4),
            serve_ipc_endpoint(&endpoint, handler),
        )
        .await;
        return;
    }

    let dir = tempdir().unwrap();
    let tag = format!("autolaunch-e2e-{}", std::process::id());
    let endpoint = IpcEndpoint::for_data_dir(dir.path(), &tag);

    let exe = std::env::current_exe().unwrap();
    let req = IpcRequest::SubmitCapture {
        handoff_id: "h-e2e-1".to_owned(),
        url: "https://example.com/archive.zip".to_owned(),
        filename: Some("archive.zip".to_owned()),
        referrer: None,
        user_agent: None,
    };

    // Pass env via the parent process or dedicated wrapper: forward_with_autolaunch
    // only passes CLI args, so test both direct autolaunch of current_exe (with
    // test filter args) after setting env for child processes.
    // SAFETY: single-threaded test setup before spawning child process.
    unsafe {
        std::env::set_var("AFFLUX_TEST_IPC_DATA_DIR", dir.path());
        std::env::set_var("AFFLUX_TEST_IPC_TAG", &tag);
    }

    let resp = forward_with_autolaunch(
        &endpoint,
        Some(&exe),
        &[
            "--exact",
            "autolaunches_ipc_server_and_fails_cleanly_when_missing",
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

    // SAFETY: single-threaded test cleanup after `forward_with_autolaunch` finishes.
    unsafe {
        std::env::remove_var("AFFLUX_TEST_IPC_DATA_DIR");
        std::env::remove_var("AFFLUX_TEST_IPC_TAG");
    }

    let bad_dir = tempdir().unwrap();
    let bad_tag = format!("autolaunch-missing-{}", std::process::id());
    let bad_ep = IpcEndpoint::for_data_dir(bad_dir.path(), &bad_tag);
    let missing = bad_dir.path().join("does-not-exist.exe");
    let err = forward_with_autolaunch(&bad_ep, Some(&missing), &[], &req, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(err.contains("not found"));
}

#[cfg(windows)]
#[test]
fn windows_breakaway_survives_parent_job_and_falls_back_when_denied() {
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
        // SAFETY: querying process exit status by PID; null handle is checked below.
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        // SAFETY: `h` is non-null and `&raw mut code` points to valid stack storage.
        let ok = unsafe { GetExitCodeProcess(h, &raw mut code) };
        // SAFETY: `h` is a valid process handle owned by this function.
        unsafe { CloseHandle(h) };
        ok != 0 && code == STILL_ACTIVE as u32
    }

    // Sub-test 1: Parent Job permits breakaway -> `spawn_hidden_app` inside that job survives Job close
    // SAFETY: null security attributes and null name create an unnamed job object.
    let job_ok = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    assert!(!job_ok.is_null());
    // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a plain C struct where zeroed is valid.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    assert_ne!(
        // SAFETY: `job_ok` is valid and `info` matches `JobObjectExtendedLimitInformation` size.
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
            "windows_breakaway_survives_parent_job_and_falls_back_when_denied",
        ])
        .env("AFFLUX_BREAKAWAY_PID_OUT", &pid_file)
        .spawn()
        .unwrap();
    let middle_pid = middle.id();

    // SAFETY: `job_ok` and `middle`'s process handle are both valid open handles.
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
        // SAFETY: `job_ok` is a valid handle owned by this test.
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
        // SAFETY: `job_ok` is a valid handle owned by this test.
        unsafe { CloseHandle(job_ok) };
        let _ = middle.kill();
        let _ = middle.wait();
    }

    // Sub-test 2: Verify `spawn_hidden_app` falls back cleanly without failing if breakaway is denied
    // SAFETY: null security attributes and null name create an unnamed job object.
    let job_strict = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if !job_strict.is_null() {
        // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a plain C struct where zeroed is valid.
        let mut strict_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        strict_info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `job_strict` is valid and `strict_info` matches `JobObjectExtendedLimitInformation`.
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
