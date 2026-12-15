use afflux_ipc::{DataDirLock, IpcEndpoint, handle_ipc_stream};
use std::path::PathBuf;
use std::time::Duration;

fn parse_arg(flag: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next();
        }
    }
    None
}

#[tokio::main]
async fn main() {
    let data_dir = parse_arg("--data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("afflux-phase0-probe"));
    let instance_tag = parse_arg("--instance").unwrap_or_else(|| "phase0".to_owned());
    let max_secs: u64 = parse_arg("--max-secs")
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);

    let Ok(_lock) = DataDirLock::try_acquire(&data_dir) else {
        // Single-owner rule: if an instance already owns this data_dir, exit cleanly.
        return;
    };

    let endpoint = IpcEndpoint::for_data_dir(&data_dir, &instance_tag);
    let _ = tokio::time::timeout(Duration::from_secs(max_secs), serve_ipc(endpoint)).await;
}

async fn serve_ipc(endpoint: IpcEndpoint) {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ServerOptions;
        let IpcEndpoint::NamedPipe(name) = endpoint;
        let Ok(mut server) = ServerOptions::new().first_pipe_instance(true).create(&name) else {
            return;
        };
        loop {
            if server.connect().await.is_err() {
                break;
            }
            let Ok(next) = ServerOptions::new().create(&name) else {
                break;
            };
            let conn = std::mem::replace(&mut server, next);
            tokio::spawn(async move {
                let _ = handle_ipc_stream(conn).await;
            });
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let IpcEndpoint::UnixSocket(path) = endpoint;
        let _ = std::fs::remove_file(&path);
        let Ok(listener) = tokio::net::UnixListener::bind(&path) else {
            return;
        };
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        loop {
            let Ok((conn, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = handle_ipc_stream(conn).await;
            });
        }
    }
}
