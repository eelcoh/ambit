//! Exercises the public shutdown path, including process exit, on native and real Hermit.
//! The pending counter stands in for telemetry owned by the caller; no exporter is built here.
use punk_runtime_roc_microvm::guest::Draining;
use punk_runtime_server::{Handler, Request, Response};
#[cfg(target_os = "hermit")]
use hermit as _;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct InFlight {
    pending: Arc<AtomicUsize>,
    release: Arc<std::sync::atomic::AtomicBool>,
    entered: std::sync::mpsc::SyncSender<()>,
}
impl Handler for InFlight {
    fn handle(&self, _: Request) -> Response {
        self.entered.send(()).unwrap();
        while !self.release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        println!("shutdown-fixture: request completed");
        Response::new(Vec::new())
    }
}

struct FlushOwner(bool);
impl Drop for FlushOwner {
    fn drop(&mut self) {
        if self.0 {
            loop {
                std::thread::park();
            }
        }
    }
}

fn main() {
    let mode = std::env::var("SHUTDOWN_TEST_MODE").unwrap_or_else(|_| "flush".into());
    let pending = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (entered, ready) = std::sync::mpsc::sync_channel(1);
    let handler = Draining::new(InFlight {
        pending: pending.clone(),
        release: release.clone(),
        entered,
    });
    let drain = handler.drain();
    let control = drain.clone();
    let hung_request = mode == "request-hang" || mode == "both-hang";
    let owner = FlushOwner(mode == "drop-hang");
    std::thread::spawn(move || {
        while !control.is_draining() {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !hung_request {
            // Make the ordering observable: the shutdown reader must wait for this handler.
            std::thread::sleep(Duration::from_millis(100));
            release.store(true, Ordering::SeqCst);
        }
    });
    let handler = Arc::new(if mode == "wrapper" {
        handler.stop_on_shutdown_line().unwrap()
    } else {
        handler
            .stop_on_shutdown_line_then(move || {
                assert!(drain.is_draining());
                if hung_request {
                    assert_eq!(drain.running(), 1);
                    assert_eq!(pending.load(Ordering::SeqCst), 0);
                } else {
                    assert_eq!(drain.running(), 0);
                    assert_eq!(pending.swap(0, Ordering::SeqCst), 1);
                }
                println!("shutdown-fixture: flush started");
                std::io::stdout().flush().unwrap();
                if mode == "callback-hang" || mode == "both-hang" {
                    loop {
                        std::thread::park();
                    }
                }
                println!("shutdown-fixture: flush completed");
                std::io::stdout().flush().unwrap();
                drop(owner);
            })
            .unwrap()
    });
    std::thread::spawn(move || handler.handle(Request::new(Vec::new())));
    ready.recv().unwrap();
    println!("shutdown-fixture: request in flight");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}
