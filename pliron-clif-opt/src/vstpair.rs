//! `vstpair` (`PLIRON_VSTPAIR=1`, aarch64/SIMD): repeated invariant adjacent
//! i64 store pairs become vector stores fed by one vector load.
//!
//! Unrolled aggregate fills reach the late pipeline as
//!
//! ```text
//! v0 = load.i64 src
//! v1 = load.i64 src+8
//! store v0, dst+k
//! store v1, dst+k+8
//! store v0, dst+k+20
//! store v1, dst+k+28
//! ...
//! ```
//!
//! with the same two lane values reused by every element. Emit fuses the
//! aligned destination pairs to `stp`, but a pair at a 4-mod-8 byte offset
//! cannot use `stp`'s scaled immediate and is split into two `stur`s. A
//! 16-byte vector store has an unscaled form, so replacing each pair makes
//! those sites one store while leaving the aligned sites count-neutral.
//!
//! The lane values here are themselves adjacent scalar loads. When those
//! loads feed only the paired stores, both are replaced by one `load.i64x2`
//! at the first load's position — no integer-to-vector packing instructions
//! are needed. This is deliberately narrower than SLP: the win comes from
//! reusing one invariant vector across many stores, not from packing a
//! one-off pair.
//!
//! Soundness shape: the two source loads are consecutive instructions and
//! cover exactly the vector load's bytes; each store pair is likewise two
//! consecutive instructions, so the vector store writes its bytes at exactly
//! the first scalar store's position with no intervening access. Lane order
//! is memory order in both source and destination; the widened accesses pin
//! explicit little-endian, the native order of the aarch64 targets this
//! pass is gated to. Anything else is left scalar.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Endianness, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, Value, types,
};
use rustc_hash::FxHashSet;

use crate::uses::Uses;

#[derive(Clone, Copy)]
struct Load {
    inst: Inst,
    val: Value,
    base: Value,
    off: i32,
    flags: MemFlagsData,
}

#[derive(Clone, Copy)]
struct Store {
    inst: Inst,
    val: Value,
    base: Value,
    off: i32,
    flags: MemFlagsData,
}

struct Plan {
    lo: Load,
    hi: Load,
    pairs: Vec<(Store, Store)>,
}

fn scalar_load64(func: &Function, inst: Inst) -> Option<Load> {
    let InstructionData::Load {
        opcode: Opcode::Load,
        arg,
        offset,
        flags: lf,
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let val = func.dfg.first_result(inst);
    if func.dfg.value_type(val) != types::I64 {
        return None;
    }
    Some(Load {
        inst,
        val: func.dfg.resolve_aliases(val),
        base: func.dfg.resolve_aliases(arg),
        off: i32::from(offset),
        flags: func.dfg.mem_flags[lf],
    })
}

fn scalar_store64(func: &Function, inst: Inst) -> Option<Store> {
    let InstructionData::Store {
        opcode: Opcode::Store,
        args,
        offset,
        flags: sf,
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let val = func.dfg.resolve_aliases(args[0]);
    if func.dfg.value_type(val) != types::I64 {
        return None;
    }
    Some(Store {
        inst,
        val,
        base: func.dfg.resolve_aliases(args[1]),
        off: i32::from(offset),
        flags: func.dfg.mem_flags[sf],
    })
}

/// Flags for the widened access: everything but `can_move` (a placement
/// license the late passes did not grant this new access) and `aligned`
/// (the 16-byte access may be less aligned than its halves). Endianness is
/// pinned little, matching the lane-order argument (and native aarch64).
fn wide_flags(f: MemFlagsData) -> MemFlagsData {
    let mut nf = MemFlagsData::new()
        .with_alias_region(f.alias_region())
        .with_trap_code(f.trap_code())
        .with_endianness(Endianness::Little);
    if f.notrap() {
        nf = nf.with_notrap();
    }
    if f.readonly() {
        nf = nf.with_readonly(true);
    }
    nf
}

fn compatible_flags(a: MemFlagsData, b: MemFlagsData) -> bool {
    // The lane-order argument is little-endian. Native aarch64 is little;
    // an explicit big-endian access does not have the same byte/lane
    // correspondence and is rejected rather than canonicalized.
    a.notrap()
        && b.notrap()
        && a.explicit_endianness() != Some(Endianness::Big)
        && b.explicit_endianness() != Some(Endianness::Big)
        && wide_flags(a) == wide_flags(b)
}

/// True when a 16-byte vector access at this immediate is one aarch64
/// instruction: `ldur`/`stur q` take any byte offset in [-256, 255];
/// otherwise the scaled unsigned form needs a nonnegative multiple of 16
/// up to 4095*16. This pass is an encoding-count transform, so offsets
/// that would materialize a separate address add are not a win.
fn vec_off_encodable(off: i64) -> bool {
    (-256..=255).contains(&off) || (0..=4095 * 16).contains(&off) && off % 16 == 0
}

/// True when the first half of an adjacent i64 pair cannot use `stp x`'s
/// scaled immediate because the byte offset is not a multiple of eight.
/// This is deliberately narrower than "anything `stp` cannot encode": a
/// large but eight-aligned offset can also miss `stp`'s signed window while
/// fitting vector `str q`'s larger scaled window, yet those shapes tend to
/// be sparse struct copies. Keeping one vector live across distant/cold
/// copies for them costs vector spill/reload instructions in RA (regex's
/// `Compiler::c_class` measured exactly that), swamping the rare store
/// saved. The unrolled stride-20 fill has truly unencodable 4-mod-8
/// element starts and enough dense reuse to amortize the vector.
fn pair64_alignment_gap(off: i64) -> bool {
    off % 8 != 0
}

/// Analyze one adjacent scalar-load pair. Every use of both lane values
/// must be a lane-position-correct half of a repeated adjacent store pair.
fn plan_load_pair(func: &Function, uses: &Uses, lo: Load, hi: Load) -> Option<Plan> {
    if lo.base != hi.base
        || hi.off != lo.off.checked_add(8)?
        || lo.val == hi.val
        || !compatible_flags(lo.flags, hi.flags)
        || !vec_off_encodable(i64::from(lo.off))
    {
        return None;
    }

    let sites0 = uses.sites(lo.val);
    let sites1 = uses.sites(hi.val);
    // A one-off copy pair is already neutral after emit pair fusion when
    // it is aligned. This pass is for the repeated invariant-fill shape;
    // requiring repetition also keeps random aggregate copies in integer
    // registers rather than growing vector-register pressure for no win.
    if sites0.len() < 2 || sites0.len() != sites1.len() {
        return None;
    }

    let mut pairs = Vec::with_capacity(sites0.len());
    let mut hi_stores = FxHashSet::default();
    let mut has_pair_encoding_gap = false;
    for &(_, s0i) in sites0 {
        let s0 = scalar_store64(func, s0i)?;
        if s0.val != lo.val || s0.base == lo.val || s0.base == hi.val {
            return None;
        }
        let s1i = func.layout.next_inst(s0i)?;
        let s1 = scalar_store64(func, s1i)?;
        if s1.val != hi.val
            || s1.base != s0.base
            || s1.off != s0.off.checked_add(8)?
            || !compatible_flags(s0.flags, s1.flags)
            || !vec_off_encodable(i64::from(s0.off))
        {
            return None;
        }
        has_pair_encoding_gap |= pair64_alignment_gap(i64::from(s0.off));
        if !hi_stores.insert(s1i) {
            return None;
        }
        pairs.push((s0, s1));
    }

    // Every use of the high lane must be exactly the second half of one of
    // the pairs collected through the low lane. Equal lengths plus the set
    // check establish that; the loop below gives the precise failure-proof
    // membership test even if `inst_values` ever duplicates a use.
    for &(_, s1i) in sites1 {
        if !hi_stores.contains(&s1i) {
            return None;
        }
    }
    if !has_pair_encoding_gap {
        return None;
    }

    Some(Plan { lo, hi, pairs })
}

/// Merge repeated scalar lane-store pairs. Returns the number of store
/// pairs replaced by vector stores.
pub fn run(func: &mut Function) -> usize {
    let uses = Uses::new(func);
    let mut plans = Vec::new();
    for b in func.layout.blocks().collect::<Vec<_>>() {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        let mut k = 0;
        while k + 1 < insts.len() {
            let accepted = match (scalar_load64(func, insts[k]), scalar_load64(func, insts[k + 1])) {
                (Some(lo), Some(hi)) => plan_load_pair(func, &uses, lo, hi),
                _ => None,
            };
            if let Some(plan) = accepted {
                plans.push(plan);
                // Do not also try the overlapping pair `(l1, l2)` after
                // accepting `(l0, l1)`; the first rewrite consumes l1.
                k += 2;
            } else {
                k += 1;
            }
        }
    }

    let mut rewritten = 0;
    let mut consumed = FxHashSet::default();
    for plan in plans {
        if consumed.contains(&plan.lo.inst)
            || consumed.contains(&plan.hi.inst)
            || plan
                .pairs
                .iter()
                .any(|(s0, s1)| consumed.contains(&s0.inst) || consumed.contains(&s1.inst))
        {
            continue;
        }
        let vec = {
            let mut cur = FuncCursor::new(func).at_inst(plan.lo.inst);
            cur.ins().load(
                types::I64X2,
                wide_flags(plan.lo.flags),
                plan.lo.base,
                plan.lo.off,
            )
        };
        for (s0, s1) in &plan.pairs {
            {
                let mut cur = FuncCursor::new(func).at_inst(s0.inst);
                cur.ins()
                    .store(wide_flags(s0.flags), vec, s0.base, s0.off);
            }
            func.layout.remove_inst(s0.inst);
            func.layout.remove_inst(s1.inst);
            func.dfg.clear_results(s0.inst);
            func.dfg.clear_results(s1.inst);
            rewritten += 1;
        }
        func.layout.remove_inst(plan.lo.inst);
        func.layout.remove_inst(plan.hi.inst);
        func.dfg.clear_results(plan.lo.inst);
        func.dfg.clear_results(plan.hi.inst);
        consumed.insert(plan.lo.inst);
        consumed.insert(plan.hi.inst);
        for (s0, s1) in &plan.pairs {
            consumed.extend([s0.inst, s1.inst]);
        }
    }
    rewritten
}
