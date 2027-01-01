# Using punk-runtime in a project

For a project (e.g. an existing terminal app) that wants punk-runtime's platform model and its checks.
Read DESIGN.md for the why; this is the how. The first real migration was `sonos-tui` (its
`punk-runtime` branch); the recipe and the gaps below come from it.

## Layout
```
apps/<name>/                 the app: all logic, no ambient authority     (agent-owned)
apps/<name>/allowed-deps.txt every crate the app may pull in               (human-owned)
run-<name>/                  wiring: which capabilities, with which scope  (human-owned)
spec/                        tests on the app, against the sim backends   (human-owned)
caps/<cap>/                  capabilities punk-runtime doesn't have yet           (human-owned)
cackle.toml, .github/        checks and review rules                       (human-owned)
```
The app is a library crate with an `init(...) -> impl App` (tui) or `-> impl Handler` (server)
whose parameters are its capabilities. The wiring is a small binary that calls `init` with real
implementations and hands the result to the platform's `run`/`serve`.

## Depend on punk-runtime
By git, one commit for all punk-runtime crates, over https (that's what the checks trust):
```toml
[workspace.dependencies]
punk-runtime-caps            = { git = "https://github.com/punk-lang/runtime", rev = "<commit>" }
punk-runtime-caps-net        = { git = "https://github.com/punk-lang/runtime", rev = "<commit>" }   # if it uses the network
punk-runtime-tui             = { git = "https://github.com/punk-lang/runtime", rev = "<commit>" }
punk-runtime-tui-native      = { git = "https://github.com/punk-lang/runtime", rev = "<commit>" }   # wiring only
punk-runtime-caps-net-native = { git = "https://github.com/punk-lang/runtime", rev = "<commit>" }   # wiring only
punk-runtime-tui-sim         = { git = "https://github.com/punk-lang/runtime", rev = "<commit>" }   # spec only
punk-runtime-caps-sim        = { git = "https://github.com/punk-lang/runtime", rev = "<commit>" }   # spec: SimHttp, SimDiscovery, SimWebSocket, SimDir

# Match punk-runtime's versions and features, or the tree gets two ratatuis.
ratatui-widgets = { version = "0.3.2", default-features = false }
```
Copy punk-runtime's `rust-toolchain.toml`: the checks rely on clippy behaving the same.

## Set up the checks
```sh
cargo install --locked --git https://github.com/punk-lang/runtime --rev <commit> cargo-punk-runtime
cargo install --locked cargo-acl --version 0.9.0      # needs bubblewrap (bwrap) on Linux
cargo punk-runtime init --owner @your-github-handle          # CODEOWNERS, CI workflow, cackle.toml
cargo punk-runtime check                                     # lists what each app pulls in
```
(To try it without touching `~/.cargo/bin`: `cargo install --root <dir> ...` and put
`<dir>/bin` first on `PATH`.)

Then, once, as the human: review what `check` reports and put it in each
`apps/<name>/allowed-deps.txt`; run `cargo acl` to review and accept what the platform and the
dependencies may do; run `cargo punk-runtime report`, read `attack-surface.md` and commit it. After
that, `cargo punk-runtime check` must pass before every merge; CI runs it
with the cargo-punk-runtime from the same punk-runtime commit as `Cargo.lock`.

`cargo punk-runtime check` runs in this order and stops at the first failure: fmt, clippy on the
workspace, clippy on each app with the app rules, tests, the app checks (allowlist, sources),
cackle, the attack-surface report. So whether the app holds any ambient authority (level 1) is settled before the
allowlist and cackle come up.

## What `cargo punk-runtime check` enforces
- fmt, clippy (`-D warnings`), tests, all with `--locked`.
- For every crate under `apps/`: no filesystem, network, processes, environment, threads,
  clock or stdout from std; no `unsafe`. The rules are built into cargo-punk-runtime, and the lint
  levels come from its command line, so the app's own source can't relax them.
- For every app: no build script, no proc-macro crate; every dependency in its
  `allowed-deps.txt` (and nothing stale there); every dependency from crates.io, punk-runtime's own
  repository or the workspace; every directory under `apps/` is a workspace member.
- cackle: per-crate API permissions on the compiled code, dependencies included.
- `attack-surface.md` is up to date: for each program (a workspace member with a binary,
  outside `apps/` and `tools/`), the crates that ship in it and that run at build time, their
  versions, sources, sizes, and what `cackle.toml` lets each do. A change to any of that fails
  the check until `cargo punk-runtime report` is run and the file committed, so it shows as a diff in
  the commit. A program built for another target says so in its manifest:
  `[package.metadata.punk-runtime] target = "x86_64-unknown-hermit"`.

## Migrating an existing app
In this order; each step leaves something that builds.

1. **Branch, then make it a workspace.** Move the sources into `apps/<name>/src/` (`git mv`, so
   history follows), turn `main.rs` into `lib.rs`, and start `run-<name>/` with the old
   argument parsing. Keep the old `Cargo.lock`: it pins the versions you were running.
2. **Inventory the ambient authority.** `grep -n` for `std::fs`, `fs::`, `std::net`, `UdpSocket`,
   `TcpListener`, `reqwest` and other clients, `std::env`, `std::process`, `thread::`,
   `Instant::now`, `SystemTime::now`, `rand::`, `println!`. Each hit becomes a capability, moves
   to the wiring, or goes away. For sonos-tui:

   | was                                             | became                                    |
   |-------------------------------------------------|-------------------------------------------|
   | reqwest to speakers, Spotify, SMAPI             | three `Http`s, one per purpose, each with its own scope and timeout |
   | UDP multicast search                            | `Discovery` with one target               |
   | JSON files (catalogue, token), atomic rename    | `Kv` keys; the store is atomic per `put`  |
   | reading tags under a mounted share              | `Dir` (not in punk-runtime yet, see below)       |
   | `SystemTime::now` for token expiry              | `Clock`                                   |
   | `rand::random` for PKCE                         | `Random`                                  |
   | effect worker thread, timer in the main loop    | `Cmd::Task`, `Cmd::After`                 |
   | `XDG_DATA_HOME`, `HOME`, arguments, env var     | wiring                                    |
   | OAuth: print a URL, loopback listener           | wiring; the rest stays in the app as functions taking capabilities |

3. **Let `init`'s parameters say it.** One parameter per kind of authority, named for its
   purpose (`speakers`, `spotify`), not its type. Splitting `Http` by purpose costs nothing and
   makes the scopes reviewable one at a time. Settings that aren't authority go in a `Config`.
   Clippy's `too_many_arguments` fires at eight; allow it on `init`: the long signature *is*
   the declaration.
4. **Effects become tasks.** If the app already has an Elm-style `update -> Vec<Effect>`, keep
   it and write an interpreter from `Effect` to `Cmd::task(...)`. What changes:
   - Native runs tasks on 4 workers, concurrently. If the old code ran effects one at a time
     on a single worker, and its state assumes that, put that state behind one
     `Arc<Mutex<_>>` the tasks lock. Erased to `Arc<Mutex<dyn Run>>`, it also keeps the app
     struct free of capability generics.
   - A worker that sent several messages for one effect (progress) becomes a chain: each task
     does one step and returns a message carrying the rest; `update` starts the next.
   - A periodic tick is a `Cmd::After` from `start`, set again each time it fires.
5. **State files become `Kv` keys.** Keep the stored format (JSON bytes under one key) so the
   wiring can import the old files once, unchanged, when the key is missing. Load lazily inside
   a task, and leave it unloaded after a failed parse so nothing overwrites data the app can't
   read. If the store holds a secret, the wiring sets the file to `0600`.
6. **The view draws into a buffer.** `frame.render_widget(w, area)` becomes
   `w.render(area, buf)` (`punk_runtime_tui::widgets::Widget`); `frame.area()` is `view`'s `area`;
   `layout`, `style` and `text` come from `punk_runtime_tui`, widgets from `ratatui_widgets::{block,
   list, paragraph, gauge, ...}`. Unit tests that used `TestBackend` render into
   `Buffer::empty(Rect::new(0, 0, w, h))`.
7. **Demo and fake modes.** Keep the app's fake backend, and have the wiring give it
   capabilities with empty scopes (`Scope::default()`, `Targets::default()`, a memory `Kv`):
   "demo never touches the network" becomes something the wiring shows, not a promise.
8. **Tests.** App unit tests that need real files take the native capability as a dev-dependency
   plus `tempfile`. Acceptance goes in `spec/`: one `SimHttp::handle` can play a whole device
   (match on the URI and the `SOAPACTION` header), with the same scopes as the wiring. Worth
   having from the start: "demo sends nothing", "an address outside the scope is refused and
   nothing is sent", and timer cadence with `advance`.
9. **Allowlist and cackle.** Run `cargo punk-runtime check`, group what it reports by reason in
   `allowed-deps.txt`, and review it. For `cackle.toml`, start from punk-runtime's own (the platform
   crates' permissions are already reviewed there), then run `cargo acl` for the rest. Cackle
   reports a build script's API use under the plain crate name; the path in the report
   (`.../build.rs`) says it belongs in `build.allow_apis`, not `allow_apis`.

   Two things to expect when copying punk-runtime's `cackle.toml` (found moving sonos-tui to 81cad7b):
   - **One run-time grant is missing.** No binary in punk-runtime wires `NativeAuthorize`, so punk-runtime's
     file grants `process` (its browser helper) to `punk-runtime-caps-net-native` only in tests; a
     project whose wiring uses it adds that. The others are in punk-runtime's file now that its
     examples use them: `fs` for `punk-runtime-caps-dir-native`, `cap-std` and `cap-primitives`
     (`keep`), `net` and `env` for `ureq` (`up`; `env` is its proxy-from-environment code,
     which `NativeHttp` switches off).
   - **Entries for crates you don't build fail the check.** With `--fail-on-warnings`, cackle
     rejects config for packages outside the tree (`cargo-punk-runtime`, `run-todo`,
     `punk-runtime-server-std`, ...) and grants nothing uses. Delete exactly what it names.
   Don't silence a name clash with `[api.*] no_auto_detect`: it switches detection off for that
   crate everywhere. Punk Runtime's `[api.fs]` / `[api.process]` already include `rustix::fs` and
   `rustix::process`.

## When punk-runtime lacks a capability
Write it in the project as a human-owned crate under `caps/`, in punk-runtime's shape, so it can move
upstream unchanged: a trait crate the app depends on (no implementation, so the app's tree has
no `std::fs`), and a separate `-native` crate the wiring depends on. sonos-tui's `punk-runtime-dir`
(`Dir`, `RelPath`) and `punk-runtime-dir-native` are the example. The trait crate goes in the app's
`allowed-deps.txt`; the native one gets its cackle entry (`fs`).

## Command-line apps
`punk-runtime-cli` (contract), `punk-runtime-cli-native`, `punk-runtime-cli-sim`; `apps/keep` and `run-keep` are the
example. DESIGN.md "CLI platform API" has the reasoning.
- The app implements `App::run(self, args, io)`: it parses `args` itself and writes through
  `io.out` (the result) and `io.err` (messages). `println!` stays forbidden.
- Paths and addresses come in as `Named<T>`: the wiring makes one per kind with
  `args.named(opener)`, and it opens only what the user typed. Openers for folders and files are
  in `punk_runtime_caps_dir_native::open`; for anything else (a device, a scoped connection) the wiring
  writes its own, a function from the typed text to the capability.
- clap: use the builder API, not the derive (its generated code conflicts with the app rules),
  with `default-features = false, features = ["std", "help", "usage", "error-context",
  "suggestions"]`, so it asks nothing of the terminal or the environment. Grant `clap_lex` and
  `anstyle` `allow_unsafe` in cackle.toml (small text conversions). Render errors with
  `e.render()`; `e.use_stderr()` says whether it's an error (exit 2) or help (exit 0).
- Tables: lay them out yourself, or use a crate that takes the width as a number, like
  comfy-table with `default-features = false` and `set_width`. Anything that asks the terminal
  for its size (comfy-table's default `tty` feature, crossterm) won't pass. Take the width from
  `io.terminal`, and write tabs when it's `None`.
- What the wiring needs before the app exists (`--config`, `--state-dir`, a device another
  opener must know about): read it with `args.option("config")`. The app still declares the
  option, so help shows it.
- Saved defaults: the wiring loads the settings with the app's own parsing code (a pure
  function from the file's bytes), then adds each saved value to the `Named` of its own kind
  with `.also(..)`: the saved output folder to the output opener only.
- Setup that can fail (no `HOME`, an unreadable settings file) mustn't stop `--help`. Hand the
  failure to the app as a value, and let it report the failure after parsing, for the commands
  that need it, as crossload does.
- Openers that must know about each other (crossload: output may not be inside a Kobo) share
  what the wiring read up front: the opener for one captures the other's named and saved
  values.
- A folder made on the first write (`open::creating`) reads as empty until then, not as
  unplugged.
- The wiring returns `ExitCode::from(done.0)` from `main`; its cackle entry needs `process` for
  that.

## Locking the program (Linux)
`punk-runtime-lockdown` turns the capabilities the wiring built into limits the operating system
enforces (Landlock for files and TCP ports, seccomp for system calls). `run-keep`, `run-up`,
`run-todo` and `run-native` are the examples.
- In `main`, after building the capabilities and before running the app (and before any
  thread starts): `Lockdown::new().allow(&cap).allow(&other).apply_or_warn("name")?`. A `Named` capability
  passes `named.open_all()`, so what the user typed is what the lock allows.
- Native capabilities say what they reach (`Grants`): a `NativeDir` its folder, read-write; a
  file from `open::file` that file, read-only; `NativeHttp` and `NativeWebSocket` name lookups
  and each origin's port; `NativeDiscovery` UDP; `NativeKv` its database file. What has no
  capability object is granted by name: `Grant::Terminal` for a terminal app,
  `Grant::Listen(port)` for a server. Files opened before the lock (a log) stay writable.
- Anything not granted is refused: other files (reading included), other ports, listening,
  internet sockets with no network grant, starting programs, debugging other processes,
  mounting, loading kernel code.
- A lock covers only what exists when it's applied. A folder the app will create goes through
  `.make(path)`, which creates it first (keep's `--into`). A mount that appears later (a Kobo
  plugged in after start) isn't covered: grant the folder it appears in, or lock after it's
  there.
- A locked program can't start programs. `NativeAuthorize` opens the browser through a helper it
  starts when it's made, which stays outside the lock and opens only addresses at the scope's
  exact origins (checked again by the helper). So make it before the lock.
- A lock can't be widened. When the program needs more later (saved settings naming other
  folders), it starts again (`punk-runtime-lockdown` with `features = ["restart"]`):
  `punk_runtime_lockdown::restartable()` as the first line of `main`, then
  `punk_runtime_lockdown::restart()` (after the terminal is restored) when it's time. The program runs
  under a small supervisor outside the lock that only waits and starts it again, with the same
  arguments; the wiring then opens and locks afresh from them and what was saved. Same arguments
  on purpose: a program that could choose its next arguments could grant itself anything. So a
  setting the user also gave on the command line keeps the command line's value after a restart.
  `can_restart()` is false off Linux and without `restartable()`: restart in-process there, as
  nothing is locked.
- `apply` says how far it got (`Locked::warning()` for a line to print): fully, partly on an
  older kernel, or not at all off Linux. It fails, and the wiring should stop, only when a
  grant can't be applied.
- The wiring depends on `punk-runtime-lockdown`; no app does. cackle.toml needs the entries under
  "Lockdown" in punk-runtime's (`landlock`, `seccompiler`, `enumflags2`, `punk-runtime-lockdown`, and
  `no_auto_detect = ["landlock"]` for the `fs` and `net` APIs).

## Upgrading past the crate split
Native capabilities that pull in a large dependency have their own crate, so a program carries
only what its wiring uses. Moving to this punk-runtime, the wiring changes its imports:
- `NativeKv`: from `punk-runtime-caps-kv-native` (the backends no longer re-export it).
- `NativeWebSocket`, `WsOptions`: from `punk-runtime-caps-ws-native`.
- `open::{folder, mount, creating, file}`, `NativeDir`, `OneFile`: from
  `punk-runtime-caps-dir-native` (and `punk-runtime-caps-dir`), no longer from `punk-runtime-cli-native`.
- cackle.toml: `[pkg.punk-runtime-caps-native]`'s grants move to `[pkg.punk-runtime-caps-kv-native]`; add
  `[pkg.punk-runtime-caps-ws-native]` with `net`; drop `punk-runtime-cli-native`'s test grants.

## Gaps found by the sonos-tui migration
Resolved in punk-runtime, as follows:
- **Initial size**: the first event is always `Event::Resize` with the current size, right after
  `start` and before any task result, on native and sim. Drop size workarounds (a `Cell`
  written from `view`).
- **`Dir`**: `punk-runtime-caps-dir` (`Dir` reads: `metadata`, `open`, `list`; `RelPath` can't climb
  out. `DirWrite` adds: `create_dir`, `create_new`, which never replaces anything, and
  `available_space`. `DirModify` changes: `replace`, `remove_file`). Ask for the lowest level
  the app needs. `punk-runtime-caps-dir-native` (cap-std: paths are resolved inside the tree, symlinks
  leading out are `Denied`, no check-then-open gap; new files are verified and renamed into
  place atomically), `punk_runtime_caps_sim::SimDir` for tests (`space` to make a volume fill up,
  `read` to see what the app wrote).
- **OAuth**: `Authorize` in `punk-runtime-caps-net`: opens a scoped URL in the browser and returns the
  loopback redirect's query (`NativeAuthorize::new(scope, port)`, `.without_browser()` for
  remote sessions; `SimAuthorize` echoes `state`). The app builds the URL and checks `state`;
  no listener in the wiring.
- **Serial effects**: `Cmd::Serial(task)` / `Cmd::serial(..)`: run one at a time, in the order
  asked, still off the UI thread. Replaces a `Mutex` around the backend.
- **A memory `Kv` outside sim**: `punk_runtime_caps_std::MemKv` (re-exported by the native backends).
- Still open: **endpoints known only at run time** (SMAPI): list the ones you use; the rest
  fail as `Denied`. **Weight**: the allowlist makes it visible, not small.

## Gaps found by the crossload migration
Found moving `crossload` (its `punk-runtime` branch) to 300f401: a terminal app with book folders, a
Kobo and a reader's card that come and go, a reader over Wi-Fi, OPDS catalogues, SQLite and
libgourou (C++). Open in punk-runtime; what crossload does about each for now:
- **Removable media.** `NativeDir::open` opens the tree once, at start: a Kobo or card plugged
  in later is never seen, and one unplugged leaves a stale handle. crossload's wiring has a
  `Mount` (`run-crossload/src/mount.rs`) that opens the path again on every call, so the tree is
  whatever is mounted there now, with cap-std's rules. A `NativeDir::mount(path)` would do.
  **Resolved:** `NativeDir::mount(path)` opens the path again on every call; while nothing is
  there, calls fail with the new `DirErrorKind::Unavailable` and nothing is created.
  `NativeDir::creating(path)` is the same, but makes the folder on the first write (the app's
  own folders only, never a device). `SimDir::plugged(false)` unplugs the sim.
- **Choosing folders at run time.** The settings panel can name new folders and devices, which
  the app cannot open (the powerbox question, for a terminal). crossload saves the settings,
  sets an `Arc<AtomicBool>` it got in `Config`, and quits; the wiring loops, reads the settings
  again and starts the app with new capabilities. Needs: `run` returning something from the
  app (e.g. `App::finish(self) -> T`), or a terminal powerbox. Related: the panel used to mark
  typed paths "folder found" / "Kobo found"; now it can only say what the wiring opened at
  launch. **Resolved (the restart part):** native `run` returns the app when it quits, so the
  wiring can ask it for the new settings (an ordinary method on the app) and start it again
  with new capabilities, in the same process (see the next point). `Sim::into_app` likewise.
  A terminal powerbox is still open.
- **`run` can't be called twice in one process.** The native backend's input thread stays blocked
  in `event::read()` after `run` returns, and swallows the next key of a second `run`. crossload
  restarted by re-executing itself instead (`exec`, with the arguments that don't override the
  saved settings). Stopping the input thread on return (poll with a timeout and a stop flag)
  would allow a loop in the wiring. **Resolved:** the reader polls every 50 ms and is stopped
  and joined before `run` returns, also on an error; the panic hook is installed once. Checked
  in a pseudo-terminal with `platforms/tui/native/examples/twice.rs`: two runs, every key
  arrives. crossload now loops in its wiring: its app type has a `restart()` method that returns
  the settings it saved, and the wiring opens new capabilities from them and runs it again.
  That made `init` return a named app type, with its message type wrapped so its internals stay
  private.
- **Progress from a running task.** `Cmd::task` returns one message. The old worker reported
  phases (reading, preparing, uploading, verifying) of a copy that can take minutes over Wi-Fi.
  Chaining one task per phase would work but splits one transfer function in four; crossload
  names each book as it starts instead. A task with a progress sender (`Cmd::stream`) would
  fit.
  **Resolved:** `Cmd::task_with_progress` and `Cmd::serial_with_progress` give the work a
  `Progress` to `send` messages through while it runs; they reach `update` in order, before
  the result (the sim delivers them after the inline work, same order).
- **`SimDir` has no modification times.** Caches keyed on (size, mtime), as crossload's identity
  cache is, can't be tested on the sim: those tests use `NativeDir` on a temp directory. A
  `modified` driven by `SimClock`, and a `touch`, would do. `SimDir` also has no symlinks, so
  "a link that leads off the card is refused" is a native test too.
- **Local network and names.** `Origin::lan` covers IP addresses only, so a reader known as
  `crosspoint.local` gets an exact-origin scope from the wiring. A name typed into the settings
  at run time is outside the session's scope until it restarts (the app says so). Loopback is
  outside `lan` too, so a CLI end-to-end test can't stand a local mock server in for the reader;
  that test moved to the sims.
- **Endpoints known only at run time**, again (as SMAPI for sonos): OPDS catalogues redirect to
  CDNs and the user types catalogue addresses. The CLI wiring grants the given URL's origin and
  the subdomains of its domain; a redirect elsewhere fails as `Denied` (the app follows
  redirects itself, so each hop is checked).
- **No append.** `DirModify::replace` rewrites a file whole; crossload's JSONL record of copies
  (bounded at 5000 lines) is rewritten on every copy. Fine at that size, not for a log.
- **One body in memory.** `Http` returns the whole body; reading a 128 MiB book back from the
  reader to verify it holds it in memory (as before, but now not avoidable).
- **The CLI has no platform yet.** crossload's command line moved into the wiring (human-owned)
  and calls the app's functions with native capabilities built there: about 1700 lines of
  argument handling and printing on the human review surface until there is a cli platform.
  **Resolved:** `punk-runtime-cli` (see "Command-line apps").
- **Dependencies with their own authority.** `lopdf` (PDF reading) always depends on its
  encryption stack, including `rand`/`getrandom` (OS randomness), though crossload never
  encrypts a PDF. The allowlist and cackle show it; nothing in punk-runtime can say "linked but
  unused".

- **A grant to a library is a grant to every app that can call it.** cackle attributes an API
  use to the crate whose code makes it, not to whoever called it. In `crossload`, `image` had
  `fs` (cackle counts path handling as file access), so the app could have called
  `image::open(any path)`. **Resolved:** `cargo punk-runtime check` now fails when a library in an
  app's run-time tree has a run-time grant (anything but `terminate`; build scripts, proc
  macros and build-only dependencies don't count), or when the app has a `[pkg.*]` entry of its
  own. And punk-runtime's `[api.fs]` excludes `std::path`: a path is a name. The path functions that
  do reach the disk (`exists`, `metadata`, `read_dir`, `canonicalize`, ...) are a separate API,
  `path_fs`. Copy `[api.fs]` and `[api.path_fs]` from punk-runtime's `cackle.toml` (or the template
  `cargo punk-runtime init` writes). Expect cackle to ask for `path_fs` where build tools and wiring
  check paths, to report `fs` grants as unused where a crate only handled paths, and for
  `punk-runtime-tui-native` to need `fs` (its `init_tracing` creates the log file).

Notes for adopters with C/C++ dependencies:
- Put each in a capability crate under `caps/` with a trait crate (and a sim) the app depends
  on; the `unsafe`, the build script and the native libraries stay in the `-native` crate. For
  crossload that was the Kobo database (rusqlite with bundled SQLite, plus the decryption that
  needs it) and ADEPT fulfilment (libgourou, curl, OpenSSL). Keep the interfaces narrow: the
  Kobo one is "books, shelves, annotations, encrypted members, decrypt"; ADEPT is "status,
  import activation, ACSM in / book out".
- `cargo acl -n` stops at the first problem, so a tree with OpenSSL, curl, SQLite and libgourou
  takes many runs; crossload scripted the loop and then reviewed the drafted grants. The
  build-script grants (`build.allow_apis`, `build.allow_build_instructions`) are most of them.
- Vendored OpenSSL (`openssl-src`) needs Perl modules a minimal build container may lack;
  `OPENSSL_DIR` pointing at a prebuilt static OpenSSL (with `OPENSSL_NO_VENDOR=1`) works for
  local checks.

## Protecting the human-owned files
CODEOWNERS only counts with branch protection on `main` ("Require review from Code Owners"),
and only if the agent pushes under its own GitHub identity: an agent using your credentials is
you, and you can't review yourself.
