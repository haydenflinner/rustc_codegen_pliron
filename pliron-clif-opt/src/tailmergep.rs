//! Parameterized tail merge (`PLIRON_TMPARAM`).
//!
//! Error/return tails that are identical modulo operand values —
//! the UTF-8 validator's ~15 `Utf8Error`-construction exits differing
//! only in tag/`error_len` immediates, or `panic_bounds_check` calls
//! differing only in index/len/`symbol_value` location — collapse to
//! `consts; jump M(args)` stubs feeding one shared copy
//! `M(p1..pk): body`. Each member keeps its block identity (and its
//! own params) so no pred edges move, and every member dominates the
//! shared block, so operands that agree stay concrete and still
//! dominate every use; operands that differ become shared-block params
//! passed by each stub. LLVM emits exactly this shape: the differing
//! materialization happens at each site and the tail is shared.
//!
//! Two operand families can differ across a group: a local const's
//! materialization (`iconst`/`f32const`/`f64const`/`symbol_value`/
//! `func_addr`/`tls_value` — immediates masked in the shape key and
//! re-cloned per stub), and an operand value defined outside the block
//! (normalized to `{V}`). Positions whose operand types differ across
//! members cannot take one param type and break the group. Call
//! terminators are weighted 3 in the profitability model: each
//! `try_call` site is an exception-table entry and a fixed-arg
//! boundary, so merging panic tails pays for the stub jumps alone.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    types::Type, Block, BlockArg, Function, Inst, InstBuilder, InstructionData, Opcode, Value,
};
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_INSTS: usize = 32;
/// Branch-arg marker for an occurrence in `inst_args` (not a bc index).
const ARG: u32 = u32::MAX;

/// Insts that materialize a constant from immediates only — `iconst`,
/// float consts, and global-address consts (`symbol_value`/`func_addr`/
/// `tls_value`). Panic tails differ only in the `symbol_value` source
/// location, so these belong in the same mask/remat family.
fn is_const(func: &Function, i: Inst) -> bool {
    matches!(
        func.dfg.insts[i],
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            ..
        } | InstructionData::UnaryIeee32 { .. }
            | InstructionData::UnaryIeee64 { .. }
            | InstructionData::UnaryGlobalValue {
                opcode: Opcode::SymbolValue | Opcode::FuncAddr | Opcode::TlsValue,
                ..
            }
    )
}

/// Block each value is used in (None when used in several) — mirrors
/// `tailmerge`'s defs-local check.
fn use_blocks(func: &Function) -> FxHashMap<Value, Option<Block>> {
    let mut m: FxHashMap<Value, Option<Block>> = Default::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                let e = m.entry(func.dfg.resolve_aliases(v)).or_insert(Some(b));
                if *e != Some(b) {
                    *e = None;
                }
            }
        }
    }
    m
}

struct Member {
    block: Block,
    insts: Vec<Inst>,
    /// Local const-materializing defs in inst order: (inst position,
    /// the member's own inst — cloned into the stub on merge).
    locals: Vec<(usize, Inst)>,
    /// External operand occurrences, in scan order:
    /// (inst position, bc index or `ARG`, arg index, resolved value).
    exts: Vec<(u32, u32, u32, Value)>,
}

/// Shape key: local defs positional, local `iconst` immediates masked,
/// external `iconst` operands normalized to `{C}`.
fn key_of(func: &Function, b: Block) -> Option<(String, Member)> {
    if Some(b) == func.layout.entry_block() {
        return None;
    }
    let insts: Vec<Inst> = func.layout.block_insts(b).collect();
    let &last = insts.last()?;
    if insts.len() > MAX_INSTS || !func.dfg.insts[last].opcode().is_terminator() {
        return None;
    }
    let mut local: FxHashMap<Value, usize> = FxHashMap::default();
    for &i in &insts {
        for &r in func.dfg.inst_results(i) {
            let n = local.len();
            local.insert(r, n);
        }
    }
    let mut m = Member {
        block: b,
        insts: insts.clone(),
        locals: vec![],
        exts: vec![],
    };
    let mut s = if func.layout.is_cold(b) {
        String::from("cold\n")
    } else {
        String::new()
    };
    for (ii, &i) in insts.iter().enumerate() {
        // Every non-local operand is a candidate param: positions where
        // members disagree are passed per-stub (the value's def
        // dominates the member block, hence its tail `jump`).
        for (ai, &v) in func.dfg.inst_args(i).iter().enumerate() {
            let v = func.dfg.resolve_aliases(v);
            if !local.contains_key(&v) {
                m.exts.push((ii as u32, ARG, ai as u32, v));
            }
        }
        for (bci, bc) in func
            .dfg
            .insts[i]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            for (ai, a) in bc.args(&func.dfg.value_lists).enumerate() {
                match a {
                    BlockArg::Value(v) => {
                        let v = func.dfg.resolve_aliases(v);
                        if !local.contains_key(&v) {
                            m.exts.push((ii as u32, bci as u32, ai as u32, v));
                        }
                    }
                    // `retN`/`exnN` are positional — same-shape members
                    // carry identical indices, so the literal text in
                    // the key already covers them.
                    _ => {}
                }
            }
        }
        if is_const(func, i) {
            let Some(&r) = func.dfg.inst_results(i).first() else {
                return None;
            };
            m.locals.push((ii, i));
            {
                use std::fmt::Write as _;
                let _ = writeln!(s, "%{} = CONST {:?}", local[&r], func.dfg.value_type(r));
            }
            continue;
        }
        // `display_inst` appends `; vN = K` resolved-const comments —
        // they reintroduce the masked immediates, so cut them first.
        let full = func.dfg.display_inst(i).to_string();
        let text = full.split(';').next().unwrap_or("");
        let mut tok = String::new();
        let flush = |tok: &mut String, s: &mut String| {
            if let Some(n) = tok.strip_prefix('v').and_then(|d| d.parse::<u32>().ok()) {
                let v = func.dfg.resolve_aliases(Value::from_u32(n));
                if let Some(&k) = local.get(&v) {
                    use std::fmt::Write as _;
                    let _ = write!(s, "%{k}");
                } else {
                    s.push_str("{V}");
                }
            } else {
                s.push_str(tok);
            }
            tok.clear();
        };
        for c in text.chars() {
            if c.is_ascii_alphanumeric() || c == '_' {
                tok.push(c);
            } else {
                flush(&mut tok, &mut s);
                s.push(c);
            }
        }
        flush(&mut tok, &mut s);
        s.push('\n');
    }
    Some((s, m))
}

/// Do two local const-materializing insts produce the same constant?
fn const_eq(func: &Function, a: Inst, b: Inst) -> bool {
    match (&func.dfg.insts[a], &func.dfg.insts[b]) {
        (
            InstructionData::UnaryImm { imm: a, .. },
            InstructionData::UnaryImm { imm: b, .. },
        ) => a.bits() == b.bits(),
        (
            InstructionData::UnaryIeee32 { imm: a, .. },
            InstructionData::UnaryIeee32 { imm: b, .. },
        ) => a.bits() == b.bits(),
        (
            InstructionData::UnaryIeee64 { imm: a, .. },
            InstructionData::UnaryIeee64 { imm: b, .. },
        ) => a.bits() == b.bits(),
        (
            InstructionData::UnaryGlobalValue {
                global_value: a, ..
            },
            InstructionData::UnaryGlobalValue {
                global_value: b, ..
            },
        ) => a == b,
        _ => false,
    }
}

enum Slot {
    /// `locals` index whose constant differs across members.
    Local(usize, Type),
    /// `exts` index whose value differs across members.
    Ext(usize, Type),
}

/// Returns the number of stubs installed.
pub fn run(func: &mut Function) -> usize {
    run_with_skip(func, None)
}

pub fn run_with_skip(
    func: &mut Function,
    skip_loop_blocks: Option<&FxHashSet<Block>>,
) -> usize {
    run_with_opts(func, pliron_cfg::env_is("PLIRON_TMPARAM_DEDUP", "1"), skip_loop_blocks)
}

/// [`run`], with `dedup`: external operands that agree member by member
/// share one param.
pub fn run_with(func: &mut Function, dedup: bool) -> usize {
    run_with_opts(func, dedup, None)
}

fn run_with_opts(
    func: &mut Function,
    dedup: bool,
    skip_loop_blocks: Option<&FxHashSet<Block>>,
) -> usize {
    // The text keys cost one `display_inst` per inst of every block, and
    // nearly every block is alone in its group. `coarse_key` is a function
    // of the text key, so a block alone under it is alone under the text
    // key too: only blocks that share a coarse key are keyed for real.
    // That gives the same groups of two or more, but iterated in another
    // order, and the order is the order the merges are applied in (block
    // and value numbering). One merge or none is the same either way;
    // with two or more, key every block as before.
    let mut coarse: FxHashMap<u64, u32> = FxHashMap::default();
    let ck: Vec<(Block, Option<u64>)> = func
        .layout
        .blocks()
        .map(|b| {
            let skip = skip_loop_blocks
                .is_some_and(|s| !func.layout.is_cold(b) && s.contains(&b));
            (b, if skip { None } else { coarse_key(func, b) })
        })
        .collect();
    for &(_, k) in &ck {
        if let Some(k) = k {
            *coarse.entry(k).or_default() += 1;
        }
    }
    let cand: Vec<Block> = ck
        .iter()
        .filter(|&&(_, k)| k.is_some_and(|k| coarse[&k] >= 2))
        .map(|&(b, _)| b)
        .collect();
    if cand.is_empty() {
        return 0;
    }
    let uses = use_blocks(func);
    let mut groups: FxHashMap<String, Vec<Member>> = FxHashMap::default();
    for &b in &cand {
        if let Some((k, m)) = key_of(func, b) {
            groups.entry(k).or_default().push(m);
        }
    }
    let mut merges = plan_merges(func, groups, &uses);
    if merges.len() >= 2 {
        let mut groups: FxHashMap<String, Vec<Member>> = FxHashMap::default();
        for b in func.layout.blocks() {
            if skip_loop_blocks.is_some_and(|s| !func.layout.is_cold(b) && s.contains(&b)) {
                continue;
            }
            if let Some((k, m)) = key_of(func, b) {
                groups.entry(k).or_default().push(m);
            }
        }
        merges = plan_merges(func, groups, &uses);
    }
    apply_merges(func, merges, dedup)
}

/// A hash of what `key_of`'s text spells out for certain: coldness, the
/// inst count, each inst's opcode (a local constant: its type), and a
/// `jump`/`brif`'s destination blocks. Two blocks with one text key have
/// one coarse key; `None` where `key_of` is `None` up front.
fn coarse_key(func: &Function, b: Block) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    if Some(b) == func.layout.entry_block() {
        return None;
    }
    let last = func.layout.last_inst(b)?;
    if !func.dfg.insts[last].opcode().is_terminator() {
        return None;
    }
    let mut h = rustc_hash::FxHasher::default();
    func.layout.is_cold(b).hash(&mut h);
    let mut n = 0usize;
    for i in func.layout.block_insts(b) {
        n += 1;
        if n > MAX_INSTS {
            return None;
        }
        if is_const(func, i) {
            0u8.hash(&mut h);
            if let Some(&r) = func.dfg.inst_results(i).first() {
                func.dfg.value_type(r).hash(&mut h);
            }
            continue;
        }
        1u8.hash(&mut h);
        func.dfg.insts[i].opcode().hash(&mut h);
        match func.dfg.insts[i] {
            InstructionData::Jump { destination, .. } => {
                destination.block(&func.dfg.value_lists).hash(&mut h);
            }
            InstructionData::Brif { blocks, .. } => {
                for bc in blocks {
                    bc.block(&func.dfg.value_lists).hash(&mut h);
                }
            }
            _ => {}
        }
    }
    n.hash(&mut h);
    Some(h.finish())
}

fn plan_merges(
    func: &Function,
    groups: FxHashMap<String, Vec<Member>>,
    uses: &FxHashMap<Value, Option<Block>>,
) -> Vec<(Vec<Member>, Vec<Slot>)> {
    let mut merges: Vec<(Vec<Member>, Vec<Slot>)> = vec![];
    'grp: for members in groups.into_values() {
        if members.len() < 2 {
            continue;
        }
        // Every result's uses must stay inside its member — the body is
        // deleted and the value would dangle.
        let group: FxHashSet<Block> = members.iter().map(|m| m.block).collect();
        for m in &members {
            let inside: FxHashSet<Value> = m
                .insts
                .iter()
                .flat_map(|&i| func.dfg.inst_results(i))
                .copied()
                .collect();
            if !inside
                .iter()
                .all(|v| uses.get(v).is_none_or(|&u| u == Some(m.block)))
            {
                continue 'grp;
            }
            // No operand may be defined inside a group member — the
            // stub deletes its body.
            for &i in &m.insts {
                for v in func.dfg.inst_args(i) {
                    let v = func.dfg.resolve_aliases(*v);
                    if inside.contains(&v) {
                        continue;
                    }
                    if let Some(d) = func.dfg.resolved_value_def(v).inst() {
                        if group.contains(&func.layout.inst_block(d).unwrap_or(m.block)) {
                            continue 'grp;
                        }
                    }
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        if let BlockArg::Value(v) = a {
                            let v = func.dfg.resolve_aliases(v);
                            if inside.contains(&v) {
                                continue;
                            }
                            if let Some(d) = func.dfg.resolved_value_def(v).inst() {
                                if group
                                    .contains(&func.layout.inst_block(d).unwrap_or(m.block))
                                {
                                    continue 'grp;
                                }
                            }
                        }
                    }
                }
            }
        }
        let m0 = &members[0];
        let mut slots = vec![];
        for j in 0..m0.locals.len() {
            if members
                .iter()
                .any(|m| !const_eq(func, m.locals[j].1, m0.locals[j].1))
            {
                let r = func.dfg.inst_results(m0.locals[j].1)[0];
                slots.push(Slot::Local(j, func.dfg.value_type(r)));
            }
        }
        for j in 0..m0.exts.len() {
            let ty = func.dfg.value_type(m0.exts[j].3);
            // Operand types are not part of the shape key (`uextend.i32
            // v.i8` prints like `uextend.i32 v.i32`), so a position whose
            // types disagree across members cannot take one param type.
            if members
                .iter()
                .any(|m| func.dfg.value_type(m.exts[j].3) != ty)
            {
                continue 'grp;
            }
            if members.iter().any(|m| m.exts[j].3 != m0.exts[j].3) {
                slots.push(Slot::Ext(j, ty));
            }
        }
        // Identical-modulo-numbering tails are `tailmerge`'s job.
        if slots.is_empty() {
            continue;
        }
        let n_local = slots.iter().filter(|s| matches!(s, Slot::Local(..))).count();
        // before: n * W; after: n * (remat consts + jump) + shared body
        // (W - n_local). Calls are weighted 3: each `try_call` site is
        // also an exception-table entry and a fixed-arg boundary —
        // merging panic tails pays for the stub jumps alone.
        let w = |i: Inst| -> usize {
            if func.dfg.insts[i].opcode().is_call() {
                3
            } else {
                1
            }
        };
        let w_body: usize = m0.insts.iter().map(|&i| w(i)).sum();
        let n = members.len();
        if n * w_body <= n * (n_local + 1) + (w_body - n_local) {
            continue;
        }
        merges.push((members, slots));
    }
    merges
}

fn apply_merges(func: &mut Function, merges: Vec<(Vec<Member>, Vec<Slot>)>, dedup: bool) -> usize {
    if merges.is_empty() {
        return 0;
    }
    let mut stubs = 0;
    for (members, slots) in merges {
        if !pliron_cfg::bisect("tailmergep") {
            continue;
        }
        let m0 = &members[0];
        let mb = func.dfg.make_block();
        func.layout.insert_block_after(mb, m0.block);
        if func.layout.is_cold(m0.block) {
            func.layout.set_cold(mb);
        }
        // One param per distinct value tuple: external operands that
        // agree member by member (a tail storing a struct through one
        // `sret` pointer seven times) share a param instead of taking
        // one each, which regalloc then gives seven registers and moves
        // (`PLIRON_TMPARAM_DEDUP=1`, opt-in).
        let mut uniq: Vec<usize> = Vec::new();
        let mut by_key: FxHashMap<Vec<Value>, usize> = FxHashMap::default();
        let mut params: Vec<Value> = Vec::with_capacity(slots.len());
        for (si, s) in slots.iter().enumerate() {
            match s {
                Slot::Ext(j, _) if dedup => {
                    let key: Vec<Value> = members.iter().map(|m| m.exts[*j].3).collect();
                    if let Some(&first) = by_key.get(&key) {
                        params.push(params[first]);
                        continue;
                    }
                    by_key.insert(key, si);
                }
                _ => {}
            }
            let ty = match s {
                Slot::Local(_, ty) | Slot::Ext(_, ty) => *ty,
            };
            params.push(func.dfg.append_block_param(mb, ty));
            uniq.push(si);
        }
        // Clone member 0's body into `mb`: differing local iconsts are
        // skipped and their results seed the value map with the param;
        // differing ext-const operands are rewritten by position after.
        let skip: FxHashSet<usize> = slots
            .iter()
            .filter_map(|s| match s {
                Slot::Local(j, _) => Some(m0.locals[*j].0),
                _ => None,
            })
            .collect();
        let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
        for (si, s) in slots.iter().enumerate() {
            if let Slot::Local(j, _) = s {
                let r = func.dfg.inst_results(m0.locals[*j].1)[0];
                vmap.insert(r, params[si]);
            }
        }
        let alias: FxHashMap<Value, Value> = m0
            .insts
            .iter()
            .flat_map(|&i| func.dfg.inst_values(i))
            .map(|v| (v, func.dfg.resolve_aliases(v)))
            .collect();
        let mut cloned: Vec<Option<Inst>> = vec![None; m0.insts.len()];
        for (ii, &i) in m0.insts.iter().enumerate() {
            if skip.contains(&ii) {
                continue;
            }
            let ni = func.dfg.clone_inst(i);
            func.set_srcloc(ni, func.srcloc(i));
            let dfg = &mut func.dfg;
            let mut data = dfg.insts[ni];
            for d in
                data.branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            {
                *d = d.deep_clone(&mut dfg.value_lists);
            }
            let dfg = &mut func.dfg;
            data.map_values(
                &mut dfg.value_lists,
                &mut dfg.jump_tables,
                &mut dfg.exception_tables,
                |v| {
                    let v = *alias.get(&v).unwrap_or(&v);
                    *vmap.get(&v).unwrap_or(&v)
                },
            );
            func.dfg.insts[ni] = data;
            func.layout.append_inst(ni, mb);
            for (&o, &nv) in func
                .dfg
                .inst_results(i)
                .iter()
                .zip(func.dfg.inst_results(ni))
            {
                vmap.insert(o, nv);
            }
            cloned[ii] = Some(ni);
        }
        for (si, s) in slots.iter().enumerate() {
            if let Slot::Ext(j, _) = s {
                let (ii, bci, ai, _) = m0.exts[*j];
                let ni = cloned[ii as usize].unwrap();
                if bci == ARG {
                    func.dfg.inst_args_mut(ni)[ai as usize] = params[si];
                } else {
                    let dfg = &mut func.dfg;
                    let mut data = dfg.insts[ni];
                    let mut k = 0u32;
                    data.branch_destination_mut(
                        &mut dfg.jump_tables,
                        &mut dfg.exception_tables,
                    )[bci as usize]
                        .update_args(&mut dfg.value_lists, |a| {
                            let r = if k == ai {
                                BlockArg::Value(params[si])
                            } else {
                                a
                            };
                            k += 1;
                            r
                        });
                    dfg.insts[ni] = data;
                }
            }
        }
        // Each member shrinks to `iconsts; jump mb(args)` — the block
        // keeps its identity so preds need no retargeting.
        for m in &members {
            for &i in &m.insts {
                func.layout.remove_inst(i);
            }
            let mut pos = FuncCursor::new(func).at_bottom(m.block);
            let mut args = vec![];
            for &si in &uniq {
                match &slots[si] {
                    Slot::Local(j, _) => {
                        let ni = pos.func.dfg.clone_inst(m.locals[*j].1);
                        pos.insert_inst(ni);
                        args.push(pos.func.dfg.inst_results(ni)[0]);
                    }
                    Slot::Ext(j, _) => args.push(m.exts[*j].3),
                }
            }
            let args: Vec<BlockArg> = args.iter().map(|&v| BlockArg::from(v)).collect();
            pos.ins().jump(mb, &args);
            stubs += 1;
        }
    }
    stubs
}
