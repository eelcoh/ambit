# punk-runtime-roc

`punk-runtime-roc` is punk-runtime's Roc platform layer, kept in its own standalone Cargo workspace under
`roc/` inside the punk-runtime repository.

- **Isolation from core**: punk-runtime stays Rust-first for its own apps. `roc/` is excluded from the
  root workspace, and no core punk-runtime crate ever depends on `roc/`.
- **Targets & platforms**: `server` (container, Hermit unikernel, microVM), `tui`, and `cli`.
  `roc/abi` (`punk-runtime-roc-abi`) provides Roc's C ABI value types (`RocStr`, `RocList`, `RocPair`,
  `RocTry`), allocation tracking, request crash/timeout/memory-limit boundaries, and guard-page request stack isolation
  (`host_entry_shims!`) on Linux and on Hermit x86-64. On Hermit it needs two kernel calls,
  `sys_alloc_guarded_stack` and `sys_set_stack_fault_hook`, that punk's vendored Hermit 0.13.2
  kernel adds (punk ADR 0011, Hermit amendment); without them a Hermit image does not link.
- **microVM runtime**: `roc/microvm` (`punk-runtime-roc-microvm`) runs a server image as a Firecracker
  microVM behind containerd (punk ADR 0020, amendment "one runtime in the app binary"). Its
  `runtime` module is the OCI runtime that `containerd-shim-runc-v2` calls as its `BinaryName`:
  a server's `main` calls `runtime::dispatch()` first, so the app binary is its own runtime, and
  the node's `punk-microvm` is the same code with no app. It joins the task's network namespace (or makes one, as runc does),
  connects a tap to the pod interface with `tc` mirred, puts the image's declared settings into
  MMDS v2 (cleared after the guest's "secrets loaded" line or a timeout), and turns the first
  SIGTERM into a graceful stop over the guest's serial input. Its `guest` module is the image's
  side: a `Draining` handler wrapper and the "secrets loaded" line. The image declares the
  versioned contract it needs in `/punk-microvm.json` (`contract` module); the runtime refuses
  an unknown version. Linux nodes need KVM, Firecracker and iproute2.
- **Versioning**: `punk-runtime-roc` releases follow semver from `roc-v0.1.0` across two public surfaces:
  its Rust crate API and its `.roc` platform API. Because Roc itself is pre-1.0, the ABI tracks
  the pinned compiler commit (`punk-lang/roc` `35166e0ce10c82cfefca6dc2e7552a1f5c94d70b`, shipped in
  `punk-lang v0.1.8`).
- **Plain Roc vs. punk guarantees**: plain Roc apps running on `punk-runtime-roc` receive host and
  runtime enforcement only (granted capabilities, request isolation boundaries, memory/timeout/stack
  limits, and runtime database/query guards as platform hosts move here). Compile-time checks such
  as literal-SQL enforcement, table/RLS rules, capability manifests, and query IR validation apply
  only when compiling through punk.

## Checks

```sh
./roc/scripts/check.sh       # fmt, clippy, unit tests, cackle (`cargo acl`), attack-surface.md
./roc/scripts/abi-test.sh    # compiles and runs the plain `.roc` ABI roundtrip tests
./roc/scripts/microvm-shutdown.sh native  # public shutdown API, deadlines and process status
./roc/scripts/microvm-shutdown.sh hermit  # the same regression in a real QEMU guest
```

## Guest shutdown callback

`guest::Draining::stop_on_shutdown_line_then(on_drain)` is the single serial-input shutdown
reader with an additive post-drain hook. It refuses new requests, waits up to eight seconds
for handlers, calls `on_drain` once, and exits 0. The callback also runs when the drain deadline
expires, matching native `serve_with_shutdown`. The existing `stop_on_shutdown_line()` is the
same operation with an empty callback, so callers need no source changes. The formerly
unbounded handler drain now has the same eight-second limit as native shutdown.

Use the callback for a bounded, best-effort telemetry flush owned by the image. An independent
exit thread starts only after the shutdown line, enforcing a two-second callback limit and a
ten-second total limit, including a callback that hangs in its destructor. Neither the reader
nor the exit thread joins callback work. After a deadline, unfinished handlers/flush work may
be lost. Allow at least the ten-second budget (plus scheduling margin) in the orchestrator's
grace period; the runtime can still terminate the VM earlier. A failure to start the exit
thread skips the callback and exits 0. Startup still reports a reader-spawn failure to the
caller. Native EOF alone does not call the callback or exit; Hermit's empty serial reads are
retried as before. This is a cooperative shutdown hook, not isolation from hostile callback
code or a promise to recover from process aborts.

This Hermit-side hook follows the graceful-shutdown approval for punk #538 and the explicit
architectural approval in [punk #331](https://github.com/eelcoh/punk/issues/331#issuecomment-8164638556).
Punk must re-pin to the merged punk-runtime change before wiring its production exporter.

### Attack-surface notes

There is no new dependency, syscall permission, environment setting, network grant, stdin
reader, signal handler, or change to punk-runtime core / `punk-runtime-server::Handler`. The existing process
exit permission is reused. The additional shutdown-only thread shares one atomic deadline;
it polls with short sleeps instead of relying on timed channel waits in Hermit. Nothing is
spawned by the new deadline machinery before a shutdown line arrives. The generated
`roc/attack-surface.md` dependency report and cackle grants stay unchanged.

The native/Hermit fixture calls the public API with an in-flight handler and caller-owned
pending telemetry counter. It proves handler completion precedes flush, exact shutdown-line
matching, bounded hanging callback/capture-drop, a bounded hanging handler (including both
phases hanging), the unchanged wrapper API, and exit 0 (QEMU's success encoding is 3). The
fixture tests the generic callback contract; the real punk OTLP/Collector shutdown test
belongs to the subsequent pin/integration change, without adding an exporter dependency here.
