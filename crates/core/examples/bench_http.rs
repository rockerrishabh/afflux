//! Reproducible local HTTP/1.1 range-download benchmark harness for Afflux.
//!
//! Run with:
//! `cargo run -p afflux-core --example bench_http --release -- --size-mb 64 --latency-ms 10`
//!
//! Compares `DownloadEngine` throughput across `1, 4, 8, 16` connections against a
//! deterministic local loopback server supporting `Accept-Ranges: bytes` and optional
//! per-request latency injection (zero external network variance).

use afflux_core::{
    AddDownloadOptions, AuthStore, DownloadEngine, DownloadState, EngineConfig, EngineEvent,
    MemoryKeyProvider,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug)]
struct Args {
    size_mb: usize,
    latency_ms: u64,
    conns: Vec<u8>,
}

fn parse_args() -> Args {
    let mut size_mb = 64usize;
    let mut latency_ms = 5u64;
    let mut conns = vec![1u8, 4, 8, 16];
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--size-mb" => {
                if let Some(v) = it.next().and_then(|s| s.parse::<usize>().ok()) {
                    size_mb = v.max(1);
                }
            }
            "--latency-ms" => {
                if let Some(v) = it.next().and_then(|s| s.parse().ok()) {
                    latency_ms = v;
                }
            }
            "--conns" => {
                if let Some(v) = it.next() {
                    let parsed: Vec<u8> = v
                        .split(',')
                        .filter_map(|p| p.trim().parse::<u8>().ok())
                        .map(|n| n.clamp(1, 16))
                        .collect();
                    if !parsed.is_empty() {
                        conns = parsed;
                    }
                }
            }
            _ => {}
        }
    }
    Args {
        size_mb,
        latency_ms,
        conns,
    }
}

async fn spawn_range_server(payload: Arc<Vec<u8>>, latency_ms: u64) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = payload.clone();
            tokio::spawn(async move {
                const MAX_HEADER_BYTES: usize = 16 * 1024;
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let header_end = loop {
                    if buf.len() >= MAX_HEADER_BYTES {
                        return;
                    }
                    let Ok(n) = sock.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                if latency_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(latency_ms)).await;
                }
                let req = String::from_utf8_lossy(&buf[..header_end]);
                let is_head = req.starts_with("HEAD ");
                let total = data.len();
                let mut range = None;
                for line in req.lines() {
                    if let Some(val) = line
                        .to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_string)
                        && let Some((s, e)) = val.trim().split_once('-')
                    {
                        let start = s.parse::<usize>().unwrap_or(0);
                        let end = e
                            .parse::<usize>()
                            .unwrap_or_else(|_| total.saturating_sub(1))
                            .min(total.saturating_sub(1));
                        if start <= end && start < total {
                            range = Some((start, end));
                        }
                    }
                }
                let (status, header, slice) = if let Some((start, end)) = range {
                    let len = end - start + 1;
                    (
                        "206 Partial Content",
                        format!(
                            "Content-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\n"
                        ),
                        &data[start..=end],
                    )
                } else {
                    ("200 OK", format!("Content-Length: {total}\r\n"), &data[..])
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nETag: \"bench-v1\"\r\n{header}Connection: close\r\n\r\n"
                );
                if sock.write_all(resp.as_bytes()).await.is_err() {
                    return;
                }
                if !is_head {
                    for chunk in slice.chunks(64 * 1024) {
                        if sock.write_all(chunk).await.is_err() {
                            break;
                        }
                    }
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/bench.bin")
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let args = parse_args();
    let total_bytes = args.size_mb * 1024 * 1024;
    let payload: Vec<u8> = (0..total_bytes)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(17)) & 0xFF) as u8)
        .collect();
    let url = spawn_range_server(Arc::new(payload), args.latency_ms).await;

    println!(
        "# Afflux HTTP/1.1 Local Range Benchmark\n\n\
         Payload: **{} MiB** · Injected latency: **{} ms/req** · Loopback `127.0.0.1`\n\n\
         | Connections | Elapsed (ms) | Throughput (MiB/s) | Final State |\n\
         | ---: | ---: | ---: | :--- |",
        args.size_mb, args.latency_ms
    );

    for c in args.conns {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = EngineConfig::new(tmp.path().join("data"), tmp.path().join("dl"));
        cfg.default_connections = c;
        cfg.max_concurrent = 1;
        cfg.max_per_host = 16;
        let auth = AuthStore::from_provider(&MemoryKeyProvider::random().expect("key"));
        let engine = DownloadEngine::open_with_auth(cfg, auth).expect("engine");
        let mut rx = engine.subscribe();

        let started = Instant::now();
        let mut opts = AddDownloadOptions::simple(&url);
        opts.connections = Some(c);
        opts.filename = Some(format!("bench-{c}.bin"));
        let id = engine.add_download(opts).await.expect("add_download");

        let mut final_state = DownloadState::Failed;
        loop {
            match rx.recv().await {
                Ok(EngineEvent::Completed { id: cid, .. }) if cid == id => {
                    final_state = DownloadState::Completed;
                    break;
                }
                Ok(EngineEvent::StateChanged { id: sid, state, .. })
                    if sid == id
                        && matches!(state, DownloadState::Failed | DownloadState::Canceled) =>
                {
                    final_state = state;
                    break;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        let elapsed = started.elapsed();
        let mib_s = (args.size_mb as f64) / elapsed.as_secs_f64().max(0.000_1);
        println!(
            "| {c} | {:.1} | {:.1} | `{}` |",
            elapsed.as_secs_f64() * 1000.0,
            mib_s,
            final_state.as_str()
        );
        engine.shutdown().await;
    }
}
