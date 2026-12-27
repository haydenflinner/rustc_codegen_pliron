//! Cranelift code generation library.
#![deny(missing_docs)]
// Display feature requirements in the documentation when building on docs.rs
#![cfg_attr(docsrs, feature(doc_cfg))]
#![no_std]
// Various bits and pieces of this crate might only be used for one platform or
// another, but it's not really too useful to learn about that all the time. On
// CI we build at least one version of this crate with `--features all-arch`
// which means we'll always detect truly dead code, otherwise if this is only
// built for one platform we don't have to worry too much about trimming
// everything down.
#![cfg_attr(
    not(feature = "all-arch"),
    allow(dead_code, reason = "see comment above")
)]

#[cfg_attr(not(feature = "std"), macro_use)]
extern crate alloc;

#[cfg(feature = "std")]
#[macro_use]
extern crate std;

#[cfg(not(feature = "std"))]
use hashbrown::{HashMap, HashSet, hash_map};
#[cfg(feature = "std")]
use std::collections::{HashMap, HashSet, hash_map};

/// Type alias for a hash map that uses the Fx hashing algorithm.
pub type FxHashMap<K, V> = HashMap<K, V, rustc_hash::FxBuildHasher>;
/// Type alias for a hash set that uses the Fx hashing algorithm.
pub type FxHashSet<V> = HashSet<V, rustc_hash::FxBuildHasher>;

pub use crate::context::Context;
pub use crate::value_label::{LabelValueLoc, ValueLabelsRanges, ValueLocRange};
pub use crate::verifier::verify_function;
pub use crate::write::write_function;

pub use cranelift_bforest as bforest;
pub use cranelift_bitset as bitset;
pub use cranelift_control as control;
pub use cranelift_entity as entity;
#[cfg(feature = "unwind")]
pub use gimli;

// Pull in generated the `isle_numerics_methods` macro.
include!(concat!(env!("ISLE_DIR"), "/isle_numerics.rs"));

#[macro_use]
mod machinst;
// PLIRON: frame breakdown of the last compiled function (debug aid).
pub use crate::machinst::pliron_last_frame;
pub use crate::machinst::pliron_last_layout;
pub use crate::machinst::{pliron_cost_begin, pliron_cost_end, pliron_cost_take};
// PLIRON: out-of-line constants (`pliron_set_consts_out`).
pub use crate::machinst::MachConstRef;
#[doc(hidden)]
pub use crate::machinst::pliron_emitcse_shared_slot_selftest;
#[doc(hidden)]
pub use crate::machinst::pliron_epsort_selftest;
// PLIRON: placement phase knob (`PLIRON_PLACE_PHASE`, measurement aid).
pub use crate::machinst::pliron_place_phase;
// PLIRON: FASTCC per-callee clobber sets (`machinst/abi.rs`).
pub use crate::machinst::{
    PlironRegSet, pliron_fastcc_active, pliron_fastcc_begin, pliron_fastcc_end, pliron_fastcc_replay,
    pliron_fastcc_written_peek,
};
/// PLIRON: regalloc2 decision logging for the next allocations on this thread.
pub use regalloc2::set_explain as ra_set_explain;
/// PLIRON: block placement (`machinst/placement.rs`), exported for the
/// workspace's unit tests.
pub use machinst::placement::place as pliron_place;

std::thread_local! {
    /// PLIRON: the symbol of the function being compiled on this thread
    /// (`pliron_set_fn_name`), for the `RA2STAT` lines.
    pub static PLIRON_FN_NAME: core::cell::RefCell<alloc::string::String> = core::cell::RefCell::new(alloc::string::String::new());
}

// PLIRON: per-thread vector width for backends whose widest register move
// depends on the function being compiled. This lives outside the x64
// module so the backend-independent lowering crate can install it even in
// builds where cranelift's x86 backend itself is not enabled.
std::thread_local! {
    static PLIRON_THREAD_VECTOR_BITS: core::cell::Cell<Option<u32>> =
        const { core::cell::Cell::new(None) };
}

/// Install this thread's vector-move width, returning the previous override.
pub fn pliron_set_thread_vector_width(bits: Option<u32>) -> Option<u32> {
    PLIRON_THREAD_VECTOR_BITS.with(|c| c.replace(bits))
}

/// This thread's vector-move width override, if any.
pub fn pliron_thread_vector_width() -> Option<u32> {
    PLIRON_THREAD_VECTOR_BITS.with(|c| c.get())
}


std::thread_local! {
    static PLIRON_THREAD_VECTOR_RET: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}

/// Install whether the function compiling on this thread returns a wide
/// vector in a register (so `vzeroupper` would destroy its result).
pub fn pliron_set_thread_vector_ret(v: bool) -> bool {
    PLIRON_THREAD_VECTOR_RET.with(|c| c.replace(v))
}

/// Whether the function compiling on this thread returns a wide vector.
pub fn pliron_thread_vector_ret() -> bool {
    PLIRON_THREAD_VECTOR_RET.with(|c| c.get())
}

// PLIRON (`PLIRON_WASM_DIV64`): the function the pipeline runs on this
// thread targets a machine with no one-instruction 64-bit multiply-high
// (wasm32), so the egraph keeps an i64 division by a constant as the
// division instead of the magic-number multiply (`opts/arithmetic.isle`).
std::thread_local! {
    static PLIRON_DIV64_KEEP: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// PLIRON: set this thread's `PLIRON_WASM_DIV64` state, returning the old one.
pub fn pliron_set_div64_keep(on: bool) -> bool {
    PLIRON_DIV64_KEEP.with(|c| c.replace(on))
}

/// PLIRON: whether i64 divisions by constants stay divisions on this thread.
pub fn pliron_div64_keep() -> bool {
    PLIRON_DIV64_KEEP.with(|c| c.get())
}

// PLIRON (`PLIRON_WASM_DIV32`): as `PLIRON_DIV64_KEEP`, for 32-bit and
// narrower divisions by a constant that is not a power of two (wasm32:
// `i32.div_u` is one op, the magic multiply about ten, and the engine
// strength-reduces a constant divisor itself).
std::thread_local! {
    static PLIRON_DIV32_KEEP: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// PLIRON: set this thread's `PLIRON_WASM_DIV32` state, returning the old one.
pub fn pliron_set_div32_keep(on: bool) -> bool {
    PLIRON_DIV32_KEEP.with(|c| c.replace(on))
}

/// PLIRON: whether i32 (and narrower) divisions by constants stay
/// divisions on this thread.
pub fn pliron_div32_keep() -> bool {
    PLIRON_DIV32_KEEP.with(|c| c.get())
}

/// PLIRON: whether the build targets x86-64 (`pliron_set_x64_target`).
static PLIRON_X64_TARGET: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// PLIRON: constants out of the function (`pliron_set_consts_out`).
static PLIRON_CONSTS_OUT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// PLIRON (`PLIRON_X64_CONSTRO`): the backend says once, before it compiles
/// anything, that a function's constants (vector masks, float bits) are not
/// emitted after its code but referenced through PC-relative relocations
/// (`MachBufferFinalized::const_refs`), which it places in read-only data,
/// as LLVM's `.rodata.cst*`. x86-64 ELF only: an x86-64 RIP-relative
/// operand is the same instruction either way.
pub fn pliron_set_consts_out(on: bool) {
    PLIRON_CONSTS_OUT.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// PLIRON: whether constants stay out of the function
/// (`pliron_set_consts_out`).
pub(crate) fn pliron_consts_out() -> bool {
    PLIRON_CONSTS_OUT.load(core::sync::atomic::Ordering::Relaxed)
}

/// PLIRON: whether the build targets AArch64 (`pliron_set_aarch64_target`).
static PLIRON_AARCH64_TARGET: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// PLIRON: `PLIRON_FNALIGN_LOOPONLY=1` (opt-in, aarch64): functions are
/// aligned to 4 bytes unless their code asks for more (a padded loop head,
/// a constant pool), instead of the 16-byte preferred entry alignment.
pub fn pliron_fnalign_looponly() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_FNALIGN_LOOPONLY").as_deref() == Ok("1"))
}

/// PLIRON: drop this thread's spare egraph tables
/// (`scoped_hash_map::spare`). The backend calls it at the end of each
/// function, so a spare never outlives the function that grew it
/// (docs/history/2026-12-23-table-reuse.md).
pub fn pliron_release_spares() {
    egraph::release_spares();
}

/// PLIRON: the backend says once, before it compiles anything, whether the
/// build targets x86-64. Knobs that were measured there only
/// (`PLIRON_MASKZX`, `PLIRON_X64_MULHILO`,
/// `PLIRON_EH_FREQ`, `PLIRON_X64_ADDRPARAM`, `PLIRON_NULLSEL`,
/// `PLIRON_SW_SRET`) are on by
/// default for such a build and opt-in for any other, although `PLIRON_MASKZX`
/// also changes aarch64 and wasm code: the gate records where they were
/// measured, not where they apply. Not derived from the ISA a pass happens
/// to hold: a wasm build keeps a host ISA for bookkeeping.
pub fn pliron_set_x64_target(on: bool) {
    PLIRON_X64_TARGET.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// PLIRON: the backend says once, before it compiles anything, whether the
/// build targets AArch64 (see `pliron_set_x64_target`).
pub fn pliron_set_aarch64_target(on: bool) {
    PLIRON_AARCH64_TARGET.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// PLIRON: whether the build targets AArch64 (`pliron_set_aarch64_target`).
pub fn pliron_aarch64_target() -> bool {
    PLIRON_AARCH64_TARGET.load(core::sync::atomic::Ordering::Relaxed)
}

/// PLIRON: whether the build targets x86-64 (`pliron_set_x64_target`), for
/// knobs whose default is a mode rather than on/off (`PLIRON_EH_FREQ`,
/// `PLIRON_X64_ADDRPARAM`).
pub(crate) fn pliron_x64_target() -> bool {
    PLIRON_X64_TARGET.load(core::sync::atomic::Ordering::Relaxed)
}

/// PLIRON: a knob that is on by default for an x86-64 build
/// (`pliron_set_x64_target`): `VAR=0` off, `VAR=1` on, on any target.
/// `env` caches the variable's reading for the caller.
pub(crate) fn pliron_x64_knob(env: &std::sync::OnceLock<Option<bool>>, var: &str) -> bool {
    env.get_or_init(|| match std::env::var(var).as_deref() {
        Ok("0") => Some(false),
        Ok("1") => Some(true),
        _ => None,
    })
    .unwrap_or_else(|| PLIRON_X64_TARGET.load(core::sync::atomic::Ordering::Relaxed))
}

/// PLIRON: a knob that is on by default for an AArch64 build
/// (`pliron_set_aarch64_target`), where it was measured: `VAR=0` off,
/// `VAR=1` on, on any target.
pub(crate) fn pliron_aarch64_knob(env: &std::sync::OnceLock<Option<bool>>, var: &str) -> bool {
    env.get_or_init(|| match std::env::var(var).as_deref() {
        Ok("0") => Some(false),
        Ok("1") => Some(true),
        _ => None,
    })
    .unwrap_or_else(|| PLIRON_AARCH64_TARGET.load(core::sync::atomic::Ordering::Relaxed))
}

/// PLIRON: a knob that is on by default for native x86-64 and AArch64 builds
/// (leaving wasm opt-in): `VAR=0` off, `VAR=1` on, on any target.
pub(crate) fn pliron_native_knob(env: &std::sync::OnceLock<Option<bool>>, var: &str) -> bool {
    env.get_or_init(|| match std::env::var(var).as_deref() {
        Ok("0") => Some(false),
        Ok("1") => Some(true),
        _ => None,
    })
    .unwrap_or_else(|| {
        PLIRON_X64_TARGET.load(core::sync::atomic::Ordering::Relaxed)
            || PLIRON_AARCH64_TARGET.load(core::sync::atomic::Ordering::Relaxed)
    })
}

/// PLIRON: name the function this thread compiles next (debug output).
pub fn pliron_set_fn_name(name: &str) {
    PLIRON_FN_NAME.with(|n| {
        let mut n = n.borrow_mut();
        n.clear();
        n.push_str(name);
    });
}

pub mod binemit;
pub mod cfg_printer;
pub mod cursor;
pub mod data_value;
pub mod dbg;
#[cfg(feature = "std")]
mod analysis_memo;
pub mod dominator_tree;
pub mod flowgraph;
pub mod inline;
pub mod ir;
pub mod isa;
pub mod loop_analysis;
pub mod post_dominator_tree;
pub mod print_errors;
pub mod settings;
pub mod timing;
pub mod traversals;
pub mod verifier;
pub mod write;

pub use crate::entity::packed_option;
pub use crate::machinst::buffer::{
    ExceptionContextLoc, MachCallSite, MachCallSiteItem, MachExceptionHandler, MachReloc,
    MachSrcLoc, MachTextSectionBuilder, MachTrap, OpenPatchRegion, PatchRegion, RelocTarget,
};
pub use crate::machinst::{
    CallInfo, CompiledCode, CompiledCodeStencil, FrameLayout, LabelOrOffset, MachBuffer,
    MachBufferDebugTagList, MachBufferFinalized, MachBufferFrameLayout, MachDebugTagPos, MachInst,
    MachInstEmit, MachInstEmitState, MachLabel, RealReg, Reg, RegClass, RelocDistance,
    TextSectionBuilder, VCodeConstant, VCodeConstantData, VCodeConstants, VCodeInst, Writable,
};

mod alias_analysis;
mod branch_to_trap;
mod constant_hash;
mod context;
mod ctxhash;
mod egraph;
mod inst_predicates;
mod isle_prelude;
mod nan_canonicalization;
mod opts;
mod ranges;
mod remove_constant_phis;
mod result;
mod scoped_hash_map;
mod take_and_replace;
mod unreachable_code;
mod value_label;

#[cfg(feature = "souper-harvest")]
mod souper_harvest;

pub use crate::result::{CodegenError, CodegenResult, CompileError};
pub use crate::take_and_replace::TakeAndReplace;

#[cfg(feature = "incremental-cache")]
pub mod incremental_cache;

/// Even when trace logging is disabled, the trace macro has a significant performance cost so we
/// disable it by default.
#[macro_export]
macro_rules! trace {
    ($($tt:tt)*) => {
        if cfg!(any(feature = "trace-log", debug_assertions)) {
            ::log::trace!($($tt)*);
        }
    };
}

/// Dynamic check for whether trace logging is enabled.
#[macro_export]
macro_rules! trace_log_enabled {
    () => {
        cfg!(any(feature = "trace-log", debug_assertions))
            && ::log::log_enabled!(::log::Level::Trace)
    };
}

include!(concat!(env!("OUT_DIR"), "/version.rs"));
