use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Returns the default per-user IPC endpoint path.
/// - Windows: `\\.\pipe\afflux-<USER_SID>` (named by SID, never username!)
/// - Unix: `$XDG_RUNTIME_DIR/afflux/afflux.sock` (fallback `/tmp/afflux-<uid>/afflux.sock`)
pub fn default_endpoint() -> String {
    #[cfg(windows)]
    {
        let suffix = win_security::current_user_sid_string().unwrap_or_else(|_| "unknown".into());
        format!(r"\\.\pipe\afflux-{suffix}")
    }
    #[cfg(unix)]
    {
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            format!("{dir}/afflux/afflux.sock")
        } else {
            let uid = unix_security::current_uid();
            format!("/tmp/afflux-{uid}/afflux.sock")
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_security {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned non-null handle from `OpenProcess` / `OpenProcessToken`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    struct LocalAllocGuard(*mut c_void);

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by Windows and is freed once.
                unsafe {
                    LocalFree(self.0 as HLOCAL);
                }
            }
        }
    }

    pub struct SecurityAttributes {
        _sd_guard: LocalAllocGuard,
        attrs: SECURITY_ATTRIBUTES,
    }

    impl SecurityAttributes {
        pub fn as_raw_mut(&mut self) -> *mut c_void {
            (&mut self.attrs as *mut SECURITY_ATTRIBUTES).cast()
        }
    }

    fn token_user_sid_string(token: HANDLE) -> io::Result<String> {
        let mut needed: u32 = 0;
        // SAFETY: Passing null/0 queries the required `TOKEN_USER` buffer length.
        unsafe {
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }

        let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
        let mut buf = vec![0u64; words];
        // SAFETY: `buf` is at least `needed` bytes long and 8-byte aligned for `TOKEN_USER`.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `GetTokenInformation(TokenUser, ...)` succeeded and initialized `TOKEN_USER`
        // at the start of `buf`, whose `User.Sid` points into `buf`.
        let sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };

        let mut sid_str_ptr: *mut u16 = ptr::null_mut();
        // SAFETY: `sid` is valid inside `buf`, and `sid_str_ptr` is a valid out-pointer.
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut sid_str_ptr) };
        if ok == 0 || sid_str_ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _sid_guard = LocalAllocGuard(sid_str_ptr.cast());

        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
        let len = unsafe {
            let mut n = 0usize;
            while *sid_str_ptr.add(n) != 0 {
                n += 1;
            }
            n
        };
        // SAFETY: `sid_str_ptr` is valid for `len` initialized `u16` elements.
        let slice = unsafe { std::slice::from_raw_parts(sid_str_ptr, len) };
        String::from_utf16(slice).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn current_user_sid_string() -> io::Result<String> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle and `token` is a valid out-ptr.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = HandleGuard(token);
        token_user_sid_string(token.0)
    }

    pub fn current_user_sddl() -> io::Result<String> {
        let sid = current_user_sid_string()?;
        // Protected DACL (no inherited ACEs), Generic All only for the current user SID.
        Ok(format!("D:P(A;;GA;;;{sid})"))
    }

    pub fn current_user_only_pipe_acl() -> io::Result<SecurityAttributes> {
        let sddl = current_user_sddl()?;
        let mut sddl_wide: Vec<u16> = sddl.encode_utf16().collect();
        sddl_wide.push(0);

        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `sddl_wide` is NUL-terminated UTF-16 and `sd` is a valid out-pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(io::Error::last_os_error());
        }

        Ok(SecurityAttributes {
            _sd_guard: LocalAllocGuard(sd),
            attrs: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            },
        })
    }

    /// Verifies that the connected named pipe server runs under the exact same user SID
    /// as the client, defending against pipe squatting while `affluxd` is stopped.
    pub fn verify_server_sid(client: &NamedPipeClient) -> io::Result<()> {
        let expected_sid = current_user_sid_string()?;
        let handle = client.as_raw_handle() as HANDLE;

        let mut server_pid: u32 = 0;
        // SAFETY: `handle` is a live connected named pipe client handle and `server_pid` is valid.
        let ok = unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) };
        if ok == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "failed to query pipe server PID: {}",
                    io::Error::last_os_error()
                ),
            ));
        }

        // SAFETY: `server_pid` was returned by `GetNamedPipeServerProcessId`.
        let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
        if proc_handle.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "failed to open pipe server process {server_pid}: {}",
                    io::Error::last_os_error()
                ),
            ));
        }
        let proc_handle = HandleGuard(proc_handle);

        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: `proc_handle.0` is a live process handle with `PROCESS_QUERY_LIMITED_INFORMATION`.
        let ok = unsafe { OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut token) };
        if ok == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "failed to open pipe server token: {}",
                    io::Error::last_os_error()
                ),
            ));
        }
        let token = HandleGuard(token);
        let server_sid = token_user_sid_string(token.0)?;

        if server_sid != expected_sid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pipe server SID does not match current user SID",
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod unix_security {
    use std::io;
    use tokio::net::UnixStream;

    pub fn current_uid() -> u32 {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// Verifies the peer process UID matches the current effective UID (`SO_PEERCRED` / `getpeereid`).
    pub fn verify_peer_uid(stream: &UnixStream) -> io::Result<()> {
        let cred = stream.peer_cred()?;
        if cred.uid() != current_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unix socket peer UID does not match current user UID",
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    pub enum IpcStream {
        Server(NamedPipeServer),
        Client(NamedPipeClient),
    }

    impl AsyncRead for IpcStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            match self.get_mut() {
                IpcStream::Server(s) => Pin::new(s).poll_read(cx, buf),
                IpcStream::Client(c) => Pin::new(c).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for IpcStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            match self.get_mut() {
                IpcStream::Server(s) => Pin::new(s).poll_write(cx, buf),
                IpcStream::Client(c) => Pin::new(c).poll_write(cx, buf),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.get_mut() {
                IpcStream::Server(s) => Pin::new(s).poll_flush(cx),
                IpcStream::Client(c) => Pin::new(c).poll_flush(cx),
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.get_mut() {
                IpcStream::Server(s) => Pin::new(s).poll_shutdown(cx),
                IpcStream::Client(c) => Pin::new(c).poll_shutdown(cx),
            }
        }
    }

    pub struct IpcListener {
        endpoint: String,
        next_server: NamedPipeServer,
    }

    #[allow(unsafe_code)]
    fn create_pipe_instance(endpoint: &str, first: bool) -> io::Result<NamedPipeServer> {
        let mut sa = super::win_security::current_user_only_pipe_acl()?;
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first).reject_remote_clients(true);
        // SAFETY: `sa.as_raw_mut()` points to an initialized `SECURITY_ATTRIBUTES` that outlives
        // this call (Windows copies the descriptor into the kernel object).
        unsafe { opts.create_with_security_attributes_raw(endpoint, sa.as_raw_mut()) }
    }

    impl IpcListener {
        pub fn bind(endpoint: impl Into<String>) -> io::Result<Self> {
            let endpoint = endpoint.into();
            let next_server = create_pipe_instance(&endpoint, true)?;
            Ok(Self {
                endpoint,
                next_server,
            })
        }

        pub async fn accept(&mut self) -> io::Result<IpcStream> {
            self.next_server.connect().await?;
            let new_server = create_pipe_instance(&self.endpoint, false)?;
            let connected = std::mem::replace(&mut self.next_server, new_server);
            Ok(IpcStream::Server(connected))
        }

        pub fn endpoint(&self) -> &str {
            &self.endpoint
        }
    }

    impl IpcStream {
        pub async fn connect(endpoint: &str) -> io::Result<Self> {
            loop {
                match ClientOptions::new().open(endpoint) {
                    Ok(client) => {
                        super::win_security::verify_server_sid(&client)?;
                        return Ok(Self::Client(client));
                    }
                    Err(e) if e.raw_os_error() == Some(231) => {
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use tokio::net::{UnixListener, UnixStream};

    pub struct IpcStream(UnixStream);

    impl AsyncRead for IpcStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for IpcStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    pub struct IpcListener {
        endpoint: String,
        path: PathBuf,
        socket_id: Option<(u64, u64)>,
        inner: UnixListener,
    }

    impl IpcListener {
        pub fn bind(endpoint: impl Into<String>) -> io::Result<Self> {
            let endpoint = endpoint.into();
            let path = PathBuf::from(&endpoint);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    if !meta.file_type().is_socket() {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "IPC endpoint exists and is not a Unix socket",
                        ));
                    }
                    match std::os::unix::net::UnixStream::connect(&path) {
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::AddrInUse,
                                "IPC endpoint is already in use",
                            ));
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                            ) =>
                        {
                            match std::fs::remove_file(&path) {
                                Ok(()) => {}
                                Err(rm_err) if rm_err.kind() == io::ErrorKind::NotFound => {}
                                Err(rm_err) => return Err(rm_err),
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let inner = UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            let meta = std::fs::symlink_metadata(&path)?;
            let socket_id = Some((meta.dev(), meta.ino()));
            Ok(Self {
                endpoint,
                path,
                socket_id,
                inner,
            })
        }

        pub async fn accept(&mut self) -> io::Result<IpcStream> {
            let (stream, _) = self.inner.accept().await?;
            super::unix_security::verify_peer_uid(&stream)?;
            Ok(IpcStream(stream))
        }

        pub fn endpoint(&self) -> &str {
            &self.endpoint
        }
    }

    impl Drop for IpcListener {
        fn drop(&mut self) {
            let Some((dev, ino)) = self.socket_id else {
                return;
            };
            if let Ok(meta) = std::fs::symlink_metadata(&self.path)
                && meta.file_type().is_socket()
                && (meta.dev(), meta.ino()) == (dev, ino)
            {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    impl IpcStream {
        pub async fn connect(endpoint: &str) -> io::Result<Self> {
            let stream = UnixStream::connect(endpoint).await?;
            super::unix_security::verify_peer_uid(&stream)?;
            Ok(Self(stream))
        }
    }
}

pub use imp::{IpcListener, IpcStream};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{DEFAULT_MAX_FRAME_SIZE, read_json, write_json};
    use crate::protocol::{Envelope, ResponsePayload};

    #[cfg(windows)]
    #[test]
    fn default_endpoint_uses_sid_not_username() {
        let ep = default_endpoint();
        assert!(
            ep.starts_with(r"\\.\pipe\afflux-S-1-"),
            "expected SID-named pipe, got {ep}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn current_user_sddl_is_protected_and_scoped() {
        let sddl = win_security::current_user_sddl().expect("build SDDL");
        assert!(sddl.starts_with("D:P(A;;GA;;;S-1-") && sddl.ends_with(')'));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_bind_rejects_regular_file_and_active_listener() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("afflux-unix-test-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let file_path = dir.join("regular-file");
        std::fs::write(&file_path, b"keep-me").unwrap();
        let err = IpcListener::bind(file_path.to_string_lossy().into_owned())
            .err()
            .expect("bind must reject regular file");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&file_path).unwrap(), b"keep-me");

        let sock_path = dir.join("afflux.sock");
        let sock_ep = sock_path.to_string_lossy().into_owned();
        let first = IpcListener::bind(&sock_ep).expect("first bind");
        let err = IpcListener::bind(&sock_ep)
            .err()
            .expect("second bind must fail while first listener is active");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);

        drop(first);
        assert!(!sock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_drop_does_not_unlink_replaced_socket() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("afflux-unix-replace-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("afflux.sock");
        let sock_ep = sock_path.to_string_lossy().into_owned();

        let first = IpcListener::bind(&sock_ep).expect("first bind");
        std::fs::remove_file(&sock_path).unwrap();
        let second = IpcListener::bind(&sock_ep).expect("second bind");

        drop(first);
        assert!(
            sock_path.exists(),
            "dropping old listener must not unlink replacement socket"
        );
        drop(second);
        assert!(!sock_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn authenticated_roundtrip_over_local_ipc() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        #[cfg(windows)]
        let endpoint = format!(r"\\.\pipe\afflux-ipc-test-{nanos}");
        #[cfg(unix)]
        let endpoint = std::env::temp_dir()
            .join(format!("afflux-ipc-test-{nanos}"))
            .join("afflux.sock")
            .to_string_lossy()
            .into_owned();

        let mut listener = IpcListener::bind(&endpoint).expect("bind failed");
        let server = tokio::spawn(async move {
            let mut s = listener.accept().await.expect("accept failed");
            let msg: Envelope = read_json(&mut s, DEFAULT_MAX_FRAME_SIZE)
                .await
                .unwrap()
                .unwrap();
            write_json(&mut s, &msg, DEFAULT_MAX_FRAME_SIZE)
                .await
                .unwrap();
        });

        let mut client = IpcStream::connect(&endpoint).await.expect("connect failed");
        let ping = Envelope::response_ok(1, ResponsePayload::Pong);
        write_json(&mut client, &ping, DEFAULT_MAX_FRAME_SIZE)
            .await
            .unwrap();
        let echoed: Envelope = read_json(&mut client, DEFAULT_MAX_FRAME_SIZE)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            echoed,
            Envelope::Response {
                id: 1,
                payload: ResponsePayload::Pong,
                ..
            }
        ));
        server.await.unwrap();
    }
}
