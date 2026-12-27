//! Cross-block redundant-store elimination along single-predecessor chains
//! (`PLIRON_DOM_STORE_DSE=1`, opt-in).
//!
//! Catches the `StackItem::into_owned` pattern where the entry block copies a
//! 24-byte field (`movdqu`/`mov` to `sret+0x70..0x88`) unconditionally and a
//! single-predecessor arm later re-stores the exact same bytes (either the
//! same SSA `Value`, or narrower little-endian loads from a dominating wider
//! load at the exact matching relative offset on a `noalias`-disjoint base).
//!
//! Soundness: active stores only cross edges into single-predecessor blocks
//! (cleared at every multi-predecessor join), calls, atomics, volatile
//! accesses, and potentially-aliasing stores clear affected entries, and only
//! plain `notrap` loads/stores are tracked.

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    Block, Endianness, Function, Inst, InstructionData, Opcode, StackSlot, Value, ValueDef,
};
use rustc_hash::FxHashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Base {
    Stack(StackSlot),
    Ptr(Value),
}

#[derive(Clone, Copy)]
enum Src {
    Val(Value),
    /// A plain `notrap` little-endian load of `w` bytes from `(base, off)`.
    Load { base: Base, off: i64, w: i64 },
}

#[derive(Clone, Copy)]
struct ActiveStore {
    dst: Base,
    off: i64,
    w: i64,
    src: Src,
}

fn iconst_of(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

fn canon_addr(func: &Function, ptr: Value, offset: i32) -> Option<(Base, i64)> {
    let mut cur = func.dfg.resolve_aliases(ptr);
    let mut off = i64::from(offset);
    for _ in 0..8 {
        let Some(i) = func.dfg.value_def(cur).inst() else {
            return Some((Base::Ptr(cur), off));
        };
        match func.dfg.insts[i] {
            InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                offset: so,
            } => {
                off = off.checked_add(i64::from(i32::from(so)))?;
                return Some((Base::Stack(stack_slot), off));
            }
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                if let Some(c) = iconst_of(func, b) {
                    off = off.checked_add(c)?;
                    cur = func.dfg.resolve_aliases(a);
                } else if let Some(c) = iconst_of(func, a) {
                    off = off.checked_add(c)?;
                    cur = func.dfg.resolve_aliases(b);
                } else {
                    return Some((Base::Ptr(cur), off));
                }
            }
            _ => return Some((Base::Ptr(cur), off)),
        }
    }
    Some((Base::Ptr(cur), off))
}

fn mem_width(func: &Function, inst: Inst) -> Option<i64> {
    let data = func.dfg.insts[inst];
    let ty = match data {
        InstructionData::Store { opcode, args, .. } => match opcode {
            Opcode::Istore8 => return Some(1),
            Opcode::Istore16 => return Some(2),
            Opcode::Istore32 => return Some(4),
            Opcode::Store => func.dfg.value_type(func.dfg.resolve_aliases(args[0])),
            _ => return None,
        },
        InstructionData::Load { opcode, .. } => match opcode {
            Opcode::Uload8 | Opcode::Sload8 => return Some(1),
            Opcode::Uload16 | Opcode::Sload16 => return Some(2),
            Opcode::Uload32 | Opcode::Sload32 => return Some(4),
            Opcode::Load => func.dfg.value_type(func.dfg.first_result(inst)),
            _ => return None,
        },
        _ => return None,
    };
    let bytes = i64::from(ty.bytes());
    matches!(bytes, 1 | 2 | 4 | 8 | 16).then_some(bytes)
}

fn is_plain_le_load(func: &Function, v: Value) -> Option<(Base, i64, i64)> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    let InstructionData::Load {
        arg,
        offset,
        flags,
        ..
    } = func.dfg.insts[i]
    else {
        return None;
    };
    let mf = func.dfg.mem_flags[flags];
    if !mf.notrap() || mf.explicit_endianness() == Some(Endianness::Big) {
        return None;
    }
    let w = mem_width(func, i)?;
    let (base, off) = canon_addr(func, arg, i32::from(offset))?;
    Some((base, off, w))
}

fn entry_noalias_param(func: &Function, entry: Block, noalias: &FxHashSet<Value>, b: Base) -> bool {
    let Base::Ptr(v) = b else {
        return false;
    };
    noalias.contains(&v)
        && matches!(func.dfg.value_def(v), ValueDef::Param(pb, _) if pb == entry)
}

fn entry_param(func: &Function, entry: Block, b: Base) -> bool {
    let Base::Ptr(v) = b else {
        return false;
    };
    matches!(func.dfg.value_def(v), ValueDef::Param(pb, _) if pb == entry)
}

/// Conservatively test whether two bases are guaranteed non-aliasing.
/// For pointers, BOTH must be distinct entry parameters and at least one
/// must be `noalias`: a non-param pointer loaded from or derived from a
/// `noalias` parameter can still alias it.
fn provably_disjoint(
    func: &Function,
    entry: Block,
    noalias: &FxHashSet<Value>,
    a: Base,
    b: Base,
) -> bool {
    match (a, b) {
        (Base::Stack(s1), Base::Stack(s2)) => s1 != s2,
        (Base::Ptr(p1), Base::Ptr(p2)) if p1 != p2 => {
            entry_param(func, entry, a)
                && entry_param(func, entry, b)
                && (entry_noalias_param(func, entry, noalias, a)
                    || entry_noalias_param(func, entry, noalias, b))
        }
        _ => false,
    }
}

fn ranges_overlap(o1: i64, w1: i64, o2: i64, w2: i64) -> bool {
    let (lo1, hi1) = (o1 as i128, o1 as i128 + w1 as i128);
    let (lo2, hi2) = (o2 as i128, o2 as i128 + w2 as i128);
    lo1 < hi2 && lo2 < hi1
}

fn may_clobber_loc(
    func: &Function,
    entry: Block,
    noalias: &FxHashSet<Value>,
    st_dst: Base,
    st_off: i64,
    st_w: i64,
    loc: Base,
    loc_off: i64,
    loc_w: i64,
) -> bool {
    if st_dst == loc {
        return ranges_overlap(st_off, st_w, loc_off, loc_w);
    }
    !provably_disjoint(func, entry, noalias, st_dst, loc)
}

pub fn run(func: &mut Function, cfg: &ControlFlowGraph, noalias: &FxHashSet<Value>) -> usize {
    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    const MAX_ACTIVE: usize = 32;

    // Only walk single-pred chains forward from entry (or fresh from each multi-pred block).
    let mut visited: FxHashSet<Block> = FxHashSet::default();
    let mut dead: Vec<Inst> = Vec::new();
    let mut stack: Vec<(Block, Vec<ActiveStore>)> = Vec::new();

    for start in func.layout.blocks().collect::<Vec<_>>() {
        if visited.contains(&start) {
            continue;
        }
        let mut preds = cfg.pred_iter(start);
        let is_start = start == entry || {
            let p0 = preds.next();
            let p1 = preds.next();
            p0.is_none() || p1.is_some()
        };
        if !is_start {
            continue;
        }
        stack.push((start, Vec::new()));
        while let Some((b, mut active)) = stack.pop() {
            if !visited.insert(b) {
                continue;
            }
            for inst in func.layout.block_insts(b).collect::<Vec<_>>() {
                let data = func.dfg.insts[inst];
                let op = data.opcode();
                match data {
                    InstructionData::Store {
                        opcode,
                        args,
                        flags,
                        offset,
                    } => {
                        let mf = func.dfg.mem_flags[flags];
                        let plain = mf.notrap()
                            && mf.explicit_endianness() != Some(Endianness::Big)
                            && matches!(
                                opcode,
                                Opcode::Store
                                    | Opcode::Istore8
                                    | Opcode::Istore16
                                    | Opcode::Istore32
                            );
                        let Some(w) = mem_width(func, inst) else {
                            active.clear();
                            continue;
                        };
                        let Some((dst, off)) = canon_addr(func, args[1], i32::from(offset)) else {
                            active.clear();
                            continue;
                        };
                        let val = func.dfg.resolve_aliases(args[0]);
                        let load_src = plain
                            .then(|| is_plain_le_load(func, val))
                            .flatten()
                            .filter(|&(_, _, lw)| lw == w);

                        if plain {
                            let is_redundant = active.iter().any(|a| {
                                if a.dst != dst {
                                    return false;
                                }
                                let lo_a = a.off as i128;
                                let hi_a = lo_a + a.w as i128;
                                let lo_s = off as i128;
                                let hi_s = lo_s + w as i128;
                                if lo_s < lo_a || hi_s > hi_a {
                                    return false;
                                }
                                match (a.src, load_src) {
                                    (Src::Val(av), _) => lo_s == lo_a && hi_s == hi_a && av == val,
                                    (
                                        Src::Load {
                                            base: ab,
                                            off: ao,
                                            w: aw,
                                        },
                                        Some((sb, so, sw)),
                                    ) => {
                                        ab == sb
                                            && (so as i128) - (ao as i128) == lo_s - lo_a
                                            && (so as i128) >= (ao as i128)
                                            && (so as i128 + sw as i128)
                                                <= (ao as i128 + aw as i128)
                                    }
                                    _ => false,
                                }
                            });
                            if is_redundant {
                                dead.push(inst);
                                continue;
                            }
                        }

                        // Invalidate active entries whose dst or load src may be clobbered.
                        active.retain(|a| {
                            if may_clobber_loc(func, entry, noalias, dst, off, w, a.dst, a.off, a.w)
                            {
                                return false;
                            }
                            if let Src::Load {
                                base: sb,
                                off: so,
                                w: sw,
                            } = a.src
                                && may_clobber_loc(func, entry, noalias, dst, off, w, sb, so, sw)
                            {
                                return false;
                            }
                            true
                        });

                        if plain && active.len() < MAX_ACTIVE {
                            let src = match load_src {
                                Some((base, loff, lw))
                                    if !may_clobber_loc(
                                        func, entry, noalias, dst, off, w, base, loff, lw,
                                    ) =>
                                {
                                    Src::Load {
                                        base,
                                        off: loff,
                                        w: lw,
                                    }
                                }
                                _ => Src::Val(val),
                            };
                            active.push(ActiveStore {
                                dst,
                                off,
                                w,
                                src,
                            });
                        }
                    }
                    InstructionData::Load { .. } => {
                        // Loads do not modify memory.
                    }
                    _ if op.can_store() || op.is_call() || op.other_side_effects() => {
                        active.clear();
                    }
                    _ => {}
                }
            }
            // Push single-predecessor successors (inheriting `active`).
            if let Some(term) = func.layout.last_inst(b) {
                let mut succs: Vec<Block> = func.dfg.insts[term]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .map(|bc| bc.block(&func.dfg.value_lists))
                    .collect();
                succs.sort_unstable_by_key(|bk| bk.as_u32());
                succs.dedup();
                for s in succs {
                    if visited.contains(&s) {
                        continue;
                    }
                    let mut pit = cfg.pred_iter(s);
                    if let (Some(p0), None) = (pit.next(), pit.next())
                        && p0.block == b
                    {
                        stack.push((s, active.clone()));
                    }
                }
            }
        }
    }

    let n = dead.len();
    for i in dead {
        func.layout.remove_inst(i);
    }
    n
}
