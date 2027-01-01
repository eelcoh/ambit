# Design notes

## Premise
Humans hardly read agent-written code anymore. So stop optimising code for human reading and
optimise for **guarantees**: the human reads a small, enforced contract; agents write and maintain
the implementation behind it. Trust comes from the compiler and the platform, not from review.

The core idea is **Roc's platform model, in Rust**: the app has no ambient authority, and all
effects come from capabilities that a platform hands in. Unikernels are one way to deploy this
(the minimal-attack-surface target), not the point of the project.

A second goal is **attack surface**. Most deployed software ships huge amounts of code, libraries
and binaries that nobody needs. If the capability set says exactly what an app can do, the deployed
artifact should contain only that, and the OS should enforce only that.

## Decisions so far
- **No new language.** Considered an ML-family language (Haskell/Elm/Roc style) built for agents;
  rejected because of the missing training data and toolchain. **Rust**: agents write it
  well, strong types, good compiler errors.
- **No ambient authority in the app.** A function's capability parameters are its effect signature.
- Clock and randomness are capabilities too, which gives deterministic tests.
- Contracts: doc tests as examples, `proptest` for properties; Verus later, maybe.

## Concepts
Two axes: **platform** (what the app is written against) and **backend** (where it runs).

### Capabilities
A shared library of capability traits, reused across platforms: `Clock`, `Random`, `Log`, `Kv`,
scoped `Fs`, `Outbound`, ... Each platform picks a subset.

### Platform = entry shape + capability set
As in Roc, each platform defines its own API, and apps target one platform. Platforms differ
mainly in how the platform calls the app. **The platform owns `main` and the event loop**:

| platform | entry shape                                                    |
|----------|----------------------------------------------------------------|
| `cli`    | `run(args, io) -> done` (an exit code, or what the wiring does next) |
| `server` | `handle(request, caps) -> response`                            |
| `tui`    | `update(model, event) -> (model, commands)`, `view(model) -> View` |
| `gui`    | same Elm shape as `tui`, with a different `View` vocabulary    |

Because the platform owns concurrency, async vs blocking becomes a backend detail and doesn't
leak into the app's contract.

For `tui`/`gui`, the app returns a description of the view and never touches the terminal or
window. `update` and `view` are pure: snapshot tests and deterministic replay of event sequences,
which agents can check without a screen. Effects are commands the platform runs with its
capabilities. No attempt to run the same UI app on both `tui` and `gui`; shared logic goes in a
plain library crate.

`gui`: don't invent a widget vocabulary. Adopt a toolkit whose model already fits (**iced** is
the Elm architecture; Slint and gpui are alternatives) and accept its view types as part of that
platform's contract.

### Backend = where a platform runs
Every backend implements its platform's **full** contract. Constrained environments get fewer
backends or their own platform, never a partial implementation.

| platform | backends                                                       |
|----------|----------------------------------------------------------------|
| `server` | native (dev/test), hermit (acceptance/prod), sim, maybe wasi   |
| `cli`    | native, sim                                                    |
| `tui`    | terminal (crossterm/ratatui), headless                         |
| `gui`    | native (Mac/Linux via the toolkit), headless                   |
| `browser`| wasm-web                                                       |

- **native**: Linux/Mac, for development, debugging, tests.
- **hermit**: **Hermit unikernel**. The same app crate deployed as a VM image with only the drivers
  the capabilities need (cf. MirageOS: app functorised over devices, Unix backend for dev,
  unikernel for prod). Fallback if Hermit falls short: Unikraft/Nanos running the Linux binary
  (deployment only, no link to the capability traits).
- **sim**: in-memory capabilities with deterministic clock, randomness and network.
  Deterministic simulation testing (TigerBeetle/FoundationDB style) almost for free.
- **headless**: renders `View` to a buffer for snapshot tests.

### Capabilities compile to the backend's isolation mechanism
The capability set the human reads is also the input for the backend's own sandboxing, so there
is defence in depth on every backend, not just the unikernel:

| backend          | capabilities become                              |
|------------------|--------------------------------------------------|
| hermit           | kernel features/drivers linked into the image    |
| wasi             | the component's imports                          |
| macOS            | App Sandbox entitlements                         |
| Linux desktop    | Flatpak permissions/portals                      |
| Linux native     | Landlock + seccomp (`caps/lockdown`)             |

With hermit, the capability list doubles as the bill of materials: no storage capability, no
virtio-fs driver in the image.

### Hermit: minimal by default
**Minimal is the main principle.** Never make the human choose what the capability list already
says. Two kinds of kernel configuration:
- **Capability-driven: derived.** Each hermit capability implementation is its own crate and
  depends on `hermit` with `default-features = false` plus exactly the features it needs (an HTTP
  server capability: `tcp`, network driver; a storage capability: `fs`/`virtio-fs`). Cargo unifies
  features over the dependency graph, and hermit's `build.rs` forwards exactly those to the kernel
  build, so the kernel gets the union for the capabilities actually wired in `run-hermit`. The
  dependency allowlist keeps `hermit` out of the apps, so an app can't add features.
- **Deployment-driven: a user choice, from a fixed set of profiles.** Depends on where the image
  runs, not on what the app does: `qemu` (PCI + ACPI, virtio-net over PCI), `firecracker`
  (virtio-mmio, no PCI/ACPI), `uhyve` (no device emulation). Plus DHCP vs static IP, SMP, memory.
  The user picks a profile, not individual features.
- **The human approves changes, not choices.** The attack-surface report lists enabled kernel
  features and drivers per build; CI shows the diff. A new capability pulling in `fs` shows up as
  "storage added".

Measured in the spike: hermit's default features (dns, udp, virtio-fs, smp, ...) triple the image.
Without them: 5.4 MB → 1.7 MB (0.56 MB gzipped), first response 0.44 s → 0.26 s, 64 MB → 48 MB RAM.

### User-granted capabilities (powerbox)
UI apps get capabilities from the user: a file picker returns a capability for that one file or
directory. Same model as macOS security-scoped bookmarks and the Flatpak document portal. The app
has no `Fs`, only "files the user handed me".

## Server platform API
```rust
// caps/: shared across platforms
pub trait Clock: Send + Sync { fn now(&self) -> SystemTime; fn elapsed(&self) -> Duration; }
pub trait Random: Send + Sync { fn fill(&self, buf: &mut [u8]); }
pub trait Kv: Send + Sync { get, put, delete, scan(prefix) }

// platforms/server/api
pub type Request = http::Request<Vec<u8>>;
pub type Response = http::Response<Vec<u8>>;
pub trait Handler: Send + Sync + 'static { fn handle(&self, req: Request) -> Response; }

// app: this signature is the app's whole capability declaration
pub fn init(clock: impl Clock, random: impl Random, kv: impl Kv, config: Config) -> impl Handler

// run-<backend>: wiring only
server_native::serve(app::init(NativeClock::new(), OsRandom, NativeKv::open(..)?, cfg), listen)
```
- **Capabilities are `init`'s parameters.** One line lists everything the app can do. If the agent
  adds a capability, the human-owned wiring stops compiling: widening authority requires a change
  to a protected file, enforced by the type system.
- **Generics (`impl Trait`), not `dyn`.** Zero cost; a capability a backend lacks is a compile
  error; sim plugs in other types. Internal functions take only what they use
  (`fn expire(clock: &impl Clock, kv: &impl Kv)`).
- **Synchronous handler, the platform owns concurrency** (`Handler: Send + Sync`): a thread pool
  on native, blocking on hermit. Async, if ever needed, is a different platform shape.
- **State lives in capabilities.** `handle(&self)` is read-only; mutable state goes through `Kv`.
- **`http` crate types**, bodies as `Vec<u8>`, no streaming for now.
- **Config is a typed struct** passed in by the wiring; `std::env` is forbidden in the app.
- **Logging: the `tracing` facade**, an explicit exception to "no ambient authority": write-only
  output to an operator-controlled sink. The platform owns the subscriber; tests capture with a
  scoped subscriber.
- `Random` must be a CSPRNG on real backends. On hermit: the kernel CSPRNG is ChaCha20 seeded
  from **RDSEED** (not RDRAND). Without RDSEED it silently falls back to a timestamp-seeded LCG and
  still reports success. So `HermitRandom::new()` fails closed: it checks CPUID at runtime and the
  wiring refuses to start. Not `is_x86_feature_detected!`: the hermit target enables `rdseed` as a
  compile-time feature, so that macro is constant `true`. QEMU needs `rdseed` in `-cpu`.
- hermit has no durable `Kv` until the storage spike. `EphemeralKv` exists, and wiring it is a
  visible choice in `run-hermit` to lose data on restart.
- **The platform bounds resources, not the app.** The server has a fixed worker pool with fixed
  stacks and a bounded accept queue (503 when full), per-read timeouts and a per-connection
  deadline, and hard limits on head (16 KiB, 431) and body (1 MiB, 413). Chunked bodies get 501.
  `tiny_http` spawned a thread per connection without limit, which crashed the 64 MB hermit VM at
  20 concurrent requests; the replacement is a small server on `httparse` (fewer dependencies too).

## TUI platform API
Same principles as the server: capabilities are `init`'s parameters, generics, the platform owns
`main`, the loop and concurrency. Shaped by two real apps to migrate: `sonos-tui` (ratatui, LAN
HTTP to speakers, SSDP discovery, Spotify OAuth) and `crossload` (ratatui + tears, book folders,
mounted e-readers, device over TCP/websocket, sqlite).

```rust
// platforms/tui/api
pub use ratatui_core::{buffer::Buffer, layout::Rect};   // and ratatui-widgets for apps
pub enum Event<M> { Key(KeyEvent), Paste(String), Resize(u16, u16), Msg(M) }
pub enum Cmd<M> { None, Quit, Batch(Vec<Cmd<M>>),
                  After(Duration, M),                               // timer, on the platform clock
                  Task(Box<dyn FnOnce() -> M + Send>),              // blocking work, off the UI thread
                  Serial(Box<dyn FnOnce() -> M + Send>) }           // the same, one at a time, in order
pub trait App: 'static {
    type Msg: Send + 'static;
    fn update(&mut self, event: Event<Self::Msg>) -> Cmd<Self::Msg>;
    fn view(&self, area: Rect, buf: &mut Buffer);
}

// apps/todo: the example
pub fn init(clock: impl Clock, kv: impl Kv) -> impl App
```
- **ratatui types are the view vocabulary**, as `http` is for the server. `view` draws into a
  `Buffer` (ratatui's `Widget` signature). The app depends on `ratatui-core`/`ratatui-widgets`, never
  on `crossterm`: it can't touch the terminal, raw mode or stdout.
- **`update` mutates the model in place** and returns commands. That's the Elm shape in Rust idiom
  (no model cloning).
- **Blocking work is a `Task`**: a closure that captures the capabilities it needs (`Arc`) and
  returns a message. The platform runs it on a bounded pool, so the UI never blocks on the network.
  No `std::thread` in the app.
- **Backends.** `native`: crossterm, raw mode and alternate screen, and the terminal is restored
  on exit and on panic. `sim`: scripted events, tasks run inline, timers advance `SimClock`, and
  the final `Buffer` is asserted as text. The same event script always gives the same screen, so
  UI tests are deterministic and need no terminal.
- **The first event is `Resize`** with the current size, right after `start` and before any
  task result, on every backend: an app never has to guess its size.
- **`Serial` tasks** run one at a time in the order asked, on a thread of their own; plain
  `Task`s keep running alongside. For effects that must not overlap (one device, one session).
- **`start`** returns the first commands (the todo app loads its list as a task), so the first
  frame can say "loading…" instead of blocking.
- **Logging** goes to a file the wiring picks: stderr would draw over the screen.
- **Ordering is part of the contract**, tested in `platforms/tui/sim/tests`: timers fire in
  deadline order (ties in the order they were set), each at its own time on the clock; a timer
  set from a timer counts from when that one fired; tasks run in the order asked; nothing runs
  after `Quit`. On native, tasks run concurrently on 4 workers, so results can arrive in any
  order: an app that cares keys its messages.
- **Weight**: ratatui brings 40 crates into an app's tree (25 at run time, 15 build-time proc
  macros), against 14 for the server example. Acceptable for native-only terminal apps; the
  allowlist makes every one a reviewed choice.
- **Capabilities in order of need.** First increment: `Clock`, `Random`, `Kv`. For the migrations:
  - `Http`, `Discovery` and `WebSocket`: built, see below.
  - `Dir`: built (`caps/dir`, `caps/dir-native` on cap-std, `SimDir`), in three levels so `init`
    shows what an app can do to the files it gets: `Dir` reads; `DirWrite` also adds files and
    directories but never changes or removes what's there (a book copied to a card can't
    overwrite another); `DirModify` also replaces and removes files. New files are written aside,
    flushed, read back and compared, then renamed into place without replacing (atomic, also on
    FAT and APFS). The powerbox shape for a terminal: the wiring picks the tree, from arguments
    or config.
  - `Authorize` (OAuth login in the browser, loopback redirect): built, in `caps/net`.

## CLI platform API
Same principles again: capabilities are `init`'s parameters, the platform owns the process. Shaped
by `crossload`'s command line (about 1700 lines that sat in its wiring until now).

```rust
// platforms/cli/api
pub trait App { type Done; fn run(self, args: &[String], io: &mut Io<'_>) -> Self::Done; }
pub struct Io<'a> { input: &mut dyn BufRead, out: &mut dyn Write, err: &mut dyn Write,
                    terminal: Option<Terminal> }        // width and colour, when out is one
pub struct Named<T>;  // opens what the user named on the command line, and nothing else

// apps/keep: the example
pub fn init(clock: impl Clock, files: Named<OneFile>, folders: Named<impl DirWrite>) -> impl App

// run-keep: wiring
let args = punk_runtime_cli_native::args();
let app = keep::init(StdClock::new(), args.named(open::file), args.named(open::creating));
ExitCode::from(punk_runtime_cli_native::run(app, &args).0)
```
- **Naming is granting.** A path or address the user types is the user's choice, so it's the
  user's grant: the terminal's version of a file picker. The wiring wraps an opener of its
  choice in `args.named(..)`; the app gets a `Named<T>` that opens a value only if the user
  typed it (a whole argument, or the value of `--option=value`; not `-ofile`). What a name
  becomes is the wiring's choice and shows in `init`: a folder to read, a folder to add to
  (created on the first write), one file alone (`OneFile`: the folder it's in stays out of
  reach), a device on the local network.
- **Defaults from saved settings** count as named when the wiring says so (`named.also(..)`).
  Those settings are written by the app, so this is a hole the wiring opens knowingly, as in
  the tui: an app could save a path the user never typed. Per wiring, keep it to the settings
  the user sets.
- **The app parses its own arguments**, with any parser that only computes. clap's builder
  works; clap's derive doesn't (its generated code switches off whole clippy groups, which
  conflicts with the app rules' forbids: E0453). clap without its `color`, `env` and
  `wrap_help` features asks nothing of the terminal or the environment; help and errors are
  rendered to text and written through `Io`.
- **Output goes through `Io`**, never `println!` (forbidden in apps). `out` is the result, `err`
  is messages and progress. `terminal` is `Some` when `out` is a terminal, so tables line up
  there and come out tab-separated in a pipe.
- **`Done` goes back to the wiring**: an `Exit`, or what the wiring does next (crossload:
  "start the terminal interface with these settings").
- **Synchronous.** A command runs start to finish on the main thread; long work reports
  progress on `err` as it goes. No `Cmd`, no tasks.
- **Arguments must be text.** One that isn't valid UTF-8 stops the program with exit code 2
  before the app runs: a mangled copy could name a different file.
- **Backends.** `native`: the process's arguments and streams, the width from the terminal,
  `NO_COLOR`, and openers on `NativeDir` (`open::folder`, `mount`, `creating`, `file`). `sim`:
  a command line and input in, output and the result out as text; openers over named
  `SimDir`s (`folders`, `files`).

## Network capabilities
`caps/net` (traits and scopes), `caps/net-native`, and sim versions in `caps/sim`. Separate from
`punk-runtime-caps`, so apps without network access don't carry the `http` crate.

```rust
pub trait Http: Send + Sync { fn send(&self, req: Request) -> Result<Response, HttpError>; }
pub trait Discovery: Send + Sync { fn ssdp(&self, target: &str, wait: Duration) -> Result<Vec<Device>, _>; }

// wiring: the scope is the reviewable part
let http = NativeHttp::new(Scope::new([
    Origin::lan(Scheme::Http, 1400),                  // any speaker, by IP, port 1400
    Origin::parse("https://api.spotify.com")?,
    Origin::parse("https://accounts.spotify.com")?,
]), HttpOptions::default());
let discovery = NativeDiscovery::new(Targets::new(["urn:schemas-upnp-org:device:ZonePlayer:1"]));
```
- **The scope is checked before anything is sent**, by every implementation, sim included: a test
  that reaches outside the scope fails with `Denied` just as production does.
- An origin is scheme + host + port: exact (`https://api.spotify.com`), subdomains
  (`https://*.scdn.co`, not the domain itself), or **the local network**: private and
  link-local IP literals only, never a name (a name can resolve anywhere), never loopback.
- **No redirects** (a 3xx comes back; following it is a new request, checked again), no proxy
  from the environment, no cookies. Response bodies over the limit (16 MiB default) fail
  `TooLarge`; one timeout covers the whole request (10 s default).
- `Discovery` only searches granted SSDP targets and only keeps answers from local-network
  addresses. Multicast TTL 1: the search never leaves the network.
- Native: ureq with rustls (ring) and the bundled Mozilla roots. Verified against the internet:
  real HTTPS works, an expired certificate is refused (`--ignored` test).
- Blocking by design: apps call them from a `Cmd::Task`.
- **`WebSocket`**: `connect(url)` gives a connection with `send`, `recv` (pings answered for
  the app) and `close`. Same scopes as `Http`, with `ws://` origins (`Origin::lan(Scheme::Ws,
  81)` for a reader on the local network); an `http` origin doesn't grant `ws` or the other way
  round. Native: tungstenite over a TCP connection the capability opens, with a connect
  timeout, a timeout per read and write, and a message size limit (64 KiB default). Sim:
  `SimWebSocket::serve` plays the server, one closure per connection. Encrypted `wss://` isn't
  supported yet.
- **`Authorize`**: the OAuth flow for native apps (RFC 8252). The app builds the provider's URL
  (with `state`, PKCE) and checks what comes back; the capability opens the URL only if it's in
  its scope (`https://accounts.spotify.com`), so an app can't use the browser to reach anywhere
  else, and listens on `127.0.0.1:<port>` only while waiting. Native: `xdg-open`/`open` with all
  output discarded (the terminal is the app's), or `.without_browser()`. The opener is a helper
  started with the capability, before the lock: it stays outside it, opens only addresses at the
  scope's exact origins and checks each one itself, so a locked program never starts programs.
- Open for `sonos-tui`: the music-service endpoints (SMAPI) come from Sonos at run time, so
  they can't be listed in advance. Options: a subdomain scope per known service, or a scope
  that grows only with origins the speaker reported (needs a design).
- **Discovery on this machine finds nothing**, not even the router: firewalld's `public` zone
  drops the unicast answers to a multicast search (a Python search on the host shows the same).
  The speaker answers when addressed directly. A firewall rule is the user's call; a fixed
  source port for discovery would make that a single, narrow rule.

## Workspace shape (sketch)
```
caps/api/                  capability traits                           (human-owned)
caps/{std,native,sim}/     implementations, shared by all platforms    (human-owned)
caps/<kind>-native/        one per heavy dependency (kv: redb, dir: cap-std, net: ureq,
                           ws: tungstenite), so a program carries only what it wires
caps/conformance/          tests every implementation must pass        (human-owned)
platforms/<p>/api/         entry shape: the contract                   (human-owned)
platforms/<p>/<backend>/   event loop, IO; re-exports the caps it runs (human-owned)
apps/<name>/               all logic, no ambient authority             (agent-owned)
tools/cargo-punk-runtime/         the checks, for this repo and any other     (human-owned)
spec/                      properties and acceptance tests on the apps (human-owned)
run-<name>/                tiny binary crates: wiring only             (human-owned)
```
Capability implementations live apart from platforms: `NativeKv` is the same store for a server
and a terminal app.
One binary crate per backend rather than Cargo features: features unify badly across a workspace,
and backends need different target-specific dependencies.

## Enforcement
Applies to every crate under `apps/`. All of it is **`cargo punk-runtime check`** (`tools/cargo-punk-runtime`):
this repo runs it through `scripts/check.sh`, other projects install it at the same punk-runtime
commit as their `Cargo.lock` (see ADOPTING.md).
1. **Lints**: `disallowed-methods`/`disallowed-types` (std::fs, std::net, std::process, std::env,
   SystemTime::now, thread::spawn, ...) from `tools/cargo-punk-runtime/app-rules.toml`, **built into the
   tool** and handed to clippy through `CLIPPY_CONF_DIR`: a project has no copy an agent could
   edit, and an app's own `clippy.toml` is ignored (verified). The forbids are passed **on the clippy command line** (`-F`), not only
   via `#![forbid]` in the app's `src/lib.rs`: that file is agent-owned, and deleting the attribute plus an `#[allow]` silenced clippy
   completely. A command-line forbid can't be relaxed from source (E0453).
   **App checks** (via `cargo metadata`): an app has no build script and
   no proc-macro target; every crate reachable over normal and build edges is in its
   `allowed-deps.txt` (stale entries fail too); a directory under `apps/` that isn't a workspace
   member fails, so an app can't escape the checks; every dependency comes from crates.io,
   punk-runtime's repository or the workspace, so an allowlisted name from elsewhere is rejected; `Cargo.lock` must match.
   **No library the app runs with holds a run-time grant in `cackle.toml`** (only `terminate`),
   and the app has no entry: cackle attributes an API use to the crate whose code makes it, not
   to the caller, so a grant to a library is a grant to every app that can call it (found in
   `crossload`: `image` had `fs`, so `image::open(any path)` from the app would have passed).
   Build scripts, proc macros and build-only dependencies don't count: they run at build time.
2. **cackle** (`cargo acl`, `cackle.toml`): per-crate API permissions on compiled code, for every
   crate including dependencies. The apps have no entry: no restricted API, no unsafe. It sees
   code that ends up in a binary; unreachable code doesn't, and the lints catch that anyway. Build scripts
   and tests run in Bubblewrap. Catches what level 1 can't see: a dependency's use of
   `std::net`, or code that slips past the lints. punk-runtime narrows cackle's `fs`: a path is a name,
   so `std::path` is excluded, and the path functions that do reach the disk (`exists`,
   `metadata`, `read_dir`, `canonicalize`, ...) are their own API, `path_fs`. Otherwise every
   library that formats or clones a `PathBuf` needs `fs`, and the check above could never pass.
3. **Runtime isolation**: the backend's own mechanism (see table above).

Levels 1 and 2 apply on **every** backend, native included, so dev can't quietly use what prod
doesn't allow.

**Human review surface** = everything except `apps/` (where each `allowed-deps.txt` stays
human-owned): `caps/`, platforms, conformance, `spec/`, `run-*`, `scripts/`,
`cackle.toml`, `Cargo.toml`/`Cargo.lock`, `rust-toolchain.toml`, `.github/`. Listed in
`.github/CODEOWNERS`. Protection:
- **Merge gate** (an option, not used here: see Next steps): CODEOWNERS + branch protection
  ("require review from Code Owners"), plus CI.
  Only works if the agent pushes under **its own identity** (a bot account or GitHub App): the
  owner can't approve their own PR, and an agent using the owner's credentials *is* the owner.
- **Locally**: read-only mounts or sandbox write-deny rules for those paths. Not enabled in this
  repo, because here the platform itself is being built.
- A Claude Code `PreToolUse` hook only as fast feedback; it doesn't cover `sed -i`, `git checkout`,
  scripts, etc.

Capability signatures guarantee **authority**, not **correctness**. Correctness comes from `spec/`,
which the agent can't weaken.

## Engineering journey
Develop and test on the host, ship the minimal form:
- **dev**: native backend, `cargo run`, debugger, fast rebuilds.
- **test**: sim backend, deterministic.
- **acceptance**: hermit image (QEMU/uhyve), black-box suite over HTTP.
- **prod**: hermit image on Firecracker/uhyve.

Guarding against drift between backends ("works on native, breaks on Hermit"):
- Same level 1-2 enforcement on all backends.
- Conformance tests per capability, run against every backend.
- CI builds the app for every target of its platform on every change (Hermit's std has gaps:
  threads, DNS, some syscalls).
- The same black-box acceptance tests against the native binary and the hermit image.
- Observability (`Log`/tracing) is a capability with identical behaviour on all backends, because
  there is no debugger in prod.

For WASM, wasmtime on the host already runs the real artifact quickly; native is mainly for
debugger comfort.

## Attack surface
- Host side counts too: QEMU is a lot of device-emulation code next to a 1.2 MB image, so uhyve or
  Firecracker is part of the claim, not an optional extra.
- Measured per program by **`cargo punk-runtime report`** into `attack-surface.md` (human-owned):
  crates that ship and that run at build time, version, source, lines of Rust, what
  `cackle.toml` grants each, and Hermit kernel features. `cargo punk-runtime check` fails when it's
  out of date, so dependency creep from agents shows as a change to that file in the commit.
- Limits: lines count the whole package, code for other platforms included (`linux-raw-sys`
  is ~480k lines of bindings for every architecture), so they're a size class; the Hermit
  kernel, built by `hermit`'s build script, isn't counted, and cackle doesn't analyse crates
  only the hermit target uses (marked "not checked"). No binary sizes: they depend on the
  toolchain and build profile. The host VMM isn't covered yet.

## Roc layer (`punk-runtime-roc`)
punk-runtime stays Rust-first for its own apps. Alongside the Rust workspace, the repository carries a
separate, versioned Roc platform layer under `roc/` (`punk-runtime-roc`) with its own Cargo workspace,
`Cargo.lock`, `cackle.toml`, `attack-surface.md`, and release tags (`roc-v0.x.y`):

- **Isolation from core**: `roc/` is excluded from the root workspace (`Cargo.toml`). `roc/`
  crates may depend on punk-runtime's core crates by path; no core crate ever depends on `roc/`, and
  punk-runtime's core CI jobs stay Rust-only. `roc/` runs in its own CI job using a pinned released
  compiler.
- **Goals**: provide `server` (container, Hermit unikernel, microVM), `tui`, and `cli` Roc
  platforms. As with punk-runtime's Rust platforms, every backend implements its platform's full contract.
- **Versioning**: `punk-runtime-roc` has two public surfaces — its Rust crate API and its `.roc` platform
  API — both following semver from `roc-v0.1.0` and changing deliberately like punk-runtime's core.
  Because Roc is pre-1.0, its ABI tracks the pinned compiler commit named in each release.
- **Plain Roc vs. compiled-language guarantees**: plain Roc apps running against `punk-runtime-roc` get
  runtime/host enforcement only (granted capabilities, request isolation boundaries, per-request
  memory/timeout/stack limits, and runtime SQL/document guards). Compile-time checks such as
  literal SQL rules, table/row-level security rules, capability manifests, and query IR belong to
  higher-level compilers (such as punk).

## Open questions
- Capability granularity: narrow domain traits (`Payments`) give the best effect signatures but
  grow the human-owned platform code. Alternative: generic but scoped primitives (`Http` limited to
  a host allowlist, `Kv` limited to a namespace) wrapped into domain capabilities in the wiring, so
  the human reviews scopes, not implementations.
- `gui` toolkit choice.
- Threat model: a careless agent, or a compromised one (prompt injection via dependencies/docs)?
  Decides how hard levels 1-2 and the protection must be.

## Status
- `spikes/hermit-httpd/`: **works.** Blocking `tiny_http` server on Hermit 0.13.2 in QEMU/KVM.
  With minimal kernel features: ~0.26 s to first response, 0.56 MB gzipped image, 48 MB RAM.
  See its `NOTES.md` and `run.sh`.
- **Template workspace, `server` platform, native + sim: works.** `caps/`, `platforms/server/{api,
  native,sim}`, example `apps/shortener` (a link shortener using `Clock`, `Random`, `Kv`),
  `spec/`, `run-native/`. `scripts/check.sh` runs fmt, clippy, tests and the dependency check.
  - Level 1 verified: SystemTime::now, std::fs, File, TcpStream, Command, std::env, thread::spawn
    and println! in an app all fail clippy; `#[allow(clippy::disallowed_methods)]` is a hard error
    (E0453, conflicts with `forbid`).
  - `apps/shortener/allowed-deps.txt` covers the full normal tree including proc macros (`tracing-attributes`,
    `syn`, ...), because they run at build time with full authority. Stale entries also fail.
  - Native: redb for `Kv`, `getrandom`. Handler panics become 500.
  - Clippy only runs in `cargo clippy`, not `cargo build`: CI must run `scripts/check.sh`.
- **Enforcement levels 1 and 2 in CI** (`.github/workflows/ci.yml`): `check.sh` (fmt, clippy,
  app lints with command-line forbids, tests, the app checks, cackle), and acceptance on native
  and hermit (KVM on GitHub runners, Hermit std from hermit-os/rust-std-hermit). Verified bypass
  attempts, all rejected: `#![forbid]` removed + `#[allow]`; a `build.rs`; allowlisted name
  from a path; `TcpStream::connect` in an app (cackle: "uses disallowed API `net`").
- **`tui` platform, native + sim: works.** `platforms/tui/{api,native,sim}`, example `apps/todo`
  (`Clock`, `Kv`; storage as tasks, a status timer), `run-todo`, 12 spec tests on screens as
  text, 4 sim ordering tests. Native checked in a pseudo-terminal: items persist across runs, and
  raw mode, alternate screen, bracketed paste and the cursor are restored on quit. The same
  bypass checks hold for `todo` (E0453; cackle "uses disallowed API `net`").
- **`cargo punk-runtime` (check + init): works**, here and in a throwaway project that depends on punk-runtime
  from GitHub (init, allowlist, cackle, check passes). Bypass attempts against it rejected: an
  app's own permissive `clippy.toml`; `#![forbid]` removed + `#[allow]` (E0453).
- **The `sonos-tui` gaps, closed** (see ADOPTING.md): initial `Resize`, `Cmd::Serial`, `Dir` on
  cap-std (conformance on native and sim; escapes through symlinks are `Denied`), `Authorize`
  (loopback flow tested with a fake browser), `MemKv` in `caps/std`.
- **The `crossload` gaps, mostly closed** (see ADOPTING.md): `NativeDir::mount`/`creating` for
  folders that come and go (`Unavailable` while unplugged; `SimDir::plugged`); native `run`
  returns the app and stops its input reader, so the wiring can restart it in one process
  (checked in a pseudo-terminal, `examples/twice.rs`); `Cmd::task_with_progress` and
  `serial_with_progress` for messages from a running task. Open: a terminal powerbox, sim
  modification times, names on the local network, run-time endpoints, append, streamed bodies.
- **`cli` platform, native + sim: works.** `platforms/cli/{api,native,sim}`, example `apps/keep`
  (`Clock`, a `Named<OneFile>` for the files, a `Named<impl DirWrite>` for the folder), `run-keep`,
  6 tests on output as text, real-disk tests of the openers (a named file shows nothing else in
  its folder). Native checked in a pseudo-terminal: aligned columns there, tabs in a pipe, help
  and usage errors from clap's builder (exit 2), a non-UTF-8 argument refused (exit 2). 8
  dependencies.
- **Network capabilities: works, used by `apps/up`.** `Http`, `Discovery`, scopes; native
  (ureq + rustls, UDP) and sim. 8 scope tests, 4 native HTTP tests against a local server, 4 sim
  tests, SSDP answer parsing. Cackle permissions for the TLS stack (ring's C build, unsafe in
  rustls' dependencies), and `net`/`env` for ureq at run time (found by `up`, the first program
  here that sends requests; sonos and crossload had added it themselves).
  - `apps/up` (cli): `up URL...` says whether each address answers. Each address the user typed
    reaches its own site and nothing else (`Origin::of(url)` in the wiring, through `Named`), so
    a redirect elsewhere is shown, not followed. 6 sim tests (`SimHttp::scoped` gives each
    grant its own scope over the same fake web); checked against the internet: real HTTPS,
    an expired certificate refused, a 301 not followed, aligned in a terminal, tabs in a pipe.
  - Found by the report: `up` shipped redb, cap-std and tungstenite, unused, because the
    native crates bundled them. Split (see "Workspace shape"): `up` went from 61 outside crates
    to 36, `keep` lost redb.
- **Lockdown on Linux: works for every native program.** `caps/lockdown` (`punk-runtime-lockdown`):
  the wiring collects what each native capability reaches (`Grants`) and locks before the app
  runs. Landlock (ABI up to v9, best effort below): files and folders granted, read or
  read-write, nothing else readable; TCP connect and listen by port; explicit Unix domain sockets
  (`Grant::UnixSocket`, Landlock `ResolveUnix` on that path only); signals and abstract
  sockets scoped. seccomp: no `execve` unless granted, no ptrace, mount, namespaces, bpf,
  io_uring, kernel modules or keys; no internet sockets without a network grant. `keep` (named
  files read-only, named folders, `--into` made first) and `up` (each named origin's port and
  the resolver) run locked, and so do `todo` (its database and the terminal) and the server
  (its database and its port; acceptance suite passes locked, `Seccomp: 2` in its
  `/proc` status); 3 tests run locked children that try what they mustn't. Fully
  enforced on this machine's kernel (7.2). Limits: UDP isn't port-limited (Landlock has no UDP
  rules), TCP is by port not host (the scope does hosts), a mount that appears after the lock
  isn't covered.
- **Restarting a locked program: works.** `restartable()` first in `main` makes the process a
  supervisor that stays outside the lock, waits, and starts the program again (same arguments)
  when it ends itself with SIGUSR2 (`restart()`); otherwise it exits with the program's status.
  For crossload's settings, which can name new folders. Tested: a locked child restarts twice,
  its exit code comes through.
- **Attack-surface report: works.** `cargo punk-runtime report` writes `attack-surface.md`; `cargo
  punk-runtime check` fails when it's out of date (see "Attack surface").
- sim `MemKv` fault injection (`Faults::All`, `Faults::Writes`), with spec tests.
- **hermit backend: works.** `platforms/server/hermit`, `run-hermit`. `platforms/server/std` holds
  what native and hermit share: the bounded HTTP server and `StdClock`.
  - Kernel features derived as designed: `tcp` from the backend crate, `acpi`/`pci`/`dhcpv4`/
    `virtio-net` from the qemu profile in `run-hermit`, nothing else (checked with `cargo tree`).
  - Example app image: 1.3 MB (0.53 MB gzipped, LTO + strip, `image` profile), 0.25 s to first
    response.
  - `scripts/hermit-conformance.sh` runs the conformance suite inside the image under QEMU
    (Hermit's isa-debug-exit: QEMU status 3 = success, 1 = failure). Without RDSEED it fails with
    `NoEntropy`, as intended.
  - `scripts/acceptance.sh native|hermit`: the same black-box HTTP suite passes on both.
  - 200 concurrent requests against the hermit VM: 187 × 201, 13 × 503, VM stays up.
- **`punk-runtime-roc` (`roc/`), step 1: works.** Standalone `roc/` workspace containing `punk-runtime-roc-abi`
  (value layouts, allocator, memory/timeout limits, request crash boundaries, and Linux
  guard-page stack isolation), cackle enforcement, attack-surface report, and compiled-Roc ABI
  roundtrip tests in a separate CI job (`roc`).

## Environment
- Rust builds run in the distrobox: `distrobox enter build-machine`.
- rustup is installed **without** PATH changes; call it via `~/.cargo/bin/` (Fedora's cargo stays
  default). Toolchain 1.97.1 has the prebuilt `x86_64-unknown-hermit` std installed.
- QEMU runs on the host; `/dev/kvm` is available.

## Next steps
1. Protection, decided (2026-10-17): no agent identity and no merge gate; agents push to `main`
   under the owner's account, and changes to what ships are made visible by the attack-surface
   report and CI rather than blocked. The app repos (crossload, sonos) deny agents edits to
   `.github/` and `.claude/` in `.claude/settings.json`: it catches mistakes, not a determined
   agent (shell commands, and anything run in the build container, aren't covered).
2. Upstream: commented on hermit-os/kernel#2736 (silent entropy fallback) with the x86_64
   case: the documented QEMU CPU flags lack `rdseed`. No PRs unless maintainers ask.
3. Migrations. `sonos-tui`: done on its `punk-runtime` branch, runs against real speakers, its
   allowlist and permissions approved. `crossload`: moved on its `punk-runtime` branch, allowlist and
   permissions approved; its command line is on the `cli` platform too (wiring down from about
   2,150 lines to 680), approved and merged to its `main`.
4. Later: outbound connections + TLS, durable storage on hermit (virtio-fs/block),
   uhyve/Firecracker profiles; the host VMM in the attack-surface report;
   `gui`. Tokio on Hermit only if the blocking server turns out too limiting.
5. Longer horizon: **iOS and Android** as `gui`-family platforms. Capabilities map onto their
   permission models (iOS entitlements and Info.plist usage keys, Android manifest permissions),
   and the file picker and photo picker are real powerboxes there. Open: a Rust UI toolkit that
   targets both, or a thin native shell around a Rust core.
