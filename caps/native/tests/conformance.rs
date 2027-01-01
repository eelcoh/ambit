use punk_runtime_caps_native::{OsRandom, StdClock};

#[test]
fn clock() {
    punk_runtime_caps_conformance::clock(&StdClock::new());
}

#[test]
fn random() {
    punk_runtime_caps_conformance::random(&OsRandom);
}
