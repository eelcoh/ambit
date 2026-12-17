# ambit-roc

`ambit-roc` is ambit's Roc platform layer, kept in its own standalone Cargo workspace under
`roc/` inside the ambit repository.

- **Isolation from core**: ambit stays Rust-first for its own apps. `roc/` is excluded from the
  root workspace, and no core ambit crate ever depends on `roc/`.
- **Targets & platforms**: `server` (container, Hermit unikernel, microVM), `tui`, and `cli`.
  `roc/abi` (`ambit-roc-abi`) provides Roc's C ABI value types (`RocStr`, `RocList`, `RocPair`,
  `RocTry`), allocation tracking, request crash/timeout/memory-limit boundaries, and guard-page request stack isolation
  (`host_entry_shims!`) on Linux and on Hermit x86-64. On Hermit it needs two kernel calls,
  `sys_alloc_guarded_stack` and `sys_set_stack_fault_hook`, that punk's vendored Hermit 0.13.2
  kernel adds (punk ADR 0011, Hermit amendment); without them a Hermit image does not link.
- **microVM runtime**: `roc/microvm` (`ambit-roc-microvm`) runs a server image as a Firecracker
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
- **Versioning**: `ambit-roc` releases follow semver from `roc-v0.1.0` across two public surfaces:
  its Rust crate API and its `.roc` platform API. Because Roc itself is pre-1.0, the ABI tracks
  the pinned compiler commit (`eelcoh/roc` `35166e0ce10c82cfefca6dc2e7552a1f5c94d70b`, shipped in
  `punk-lang v0.1.8`).
- **Plain Roc vs. punk guarantees**: plain Roc apps running on `ambit-roc` receive host and
  runtime enforcement only (granted capabilities, request isolation boundaries, memory/timeout/stack
  limits, and runtime database/query guards as platform hosts move here). Compile-time checks such
  as literal-SQL enforcement, table/RLS rules, capability manifests, and query IR validation apply
  only when compiling through punk.

## Checks

```sh
./roc/scripts/check.sh       # fmt, clippy, unit tests, cackle (`cargo acl`), attack-surface.md
./roc/scripts/abi-test.sh    # compiles and runs the plain `.roc` ABI roundtrip tests
```
