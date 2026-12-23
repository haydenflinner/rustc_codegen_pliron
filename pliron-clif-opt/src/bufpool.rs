//! A per-thread pool of large, empty `Vec` buffers that passes reuse
//! within one function's pipeline.
//!
//! The CLIF passes build dense per-function tables (`EMap`/`ESet` slot
//! vectors, sized by the function's entity count) and drop them at the
//! end of the pass or round. In rustc, the backend's jemalloc arenas
//! purge freed extents at once (`PLIRON_JEARENA_DECAY=0`). A block
//! larger than the thread cache (32 KiB) therefore gives its pages back
//! to the kernel when it is freed, and the next table of the same
//! function faults them in again: on ripgrep's `rg` crate that was most of
//! the backend's 2.4M minor faults
//! (`docs/history/2026-12-23-table-reuse.md`).
//!
//! [`give`] keeps a dropped buffer's allocation (length 0, nothing in it)
//! and [`take`] hands it to the next table of the same element layout.
//! [`release`] frees everything at the end of each function's pipeline
//! (`pipeline::run_pipeline`), so the pool never holds memory past the
//! function that freed it, and never more than [`MAX_BYTES`] at once.
//! Only blocks of at least [`MIN_BYTES`] are pooled: smaller ones stay in
//! jemalloc's thread cache anyway.
//!
//! The pool changes where memory comes from, never what a table holds: a
//! buffer is handed out with length 0, so its old contents can never be
//! read. `PLIRON_BUFPOOL=0` turns it off.

use std::alloc::Layout;
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;

/// Blocks under this size are not pooled (jemalloc's default
/// `tcache_max` is 32 KiB).
pub const MIN_BYTES: usize = 32 << 10;
/// The most the pool of one thread holds by default
/// (`PLIRON_BUFPOOL_MB` sets it).
pub const MAX_BYTES: usize = 64 << 20;
/// The most buffers the pool of one thread holds.
const MAX_BUFS: usize = 32;

struct Buf {
    ptr: NonNull<u8>,
    bytes: usize,
    align: usize,
}

struct Pool {
    bufs: Vec<Buf>,
    bytes: usize,
}

impl Pool {
    fn free_all(&mut self) {
        for b in self.bufs.drain(..) {
            // SAFETY: `b` came from a `Vec` whose allocation had exactly
            // this size and alignment (`give`), and nothing else owns it.
            unsafe {
                std::alloc::dealloc(
                    b.ptr.as_ptr(),
                    Layout::from_size_align_unchecked(b.bytes, b.align),
                )
            };
        }
        self.bytes = 0;
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.free_all();
    }
}

thread_local! {
    static POOL: RefCell<Pool> = const { RefCell::new(Pool { bufs: Vec::new(), bytes: 0 }) };
    /// 0 unread, 1 on, 2 off.
    static ON: Cell<u8> = const { Cell::new(0) };
    static CAP: Cell<usize> = const { Cell::new(MAX_BYTES) };
}

#[inline]
fn on() -> bool {
    ON.with(|c| match c.get() {
        0 => {
            // Process-fixed and output-neutral: read once per thread, not
            // through the stepcache's read windows.
            let v = !pliron_cfg::env_is("PLIRON_BUFPOOL", "0");
            c.set(if v { 1 } else { 2 });
            if let Some(mb) = pliron_cfg::env_get("PLIRON_BUFPOOL_MB").and_then(|v| v.parse::<usize>().ok()) {
                CAP.with(|k| k.set(mb << 20));
            }
            v
        }
        x => x == 1,
    })
}

/// An empty `Vec<T>` with capacity for at least `min` elements, reusing a
/// pooled allocation when one fits. A request under [`MIN_BYTES`] gets
/// a plain `Vec::with_capacity(min)`.
pub fn take<T>(min: usize) -> Vec<T> {
    let size = std::mem::size_of::<T>();
    let align = std::mem::align_of::<T>();
    if size == 0 || min.saturating_mul(size) < MIN_BYTES || !on() {
        return Vec::with_capacity(min);
    }
    let want = min * size;
    let hit = POOL
        .try_with(|p| {
            let mut p = p.borrow_mut();
            // The smallest buffer that holds `min` elements and whose size
            // is a whole number of `T`s (the allocation's layout must be
            // exactly `cap * size_of::<T>()` to hand it to a `Vec<T>`).
            let mut best: Option<usize> = None;
            for (i, b) in p.bufs.iter().enumerate() {
                if b.align == align
                    && b.bytes >= want
                    && b.bytes % size == 0
                    && best.is_none_or(|j| p.bufs[j].bytes > b.bytes)
                {
                    best = Some(i);
                }
            }
            best.map(|i| {
                let b = p.bufs.swap_remove(i);
                p.bytes -= b.bytes;
                b
            })
        })
        .ok()
        .flatten();
    match hit {
        // SAFETY: `b` was allocated by the global allocator with layout
        // `(b.bytes, b.align)`; `align == align_of::<T>()` and
        // `b.bytes == cap * size_of::<T>()`, so the `Vec` owns exactly
        // that allocation. Length 0: no element is read.
        Some(b) => unsafe { Vec::from_raw_parts(b.ptr.as_ptr().cast::<T>(), 0, b.bytes / size) },
        None => Vec::with_capacity(min),
    }
}

/// Return `v`'s allocation to the pool (its elements are dropped first).
/// Small buffers, and buffers past the pool's limits, are freed as usual.
pub fn give<T>(mut v: Vec<T>) {
    let size = std::mem::size_of::<T>();
    let bytes = v.capacity().saturating_mul(size);
    if size == 0 || bytes < MIN_BYTES || !on() {
        return;
    }
    v.clear();
    let align = std::mem::align_of::<T>();
    let mut v = std::mem::ManuallyDrop::new(v);
    let ptr = v.as_mut_ptr().cast::<u8>();
    let kept = POOL
        .try_with(|p| {
            let mut p = p.borrow_mut();
            if p.bufs.len() >= MAX_BUFS || p.bytes + bytes > CAP.with(|k| k.get()) {
                return false;
            }
            p.bytes += bytes;
            // SAFETY: a `Vec` with non-zero capacity and size has a
            // non-null pointer.
            p.bufs.push(Buf { ptr: unsafe { NonNull::new_unchecked(ptr) }, bytes, align });
            true
        })
        .unwrap_or(false);
    if !kept {
        // SAFETY: rebuild the `Vec` we took apart (same pointer, length 0,
        // same capacity) so it frees its allocation.
        drop(unsafe { Vec::from_raw_parts(ptr.cast::<T>(), 0, v.capacity()) });
    }
}

/// Free every pooled buffer of this thread (end of a function's pipeline).
pub fn release() {
    let _ = POOL.try_with(|p| p.borrow_mut().free_all());
}

/// Bytes the pool of this thread holds now (tests, reporting).
pub fn held_bytes() -> usize {
    POOL.try_with(|p| p.borrow().bytes).unwrap_or(0)
}

/// Make room in `v` for at least `need` elements. A buffer of at least
/// [`MIN_BYTES`] comes from the pool when one fits (the elements move
/// over and the old buffer goes back to the pool); otherwise this is
/// `Vec::reserve`.
#[inline]
pub fn reserve<T>(v: &mut Vec<T>, need: usize) {
    if need <= v.capacity() {
        return;
    }
    let size = std::mem::size_of::<T>();
    if size == 0 || need.saturating_mul(size) < MIN_BYTES || !on() {
        v.reserve(need - v.len());
        return;
    }
    grow(v, need);
}

#[cold]
fn grow<T>(v: &mut Vec<T>, need: usize) {
    let mut n = take::<T>(need.max(v.capacity().saturating_mul(2)));
    n.append(v);
    give(std::mem::replace(v, n));
}
