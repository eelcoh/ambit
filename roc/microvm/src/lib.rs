//! `punk-runtime-roc-microvm`: an punk-runtime-roc server image as a Firecracker microVM behind containerd
//! (punk ADR 0020, amendment "one runtime in the app binary").
//!
//! - [`runtime`] (Linux): the OCI runtime that `containerd-shim-runc-v2` runs as its
//!   `BinaryName`. A server's `main` calls [`runtime::dispatch`] first, so the app binary is
//!   its own runtime; the node's `punk-microvm` is the same code with no app.
//! - [`guest`]: what the image does for the runtime (graceful drain, "secrets loaded").
//! - [`contract`]: what the two agree on, versioned.
//!
//! punk-runtime's core API is unchanged: this crate only uses the server contract (`punk-runtime-server`).

pub mod contract;
pub mod guest;
#[cfg(target_os = "linux")]
pub mod runtime;
