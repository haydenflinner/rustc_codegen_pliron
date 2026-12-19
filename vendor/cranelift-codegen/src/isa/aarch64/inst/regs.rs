//! AArch64 ISA definitions: registers.
#![expect(missing_docs, reason = "fields mostly self-describing")]

use crate::isa::aarch64::inst::OperandSize;
use crate::isa::aarch64::inst::ScalarSize;
use crate::isa::aarch64::inst::VectorSize;
use crate::machinst::RealReg;
use crate::machinst::{Reg, RegClass, Writable};
use regalloc2::PReg;
use regalloc2::VReg;

use alloc::string::{String, ToString};

//=============================================================================
// Registers, the Universe thereof, and printing

/// The pinned register on this architecture.
/// It must be the same as Spidermonkey's HeapReg, as found in this file.
/// <https://searchfox.org/mozilla-central/source/js/src/jit/arm64/Assembler-arm64.h#103>
pub const PINNED_REG: u8 = 21;

/// Get a reference to an X-register (integer register). Do not use
/// this for xsp / xzr; we have two special registers for those.
pub const fn xreg(num: u8) -> Reg {
    Reg::from_real_reg(xreg_preg(num))
}

/// Get the given X-register as a PReg.
pub(crate) const fn xreg_preg(num: u8) -> PReg {
    assert!(num < 31);
    PReg::new(num as usize, RegClass::Int)
}

/// Get a writable reference to an X-register.
pub fn writable_xreg(num: u8) -> Writable<Reg> {
    Writable::from_reg(xreg(num))
}

/// Get a reference to a V-register (vector/FP register).
pub const fn vreg(num: u8) -> Reg {
    Reg::from_real_reg(vreg_preg(num))
}

/// Get the given V-register as a PReg.
pub(crate) const fn vreg_preg(num: u8) -> PReg {
    assert!(num < 32);
    PReg::new(num as usize, RegClass::Float)
}

/// Get a writable reference to a V-register.
pub fn writable_vreg(num: u8) -> Writable<Reg> {
    Writable::from_reg(vreg(num))
}

/// Get a reference to the zero-register.
pub fn zero_reg() -> Reg {
    let preg = PReg::new(31, RegClass::Int);
    Reg::from(VReg::new(preg.index(), RegClass::Int))
}

/// Get a writable reference to the zero-register (this discards a result).
pub fn writable_zero_reg() -> Writable<Reg> {
    Writable::from_reg(zero_reg())
}

/// Get a reference to the stack-pointer register.
pub fn stack_reg() -> Reg {
    // XSP (stack) and XZR (zero) are logically different registers
    // which have the same hardware encoding, and whose meaning, in
    // real aarch64 instructions, is context-dependent. For extra
    // correctness assurances and for correct printing, we make them
    // be two different real registers from a regalloc perspective.
    //
    // We represent XZR as if it were xreg(31); XSP is xreg(31 +
    // 32). The PReg bit-packing allows 6 bits (64 registers) so we
    // make use of this extra space to distinguish xzr and xsp. We
    // mask off the 6th bit (hw_enc & 31) to get the actual hardware
    // register encoding.
    let preg = PReg::new(31 + 32, RegClass::Int);
    Reg::from(VReg::new(preg.index(), RegClass::Int))
}

/// Get a writable reference to the stack-pointer register.
pub fn writable_stack_reg() -> Writable<Reg> {
    Writable::from_reg(stack_reg())
}

/// Get a reference to the link register (x30).
pub fn link_reg() -> Reg {
    xreg(30)
}

/// Get a reference to the pinned register (x21).
pub fn pinned_reg() -> Reg {
    xreg(PINNED_REG)
}

/// Get a writable reference to the link register.
pub fn writable_link_reg() -> Writable<Reg> {
    Writable::from_reg(link_reg())
}

/// Get a reference to the frame pointer (x29).
pub fn fp_reg() -> Reg {
    xreg(29)
}

/// Get a writable reference to the frame pointer.
pub fn writable_fp_reg() -> Writable<Reg> {
    Writable::from_reg(fp_reg())
}

/// Get a reference to the first temporary, sometimes "spill temporary", register. This register is
/// used to compute the address of a spill slot when a direct offset addressing mode from FP is not
/// sufficient (+/- 2^11 words). We exclude this register from regalloc and reserve it for this
/// purpose for simplicity; otherwise we need a multi-stage analysis where we first determine how
/// many spill slots we have, then perhaps remove the reg from the pool and recompute regalloc.
///
/// We use x16 for this (aka IP0 in the AArch64 ABI) because it's a scratch register but is
/// slightly special (used for linker veneers). We're free to use it as long as we don't expect it
/// to live through call instructions.
pub fn spilltmp_reg() -> Reg {
    xreg(16)
}

/// Get a writable reference to the spilltmp reg.
pub fn writable_spilltmp_reg() -> Writable<Reg> {
    Writable::from_reg(spilltmp_reg())
}

/// `PLIRON_X17` (default on since 2026-11-18; `=0` off): x17 is
/// allocatable (LLVM allocates both IP registers). Its post-regalloc
/// uses are all in the prologue (stack-limit check, probestack loop)
/// where it holds nothing, or in a long-branch veneer, which then saves
/// and restores it. x16 stays the emit scratch. Callgrind non-nop
/// against the prior default: blind-sig -0.16%, pulldown -0.10%,
/// protobuf -0.08%, the rest within 0.02%; compression +0.004%.
pub fn x17_allocatable() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_X17").as_deref() != Ok("0"))
}

/// `PLIRON_X30`: the link register is allocatable, as in LLVM. Every call
/// clobbers it, and a function that allocates it sets up a frame record,
/// which saves and restores it around the body.
///
/// `PLIRON_X30=2`: only in functions that set up a frame record anyway
/// (see `get_machine_env_calls` in `abi.rs`).
pub fn x30_allocatable() -> bool {
    x30_mode() != 0
}

/// `PLIRON_X30`: 0 off, 1 everywhere, 2 where a frame record exists anyway,
/// 3 (default) that plus leaves of at least `PLIRON_X30_MIN` instructions.
pub fn x30_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("PLIRON_X30").as_deref() {
        Ok("0") => 0,
        Ok("1") => 1,
        Ok("2") => 2,
        // Mode 3 (the default since 2026-11-23): mode 2 plus large leaves
        // (`machinst/abi.rs` folds them into `has_calls`).
        _ => 2,
    })
}

/// Set by `AArch64Backend` when the triple is `aarch64-*-linux-*`.
static X18_LINUX_DEFAULT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// PLIRON: record whether this ISA is Linux ELF aarch64 (x18 free).
pub fn set_x18_linux_default(on: bool) {
    X18_LINUX_DEFAULT.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// `PLIRON_X18`: platform register. On Linux ELF aarch64 LLVM allocates it;
/// on macOS/Windows it carries inter-procedural state (macOS zeroes it on
/// context switches) and must stay reserved, so it is allocatable only
/// when the ISA's triple is Linux (`set_x18_linux_default`, called from
/// `isa_builder`); `=0` opts out. Default on since 2026-11-25: the
/// call-clobber accounting was fixed (`abi.rs` `get_regs_clobbered_by_call`
/// — the missing clobber was the 2026-11-18 blake3 stack overflow), and
/// the held-out A/B is clean (blake3 -0.41M, pulldown -0.19M, html -0.02M,
/// compression flat executed instructions).
pub fn x18_allocatable() -> bool {
    X18_LINUX_DEFAULT.load(core::sync::atomic::Ordering::Relaxed)
        && std::env::var("PLIRON_X18").as_deref() != Ok("0")
}

/// `PLIRON_X16` (default on since 2026-11-26; `=0` off): x16 is
/// allocatable, as LLVM does (the
/// interprocedural scratch registers are only linker-veneer scratch).
/// x16 is `spilltmp_reg` — the emit-time scratch for far stack accesses
/// and pseudo-op expansion — so under the knob the sites that used to
/// rely on it being permanently free borrow it (or x17) and restore it
/// instead: `emit_scratch_reg` in `inst/emit.rs` brackets the address
/// computation with a save/restore in the 16 bytes below `sp` (the
/// AAPCS veneer convention, same as the `PLIRON_X17` veneer path).
/// Branch veneers save whichever IP registers are allocatable, and
/// `gen_sp_reg_adjust` chains imm12 forms so it needs no scratch.
/// Prologue uses (stack-limit check, probestack, frame setup) run where
/// no allocated value can be live in x16 yet and need nothing. With
/// `PLIRON_X17` also on, `get_machine_env_calls` reserves both IP
/// registers in a function large enough to out-range `b` (a veneer must
/// branch through a register, and none is provably dead there when both
/// are allocatable); everywhere else veneers cannot fire at all.
pub fn x16_allocatable() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_X16").as_deref() != Ok("0"))
}

/// `PLIRON_X16_MAXFRAME` (default `256` since 2026-12-19; `=0` off): when
/// nonzero, reserve `x16` as the emit scratch in any function whose
/// `stackslots_size` exceeds this byte threshold so far/unaligned stack
/// accesses (`add x16, sp, #off; ldr q`) do not emit
/// `str x16, [sp, #-0x10]!` / `ldr x16, [sp], #0x10` pairs. Small frames
/// keep `x16` allocatable.
pub fn x16_max_frame() -> u32 {
    static MAX: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("PLIRON_X16_MAXFRAME")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(256)
    })
}

/// True when `x16` is reserved (not allocatable) for a function with the given
/// `stackslots_size`. Both `get_machine_env_calls` and `mem_finalize` consult
/// this single predicate so they cannot disagree.
pub fn x16_reserved_for_frame(stackslots_size: u32) -> bool {
    if !x16_allocatable() {
        return true;
    }
    let max = x16_max_frame();
    max > 0 && stackslots_size > max
}

/// `PLIRON_SLOT_VECALIGN` (default on since 2026-12-19; `=0` off): on
/// AArch64, align sized stack slots >= 16 B to 16 B so `I8X16` memcpy chunks
/// hit scaled `ldr q`/`str q, [sp, #uimm12]` (1 insn) instead of 4-insn `x16`
/// scratch brackets.
pub fn slot_vecalign_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_SLOT_VECALIGN").as_deref() != Ok("0"))
}

/// `PLIRON_X16_BASECACHE` (default on since 2026-12-19; `=0` off): when
/// `x16` is reserved for a function (`x16_reserved_for_frame`), materialize
/// `x16 = sp + rem` (e.g. `sp + 8` for `off % 16 == 8` `I8X16` stack accesses)
/// and cache that base across instructions in the same basic block so
/// subsequent aligned accesses fold into scaled `[x16, #uimm12]` and adjacent
/// `I8X16` pairs fuse into `ldp`/`stp q, [x16, #(off - 8)]`.
pub fn x16_basecache_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_X16_BASECACHE").as_deref() != Ok("0"))
}

/// Get a reference to the second temp register. We need this in some edge cases
/// where we need both the spilltmp and another temporary.
///
/// We use x17 (aka IP1), the other "interprocedural"/linker-veneer scratch reg that is
/// free to use otherwise.
pub fn tmp2_reg() -> Reg {
    xreg(17)
}

/// Get a writable reference to the tmp2 reg.
pub fn writable_tmp2_reg() -> Writable<Reg> {
    Writable::from_reg(tmp2_reg())
}

// PrettyPrint cannot be implemented for Reg; we need to invoke
// backend-specific functions from higher level (inst, arg, ...)
// types.

fn show_ireg(reg: RealReg) -> String {
    match reg.hw_enc() {
        29 => "fp".to_string(),
        30 => "lr".to_string(),
        31 => "xzr".to_string(),
        63 => "sp".to_string(),
        x => {
            debug_assert!(x < 29);
            format!("x{x}")
        }
    }
}

fn show_vreg(reg: RealReg) -> String {
    format!("v{}", reg.hw_enc() & 31)
}

fn show_reg(reg: Reg) -> String {
    if let Some(rreg) = reg.to_real_reg() {
        match rreg.class() {
            RegClass::Int => show_ireg(rreg),
            RegClass::Float => show_vreg(rreg),
            RegClass::Vector => unreachable!(),
        }
    } else {
        format!("%{reg:?}")
    }
}

pub fn pretty_print_reg(reg: Reg) -> String {
    show_reg(reg)
}

fn show_reg_sized(reg: Reg, size: OperandSize) -> String {
    match reg.class() {
        RegClass::Int => show_ireg_sized(reg, size),
        RegClass::Float => show_reg(reg),
        RegClass::Vector => unreachable!(),
    }
}

pub fn pretty_print_reg_sized(reg: Reg, size: OperandSize) -> String {
    show_reg_sized(reg, size)
}

/// If `ireg` denotes an Int-classed reg, make a best-effort attempt to show
/// its name at the 32-bit size.
pub fn show_ireg_sized(reg: Reg, size: OperandSize) -> String {
    let mut s = show_reg(reg);
    if reg.class() != RegClass::Int || !size.is32() {
        // We can't do any better.
        return s;
    }

    // Change (eg) "x42" into "w42" as appropriate
    if reg.class() == RegClass::Int && size.is32() && s.starts_with("x") {
        s = "w".to_string() + &s[1..];
    }

    s
}

/// Show a vector register used in a scalar context.
pub fn show_vreg_scalar(reg: Reg, size: ScalarSize) -> String {
    let mut s = show_reg(reg);
    if reg.class() != RegClass::Float {
        // We can't do any better.
        return s;
    }

    // Change (eg) "v0" into "d0".
    if s.starts_with("v") {
        let replacement = match size {
            ScalarSize::Size8 => "b",
            ScalarSize::Size16 => "h",
            ScalarSize::Size32 => "s",
            ScalarSize::Size64 => "d",
            ScalarSize::Size128 => "q",
        };
        s.replace_range(0..1, replacement);
    }

    s
}

/// Show a vector register.
pub fn show_vreg_vector(reg: Reg, size: VectorSize) -> String {
    assert_eq!(RegClass::Float, reg.class());
    let mut s = show_reg(reg);

    let suffix = match size {
        VectorSize::Size8x8 => ".8b",
        VectorSize::Size8x16 => ".16b",
        VectorSize::Size16x4 => ".4h",
        VectorSize::Size16x8 => ".8h",
        VectorSize::Size32x2 => ".2s",
        VectorSize::Size32x4 => ".4s",
        VectorSize::Size64x2 => ".2d",
    };

    s.push_str(suffix);
    s
}

/// Show an indexed vector element.
pub fn show_vreg_element(reg: Reg, idx: u8, size: ScalarSize) -> String {
    assert_eq!(RegClass::Float, reg.class());
    let s = show_reg(reg);
    let suffix = match size {
        ScalarSize::Size8 => ".b",
        ScalarSize::Size16 => ".h",
        ScalarSize::Size32 => ".s",
        ScalarSize::Size64 => ".d",
        _ => panic!("Unexpected vector element size: {size:?}"),
    };
    format!("{s}{suffix}[{idx}]")
}

pub fn pretty_print_ireg(reg: Reg, size: OperandSize) -> String {
    show_ireg_sized(reg, size)
}

pub fn pretty_print_vreg_scalar(reg: Reg, size: ScalarSize) -> String {
    show_vreg_scalar(reg, size)
}

pub fn pretty_print_vreg_vector(reg: Reg, size: VectorSize) -> String {
    show_vreg_vector(reg, size)
}

pub fn pretty_print_vreg_element(reg: Reg, idx: usize, size: ScalarSize) -> String {
    show_vreg_element(reg, idx as u8, size)
}
