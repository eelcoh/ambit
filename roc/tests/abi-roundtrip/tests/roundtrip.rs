use std::sync::Once;
use std::time::{Duration, Instant};

use punk_runtime_roc_abi::request::{Trap, guarded, guarded_with_args, hosted};
use punk_runtime_roc_abi::{RocList, RocPair, RocStr, RocTry, sanitize_log, thread_live_bytes};

unsafe extern "C" {
    fn roc_abi_run(text: RocStr, bytes: RocList<u8>, pairs: RocList<RocPair>) -> RocStr;
}

punk_runtime_roc_abi::host_entry_shims!(
    ABI_SHIM_NAMES,
    register_abi_shims,
    punk_runtime_roc_roundtrip_shims_start,
    punk_runtime_roc_roundtrip_shims_end,
    [
        roc_alloc,
        roc_dealloc,
        roc_realloc,
        roc_dbg,
        roc_expect_failed,
        roc_crashed,
        roc_abi_echo,
    ]
);

static SHIMS_REGISTERED: Once = Once::new();

fn ensure_shims_registered() {
    SHIMS_REGISTERED.call_once(|| {
        assert_eq!(ABI_SHIM_NAMES.len(), 7);
        register_abi_shims();
    });
}

#[cfg_attr(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    unsafe(export_name = "__punk_runtime_roc_host_roc_alloc")
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    unsafe(no_mangle)
)]
pub extern "C" fn roc_alloc(length: usize, alignment: usize) -> *mut u8 {
    punk_runtime_roc_abi::allocate(length, alignment)
}

/// # Safety
/// `ptr` came from `roc_alloc` or `roc_realloc` with this alignment.
#[cfg_attr(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    unsafe(export_name = "__punk_runtime_roc_host_roc_dealloc")
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    unsafe(no_mangle)
)]
pub unsafe extern "C" fn roc_dealloc(ptr: *mut u8, alignment: usize) {
    // SAFETY: by the caller's promise.
    unsafe { punk_runtime_roc_abi::deallocate(ptr, alignment) }
}

/// # Safety
/// `ptr` came from `roc_alloc` or `roc_realloc` with this alignment.
#[cfg_attr(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    unsafe(export_name = "__punk_runtime_roc_host_roc_realloc")
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    unsafe(no_mangle)
)]
pub unsafe extern "C" fn roc_realloc(ptr: *mut u8, new_length: usize, alignment: usize) -> *mut u8 {
    // SAFETY: by the caller's promise.
    unsafe { punk_runtime_roc_abi::reallocate(ptr, new_length, alignment) }
}

/// # Safety
/// `bytes` points at `len` bytes.
#[cfg_attr(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    unsafe(export_name = "__punk_runtime_roc_host_roc_dbg")
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    unsafe(no_mangle)
)]
pub unsafe extern "C" fn roc_dbg(bytes: *const u8, len: usize) {
    // SAFETY: by the caller's promise.
    let message = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(bytes, len) });
    eprintln!("ROC DBG: {}", sanitize_log(&message));
}

/// # Safety
/// `bytes` points at `len` bytes.
#[cfg_attr(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    unsafe(export_name = "__punk_runtime_roc_host_roc_expect_failed")
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    unsafe(no_mangle)
)]
pub unsafe extern "C" fn roc_expect_failed(bytes: *const u8, len: usize) {
    // SAFETY: by the caller's promise.
    let message = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(bytes, len) });
    eprintln!("ROC EXPECT FAILED: {}", sanitize_log(message.trim()));
}

/// # Safety
/// `bytes` points at `len` bytes.
#[cfg_attr(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    unsafe(export_name = "__punk_runtime_roc_host_roc_crashed")
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    unsafe(no_mangle)
)]
pub unsafe extern "C" fn roc_crashed(bytes: *const u8, len: usize) {
    // SAFETY: by the caller's promise; nothing on the stack needs dropping before escaping.
    let slice = unsafe { std::slice::from_raw_parts(bytes, len) };
    punk_runtime_roc_abi::request::crashed(slice);
    eprintln!(
        "Roc crashed: {}",
        sanitize_log(&String::from_utf8_lossy(slice))
    );
    std::process::abort();
}

#[cfg_attr(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    unsafe(export_name = "__punk_runtime_roc_host_roc_abi_echo")
)]
#[cfg_attr(
    not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    unsafe(no_mangle)
)]
pub extern "C" fn roc_abi_echo(input: RocStr) -> RocTry {
    let _hosted = hosted();
    if input.as_str() == "fail-echo" {
        RocTry::err(RocStr::new("bad input"))
    } else {
        RocTry::ok(RocStr::new(&format!("echo:{}", input.as_str())))
    }
}

fn call_roc(
    limit: Option<usize>,
    timeout: Option<(Duration, Instant)>,
    text: &str,
    bytes: &[u8],
    pairs: &[(&str, &str)],
) -> Result<String, Trap> {
    ensure_shims_registered();
    guarded_with_args(
        limit,
        timeout,
        || {
            let s = RocStr::new(text);
            let b = RocList::from_bytes(bytes);
            let p = RocList::from_vec(
                pairs
                    .iter()
                    .map(|(k, v)| RocPair {
                        first: RocStr::new(k),
                        second: RocStr::new(v),
                    })
                    .collect(),
            );
            (s, b, p)
        },
        |(s, b, p)| {
            // SAFETY: arguments were constructed as owned Roc ABI values for `roc_abi_run`.
            let out = unsafe { roc_abi_run(s, b, p) };
            out.as_str().to_owned()
        },
    )
}

#[test]
fn roundtrip_strings_bytes_pairs_and_try() {
    let before = thread_live_bytes();

    // Small string, empty byte list, empty pairs.
    let small = call_roc(None, None, "hi", &[], &[]).unwrap();
    assert_eq!(small, "echo:hi|bytes=0|pairs=");
    assert_eq!(thread_live_bytes(), before);

    // Heap-allocated UTF-8 string (>23 bytes), non-empty bytes, non-empty pairs.
    let long = "héllo-from-punk-runtime-roc-abi-roundtrip-🦀";
    let res = call_roc(
        None,
        None,
        long,
        b"payload-bytes",
        &[
            ("x-one", "1"),
            ("x-long-header-name", "a heap-allocated value >23 bytes"),
        ],
    )
    .unwrap();
    assert_eq!(
        res,
        format!(
            "echo:{long}|bytes=13|pairs=x-one=1,x-long-header-name=a heap-allocated value >23 bytes"
        )
    );
    assert_eq!(thread_live_bytes(), before);

    // Err branch from hosted Try return.
    let err_res = call_roc(None, None, "fail-echo", b"abc", &[("k", "v")]).unwrap();
    assert_eq!(err_res, "err:bad input|bytes=3|pairs=k=v");
    assert_eq!(thread_live_bytes(), before);
}

#[test]
fn crash_in_compiled_roc_escapes_and_frees_memory() {
    let before = thread_live_bytes();
    let trapped = call_roc(None, None, "crash", b"abc", &[]);
    assert!(
        matches!(&trapped, Err(Trap::Crashed(msg)) if msg.contains("intentional abi crash")),
        "expected Trap::Crashed, got {trapped:?}"
    );
    assert_eq!(thread_live_bytes(), before);

    // Worker thread remains reusable after an escape.
    let next = guarded(None, || call_roc(None, None, "after", &[], &[])).unwrap();
    assert_eq!(next.unwrap(), "echo:after|bytes=0|pairs=");
    assert_eq!(thread_live_bytes(), before);
}

#[test]
fn memory_limit_in_compiled_roc_escapes_and_frees_memory() {
    let before = thread_live_bytes();
    let count = [b'x'; 1000];
    let trapped = call_roc(Some(4096), None, "oom", &count, &[]);
    assert_eq!(trapped, Err(Trap::MemoryLimit(4096)));
    assert_eq!(thread_live_bytes(), before);
}

#[test]
fn timeout_in_compiled_roc_escapes_and_frees_memory() {
    let before = thread_live_bytes();
    let limit = Duration::from_millis(20);
    let iterations = [b'x'; 100];
    let trapped = call_roc(
        None,
        Some((limit, Instant::now() + limit)),
        "timeout",
        &iterations,
        &[],
    );
    assert_eq!(trapped, Err(Trap::Timeout(limit)));
    assert_eq!(thread_live_bytes(), before);
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn stack_overflow_in_compiled_roc_recovers_repeatedly() {
    const CHILD_ENV: &str = "AMBIT_ROC_ROUNDTRIP_STACK_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        ensure_shims_registered();
        punk_runtime_roc_abi::request::install_request_stacks(1).expect("install 1-slot request stack");
        let before = thread_live_bytes();
        let depth_arg = [b'x'; 50];

        for _ in 0..2 {
            let overflowed = call_roc(None, None, "overflow", &depth_arg, &[]);
            assert_eq!(overflowed, Err(Trap::StackOverflow));
            assert_eq!(thread_live_bytes(), before);
        }

        let ok = call_roc(None, None, "recovered", b"12", &[]);
        assert_eq!(ok.unwrap(), "echo:recovered|bytes=2|pairs=");
        assert_eq!(thread_live_bytes(), before);
        return;
    }

    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "stack_overflow_in_compiled_roc_recovers_repeatedly",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .output()
        .expect("spawn child test");
    assert!(
        out.status.success(),
        "status={:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
