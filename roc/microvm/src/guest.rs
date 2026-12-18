//! The guest side of the contract: what a server image does for the runtime.
//!
//! - [`secrets_loaded`] prints [`SECRETS_LOADED`](crate::contract::SECRETS_LOADED) after the
//!   guest fetched its settings, so the runtime can clear MMDS.
//! - [`Draining`] wraps the app's [`Handler`]; [`Draining::stop_on_shutdown_line`] reads the
//!   serial console (the guest's `stdin` on Hermit) and on
//!   [`SHUTDOWN`](crate::contract::SHUTDOWN) stops taking requests, waits for the running ones,
//!   and exits 0. The guest's exit report then gives the task its status.
//!
//! ambit's server has no shutdown of its own (and its core API stays as it is), so draining
//! works at the handler: new requests get 503 while running ones finish.

use std::io::{self, BufRead};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use ambit_server::http::{StatusCode, header};
use ambit_server::{Handler, Request, Response};

use crate::contract::{SECRETS_LOADED, SHUTDOWN};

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

    /// Starts a thread that reads `stdin` lines; on the shutdown line it drains and exits the
    /// process with status 0. On Hermit, `stdin` is the serial console the runtime writes to.
    ///
    /// Hermit's serial `stdin` returns no bytes while its buffer is empty, so an empty read is
    /// retried there; elsewhere it is end of input and the thread ends.
    pub fn stop_on_shutdown_line(self) -> io::Result<Self> {
        let drain = self.drain();
        thread::Builder::new()
            .name("punk-microvm-shutdown".into())
            .spawn(move || {
                if wait_for_shutdown(io::stdin().lock()) {
                    drain.start();
                    eprintln!("punk-microvm: draining");
                    drain.wait_idle();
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
