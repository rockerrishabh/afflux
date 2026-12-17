use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Frame, Incoming};
use hyper::header::{
    ACCEPT_RANGES, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
    LAST_MODIFIED, LOCATION, RANGE,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

#[derive(Debug)]
pub struct TestServerState {
    pub payload_v1: Bytes,
    pub payload_v2: Bytes,
    pub flip_to_v2: AtomicBool,
    pub accepted_tcp_connections: AtomicUsize,
    pub active_connections: AtomicUsize,
    pub max_concurrent_connections: AtomicUsize,
    pub stall_first_requests: AtomicUsize,
}

impl TestServerState {
    #[must_use]
    pub fn new(payload_v1: Vec<u8>, payload_v2: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            payload_v1: Bytes::from(payload_v1),
            payload_v2: Bytes::from(payload_v2),
            flip_to_v2: AtomicBool::new(false),
            accepted_tcp_connections: AtomicUsize::new(0),
            active_connections: AtomicUsize::new(0),
            max_concurrent_connections: AtomicUsize::new(0),
            stall_first_requests: AtomicUsize::new(0),
        })
    }

    pub fn set_flipped(&self, flipped: bool) {
        self.flip_to_v2.store(flipped, Ordering::SeqCst);
    }

    /// Arms the `/stall-first/<delay_ms>` route: the next `n` GET requests
    /// stall by `delay_ms` per chunk; subsequent requests are instant.
    pub fn set_stall_first_requests(&self, n: usize) {
        self.stall_first_requests.store(n, Ordering::SeqCst);
    }

    fn take_stall_token(&self) -> bool {
        loop {
            let cur = self.stall_first_requests.load(Ordering::SeqCst);
            if cur == 0 {
                return false;
            }
            if self
                .stall_first_requests
                .compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    #[must_use]
    pub fn accepted_connections(&self) -> usize {
        self.accepted_tcp_connections.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent_connections.load(Ordering::SeqCst)
    }

    pub fn reset_counters(&self) {
        self.accepted_tcp_connections.store(0, Ordering::SeqCst);
        self.max_concurrent_connections.store(0, Ordering::SeqCst);
    }
}

struct ActiveConnectionGuard(Arc<TestServerState>);

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct TestServerHandle {
    pub addr: SocketAddr,
    pub state: Arc<TestServerState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl TestServerHandle {
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for TestServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

pub async fn start_test_server(
    payload_v1: Vec<u8>,
    payload_v2: Vec<u8>,
) -> std::io::Result<TestServerHandle> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = TestServerState::new(payload_v1, payload_v2);
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel();

    let task_state = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    task_state.accepted_tcp_connections.fetch_add(1, Ordering::SeqCst);
                    let cur = task_state.active_connections.fetch_add(1, Ordering::SeqCst) + 1;
                    task_state.max_concurrent_connections.fetch_max(cur, Ordering::SeqCst);
                    let conn_state = Arc::clone(&task_state);
                    tokio::spawn(async move {
                        let _guard = ActiveConnectionGuard(Arc::clone(&conn_state));
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req| {
                            let req_state = Arc::clone(&conn_state);
                            async move { Ok::<_, Infallible>(handle_request(req, req_state).await) }
                        });
                        let _ = http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            }
        }
    });

    Ok(TestServerHandle {
        addr,
        state,
        shutdown_tx: Some(shutdown_tx),
    })
}

fn full_body(data: Bytes) -> BoxBody {
    Full::new(data).map_err(|never| match never {}).boxed()
}

fn empty_body() -> BoxBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

fn parse_range_header(header_val: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header_val.strip_prefix("bytes=")?;
    let (start_s, end_s) = spec.split_once('-')?;
    let start: usize = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<usize>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

struct ChunkedThrottleStream {
    data: Bytes,
    cursor: usize,
    chunk_size: usize,
    delay: Duration,
    drop_after: Option<usize>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    started: bool,
}

impl futures_core_stream::Stream for ChunkedThrottleStream {
    type Item = Result<Frame<Bytes>, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(limit) = self.drop_after
            && self.cursor >= limit
        {
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "deliberate testserver drop",
            ))));
        }
        if self.cursor >= self.data.len() {
            return Poll::Ready(None);
        }
        // First chunk is emitted immediately; the throttle delay applies
        // between subsequent chunks (realistic mid-stream stall shape).
        if !self.started {
            self.started = true;
            let max_end = self
                .drop_after
                .map_or(self.data.len(), |d| d.min(self.data.len()));
            let end = (self.cursor + self.chunk_size).min(max_end);
            let chunk = self.data.slice(self.cursor..end);
            self.cursor = end;
            return Poll::Ready(Some(Ok(Frame::data(chunk))));
        }
        if self.delay == Duration::MAX {
            // Permanent stall: never wake. The client times out and drops
            // the connection, which terminates this stream promptly.
            // Platform-independent (no timer/hyper poll quirks involved).
            return Poll::Pending;
        }
        if !self.delay.is_zero() {
            if let Some(sleep) = self.sleep.as_mut() {
                match sleep.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(()) => self.sleep = None,
                }
            } else {
                let mut sleep = Box::pin(tokio::time::sleep(self.delay));
                if sleep.as_mut().poll(cx).is_pending() {
                    self.sleep = Some(sleep);
                    return Poll::Pending;
                }
            }
        }
        let max_end = self
            .drop_after
            .map_or(self.data.len(), |d| d.min(self.data.len()));
        let end = (self.cursor + self.chunk_size).min(max_end);
        let chunk = self.data.slice(self.cursor..end);
        self.cursor = end;
        Poll::Ready(Some(Ok(Frame::data(chunk))))
    }
}

mod futures_core_stream {
    pub trait Stream {
        type Item;
        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>>;
    }
}

struct StreamAdapter<S>(S);

impl<S: futures_core_stream::Stream<Item = Result<Frame<Bytes>, std::io::Error>> + Unpin>
    hyper::body::Body for StreamAdapter<S>
{
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.0).poll_next(cx)
    }
}

async fn handle_request(req: Request<Incoming>, state: Arc<TestServerState>) -> Response<BoxBody> {
    let path = req.uri().path();
    let is_head = req.method() == Method::HEAD;

    let flipped = state.flip_to_v2.load(Ordering::SeqCst);
    let (payload, etag_val) = if flipped && path == "/flip-etag" {
        (state.payload_v2.clone(), "\"v2\"".to_owned())
    } else {
        (state.payload_v1.clone(), "\"v1\"".to_owned())
    };
    let total = payload.len();

    if path == "/h2-required" && req.version() == hyper::Version::HTTP_11 {
        return Response::builder()
            .status(StatusCode::HTTP_VERSION_NOT_SUPPORTED)
            .body(empty_body())
            .unwrap();
    }

    // Transport-profile tests: requires `Authorization: Bearer afflux-test`
    // on every request (probe HEAD, ranged GET fallback, and segments).
    // Absolute-form proxy requests also land here (routing is by path).
    if path.starts_with("/needs-auth") {
        let authorized = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == "Bearer afflux-test");
        if !authorized {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body(empty_body())
                .unwrap();
        }
    }

    if path == "/no-head" && is_head {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(empty_body())
            .unwrap();
    }

    if path == "/redirect" {
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(LOCATION, "/file")
            .body(empty_body())
            .unwrap();
    }

    if path == "/no-range" {
        let builder = Response::builder()
            .status(StatusCode::OK)
            .header(ACCEPT_RANGES, "none")
            .header(CONTENT_LENGTH, total.to_string())
            .header(ETAG, "\"no-range-v1\"");
        let body = if is_head {
            empty_body()
        } else {
            full_body(payload)
        };
        return builder.body(body).unwrap();
    }

    if let Some(delay_ms_str) = path.strip_prefix("/stall-first/") {
        let stall_ms: u64 = delay_ms_str.parse().unwrap_or(2000);
        let range = req
            .headers()
            .get(RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_range_header(v, total));
        let (status, slice, content_range) = match range {
            Some((s, e)) => (
                StatusCode::PARTIAL_CONTENT,
                payload.slice(s..=e),
                Some(format!("bytes {s}-{e}/{total}")),
            ),
            None => (StatusCode::OK, payload.clone(), None),
        };
        let mut builder = Response::builder()
            .status(status)
            .header(ACCEPT_RANGES, "bytes")
            .header(ETAG, &etag_val)
            .header(LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
            .header(CONTENT_LENGTH, slice.len().to_string());
        if let Some(cr) = content_range {
            builder = builder.header(CONTENT_RANGE, cr);
        }
        if is_head {
            return builder.body(empty_body()).unwrap();
        }
        let _ = stall_ms; // delay value superseded by disconnect-driven stall
        let delay = if state.take_stall_token() {
            Duration::MAX
        } else {
            Duration::ZERO
        };
        let stream = StreamAdapter(ChunkedThrottleStream {
            data: slice,
            cursor: 0,
            chunk_size: 4096,
            delay,
            drop_after: None,
            sleep: None,
            started: false,
        });
        return builder.body(stream.boxed()).unwrap();
    }

    // Dynamic-segmentation tests: ranges starting in the first half are
    // instant; ranges starting in the second half are throttled per chunk,
    // so the first segments complete while slow donors still have large
    // tails to carve.
    if let Some(delay_ms_str) = path.strip_prefix("/tail-slow/") {
        let delay_ms: u64 = delay_ms_str.parse().unwrap_or(10);
        let range = req
            .headers()
            .get(RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_range_header(v, total));
        let (status, slice, content_range, range_start) = match range {
            Some((s, e)) => (
                StatusCode::PARTIAL_CONTENT,
                payload.slice(s..=e),
                Some(format!("bytes {s}-{e}/{total}")),
                Some(s),
            ),
            None => (StatusCode::OK, payload.clone(), None, None),
        };
        let mut builder = Response::builder()
            .status(status)
            .header(ACCEPT_RANGES, "bytes")
            .header(ETAG, &etag_val)
            .header(LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
            .header(CONTENT_LENGTH, slice.len().to_string());
        if let Some(cr) = content_range {
            builder = builder.header(CONTENT_RANGE, cr);
        }
        if is_head {
            return builder.body(empty_body()).unwrap();
        }
        let throttled = range_start.is_some_and(|s| s >= total / 2);
        let stream = StreamAdapter(ChunkedThrottleStream {
            data: slice,
            cursor: 0,
            chunk_size: 4096,
            delay: if throttled {
                Duration::from_millis(delay_ms)
            } else {
                Duration::ZERO
            },
            drop_after: None,
            sleep: None,
            started: false,
        });
        return builder.body(stream.boxed()).unwrap();
    }

    if let Some(delay_ms_str) = path
        .strip_prefix("/slow/")
        .or_else(|| path.strip_prefix("/needs-auth-slow/"))
    {
        let delay_ms: u64 = delay_ms_str.parse().unwrap_or(50);
        let range = req
            .headers()
            .get(RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_range_header(v, total));
        let (status, slice, content_range) = match range {
            Some((s, e)) => (
                StatusCode::PARTIAL_CONTENT,
                payload.slice(s..=e),
                Some(format!("bytes {s}-{e}/{total}")),
            ),
            None => (StatusCode::OK, payload.clone(), None),
        };
        let mut builder = Response::builder()
            .status(status)
            .header(ACCEPT_RANGES, "bytes")
            .header(ETAG, &etag_val)
            .header(LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
            .header(CONTENT_LENGTH, slice.len().to_string());
        if let Some(cr) = content_range {
            builder = builder.header(CONTENT_RANGE, cr);
        }
        if is_head {
            return builder.body(empty_body()).unwrap();
        }
        let stream = StreamAdapter(ChunkedThrottleStream {
            data: slice,
            cursor: 0,
            chunk_size: 4096,
            delay: Duration::from_millis(delay_ms),
            drop_after: None,
            sleep: None,
            started: false,
        });
        return builder.body(stream.boxed()).unwrap();
    }

    if let Some(drop_str) = path.strip_prefix("/drop-after/") {
        let drop_at: usize = drop_str.parse().unwrap_or(1024);
        let range = req
            .headers()
            .get(RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_range_header(v, total));
        let (status, slice, content_range) = match range {
            Some((s, e)) => (
                StatusCode::PARTIAL_CONTENT,
                payload.slice(s..=e),
                Some(format!("bytes {s}-{e}/{total}")),
            ),
            None => (StatusCode::OK, payload.clone(), None),
        };
        let mut builder = Response::builder()
            .status(status)
            .header(ACCEPT_RANGES, "bytes")
            .header(ETAG, &etag_val)
            .header(CONTENT_LENGTH, slice.len().to_string());
        if let Some(cr) = content_range {
            builder = builder.header(CONTENT_RANGE, cr);
        }
        if is_head {
            return builder.body(empty_body()).unwrap();
        }
        let stream = StreamAdapter(ChunkedThrottleStream {
            data: slice,
            cursor: 0,
            chunk_size: 1024,
            delay: Duration::ZERO,
            drop_after: Some(drop_at),
            sleep: None,
            started: false,
        });
        return builder.body(stream.boxed()).unwrap();
    }

    let etag_header = if path == "/weak-etag" {
        "W/\"weak-v1\"".to_owned()
    } else {
        etag_val
    };

    if let Some(range_val) = req.headers().get(RANGE).and_then(|v| v.to_str().ok()) {
        if path == "/ignore-range-200" {
            return Response::builder()
                .status(StatusCode::OK)
                .header(ETAG, &etag_header)
                .header(CONTENT_LENGTH, total.to_string())
                .body(if is_head {
                    empty_body()
                } else {
                    full_body(payload)
                })
                .unwrap();
        }

        let Some((s, e)) = parse_range_header(range_val, total) else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(CONTENT_RANGE, format!("bytes */{total}"))
                .body(empty_body())
                .unwrap();
        };

        let slice = payload.slice(s..=e);
        let content_range = match path {
            "/bad-206-offset" => format!("bytes {}-{e}/{total}", s.saturating_add(1)),
            "/bad-206-total" => format!("bytes {s}-{e}/{}", total + 500),
            _ => format!("bytes {s}-{e}/{total}"),
        };

        let mut builder = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(ACCEPT_RANGES, "bytes")
            .header(ETAG, &etag_header)
            .header(LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
            .header(CONTENT_RANGE, content_range)
            .header(CONTENT_LENGTH, slice.len().to_string());

        if path == "/unexpected-gzip" {
            builder = builder.header(CONTENT_ENCODING, "gzip");
        }

        return builder
            .body(if is_head {
                empty_body()
            } else {
                full_body(slice)
            })
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(ACCEPT_RANGES, "bytes")
        .header(ETAG, &etag_header)
        .header(LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
        .header(CONTENT_LENGTH, total.to_string())
        .body(if is_head {
            empty_body()
        } else {
            full_body(payload)
        })
        .unwrap()
}
