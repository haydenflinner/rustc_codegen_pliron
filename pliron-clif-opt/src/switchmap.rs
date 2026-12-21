//! Switch to arithmetic (the linear case of LLVM `simplifycfg`'s
//! switch-to-lookup-table). A `br_table` whose live entries all reach one
//! block, passing the same values or constants linear in the index, becomes
//! `idx * s + b` and one bounds test, or none when the default is
//! `unreachable`. Entries that only reach `unreachable` are don't-cares. A
//! common `return` (tail duplication copies it into every case) counts as one
//! target too.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, TrapCode,
    Type, Value, ValueDef, types,
};
use rustc_hash::FxHashMap;

use crate::unreach::UNREACHABLE;

#[derive(Clone, Copy, PartialEq)]
enum Arg {
    Same(Value),
    Const(u64),
}

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Block(Block),
    Return,
}

#[derive(Clone, Copy)]
enum Lin {
    Same(Value),
    Map { s: u64, b: u64 },
}

fn unreachable_block(func: &Function, b: Block) -> bool {
    let mut it = func.layout.block_insts(b);
    match (it.next(), it.next()) {
        (Some(i), None) => matches!(
            func.dfg.insts[i],
            InstructionData::Trap { opcode: Opcode::Trap, code }
                if code == TrapCode::unwrap_user(UNREACHABLE)
        ),
        _ => false,
    }
}

fn iconst(func: &Function, v: Value) -> Option<u64> {
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits() as u64),
        _ => None,
    }
}

fn values(func: &Function, bc: BlockCall) -> Option<Vec<Value>> {
    bc.args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect()
}

/// Where entry `bc` of `src`'s table ends up: through its target when that
/// holds only `iconst`s and a `jump` and only `src` reaches it. `Some(None)`
/// for an entry that only reaches `unreachable`.
fn resolve(
    func: &Function,
    cfg: &ControlFlowGraph,
    src: Block,
    bc: BlockCall,
    unconfined: &FxHashMap<Block, bool>,
) -> Option<Option<(Target, Vec<(Arg, Type)>)>> {
    let t = bc.block(&func.dfg.value_lists);
    let direct = values(func, bc)?;
    if direct.is_empty() && unreachable_block(func, t) {
        return Some(None);
    }
    let arg = |v: Value, local: &FxHashMap<Value, u64>| {
        let a = local
            .get(&v)
            .copied()
            .or_else(|| iconst(func, v))
            .map_or(Arg::Same(v), Arg::Const);
        (a, func.dfg.value_type(v))
    };
    if direct.is_empty()
        && func.dfg.num_block_params(t) == 0
        && cfg.pred_iter(t).all(|p| p.block == src)
        && !unconfined.get(&t).copied().unwrap_or(false)
    {
        let mut local = FxHashMap::default();
        for i in func.layout.block_insts(t) {
            match func.dfg.insts[i] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => {
                    local.insert(func.dfg.first_result(i), imm.bits() as u64);
                }
                InstructionData::Jump { destination, .. } => {
                    let vs = values(func, destination)?;
                    let d = destination.block(&func.dfg.value_lists);
                    let args = vs.into_iter().map(|v| arg(v, &local)).collect();
                    return Some(Some((Target::Block(d), args)));
                }
                InstructionData::MultiAry {
                    opcode: Opcode::Return,
                    ..
                } => {
                    let args = func
                        .dfg
                        .inst_args(i)
                        .iter()
                        .map(|&v| arg(func.dfg.resolve_aliases(v), &local))
                        .collect();
                    return Some(Some((Target::Return, args)));
                }
                _ => break,
            }
        }
    }
    let none = FxHashMap::default();
    Some(Some((
        Target::Block(t),
        direct.into_iter().map(|v| arg(v, &none)).collect(),
    )))
}

/// Per-block: true when some value defined in the block is used outside it.
/// One whole-function pass — a per-block scan would be O(blocks x insts),
/// which is quadratic on giant `br_table` dispatch functions.
fn unconfined_blocks(func: &Function) -> FxHashMap<Block, bool> {
    let mut def_blk: FxHashMap<Value, Block> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for &r in func.dfg.inst_results(i) {
                def_blk.insert(func.dfg.resolve_aliases(r), b);
            }
        }
    }
    let mut out = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let mut note = |v: Value| {
                if let Some(&d) = def_blk.get(&func.dfg.resolve_aliases(v)) {
                    if d != b {
                        out.insert(d, true);
                    }
                }
            };
            func.dfg.inst_args(i).iter().for_each(|&v| note(v));
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        note(v);
                    }
                }
            }
        }
    }
    out
}

fn plan(
    func: &Function,
    cfg: &ControlFlowGraph,
    src: Block,
    entries: &[BlockCall],
    unconfined: &FxHashMap<Block, bool>,
) -> Option<(Target, Vec<(Lin, Type)>)> {
    let mut care: Vec<(u64, Target, Vec<(Arg, Type)>)> = Vec::new();
    for (i, &bc) in entries.iter().enumerate() {
        if let Some((b, a)) = resolve(func, cfg, src, bc, unconfined)? {
            care.push((i as u64, b, a));
        }
    }
    let (i0, dest, a0) = care.first()?.clone();
    if care
        .iter()
        .any(|(_, b, a)| *b != dest || a.len() != a0.len())
    {
        return None;
    }
    let mut out = Vec::new();
    for (k, &(first, ty)) in a0.iter().enumerate() {
        if care.iter().any(|c| c.2[k].1 != ty) {
            return None;
        }
        match first {
            Arg::Same(v) => {
                if care.iter().any(|c| c.2[k].0 != Arg::Same(v)) {
                    return None;
                }
                out.push((Lin::Same(v), ty));
            }
            Arg::Const(_) => {
                if !ty.is_int() || ty.bits() > 64 {
                    return None;
                }
                let w = ty.bits();
                let m = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
                let sx = |c: u64| ((c << (64 - w)) as i64 >> (64 - w)) as i128;
                let mut consts = Vec::new();
                for c in &care {
                    let Arg::Const(ci) = c.2[k].0 else {
                        return None;
                    };
                    consts.push((c.0, ci & m));
                }
                let c0 = consts[0].1;
                let s = match consts.get(1) {
                    Some(&(i1, c1)) => {
                        let (d, di) = (sx(c1) - sx(c0), (i1 - i0) as i128);
                        if d % di != 0 {
                            return None;
                        }
                        (d / di) as u64 & m
                    }
                    None => 0,
                };
                let b = c0.wrapping_sub(i0.wrapping_mul(s)) & m;
                if consts
                    .iter()
                    .any(|&(i, c)| b.wrapping_add(i.wrapping_mul(s)) & m != c)
                {
                    return None;
                }
                out.push((Lin::Map { s, b }, ty));
            }
        }
    }
    Some((dest, out))
}

fn rewrite(
    func: &mut Function,
    term: Inst,
    idx: Value,
    len: usize,
    dest: Target,
    lins: &[(Lin, Type)],
    dflt: BlockCall,
) {
    let dflt_block = dflt.block(&func.dfg.value_lists);
    let dflt_args: Vec<BlockArg> = dflt.args(&func.dfg.value_lists).collect();
    let dead_default = dflt_args.is_empty() && unreachable_block(func, dflt_block);
    let ity = func.dfg.value_type(idx);
    let mut pos = FuncCursor::new(func).at_inst(term);
    let mut args = Vec::new();
    for &(l, ty) in lins {
        let v = match l {
            Lin::Same(v) => v,
            Lin::Map { s, b } => {
                if s == 0 {
                    // `iconst` tops out at i64; zero-extend the u64 offset
                    // for a wider target type.
                    let k = pos.ins().iconst(types::I64, b as i64);
                    if ty.bits() > 64 {
                        pos.ins().uextend(ty, k)
                    } else if ty.bits() == 64 {
                        k
                    } else {
                        pos.ins().ireduce(ty, k)
                    }
                } else {
                    let x = if ity.bits() < ty.bits() {
                        pos.ins().uextend(ty, idx)
                    } else if ity.bits() > ty.bits() {
                        pos.ins().ireduce(ty, idx)
                    } else {
                        idx
                    };
                    let x = if s == 1 {
                        x
                    } else {
                        pos.ins().imul_imm_u(x, s as i64)
                    };
                    if b == 0 {
                        x
                    } else {
                        pos.ins().iadd_imm_u(x, b as i64)
                    }
                }
            }
        };
        args.push(BlockArg::Value(v));
    }
    let dest = match dest {
        Target::Block(d) => d,
        Target::Return if dead_default => {
            let vals: Vec<Value> = args.iter().map(|a| a.as_value().unwrap()).collect();
            pos.func.replace(term).return_(&vals);
            return;
        }
        Target::Return => {
            let r = pos.func.dfg.make_block();
            pos.func.layout.append_block(r);
            let ps: Vec<Value> = lins
                .iter()
                .map(|&(_, ty)| pos.func.dfg.append_block_param(r, ty))
                .collect();
            let mut rp = FuncCursor::new(pos.func).at_bottom(r);
            rp.ins().return_(&ps);
            pos = FuncCursor::new(rp.func).at_inst(term);
            r
        }
    };
    if dead_default {
        pos.func.replace(term).jump(dest, &args);
    } else {
        let c = pos
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThan, idx, len as i64);
        pos.func
            .replace(term)
            .brif(c, dest, &args, dflt_block, &dflt_args);
    }
}

pub fn run(func: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let mut unconfined: Option<FxHashMap<Block, bool>> = None;
    let mut todo = Vec::new();
    for src in func.layout.blocks() {
        let Some(term) = func.layout.last_inst(src) else {
            continue;
        };
        let InstructionData::BranchTable { arg, table, .. } = func.dfg.insts[term] else {
            continue;
        };
        let jt = &func.dfg.jump_tables[table];
        let entries = jt.as_slice().to_vec();
        if entries.len() < 2 {
            continue;
        }
        let unconfined = unconfined.get_or_insert_with(|| unconfined_blocks(func));
        if let Some((dest, lins)) = plan(func, &cfg, src, &entries, unconfined) {
            todo.push((term, arg, entries.len(), dest, lins, jt.default_block()));
        }
    }
    let n = todo.len();
    for (term, idx, len, dest, lins, dflt) in todo {
        rewrite(func, term, idx, len, dest, &lins, dflt);
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::types;
    use cranelift_codegen::ir::{AbiParam, JumpTableData, Signature, UserFuncName};
    use cranelift_codegen::isa::CallConv;
    use cranelift_codegen::settings::{self, Flags};

    #[test]
    fn folds_eqtree_linear_offset_table() {
        // Mirror `Error::io_error_kind`'s post-eqtree `br_table`:
        //   idx = x - 1
        //   br_table idx, default, [merge(1), merge(2), ..., merge(42)]
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I32));
        sig.returns.push(AbiParam::new(types::I8));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

        let entry = func.dfg.make_block();
        let merge = func.dfg.make_block();
        let dflt = func.dfg.make_block();
        for b in [entry, merge, dflt] {
            func.layout.append_block(b);
        }
        let x = func.dfg.append_block_param(entry, types::I32);
        let mv = func.dfg.append_block_param(merge, types::I8);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(entry);
            let idx = pos.ins().iadd_imm_s(x, -1);
            let dcall = cranelift_codegen::ir::BlockCall::new(dflt, [], &mut pos.func.dfg.value_lists);
            let mut entries = Vec::with_capacity(42);
            for k in 1..=42i64 {
                let c = pos.ins().iconst(types::I8, k);
                let bc = cranelift_codegen::ir::BlockCall::new(
                    merge,
                    [BlockArg::Value(c)],
                    &mut pos.func.dfg.value_lists,
                );
                entries.push(bc);
            }
            let tbl = pos.func.create_jump_table(JumpTableData::new(dcall, &entries));
            pos.ins().br_table(idx, tbl);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(merge);
            pos.ins().return_(&[mv]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(dflt);
            let m1 = pos.ins().iconst(types::I8, -1);
            pos.ins().return_(&[m1]);
        }

        let n = run(&mut func);
        assert_eq!(n, 1, "expected switchmap to fold linear eqtree br_table");
        let text = func.display().to_string();
        assert!(!text.contains("br_table"), "br_table should be gone:\n{text}");
        assert!(text.contains("icmp ult") && text.contains("brif"), "{text}");
        let flags = Flags::new(settings::builder());
        cranelift_codegen::verify_function(&func, &flags).unwrap_or_else(|e| panic!("{e}\n{text}"));
    }
}
