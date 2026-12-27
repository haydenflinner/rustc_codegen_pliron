//! Post-`ivcmp` single-compare 2x scalar tail unroll (`PLIRON_SCALAR_UNROLL2=1`, opt-in).
//!
//! Targets small single-block counted loops already canonicalized by `ivcmp`
//! (`i' = i + 1; icmp ne|eq i', bound; brif`), such as `from_iter`'s
//! `to_ascii_lowercase` loop (avg ~7.5 bytes/call). Unlike `punroll`'s
//! pre-`ivcmp` `PLIRON_PUNROLL_COUNTED_SHORT=2` attempt (which hit `BASEINV`
//! and emitted two compares per 2 bytes, regressing `+203k`), this pass emits
//! **one** `cmp lim, i; jb loop` (`lim = bound - 1`) per 2 elements:
//!
//! ```text
//! pre:    if i0 <u bound && bound - i0 >=u 2 { lim = bound - 1; jump u_hdr(i0) }
//!         else { jump h(i0) }
//! u_hdr:  body(i); body(i + 1); i2 = i + 2;
//!         brif (i2 <u lim), u_hdr(i2), u_tail(i2)
//! u_tail: brif (i2 <u bound), h(i2), exit(...)
//! ```
//!
//! Sound for all `(i0, bound)` mod `2^W`, including `bound == 0` and
//! `bound == u64::MAX`: if `i0 >=u bound`, the untouched rolled loop runs.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::instructions::InstructionMapper;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Constant, DynamicStackSlot, ExceptionTable, FuncRef, Function,
    GlobalValue, Immediate, Inst, InstBuilder, InstructionData, JumpTable, Opcode, SigRef,
    StackSlot, Type, Value, ValueDef, ValueList, types,
};
use cranelift_codegen::loop_analysis::LoopAnalysis;
use rustc_hash::FxHashMap;

const MAX_BODY_INSTS: usize = 14;

struct Map<'a> {
    func: &'a mut Function,
    vmap: &'a FxHashMap<Value, Value>,
}

impl InstructionMapper for Map<'_> {
    fn map_value(&mut self, v: Value) -> Value {
        let v = self.func.dfg.resolve_aliases(v);
        self.vmap.get(&v).copied().unwrap_or(v)
    }
    fn map_value_list(&mut self, value_list: ValueList) -> ValueList {
        let mut out = ValueList::new();
        let vals: Vec<Value> = value_list.as_slice(&self.func.dfg.value_lists).to_vec();
        for v in vals {
            out.push(self.map_value(v), &mut self.func.dfg.value_lists);
        }
        out
    }
    fn map_global_value(&mut self, gv: GlobalValue) -> GlobalValue {
        gv
    }
    fn map_jump_table(&mut self, jt: JumpTable) -> JumpTable {
        jt
    }
    fn map_exception_table(&mut self, et: ExceptionTable) -> ExceptionTable {
        et
    }
    fn map_block_call(&mut self, bc: BlockCall) -> BlockCall {
        bc
    }
    fn map_block(&mut self, b: Block) -> Block {
        b
    }
    fn map_func_ref(&mut self, r: FuncRef) -> FuncRef {
        r
    }
    fn map_sig_ref(&mut self, r: SigRef) -> SigRef {
        r
    }
    fn map_stack_slot(&mut self, s: StackSlot) -> StackSlot {
        s
    }
    fn map_dynamic_stack_slot(&mut self, s: DynamicStackSlot) -> DynamicStackSlot {
        s
    }
    fn map_constant(&mut self, c: Constant) -> Constant {
        c
    }
    fn map_immediate(&mut self, i: Immediate) -> Immediate {
        i
    }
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

fn clone_body(
    func: &mut Function,
    insts: &[Inst],
    dst: Block,
    vmap: &mut FxHashMap<Value, Value>,
) {
    for &ii in insts {
        let src = func.dfg.insts[ii];
        let data = {
            let mut m = Map { func, vmap };
            src.map(&mut m)
        };
        let ni = func.dfg.make_inst(data);
        let ctv = func.dfg.ctrl_typevar(ii);
        func.set_srcloc(ni, func.srcloc(ii));
        func.dfg.make_inst_results(ni, ctv);
        func.layout.append_inst(ni, dst);
        for (&o, &nv) in func
            .dfg
            .inst_results(ii)
            .iter()
            .zip(func.dfg.inst_results(ni).iter())
        {
            vmap.insert(func.dfg.resolve_aliases(o), nv);
        }
    }
}

struct Cand {
    h: Block,
    entry_edges: Vec<(Inst, usize, Value)>,
    iv: Value,
    iv_next: Value,
    ty: Type,
    bound: Value,
    exit_blk: Block,
    exit_args: Vec<BlockArg>,
    body_insts: Vec<Inst>,
    step_inst: Inst,
    cmp_inst: Inst,
}

fn find_cand(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
) -> Option<Cand> {
    for lp in la.loops() {
        let h = la.loop_header(lp);
        // Single-block loop only.
        if func
            .layout
            .blocks()
            .filter(|&b| la.is_in_loop(b, lp))
            .count()
            != 1
        {
            continue;
        }
        let params = func.dfg.block_params(h);
        if params.len() != 1 {
            continue;
        }
        let iv = params[0];
        let ty = func.dfg.value_type(iv);
        if !matches!(ty, types::I32 | types::I64) {
            continue;
        }
        let Some(term) = func.layout.last_inst(h) else {
            continue;
        };
        let InstructionData::Brif {
            arg: br_arg,
            blocks: br_blocks,
            ..
        } = func.dfg.insts[term]
        else {
            continue;
        };
        let br_arg = func.dfg.resolve_aliases(br_arg);
        let Some(cmp_inst) = func.dfg.value_def(br_arg).inst() else {
            continue;
        };
        if func.layout.inst_block(cmp_inst) != Some(h) {
            continue;
        }
        let InstructionData::IntCompare {
            cond,
            args: cmp_args,
            ..
        } = func.dfg.insts[cmp_inst]
        else {
            continue;
        };
        let (cont_bc, exit_bc) = match cond {
            IntCC::NotEqual => (br_blocks[0], br_blocks[1]),
            IntCC::Equal => (br_blocks[1], br_blocks[0]),
            _ => continue,
        };
        if cont_bc.block(&func.dfg.value_lists) != h {
            continue;
        }
        let exit_blk = exit_bc.block(&func.dfg.value_lists);
        if exit_blk == h {
            continue;
        }
        let Some(BlockArg::Value(back_v)) = cont_bc.args(&func.dfg.value_lists).next() else {
            continue;
        };
        let iv_next = func.dfg.resolve_aliases(back_v);
        let Some(step_inst) = func.dfg.value_def(iv_next).inst() else {
            continue;
        };
        if func.layout.inst_block(step_inst) != Some(h) {
            continue;
        }
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: step_args,
        } = func.dfg.insts[step_inst]
        else {
            continue;
        };
        let s0 = func.dfg.resolve_aliases(step_args[0]);
        let s1 = func.dfg.resolve_aliases(step_args[1]);
        if !((s0 == iv && iconst_of(func, s1) == Some(1))
            || (s1 == iv && iconst_of(func, s0) == Some(1)))
        {
            continue;
        }
        let (ca0, ca1) = (
            func.dfg.resolve_aliases(cmp_args[0]),
            func.dfg.resolve_aliases(cmp_args[1]),
        );
        let bound = if ca0 == iv_next && ca1 != iv_next {
            ca1
        } else if ca1 == iv_next && ca0 != iv_next {
            ca0
        } else {
            continue;
        };
        // `bound` must be defined outside `h` and dominate `h`.
        let bound_ok = match func.dfg.value_def(bound) {
            ValueDef::Result(bi, _) => {
                func.layout.inst_block(bi).is_some_and(|bb| bb != h && dt.block_dominates(bb, h))
            }
            ValueDef::Param(bb, _) => bb != h && dt.block_dominates(bb, h),
            _ => false,
        };
        if !bound_ok {
            continue;
        }
        // Collect entry edges (must be non-empty).
        let mut entry_edges = Vec::new();
        let mut ok_entries = true;
        for pred in cfg.pred_iter(h) {
            if pred.block == h {
                continue;
            }
            let dests = func.dfg.insts[pred.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for (d, bc) in dests.iter().enumerate() {
                if bc.block(&func.dfg.value_lists) == h {
                    if let Some(BlockArg::Value(v)) = bc.args(&func.dfg.value_lists).next() {
                        entry_edges.push((pred.inst, d, func.dfg.resolve_aliases(v)));
                    } else {
                        ok_entries = false;
                    }
                }
            }
        }
        if !ok_entries || entry_edges.len() != 1 {
            continue;
        }
        // Only plain pure/load/store instructions in body, <= MAX_BODY_INSTS.
        let mut body_insts = Vec::new();
        let mut has_store = false;
        let mut ok_body = true;
        for ii in func.layout.block_insts(h) {
            if ii == term {
                break;
            }
            if ii == step_inst || ii == cmp_inst {
                continue;
            }
            let op = func.dfg.insts[ii].opcode();
            if op.is_call() || op.other_side_effects() || op.is_terminator() || op.is_branch() {
                ok_body = false;
                break;
            }
            if op.can_load() || op.can_store() {
                let is_nt = match func.dfg.insts[ii] {
                    InstructionData::Load { flags, .. } | InstructionData::Store { flags, .. } => {
                        func.dfg.mem_flags[flags].notrap()
                    }
                    _ => false,
                };
                if !is_nt {
                    ok_body = false;
                    break;
                }
                if op.can_store() {
                    has_store = true;
                }
            }
            // Don't unroll vector loops here.
            if func
                .dfg
                .inst_results(ii)
                .iter()
                .any(|&r| func.dfg.value_type(r).is_vector())
            {
                ok_body = false;
                break;
            }
            body_insts.push(ii);
        }
        if !ok_body || !has_store || body_insts.is_empty() || body_insts.len() > MAX_BODY_INSTS {
            continue;
        }
        // Only allow `exit_args` referencing `iv_next`, `iv`, or values defined outside `h`.
        let exit_args: Vec<BlockArg> = exit_bc.args(&func.dfg.value_lists).collect();
        let ok_exit = exit_args.iter().all(|a| match *a {
            BlockArg::Value(v) => {
                let v = func.dfg.resolve_aliases(v);
                v == iv_next
                    || v == iv
                    || match func.dfg.value_def(v) {
                        ValueDef::Result(di, _) => func.layout.inst_block(di) != Some(h),
                        ValueDef::Param(pb, _) => pb != h,
                        _ => true,
                    }
            }
            _ => true,
        });
        if !ok_exit {
            continue;
        }
        // Ensure no body inst result (other than `iv_next`/`iv` via exit_args) is used outside `h`.
        let mut ok_uses = true;
        for b in func.layout.blocks() {
            if b == h {
                continue;
            }
            for ii in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(ii) {
                    let v = func.dfg.resolve_aliases(v);
                    if let ValueDef::Result(di, _) = func.dfg.value_def(v)
                        && func.layout.inst_block(di) == Some(h)
                    {
                        ok_uses = false;
                        break;
                    }
                }
                if !ok_uses {
                    break;
                }
            }
            if !ok_uses {
                break;
            }
        }
        if !ok_uses {
            continue;
        }
        return Some(Cand {
            h,
            entry_edges,
            iv,
            iv_next,
            ty,
            bound,
            exit_blk,
            exit_args,
            body_insts,
            step_inst,
            cmp_inst,
        });
    }
    None
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
) -> usize {
    let cand = {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        find_cand(func, cfg, dt, la)
    };
    let Some(c) = cand else {
        return 0;
    };
    let (einst, edest, i0) = c.entry_edges[0];
    let pre = func.dfg.make_block();
    let u_hdr = func.dfg.make_block();
    let u_tail = func.dfg.make_block();
    let iu = func.dfg.append_block_param(u_hdr, c.ty);
    let it = func.dfg.append_block_param(u_tail, c.ty);

    let eblk = func.layout.inst_block(einst).unwrap();
    func.layout.insert_block_after(pre, eblk);
    func.layout.insert_block_after(u_hdr, pre);
    func.layout.insert_block_after(u_tail, u_hdr);

    // Retarget the entry edge from `h(i0)` to `pre`.
    {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[einst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[edest];
        *bc = BlockCall::new(pre, std::iter::empty(), &mut dfg.value_lists);
    }

    // pre: if i0 <u bound && bound - i0 >=u 2 -> u_hdr(i0), else h(i0)
    let lim = {
        let mut cur = FuncCursor::new(func).at_bottom(pre);
        let in_ord = cur.ins().icmp(IntCC::UnsignedLessThan, i0, c.bound);
        let rem = cur.ins().isub(c.bound, i0);
        let two = cur.ins().iconst(c.ty, 2);
        let ge2 = cur.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, rem, two);
        let ok = cur.ins().band(in_ord, ge2);
        let one = cur.ins().iconst(c.ty, 1);
        let lim = cur.ins().isub(c.bound, one);
        cur.ins().brif(
            ok,
            u_hdr,
            &[BlockArg::Value(i0)],
            c.h,
            &[BlockArg::Value(i0)],
        );
        lim
    };

    // u_hdr: body(iu); body(iu + 1); iu2 = iu + 2; brif (iu2 <u lim), u_hdr(iu2), u_tail(iu2)
    let mut map0: FxHashMap<Value, Value> = FxHashMap::default();
    map0.insert(c.iv, iu);
    clone_body(func, &c.body_insts, u_hdr, &mut map0);

    let iu1 = {
        let mut cur = FuncCursor::new(func).at_bottom(u_hdr);
        let one = cur.ins().iconst(c.ty, 1);
        cur.ins().iadd(iu, one)
    };
    let mut map1: FxHashMap<Value, Value> = FxHashMap::default();
    map1.insert(c.iv, iu1);
    clone_body(func, &c.body_insts, u_hdr, &mut map1);

    {
        let mut cur = FuncCursor::new(func).at_bottom(u_hdr);
        let two = cur.ins().iconst(c.ty, 2);
        let iu2 = cur.ins().iadd(iu, two);
        let cont = cur.ins().icmp(IntCC::UnsignedLessThan, iu2, lim);
        cur.ins().brif(
            cont,
            u_hdr,
            &[BlockArg::Value(iu2)],
            u_tail,
            &[BlockArg::Value(iu2)],
        );
    }

    // u_tail: brif (it <u bound), h(it), exit(...)
    let tail_exit_args: Vec<BlockArg> = c
        .exit_args
        .iter()
        .map(|a| match *a {
            BlockArg::Value(v) => {
                let v = func.dfg.resolve_aliases(v);
                if v == c.iv_next {
                    BlockArg::Value(it)
                } else if v == c.iv {
                    // On `it == bound`, the last rolled iteration ran `bound - 1`.
                    let mut cur = FuncCursor::new(func).at_bottom(u_tail);
                    let one = cur.ins().iconst(c.ty, 1);
                    BlockArg::Value(cur.ins().isub(it, one))
                } else {
                    BlockArg::Value(v)
                }
            }
            other => other,
        })
        .collect();
    {
        let mut cur = FuncCursor::new(func).at_bottom(u_tail);
        let has_tail = cur.ins().icmp(IntCC::UnsignedLessThan, it, c.bound);
        cur.ins().brif(
            has_tail,
            c.h,
            &[BlockArg::Value(it)],
            c.exit_blk,
            &tail_exit_args,
        );
    }

    let _ = (c.step_inst, c.cmp_inst);
    an.invalidate(func);
    1
}
