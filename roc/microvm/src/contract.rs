//! The contract between the runtime and the image it runs (punk ADR 0020, amendment "one
//! runtime in the app binary", point 3a).
//!
//! Under one `punk` RuntimeClass, a runtime from one release runs images built with another, so
//! everything the runtime reads from an image, and every line the two exchange over the serial
//! console, is part of a versioned contract. The image states its version in [`IMAGE_FILE`]; a
//! runtime refuses a version it doesn't know rather than guess.

/// The contract version this crate writes and reads.
pub const VERSION: u32 = 1;

/// The contract versions this runtime can run.
pub const SUPPORTED: &[u32] = &[1];

/// The image's description of itself, a JSON file at this path inside the image:
///
/// ```json
/// {"contract": 1, "guest": "/app", "loader": "/hermit-loader", "settings": ["DATABASE_URL"]}
/// ```
///
/// - `guest`, `loader`: absolute paths inside the image (they must stay inside it).
/// - `settings`: the environment variables the guest receives through MMDS (its declared
///   settings and database URLs). Any other variable of the task is dropped, except
///   [`BOOT_ENV`].
pub const IMAGE_FILE: &str = "/punk-microvm.json";

/// Environment variables passed as Hermit `env=` boot arguments: never secret, owned by the
/// runtime. Everything else goes through MMDS or is dropped.
pub const BOOT_ENV: &[&str] = &["PORT"];

/// The guest prints this line once it has fetched its settings; the runtime then clears MMDS.
/// The guest controls it, so it is not a trust signal: a guest that prints it early only clears
/// its own settings early, and the runtime clears them after a timeout either way.
pub const SECRETS_LOADED: &str = "punk-microvm: secrets loaded";

/// The runtime writes this line to the guest's serial input to ask for a graceful stop: stop
/// taking requests, finish the running ones, exit 0.
pub const SHUTDOWN: &str = "punk-microvm: shutdown";

/// Where the guest finds its settings bundle (a flat JSON object of strings), through MMDS v2.
/// Set as the `PUNK_SECRETS_URL` boot argument when the image declares settings.
pub const SECRETS_URL: &str = "http://169.254.169.254/punk/secrets";

/// The name of the boot argument that carries [`SECRETS_URL`].
pub const SECRETS_URL_ENV: &str = "PUNK_SECRETS_URL";
