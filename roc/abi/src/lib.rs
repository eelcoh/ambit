//! Roc's values as a compiled Roc app lays them out, and the memory they live in. Shared by
//! `punk-runtime-roc` platform hosts.
//!
//! This is the only crate that reads raw memory. It mirrors Roc's `src/builtins/str.zig`, `list.zig`
//! and `utils.zig` of the compiler (64-bit, little-endian targets only); when an upstream merge
//! changes those, the golden tests and the server spec fail, and this file has to follow.
//!
//! Ownership follows Roc: a value handed to the app (an argument of the app's entry point, the
//! result of a hosted function) is the app's from then on, and a value the app hands over (a
//! hosted function's argument, the entry point's result) is the host's, freed when it drops.

use std::alloc::{self, Layout};
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt::Write;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicIsize, Ordering};

const WORD: usize = size_of::<usize>();

/// The high bit of the last byte marks a small string, whose bytes are inside the struct.
const SMALL_STR_BIT: usize = 1 << (usize::BITS - 1);
/// Marks `capacity_or_alloc_ptr` of a slice of a bigger string or list.
const SEAMLESS_SLICE_TAG: usize = 1;
/// The refcount of data that lives as long as the program (literals). Never freed.
const REFCOUNT_STATIC_DATA: isize = 0;

pub mod request;
mod stack;

const _: () = assert!(WORD == 8 && cfg!(target_endian = "little"));

/// Keeps app-provided diagnostics and log messages on one line.
pub fn sanitize_log(message: &str) -> Cow<'_, str> {
    let needs_escape = |ch: char| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}');
    if !message.chars().any(needs_escape) {
        return Cow::Borrowed(message);
    }
    let mut out = String::with_capacity(message.len());
    for ch in message.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => write!(out, "\\x{:02x}", c as u32).unwrap(),
            c if needs_escape(c) => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

// --- Memory -------------------------------------------------------------------------------------

/// Bytes allocated and not yet freed, by all threads. Zero when a program ends, unless
/// something leaks.
static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// The same, for this thread only: a server checks that one request frees what it allocated.
    static THREAD_LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
    /// Optional per-request allocation cap: `(baseline_live_bytes, max_bytes)`.
    static THREAD_LIMIT: Cell<Option<(isize, usize)>> = const { Cell::new(None) };
}

pub fn live_bytes() -> isize {
    LIVE_BYTES.load(Ordering::Relaxed)
}

/// What this thread allocated minus what it freed.
pub fn thread_live_bytes() -> isize {
    THREAD_LIVE_BYTES.with(Cell::get)
}

/// Runs `f` with an optional cap on live Roc bytes allocated on this thread (measured relative to
/// the thread's live bytes on entry). Restores the previous cap when `f` returns or unwinds.
pub fn with_thread_limit<R>(limit: Option<usize>, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<(isize, usize)>);
    impl Drop for Reset {
        fn drop(&mut self) {
            THREAD_LIMIT.with(|c| c.set(self.0));
        }
    }
    let next = limit.map(|max| (thread_live_bytes(), max));
    let prev = THREAD_LIMIT.with(|c| c.replace(next));
    let _reset = Reset(prev);
    f()
}

/// Checks whether allocating `additional` more bytes on this thread stays within the active
/// [`with_thread_limit`] cap. Returns `Err(limit)` if it would exceed the cap.
pub fn check_thread_limit(additional: usize) -> Result<(), usize> {
    let Some((base, limit)) = THREAD_LIMIT.with(Cell::get) else {
        return Ok(());
    };
    let used = (thread_live_bytes() - base).max(0) as usize;
    match used.checked_add(additional) {
        Some(next) if next <= limit => Ok(()),
        _ => Err(limit),
    }
}

fn count(bytes: isize) {
    LIVE_BYTES.fetch_add(bytes, Ordering::Relaxed);
    THREAD_LIVE_BYTES.with(|c| c.set(c.get() + bytes));
}

/// The header of every allocation, right before the data: the ring of the request that made it
/// (see [`request`]), the alignment, and the size of the whole block (the last word, which
/// `roc_dealloc` reads because it is not told the size). Padding before the header keeps the
/// data aligned.
#[repr(C)]
pub(crate) struct Node {
    prev: *mut Node,
    next: *mut Node,
    alignment: usize,
    total: usize,
}

const NODE: usize = size_of::<Node>();

impl Node {
    /// The node of a boundary: a ring of one.
    pub(crate) fn sentinel() -> Node {
        Node {
            prev: std::ptr::null_mut(),
            next: std::ptr::null_mut(),
            alignment: 0,
            total: 0,
        }
    }
}

/// Puts `node` on the ring this thread's allocations join, or on a ring of its own.
///
/// # Safety
/// `node` is valid and on no ring.
unsafe fn link(node: *mut Node) {
    let ring = request::RING.with(Cell::get);
    // SAFETY: by the caller's promise; the ring's nodes are live (the boundary's node lives as
    // long as it is the thread's ring).
    unsafe {
        if ring.is_null() {
            (*node).prev = node;
            (*node).next = node;
        } else {
            if (*ring).next.is_null() {
                (*ring).prev = ring;
                (*ring).next = ring;
            }
            (*node).prev = ring;
            (*node).next = (*ring).next;
            (*(*ring).next).prev = node;
            (*ring).next = node;
        }
    }
}

/// Takes `node` off its ring; the ring stays closed without it.
///
/// # Safety
/// `node` is valid; if it is on a ring, so are its neighbours.
pub(crate) unsafe fn unlink(node: *mut Node) {
    // SAFETY: by the caller's promise.
    unsafe {
        let (prev, next) = ((*node).prev, (*node).next);
        if !prev.is_null() && prev != node {
            (*prev).next = next;
            (*next).prev = prev;
        }
        (*node).prev = node;
        (*node).next = node;
    }
}

/// Room before the data: the header, padded so that the data is aligned.
fn prefix(alignment: usize) -> usize {
    alignment.max(NODE)
}

fn layout(total: usize, alignment: usize) -> Layout {
    Layout::from_size_align(total, alignment.max(WORD)).unwrap_or_else(|_| out_of_memory())
}

fn node_of(data: *mut u8) -> *mut Node {
    data.wrapping_sub(NODE).cast()
}

/// Frees the allocation of `node` (taking it off its ring).
///
/// # Safety
/// `node` is the header of a live allocation of [`allocate`] or [`reallocate`].
pub(crate) unsafe fn free_node(node: *mut Node) {
    // SAFETY: by the caller's promise.
    unsafe {
        unlink(node);
        let (alignment, total) = ((*node).alignment, (*node).total);
        count(-(total as isize));
        let data = node.cast::<u8>().add(NODE);
        alloc::dealloc(data.sub(prefix(alignment)), layout(total, alignment));
    }
}

pub fn out_of_memory() -> ! {
    eprintln!("Host error: out of memory");
    std::process::exit(1)
}

/// Over the request's memory limit: inside a request boundary the request ends (or is marked,
/// inside a hosted function, and this returns); without one the process stops.
fn memory_limit_exceeded(limit: usize) {
    if request::over_limit(limit) {
        eprintln!("Host error: request exceeded memory limit ({limit} bytes)");
        std::process::exit(1)
    }
}

pub fn allocate(length: usize, alignment: usize) -> *mut u8 {
    let pre = prefix(alignment);
    let total = length.checked_add(pre).unwrap_or_else(|| out_of_memory());
    request::escape_if_marked();
    request::check_deadline_on_alloc();
    if let Err(limit) = check_thread_limit(total) {
        memory_limit_exceeded(limit);
    }
    // SAFETY: the layout is never zero-sized (it holds at least the header), and the header is
    // written inside the block, right before the data.
    unsafe {
        let base = alloc::alloc(layout(total, alignment));
        if base.is_null() {
            out_of_memory();
        }
        let data = base.add(pre);
        let node = node_of(data);
        node.write(Node {
            prev: std::ptr::null_mut(),
            next: std::ptr::null_mut(),
            alignment,
            total,
        });
        link(node);
        count(total as isize);
        data
    }
}

/// # Safety
/// `data` came from [`allocate`] or [`reallocate`] with the same alignment, and is not used after.
pub unsafe fn deallocate(data: *mut u8, _alignment: usize) {
    // SAFETY: by the caller's promise, the header is right before `data`.
    unsafe { free_node(node_of(data)) }
}

/// # Safety
/// As [`deallocate`]; the old pointer is not used after.
pub unsafe fn reallocate(data: *mut u8, new_length: usize, alignment: usize) -> *mut u8 {
    let pre = prefix(alignment);
    let new_total = new_length
        .checked_add(pre)
        .unwrap_or_else(|| out_of_memory());
    // SAFETY: by the caller's promise, the header is right before `data`; `realloc` keeps
    // the alignment of the old layout and the bytes of the old block. The node is off its ring
    // while the block may move, and joins the thread's ring again after.
    unsafe {
        let node = node_of(data);
        let total = (*node).total;
        request::escape_if_marked();
        request::check_deadline_on_alloc();
        if let Some(growth) = new_total.checked_sub(total)
            && let Err(limit) = check_thread_limit(growth)
        {
            memory_limit_exceeded(limit);
        }
        unlink(node);
        let base = alloc::realloc(data.sub(pre), layout(total, alignment), new_total);
        if base.is_null() {
            out_of_memory();
        }
        count(new_total as isize - total as isize);
        let data = base.add(pre);
        let node = node_of(data);
        (*node).total = new_total;
        (*node).prev = std::ptr::null_mut();
        (*node).next = std::ptr::null_mut();
        link(node);
        data
    }
}

/// Room for `data_bytes` of a string or list, with its refcount (1) in the word before the data.
/// A list of refcounted elements also keeps its length in the word before that.
fn allocate_refcounted(data_bytes: usize, elements_refcounted: bool) -> *mut u8 {
    let extra = header(elements_refcounted);
    let base = allocate(
        data_bytes
            .checked_add(extra)
            .unwrap_or_else(|| out_of_memory()),
        WORD,
    );
    // SAFETY: `extra` bytes before the data are ours, and word-aligned.
    unsafe {
        let data = base.add(extra);
        data.cast::<isize>().sub(1).write(1);
        data
    }
}

/// The bytes before the data of a string or list: the refcount, and for a list of refcounted
/// elements also its length.
fn header(elements_refcounted: bool) -> usize {
    if elements_refcounted { 2 * WORD } else { WORD }
}

/// Drops one reference to the string or list data at `alloc_ptr`. Returns true when that was
/// the last one: the caller then drops the elements, if any, and calls [`free_refcounted`].
///
/// # Safety
/// `alloc_ptr` is the data pointer of a live refcounted allocation of Roc's.
unsafe fn release(alloc_ptr: usize) -> bool {
    if alloc_ptr == 0 {
        return false;
    }
    // SAFETY: by the caller's promise the refcount is the word before the data. Roc may share
    // the value between threads, so the count is updated atomically, as the builtins do.
    unsafe {
        let refcount = &*((alloc_ptr - WORD) as *const AtomicIsize);
        if refcount.load(Ordering::Relaxed) == REFCOUNT_STATIC_DATA {
            return false;
        }
        refcount.fetch_sub(1, Ordering::AcqRel) == 1
    }
}

/// # Safety
/// `alloc_ptr` is the data pointer of a refcounted allocation whose last reference is gone.
unsafe fn free_refcounted(alloc_ptr: usize, elements_refcounted: bool) {
    // SAFETY: by the caller's promise.
    unsafe { deallocate((alloc_ptr - header(elements_refcounted)) as *mut u8, WORD) }
}

// --- Str ----------------------------------------------------------------------------------------

/// Roc's `Str`. Owns one reference: dropping it gives that reference back.
#[repr(C)]
pub struct RocStr {
    bytes: *mut u8,
    capacity_or_alloc_ptr: usize,
    length: usize,
}

// SAFETY: the reference it owns is counted atomically.
unsafe impl Send for RocStr {}

impl RocStr {
    pub fn empty() -> Self {
        Self {
            bytes: std::ptr::null_mut(),
            capacity_or_alloc_ptr: 0,
            length: SMALL_STR_BIT,
        }
    }

    pub fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        if bytes.len() < size_of::<Self>() {
            let mut small = [0u8; size_of::<Self>()];
            small[..bytes.len()].copy_from_slice(bytes);
            small[size_of::<Self>() - 1] = bytes.len() as u8 | 0x80;
            // SAFETY: RocStr is three plain words; any bit pattern is a valid one.
            return unsafe { std::mem::transmute::<[u8; size_of::<Self>()], Self>(small) };
        }
        let data = allocate_refcounted(bytes.len(), false);
        // SAFETY: `data` has room for `bytes.len()` bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
        Self {
            bytes: data,
            capacity_or_alloc_ptr: bytes.len() << 1,
            length: bytes.len(),
        }
    }

    fn is_small(&self) -> bool {
        self.length & SMALL_STR_BIT != 0
    }

    pub fn as_bytes(&self) -> &[u8] {
        if self.is_small() {
            let len = (self.length >> (usize::BITS - 8)) & 0x7f;
            // SAFETY: a small string's bytes are the first `len` bytes of the struct itself.
            unsafe { std::slice::from_raw_parts((self as *const Self).cast::<u8>(), len) }
        } else if self.length == 0 {
            &[]
        } else {
            // SAFETY: a big string's `bytes` points at `length` live bytes.
            unsafe { std::slice::from_raw_parts(self.bytes, self.length) }
        }
    }

    pub fn as_str(&self) -> &str {
        // Roc strings are UTF-8; checking costs one pass and keeps a broken one out of `&str`.
        std::str::from_utf8(self.as_bytes()).unwrap_or("\u{FFFD}")
    }
}

impl Drop for RocStr {
    fn drop(&mut self) {
        if self.is_small() {
            return;
        }
        let alloc_ptr = if self.capacity_or_alloc_ptr & SEAMLESS_SLICE_TAG != 0 {
            self.capacity_or_alloc_ptr & !SEAMLESS_SLICE_TAG
        } else {
            self.bytes as usize
        };
        // SAFETY: a big string or a slice of one points into a live string allocation, which
        // has one word (the refcount) before its data.
        unsafe {
            if release(alloc_ptr) {
                free_refcounted(alloc_ptr, false);
            }
        }
    }
}

// --- List ---------------------------------------------------------------------------------------

/// A value that can be an element of a [`RocList`].
///
/// # Safety
/// `REFCOUNTED` is true exactly when Roc counts references inside the element (a `Str`, a list,
/// a tuple holding one), and the type has the size, alignment and layout Roc gives the element.
pub unsafe trait Element {
    const REFCOUNTED: bool;
}

// SAFETY: a byte, not refcounted.
unsafe impl Element for u8 {
    const REFCOUNTED: bool = false;
}

// SAFETY: a `Str` holds a reference.
unsafe impl Element for RocStr {
    const REFCOUNTED: bool = true;
}

/// Roc's `(Str, Str)`: two fields of the same alignment keep their order.
#[repr(C)]
pub struct RocPair {
    pub first: RocStr,
    pub second: RocStr,
}

// SAFETY: it holds two `Str`s.
unsafe impl Element for RocPair {
    const REFCOUNTED: bool = true;
}

// SAFETY: a list holds a reference to its elements.
unsafe impl<T: Element> Element for RocList<T> {
    const REFCOUNTED: bool = true;
}

/// Roc's `List(T)`. Owns one reference: dropping it gives that reference back, and with the
/// last one the elements and the list itself are freed.
#[repr(C)]
pub struct RocList<T: Element> {
    bytes: *mut T,
    length: usize,
    capacity_or_alloc_ptr: usize,
    _elements: PhantomData<T>,
}

impl<T: Element> RocList<T> {
    pub fn empty() -> Self {
        Self {
            bytes: std::ptr::null_mut(),
            length: 0,
            capacity_or_alloc_ptr: 0,
            _elements: PhantomData,
        }
    }

    /// A list of the items, which it owns from now on.
    pub fn from_vec(items: Vec<T>) -> Self {
        if items.is_empty() {
            return Self::empty();
        }
        let width = size_of::<T>();
        assert!(align_of::<T>() <= WORD, "an element aligned beyond a word");
        let data = allocate_refcounted(items.len() * width, T::REFCOUNTED).cast::<T>();
        let length = items.len();
        // SAFETY: `data` has room for the items; for refcounted elements the word two before it
        // holds the length, for a slice of this list to free them.
        unsafe {
            if T::REFCOUNTED {
                data.cast::<usize>().sub(2).write(length);
            }
            for (i, item) in items.into_iter().enumerate() {
                data.add(i).write(item);
            }
        }
        Self {
            bytes: data,
            length,
            capacity_or_alloc_ptr: length << 1,
            _elements: PhantomData,
        }
    }

    pub fn as_slice(&self) -> &[T] {
        if self.length == 0 || self.bytes.is_null() {
            return &[];
        }
        // SAFETY: a list's `bytes` points at `length` live elements.
        unsafe { std::slice::from_raw_parts(self.bytes, self.length) }
    }

    fn is_slice(&self) -> bool {
        self.capacity_or_alloc_ptr & SEAMLESS_SLICE_TAG != 0
    }
}

impl RocList<u8> {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::from_vec(bytes.to_vec())
    }
}

impl RocList<RocStr> {
    pub fn of_strs(items: &[String]) -> Self {
        Self::from_vec(items.iter().map(|item| RocStr::new(item)).collect())
    }
}

impl<T: Element> Drop for RocList<T> {
    fn drop(&mut self) {
        let alloc_ptr = if self.is_slice() {
            self.capacity_or_alloc_ptr & !SEAMLESS_SLICE_TAG
        } else {
            self.bytes as usize
        };
        // SAFETY: a list with data points into a live list allocation of Roc's. When the last
        // reference goes, every element of the allocation (not only those of a slice) is
        // dropped: their number is the length, or for a slice the count before the refcount.
        unsafe {
            if !release(alloc_ptr) {
                return;
            }
            if T::REFCOUNTED {
                let count = if self.is_slice() {
                    (alloc_ptr as *const usize).sub(2).read()
                } else {
                    self.length
                };
                let first = alloc_ptr as *mut T;
                for i in 0..count {
                    std::ptr::drop_in_place(first.add(i));
                }
            }
            free_refcounted(alloc_ptr, T::REFCOUNTED);
        }
    }
}

// --- Try ----------------------------------------------------------------------------------------

/// `Try(Str, [SomeErr(Str)])` and `Try({}, [SomeErr(Str)])`: the payload, then the tag. Tags are
/// numbered in alphabetical order: `Err` is 0, `Ok` is 1. For `Ok({})` the payload is unused.
///
/// This type intentionally has no `Drop` implementation: it is only for returning a value across
/// the C ABI to Roc, which takes ownership of the payload and frees it. Dropping a `RocTry` on
/// the Rust side without returning it to Roc would leak a heap-allocated `RocStr`.
#[repr(C)]
#[must_use = "RocTry has no Drop and must be returned across FFI to Roc"]
pub struct RocTry {
    payload: ManuallyDrop<RocStr>,
    tag: u8,
}

impl RocTry {
    pub fn ok(value: RocStr) -> Self {
        Self {
            payload: ManuallyDrop::new(value),
            tag: 1,
        }
    }

    pub fn ok_unit() -> Self {
        Self::ok(RocStr::empty())
    }

    pub fn err(message: RocStr) -> Self {
        Self {
            payload: ManuallyDrop::new(message),
            tag: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_messages_escape_controls_and_keep_printable_text() {
        assert!(matches!(sanitize_log("café"), Cow::Borrowed("café")));
        assert_eq!(
            sanitize_log("café\r\n\t\x00\x1b\x7f\u{85}\u{2028}\u{2029}"),
            "café\\r\\n\\t\\x00\\x1b\\x7f\\u{85}\\u{2028}\\u{2029}"
        );
    }

    #[test]
    fn strings_round_trip_small_and_big() {
        for text in [
            "",
            "a",
            "twenty-three bytes long",
            "twenty-four bytes long!!",
            "ü and more than twenty-four bytes",
        ] {
            let s = RocStr::new(text);
            assert_eq!(s.as_str(), text);
            assert_eq!(s.is_small(), text.len() < 24, "{text}");
        }
        assert_eq!(RocStr::empty().as_str(), "");
    }

    #[test]
    fn lists_free_their_elements() {
        let before = thread_live_bytes();
        let list = RocList::of_strs(&["a".into(), "a string longer than a small one".into()]);
        assert_eq!(
            list.as_slice()[1].as_str(),
            "a string longer than a small one"
        );
        let pairs = RocList::from_vec(vec![RocPair {
            first: RocStr::new("location"),
            second: RocStr::new("https://example.com/a/long/enough/path"),
        }]);
        let bytes = RocList::from_bytes(b"hello");
        assert_eq!(bytes.as_slice(), b"hello");
        assert!(thread_live_bytes() > before);
        drop((list, pairs, bytes));
        assert_eq!(thread_live_bytes(), before);
    }

    #[test]
    fn thread_limit_tracks_live_budget_and_reclaims_on_drop() {
        // Without a limit, any allocation size checks OK.
        assert_eq!(check_thread_limit(1024 * 1024), Ok(()));

        with_thread_limit(Some(256), || {
            assert_eq!(check_thread_limit(256), Ok(()));
            assert_eq!(check_thread_limit(257), Err(256));

            let s = RocStr::new("a heap-allocated string longer than 23 bytes!");
            // Consumed ~61 bytes (45 bytes + 8 refcount + 8 prefix).
            assert_eq!(check_thread_limit(100), Ok(()));
            assert_eq!(check_thread_limit(240), Err(256));

            // Dropping reclaims the budget.
            drop(s);
            assert_eq!(check_thread_limit(256), Ok(()));
        });

        // Restored after scope exits.
        assert_eq!(check_thread_limit(1024 * 1024), Ok(()));
    }

    /// Over the cap, an allocation stops the process with a message: run in a child process
    /// (this test binary again, with only `over_limit_child`), which must exit with status 1.
    #[test]
    fn allocation_over_thread_limit_stops_the_process() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::over_limit_child", "--nocapture"])
            .env("AMBIT_ROC_ABI_OVER_LIMIT_CHILD", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("request exceeded memory limit (64 bytes)"),
            "{stderr}"
        );
    }

    #[test]
    fn over_limit_child() {
        if std::env::var_os("AMBIT_ROC_ABI_OVER_LIMIT_CHILD").is_none() {
            return;
        }
        with_thread_limit(Some(64), || {
            let _s = RocStr::new("a heap-allocated string that is longer than 64 bytes, so over");
        });
        unreachable!("the allocation over the limit returned");
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn range(&mut self, max: usize) -> usize {
            (self.next() as usize) % max
        }
        fn text(&mut self, max_len: usize) -> String {
            let alphabet = ["a", "z", "0", " ", "é", "€", "🦀", "\n"];
            let n = self.range(max_len + 1);
            let mut s = String::new();
            for _ in 0..n {
                s.push_str(alphabet[self.range(alphabet.len())]);
            }
            s
        }
    }

    #[test]
    fn fuzz_strings_and_nested_lists_roundtrip_without_leaks() {
        let mut rng = Rng(0x5eed_c0de_1234_5678);
        let before = thread_live_bytes();

        for _ in 0..500 {
            let s = rng.text(48);
            let rs = RocStr::new(&s);
            assert_eq!(rs.as_str(), s);
            assert_eq!(rs.is_small(), s.len() < size_of::<RocStr>());
            drop(rs);
            assert_eq!(thread_live_bytes(), before);

            let n_bytes = rng.range(65);
            let raw: Vec<u8> = (0..n_bytes).map(|_| rng.next() as u8).collect();
            let rl_bytes = RocList::from_bytes(&raw);
            assert_eq!(rl_bytes.as_slice(), raw.as_slice());
            drop(rl_bytes);
            assert_eq!(thread_live_bytes(), before);

            let n_strs = rng.range(16);
            let strs: Vec<String> = (0..n_strs).map(|_| rng.text(32)).collect();
            let rl_strs = RocList::of_strs(&strs);
            assert_eq!(rl_strs.as_slice().len(), strs.len());
            for (got, want) in rl_strs.as_slice().iter().zip(&strs) {
                assert_eq!(got.as_str(), want);
            }
            drop(rl_strs);
            assert_eq!(thread_live_bytes(), before);

            let n_outer = rng.range(6);
            let mut outer_want: Vec<Vec<String>> = Vec::with_capacity(n_outer);
            let mut outer_roc: Vec<RocList<RocStr>> = Vec::with_capacity(n_outer);
            for _ in 0..n_outer {
                let inner: Vec<String> = (0..rng.range(6)).map(|_| rng.text(30)).collect();
                outer_roc.push(RocList::of_strs(&inner));
                outer_want.push(inner);
            }
            let nested = RocList::from_vec(outer_roc);
            assert_eq!(nested.as_slice().len(), outer_want.len());
            for (got_row, want_row) in nested.as_slice().iter().zip(&outer_want) {
                assert_eq!(got_row.as_slice().len(), want_row.len());
                for (g, w) in got_row.as_slice().iter().zip(want_row) {
                    assert_eq!(g.as_str(), w);
                }
            }
            drop(nested);
            assert_eq!(thread_live_bytes(), before);
        }
    }

    #[test]
    fn fuzz_allocate_reallocate_deallocate_preserves_bytes_and_accounts_memory() {
        let mut rng = Rng(0xabcd_ef01_2345_6789);
        let alignments = [1usize, 2, 4, 8, 16, 32, 64];
        let before = thread_live_bytes();

        for _ in 0..300 {
            let align = alignments[rng.range(alignments.len())];
            let len1 = 1 + rng.range(256);
            let len2 = 1 + rng.range(512);
            let pattern: Vec<u8> = (0..len1).map(|_| rng.next() as u8).collect();
            unsafe {
                let p1 = allocate(len1, align);
                assert_eq!((p1 as usize) % align, 0);
                std::ptr::copy_nonoverlapping(pattern.as_ptr(), p1, len1);
                let p2 = reallocate(p1, len2, align);
                assert_eq!((p2 as usize) % align, 0);
                let kept = len1.min(len2);
                assert_eq!(std::slice::from_raw_parts(p2, kept), &pattern[..kept]);
                deallocate(p2, align);
            }
            assert_eq!(thread_live_bytes(), before);
        }
    }

    #[test]
    fn seamless_slices_free_underlying_allocations_and_elements() {
        let before = thread_live_bytes();

        // Seamless slice of a big RocStr.
        let full = RocStr::new("0123456789abcdefghijklmnopqrstuvwxyz");
        assert!(!full.is_small());
        let slice_str = RocStr {
            bytes: unsafe { full.bytes.add(5) },
            capacity_or_alloc_ptr: (full.bytes as usize) | SEAMLESS_SLICE_TAG,
            length: 10,
        };
        std::mem::forget(full);
        assert_eq!(slice_str.as_str(), "56789abcde");
        drop(slice_str);
        assert_eq!(thread_live_bytes(), before);

        // Seamless slice of a RocList<RocStr>: dropping it must drop all elements of the
        // underlying allocation (using the element count stored two words before `alloc_ptr`).
        let full_list = RocList::of_strs(&[
            "first string longer than 24 bytes!!".into(),
            "second string longer than 24 bytes!".into(),
            "third string longer than 24 bytes!!".into(),
        ]);
        let slice_list: RocList<RocStr> = RocList {
            bytes: unsafe { full_list.bytes.add(1) },
            length: 1,
            capacity_or_alloc_ptr: (full_list.bytes as usize) | SEAMLESS_SLICE_TAG,
            _elements: PhantomData,
        };
        std::mem::forget(full_list);
        assert_eq!(slice_list.as_slice().len(), 1);
        assert_eq!(
            slice_list.as_slice()[0].as_str(),
            "second string longer than 24 bytes!"
        );
        drop(slice_list);
        assert_eq!(thread_live_bytes(), before);
    }
}
