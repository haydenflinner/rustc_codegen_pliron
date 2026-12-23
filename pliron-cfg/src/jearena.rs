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
//! decay set to `PLIRON_JEARENA_DECAY` ms (default 100 since 2026-12-23,
//! with [`purge_epoch`]; `=0` purges at once),
//! and each backend thread (CGU workers, the phase-(B) fn pool) binds to
//! one of them round-robin. rustc's own threads keep their arenas and
//! their decay. Placement never reaches output (docs/determinism.md R6).
//!
//! A no-op when the host has no `mallctl` (a rustc built without
//! jemalloc, Windows) or when a `mallctl` call fails. On **Linux** rustc's
//! jemalloc has no prefix (it is `malloc`, reads `MALLOC_CONF`) and
//! `mallctl` is in the executable's static symbol table only, so `dlsym`
//! cannot find it: [`find_mallctl`] reads `/proc/self/exe`'s `.symtab`
//! instead (`elf_mallctl`), and trusts the result only if the same table's
//! `malloc`, moved by the same load bias, is the `malloc` `dlsym` returns
//! (docs/history/2026-12-21-compile-mem-fix.md, "Linux x86-64").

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
    let mut p = unsafe { dlsym(default, c"_rjem_mallctl".as_ptr()) };
    #[cfg(target_os = "linux")]
    if p.is_null() && !crate::env_is("PLIRON_JEELF", "0") {
        // SAFETY: as above, for the global `malloc`.
        let malloc = unsafe { dlsym(default, c"malloc".as_ptr()) } as usize;
        if let Some(a) = elf_mallctl(malloc) {
            p = a as *mut c_void;
        }
    }
    (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, Mallctl>(p) })
}

/// Linux: rustc's unprefixed jemalloc keeps `mallctl` out of the dynamic
/// symbol table. Find it in `/proc/self/exe`'s static `.symtab` (64-bit
/// little-endian ELF only), and accept it only when that table also
/// defines `malloc` and the global `malloc` (`dlsym`, the executable's
/// exported one) is that `malloc` moved by the executable's load bias
/// (`AT_PHDR` less `PT_PHDR`'s address): then both symbols are this
/// process's jemalloc in the mapped executable. Anything else (a stripped
/// binary, a `malloc` from libc, a header that does not parse) is `None`.
/// `PLIRON_JEELF=0` skips it.
#[cfg(target_os = "linux")]
fn elf_mallctl(malloc: usize) -> Option<usize> {
    use std::io::{Read, Seek, SeekFrom};
    if malloc == 0 {
        return None;
    }
    let mut f = std::fs::File::open("/proc/self/exe").ok()?;
    let mut read_at = |off: u64, len: usize| -> Option<Vec<u8>> {
        if len > 64 << 20 {
            return None;
        }
        let mut b = vec![0u8; len];
        f.seek(SeekFrom::Start(off)).ok()?;
        f.read_exact(&mut b).ok()?;
        Some(b)
    };
    let u16_at = |b: &[u8], o: usize| Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |b: &[u8], o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?));
    let u64_at = |b: &[u8], o: usize| Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?));
    let eh = read_at(0, 64)?;
    // ELFCLASS64, ELFDATA2LSB.
    if eh.get(0..4)? != b"\x7fELF" || eh[4] != 2 || eh[5] != 1 {
        return None;
    }
    let (shoff, shentsize, shnum) = (u64_at(&eh, 0x28)?, u16_at(&eh, 0x3a)? as usize, u16_at(&eh, 0x3c)? as usize);
    if shentsize < 64 || shnum == 0 {
        return None;
    }
    let sh = read_at(shoff, shentsize * shnum)?;
    let sec = |i: usize| {
        let o = i * shentsize;
        // (sh_type, sh_offset, sh_size, sh_link, sh_entsize)
        Some((u32_at(&sh, o + 4)?, u64_at(&sh, o + 0x18)?, u64_at(&sh, o + 0x20)?, u32_at(&sh, o + 0x28)?, u64_at(&sh, o + 0x38)?))
    };
    // SHT_SYMTAB = 2; its sh_link is the string table.
    let (_, symoff, symsize, link, entsize) = (0..shnum).filter_map(sec).find(|s| s.0 == 2)?;
    if entsize < 24 || link as usize >= shnum {
        return None;
    }
    let (_, stroff, strsize, _, _) = sec(link as usize)?;
    let syms = read_at(symoff, symsize as usize)?;
    let strs = read_at(stroff, strsize as usize)?;
    let name = |o: usize| {
        let s = strs.get(o..)?;
        s.get(..s.iter().position(|&c| c == 0)?)
    };
    let (mut v_mallctl, mut v_malloc) = (None, None);
    for e in syms.chunks_exact(entsize as usize) {
        // STT_FUNC = 2, defined (st_shndx != SHN_UNDEF).
        if e[4] & 0xf != 2 || u16_at(e, 6)? == 0 {
            continue;
        }
        let value = u64_at(e, 8)? as usize;
        match name(u32_at(e, 0)? as usize) {
            Some(b"mallctl") => v_mallctl = Some(value),
            Some(b"malloc") => v_malloc = Some(value),
            _ => {}
        }
    }
    let (ctl, m) = (v_mallctl?, v_malloc?);
    // The executable's load bias, from where the kernel mapped its program
    // headers (`AT_PHDR`) less their address in the file (`PT_PHDR`).
    unsafe extern "C" {
        fn getauxval(t: std::ffi::c_ulong) -> std::ffi::c_ulong;
    }
    // SAFETY: getauxval reads the auxiliary vector; AT_PHDR = 3.
    let at_phdr = unsafe { getauxval(3) } as usize;
    let (phoff, phentsize, phnum) = (u64_at(&eh, 0x20)?, u16_at(&eh, 0x36)? as usize, u16_at(&eh, 0x38)? as usize);
    if phentsize < 56 {
        return None;
    }
    let ph = read_at(phoff, phentsize * phnum)?;
    // PT_PHDR = 6; p_vaddr at 0x10.
    let phdr_vaddr = (0..phnum)
        .find(|&i| u32_at(&ph, i * phentsize) == Some(6))
        .and_then(|i| u64_at(&ph, i * phentsize + 0x10))?;
    let bias = at_phdr.checked_sub(phdr_vaddr as usize)?;
    // The global `malloc` must be this table's: then `mallctl` is the
    // same jemalloc's, at the same bias.
    (bias.checked_add(m)? == malloc).then(|| bias + ctl)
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

/// `PLIRON_JEARENA_EPOCH` (default on since 2026-12-23, `=0` off): purge
/// the calling thread's arena after each function job (`lower::run_job`)
/// and each CGU-pool stage job. With the arenas' decay at 100 ms
/// (`PLIRON_JEARENA_DECAY`), freed pages are reused within a job and the
/// pages a job leaves are returned before the next one
/// (docs/history/2026-12-23-decay-flip.md). With `PLIRON_JEARENA_DECAY=-1`
/// it is the bound on what per-function table reuse can save
/// (docs/history/2026-12-23-table-reuse.md).
pub fn purge_epoch() {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| crate::env_is("PLIRON_JEARENA_EPOCH", "1")) {
        return;
    }
    let (Some(ctl), Some(ind)) = (mallctl(), thread_arena()) else {
        return;
    };
    let name = format!("arena.{ind}.purge\0");
    // SAFETY: `arena.<i>.purge` takes no old or new value.
    unsafe { ctl(name.as_ptr().cast(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0) };
}

/// `PLIRON_JEPURGE=1|2` (opt-in, measured in
/// docs/history/2026-12-21-compile-mem-fix.md): return every jemalloc arena's
/// freed pages to the kernel when a CGU's pliron `Context` dies. `JEARENA`
/// only covers allocations made on backend threads; a CGU's `Context` is
/// built on rustc's main thread (`define`), so its buffers come from that
/// thread's arena, which keeps freed pages dirty for 10 s, past the end of
/// most compiles. `=1` purges when a CGU is done (`doneB`), `=2` also when
/// `PLIRON_LOWERFREE` drops the `Context` after lowering's phase (A).
/// `point` is 1 for `doneB`, 2 for the `LOWERFREE` drop.
pub fn purge_at(point: u32) {
    static MODE: OnceLock<u32> = OnceLock::new();
    let mode = *MODE.get_or_init(|| {
        crate::env_get("PLIRON_JEPURGE").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    if mode == 0 || point > mode {
        return;
    }
    purge_all();
}

/// Purge the dirty and muzzy pages of every arena (`arena.<ALL>.purge`).
pub fn purge_all() {
    let Some(ctl) = mallctl() else {
        return;
    };
    // MALLCTL_ARENAS_ALL = 4096.
    // SAFETY: `arena.<i>.purge` takes no old or new value.
    unsafe {
        ctl(c"arena.4096.purge".as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0)
    };
}

/// `PLIRON_JEDECAY=1` (`=0` off; docs/history/2026-12-21-compile-mem-fix.md):
/// when codegen starts, set the dirty and muzzy decay of every existing
/// arena, and the default of arenas created later, to `PLIRON_JEDECAY_MS`
/// (default 0: purge freed pages at once). A CGU's `Context` is built on
/// rustc's main thread, outside `JEARENA`'s arenas, and its freed buffers
/// otherwise stay dirty for 10 s, past the end of most compiles. Unlike
/// `_RJEM_MALLOC_CONF` it leaves rustc's frontend before codegen alone.
/// Setting `PLIRON_JEDECAY_MS` alone also turns it on.
pub fn codegen_start() {
    let ms_set = crate::env_get("PLIRON_JEDECAY_MS");
    if crate::env_is("PLIRON_JEDECAY", "0") || !(crate::env_is("PLIRON_JEDECAY", "1") || ms_set.is_some()) {
        return;
    }
    let ms: isize = ms_set.and_then(|v| v.parse().ok()).unwrap_or(0);
    let Some(ctl) = mallctl() else {
        return;
    };
    let mut n: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    // SAFETY: `arenas.narenas` reads an `unsigned`.
    if unsafe { ctl(c"arenas.narenas".as_ptr(), (&raw mut n).cast(), &mut len, std::ptr::null_mut(), 0) } != 0 {
        return;
    }
    let set = |name: String| {
        let mut d = ms;
        // SAFETY: the decay knobs take an `ssize_t`; an uninitialized
        // arena fails the call, which is ignored.
        unsafe {
            ctl(name.as_ptr().cast(), std::ptr::null_mut(), std::ptr::null_mut(), (&raw mut d).cast(), std::mem::size_of::<isize>())
        };
    };
    for k in ["dirty_decay_ms", "muzzy_decay_ms"] {
        for i in 0..n {
            set(format!("arena.{i}.{k}\0"));
        }
        set(format!("arenas.{k}\0"));
    }
}
