//! Pure-Rust in-memory relocatable object loader (Mach-O AArch64, ELF x86-64,
//! ELF AArch64) for JIT objects emitted by [`crate::lower::lower_to_jit_object`].
//!
//! Replaces LLVM ORC's `LLVMOrcLLJITAddObjectFile` for the `CUBECL_PLIRON_CLIF`
//! path so CubeCL/Burn CPU binaries do not need to link `tracel-llvm-bundler`
//! (~200 MB of static LLVM libraries) just to map and relocate `.o` bytes.

use object::{
    Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget, SectionIndex,
    SectionKind, SymbolSection, elf, macho,
};
use rustc_hash::FxHashMap;
use std::ffi::CString;
use std::ptr;

/// A relocatable object mapped into executable memory and ready to call.
///
/// The mapped memory is immutable after [`LoadedObject::load`] returns and is
/// unmapped when `LoadedObject` is dropped.
pub struct LoadedObject {
    /// Executable/read-only `mmap` base (`.text`, `.rodata`, GOT, veneers).
    rx_ptr: *mut u8,
    rx_len: usize,
    /// Optional separate RW `mmap` base for mutable `.data`/`.bss` sections
    /// when `MAP_JIT` (macOS) is used; on Linux writable sections sit on
    /// trailing RW pages inside `rx_ptr` so everything stays within ±2 GiB.
    rw_ptr: *mut u8,
    rw_len: usize,
    /// Exported/defined symbol name -> `(address, size)`.
    syms: FxHashMap<String, (usize, u64)>,
}

// SAFETY: Compiled code and read-only data are immutable after `load`; the
// mapping stays alive until `Drop`.
unsafe impl Send for LoadedObject {}
unsafe impl Sync for LoadedObject {}

impl Drop for LoadedObject {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            if !self.rx_ptr.is_null() && self.rx_len > 0 {
                libc::munmap(self.rx_ptr.cast(), self.rx_len);
            }
            if !self.rw_ptr.is_null() && self.rw_len > 0 {
                libc::munmap(self.rw_ptr.cast(), self.rw_len);
            }
        }
    }
}

impl LoadedObject {
    /// Parses, maps, relocates, and finalizes relocatable object `bytes`
    /// (ELF or Mach-O) in memory.
    pub fn load(bytes: &[u8]) -> Result<Self, String> {
        #[cfg(not(unix))]
        {
            let _ = bytes;
            return Err("jitload is currently supported on Unix targets only".into());
        }
        #[cfg(unix)]
        {
            load_unix(bytes)
        }
    }

    /// Runtime address of defined symbol `name` (handles Mach-O leading `_`).
    pub fn lookup(&self, name: &str) -> Option<usize> {
        self.syms
            .get(name)
            .or_else(|| {
                let mut u = String::with_capacity(name.len() + 1);
                u.push('_');
                u.push_str(name);
                self.syms.get(&u)
            })
            .map(|&(addr, _)| addr)
    }

    /// Byte size of defined symbol `name` (for `/tmp/perf-<pid>.map`).
    pub fn symbol_size(&self, name: &str) -> Option<u64> {
        self.syms
            .get(name)
            .or_else(|| {
                let mut u = String::with_capacity(name.len() + 1);
                u.push('_');
                u.push_str(name);
                self.syms.get(&u)
            })
            .and_then(|&(_, sz)| (sz > 0).then_some(sz))
    }
}

#[cfg(unix)]
fn page_size() -> usize {
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if ps > 0 { ps as usize } else { 4096 }
}

#[cfg(unix)]
fn align_up(v: usize, align: usize) -> usize {
    let a = align.max(1);
    debug_assert!(a.is_power_of_two());
    (v + a - 1) & !(a - 1)
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn pthread_jit_write_protect_np(enabled: libc::c_int);
    fn sys_icache_invalidate(start: *mut libc::c_void, len: libc::size_t);
}

#[cfg(target_os = "macos")]
struct MacJitWriteGuard;

#[cfg(target_os = "macos")]
impl MacJitWriteGuard {
    fn enter() -> Self {
        unsafe { pthread_jit_write_protect_np(0) };
        Self
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacJitWriteGuard {
    fn drop(&mut self) {
        unsafe { pthread_jit_write_protect_np(1) };
    }
}

#[cfg(all(unix, not(target_os = "macos"), target_arch = "aarch64"))]
unsafe extern "C" {
    fn __clear_cache(start: *mut libc::c_char, end: *mut libc::c_char);
}

#[cfg(unix)]
fn flush_icache(ptr: *mut u8, len: usize) {
    #[cfg(target_os = "macos")]
    unsafe {
        sys_icache_invalidate(ptr.cast(), len);
    }
    #[cfg(all(not(target_os = "macos"), target_arch = "aarch64"))]
    unsafe {
        __clear_cache(ptr.cast(), ptr.add(len).cast());
    }
    #[cfg(all(not(target_os = "macos"), not(target_arch = "aarch64")))]
    {
        let _ = (ptr, len);
    }
}

#[cfg(unix)]
fn is_alloc_section(kind: SectionKind, name: &str) -> bool {
    if name.starts_with("__eh_frame")
        || name.starts_with(".eh_frame")
        || name.starts_with(".note")
        || name.starts_with(".debug")
        || name.starts_with("__debug")
        || name.starts_with(".comment")
        || name == "__compact_unwind"
    {
        return false;
    }
    matches!(
        kind,
        SectionKind::Text
            | SectionKind::ReadOnlyData
            | SectionKind::ReadOnlyDataWithRel
            | SectionKind::ReadOnlyString
            | SectionKind::Data
            | SectionKind::UninitializedData
    )
}

#[cfg(unix)]
fn is_writable_section(kind: SectionKind) -> bool {
    matches!(kind, SectionKind::Data | SectionKind::UninitializedData)
}

/// Built-in fallback table for standard C/libm symbols so binaries linked
/// without `-rdynamic` (or static libm) still resolve JIT libcalls reliably.
#[cfg(unix)]
fn builtin_symbol(name: &str) -> Option<usize> {
    unsafe extern "C" {
        fn memcpy(dst: *mut libc::c_void, src: *const libc::c_void, n: libc::size_t)
            -> *mut libc::c_void;
        fn memmove(dst: *mut libc::c_void, src: *const libc::c_void, n: libc::size_t)
            -> *mut libc::c_void;
        fn memset(dst: *mut libc::c_void, c: libc::c_int, n: libc::size_t) -> *mut libc::c_void;
        fn memcmp(s1: *const libc::c_void, s2: *const libc::c_void, n: libc::size_t)
            -> libc::c_int;
        fn sinf(x: f32) -> f32;
        fn cosf(x: f32) -> f32;
        fn tanf(x: f32) -> f32;
        fn asinf(x: f32) -> f32;
        fn acosf(x: f32) -> f32;
        fn atanf(x: f32) -> f32;
        fn atan2f(y: f32, x: f32) -> f32;
        fn sinhf(x: f32) -> f32;
        fn coshf(x: f32) -> f32;
        fn tanhf(x: f32) -> f32;
        fn asinhf(x: f32) -> f32;
        fn acoshf(x: f32) -> f32;
        fn atanhf(x: f32) -> f32;
        fn expf(x: f32) -> f32;
        fn exp2f(x: f32) -> f32;
        fn expm1f(x: f32) -> f32;
        fn logf(x: f32) -> f32;
        fn log2f(x: f32) -> f32;
        fn log10f(x: f32) -> f32;
        fn log1pf(x: f32) -> f32;
        fn powf(x: f32, y: f32) -> f32;
        fn fmodf(x: f32, y: f32) -> f32;
        fn ldexpf(x: f32, exp: libc::c_int) -> f32;
        fn fmaf(x: f32, y: f32, z: f32) -> f32;
        fn floorf(x: f32) -> f32;
        fn ceilf(x: f32) -> f32;
        fn truncf(x: f32) -> f32;
        fn roundf(x: f32) -> f32;
        fn rintf(x: f32) -> f32;
        fn nearbyintf(x: f32) -> f32;
        fn erff(x: f32) -> f32;
        fn cbrtf(x: f32) -> f32;
        fn hypotf(x: f32, y: f32) -> f32;
        fn fabsf(x: f32) -> f32;
        fn sqrtf(x: f32) -> f32;
        fn copysignf(x: f32, y: f32) -> f32;
        fn fminf(x: f32, y: f32) -> f32;
        fn fmaxf(x: f32, y: f32) -> f32;
        fn sin(x: f64) -> f64;
        fn cos(x: f64) -> f64;
        fn tan(x: f64) -> f64;
        fn asin(x: f64) -> f64;
        fn acos(x: f64) -> f64;
        fn atan(x: f64) -> f64;
        fn atan2(y: f64, x: f64) -> f64;
        fn sinh(x: f64) -> f64;
        fn cosh(x: f64) -> f64;
        fn tanh(x: f64) -> f64;
        fn asinh(x: f64) -> f64;
        fn acosh(x: f64) -> f64;
        fn atanh(x: f64) -> f64;
        fn exp(x: f64) -> f64;
        fn exp2(x: f64) -> f64;
        fn expm1(x: f64) -> f64;
        fn log(x: f64) -> f64;
        fn log2(x: f64) -> f64;
        fn log10(x: f64) -> f64;
        fn log1p(x: f64) -> f64;
        fn pow(x: f64, y: f64) -> f64;
        fn fmod(x: f64, y: f64) -> f64;
        fn ldexp(x: f64, exp: libc::c_int) -> f64;
        fn fma(x: f64, y: f64, z: f64) -> f64;
        fn floor(x: f64) -> f64;
        fn ceil(x: f64) -> f64;
        fn trunc(x: f64) -> f64;
        fn round(x: f64) -> f64;
        fn rint(x: f64) -> f64;
        fn nearbyint(x: f64) -> f64;
        fn erf(x: f64) -> f64;
        fn cbrt(x: f64) -> f64;
        fn hypot(x: f64, y: f64) -> f64;
        fn fabs(x: f64) -> f64;
        fn sqrt(x: f64) -> f64;
        fn copysign(x: f64, y: f64) -> f64;
        fn fmin(x: f64, y: f64) -> f64;
        fn fmax(x: f64, y: f64) -> f64;
        fn abort() -> !;
    }
    let addr = match name {
        "memcpy" => memcpy as *const () as usize,
        "memmove" => memmove as *const () as usize,
        "memset" => memset as *const () as usize,
        "memcmp" | "bcmp" => memcmp as *const () as usize,
        "sinf" => sinf as *const () as usize,
        "cosf" => cosf as *const () as usize,
        "tanf" => tanf as *const () as usize,
        "asinf" => asinf as *const () as usize,
        "acosf" => acosf as *const () as usize,
        "atanf" => atanf as *const () as usize,
        "atan2f" => atan2f as *const () as usize,
        "sinhf" => sinhf as *const () as usize,
        "coshf" => coshf as *const () as usize,
        "tanhf" => tanhf as *const () as usize,
        "asinhf" => asinhf as *const () as usize,
        "acoshf" => acoshf as *const () as usize,
        "atanhf" => atanhf as *const () as usize,
        "expf" => expf as *const () as usize,
        "exp2f" => exp2f as *const () as usize,
        "expm1f" => expm1f as *const () as usize,
        "logf" => logf as *const () as usize,
        "log2f" => log2f as *const () as usize,
        "log10f" => log10f as *const () as usize,
        "log1pf" => log1pf as *const () as usize,
        "powf" => powf as *const () as usize,
        "fmodf" => fmodf as *const () as usize,
        "ldexpf" => ldexpf as *const () as usize,
        "fmaf" => fmaf as *const () as usize,
        "floorf" => floorf as *const () as usize,
        "ceilf" => ceilf as *const () as usize,
        "truncf" => truncf as *const () as usize,
        "roundf" => roundf as *const () as usize,
        "rintf" => rintf as *const () as usize,
        "nearbyintf" => nearbyintf as *const () as usize,
        "erff" => erff as *const () as usize,
        "cbrtf" => cbrtf as *const () as usize,
        "hypotf" => hypotf as *const () as usize,
        "fabsf" => fabsf as *const () as usize,
        "sqrtf" => sqrtf as *const () as usize,
        "copysignf" => copysignf as *const () as usize,
        "fminf" => fminf as *const () as usize,
        "fmaxf" => fmaxf as *const () as usize,
        "sin" => sin as *const () as usize,
        "cos" => cos as *const () as usize,
        "tan" => tan as *const () as usize,
        "asin" => asin as *const () as usize,
        "acos" => acos as *const () as usize,
        "atan" => atan as *const () as usize,
        "atan2" => atan2 as *const () as usize,
        "sinh" => sinh as *const () as usize,
        "cosh" => cosh as *const () as usize,
        "tanh" => tanh as *const () as usize,
        "asinh" => asinh as *const () as usize,
        "acosh" => acosh as *const () as usize,
        "atanh" => atanh as *const () as usize,
        "exp" => exp as *const () as usize,
        "exp2" => exp2 as *const () as usize,
        "expm1" => expm1 as *const () as usize,
        "log" => log as *const () as usize,
        "log2" => log2 as *const () as usize,
        "log10" => log10 as *const () as usize,
        "log1p" => log1p as *const () as usize,
        "pow" => pow as *const () as usize,
        "fmod" => fmod as *const () as usize,
        "ldexp" => ldexp as *const () as usize,
        "fma" => fma as *const () as usize,
        "floor" => floor as *const () as usize,
        "ceil" => ceil as *const () as usize,
        "trunc" => trunc as *const () as usize,
        "round" => round as *const () as usize,
        "rint" => rint as *const () as usize,
        "nearbyint" => nearbyint as *const () as usize,
        "erf" => erf as *const () as usize,
        "cbrt" => cbrt as *const () as usize,
        "hypot" => hypot as *const () as usize,
        "fabs" => fabs as *const () as usize,
        "sqrt" => sqrt as *const () as usize,
        "copysign" => copysign as *const () as usize,
        "fmin" => fmin as *const () as usize,
        "fmax" => fmax as *const () as usize,
        "abort" => abort as *const () as usize,
        _ => return None,
    };
    Some(addr)
}

#[cfg(unix)]
fn resolve_external(raw_name: &str, is_macho: bool) -> Result<usize, String> {
    let clean = if is_macho {
        raw_name.strip_prefix('_').unwrap_or(raw_name)
    } else {
        raw_name
    };
    if let Some(addr) = builtin_symbol(clean) {
        return Ok(addr);
    }
    let c = CString::new(clean).map_err(|_| format!("external symbol '{raw_name}' has NUL"))?;
    let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) };
    if !p.is_null() {
        return Ok(p as usize);
    }
    if is_macho && clean != raw_name {
        if let Ok(c2) = CString::new(raw_name) {
            let p2 = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c2.as_ptr()) };
            if !p2.is_null() {
                return Ok(p2 as usize);
            }
        }
    }
    Err(format!("unresolved external symbol '{raw_name}'"))
}

#[cfg(unix)]
fn is_got_reloc(arch: object::Architecture, flags: RelocationFlags) -> bool {
    match (arch, flags) {
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_GOT_LOAD_PAGE21 | macho::ARM64_RELOC_GOT_LOAD_PAGEOFF12,
                ..
            },
        )
        | (
            object::Architecture::X86_64,
            RelocationFlags::MachO {
                r_type: macho::X86_64_RELOC_GOT | macho::X86_64_RELOC_GOT_LOAD,
                ..
            },
        )
        | (
            object::Architecture::X86_64,
            RelocationFlags::Elf {
                r_type:
                    elf::R_X86_64_GOTPCREL | elf::R_X86_64_GOTPCRELX | elf::R_X86_64_REX_GOTPCRELX,
            },
        )
        | (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_ADR_GOT_PAGE | elf::R_AARCH64_LD64_GOT_LO12_NC,
            },
        ) => true,
        _ => false,
    }
}

#[cfg(unix)]
fn is_branch_reloc(arch: object::Architecture, flags: RelocationFlags) -> bool {
    match (arch, flags) {
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_BRANCH26,
                ..
            },
        )
        | (
            object::Architecture::X86_64,
            RelocationFlags::MachO {
                r_type: macho::X86_64_RELOC_BRANCH,
                ..
            },
        )
        | (
            object::Architecture::X86_64,
            RelocationFlags::Elf {
                r_type: elf::R_X86_64_PLT32 | elf::R_X86_64_PC32,
            },
        )
        | (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_CALL26 | elf::R_AARCH64_JUMP26,
            },
        ) => true,
        _ => false,
    }
}

#[cfg(unix)]
fn write_veneer(dst: *mut u8, target: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        // ldr x16, #8; br x16; .quad target
        ptr::write_unaligned(dst.cast::<u32>(), 0x5800_0050u32.to_le());
        ptr::write_unaligned(dst.add(4).cast::<u32>(), 0xd61f_0200u32.to_le());
        ptr::write_unaligned(dst.add(8).cast::<u64>(), (target as u64).to_le());
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        // jmp qword ptr [rip + 0]; .quad target; nop; nop
        let code: [u8; 6] = [0xff, 0x25, 0x00, 0x00, 0x00, 0x00];
        ptr::copy_nonoverlapping(code.as_ptr(), dst, 6);
        ptr::write_unaligned(dst.add(6).cast::<u64>(), (target as u64).to_le());
        *dst.add(14) = 0x90;
        *dst.add(15) = 0x90;
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let _ = (dst, target);
    }
}

#[cfg(unix)]
fn load_unix(bytes: &[u8]) -> Result<LoadedObject, String> {
    let obj = object::File::parse(bytes).map_err(|e| format!("parse object: {e}"))?;
    let arch = obj.architecture();
    let is_macho = obj.format() == object::BinaryFormat::MachO;
    let ps = page_size();

    // 1. Collect allocatable sections and scan relocations for GOT / veneer counts.
    let mut rx_secs: Vec<(SectionIndex, usize, usize, usize)> = Vec::new();
    let mut rw_secs: Vec<(SectionIndex, usize, usize, usize)> = Vec::new();
    let mut rx_cur = 0usize;
    let mut rw_cur = 0usize;

    for sec in obj.sections() {
        let name = sec.name().unwrap_or("");
        if !is_alloc_section(sec.kind(), name) {
            continue;
        }
        let align = (sec.align() as usize).max(16).next_power_of_two();
        let size = sec.size() as usize;
        if is_writable_section(sec.kind()) {
            rw_cur = align_up(rw_cur, align);
            rw_secs.push((sec.index(), rw_cur, size, align));
            rw_cur += size;
        } else {
            rx_cur = align_up(rx_cur, align);
            rx_secs.push((sec.index(), rx_cur, size, align));
            rx_cur += size;
        }
    }

    // Identify external symbols and any symbol needing a GOT slot or veneer stub.
    let mut got_syms: FxHashMap<object::SymbolIndex, usize> = FxHashMap::default();
    let mut veneer_syms: FxHashMap<object::SymbolIndex, usize> = FxHashMap::default();
    let mut ext_addrs: FxHashMap<object::SymbolIndex, usize> = FxHashMap::default();

    for sec in obj.sections() {
        let name = sec.name().unwrap_or("");
        if !is_alloc_section(sec.kind(), name) {
            continue;
        }
        for (_off, rel) in sec.relocations() {
            let RelocationTarget::Symbol(sym_idx) = rel.target() else {
                continue;
            };
            let sym = obj
                .symbol_by_index(sym_idx)
                .map_err(|e| format!("reloc symbol {sym_idx:?}: {e}"))?;
            let is_undef = sym.section() == SymbolSection::Undefined;
            if is_undef && !ext_addrs.contains_key(&sym_idx) {
                let sname = sym.name().map_err(|e| format!("sym name: {e}"))?;
                if sname != "_GLOBAL_OFFSET_TABLE_" {
                    let addr = resolve_external(sname, is_macho)?;
                    ext_addrs.insert(sym_idx, addr);
                }
            }
            if is_got_reloc(arch, rel.flags()) && !got_syms.contains_key(&sym_idx) {
                let slot = got_syms.len();
                got_syms.insert(sym_idx, slot);
            }
            if is_undef
                && is_branch_reloc(arch, rel.flags())
                && !veneer_syms.contains_key(&sym_idx)
            {
                let slot = veneer_syms.len();
                veneer_syms.insert(sym_idx, slot);
            }
        }
    }

    // Reserve veneer table (executable) + GOT table (read-only after init) inside rx region.
    let veneer_off = align_up(rx_cur, 16);
    rx_cur = veneer_off + veneer_syms.len() * 16;
    let got_off = align_up(rx_cur, 8);
    rx_cur = got_off + got_syms.len() * 8;
    let rx_pages_len = align_up(rx_cur.max(1), ps);

    // On Linux, place RW sections on trailing pages of the SAME mmap so
    // PC-relative relocations from .text to .data/.bss stay within ±2 GiB.
    // On macOS, `MAP_JIT` toggles the entire mapping RW<->RX, so put writable
    // sections in a separate anonymous RW mmap (only allocated if non-empty).
    #[cfg(target_os = "macos")]
    let (rx_ptr, rx_total, rw_ptr, rw_total, rw_base_in_rx) = {
        let rx_p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                rx_pages_len,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            )
        };
        if rx_p == libc::MAP_FAILED {
            return Err(format!("mmap MAP_JIT ({rx_pages_len} B) failed"));
        }
        let (rw_p, rw_len) = if rw_cur > 0 {
            let rwl = align_up(rw_cur, ps);
            let p = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    rwl,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                unsafe { libc::munmap(rx_p, rx_pages_len) };
                return Err(format!("mmap RW ({rwl} B) failed"));
            }
            (p.cast::<u8>(), rwl)
        } else {
            (ptr::null_mut(), 0)
        };
        (rx_p.cast::<u8>(), rx_pages_len, rw_p, rw_len, false)
    };
    #[cfg(not(target_os = "macos"))]
    let (rx_ptr, rx_total, rw_ptr, rw_total, rw_base_in_rx) = {
        let rw_len = if rw_cur > 0 { align_up(rw_cur, ps) } else { 0 };
        let total = rx_pages_len + rw_len;
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(format!("mmap ({total} B) failed"));
        }
        (p.cast::<u8>(), total, ptr::null_mut(), 0, true)
    };

    let mut loaded = LoadedObject {
        rx_ptr,
        rx_len: rx_total,
        rw_ptr,
        rw_len: rw_total,
        syms: FxHashMap::default(),
    };

    #[cfg(target_os = "macos")]
    let _jit_guard = MacJitWriteGuard::enter();

    // 2. Copy section contents and build section base address table.
    let mut sec_bases: FxHashMap<SectionIndex, usize> = FxHashMap::default();
    for &(idx, off, size, _) in &rx_secs {
        let dst = unsafe { rx_ptr.add(off) };
        let sec = obj.section_by_index(idx).map_err(|e| format!("sec: {e}"))?;
        if let Ok(data) = sec.data() {
            let n = data.len().min(size);
            unsafe { ptr::copy_nonoverlapping(data.as_ptr(), dst, n) };
        }
        sec_bases.insert(idx, dst as usize);
    }
    let rw_base_ptr = if rw_base_in_rx {
        unsafe { rx_ptr.add(rx_pages_len) }
    } else {
        rw_ptr
    };
    for &(idx, off, size, _) in &rw_secs {
        let dst = unsafe { rw_base_ptr.add(off) };
        let sec = obj.section_by_index(idx).map_err(|e| format!("sec: {e}"))?;
        if sec.kind() != SectionKind::UninitializedData {
            if let Ok(data) = sec.data() {
                let n = data.len().min(size);
                unsafe { ptr::copy_nonoverlapping(data.as_ptr(), dst, n) };
            }
        }
        sec_bases.insert(idx, dst as usize);
    }

    // 3. Populate symbol address map.
    let sym_addr = |sym_idx: object::SymbolIndex| -> Result<usize, String> {
        if let Some(&a) = ext_addrs.get(&sym_idx) {
            return Ok(a);
        }
        let sym = obj
            .symbol_by_index(sym_idx)
            .map_err(|e| format!("sym {sym_idx:?}: {e}"))?;
        match sym.section() {
            SymbolSection::Section(si) => {
                let base = sec_bases
                    .get(&si)
                    .ok_or_else(|| format!("symbol in unmapped section {si:?}"))?;
                Ok(base.wrapping_add(sym.address() as usize))
            }
            SymbolSection::Absolute => Ok(sym.address() as usize),
            SymbolSection::Undefined => {
                if sym.name() == Ok("_GLOBAL_OFFSET_TABLE_") {
                    Ok(rx_ptr as usize + got_off)
                } else {
                    Err(format!("unresolved symbol {:?}", sym.name()))
                }
            }
            other => Err(format!("unsupported symbol section {other:?}")),
        }
    };

    for sym in obj.symbols() {
        if let SymbolSection::Section(si) = sym.section() {
            if let (Some(&base), Ok(name)) = (sec_bases.get(&si), sym.name()) {
                if !name.is_empty() {
                    let addr = base.wrapping_add(sym.address() as usize);
                    loaded.syms.insert(name.to_string(), (addr, sym.size()));
                }
            }
        }
    }

    // 4. Populate GOT and branch veneer tables.
    for (&sym_idx, &slot) in &got_syms {
        let target = sym_addr(sym_idx)?;
        let slot_ptr = unsafe { rx_ptr.add(got_off + slot * 8) };
        unsafe { ptr::write_unaligned(slot_ptr.cast::<u64>(), (target as u64).to_le()) };
    }
    for (&sym_idx, &slot) in &veneer_syms {
        let target = sym_addr(sym_idx)?;
        let stub_ptr = unsafe { rx_ptr.add(veneer_off + slot * 16) };
        write_veneer(stub_ptr, target);
    }

    // 5. Apply relocations across all mapped sections.
    for sec in obj.sections() {
        let Some(&sec_base) = sec_bases.get(&sec.index()) else {
            continue;
        };
        for (off, rel) in sec.relocations() {
            let pc = sec_base + off as usize;
            let place = pc as *mut u8;
            let (target_addr, got_addr, veneer_addr) = match rel.target() {
                RelocationTarget::Symbol(sym_idx) => {
                    let a = sym_addr(sym_idx)?;
                    let g = got_syms
                        .get(&sym_idx)
                        .map(|&s| rx_ptr as usize + got_off + s * 8);
                    let v = veneer_syms
                        .get(&sym_idx)
                        .map(|&s| rx_ptr as usize + veneer_off + s * 16);
                    (a, g, v)
                }
                RelocationTarget::Section(si) => {
                    let a = *sec_bases
                        .get(&si)
                        .ok_or_else(|| format!("reloc to unmapped section {si:?}"))?;
                    (a, None, None)
                }
                other => return Err(format!("unsupported reloc target {other:?}")),
            };
            let addend = rel.addend();
            apply_reloc(
                arch,
                rel.flags(),
                rel.has_implicit_addend(),
                place,
                pc,
                target_addr,
                got_addr,
                veneer_addr,
                addend,
            )?;
        }
    }

    // 6. Finalize permissions (W^X) and flush instruction cache.
    #[cfg(target_os = "macos")]
    drop(_jit_guard);

    #[cfg(not(target_os = "macos"))]
    unsafe {
        if libc::mprotect(
            rx_ptr.cast(),
            rx_pages_len,
            libc::PROT_READ | libc::PROT_EXEC,
        ) != 0
        {
            return Err(format!("mprotect RX ({rx_pages_len} B) failed"));
        }
    }

    flush_icache(rx_ptr, rx_pages_len);
    Ok(loaded)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn apply_reloc(
    arch: object::Architecture,
    flags: RelocationFlags,
    implicit_addend: bool,
    place: *mut u8,
    pc: usize,
    target_addr: usize,
    got_addr: Option<usize>,
    veneer_addr: Option<usize>,
    addend: i64,
) -> Result<(), String> {
    let apply_a64_branch26 = |place: *mut u8, pc: usize, dest: usize| -> Result<(), String> {
        let delta = (dest as isize).wrapping_sub(pc as isize);
        if (delta & 3) != 0 || !(-(1 << 27)..(1 << 27)).contains(&delta) {
            return Err(format!("AArch64 branch26 out of range: {delta}"));
        }
        unsafe {
            let mut insn = u32::from_le(ptr::read_unaligned(place.cast::<u32>()));
            insn = (insn & !0x03ff_ffff) | (((delta >> 2) as u32) & 0x03ff_ffff);
            ptr::write_unaligned(place.cast::<u32>(), insn.to_le());
        }
        Ok(())
    };
    let apply_a64_page21 = |place: *mut u8, pc: usize, dest: usize| -> Result<(), String> {
        let dest_pg = (dest as i64) & !0xfff;
        let pc_pg = (pc as i64) & !0xfff;
        let pages = (dest_pg - pc_pg) >> 12;
        if !(-(1 << 20)..(1 << 20)).contains(&pages) {
            return Err(format!("AArch64 adrp page21 out of range: {pages}"));
        }
        let u = (pages as u32) & 0x1f_ffff;
        let immlo = u & 3;
        let immhi = (u >> 2) & 0x7ffff;
        unsafe {
            let mut insn = u32::from_le(ptr::read_unaligned(place.cast::<u32>()));
            insn = (insn & !((3 << 29) | (0x7ffff << 5))) | (immlo << 29) | (immhi << 5);
            ptr::write_unaligned(place.cast::<u32>(), insn.to_le());
        }
        Ok(())
    };
    let apply_a64_pageoff12 = |place: *mut u8, dest: usize, force_shift: Option<u32>| {
        unsafe {
            let mut insn = u32::from_le(ptr::read_unaligned(place.cast::<u32>()));
            let shift = force_shift.unwrap_or_else(|| {
                // `ldr`/`str` unsigned-offset: bits [29:24] == 111001 or 111101.
                if (insn & 0x3b00_0000) == 0x3900_0000 {
                    let size = (insn >> 30) & 3;
                    if size == 0 && (insn & 0x0480_0000) == 0x0480_0000 {
                        4 // 128-bit SIMD ldr/str q
                    } else {
                        size
                    }
                } else {
                    0 // `add`
                }
            });
            let imm12 = (((dest & 0xfff) as u32) >> shift) & 0xfff;
            insn = (insn & !(0xfff << 10)) | (imm12 << 10);
            ptr::write_unaligned(place.cast::<u32>(), insn.to_le());
        }
    };

    match (arch, flags) {
        // ---- Mach-O AArch64 ----
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_BRANCH26,
                ..
            },
        ) => {
            let dest = veneer_addr
                .unwrap_or_else(|| (target_addr as i64).wrapping_add(addend) as usize);
            apply_a64_branch26(place, pc, dest)
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_PAGE21,
                ..
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_page21(place, pc, dest)
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_PAGEOFF12,
                ..
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_pageoff12(place, dest, None);
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_GOT_LOAD_PAGE21,
                ..
            },
        ) => {
            let g = got_addr.ok_or("missing GOT slot for ARM64_RELOC_GOT_LOAD_PAGE21")?;
            apply_a64_page21(place, pc, g)
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_GOT_LOAD_PAGEOFF12,
                ..
            },
        ) => {
            let g = got_addr.ok_or("missing GOT slot for ARM64_RELOC_GOT_LOAD_PAGEOFF12")?;
            apply_a64_pageoff12(place, g, Some(3));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::MachO {
                r_type: macho::ARM64_RELOC_UNSIGNED,
                r_length,
                ..
            },
        ) => {
            let imp = if implicit_addend {
                unsafe {
                    if r_length == 3 {
                        u64::from_le(ptr::read_unaligned(place.cast::<u64>())) as i64
                    } else {
                        u32::from_le(ptr::read_unaligned(place.cast::<u32>())) as i32 as i64
                    }
                }
            } else {
                0
            };
            let val = (target_addr as i64)
                .wrapping_add(addend)
                .wrapping_add(imp) as u64;
            unsafe {
                if r_length == 3 {
                    ptr::write_unaligned(place.cast::<u64>(), val.to_le());
                } else {
                    ptr::write_unaligned(place.cast::<u32>(), (val as u32).to_le());
                }
            }
            Ok(())
        }

        // ---- ELF x86-64 ----
        (
            object::Architecture::X86_64,
            RelocationFlags::Elf {
                r_type: elf::R_X86_64_PC32 | elf::R_X86_64_PLT32,
            },
        ) => {
            let raw_delta = (target_addr as i64)
                .wrapping_add(addend)
                .wrapping_sub(pc as i64);
            let delta = if i32::try_from(raw_delta).is_ok() {
                raw_delta
            } else if let Some(v) = veneer_addr {
                (v as i64).wrapping_add(addend).wrapping_sub(pc as i64)
            } else {
                return Err(format!("x86-64 PC32/PLT32 out of range: {raw_delta}"));
            };
            let d32 = i32::try_from(delta)
                .map_err(|_| format!("x86-64 PC32/PLT32 veneer out of range: {delta}"))?;
            unsafe { ptr::write_unaligned(place.cast::<i32>(), d32.to_le()) };
            Ok(())
        }
        (
            object::Architecture::X86_64,
            RelocationFlags::Elf {
                r_type:
                    elf::R_X86_64_GOTPCREL | elf::R_X86_64_GOTPCRELX | elf::R_X86_64_REX_GOTPCRELX,
            },
        ) => {
            let g = got_addr.ok_or("missing GOT slot for R_X86_64_GOTPCREL*")?;
            let delta = (g as i64).wrapping_add(addend).wrapping_sub(pc as i64);
            let d32 = i32::try_from(delta)
                .map_err(|_| format!("x86-64 GOTPCREL out of range: {delta}"))?;
            unsafe { ptr::write_unaligned(place.cast::<i32>(), d32.to_le()) };
            Ok(())
        }
        (
            object::Architecture::X86_64,
            RelocationFlags::Elf {
                r_type: elf::R_X86_64_64,
            },
        ) => {
            let val = (target_addr as i64).wrapping_add(addend) as u64;
            unsafe { ptr::write_unaligned(place.cast::<u64>(), val.to_le()) };
            Ok(())
        }
        (
            object::Architecture::X86_64,
            RelocationFlags::Elf {
                r_type: elf::R_X86_64_32,
            },
        ) => {
            let val = (target_addr as i64).wrapping_add(addend) as u64;
            let v32 = u32::try_from(val).map_err(|_| format!("R_X86_64_32 overflow: {val:#x}"))?;
            unsafe { ptr::write_unaligned(place.cast::<u32>(), v32.to_le()) };
            Ok(())
        }
        (
            object::Architecture::X86_64,
            RelocationFlags::Elf {
                r_type: elf::R_X86_64_32S,
            },
        ) => {
            let val = (target_addr as i64).wrapping_add(addend);
            let v32 = i32::try_from(val).map_err(|_| format!("R_X86_64_32S overflow: {val:#x}"))?;
            unsafe { ptr::write_unaligned(place.cast::<i32>(), v32.to_le()) };
            Ok(())
        }

        // ---- ELF AArch64 ----
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_CALL26 | elf::R_AARCH64_JUMP26,
            },
        ) => {
            let dest = veneer_addr
                .unwrap_or_else(|| (target_addr as i64).wrapping_add(addend) as usize);
            apply_a64_branch26(place, pc, dest)
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_ADR_PREL_PG_HI21,
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_page21(place, pc, dest)
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_ADD_ABS_LO12_NC,
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_pageoff12(place, dest, Some(0));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_LDST8_ABS_LO12_NC,
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_pageoff12(place, dest, Some(0));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_LDST16_ABS_LO12_NC,
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_pageoff12(place, dest, Some(1));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_LDST32_ABS_LO12_NC,
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_pageoff12(place, dest, Some(2));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_LDST64_ABS_LO12_NC,
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_pageoff12(place, dest, Some(3));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_LDST128_ABS_LO12_NC,
            },
        ) => {
            let dest = (target_addr as i64).wrapping_add(addend) as usize;
            apply_a64_pageoff12(place, dest, Some(4));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_ADR_GOT_PAGE,
            },
        ) => {
            let g = got_addr.ok_or("missing GOT slot for R_AARCH64_ADR_GOT_PAGE")?;
            apply_a64_page21(place, pc, g)
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_LD64_GOT_LO12_NC,
            },
        ) => {
            let g = got_addr.ok_or("missing GOT slot for R_AARCH64_LD64_GOT_LO12_NC")?;
            apply_a64_pageoff12(place, g, Some(3));
            Ok(())
        }
        (
            object::Architecture::Aarch64,
            RelocationFlags::Elf {
                r_type: elf::R_AARCH64_ABS64,
            },
        ) => {
            let val = (target_addr as i64).wrapping_add(addend) as u64;
            unsafe { ptr::write_unaligned(place.cast::<u64>(), val.to_le()) };
            Ok(())
        }

        other => Err(format!("unsupported relocation {other:?} at {pc:#x}")),
    }
}
