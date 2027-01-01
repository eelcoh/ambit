use punk_runtime_caps_std::{MemKv, StdClock};

#[test]
fn clock() {
    punk_runtime_caps_conformance::clock(&StdClock::new());
}

#[test]
fn kv() {
    punk_runtime_caps_conformance::kv(&MemKv::new());
}
