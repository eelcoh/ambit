//! Runs the capability conformance suite inside the unikernel. Exits 0 when everything passes.
//! `scripts/hermit-conformance.sh` boots it in QEMU and checks the exit code.

use punk_runtime_server_hermit::{EphemeralKv, HermitRandom, StdClock};

fn main() {
    punk_runtime_caps_conformance::clock(&StdClock::new());
    println!("conformance: clock ok");
    punk_runtime_caps_conformance::random(&HermitRandom::new().expect("entropy"));
    println!("conformance: random ok");
    punk_runtime_caps_conformance::kv(&EphemeralKv::new());
    println!("conformance: kv ok");
}
