//! Rewrite `x & ((1 << n) - 1)` to `x & ~(-1 << n)` on AArch64
//! (`PLIRON_A64_MASKBIC=1`, opt-in).
//!
//! For any wrapping shift count `n` on `i32`/`i64` (width `W`), CLIF `ishl`
//! masks `n` by `W - 1`, so `k = n & (W - 1) in 0..W` and:
//!   `(1 << k).wrapping_sub(1) == !((-1) << k)`
//! identically for every `k` including `0` and `W - 1`.
//! On AArch64, `band(x, bnot(y))` lowers via `band_not` to a single `bic`
//! instruction, eliminating the `sub #1` on every dynamic-width bitmask
//! extraction (e.g. bitstream decoders such as `ruzstd`'s `peek_bits` /
//! `peek_bits_triple`) while sharing one `iconst -1` per block and type.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Block, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value, types,
};
use rustc_hash::FxHashMap;

fn iconst_val(func: &Function, v: Value) -> Option<i64> {
    let inst = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

fn is_neg1(ty: Type, bits: i64) -> bool {
    match ty {
        types::I32 => (bits as u32) == u32::MAX,
        types::I64 => bits == -1,
        _ => false,
    }
}

/// Match `mask = (1 << n) - 1` (either `isub(shl, 1)` or `iadd(shl, -1)` /
/// commuted) on `i32`/`i64` with non-constant `n`. Returns `(mask_inst, shl_inst, ty)`.
fn match_low_mask(func: &Function, v: Value) -> Option<(Inst, Inst, Type)> {
    let ty = func.dfg.value_type(v);
    if ty != types::I32 && ty != types::I64 {
        return None;
    }
    let mask_inst = func.dfg.value_def(v).inst()?;
    let shl_val = match func.dfg.insts[mask_inst] {
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [a, b],
        } if iconst_val(func, func.dfg.resolve_aliases(b)) == Some(1) => {
            func.dfg.resolve_aliases(a)
        }
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            let a = func.dfg.resolve_aliases(a);
            let b = func.dfg.resolve_aliases(b);
            if iconst_val(func, b).is_some_and(|k| is_neg1(ty, k)) {
                a
            } else if iconst_val(func, a).is_some_and(|k| is_neg1(ty, k)) {
                b
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let shl_inst = func.dfg.value_def(shl_val).inst()?;
    match func.dfg.insts[shl_inst] {
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [lhs, amt],
        } if iconst_val(func, func.dfg.resolve_aliases(lhs)) == Some(1)
            && iconst_val(func, func.dfg.resolve_aliases(amt)).is_none() =>
        {
            Some((mask_inst, shl_inst, ty))
        }
        _ => None,
    }
}

pub fn run(func: &mut Function) -> usize {
    if !pliron_cfg::env_is("PLIRON_A64_MASKBIC", "1") {
        return 0;
    }
    let uses = crate::uses::Uses::new(func);

    // Collect candidate masks once (linear scan) before mutating.
    // A mask qualifies when:
    //  - its `ishl(1, n)` is single-use (only feeds `mask_inst`), so mutating
    //    `ishl(1, n)` -> `ishl(-1, n)` in place affects no other user;
    //  - every use of `mask_val` is a `band` (1..=4 uses), so `mask_inst` dies
    //    completely and each `band` gets an adjacent `bnot(shl)` for `bic`.
    let mut plan: Vec<(Inst, Inst, Value, Type, Vec<Inst>)> = Vec::new();
    let mut seen_masks = rustc_hash::FxHashSet::default();
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for &b in &blocks {
        for inst in func.layout.block_insts(b) {
            let InstructionData::Binary {
                opcode: Opcode::Band,
                args: [a, c],
            } = func.dfg.insts[inst]
            else {
                continue;
            };
            for cand in [func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(c)] {
                let Some((mask_inst, shl_inst, ty)) = match_low_mask(func, cand) else {
                    continue;
                };
                if !seen_masks.insert(mask_inst) {
                    continue;
                }
                let shl_val = func.dfg.first_result(shl_inst);
                let mask_val = func.dfg.first_result(mask_inst);
                if uses.sites(shl_val).len() != 1 {
                    continue;
                }
                let mask_uses = uses.sites(mask_val);
                if mask_uses.is_empty() || mask_uses.len() > 4 {
                    continue;
                }
                let mut band_insts = Vec::with_capacity(mask_uses.len());
                let mut all_band = true;
                for &(_, u) in mask_uses {
                    if let InstructionData::Binary {
                        opcode: Opcode::Band,
                        args: [u0, u1],
                    } = func.dfg.insts[u]
                    {
                        let u0 = func.dfg.resolve_aliases(u0);
                        let u1 = func.dfg.resolve_aliases(u1);
                        // Skip degenerate `band mask, mask` (would need 2 bics).
                        if u0 == mask_val && u1 == mask_val {
                            all_band = false;
                            break;
                        }
                        band_insts.push(u);
                    } else {
                        all_band = false;
                        break;
                    }
                }
                if !all_band {
                    continue;
                }
                plan.push((mask_inst, shl_inst, mask_val, ty, band_insts));
            }
        }
    }

    if plan.is_empty() {
        return 0;
    }

    // Share one `iconst.<ty> -1` per `(shl_block, ty)` placed at the top of
    // `shl_block` so it dominates every rewritten `ishl` in that block
    // regardless of the order in which `band` users were discovered.
    let mut neg1_cache: FxHashMap<(Block, Type), Value> = FxHashMap::default();
    let mut changed = 0usize;

    for (mask_inst, shl_inst, mask_val, ty, band_insts) in plan {
        let Some(shl_blk) = func.layout.inst_block(shl_inst) else {
            continue;
        };
        let neg1 = *neg1_cache.entry((shl_blk, ty)).or_insert_with(|| {
            let mut pos = FuncCursor::new(func);
            pos.goto_first_insertion_point(shl_blk);
            pos.ins().iconst(ty, -1i64)
        });
        // Mutate `ishl(1, n)` -> `ishl(-1, n)` in place.
        if let InstructionData::Binary {
            opcode: Opcode::Ishl,
            args,
        } = &mut func.dfg.insts[shl_inst]
        {
            args[0] = neg1;
        }
        let shl_val = func.dfg.first_result(shl_inst);
        // Emit adjacent `bnot(shl)` right before each `band` so AArch64 ISLE
        // `band_not` always fuses it into a single `bic`.
        for binst in band_insts {
            let is_lhs = match func.dfg.insts[binst] {
                InstructionData::Binary {
                    opcode: Opcode::Band,
                    args: [a0, _],
                } => func.dfg.resolve_aliases(a0) == mask_val,
                _ => continue,
            };
            let inv = {
                let mut pos = FuncCursor::new(func);
                pos.goto_inst(binst);
                pos.ins().bnot(shl_val)
            };
            if let InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } = &mut func.dfg.insts[binst]
            {
                if is_lhs {
                    args[0] = inv;
                } else {
                    args[1] = inv;
                }
            }
        }
        func.layout.remove_inst(mask_inst);
        changed += 1;
    }
    changed
}
