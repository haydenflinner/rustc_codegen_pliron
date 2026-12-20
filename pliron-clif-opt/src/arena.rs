//! Per-worker bump arena implementing the stabilized `core::alloc::Allocator`
//! trait (`PLIRON_ARENA=1`, default-off spike).
//!
//! `Vec<T, BumpRef<'_>>` and `Box<T, BumpRef<'_>>` use the stabilized
//! `core::alloc::Allocator` directly (verified on `rustc 1.101.0-nightly`,
//! no `#![feature(...)]`). `std::collections::HashMap::new_in` still sits
//! behind `#![feature(allocator_ext)]` (#163177), so `ArenaMap`/`ArenaSet`
//! wrap `hashbrown 0.17` via `allocator_api2::alloc::Allocator`, forwarding
//! directly to the exact same bump slab.
//!
//! Between functions/CGU jobs, `reset()` rewinds the cursor to 0 and keeps
//! the first chunk (`PLIRON_ARENA_KEEP_MB`, default 4 MiB) so hot pages
//! recycle without hitting the host allocator or spreading dirty pages.

use std::alloc::{AllocError, Allocator, Global, Layout};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use rustc_hash::FxBuildHasher;

const INIT_CHUNK: usize = 256 * 1024;
const MAX_CHUNK: usize = 16 * 1024 * 1024;

struct Chunk {
    ptr: NonNull<u8>,
    cap: usize,
}

impl Chunk {
    fn new(cap: usize) -> Result<Self, AllocError> {
        let layout = Layout::from_size_align(cap, 16).map_err(|_| AllocError)?;
        let ptr = Global.allocate(layout)?.cast::<u8>();
        Ok(Self { ptr, cap })
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        // SAFETY: `ptr` was allocated from `Global` with `(cap, 16)`.
        unsafe {
            let layout = Layout::from_size_align_unchecked(self.cap, 16);
            Global.deallocate(self.ptr, layout);
        }
    }
}

pub struct BumpArena {
    chunks: RefCell<Vec<Chunk>>,
    cur: Cell<usize>,
    pos: Cell<usize>,
    last_ptr: Cell<usize>,
    last_len: Cell<usize>,
    bytes_bumped: Cell<u64>,
    peak_bytes: Cell<u64>,
    cur_bytes: Cell<u64>,
    allocs: Cell<u64>,
    resets: Cell<u64>,
    depth: Cell<usize>,
    enabled: bool,
}

pub static TOTAL_BUMPED: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_ALLOCS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_RESETS: AtomicU64 = AtomicU64::new(0);
pub static MAX_PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn enabled() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::config::env_is("PLIRON_ARENA", "1"));
    *ON
}

#[inline]
fn stats_on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| crate::config::env_is("PLIRON_ARENA_STATS", "1"));
    *ON
}

fn keep_cap() -> usize {
    static CAP: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        crate::config::config()
            .get("PLIRON_ARENA_KEEP_MB")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(4)
            << 20
    });
    *CAP
}

impl BumpArena {
    pub fn new(enabled: bool) -> Self {
        Self {
            chunks: RefCell::new(Vec::new()),
            cur: Cell::new(0),
            pos: Cell::new(0),
            last_ptr: Cell::new(0),
            last_len: Cell::new(0),
            bytes_bumped: Cell::new(0),
            peak_bytes: Cell::new(0),
            cur_bytes: Cell::new(0),
            allocs: Cell::new(0),
            resets: Cell::new(0),
            depth: Cell::new(0),
            enabled,
        }
    }

    #[inline]
    fn align_up(x: usize, a: usize) -> Option<usize> {
        let mask = a.checked_sub(1)?;
        x.checked_add(mask).map(|v| v & !mask)
    }

    fn alloc_raw(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if !self.enabled {
            return Global.allocate(layout);
        }
        let size = layout.size();
        let align = layout.align().max(1);
        if size == 0 {
            let p = NonNull::new(align as *mut u8).ok_or(AllocError)?;
            return Ok(NonNull::slice_from_raw_parts(p, 0));
        }
        let mut chunks = self.chunks.borrow_mut();
        if chunks.is_empty() {
            let cap = size.saturating_add(align).max(INIT_CHUNK);
            chunks.push(Chunk::new(cap)?);
            self.cur.set(0);
            self.pos.set(0);
        }
        let mut ci = self.cur.get();
        let mut pos = self.pos.get();
        // Try current chunk, then any retained chunks, else allocate a new one.
        let (ptr, cap) = loop {
            let ch = &chunks[ci];
            let base = ch.ptr.as_ptr() as usize;
            let start = Self::align_up(base + pos, align).ok_or(AllocError)?;
            let end = start.checked_add(size).ok_or(AllocError)?;
            if end <= base + ch.cap {
                let new_pos = end - base;
                self.cur.set(ci);
                self.pos.set(new_pos);
                self.last_ptr.set(start);
                self.last_len.set(size);
                break (NonNull::new(start as *mut u8).ok_or(AllocError)?, size);
            }
            if ci + 1 < chunks.len() {
                ci += 1;
                pos = 0;
                continue;
            }
            let next_cap = (ch.cap.saturating_mul(2))
                .clamp(INIT_CHUNK, MAX_CHUNK)
                .max(size.saturating_add(align));
            chunks.push(Chunk::new(next_cap)?);
            ci = chunks.len() - 1;
            pos = 0;
        };
        let nb = self.cur_bytes.get() + cap as u64;
        self.cur_bytes.set(nb);
        self.bytes_bumped.set(self.bytes_bumped.get() + cap as u64);
        self.allocs.set(self.allocs.get() + 1);
        if nb > self.peak_bytes.get() {
            self.peak_bytes.set(nb);
        }
        Ok(NonNull::slice_from_raw_parts(ptr, cap))
    }

    /// Rewind cursor to 0, recycling hot pages in the retained chunks.
    pub fn reset(&self) {
        if !self.enabled {
            return;
        }
        let mut chunks = self.chunks.borrow_mut();
        let keep = keep_cap();
        let mut kept = 0usize;
        let mut nkeep = 0usize;
        for ch in chunks.iter() {
            if nkeep == 0 || kept + ch.cap <= keep {
                kept += ch.cap;
                nkeep += 1;
            } else {
                break;
            }
        }
        chunks.truncate(nkeep);
        self.cur.set(0);
        self.pos.set(0);
        self.last_ptr.set(0);
        self.last_len.set(0);
        if stats_on() {
            let peak = self.peak_bytes.get() as usize;
            MAX_PEAK_BYTES.fetch_max(peak, Ordering::Relaxed);
            TOTAL_BUMPED.fetch_add(self.bytes_bumped.get(), Ordering::Relaxed);
            TOTAL_ALLOCS.fetch_add(self.allocs.get(), Ordering::Relaxed);
            let nr = TOTAL_RESETS.fetch_add(1, Ordering::Relaxed) + 1;
            self.bytes_bumped.set(0);
            self.allocs.set(0);
            if nr % 256 == 0 {
                tracing::info!(
                    target: "pliron::arena",
                    "arena: resets={} allocs={} bumped={:.1}MiB max_peak={:.2}MiB",
                    nr,
                    TOTAL_ALLOCS.load(Ordering::Relaxed),
                    TOTAL_BUMPED.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
                    MAX_PEAK_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
                );
            }
        }
        self.cur_bytes.set(0);
        self.resets.set(self.resets.get() + 1);
    }

    /// Fast in-place grow when `ptr` is the most recent allocation in `cur`.
    unsafe fn grow_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if !self.enabled {
            return unsafe { Global.grow(ptr, old_layout, new_layout) };
        }
        let paddr = ptr.as_ptr() as usize;
        if old_layout.size() > 0
            && paddr == self.last_ptr.get()
            && paddr % new_layout.align() == 0
        {
            let chunks = self.chunks.borrow();
            let ch = &chunks[self.cur.get()];
            let base = ch.ptr.as_ptr() as usize;
            let new_end = paddr.checked_add(new_layout.size()).ok_or(AllocError)?;
            if new_end <= base + ch.cap {
                let delta = new_layout.size().saturating_sub(self.last_len.get());
                self.pos.set(new_end - base);
                self.last_len.set(new_layout.size());
                let nb = self.cur_bytes.get() + delta as u64;
                self.cur_bytes.set(nb);
                self.bytes_bumped.set(self.bytes_bumped.get() + delta as u64);
                if nb > self.peak_bytes.get() {
                    self.peak_bytes.set(nb);
                }
                return Ok(NonNull::slice_from_raw_parts(ptr, new_layout.size()));
            }
        }
        let new_ptr = self.alloc_raw(new_layout)?;
        if old_layout.size() > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    ptr.as_ptr(),
                    new_ptr.as_ptr() as *mut u8,
                    old_layout.size(),
                );
            }
        }
        Ok(new_ptr)
    }

    pub fn as_ref(&self) -> BumpRef<'_> {
        BumpRef(self)
    }

    pub fn peak_bytes(&self) -> u64 {
        self.peak_bytes.get()
    }

    pub fn bytes_bumped(&self) -> u64 {
        self.bytes_bumped.get()
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.borrow().len()
    }
}

/// Lightweight handle implementing both `core::alloc::Allocator` (stably)
/// and `allocator_api2::alloc::Allocator` (for `hashbrown`).
#[derive(Clone, Copy)]
pub struct BumpRef<'a>(pub &'a BumpArena);

unsafe impl Allocator for BumpRef<'_> {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.0.alloc_raw(layout)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if !self.0.enabled {
            unsafe { Global.deallocate(ptr, layout) };
        }
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.0.grow_raw(ptr, old_layout, new_layout) }
    }
}

unsafe impl allocator_api2::alloc::Allocator for BumpRef<'_> {
    #[inline]
    fn allocate(
        &self,
        layout: Layout,
    ) -> Result<NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        self.0
            .alloc_raw(layout)
            .map_err(|_| allocator_api2::alloc::AllocError)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if !self.0.enabled {
            unsafe { Global.deallocate(ptr, layout) };
        }
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        unsafe { self.0.grow_raw(ptr, old_layout, new_layout) }
            .map_err(|_| allocator_api2::alloc::AllocError)
    }
}

pub type ArenaVec<'a, T> = Vec<T, BumpRef<'a>>;
pub type ArenaMap<'a, K, V> = hashbrown::HashMap<K, V, FxBuildHasher, BumpRef<'a>>;
pub type ArenaSet<'a, K> = hashbrown::HashSet<K, FxBuildHasher, BumpRef<'a>>;

#[inline]
pub fn map_in<'a, K, V>(a: BumpRef<'a>) -> ArenaMap<'a, K, V> {
    hashbrown::HashMap::with_hasher_in(FxBuildHasher, a)
}

#[inline]
pub fn map_with_capacity_in<'a, K, V>(cap: usize, a: BumpRef<'a>) -> ArenaMap<'a, K, V> {
    hashbrown::HashMap::with_capacity_and_hasher_in(cap, FxBuildHasher, a)
}

#[inline]
pub fn set_in<'a, K>(a: BumpRef<'a>) -> ArenaSet<'a, K> {
    hashbrown::HashSet::with_hasher_in(FxBuildHasher, a)
}

#[inline]
pub fn set_with_capacity_in<'a, K>(cap: usize, a: BumpRef<'a>) -> ArenaSet<'a, K> {
    hashbrown::HashSet::with_capacity_and_hasher_in(cap, FxBuildHasher, a)
}

#[inline]
pub fn vec_in<'a, T>(a: BumpRef<'a>) -> ArenaVec<'a, T> {
    Vec::new_in(a)
}

#[inline]
pub fn vec_with_capacity_in<'a, T>(cap: usize, a: BumpRef<'a>) -> ArenaVec<'a, T> {
    Vec::with_capacity_in(cap, a)
}

thread_local! {
    static TLS_ARENA: BumpArena = BumpArena::new(enabled());
}

struct ScopeGuard<'a>(&'a BumpArena);

impl Drop for ScopeGuard<'_> {
    fn drop(&mut self) {
        let d = self.0.depth.get() - 1;
        self.0.depth.set(d);
        if d == 0 {
            self.0.reset();
        }
    }
}

/// Borrow the current worker thread's scratch arena for the duration of `f`.
#[inline]
pub fn with_tls<R>(f: impl FnOnce(BumpRef<'_>) -> R) -> R {
    TLS_ARENA.with(|a| f(a.as_ref()))
}

/// Borrow the current worker thread's scratch arena and reset it when the
/// outermost `with_tls_scope` returns (or unwinds).
///
/// Do not call `with_tls` outside a scope and retain values across a nested
/// `with_tls_scope`; pass entry points use `with_tls_scope` and helpers take
/// `BumpRef<'a>`.
#[inline]
pub fn with_tls_scope<R>(f: impl FnOnce(BumpRef<'_>) -> R) -> R {
    TLS_ARENA.with(|a| {
        a.depth.set(a.depth.get() + 1);
        let _guard = ScopeGuard(a);
        f(a.as_ref())
    })
}

/// Reset the current worker thread's scratch arena (call between functions/CGUs).
#[inline]
pub fn reset_tls() {
    TLS_ARENA.with(|a| {
        if a.depth.get() == 0 {
            a.reset();
        }
    });
}

/// One-line summary when `PLIRON_ARENA_STATS=1`.
pub fn stats_summary() -> Option<String> {
    if !stats_on() {
        return None;
    }
    Some(format!(
        "arena: resets={} allocs={} bumped={:.1}MiB max_peak={:.2}MiB",
        TOTAL_RESETS.load(Ordering::Relaxed),
        TOTAL_ALLOCS.load(Ordering::Relaxed),
        TOTAL_BUMPED.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
        MAX_PEAK_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_allocator_vec_box_hashbrown_and_reset() {
        let a = BumpArena::new(true);
        let r = a.as_ref();

        let mut v: ArenaVec<'_, u64> = vec_in(r);
        for i in 0..2048u64 {
            v.push(i * 3);
        }
        assert_eq!(v[2047], 2047 * 3);

        let b = Box::new_in([42u32; 16], r);
        assert_eq!(b[15], 42);

        let mut m: ArenaMap<'_, u64, u64> = map_in(r);
        for i in 0..512u64 {
            m.insert(i, i ^ 0x5a5a);
        }
        assert_eq!(m.get(&255), Some(&(255 ^ 0x5a5a)));

        let mut s: ArenaSet<'_, u32> = set_in(r);
        s.insert(7);
        s.insert(9);
        assert!(s.contains(&7) && !s.contains(&8));

        let peak1 = a.peak_bytes();
        let chunks1 = a.chunk_count();
        assert!(peak1 > 0 && chunks1 == 1);

        drop(s);
        drop(m);
        drop(b);
        drop(v);
        a.reset();

        // Second cycle reuses the exact same slab with zero new chunks.
        let mut v2: ArenaVec<'_, u64> = vec_in(a.as_ref());
        for i in 0..2048u64 {
            v2.push(i);
        }
        assert_eq!(a.chunk_count(), 1);
        assert!(a.peak_bytes() >= peak1);
    }

    #[test]
    fn disabled_mode_delegates_to_global() {
        let a = BumpArena::new(false);
        let mut v: ArenaVec<'_, u32> = vec_in(a.as_ref());
        for i in 0..100 {
            v.push(i);
        }
        let mut m: ArenaMap<'_, u32, u32> = map_in(a.as_ref());
        m.insert(1, 2);
        assert_eq!(m.get(&1), Some(&2));
        assert_eq!(a.chunk_count(), 0);
        assert_eq!(a.bytes_bumped(), 0);
    }
}
