//! Regression tests for `PLIRON_LOADFWD_SLOTPROV=1` and `PLIRON_DSE_SLOTPROV=1`.
//!
//! Shape from `rustfft::avx::MixedRadix8xnAvx::perform_column_butterflies`:
//! a vector scratch slot `ss` is written at constant offsets in the main
//! loop, followed by a write to an external caller pointer `p`, then read
//! back at constant offsets (`iadd stack_addr(ss), const`). A separate tail
//! loop accesses the same slot with a pure-counter dynamic index
//! (`iadd stack_addr(ss), shl(i, 4)`), which made `isolated_escapes` treat
//! `ss` as escaped and blocked both load forwarding and DSE.

use std::sync::OnceLock;

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, InstructionData, MemFlagsData, Opcode, Signature,
    StackSlotData, StackSlotKind, UserFuncName, Value, types,
};
use cranelift_codegen::isa::CallConv;
use pliron_clif_opt::dse;
use pliron_clif_opt::loadfwd;
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};

fn build_mx8_shape(taint_index_with_param: bool) -> Function {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64)); // p (external buffer)
    sig.params.push(AbiParam::new(types::I64)); // flag (choose main vs tail)
    sig.params.push(AbiParam::new(types::F64X4)); // v0
    sig.params.push(AbiParam::new(types::F64X4)); // v1
    sig.returns.push(AbiParam::new(types::F64X4));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let ss = func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 256, 4));

    let entry = func.dfg.make_block();
    let main_b = func.dfg.make_block();
    let tail_h = func.dfg.make_block();
    let tail_exit = func.dfg.make_block();
    for b in [entry, main_b, tail_h, tail_exit] {
        func.layout.append_block(b);
    }
    let p = func.dfg.append_block_param(entry, types::I64);
    let flag = func.dfg.append_block_param(entry, types::I64);
    let v0 = func.dfg.append_block_param(entry, types::F64X4);
    let v1 = func.dfg.append_block_param(entry, types::F64X4);
    let i = func.dfg.append_block_param(tail_h, types::I64);

    let nt = MemFlagsData::new().with_notrap();
    let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
    let zero = cur.ins().iconst(types::I64, 0);
    let c32 = cur.ins().iconst(types::I64, 32);
    let base_main = cur.ins().stack_addr(types::I64, ss, 0);
    let addr32 = cur.ins().iadd(base_main, c32);
    let base_tail = cur.ins().stack_addr(types::I64, ss, 0);
    let is_main = cur.ins().icmp_imm_u(IntCC::NotEqual, flag, 0);
    cur.ins().brif(is_main, main_b, &[], tail_h, &[zero.into()]);

    // Main path: write ss+0 and ss+32, write external p, reload ss+32.
    let mut cur = FuncCursor::new(&mut func).at_bottom(main_b);
    cur.ins().store(nt, v0, base_main, 0);
    cur.ins().store(nt, v1, base_main, 32);
    cur.ins().store(nt, v0, p, 0);
    let reloaded = cur.ins().load(types::F64X4, nt, addr32, 0);
    let sum = cur.ins().fadd(v0, reloaded);
    cur.ins().return_(&[sum]);

    // Tail path: dynamic index into ss (pure counter or tainted by p).
    let mut cur = FuncCursor::new(&mut func).at_bottom(tail_h);
    let sh = cur.ins().iconst(types::I64, 4);
    let idx = if taint_index_with_param {
        let mixed = cur.ins().iadd(i, p);
        cur.ins().ishl(mixed, sh)
    } else {
        cur.ins().ishl(i, sh)
    };
    let tail_addr = cur.ins().iadd(base_tail, idx);
    let tv = cur.ins().load(types::F64X2, nt, tail_addr, 0);
    cur.ins().store(nt, tv, tail_addr, 0);
    let one = cur.ins().iconst(types::I64, 1);
    let i2 = cur.ins().iadd(i, one);
    let cond = cur.ins().icmp_imm_u(IntCC::UnsignedLessThan, i2, 8);
    cur.ins().brif(cond, tail_h, &[i2.into()], tail_exit, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(tail_exit);
    cur.ins().return_(&[v0]);
    func
}

fn count_main_slot_ops(func: &Function) -> (usize, usize) {
    let mut loads = 0;
    let mut stores = 0;
    let main_b = func.layout.blocks().nth(1).unwrap();
    for i in func.layout.block_insts(main_b) {
        match func.dfg.insts[i] {
            InstructionData::Load { opcode: Opcode::Load, .. } => loads += 1,
            InstructionData::Store { opcode: Opcode::Store, args, .. } => {
                if matches!(func.dfg.value_def(args[1]).inst(), Some(di) if matches!(func.dfg.insts[di], InstructionData::StackAddr { .. }))
                {
                    stores += 1;
                }
            }
            _ => {}
        }
    }
    (loads, stores)
}

fn run_fwd_and_dse(func: &mut Function) -> (usize, usize) {
    let na: FxHashSet<Value> = FxHashSet::default();
    let scoped: FxHashSet<Value> = FxHashSet::default();
    let inv: FxHashSet<_> = FxHashSet::default();
    let ofz: FxHashMap<_, _> = FxHashMap::default();
    let breg: FxHashMap<_, _> = FxHashMap::default();
    let rpar = pliron::cols::ColMap::default();
    let nw: FxHashMap<_, _> = FxHashMap::default();
    let cf: FxHashMap<_, _> = FxHashMap::default();
    let nc: FxHashMap<_, _> = FxHashMap::default();
    let wc: FxHashSet<_> = FxHashSet::default();
    let deref: FxHashMap<_, _> = FxHashMap::default();
    let nu: FxHashSet<_> = FxHashSet::default();

    let cfg = ControlFlowGraph::with_function(func);
    let pf = pliron_clif_opt::proots::facts_cfg(func, &cfg);
    let ps = loadfwd::param_src(func);
    let nfwd = loadfwd::run_deref(
        func, &cfg, &pf, &ps, &na, &scoped, &inv, &ofz, &breg, &rpar, &nw, &cf, &nc, &wc, &deref,
        None,
    );
    let mut an = Analysis::default();
    let ndse = dse::run(func, &na, &scoped, &nw, &cf, &nu, &mut an, "dse", "test");
    (nfwd, ndse)
}

fn env_mode() -> &'static str {
    static M: OnceLock<&'static str> = OnceLock::new();
    M.get_or_init(|| {
        if pliron_cfg::env_is("PLIRON_LOADFWD_SLOTPROV", "1")
            && pliron_cfg::env_is("PLIRON_DSE_SLOTPROV", "1")
        {
            "on"
        } else {
            "off"
        }
    })
}

#[test]
fn counter_tail_slot_forwards_and_dse_clears() {
    let mut f = build_mx8_shape(false);
    let (nfwd, ndse) = run_fwd_and_dse(&mut f);
    let (loads, stores) = count_main_slot_ops(&f);
    if env_mode() == "on" {
        assert_eq!(nfwd, 1, "expected ss+32 reload to forward:\n{}", f.display());
        assert_eq!(ndse, 2, "expected ss+0 and ss+32 stores to die:\n{}", f.display());
        assert_eq!((loads, stores), (0, 0), "{}", f.display());
    } else {
        // Without slotprov, `v12 = load ss+32` is not forwarded and keeps
        // the `ss+32` store alive; `ss+0` dies because `main_b` returns.
        assert_eq!(nfwd, 0, "default off must not forward:\n{}", f.display());
        assert_eq!((loads, stores), (1, 1), "default off should keep roundtrip:\n{}", f.display());
    }
}

#[test]
fn tainted_tail_index_stays_conservative() {
    let mut f = build_mx8_shape(true);
    let (nfwd, _ndse) = run_fwd_and_dse(&mut f);
    let (loads, stores) = count_main_slot_ops(&f);
    assert_eq!(nfwd, 0, "tainted index must not forward:\n{}", f.display());
    assert_eq!((loads, stores), (1, 1), "tainted index must keep ss+32 roundtrip:\n{}", f.display());
}

#[test]
fn bounded_dynamic_tail_read_clears_overwritten_main_stores() {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64)); // p
    sig.params.push(AbiParam::new(types::I64)); // n
    sig.params.push(AbiParam::new(types::F64X4)); // v0
    sig.params.push(AbiParam::new(types::F64X2)); // t0
    sig.returns.push(AbiParam::new(types::F64X2));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let ss = func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 256, 4));
    let entry = func.dfg.make_block();
    let tail_init = func.dfg.make_block();
    let tail_hdr = func.dfg.make_block();
    let tail_body = func.dfg.make_block();
    let exit_b = func.dfg.make_block();
    for b in [entry, tail_init, tail_hdr, tail_body, exit_b] {
        func.layout.append_block(b);
    }
    let p = func.dfg.append_block_param(entry, types::I64);
    let n = func.dfg.append_block_param(entry, types::I64);
    let v0 = func.dfg.append_block_param(entry, types::F64X4);
    let t0 = func.dfg.append_block_param(entry, types::F64X2);
    let i = func.dfg.append_block_param(tail_hdr, types::I64);
    let nt = MemFlagsData::new().with_notrap();

    let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
    let base = cur.ins().stack_addr(types::I64, ss, 0);
    // Main loop stores (dead once tail_init overwrites bytes 0..128).
    cur.ins().store(nt, v0, base, 0);
    cur.ins().store(nt, v0, base, 32);
    cur.ins().store(nt, v0, base, 128);
    cur.ins().store(nt, v0, p, 0);
    let take_tail = cur.ins().icmp_imm_u(IntCC::NotEqual, n, 0);
    cur.ins().brif(take_tail, tail_init, &[], exit_b, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(tail_init);
    for off in (0..128).step_by(16) {
        cur.ins().store(nt, t0, base, off);
    }
    let zero = cur.ins().iconst(types::I64, 0);
    cur.ins().jump(tail_hdr, &[zero.into()]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(tail_hdr);
    let lt8 = cur.ins().icmp_imm_u(IntCC::UnsignedLessThan, i, 8);
    cur.ins().brif(lt8, tail_body, &[], exit_b, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(tail_body);
    let sh = cur.ins().iconst(types::I64, 4);
    let off = cur.ins().ishl(i, sh);
    let addr = cur.ins().iadd(base, off);
    let lv = cur.ins().load(types::F64X2, nt, addr, 0);
    cur.ins().store(nt, lv, p, 0);
    let one = cur.ins().iconst(types::I64, 1);
    let i2 = cur.ins().iadd(i, one);
    cur.ins().jump(tail_hdr, &[i2.into()]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(exit_b);
    cur.ins().return_(&[t0]);

    let na: FxHashSet<Value> = FxHashSet::default();
    let scoped: FxHashSet<Value> = FxHashSet::default();
    let nw: FxHashMap<_, _> = FxHashMap::default();
    let cf: FxHashMap<_, _> = FxHashMap::default();
    let nu: FxHashSet<_> = FxHashSet::default();
    let mut an = Analysis::default();
    let ndse = dse::run(&mut func, &na, &scoped, &nw, &cf, &nu, &mut an, "dse", "test");
    if env_mode() == "on" {
        assert_eq!(ndse, 3, "all 3 entry slot stores should die:\n{}", func.display());
    } else {
        assert_eq!(ndse, 0, "default off must keep entry slot stores:\n{}", func.display());
    }
}
