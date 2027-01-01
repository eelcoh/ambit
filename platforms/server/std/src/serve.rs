//! A bounded, blocking HTTP/1.1 server.
//!
//! Resources are fixed up front: `threads` workers with a fixed stack size, and at most `queue`
//! accepted connections waiting for one. When the queue is full, new connections get an
//! immediate 503. Every connection has per-read timeouts and an overall deadline, carries one
//! request, and is closed after the response. Bodies need `Content-Length`; chunked is rejected.

use std::io::{self, Read, Write};
use std::net::{Shutdown as NetShutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use punk_runtime_server::http::{self, Method, StatusCode, header};
use punk_runtime_server::{Handler, Request, Response};

/// Requests with a larger body get 413.
pub const MAX_BODY: usize = 1024 * 1024;
/// Request line plus headers; larger gets 431.
pub const MAX_HEAD: usize = 16 * 1024;
/// Default grace period for draining in-flight requests after shutdown is triggered.
/// Leaves 2 s for `on_drain` (e.g. telemetry flush) inside Cloud Run's 10 s kill timeout
/// (`8 s drain + 2 s flush = 10 s`).
pub const DEFAULT_SHUTDOWN_DEADLINE: Duration = Duration::from_secs(8);
const MAX_HEADERS: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const DEADLINE: Duration = Duration::from_secs(30);
const STACK_SIZE: usize = 256 * 1024;
const WAKE_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);

pub struct Listen {
    pub addr: SocketAddr,
    /// Worker threads: the maximum number of requests handled at once.
    pub threads: usize,
    /// Accepted connections waiting for a worker; beyond this, 503.
    pub queue: usize,
}

/// Handle that asks [`serve_with_shutdown`] to stop accepting new connections and drain in-flight
/// requests.
#[derive(Clone, Default)]
pub struct Shutdown {
    triggered: Arc<AtomicBool>,
    wake_addr: Arc<OnceLock<SocketAddr>>,
}

impl Shutdown {
    pub fn new() -> Self {
        Self::default()
    }

    /// Begins graceful shutdown. Safe to call repeatedly or from any thread (not async-signal-safe;
    /// call it from a signal-handling thread rather than a raw signal handler).
    ///
    /// Performs a best-effort loopback connect to wake the blocking `accept` loop without polling.
    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::Release);
        if let Some(&addr) = self.wake_addr.get() {
            let _ = TcpStream::connect_timeout(&addr, WAKE_CONNECT_TIMEOUT);
        }
    }

    /// Returns `true` once [`Shutdown::trigger`] has been called.
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
    }
}

fn wake_target(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), v4.port())
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), v6.port())
        }
        other => other,
    }
}

#[derive(Default)]
struct InFlight {
    count: Mutex<usize>,
    zero: Condvar,
}

impl InFlight {
    fn enter(&self) -> InFlightGuard<'_> {
        *self.count.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        InFlightGuard(self)
    }

    fn wait_until(&self, end: Instant) -> bool {
        let mut count = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        while *count > 0 {
            let Some(remaining) = end.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            count = self
                .zero
                .wait_timeout(count, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

struct InFlightGuard<'a>(&'a InFlight);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap_or_else(PoisonError::into_inner);
        *count -= 1;
        if *count == 0 {
            self.0.zero.notify_all();
        }
    }
}

/// Serves `handler` until the listener fails.
pub fn serve(handler: impl Handler, listen: Listen) -> io::Result<()> {
    serve_inner(handler, listen, None, Duration::ZERO, || {})
}

/// Serves `handler` until `shutdown` is triggered, then stops accepting new connections, waits up
/// to `deadline` for in-flight requests to finish, runs `on_drain` (for example to flush
/// telemetry), and returns `Ok(())`.
///
/// Queued connections that have not started handling yet receive `503 Service Unavailable` from
/// worker threads; if the caller exits right after `serve_with_shutdown` returns, those responses
/// may simply be closed. `on_drain` runs even when `deadline` expires with requests still in
/// flight.
pub fn serve_with_shutdown(
    handler: impl Handler,
    listen: Listen,
    shutdown: Shutdown,
    deadline: Duration,
    on_drain: impl FnOnce(),
) -> io::Result<()> {
    serve_inner(handler, listen, Some(shutdown), deadline, on_drain)
}

fn serve_inner(
    handler: impl Handler,
    listen: Listen,
    shutdown: Option<Shutdown>,
    deadline: Duration,
    on_drain: impl FnOnce(),
) -> io::Result<()> {
    let listener = TcpListener::bind(listen.addr)?;
    if let Some(ref stop) = shutdown {
        let _ = stop.wake_addr.set(wake_target(listener.local_addr()?));
    }
    let (tx, rx) = mpsc::sync_channel::<TcpStream>(listen.queue);
    let rx = Arc::new(Mutex::new(rx));
    let handler = Arc::new(handler);
    let in_flight = Arc::new(InFlight::default());

    for i in 0..listen.threads.max(1) {
        let rx = Arc::clone(&rx);
        let handler = Arc::clone(&handler);
        let shutdown = shutdown.clone();
        let in_flight = Arc::clone(&in_flight);
        thread::Builder::new()
            .name(format!("http-{i}"))
            .stack_size(STACK_SIZE)
            .spawn(move || {
                loop {
                    // Hold the lock only to take the next connection.
                    let next = rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
                    match next {
                        Ok(stream) => {
                            if shutdown.as_ref().is_some_and(Shutdown::is_triggered) {
                                reject_unavailable(stream, "shutting down, rejecting connection");
                                continue;
                            }
                            let _guard = in_flight.enter();
                            if shutdown.as_ref().is_some_and(Shutdown::is_triggered) {
                                reject_unavailable(stream, "shutting down, rejecting connection");
                                continue;
                            }
                            connection(&*handler, stream);
                        }
                        Err(_) => return,
                    }
                }
            })?;
    }
    tracing::info!(addr = %listen.addr, threads = listen.threads, queue = listen.queue, "listening");

    if let Some(ref stop) = shutdown {
        loop {
            if stop.is_triggered() {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    if stop.is_triggered() {
                        // Either the wake-up connection from trigger() or a racer during shutdown.
                        drop(stream);
                        break;
                    }
                    if let Err(TrySendError::Full(stream)) = tx.try_send(stream) {
                        overloaded(stream);
                    }
                }
                Err(e) => tracing::warn!(error = %e, "accept failed"),
            }
        }
        // Stop accepting immediately and wake idle workers once the queue empties.
        drop(listener);
        drop(tx);
        let drained = in_flight.wait_until(Instant::now() + deadline);
        if !drained {
            tracing::warn!(
                deadline_ms = deadline.as_millis() as u64,
                "shutdown deadline reached with requests still in flight"
            );
        }
        on_drain();
        return Ok(());
    }

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(TrySendError::Full(stream)) = tx.try_send(stream) {
                    overloaded(stream);
                }
            }
            Err(e) => tracing::warn!(error = %e, "accept failed"),
        }
    }
    Ok(())
}

/// Answers 503 without blocking the accept loop.
fn overloaded(stream: TcpStream) {
    reject_unavailable(stream, "queue full, rejecting connection");
}

fn reject_unavailable(mut stream: TcpStream, reason: &'static str) {
    tracing::warn!("{reason}");
    let _ = stream.set_nonblocking(true);
    let _ = stream.write_all(
        b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    );
}

fn connection(handler: &impl Handler, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let deadline = Instant::now() + DEADLINE;

    let (response, head_only) = match read_request(&mut stream, deadline) {
        Ok(request) => {
            let head_only = request.method() == Method::HEAD;
            (call(handler, request), head_only)
        }
        Err(Failure::Closed) => return,
        Err(Failure::Status(status)) => (status_only(status), false),
    };
    if let Err(e) = write_response(&mut stream, response, head_only) {
        tracing::debug!(error = %e, "failed to send response");
    }
    // Drain briefly so unread input doesn't turn the close into a reset that loses the response.
    let _ = stream.shutdown(NetShutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = io::copy(&mut (&mut stream).take(MAX_BODY as u64), &mut io::sink());
}

fn call(handler: &impl Handler, request: Request) -> Response {
    let uri = request.uri().clone();
    panic::catch_unwind(AssertUnwindSafe(|| handler.handle(request))).unwrap_or_else(|_| {
        tracing::error!(%uri, "handler panicked");
        status_only(StatusCode::INTERNAL_SERVER_ERROR)
    })
}

#[derive(Debug, PartialEq)]
enum Failure {
    /// The client went away or timed out before sending a request: nothing to answer.
    Closed,
    Status(StatusCode),
}

impl From<StatusCode> for Failure {
    fn from(status: StatusCode) -> Self {
        Failure::Status(status)
    }
}

fn read_request(stream: &mut (impl Read + Write), deadline: Instant) -> Result<Request, Failure> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    let head_len = loop {
        let n = read_some(stream, &mut chunk, deadline)?;
        if n == 0 {
            return Err(if buf.is_empty() {
                Failure::Closed
            } else {
                StatusCode::BAD_REQUEST.into()
            });
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        match httparse::Request::new(&mut headers).parse(&buf) {
            Ok(httparse::Status::Complete(len)) => break len,
            Ok(httparse::Status::Partial) if buf.len() < MAX_HEAD => continue,
            Ok(httparse::Status::Partial) | Err(httparse::Error::TooManyHeaders) => {
                return Err(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE.into());
            }
            Err(_) => return Err(StatusCode::BAD_REQUEST.into()),
        }
    };
    if head_len > MAX_HEAD {
        return Err(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE.into());
    }

    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut headers);
    parsed
        .parse(&buf[..head_len])
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    let mut builder = http::Request::builder()
        .method(parsed.method.unwrap_or_default())
        .uri(parsed.path.unwrap_or_default())
        .version(if parsed.version == Some(0) {
            http::Version::HTTP_10
        } else {
            http::Version::HTTP_11
        });
    let mut length: Option<usize> = None;
    let mut expect_continue = false;
    for h in parsed.headers.iter() {
        if h.name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(StatusCode::NOT_IMPLEMENTED.into());
        }
        if h.name.eq_ignore_ascii_case("content-length") {
            let n = std::str::from_utf8(h.value)
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .ok_or(StatusCode::BAD_REQUEST)?;
            if length.is_some_and(|l| l != n) {
                return Err(StatusCode::BAD_REQUEST.into());
            }
            length = Some(n);
        }
        if h.name.eq_ignore_ascii_case("expect") && h.value.eq_ignore_ascii_case(b"100-continue") {
            expect_continue = true;
        }
        builder = builder.header(h.name, h.value);
    }

    let length = length.unwrap_or(0);
    if length > MAX_BODY {
        return Err(StatusCode::PAYLOAD_TOO_LARGE.into());
    }
    let mut body = buf.split_off(head_len);
    body.truncate(length);
    if body.len() < length && expect_continue {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(|_| Failure::Closed)?;
    }
    while body.len() < length {
        let want = (length - body.len()).min(chunk.len());
        let n = read_some(stream, &mut chunk[..want], deadline)?;
        if n == 0 {
            return Err(StatusCode::BAD_REQUEST.into());
        }
        body.extend_from_slice(&chunk[..n]);
    }
    builder
        .body(body)
        .map_err(|_| StatusCode::BAD_REQUEST.into())
}

fn read_some(stream: &mut impl Read, buf: &mut [u8], deadline: Instant) -> Result<usize, Failure> {
    if Instant::now() > deadline {
        return Err(StatusCode::REQUEST_TIMEOUT.into());
    }
    match stream.read(buf) {
        Ok(n) => Ok(n),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Err(StatusCode::REQUEST_TIMEOUT.into())
        }
        Err(_) => Err(Failure::Closed),
    }
}

fn write_response(stream: &mut impl Write, response: Response, head_only: bool) -> io::Result<()> {
    let (parts, body) = response.into_parts();
    let mut out = Vec::with_capacity(256 + body.len());
    let reason = parts.status.canonical_reason().unwrap_or("");
    write!(out, "HTTP/1.1 {} {}\r\n", parts.status.as_u16(), reason)?;
    for (name, value) in &parts.headers {
        // Framing is the server's job.
        if name == header::CONTENT_LENGTH
            || name == header::CONNECTION
            || name == header::TRANSFER_ENCODING
        {
            continue;
        }
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    write!(
        out,
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )?;
    if !head_only {
        out.extend_from_slice(&body);
    }
    stream.write_all(&out)?;
    stream.flush()
}

fn status_only(status: StatusCode) -> Response {
    let mut response = Response::new(Vec::new());
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client that has sent `input`; collects what the server writes.
    struct Client {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Client {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Client {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn parse(input: impl Into<Vec<u8>>) -> (Result<Request, Failure>, Vec<u8>) {
        let mut client = Client {
            input: io::Cursor::new(input.into()),
            output: Vec::new(),
        };
        let result = read_request(&mut client, Instant::now() + DEADLINE);
        (result, client.output)
    }

    fn status(input: impl Into<Vec<u8>>) -> Failure {
        parse(input).0.expect_err("should fail")
    }

    #[test]
    fn get_with_headers() {
        let (req, _) = parse("GET /a?b=c HTTP/1.1\r\nHost: x\r\nX-Y: z\r\n\r\n");
        let req = req.unwrap();
        assert_eq!(
            (req.method(), req.uri().to_string().as_str()),
            (&Method::GET, "/a?b=c")
        );
        assert_eq!(req.headers()["x-y"], "z");
        assert!(req.body().is_empty());
    }

    #[test]
    fn body_by_content_length() {
        let (req, _) = parse("POST /l HTTP/1.1\r\nContent-Length: 5\r\n\r\nhelloEXTRA");
        assert_eq!(req.unwrap().body(), b"hello");
    }

    #[test]
    fn expect_continue_is_answered() {
        let (req, out) =
            parse("POST /l HTTP/1.1\r\nContent-Length: 2\r\nExpect: 100-continue\r\n\r\nhi");
        // Body arrived with the head here, so no 100 needed.
        assert_eq!(req.unwrap().body(), b"hi");
        assert!(out.is_empty());
    }

    #[test]
    fn limits_and_rejections() {
        assert_eq!(status(""), Failure::Closed);
        assert_eq!(
            status("GARBAGE\r\n\r\n"),
            Failure::Status(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            status("GET / HTTP/1.1\r\nHost: x"),
            Failure::Status(StatusCode::BAD_REQUEST)
        );
        let big = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert_eq!(
            status(big),
            Failure::Status(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE)
        );
        let many: String = (0..100).map(|i| format!("H{i}: v\r\n")).collect();
        let many = format!("GET / HTTP/1.1\r\n{many}\r\n");
        assert_eq!(
            status(many),
            Failure::Status(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE)
        );
        let len = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        assert_eq!(status(len), Failure::Status(StatusCode::PAYLOAD_TOO_LARGE));
        let chunked = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(
            status(chunked),
            Failure::Status(StatusCode::NOT_IMPLEMENTED)
        );
        let conflict = "POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab";
        assert_eq!(status(conflict), Failure::Status(StatusCode::BAD_REQUEST));
        let short = "POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc";
        assert_eq!(status(short), Failure::Status(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn response_framing_is_the_servers() {
        let mut response = Response::new(b"hi".to_vec());
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, "999".parse().unwrap());
        response.headers_mut().insert("x-a", "b".parse().unwrap());
        let mut out = Vec::new();
        write_response(&mut out, response, false).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out,
            "HTTP/1.1 200 OK\r\nx-a: b\r\ncontent-length: 2\r\nconnection: close\r\n\r\nhi"
        );
    }

    #[test]
    fn head_has_no_body() {
        let mut out = Vec::new();
        write_response(&mut out, Response::new(b"hi".to_vec()), true).unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .ends_with("content-length: 2\r\nconnection: close\r\n\r\n")
        );
    }

    fn free_addr() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    fn connect_retry(addr: SocketAddr) -> TcpStream {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            match TcpStream::connect(addr) {
                Ok(stream) => return stream,
                Err(_) if Instant::now() < end => thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("could not connect to {addr}: {e}"),
            }
        }
    }

    struct BlockingHandler {
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        finished: Arc<AtomicBool>,
    }

    impl Handler for BlockingHandler {
        fn handle(&self, _request: Request) -> Response {
            let _ = self.started.send(());
            let _ = self
                .release
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv();
            self.finished.store(true, Ordering::SeqCst);
            Response::new(b"done".to_vec())
        }
    }

    #[test]
    fn shutdown_drains_in_flight_and_refuses_new_connections() {
        let addr = free_addr();
        let shutdown = Shutdown::new();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let drained_after_finish = Arc::new(AtomicBool::new(false));
        let drain_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let handler = BlockingHandler {
            started: started_tx,
            release: Mutex::new(release_rx),
            finished: Arc::clone(&finished),
        };
        let server_shutdown = shutdown.clone();
        let hook_finished = Arc::clone(&finished);
        let hook_after = Arc::clone(&drained_after_finish);
        let hook_calls = Arc::clone(&drain_calls);
        let server = thread::spawn(move || {
            serve_with_shutdown(
                handler,
                Listen {
                    addr,
                    threads: 2,
                    queue: 4,
                },
                server_shutdown,
                Duration::from_secs(5),
                move || {
                    hook_calls.fetch_add(1, Ordering::SeqCst);
                    hook_after.store(hook_finished.load(Ordering::SeqCst), Ordering::SeqCst);
                },
            )
            .unwrap();
        });

        let client = thread::spawn(move || {
            let mut stream = connect_retry(addr);
            stream
                .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply
        });

        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        shutdown.trigger();

        // Wait for the accept loop to drop the listener and refuse new connections.
        let end = Instant::now() + Duration::from_secs(2);
        let refused = loop {
            match TcpStream::connect(addr) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => break true,
                Ok(mut s) => {
                    let mut reply = String::new();
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = s.read_to_string(&mut reply);
                    if reply.starts_with("HTTP/1.1 503") {
                        break true;
                    }
                }
                Err(_) => {}
            }
            if Instant::now() >= end {
                break false;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(refused, "expected new connection after shutdown to fail");

        release_tx.send(()).unwrap();
        let reply = client.join().unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
        assert!(reply.ends_with("\r\n\r\ndone"), "{reply}");

        server.join().unwrap();
        assert_eq!(drain_calls.load(Ordering::SeqCst), 1);
        assert!(drained_after_finish.load(Ordering::SeqCst));
    }

    #[test]
    fn shutdown_returns_at_deadline_and_runs_on_drain() {
        let addr = free_addr();
        let shutdown = Shutdown::new();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(AtomicBool::new(false));

        let handler = BlockingHandler {
            started: started_tx,
            release: Mutex::new(release_rx),
            finished,
        };
        let server_shutdown = shutdown.clone();
        let hook_drained = Arc::clone(&drained);
        let server = thread::spawn(move || {
            let start = Instant::now();
            serve_with_shutdown(
                handler,
                Listen {
                    addr,
                    threads: 1,
                    queue: 1,
                },
                server_shutdown,
                Duration::from_millis(150),
                move || hook_drained.store(true, Ordering::SeqCst),
            )
            .unwrap();
            start.elapsed()
        });

        let client = thread::spawn(move || {
            let mut stream = connect_retry(addr);
            stream
                .write_all(b"GET /stuck HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
        });

        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        shutdown.trigger();
        let elapsed = server.join().unwrap();
        assert!(drained.load(Ordering::SeqCst));
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown waited too long: {elapsed:?}"
        );
        let _ = release_tx.send(());
        let _ = client.join();
    }

    struct OkHandler;

    impl Handler for OkHandler {
        fn handle(&self, _request: Request) -> Response {
            Response::new(b"ok".to_vec())
        }
    }

    #[test]
    fn shutdown_handle_accepts_without_poll_delay() {
        assert_eq!(DEFAULT_SHUTDOWN_DEADLINE, Duration::from_secs(8));
        assert_eq!(
            wake_target("0.0.0.0:8080".parse().unwrap()),
            "127.0.0.1:8080".parse().unwrap()
        );
        assert_eq!(
            wake_target("[::]:8080".parse().unwrap()),
            "[::1]:8080".parse().unwrap()
        );

        let addr = free_addr();
        let shutdown = Shutdown::new();
        let server_shutdown = shutdown.clone();
        let server = thread::spawn(move || {
            serve_with_shutdown(
                OkHandler,
                Listen {
                    addr,
                    threads: 2,
                    queue: 4,
                },
                server_shutdown,
                DEFAULT_SHUTDOWN_DEADLINE,
                || {},
            )
            .unwrap();
        });

        // Warm up until the listener is ready.
        let mut first = connect_retry(addr);
        first
            .write_all(b"GET /warm HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        first.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");

        // With the old 25 ms poll loop, 20 idle sequential requests would take ~250-500 ms.
        let start = Instant::now();
        for _ in 0..20 {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .write_all(b"GET /fast HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(150),
            "20 sequential requests took too long ({elapsed:?}), accept may be polling"
        );

        shutdown.trigger();
        server.join().unwrap();
    }
}
