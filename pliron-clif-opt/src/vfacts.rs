//! Value facts rustc gave and lowering kept (`pliron_ir_opt::facts` on the
//! pliron side): a load's `range` and the no-wrap flags of an add, sub or
//! mul (`unchecked_*`). `ranges::Ranges` reads them (`with_facts`), and the
//! differential checker stops a trial that breaks one: the original's
//! behavior there is undefined (`diffcheck::Facts::vfacts`).
//!
//! A load range is a property of the value, so a pass that replaces the
//! value's definition with an equivalent one keeps it true. A no-wrap flag
//! is a property of one computation: a pass may rebuild `isub x, 1` in
//! place as `iadd x, -1` under the same value, and `nuw` on that add would
//! claim `x == 0`. So [`VFacts::nw_of`] answers only while the definition
//! is still the instruction and operands lowering saw.

use cranelift_codegen::ir::{Function, InstructionData, Opcode, Value, ValueDef};
use rustc_hash::FxHashMap;

/// `nw` bit: no signed wrap.
pub const NSW: u8 = 1;
/// `nw` bit: no unsigned wrap.
pub const NUW: u8 = 2;

#[derive(Default, Clone, Debug)]
pub struct VFacts {
    /// Loaded integer value -> (bit width, start, end): the value lies in
    /// `start..=end`, wrapping (start > end wraps through zero).
    pub range: FxHashMap<Value, (u32, u64, u64)>,
    /// `iadd`/`isub`/`imul` result -> its `NSW | NUW` bits and the
    /// opcode and operands they were given for.
    pub nw: FxHashMap<Value, Nw>,
    /// Pointer `iadd` result from a `gep nuw` (`PLIRON_LOOPIDIOM_NUW=1`),
    /// kept separate from `nw` so `vrp`/`ranges` stay untouched when
    /// `PLIRON_VFACTS` is off.
    pub gep_nuw: FxHashMap<Value, GepNuw>,
}

/// Recorded `gep nuw` pointer `iadd` (`args[0] + args[1]`), keeping enough
/// shape to survive `egraph` deduplicating `iconst K` or strength-reducing
/// `idx * 2` to `idx + idx` / `idx << 1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GepNuw {
    pub args: [Value; 2],
    pub const_off: Option<u64>,
    pub scaled_off: Option<(Value, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nw {
    pub bits: u8,
    pub op: Opcode,
    pub args: [Value; 2],
}

impl VFacts {
    pub fn is_empty(&self) -> bool {
        self.range.is_empty() && self.nw.is_empty() && self.gep_nuw.is_empty()
    }

    /// Operands of `v` if `v` is still defined by the `iadd` recorded in
    /// `gep_nuw` (or `nw` with `NUW`), up to alias resolution and `egraph`
    /// `iconst` GVN / power-of-two `imul` strength reduction.
    pub fn gep_nuw_iadd_args(&self, func: &Function, v: Value) -> Option<[Value; 2]> {
        let same = |a: Value, b: Value| match (
            func.dfg.try_resolve_aliases(a),
            func.dfg.try_resolve_aliases(b),
        ) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        };
        let ValueDef::Result(inst, 0) = func.dfg.value_def(v) else {
            return None;
        };
        let InstructionData::Binary { opcode, args } = func.dfg.insts[inst] else {
            return None;
        };
        if opcode != Opcode::Iadd {
            return None;
        }
        if let Some(g) = self.gep_nuw.get(&v) {
            let off_matches = |cur: Value| {
                if same(cur, g.args[1]) {
                    return true;
                }
                if let Some(k) = g.const_off
                    && let ValueDef::Result(ci, 0) = func.dfg.value_def(cur)
                    && let InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        imm,
                    } = func.dfg.insts[ci]
                    && (imm.bits() as u64) == k
                {
                    return true;
                }
                if let Some((idx, scale)) = g.scaled_off
                    && let ValueDef::Result(oi, 0) = func.dfg.value_def(cur)
                {
                    match func.dfg.insts[oi] {
                        InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args: [x, y],
                        } if scale == 2 && same(x, idx) && same(y, idx) => return true,
                        InstructionData::Binary {
                            opcode: Opcode::Ishl,
                            args: [x, y],
                        } if scale.is_power_of_two()
                            && same(x, idx)
                            && let ValueDef::Result(si, 0) = func.dfg.value_def(y)
                            && let InstructionData::UnaryImm {
                                opcode: Opcode::Iconst,
                                imm,
                            } = func.dfg.insts[si]
                            && (imm.bits() as u32) == scale.trailing_zeros() =>
                        {
                            return true;
                        }
                        _ => {}
                    }
                }
                false
            };
            if (same(args[0], g.args[0]) && off_matches(args[1]))
                || (same(args[1], g.args[0]) && off_matches(args[0]))
            {
                return Some(args);
            }
            return None;
        }
        let nw = self.nw.get(&v)?;
        if (nw.bits & NUW) == 0 || nw.op != Opcode::Iadd {
            return None;
        }
        (same(args[0], nw.args[0]) && same(args[1], nw.args[1])).then_some(args)
    }

    /// `v`'s no-wrap bits, while `v` is still defined by the operation
    /// they were recorded for (same opcode, same operands up to aliases).
    pub fn nw_of(&self, func: &Function, v: Value) -> Option<u8> {
        let nw = self.nw.get(&v)?;
        let ValueDef::Result(inst, 0) = func.dfg.value_def(v) else { return None };
        let InstructionData::Binary { opcode, args } = func.dfg.insts[inst] else { return None };
        let same = |a: Value, b: Value| match (func.dfg.try_resolve_aliases(a), func.dfg.try_resolve_aliases(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        };
        (opcode == nw.op && same(args[0], nw.args[0]) && same(args[1], nw.args[1])).then_some(nw.bits)
    }

    /// Resolve recorded `gep_nuw` operand aliases while alias chains are still
    /// live (before `egraph` resolves/tombstones them).
    pub fn retarget_aliases(&mut self, func: &Function) {
        if self.gep_nuw.is_empty() {
            return;
        }
        for g in self.gep_nuw.values_mut() {
            for a in &mut g.args {
                if let Some(r) = func.dfg.try_resolve_aliases(*a) {
                    *a = r;
                }
            }
            if let Some((idx, _)) = g.scaled_off.as_mut()
                && let Some(r) = func.dfg.try_resolve_aliases(*idx)
            {
                *idx = r;
            }
        }
    }

    /// Whether `x` (the value's bits, zero-extended) satisfies `v`'s range.
    pub fn in_range(&self, v: Value, x: u64) -> bool {
        let Some(&(bits, start, end)) = self.range.get(&v) else { return true };
        let m = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let x = x & m;
        if start <= end { start <= x && x <= end } else { x >= start || x <= end }
    }
}
