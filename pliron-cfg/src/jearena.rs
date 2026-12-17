//! `PLIRON_JEARENA` (default on; `=0` off): backend-owned jemalloc arenas
//! with immediate purging.
//!
//! rustc links jemalloc (exported as `_rjem_mallctl`), whose default
//! arenas keep freed pages dirty for 10 s (`dirty_decay_ms`) and then
//! muzzy for another 10 s. A pliron compile frees most of what it
//! allocates within the same second (DEADFREE'd inliner copies, pass
//! scratch, each CGU's whole `Context`), and every thread has its own
//! arena, so a page one CGU worker freed is not reused by another and
//! stays resident until the process exits: on syn, jemalloc decay is
//! ~30% of the peak (docs/history/2026-10-27-memory2.md).
//!
//! With the flag, the first backend thread to call [`bind_thread`]
//! creates `PLIRON_JEARENA_N` (default 4) arenas with dirty and muzzy
//! decay set to `PLIRON_JEARENA_DECAY` ms (default 0: purge at once),
//! and each backend thread (CGU workers, the phase-(B) fn pool) binds to
//! one of them round-robin. rustc's own threads keep their arenas and
//! their decay. Placement never reaches output (docs/determinism.md R6).
//!
//! A no-op when the host has no `_rjem_mallctl` (a rustc built without
//! jemalloc, Windows) or when a `mallctl` call fails.

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

type Mallctl =
    unsafe extern "C" fn(*const c_char, *mut c_void, *mut usize, *mut c_void, usize) -> c_int;

#[cfg(unix)]
fn find_mallctl() -> Option<Mallctl> {
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    // RTLD_DEFAULT: the global symbol scope (rustc's executable included).
    #[cfg(target_os = "macos")]
    let default = -2isize as *mut c_void;
    #[cfg(not(target_os = "macos"))]
    let default = std::ptr::null_mut();
    // SAFETY: dlsym with a NUL-terminated name; a non-null result for
    // this name is jemalloc's `mallctl`, whose signature `Mallctl` is.
    let p = unsafe { dlsym(default, c"_rjem_mallctl".as_ptr()) };
    (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, Mallctl>(p) })
}

#[cfg(not(unix))]
fn find_mallctl() -> Option<Mallctl> {
    None
}

fn mallctl() -> Option<Mallctl> {
    static F: OnceLock<Option<Mallctl>> = OnceLock::new();
    *F.get_or_init(find_mallctl)
}

/// The backend's arenas: empty when the flag is off or setup failed.
fn arenas() -> &'static [u32] {
    static A: OnceLock<Vec<u32>> = OnceLock::new();
    A.get_or_init(|| {
        if !crate::env_is("PLIRON_JEARENA", "1") {
            return Vec::new();
        }
        let Some(ctl) = mallctl() else {
            // Hosts whose jemalloc is statically linked with hidden
            // symbols (nix rustc) can't be arena-bound: the flag silently
            // did nothing until now — surface it once through tracing.
            tracing::warn!(
                target: "pliron::mem",
                "PLIRON_JEARENA on but no mallctl symbol — backend arenas inert on this host"
            );
            return Vec::new();
        };
        let n = crate::env_get("PLIRON_JEARENA_N")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 64);
        let decay: isize = crate::env_get("PLIRON_JEARENA_DECAY")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let mut ind: u32 = 0;
            let mut len = std::mem::size_of::<u32>();
            // SAFETY: `arenas.create` writes an `unsigned` arena index;
            // a null new value selects the default extent hooks.
            let r = unsafe {
                ctl(
                    c"arenas.create".as_ptr(),
                    (&raw mut ind).cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if r != 0 {
                break;
            }
            for k in ["dirty_decay_ms", "muzzy_decay_ms"] {
                let name = format!("arena.{ind}.{k}\0");
                let mut d = decay;
                // SAFETY: both knobs take an `ssize_t`.
                unsafe {
                    ctl(
                        name.as_ptr().cast(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        (&raw mut d).cast(),
                        std::mem::size_of::<isize>(),
                    )
                };
            }
            out.push(ind);
        }
        out
    })
}

thread_local! {
    static BOUND: Cell<bool> = const { Cell::new(false) };
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn next_arena() -> Option<u32> {
    let a = arenas();
    (!a.is_empty()).then(|| a[NEXT.fetch_add(1, Ordering::Relaxed) % a.len()])
}

fn set_thread_arena(mut ind: u32) -> bool {
    let Some(ctl) = mallctl() else {
        return false;
    };
    // SAFETY: `thread.arena` takes an `unsigned` arena index.
    unsafe {
        ctl(
            c"thread.arena".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            (&raw mut ind).cast(),
            std::mem::size_of::<u32>(),
        ) == 0
    }
}

/// Bind the calling backend thread to one of the backend arenas (once per
/// thread; cheap to call on every job). No-op with the flag off.
pub fn bind_thread() {
    if BOUND.with(|b| b.replace(true)) {
        return;
    }
    let Some(ind) = next_arena() else {
        return;
    };
    set_thread_arena(ind);
}

/// A temporary backend-arena binding, for a long-lived thread that runs one
/// backend unit and must then resume its caller's allocation behavior (the
/// rustc main thread helping the CGU pool). The previous arena is restored on
/// drop, including when the unit panics into a `catch_unwind`.
pub struct ScopedArena {
    prev: u32,
}

impl Drop for ScopedArena {
    fn drop(&mut self) {
        set_thread_arena(self.prev);
    }
}

/// Bind the calling thread to a backend arena until the returned guard drops.
/// `None` when jemalloc/the arenas are unavailable or the current arena cannot
/// be read (in which case no rebinding is attempted).
pub fn bind_scoped() -> Option<ScopedArena> {
    let ind = next_arena()?;
    let prev = thread_arena()?;
    set_thread_arena(ind).then_some(ScopedArena { prev })
}

/// The calling thread's current arena index, for tests and diagnostics.
pub fn thread_arena() -> Option<u32> {
    let ctl = mallctl()?;
    let mut ind: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    // SAFETY: reading `thread.arena` writes an `unsigned`.
    let r = unsafe {
        ctl(
            c"thread.arena".as_ptr(),
            (&raw mut ind).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0).then_some(ind)
}

/// Total *live* malloc'd bytes — jemalloc `stats.allocated`, or glibc
/// `mallinfo2().uordblks` when there's no jemalloc (nix rustc). Unlike
/// RSS this ignores free-list/decay lag. `None` when neither exists —
/// which includes hosts whose jemalloc is statically linked with hidden
/// symbols (nix rustc): `mallinfo2` then reports ~0 because almost no
/// allocation goes through glibc malloc, and a tiny uordblks is the
/// signature of "not the allocator in use", not of a small live set.
pub fn allocated_bytes() -> Option<u64> {
    if let Some(v) = je_allocated() {
        return Some(v);
    }
    let v = mallinfo2_uordblks()?;
    // glibc fallback sanity floor: a compiler process's real uordblks is
    // never under 16 MiB, so treat that as "glibc malloc is unused".
    (v >= 16 << 20).then_some(v)
}

fn je_allocated() -> Option<u64> {
    let ctl = mallctl()?;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `epoch` read+write bumps the stats epoch so `stats.*`
    // reads below see current counters.
    let mut e: u64 = 0;
    unsafe {
        ctl(
            c"epoch".as_ptr(),
            (&raw mut e).cast(),
            &mut len,
            (&raw mut e).cast(),
            len,
        )
    };
    let mut v: u64 = 0;
    let r = unsafe {
        ctl(
            c"stats.allocated".as_ptr(),
            (&raw mut v).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0).then_some(v)
}

#[cfg(target_os = "linux")]
fn mallinfo2_uordblks() -> Option<u64> {
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    type Mallinfo2 = unsafe extern "C" fn() -> [u64; 10];
    static F: OnceLock<Option<Mallinfo2>> = OnceLock::new();
    (*F.get_or_init(|| {
        let p = unsafe { dlsym(std::ptr::null_mut(), c"mallinfo2".as_ptr()) };
        // SAFETY: mallinfo2 returns a struct of ten size_t fields —
        // layout-compatible with [u64; 10] on LP64.
        (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, Mallinfo2>(p) })
    }))
    // uordblks is field 7: total allocated space.
    .map(|f| unsafe { f() }[7])
}

#[cfg(not(target_os = "linux"))]
fn mallinfo2_uordblks() -> Option<u64> {
    None
}
