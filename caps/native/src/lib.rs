//! Capabilities on a desktop OS (Linux/Mac): the OS CSPRNG, and the clock and memory store they
//! share with other backends. The single-file store is `punk-runtime-caps-kv-native`.
#![forbid(unsafe_code)]

use punk_runtime_caps::Random;

pub use punk_runtime_caps_std::{MemKv, StdClock};

/// The OS CSPRNG.
pub struct OsRandom;

impl Random for OsRandom {
    fn fill(&self, buf: &mut [u8]) {
        getrandom::fill(buf).expect("OS random source unavailable");
    }
}
