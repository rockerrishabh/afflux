use std::io;
use std::process::{Child, Command};

/// Supervises a helper subprocess and all of its descendants so cancellation
/// or parent exit terminates the entire tree with zero orphan processes (`I-11`).
pub struct ProcessTreeChild {
    child: Child,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}

impl ProcessTreeChild {
    pub fn spawn(mut cmd: Command) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };

            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);

            // SAFETY: null security attributes and null name create an unnamed job object.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }

            // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a plain C struct where all-zero is valid.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            // SAFETY: `job` is valid and `info` matches `JobObjectExtendedLimitInformation` size.
            let ok = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                // SAFETY: `job` is a valid open handle not yet closed.
                unsafe { CloseHandle(job) };
                return Err(err);
            }

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    // SAFETY: `job` is a valid open handle; spawn failed so clean it up.
                    unsafe { CloseHandle(job) };
                    return Err(e);
                }
            };

            // SAFETY: `job` and `child`'s process handle are both valid open handles.
            let assigned = unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) };
            if assigned == 0 {
                let err = io::Error::last_os_error();
                let _ = child.kill();
                let _ = child.wait();
                // SAFETY: `job` is a valid open handle; assignment failed so clean it up.
                unsafe { CloseHandle(job) };
                return Err(err);
            }

            Ok(Self { child, job })
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
            let child = cmd.spawn()?;
            Ok(Self { child })
        }
    }

    #[must_use]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Terminates the entire process tree (helper + child `ffmpeg`/`deno` descendants).
    pub fn kill_tree(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            if !self.job.is_null() {
                // SAFETY: `self.job` is non-null and owned by `self` until `Drop`.
                let ok = unsafe { TerminateJobObject(self.job, 1) };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let _ = self.child.wait();
            Ok(())
        }

        #[cfg(unix)]
        {
            let pgid = self.child.id() as libc::pid_t;
            // SAFETY: negative `pgid` targets the process group spawned via `process_group(0)`.
            let rc = unsafe { libc::kill(-pgid, libc::SIGKILL) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    return Err(err);
                }
            }
            let _ = self.child.wait();
            Ok(())
        }
    }
}

impl Drop for ProcessTreeChild {
    fn drop(&mut self) {
        let _ = self.kill_tree();
        #[cfg(windows)]
        if !self.job.is_null() {
            // SAFETY: `self.job` is non-null and only closed once here in `Drop`.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.job) };
            self.job = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempCookieFile;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    fn is_pid_alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
            use windows_sys::Win32::System::Threading::{
                GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            };
            // SAFETY: querying process exit status by PID; null handle is checked below.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            // SAFETY: `handle` is non-null and `&raw mut code` points to valid stack storage.
            let ok = unsafe { GetExitCodeProcess(handle, &raw mut code) };
            // SAFETY: `handle` is a valid process handle owned by this function.
            unsafe { CloseHandle(handle) };
            ok != 0 && code == STILL_ACTIVE as u32
        }

        #[cfg(unix)]
        {
            // SAFETY: signal 0 probes existence without delivering a signal.
            unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
        }
    }

    #[test]
    fn kill_tree_terminates_grandchild_processes_and_cleans_cookie_file() {
        let dir = tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let cookie = TempCookieFile::create(dir.path(), "tree-test", b"cookie=1").unwrap();
        let cookie_path = cookie.path().to_path_buf();

        #[cfg(windows)]
        let cmd = {
            let mut c = Command::new("powershell.exe");
            let script = format!(
                "$p = Start-Process -FilePath 'ping.exe' -ArgumentList '-n','30','127.0.0.1' -WindowStyle Hidden -PassThru; [IO.File]::WriteAllText('{}', $p.Id.ToString()); Start-Sleep -Seconds 30",
                pid_file.display()
            );
            c.args(["-NoProfile", "-Command", &script]);
            c
        };

        #[cfg(unix)]
        let cmd = {
            let mut c = Command::new("sh");
            let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
            c.args(["-c", &script]);
            c
        };

        let mut proc_tree = ProcessTreeChild::spawn(cmd).unwrap();
        let parent_pid = proc_tree.id();

        let deadline = Instant::now() + Duration::from_secs(10);
        let grandchild_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grandchild pid file"
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        assert!(
            is_pid_alive(grandchild_pid),
            "grandchild should be alive before kill"
        );

        proc_tree.kill_tree().unwrap();
        drop(cookie);

        // Poll briefly on Windows/Unix kernel teardown
        let teardown_deadline = Instant::now() + Duration::from_secs(3);
        while (is_pid_alive(parent_pid) || is_pid_alive(grandchild_pid))
            && Instant::now() < teardown_deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }

        assert!(!is_pid_alive(parent_pid), "parent helper still alive");
        assert!(
            !is_pid_alive(grandchild_pid),
            "grandchild process became an orphan"
        );
        assert!(!cookie_path.exists(), "temp cookie file was not removed");
    }
}
