//! Ending one request alone.
//!
//! Compiled Roc code can't be unwound: when it traps (integer overflow, `crash`) it calls
//! `roc_crashed`, and that must not return. [`guarded`] runs one call into the app inside a
//! *boundary*: a tiny assembly function saves the registers that the call must preserve, and
//! [`escape`] restores them, so the call into the app returns early. What is jumped over is
//! only Roc's own frames and a few host frames that hold nothing to drop.
//!
//! Every Roc allocation made inside the boundary is on a ring that starts at the boundary's
//! own node. After an escape, everything still on it is freed: nothing a request allocated
//! can be reached afterwards, since Roc values are never kept between requests.
//!
//! Hosted functions (Rust called by the app) must not be jumped over: they may hold locks or
//! values to drop. Each one holds a [`hosted`] guard while it runs; inside one, the memory
//! limit doesn't escape, it marks the request, and the next allocation from Roc code escapes.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

use crate::stack;
use crate::{Node, free_node, with_thread_limit};

pub use crate::stack::{REQUEST_STACK_SIZE, install_request_stacks, register_shim_range};

/// The registers a call must preserve, the stack pointer and the return address. Not the
/// floating-point control registers (MXCSR and the x87 control word on x86-64, FPCR on
/// AArch64): Roc code doesn't change them, so an escape finds them as the call left them.
#[repr(C, align(16))]
pub(crate) struct Registers([u64; 24]);

#[cfg(all(
    target_arch = "x86_64",
    not(target_os = "windows"),
    not(target_vendor = "apple")
))]
std::arch::global_asm!(
    ".text",
    ".globl punk_runtime_roc_try_call",
    ".type punk_runtime_roc_try_call,@function",
    "punk_runtime_roc_try_call:",
    // rdi = registers, rsi = f, rdx = ctx, rcx = stack top or null
    "mov [rdi + 0x00], rbx",
    "mov [rdi + 0x08], rbp",
    "mov [rdi + 0x10], r12",
    "mov [rdi + 0x18], r13",
    "mov [rdi + 0x20], r14",
    "mov [rdi + 0x28], r15",
    "lea rax, [rsp + 8]",
    "mov [rdi + 0x30], rax",
    "mov rax, [rsp]",
    "mov [rdi + 0x38], rax",
    "test rcx, rcx",
    "jz 2f",
    // Keep the original stack in registers. The callback preserves r12.
    "mov r12, rdi",
    "mov rsp, rcx",
    "mov rdi, rdx",
    "call rsi",
    "mov rsp, [r12 + 0x30]",
    "sub rsp, 8",
    "mov r12, [r12 + 0x10]",
    "xor eax, eax",
    "ret",
    "2:",
    "sub rsp, 8",
    "mov rdi, rdx",
    "call rsi",
    "add rsp, 8",
    "xor eax, eax",
    "ret",
    ".size punk_runtime_roc_try_call, . - punk_runtime_roc_try_call",
    ".globl punk_runtime_roc_escape",
    ".type punk_runtime_roc_escape,@function",
    "punk_runtime_roc_escape:",
    "mov rbx, [rdi + 0x00]",
    "mov rbp, [rdi + 0x08]",
    "mov r12, [rdi + 0x10]",
    "mov r13, [rdi + 0x18]",
    "mov r14, [rdi + 0x20]",
    "mov r15, [rdi + 0x28]",
    "mov rsp, [rdi + 0x30]",
    "mov eax, 1",
    "jmp qword ptr [rdi + 0x38]",
    ".size punk_runtime_roc_escape, . - punk_runtime_roc_escape",
);

#[cfg(all(target_arch = "x86_64", target_vendor = "apple"))]
std::arch::global_asm!(
    ".text",
    ".globl _punk_runtime_roc_try_call",
    "_punk_runtime_roc_try_call:",
    "mov [rdi + 0x00], rbx",
    "mov [rdi + 0x08], rbp",
    "mov [rdi + 0x10], r12",
    "mov [rdi + 0x18], r13",
    "mov [rdi + 0x20], r14",
    "mov [rdi + 0x28], r15",
    "lea rax, [rsp + 8]",
    "mov [rdi + 0x30], rax",
    "mov rax, [rsp]",
    "mov [rdi + 0x38], rax",
    "sub rsp, 8",
    "mov rdi, rdx",
    "call rsi",
    "add rsp, 8",
    "xor eax, eax",
    "ret",
    ".globl _punk_runtime_roc_escape",
    "_punk_runtime_roc_escape:",
    "mov rbx, [rdi + 0x00]",
    "mov rbp, [rdi + 0x08]",
    "mov r12, [rdi + 0x10]",
    "mov r13, [rdi + 0x18]",
    "mov r14, [rdi + 0x20]",
    "mov r15, [rdi + 0x28]",
    "mov rsp, [rdi + 0x30]",
    "mov eax, 1",
    "jmp qword ptr [rdi + 0x38]",
);

/// AArch64 (Linux, Hermit, macOS): x19-x28, fp, lr, sp and d8-d15.
#[allow(unused_macros)]
macro_rules! aarch64_boundary {
    ($try_call:literal, $escape:literal) => {
        std::arch::global_asm!(
            ".text",
            concat!(".globl ", $try_call),
            ".p2align 2",
            concat!($try_call, ":"),
            // x0 = registers, x1 = f, x2 = ctx, x3 = stack top or null
            "stp x19, x20, [x0, #0]",
            "stp x21, x22, [x0, #16]",
            "stp x23, x24, [x0, #32]",
            "stp x25, x26, [x0, #48]",
            "stp x27, x28, [x0, #64]",
            "stp x29, x30, [x0, #80]",
            "mov x9, sp",
            "str x9, [x0, #96]",
            "stp d8, d9, [x0, #104]",
            "stp d10, d11, [x0, #120]",
            "stp d12, d13, [x0, #136]",
            "stp d14, d15, [x0, #152]",
            "cbz x3, 2f",
            // The callback preserves x19, which points to the saved original stack.
            "mov x19, x0",
            "mov sp, x3",
            "mov x0, x2",
            "blr x1",
            "ldr x9, [x19, #96]",
            "mov sp, x9",
            "ldr x30, [x19, #88]",
            "ldr x19, [x19]",
            "mov w0, #0",
            "ret",
            "2:",
            "stp x29, x30, [sp, #-16]!",
            "mov x29, sp",
            "mov x0, x2",
            "blr x1",
            "ldp x29, x30, [sp], #16",
            "mov w0, #0",
            "ret",
            concat!(".globl ", $escape),
            ".p2align 2",
            concat!($escape, ":"),
            "ldp x19, x20, [x0, #0]",
            "ldp x21, x22, [x0, #16]",
            "ldp x23, x24, [x0, #32]",
            "ldp x25, x26, [x0, #48]",
            "ldp x27, x28, [x0, #64]",
            "ldp x29, x30, [x0, #80]",
            "ldr x9, [x0, #96]",
            "mov sp, x9",
            "ldp d8, d9, [x0, #104]",
            "ldp d10, d11, [x0, #120]",
            "ldp d12, d13, [x0, #136]",
            "ldp d14, d15, [x0, #152]",
            "mov w0, #1",
            "ret",
        );
    };
}

#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
aarch64_boundary!("punk_runtime_roc_try_call", "punk_runtime_roc_escape");
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
aarch64_boundary!("_punk_runtime_roc_try_call", "_punk_runtime_roc_escape");

/// Whether this target has a boundary. Elsewhere a trap stops the process, as before.
pub const SUPPORTED: bool =
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) && !cfg!(target_os = "windows");

#[cfg(any(
    all(target_arch = "x86_64", not(target_os = "windows")),
    all(target_arch = "aarch64", not(target_os = "windows"))
))]
unsafe extern "C" {
    /// Calls `f(ctx)` and returns 0, or returns 1 when [`punk_runtime_roc_escape`] was called with the
    /// same registers while `f` ran. A non-null `stack_top` supplies a writable stack
    /// with a 16-byte-aligned top (supported on Linux x86-64 and AArch64). It must
    /// remain mapped until the call returns or escapes.
    #[link_name = "punk_runtime_roc_try_call"]
    fn punk_runtime_roc_try_call_asm(
        registers: *mut Registers,
        f: extern "C" fn(*mut c_void),
        ctx: *mut c_void,
        stack_top: *mut u8,
    ) -> i32;
    pub(crate) fn punk_runtime_roc_escape(registers: *const Registers) -> !;
}

#[cfg(any(
    all(target_arch = "x86_64", not(target_os = "windows")),
    all(target_arch = "aarch64", not(target_os = "windows"))
))]
unsafe fn punk_runtime_roc_try_call(
    registers: *mut Registers,
    f: extern "C" fn(*mut c_void),
    ctx: *mut c_void,
    stack_top: *mut u8,
) -> i32 {
    assert!(stack_top.is_null() || cfg!(target_os = "linux") || cfg!(target_os = "hermit"));
    // SAFETY: the caller supplies the live context and optional aligned stack.
    unsafe { punk_runtime_roc_try_call_asm(registers, f, ctx, stack_top) }
}

#[cfg(not(any(
    all(target_arch = "x86_64", not(target_os = "windows")),
    all(target_arch = "aarch64", not(target_os = "windows"))
)))]
unsafe fn punk_runtime_roc_try_call(
    _: *mut Registers,
    f: extern "C" fn(*mut c_void),
    ctx: *mut c_void,
    _: *mut u8,
) -> i32 {
    f(ctx);
    0
}
#[cfg(not(any(
    all(target_arch = "x86_64", not(target_os = "windows")),
    all(target_arch = "aarch64", not(target_os = "windows"))
)))]
pub(crate) unsafe fn punk_runtime_roc_escape(_: *const Registers) -> ! {
    std::process::abort()
}

/// Why a request ended early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trap {
    /// The app crashed: an integer overflow, `crash`, or another trap in Roc code.
    Crashed(String),
    /// The request held more Roc memory than its limit (bytes).
    MemoryLimit(usize),
    /// The request exceeded its incoming request timeout.
    Timeout(Duration),
    /// The request exhausted its owned native stack on Linux.
    StackOverflow,
    /// The worker thread could not claim a request stack slot or install `sigaltstack`.
    StackSetup(&'static str),
}

impl std::fmt::Display for Trap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Trap::Crashed(message) => write!(f, "the app crashed: {message}"),
            Trap::MemoryLimit(limit) => {
                write!(f, "the request exceeded its memory limit ({limit} bytes)")
            }
            Trap::Timeout(limit) => {
                write!(f, "the request timed out ({} ms)", limit.as_millis())
            }
            Trap::StackOverflow => write!(f, "the request overflowed its stack"),
            Trap::StackSetup(reason) => {
                write!(f, "the request stack could not be set up: {reason}")
            }
        }
    }
}

/// How many Roc allocations run between cooperative deadline checks.
const ALLOC_CHECK_INTERVAL: u32 = 1024;

thread_local! {
    /// The boundary of the request running on this thread, if any.
    static BOUNDARY: Cell<*const Registers> = const { Cell::new(ptr::null()) };
    /// Why the running request escaped, or will end early.
    static TRAP: Cell<Option<Trap>> = const { Cell::new(None) };
    /// How many hosted functions are running on this thread (inside the app's call).
    static HOSTED: Cell<usize> = const { Cell::new(0) };
    /// The ring that allocations on this thread join: the node of the innermost boundary.
    pub(crate) static RING: Cell<*mut Node> = const { Cell::new(ptr::null_mut()) };
    /// Optional per-request timeout limit and monotonic deadline on this thread.
    static DEADLINE: Cell<Option<(Duration, Instant)>> = const { Cell::new(None) };
    /// Countdown until the next cooperative deadline check inside `allocate`/`reallocate`.
    static ALLOC_CHECK_COUNTER: Cell<u32> = const { Cell::new(ALLOC_CHECK_INTERVAL) };
}

/// Held by a hosted function while it runs: no escape from inside it.
pub struct Hosted(());

/// Marks the start of a hosted function. Every hosted function of a host that uses
/// [`guarded`] holds one for its whole body.
pub fn hosted() -> Hosted {
    HOSTED.with(|h| h.set(h.get() + 1));
    Hosted(())
}

impl Drop for Hosted {
    fn drop(&mut self) {
        HOSTED.with(|h| h.set(h.get() - 1));
    }
}

/// Whether an escape from here is allowed: inside a boundary, not inside a hosted function.
fn can_escape() -> bool {
    SUPPORTED && !BOUNDARY.with(Cell::get).is_null() && HOSTED.with(Cell::get) == 0
}

/// The monotonic deadline of the running request, if any.
pub fn deadline() -> Option<Instant> {
    DEADLINE.with(Cell::get).map(|(_, at)| at)
}

/// Time remaining until the running request's deadline, if any (zero once elapsed).
pub fn remaining() -> Option<Duration> {
    deadline().map(|at| at.saturating_duration_since(Instant::now()))
}

/// Whether the running request has a deadline and it has already elapsed.
pub fn deadline_elapsed() -> bool {
    deadline().is_some_and(|at| Instant::now() >= at)
}

/// Runs `f` with a thread-local request deadline active (without installing an escape boundary).
/// Restores any previous deadline when `f` returns or unwinds.
pub fn with_deadline<R>(limit: Duration, at: Instant, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<(Duration, Instant)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            DEADLINE.with(|d| d.set(self.0));
        }
    }
    let _reset = Reset(DEADLINE.with(|d| d.replace(Some((limit, at)))));
    f()
}

/// Marks the running request as timed out without escaping immediately (safe inside a hosted
/// function). The request escapes at the next Roc allocation or ends with `Trap::Timeout` when
/// the boundary returns. Does nothing if there is no active boundary or deadline.
pub fn mark_timeout() {
    if BOUNDARY.with(Cell::get).is_null() || !SUPPORTED {
        return;
    }
    let Some((limit, _)) = DEADLINE.with(Cell::get) else {
        return;
    };
    TRAP.with(|t| {
        let previous = t.take();
        t.set(Some(previous.unwrap_or(Trap::Timeout(limit))));
    });
}

/// Ends the running request when that is possible; returns otherwise (then the caller stops
/// the process, as before).
pub fn crashed(message: &[u8]) {
    if can_escape() {
        let message = String::from_utf8_lossy(message).into_owned();
        TRAP.with(|t| t.set(Some(Trap::Crashed(message))));
        escape();
    }
}

/// Called when an allocation would go over the request's memory limit. Escapes when the
/// allocation comes from Roc code; inside a hosted function it marks the request and returns
/// `false` (the allocation goes ahead). Returns `true` when there is no boundary at all.
pub(crate) fn over_limit(limit: usize) -> bool {
    if BOUNDARY.with(Cell::get).is_null() || !SUPPORTED {
        return true;
    }
    TRAP.with(|t| {
        let previous = t.take();
        t.set(Some(previous.unwrap_or(Trap::MemoryLimit(limit))));
    });
    if HOSTED.with(Cell::get) == 0 {
        escape();
    }
    false
}

/// Escapes when the running request already tripped a limit inside a hosted function and this
/// allocation comes from Roc code.
pub(crate) fn escape_if_marked() {
    if can_escape() {
        let marked = TRAP.with(|t| {
            let trap = t.take();
            let marked = trap.is_some();
            t.set(trap);
            marked
        });
        if marked {
            escape();
        }
    }
}

/// Periodically checks the request deadline during Roc heap allocations and escapes when it has
/// elapsed. Does nothing inside hosted functions or when no deadline is active.
pub(crate) fn check_deadline_on_alloc() {
    if !can_escape() {
        return;
    }
    let Some((limit, at)) = DEADLINE.with(Cell::get) else {
        return;
    };
    let check_now = ALLOC_CHECK_COUNTER.with(|c| {
        let next = c.get().saturating_sub(1);
        if next == 0 {
            c.set(ALLOC_CHECK_INTERVAL);
            true
        } else {
            c.set(next);
            false
        }
    });
    if check_now && Instant::now() >= at {
        TRAP.with(|t| {
            let previous = t.take();
            t.set(Some(previous.unwrap_or(Trap::Timeout(limit))));
        });
        escape();
    }
}

fn escape() -> ! {
    let registers = BOUNDARY.with(Cell::get);
    // SAFETY: `can_escape` checked that a boundary is active on this thread; its registers live
    // in `guarded`'s frame, which is below every frame jumped over.
    unsafe { punk_runtime_roc_escape(registers) }
}

struct Call<F, R> {
    f: Option<F>,
    result: Option<R>,
}

// The C ABI aborts if a Rust panic tries to leave this callback, before it can
// unwind through the assembly trampoline.
extern "C" fn run<F: FnOnce() -> R, R>(ctx: *mut c_void) {
    // SAFETY: `guarded` passes a `Call<F, R>` that outlives this call.
    let call = unsafe { &mut *ctx.cast::<Call<F, R>>() };
    if let Some(f) = call.f.take() {
        call.result = Some(f());
    }
}

fn try_call<F: FnOnce() -> R, R>(
    registers: &mut Registers,
    call: &mut Call<F, R>,
    stack_top: *mut u8,
) -> bool {
    // SAFETY: both values live until the trampoline returns, `run` matches `call`, and any
    // non-null `stack_top` comes from the process-wide pool kept alive for the whole process.
    unsafe {
        punk_runtime_roc_try_call(
            registers,
            run::<F, R>,
            (call as *mut Call<F, R>).cast(),
            stack_top,
        ) != 0
    }
}

/// Runs `f`, one call into the app, so that a trap in it ends only this call. `limit` caps the
/// Roc memory it holds (bytes). On a trap everything `f` allocated and didn't free is freed,
/// and the reason is returned.
///
/// `f` must only call into Roc code, with values it owns: on a trap, its own frame is jumped
/// over too, so it may hold nothing that needs dropping while Roc runs.
pub fn guarded<F: FnOnce() -> R, R>(limit: Option<usize>, f: F) -> Result<R, Trap> {
    guarded_with_deadline(limit, None, f)
}

/// As [`guarded`], with an optional `(timeout_limit, monotonic_deadline)`.
///
/// If `f` finishes normally without being cut off (no escape and no marked trap), its result is
/// returned even if `Instant::now()` has passed the deadline: callers may deliver the finished
/// response and log it as slow.
pub fn guarded_with_deadline<F: FnOnce() -> R, R>(
    limit: Option<usize>,
    timeout: Option<(Duration, Instant)>,
    f: F,
) -> Result<R, Trap> {
    guarded_with_args(limit, timeout, || f, |f| f())
}

/// Prepare Roc arguments on the host stack, with the request allocation ring and
/// memory limit active, then pass ownership to the app under the trap boundary.
///
/// `prepare` must return normally. `invoke` must hold no Rust value that needs
/// dropping once it enters Roc. The app owns the arguments from that point on;
/// the boundary reclaims any Roc allocations remaining after a trap.
pub fn guarded_with_args<A, R>(
    limit: Option<usize>,
    timeout: Option<(Duration, Instant)>,
    prepare: impl FnOnce() -> A,
    invoke: impl FnOnce(A) -> R,
) -> Result<R, Trap> {
    let outer_boundary = BOUNDARY.with(Cell::get);
    let outer_hosted = HOSTED.with(Cell::get);
    let outer_disarm = stack::disarm_depth();
    let nested_hosted = outer_hosted > 0 || outer_disarm > 0;
    if nested_hosted {
        // Callbacks invoked from inside a hosted function must never re-arm
        // stack-overflow recovery.
        debug_assert!(
            !stack::is_recovery_armed(),
            "stack recovery must remain disarmed inside a hosted callback"
        );
    }
    let owned_stack_top = if !nested_hosted && outer_boundary.is_null() {
        match stack::ensure_worker_stack() {
            Ok(top) => top,
            Err(reason) => return Err(Trap::StackSetup(reason)),
        }
    } else {
        None
    };

    with_thread_limit(limit, || {
        let mut node = Box::new(Node::sentinel());
        let node_ptr: *mut Node = &mut *node;
        // A ring of one from the start: a trap before the first allocation frees nothing.
        (node.prev, node.next) = (node_ptr, node_ptr);
        let mut registers = Registers([0; 24]);

        // After a normal return, the allocations the call left behind stay linked to each other
        // in a ring without the boundary's node. That is safe because a Roc value is freed on
        // one thread at a time (Roc values never cross threads; concurrent test harnesses hand their
        // threads Rust values). Two threads freeing two nodes of one ring at the same time
        // would race on `prev`/`next`.
        struct Restore {
            boundary: *const Registers,
            ring: *mut Node,
            node: *mut Node,
            trap: Option<Trap>,
            hosted: usize,
            disarm_depth: u32,
            deadline: Option<(Duration, Instant)>,
            alloc_counter: u32,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: the node is this boundary's, still alive (it is dropped after this).
                unsafe { crate::unlink(self.node) };
                BOUNDARY.with(|b| b.set(self.boundary));
                RING.with(|r| r.set(self.ring));
                TRAP.with(|t| t.set(self.trap.take()));
                HOSTED.with(|h| h.set(self.hosted));
                stack::set_disarm_depth(self.disarm_depth);
                DEADLINE.with(|d| d.set(self.deadline));
                ALLOC_CHECK_COUNTER.with(|c| c.set(self.alloc_counter));
            }
        }
        let _restore = Restore {
            boundary: BOUNDARY.with(|b| b.replace(&registers)),
            ring: RING.with(|r| r.replace(node_ptr)),
            node: node_ptr,
            trap: TRAP.with(Cell::take),
            hosted: HOSTED.with(|h| h.replace(0)),
            disarm_depth: outer_disarm,
            deadline: DEADLINE.with(|d| d.replace(timeout)),
            alloc_counter: ALLOC_CHECK_COUNTER.with(|c| c.replace(ALLOC_CHECK_INTERVAL)),
        };

        let args = {
            let _hosted = hosted();
            prepare()
        };
        let mut call = Call {
            f: Some(move || invoke(args)),
            result: None,
        };
        let (escaped, stack_overflowed) = if let Some(stack_top) = owned_stack_top {
            stack::arm(&registers);
            let escaped = try_call(&mut registers, &mut call, stack_top);
            let overflowed = stack::disarm_and_take_overflow();
            (escaped, overflowed)
        } else {
            (try_call(&mut registers, &mut call, ptr::null_mut()), false)
        };
        // Whatever the app's code did, it is no longer running on this thread; restore the
        // shim disarm depth in case `punk_runtime_roc_escape` jumped out of `roc_crashed` or `roc_alloc`.
        HOSTED.with(|h| h.set(0));
        stack::set_disarm_depth(outer_disarm);
        let trap = TRAP.with(Cell::take);
        if escaped {
            // The app's frames are gone; what this call allocated and didn't free is garbage.
            // SAFETY: every node on the ring is a live allocation of this boundary's.
            unsafe { free_ring(node_ptr) };
            if stack_overflowed {
                return Err(Trap::StackOverflow);
            }
            return Err(trap.unwrap_or(Trap::Crashed(String::from("unknown"))));
        }
        let result = call
            .result
            .take()
            .expect("the call returned without a result");
        match trap {
            None => Ok(result),
            Some(trap) => {
                drop(result);
                Err(trap)
            }
        }
    })
}

/// # Safety
/// Every node on the ring of `sentinel` but the sentinel itself is a live allocation.
unsafe fn free_ring(sentinel: *mut Node) {
    // SAFETY: by the caller's promise.
    unsafe {
        loop {
            let next = (*sentinel).next;
            if next == sentinel {
                break;
            }
            free_node(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RocList, RocStr, allocate, deallocate, thread_live_bytes};

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn call_on_owned_stack_restores_the_original_stack() {
        #[repr(align(16))]
        struct Stack([u8; 64 * 1024]);

        struct Call {
            registers: *const Registers,
            address: usize,
            escape: bool,
        }

        extern "C" fn callback(ctx: *mut c_void) {
            let local = 0_u8;
            // SAFETY: the test passes a live Call disjoint from both stacks.
            let call = unsafe { &mut *ctx.cast::<Call>() };
            call.address = std::hint::black_box(&local) as *const u8 as usize;
            if call.escape {
                // SAFETY: the trampoline has saved the original stack and registers.
                unsafe { punk_runtime_roc_escape(call.registers) }
            }
        }

        let mut stack = Box::new(Stack([0; 64 * 1024]));
        let bounds = stack.0.as_mut_ptr_range();
        let mut registers = Registers([0; 24]);
        let registers = &raw mut registers;
        for escape in [false, true] {
            let mut call = Call {
                registers,
                address: 0,
                escape,
            };
            // SAFETY: the stack is aligned, writable and alive for the entire call.
            let result = unsafe {
                punk_runtime_roc_try_call(registers, callback, (&raw mut call).cast(), bounds.end)
            };
            assert_eq!(result, i32::from(escape));
            assert!((bounds.start as usize..bounds.end as usize).contains(&call.address));
        }
    }

    /// Stands in for Roc code: allocates on the way down, and traps at the bottom.
    #[inline(never)]
    extern "C" fn recurse_and_crash(depth: u32) -> u64 {
        let data = allocate(64, 8);
        if depth == 0 {
            crashed(b"Integer addition overflowed!");
            unreachable!("crashed returned inside a boundary");
        }
        let below = recurse_and_crash(depth - 1);
        // SAFETY: allocated above.
        unsafe { deallocate(data, 8) };
        below + 1
    }

    #[inline(never)]
    extern "C" fn allocate_and_free(n: usize) -> usize {
        let data = allocate(n, 16);
        assert_eq!(data as usize % 16, 0);
        // SAFETY: allocated above.
        unsafe { deallocate(data, 16) };
        n
    }

    #[test]
    fn a_crash_ends_the_call_and_frees_its_memory() {
        let before = thread_live_bytes();
        let result = guarded(None, || recurse_and_crash(100));
        assert_eq!(
            result,
            Err(Trap::Crashed(String::from("Integer addition overflowed!")))
        );
        assert_eq!(thread_live_bytes(), before);
        // The thread carries on as usual.
        assert_eq!(guarded(None, || allocate_and_free(100)), Ok(100));
        assert_eq!(thread_live_bytes(), before);
    }

    #[test]
    fn memory_over_the_limit_from_the_app_ends_the_call() {
        let before = thread_live_bytes();
        let result = guarded(Some(1000), || {
            let mut kept = Vec::new();
            loop {
                kept.push(allocate(100, 8));
            }
            #[allow(unreachable_code)]
            kept.len()
        });
        assert_eq!(result, Err(Trap::MemoryLimit(1000)));
        assert_eq!(thread_live_bytes(), before);
    }

    #[test]
    fn memory_over_the_limit_in_a_hosted_function_ends_the_call_at_the_next_allocation() {
        let before = thread_live_bytes();
        let result = guarded(Some(1000), || {
            let big = {
                let _hosted = hosted();
                // A hosted function's result: goes ahead, the request is marked.
                RocStr::new(&"x".repeat(2000))
            };
            assert_eq!(big.as_str().len(), 2000);
            std::mem::forget(big);
            // The next allocation from the app's code escapes.
            allocate(8, 8);
            unreachable!("the allocation after the mark returned");
        });
        assert_eq!(result, Err(Trap::MemoryLimit(1000)));
        assert_eq!(thread_live_bytes(), before);

        // Without a later allocation, the call returns, and still fails.
        let result = guarded(Some(1000), || {
            let _hosted = hosted();
            RocList::from_bytes(&[0; 2000]).as_slice().len()
        });
        assert_eq!(result, Err(Trap::MemoryLimit(1000)));
        assert_eq!(thread_live_bytes(), before);
    }

    #[test]
    fn no_escape_outside_a_boundary_or_inside_a_hosted_function() {
        // Outside a boundary `crashed` returns: the caller stops the process.
        crashed(b"outside");
        let result = guarded(None, || {
            let _hosted = hosted();
            crashed(b"inside a hosted function");
            7
        });
        assert_eq!(result, Ok(7));
    }

    #[test]
    fn boundaries_nest() {
        let before = thread_live_bytes();
        let outer = guarded(None, || {
            let kept = allocate(32, 8);
            let inner = guarded(None, || recurse_and_crash(10));
            assert!(matches!(inner, Err(Trap::Crashed(_))));
            // SAFETY: allocated above, untouched by the inner escape.
            unsafe { kept.write_bytes(1, 32) };
            unsafe { deallocate(kept, 8) };
            recurse_and_crash(3)
        });
        assert!(matches!(outer, Err(Trap::Crashed(_))));
        assert_eq!(thread_live_bytes(), before);
    }

    #[test]
    fn many_threads_crash_and_carry_on() {
        let threads: Vec<_> = (0..8)
            .map(|t| {
                std::thread::spawn(move || {
                    let before = thread_live_bytes();
                    let (mut ok, mut trapped) = (0, 0);
                    for i in 0..20_000u32 {
                        let result = if (i + t) % 3 == 0 {
                            guarded(Some(1 << 20), || recurse_and_crash(i % 50))
                        } else {
                            guarded(Some(1 << 20), || allocate_and_free(i as usize % 500) as u64)
                        };
                        match result {
                            Ok(_) => ok += 1,
                            Err(_) => trapped += 1,
                        }
                    }
                    assert_eq!(thread_live_bytes(), before);
                    (ok, trapped)
                })
            })
            .collect();
        for thread in threads {
            let (ok, trapped) = thread.join().unwrap();
            assert!(ok > 13_000 && trapped > 6_000, "{ok} {trapped}");
        }
    }

    /// Like the server host: the app's arguments are made inside the boundary (under a hosted
    /// guard) and moved into the app, which would free them; it traps first. They are on the
    /// boundary's ring, so nothing leaks.
    #[inline(never)]
    extern "C" fn take_and_crash(body: *mut u8) -> u64 {
        let _scratch = allocate(16, 8);
        crashed(b"Integer addition overflowed!");
        // SAFETY: never reached; the app would free its argument here.
        unsafe { deallocate(body, 8) };
        0
    }

    #[test]
    fn arguments_made_inside_the_boundary_are_freed_after_a_trap() {
        let before = thread_live_bytes();
        let result = guarded_with_args(
            None,
            None,
            || allocate(1 << 20, 8),
            |body| take_and_crash(body),
        );
        assert!(result.is_err());
        assert_eq!(thread_live_bytes() - before, 0, "leaked bytes");
    }

    #[inline(never)]
    extern "C" fn crash_first() -> u64 {
        crashed(b"Integer multiplication overflowed!");
        0
    }

    #[test]
    fn a_trap_before_any_allocation() {
        let before = thread_live_bytes();
        let result = guarded(None, || crash_first());
        assert_eq!(
            result,
            Err(Trap::Crashed(String::from(
                "Integer multiplication overflowed!"
            )))
        );
        assert_eq!(thread_live_bytes(), before);
    }

    #[test]
    fn allocating_loop_escapes_at_deadline_and_frees_its_memory() {
        let before = thread_live_bytes();
        let limit = Duration::from_millis(20);
        let at = Instant::now() + limit;
        let result = guarded_with_deadline(None, Some((limit, at)), || {
            loop {
                let p = allocate(64, 8);
                // Keep one allocation live across iterations while freeing the previous,
                // staying tiny in memory so only the deadline stops the loop.
                unsafe { deallocate(p, 8) };
            }
        });
        assert_eq!(result, Err(Trap::Timeout(limit)));
        assert_eq!(thread_live_bytes(), before);
        assert!(deadline().is_none());
    }

    #[test]
    fn mark_timeout_in_hosted_function_ends_request_without_jumping_over_rust() {
        let before = thread_live_bytes();
        let limit = Duration::from_millis(10);
        let at = Instant::now() + limit;
        // Escapes at the next Roc allocation after the hosted function returns.
        let result = guarded_with_deadline(None, Some((limit, at)), || {
            {
                let _hosted = hosted();
                let _held = RocStr::new("still inside hosted");
                mark_timeout();
            }
            allocate(8, 8);
            unreachable!("allocation after mark_timeout returned");
        });
        assert_eq!(result, Err(Trap::Timeout(limit)));
        assert_eq!(thread_live_bytes(), before);

        // Even without a subsequent allocation, a marked timeout fails the boundary.
        let result = guarded_with_deadline(None, Some((limit, at)), || {
            let _hosted = hosted();
            mark_timeout();
            RocStr::new("finished literal")
        });
        assert_eq!(result.err(), Some(Trap::Timeout(limit)));
        assert_eq!(thread_live_bytes(), before);
    }

    #[test]
    fn finished_call_past_deadline_without_cutoff_returns_ok() {
        let before = thread_live_bytes();
        let limit = Duration::from_millis(5);
        let at = Instant::now() + limit;
        let result = guarded_with_deadline(None, Some((limit, at)), || {
            {
                let _hosted = hosted();
                std::thread::sleep(Duration::from_millis(15));
                assert!(deadline_elapsed());
            }
            // No mark_timeout, no further allocating loop: finished result is delivered.
            42u64
        });
        assert_eq!(result, Ok(42));
        assert_eq!(thread_live_bytes(), before);
    }
}
