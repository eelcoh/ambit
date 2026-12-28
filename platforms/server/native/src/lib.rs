//! Native backend for the server platform: development, tests and debugging on Linux/Mac.
#![forbid(unsafe_code)]

pub use ambit_caps_native::{MemKv, OsRandom, StdClock};
pub use ambit_server_std::{
    DEFAULT_SHUTDOWN_DEADLINE, Listen, MAX_BODY, Shutdown, serve, serve_with_shutdown,
};

/// Installs the tracing subscriber. The platform owns it; the app only uses the facade.
pub fn init_tracing() {
    tracing_subscriber::fmt().init();
}
