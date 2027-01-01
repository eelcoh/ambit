//! Wiring for the up example. Human-owned.
//!
//! What up may reach: the site (scheme, host and port) of each address typed on its command
//! line, and nothing else. A redirect to another site isn't followed. On Linux the operating
//! system also holds it to those ports, and to no files.

use std::process::ExitCode;

use punk_runtime_caps_net::{Origin, Scope};
use punk_runtime_caps_net_native::{HttpOptions, NativeHttp};
use punk_runtime_cli_native::StdClock;
use punk_runtime_lockdown::Lockdown;

fn main() -> ExitCode {
    let args = punk_runtime_cli_native::args();
    let sites = args.named(|url| {
        Ok(NativeHttp::new(
            Scope::new([Origin::of(url)?]),
            HttpOptions::default(),
        ))
    });

    if let Err(e) = Lockdown::new().allow(&sites.open_all()).apply_or_warn("up") {
        eprintln!("up: {e}");
        return ExitCode::FAILURE;
    }

    let app = up::init(StdClock::new(), sites);
    ExitCode::from(punk_runtime_cli_native::run(app, &args).0)
}
