//! The guest side of the contract: what a server image does for the runtime.
//!
//! - [`secrets_loaded`] prints [`SECRETS_LOADED`](crate::contract::SECRETS_LOADED) after the
//!   guest fetched its settings, so the runtime can clear MMDS.
//! - [`Draining`] wraps the app's [`Handler`]; [`Draining::stop_on_shutdown_line`] reads the
//!   serial console (the guest's `stdin` on Hermit) and on
//!   [`SHUTDOWN`](crate::contract::SHUTDOWN) stops taking requests, waits for the running ones,
//!   and exits 0. The guest's exit report then gives the task its status.
//!
//! punk-runtime's server has no shutdown of its own (and its core API stays as it is), so draining
//! works at the handler: new requests get 503 while running ones finish.

use std::io::{self, BufRead};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use punk_runtime_server::http::{StatusCode, header};
use punk_runtime_server::{Handler, Request, Response};

use crate::contract::{SECRETS_LOADED, SHUTDOWN};

/// Maximum time to drain handlers before starting the shutdown callback.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);
/// Hard limit on the best-effort callback, enforced by an independent exit thread.
pub const SHUTDOWN_CALLBACK_TIMEOUT: Duration = Duration::from_secs(2);

/// Tells the runtime the settings are loaded (see the module docs).
pub fn secrets_loaded() {
    println!("{SECRETS_LOADED}");
}

/// Shared by a [`Draining`] handler and its shutdown thread.
#[derive(Default)]
pub struct Drain {
    draining: AtomicBool,
    running: AtomicUsize,
}

impl Drain {
    /// Stops taking requests. Requests already in the handler keep running.
    pub fn start(&self) {
        self.draining.store(true, Ordering::SeqCst);
    }

    /// Whether [`start`](Self::start) was called.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Requests in the handler now.
    pub fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }

    /// Waits until all handlers finish or the deadline expires. Call after [`start`](Self::start).
    /// A false result means requests remain in flight; they cannot delay shutdown indefinitely.
    pub fn wait_idle_until(&self, deadline: Instant) -> bool {
        while self.running() > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        true
    }

    /// Waits until no request is in the handler. Call after [`start`](Self::start).
    pub fn wait_idle(&self) {
        while self.running() > 0 {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A handler that refuses new requests with 503 once draining.
pub struct Draining<H> {
    inner: H,
    drain: Arc<Drain>,
}

impl<H: Handler> Draining<H> {
    pub fn new(inner: H) -> Self {
        Self {
            inner,
            drain: Arc::new(Drain::default()),
        }
    }

    /// The drain state, for a caller that stops in another way.
    pub fn drain(&self) -> Arc<Drain> {
        Arc::clone(&self.drain)
    }

    /// Reads the runtime's shutdown line, drains handlers, and exits with status 0.
    /// Equivalent to [`Self::stop_on_shutdown_line_then`] with an empty callback.
    pub fn stop_on_shutdown_line(self) -> io::Result<Self> {
        self.stop_on_shutdown_line_then(|| {})
    }

    /// Starts the single serial-stdin reader. On the shutdown line it refuses new requests,
    /// drains for at most [`DEFAULT_DRAIN_TIMEOUT`], then calls `on_drain` before exiting 0.
    /// The callback also runs if the drain deadline expires with requests still in flight.
    ///
    /// `on_drain` owns a best-effort flush, not a second signal or stdin handler. An independent
    /// thread exits the process after [`SHUTDOWN_CALLBACK_TIMEOUT`], even if the callback hangs
    /// (including while dropping its captures). No callback thread is joined. The total budget
    /// is at most the drain timeout plus the callback timeout; allow for that in the runtime's
    /// grace period. If the deadline thread cannot start, the process exits without flushing.
    ///
    /// Hermit's serial stdin returns no bytes while empty, so empty reads are retried there;
    /// elsewhere EOF ends the reader without draining, calling the callback, or exiting.
    pub fn stop_on_shutdown_line_then(
        self,
        on_drain: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let drain = self.drain();
        thread::Builder::new()
            .name("punk-microvm-shutdown".into())
            .spawn(move || {
                if wait_for_shutdown(io::stdin().lock()) {
                    drain.start();
                    // Arm the independent exit before drain, logging, or callback code can
                    // block. The atomic phase update starts the callback's own hard budget.
                    let started = Instant::now();
                    let drain_deadline = started + DEFAULT_DRAIN_TIMEOUT;
                    let total = DEFAULT_DRAIN_TIMEOUT + SHUTDOWN_CALLBACK_TIMEOUT;
                    let cutoff = Arc::new(AtomicU64::new(total.as_nanos() as u64));
                    let timer_cutoff = cutoff.clone();
                    if thread::Builder::new()
                        .name("punk-microvm-exit".into())
                        .spawn(move || {
                            loop {
                                let elapsed = started.elapsed();
                                let limit =
                                    Duration::from_nanos(timer_cutoff.load(Ordering::Acquire));
                                if elapsed >= limit {
                                    std::process::exit(0);
                                }
                                // Shutdown only: use the same short sleeps as handler drain,
                                // without relying on timed channel waits in the guest kernel.
                                thread::sleep((limit - elapsed).min(Duration::from_millis(10)));
                            }
                        })
                        .is_err()
                    {
                        std::process::exit(0);
                    }
                    eprintln!("punk-microvm: draining");
                    if !drain.wait_idle_until(drain_deadline) {
                        eprintln!("punk-microvm: drain deadline reached");
                    }
                    cutoff.store(
                        (started.elapsed() + SHUTDOWN_CALLBACK_TIMEOUT)
                            .min(total)
                            .as_nanos() as u64,
                        Ordering::Release,
                    );
                    on_drain();
                    std::process::exit(0);
                }
            })?;
        Ok(self)
    }
}

/// Reads lines until the shutdown line (true) or the end of input (false).
fn wait_for_shutdown(mut input: impl BufRead) -> bool {
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) if cfg!(target_os = "hermit") => thread::sleep(Duration::from_millis(50)),
            Ok(0) => return false,
            Ok(_) if line.trim_end() == SHUTDOWN => return true,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) if cfg!(target_os = "hermit") => thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
}

impl<H: Handler> Handler for Draining<H> {
    fn handle(&self, req: Request) -> Response {
        // Count first, then check: with the drain thread's "set, then read the count" (both
        // SeqCst), either this request sees the drain and refuses, or the drain sees it running.
        self.drain.running.fetch_add(1, Ordering::SeqCst);
        let _done = Done(&self.drain);
        if self.drain.is_draining() {
            let mut response = Response::new(Vec::new());
            *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
            response.headers_mut().insert(
                header::CONNECTION,
                header::HeaderValue::from_static("close"),
            );
            return response;
        }
        self.inner.handle(req)
    }
}

/// Uncounts a request when it leaves the handler, also when it panics.
struct Done<'a>(&'a Drain);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct Ok200;

    impl Handler for Ok200 {
        fn handle(&self, _: Request) -> Response {
            Response::new(b"ok".to_vec())
        }
    }

    fn request() -> Request {
        Request::new(Vec::new())
    }

    #[test]
    fn requests_pass_until_draining_then_get_503() {
        let handler = Draining::new(Ok200);
        assert_eq!(handler.handle(request()).status(), StatusCode::OK);
        handler.drain().start();
        let response = handler.handle(request());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::CONNECTION], "close");
        assert_eq!(handler.drain().running(), 0);
    }

    #[test]
    fn a_running_request_is_counted_until_it_returns() {
        let (tx, rx) = mpsc::channel();
        let (entered_tx, entered) = mpsc::channel();
        struct Wait(
            std::sync::Mutex<mpsc::Receiver<()>>,
            std::sync::Mutex<mpsc::Sender<()>>,
        );
        impl Handler for Wait {
            fn handle(&self, _: Request) -> Response {
                self.1.lock().unwrap().send(()).unwrap();
                self.0.lock().unwrap().recv().unwrap();
                Response::new(Vec::new())
            }
        }
        let handler = Arc::new(Draining::new(Wait(
            std::sync::Mutex::new(rx),
            std::sync::Mutex::new(entered_tx),
        )));
        let running = {
            let handler = Arc::clone(&handler);
            thread::spawn(move || handler.handle(request()).status())
        };
        entered.recv().unwrap();
        let drain = handler.drain();
        drain.start();
        assert_eq!(drain.running(), 1);
        tx.send(()).unwrap();
        drain.wait_idle();
        assert_eq!(running.join().unwrap(), StatusCode::OK);
    }

    #[test]
    fn a_drain_deadline_does_not_wait_forever() {
        let drain = Drain::default();
        drain.start();
        assert!(drain.wait_idle_until(Instant::now()));
        drain.running.store(1, Ordering::SeqCst);
        let started = Instant::now();
        assert!(!drain.wait_idle_until(started + Duration::from_millis(20)));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(drain.running(), 1);
    }

    #[test]
    fn only_the_exact_shutdown_line_stops() {
        let stop = |text: &str| wait_for_shutdown(io::Cursor::new(text.to_owned()));
        assert!(stop("hello\npunk-microvm: shutdown\n"));
        assert!(stop("punk-microvm: shutdown\r\n"));
        assert!(stop("punk-microvm: shutdown"));
        assert!(!stop("punk-microvm: shutdown now\n"));
        assert!(!stop(" punk-microvm: shutdown\n"));
        assert!(!stop(""));
    }
}
