//! Prototype TPDE-style single-pass x86-64 (SysV) codegen for `-Copt-level=0`.
//!
//! Opt-in via `PLIRON_TPDE=1` (diagnostics: `PLIRON_TPDE_STATS=1`).
//!
//! Compiles eligible pliron LLVM-dialect functions directly to x86-64 machine
//! bytes + [`ModuleReloc`]s in a single RPO pass, bypassing CLIF construction,
//! `FunctionBuilder`, ISLE instruction selection, VCode, and `regalloc2`.
//! Functions using unsupported constructs (SIMD, floats, `i128`, `invoke`,
//! inline asm, atomics, >6 ABI args, `byval`, TLS, or >12 KiB frames) return
//! `None` and fall back cleanly to Cranelift.
//!
//! Architecture (following TPDE's 3-phase design):
//! 1. **RPO + Extended Liveness**: Order blocks in reverse postorder, detect
//!    back-edges to extend value `last_use` across loops, and lay out `alloca`s.
//! 2. **Single-Pass Register-Caching Emission**: Walk instructions linearly
//!    with an 8-register caller-saved GPR cache (`rax, rcx, rdx, rsi, rdi, r8,
//!    r9, r10`, keeping `r11` as scratch and touching no callee-saved regs).
//!    Values spill lazily to fixed `[rbp - off]` home slots on eviction, call,
//!    or cross-block liveness, and free their register immediately at `last_use`.
//! 3. **Backpatch**: Patch `rel32` branch displacements and the 16-byte-aligned
//!    prologue `sub rsp, frame_size`.

use std::any::TypeId;

use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::ir::LibCall;
use cranelift_module::{DataId, FuncId, ModuleReloc, ModuleRelocTarget};
use pliron::basic_block::BasicBlock;
use pliron::builtin::op_interfaces::{BranchOpInterface, CallOpCallable, CallOpInterface};
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::op_cast;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::ICmpPredicateAttr;
use pliron_llvm::ops::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::context::{ArgExt, ConstVal, FuncInfo, State, mask};
use crate::types::{TyK, align_to, classify, size_align, struct_offsets};

/// Symbol table entry mirrored from `lower.rs` so `tpde` stays independent.
#[derive(Clone, Copy)]
pub(crate) enum SymRef {
    /// `(func_id, is_sysv_cc)` — non-SysV callees (internal tail-CC or `extern "tail"`)
    /// fall back to Cranelift.
    Func(FuncId, bool),
    Data(DataId, bool),
}

pub(crate) struct Compiled {
    pub bytes: Vec<u8>,
    pub relocs: Vec<ModuleReloc>,
}

// x86-64 GPR encodings.
const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const R8: u8 = 8;
const R9: u8 = 9;
const R10: u8 = 10;
const R11: u8 = 11; // Dedicated scratch register (never cached).

/// Caller-saved allocatable GPR pool (no callee-saved push/pop needed).
const POOL: [u8; 8] = [RAX, RCX, RDX, RSI, RDI, R8, R9, R10];
/// SysV x86-64 integer/pointer argument registers.
const ARG_REGS: [u8; 6] = [RDI, RSI, RDX, RCX, R8, R9];

/// Max static alloca + spill frame we emit without inline stack probing.
const MAX_ALLOCA_BYTES: u64 = 12 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScalarTy {
    I1,
    I8,
    I16,
    I32,
    I64,
    Ptr,
}

impl ScalarTy {
    fn from_pliron(ctx: &Context, ty: TypeHandle) -> Option<Self> {
        match classify(ctx, ty) {
            TyK::Int(1) => Some(Self::I1),
            TyK::Int(8) => Some(Self::I8),
            TyK::Int(16) => Some(Self::I16),
            TyK::Int(32) => Some(Self::I32),
            TyK::Int(64) => Some(Self::I64),
            TyK::Ptr => Some(Self::Ptr),
            _ => None,
        }
    }

    fn bits(self) -> u32 {
        match self {
            Self::I1 => 1,
            Self::I8 => 8,
            Self::I16 => 16,
            Self::I32 => 32,
            Self::I64 | Self::Ptr => 64,
        }
    }
}

/// Attempt single-pass TPDE-style x86-64 compilation of `func_info`.
/// Returns `Err(reason)` for any unsupported function shape so the caller falls
/// back to Cranelift (and can report fallback histograms under `PLIRON_TPDE_STATS=1`).
pub(crate) fn try_compile(
    ctx: &Context,
    st: &State,
    f: &FuncInfo,
    sym_lookup: &dyn Fn(&str) -> Option<SymRef>,
    referenced: &mut FxHashSet<u32>,
) -> Result<Compiled, &'static str> {
    if !crate::has_body(ctx, f.op) {
        return Err("nobody");
    }
    let op = f.op;
    // Reject variadic, non-default calling conventions (tail/etc.), or byval.
    let (ret_ty, param_tys) = match classify(ctx, f.ty) {
        TyK::Func(ret, params, false) => (ret, params),
        _ => return Err("variadic"),
    };
    if param_tys.len() > ARG_REGS.len() {
        return Err("args>6");
    }
    if f.exts.params.iter().any(|e| matches!(e, ArgExt::ByVal(_))) {
        return Err("byval");
    }
    let mut param_scalars = Vec::with_capacity(param_tys.len());
    for &pt in &param_tys {
        let Some(sc) = ScalarTy::from_pliron(ctx, pt) else {
            return Err("param_ty");
        };
        param_scalars.push(sc);
    }
    let ret_scalar = match classify(ctx, ret_ty) {
        TyK::Void => None,
        _ => match ScalarTy::from_pliron(ctx, ret_ty) {
            Some(sc) => Some(sc),
            None => return Err("ret_ty"),
        },
    };

    let region = op.deref(ctx).get_region(ctx, 0);
    let Some(entry) = region.deref(ctx).get_head() else {
        return Err("empty");
    };

    // Collect reachable blocks in RPO via iterative DFS.
    let mut rpo: Vec<Ptr<BasicBlock>> = Vec::new();
    let mut visited: FxHashSet<Ptr<BasicBlock>> = FxHashSet::default();
    let mut succs_of: FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>> = FxHashMap::default();
    {
        let mut stack: Vec<(Ptr<BasicBlock>, usize)> = vec![(entry, 0)];
        visited.insert(entry);
        while let Some(&(b, idx)) = stack.last() {
            let succs = succs_of.entry(b).or_insert_with(|| block_succs(ctx, b));
            if idx < succs.len() {
                let s = succs[idx];
                stack.last_mut().unwrap().1 += 1;
                if visited.insert(s) {
                    stack.push((s, 0));
                }
            } else {
                rpo.push(b);
                stack.pop();
            }
        }
    }
    rpo.reverse();
    let mut bpos: FxHashMap<Ptr<BasicBlock>, usize> = FxHashMap::default();
    for (i, &b) in rpo.iter().enumerate() {
        bpos.insert(b, i);
    }

    // Run inner Option-returning compiler after quick header + op scan.
    let mut first_miss: Option<&'static str> = None;
    for &b in &rpo {
        for o in b.deref(ctx).iter(ctx) {
            if let Err(why) = op_eligible_why(ctx, st, o, sym_lookup) {
                first_miss = Some(why);
                break;
            }
        }
        if let Some(why) = first_miss {
            return Err(why);
        }
    }
    try_compile_body(
        ctx,
        st,
        f,
        &param_scalars,
        ret_scalar,
        &rpo,
        &bpos,
        &succs_of,
        sym_lookup,
        referenced,
    )
}

#[allow(clippy::too_many_arguments)]
fn try_compile_body(
    ctx: &Context,
    st: &State,
    f: &FuncInfo,
    param_scalars: &[ScalarTy],
    ret_scalar: Option<ScalarTy>,
    rpo: &[Ptr<BasicBlock>],
    bpos: &FxHashMap<Ptr<BasicBlock>, usize>,
    succs_of: &FxHashMap<Ptr<BasicBlock>, Vec<Ptr<BasicBlock>>>,
    sym_lookup: &dyn Fn(&str) -> Option<SymRef>,
    referenced: &mut FxHashSet<u32>,
) -> Result<Compiled, &'static str> {
    // Pass 0: dense value IDs, op list, and alloca layout.
    let mut val_id: FxHashMap<Value, u32> = FxHashMap::default();
    let mut val_ty: Vec<ScalarTy> = Vec::new();
    let mut val_def_block: Vec<usize> = Vec::new();
    let mut val_const: Vec<Option<ConstVal>> = Vec::new();
    let mut alloca_off: FxHashMap<u32, i32> = FxHashMap::default();

    let mut frame_used: i32 = 0; // positive bytes below rbp
    let alloc_frame = |frame_used: &mut i32, size: u64, align: u64| -> Option<i32> {
        let a = align.max(1).min(16) as i32;
        let sz = size.max(1) as i32;
        let next = align_to(*frame_used as u64, a as u64) as i32 + sz;
        if next as u64 > MAX_ALLOCA_BYTES {
            return None;
        }
        // Align the negative offset itself: `-next` must be a multiple of `a`.
        let aligned = align_to(next as u64, a as u64) as i32;
        if aligned as u64 > MAX_ALLOCA_BYTES {
            return None;
        }
        *frame_used = aligned;
        Some(-aligned)
    };

    let intern_val = |v: Value,
                      ty: ScalarTy,
                      def_b: usize,
                      c: Option<ConstVal>,
                      val_id: &mut FxHashMap<Value, u32>,
                      val_ty: &mut Vec<ScalarTy>,
                      val_def_block: &mut Vec<usize>,
                      val_const: &mut Vec<Option<ConstVal>>|
     -> u32 {
        if let Some(&id) = val_id.get(&v) {
            return id;
        }
        let id = val_ty.len() as u32;
        val_id.insert(v, id);
        val_ty.push(ty);
        val_def_block.push(def_b);
        val_const.push(c);
        id
    };

    // Register block parameters first (entry params = function params).
    let mut block_params: Vec<Vec<u32>> = Vec::with_capacity(rpo.len());
    for (bi, &b) in rpo.iter().enumerate() {
        let n = b.deref(ctx).get_num_arguments();
        let mut ps = Vec::with_capacity(n);
        if bi == 0 && n != param_scalars.len() {
            return Err("entry_n");
        }
        for k in 0..n {
            let arg = b.deref(ctx).get_argument(ctx, k);
            let Some(ty) = ScalarTy::from_pliron(ctx, arg.get_type(ctx)) else {
                return Err("bparam_ty");
            };
            let id = intern_val(
                arg,
                ty,
                bi,
                None,
                &mut val_id,
                &mut val_ty,
                &mut val_def_block,
                &mut val_const,
            );
            ps.push(id);
        }
        block_params.push(ps);
    }

    // Walk every op in RPO to validate eligibility and intern results/constants.
    let mut block_ops: Vec<Vec<Ptr<Operation>>> = Vec::with_capacity(rpo.len());
    let mut block_first_inst: Vec<u32> = Vec::with_capacity(rpo.len());
    let mut block_last_inst: Vec<u32> = Vec::with_capacity(rpo.len());
    let mut total_insts: u32 = 0;

    for (bi, &b) in rpo.iter().enumerate() {
        block_first_inst.push(total_insts);
        let mut ops = Vec::new();
        for o in b.deref(ctx).iter(ctx) {
            let tid = Operation::op_type_id(o, ctx);
            let nres = o.deref(ctx).get_num_results();
            if nres > 1 {
                return Err("nres>1");
            }
            if nres == 1 {
                let rv = o.deref(ctx).get_result(ctx, 0);
                let rty = rv.get_type(ctx);
                if matches!(classify(ctx, rty), TyK::Void) {
                    // Void results (e.g. builder's dummy `const_undef(void)` after
                    // void calls/intrinsics) carry no runtime value.
                    ops.push(o);
                    total_insts += 1;
                    continue;
                }
                let Some(ty) = ScalarTy::from_pliron(ctx, rty) else {
                    // Unused aggregate undef/zero/poison (e.g. ZSTs) need no value.
                    if (tid == TypeId::of::<UndefOp>()
                        || tid == TypeId::of::<PoisonOp>()
                        || tid == TypeId::of::<ZeroOp>()
                        || tid == TypeId::of::<ConstantOp>())
                        && rv.uses(ctx).is_empty()
                    {
                        ops.push(o);
                        total_insts += 1;
                        continue;
                    }
                    return Err("res_ty");
                };
                let c = st.consts.get(rv).cloned().or_else(|| {
                    if tid == TypeId::of::<UndefOp>() || tid == TypeId::of::<PoisonOp>() {
                        Some(ConstVal::Undef)
                    } else if tid == TypeId::of::<ZeroOp>() {
                        Some(ConstVal::Zero)
                    } else {
                        None
                    }
                });
                if let Some(ConstVal::Sym { sym, .. }) = &c {
                    match sym_lookup(sym).ok_or("const_nosym")? {
                        SymRef::Data(_, true) => return Err("tls"),
                        SymRef::Func(_, _) | SymRef::Data(_, false) => {}
                    }
                } else if matches!(c, Some(ConstVal::Bytes(_) | ConstVal::Agg(_))) {
                    return Err("const_agg");
                }
                let id = intern_val(
                    rv,
                    ty,
                    bi,
                    c,
                    &mut val_id,
                    &mut val_ty,
                    &mut val_def_block,
                    &mut val_const,
                );
                if tid == TypeId::of::<AllocaOp>() {
                    let &(sz, al) = st.allocas.get(rv).ok_or("alloca_meta")?;
                    if al > 16 {
                        return Err("alloca_al");
                    }
                    let off = alloc_frame(&mut frame_used, sz, al).ok_or("frame_big")?;
                    alloca_off.insert(id, off);
                }
            }
            ops.push(o);
            total_insts += 1;
        }
        block_last_inst.push(total_insts.saturating_sub(1));
        block_ops.push(ops);
    }

    // Ensure every operand value (including out-of-block constants) is interned
    // and compute last-use instruction index for each value.
    let mut last_use: Vec<u32> = vec![0; val_ty.len()];
    let mut multi_block: Vec<bool> = vec![false; val_ty.len()];
    // Entry params and all block params are cross-block / entry-live.
    for (bi, ps) in block_params.iter().enumerate() {
        for &pid in ps {
            if bi > 0 {
                multi_block[pid as usize] = true;
            }
        }
    }
    let mut cur_idx: u32 = 0;
    for (bi, ops) in block_ops.iter().enumerate() {
        for &o in ops {
            let nopnds = o.deref(ctx).get_num_operands();
            for k in 0..nopnds {
                let v = o.deref(ctx).get_operand(ctx, k);
                let id = if let Some(&id) = val_id.get(&v) {
                    id
                } else if let Some(c) = st.consts.get(v).cloned() {
                    if let ConstVal::Sym { sym, .. } = &c {
                        match sym_lookup(sym).ok_or("opnd_nosym")? {
                            SymRef::Data(_, true) => return Err("tls"),
                            SymRef::Func(_, _) | SymRef::Data(_, false) => {}
                        }
                    } else if matches!(c, ConstVal::Bytes(_) | ConstVal::Agg(_)) {
                        return Err("const_agg");
                    }
                    let ty = ScalarTy::from_pliron(ctx, v.get_type(ctx)).ok_or("opnd_ty")?;
                    let id = intern_val(
                        v,
                        ty,
                        bi,
                        Some(c),
                        &mut val_id,
                        &mut val_ty,
                        &mut val_def_block,
                        &mut val_const,
                    );
                    last_use.push(0);
                    multi_block.push(false);
                    id
                } else {
                    return Err("opnd_unk");
                };
                if last_use[id as usize] < cur_idx {
                    last_use[id as usize] = cur_idx;
                }
                if val_def_block[id as usize] != bi {
                    multi_block[id as usize] = true;
                }
            }
            cur_idx += 1;
        }
    }

    // Extend last_use across back-edge spans (TPDE loop-extended liveness).
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for (bi, &b) in rpo.iter().enumerate() {
        if let Some(ss) = succs_of.get(&b) {
            for &s in ss {
                let si = bpos[&s];
                if si <= bi {
                    spans.push((block_first_inst[si], block_last_inst[bi]));
                }
            }
        }
    }
    if !spans.is_empty() {
        for vid in 0..val_ty.len() {
            let def_pos = block_first_inst[val_def_block[vid]];
            let lu = &mut last_use[vid];
            for &(lo, hi) in &spans {
                if def_pos <= lo && *lu >= lo && *lu < hi {
                    *lu = hi;
                    multi_block[vid] = true;
                }
            }
        }
    }

    // Pass 2 & 3 inner helper returns Option<Compiled>.
    emit_body(
        ctx,
        st,
        f,
        ret_scalar,
        rpo,
        bpos,
        &block_params,
        &block_ops,
        &val_id,
        val_ty,
        val_const,
        alloca_off,
        last_use,
        multi_block,
        frame_used,
        total_insts,
        sym_lookup,
        referenced,
    )
    .ok_or("emit_fail")
}

#[allow(clippy::too_many_arguments)]
fn emit_body(
    ctx: &Context,
    st: &State,
    f: &FuncInfo,
    ret_scalar: Option<ScalarTy>,
    rpo: &[Ptr<BasicBlock>],
    bpos: &FxHashMap<Ptr<BasicBlock>, usize>,
    block_params: &[Vec<u32>],
    block_ops: &[Vec<Ptr<Operation>>],
    val_id: &FxHashMap<Value, u32>,
    val_ty: Vec<ScalarTy>,
    val_const: Vec<Option<ConstVal>>,
    alloca_off: FxHashMap<u32, i32>,
    last_use: Vec<u32>,
    multi_block: Vec<bool>,
    frame_used: i32,
    total_insts: u32,
    sym_lookup: &dyn Fn(&str) -> Option<SymRef>,
    referenced: &mut FxHashSet<u32>,
) -> Option<Compiled> {
    // Build emitter and allocate fixed home slots for non-entry block params.
    let nvals = val_ty.len();
    let mut em = Emitter {
        code: Vec::with_capacity(total_insts as usize * 10 + 32),
        relocs: Vec::new(),
        frame_used,
        val_ty,
        val_const,
        alloca_off,
        last_use,
        multi_block,
        val_reg: vec![None; nvals],
        val_slot: vec![None; nvals],
        val_dirty: vec![false; nvals],
        reg_val: [None; 8],
        lru_tick: 0,
        reg_age: [0; 8],
        block_offs: vec![0; rpo.len()],
        jcc_patches: Vec::new(),
    };

    for (bi, ps) in block_params.iter().enumerate() {
        if bi > 0 {
            for &pid in ps {
                em.ensure_slot(pid)?;
            }
        }
    }

    // Prologue: push rbp; mov rbp, rsp; sub rsp, imm32 (patched in Pass 3).
    em.code.push(0x55); // push rbp
    em.code.extend_from_slice(&[0x48, 0x89, 0xe5]); // mov rbp, rsp
    em.code.extend_from_slice(&[0x48, 0x81, 0xec]); // sub rsp, imm32
    let frame_patch_off = em.code.len();
    em.code.extend_from_slice(&0u32.to_le_bytes());

    // Bind entry parameters from SysV argument registers into the reg cache.
    for (k, &pid) in block_params[0].iter().enumerate() {
        let r = ARG_REGS[k];
        if em.val_ty[pid as usize] == ScalarTy::I1 {
            // Normalize i1 incoming param to 0/1.
            em.emit_and_imm8(r, 1);
        }
        let slot_idx = pool_idx(r);
        em.reg_val[slot_idx] = Some(pid);
        em.val_reg[pid as usize] = Some(r);
        em.val_dirty[pid as usize] = true;
        em.touch(slot_idx);
        // If entry param is used in another block, spill lazily on block exit.
    }

    // Pass 2: single-pass emission in RPO order.
    let mut inst_idx: u32 = 0;
    for (bi, ops) in block_ops.iter().enumerate() {
        if bi > 0 {
            em.clear_cache();
        }
        em.block_offs[bi] = em.code.len() as u32;
        for &o in ops {
            let tid = Operation::op_type_id(o, ctx);
            let res_id = if o.deref(ctx).get_num_results() == 1 {
                val_id.get(&o.deref(ctx).get_result(ctx, 0)).copied()
            } else {
                None
            };
            let opnd = |k: usize| -> u32 { val_id[&o.deref(ctx).get_operand(ctx, k)] };

            if tid == TypeId::of::<AllocaOp>()
                || tid == TypeId::of::<ConstantOp>()
                || tid == TypeId::of::<AddressOfOp>()
                || tid == TypeId::of::<UndefOp>()
                || tid == TypeId::of::<PoisonOp>()
                || tid == TypeId::of::<ZeroOp>()
            {
                // Materialized on demand from `alloca_off` / `val_const`.
            } else if tid == TypeId::of::<LoadOp>() {
                let dst = res_id.unwrap();
                let ptr_v = opnd(0);
                let ty = em.val_ty[dst as usize];
                let preg = em.load_val(ptr_v, 0, inst_idx, sym_lookup, referenced)?;
                let lock = 1u16 << preg;
                let dreg = em.alloc_reg(lock, inst_idx)?;
                em.emit_load_from_reg(dreg, preg, ty);
                em.release_if_dead(ptr_v, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<StoreOp>() {
                let val_v = opnd(0);
                let ptr_v = opnd(1);
                let ty = em.val_ty[val_v as usize];
                let vreg = em.load_val(val_v, 0, inst_idx, sym_lookup, referenced)?;
                let preg = em.load_val(ptr_v, 1u16 << vreg, inst_idx, sym_lookup, referenced)?;
                em.emit_store_to_reg(preg, vreg, ty);
                em.release_if_dead(val_v, inst_idx);
                em.release_if_dead(ptr_v, inst_idx);
            } else if tid == TypeId::of::<GetElementPtrOp>() {
                let dst = res_id.unwrap();
                let base_v = opnd(0);
                let gep = Operation::get_op::<GetElementPtrOp>(o, ctx).unwrap();
                let idxs = gep.indices(ctx);
                let mut cur_ty = gep.src_elem_type(ctx);
                let mut const_off: i64 = 0;
                let mut dyn_terms: Vec<(u32, i64)> = Vec::new();
                for (k, idx) in idxs.iter().enumerate() {
                    let c = match idx {
                        GepIndex::Constant(c) => Some(*c as i64),
                        GepIndex::Value(v) => {
                            let id = val_id[v];
                            match em.val_const[id as usize] {
                                Some(ConstVal::Bits(b)) => Some(sext_val(b, em.val_ty[id as usize])),
                                Some(ConstVal::Zero) => Some(0),
                                _ => None,
                            }
                        }
                    };
                    let scale: i64;
                    if k == 0 {
                        scale = size_align(ctx, cur_ty).0 as i64;
                    } else {
                        match classify(ctx, cur_ty) {
                            TyK::Struct(fs, packed) => {
                                let i = c? as usize;
                                let offs = struct_offsets(ctx, &fs, packed).0;
                                const_off = const_off.wrapping_add(offs[i] as i64);
                                cur_ty = fs[i];
                                continue;
                            }
                            TyK::Array(e, _) | TyK::Vector(e, _) => {
                                cur_ty = e;
                                scale = size_align(ctx, e).0 as i64;
                            }
                            _ => return None,
                        }
                    }
                    match (c, idx) {
                        (Some(cv), _) => {
                            const_off = const_off.wrapping_add(cv.wrapping_mul(scale));
                        }
                        (None, GepIndex::Value(v)) => {
                            dyn_terms.push((val_id[v], scale));
                        }
                        _ => return None,
                    }
                }
                let breg = em.load_val(base_v, 0, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg(1u16 << breg, inst_idx)?;
                em.emit_mov_rr64(dreg, breg);
                if const_off != 0 {
                    em.emit_add_imm64(dreg, const_off);
                }
                for (iv, scale) in dyn_terms {
                    let ireg = em.load_val(iv, 1u16 << dreg, inst_idx, sym_lookup, referenced)?;
                    // Sign-extend index to 64-bit in R11.
                    em.emit_sext_to_64(R11, ireg, em.val_ty[iv as usize]);
                    if scale != 1 {
                        em.emit_imul_imm64(R11, scale);
                    }
                    em.emit_add_rr64(dreg, R11);
                    em.release_if_dead(iv, inst_idx);
                }
                em.release_if_dead(base_v, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<AddOp>()
                || tid == TypeId::of::<SubOp>()
                || tid == TypeId::of::<MulOp>()
                || tid == TypeId::of::<AndOp>()
                || tid == TypeId::of::<OrOp>()
                || tid == TypeId::of::<XorOp>()
            {
                let dst = res_id.unwrap();
                let (av, bv) = (opnd(0), opnd(1));
                let ty = em.val_ty[dst as usize];
                let areg = em.load_val(av, 0, inst_idx, sym_lookup, referenced)?;
                let breg = em.load_val(bv, 1u16 << areg, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg((1u16 << areg) | (1u16 << breg), inst_idx)?;
                em.emit_mov_rr64(dreg, areg);
                let is64 = ty.bits() == 64;
                if tid == TypeId::of::<AddOp>() {
                    em.emit_alu_rr(0x01, is64, dreg, breg);
                } else if tid == TypeId::of::<SubOp>() {
                    em.emit_alu_rr(0x29, is64, dreg, breg);
                } else if tid == TypeId::of::<AndOp>() {
                    em.emit_alu_rr(0x21, is64, dreg, breg);
                } else if tid == TypeId::of::<OrOp>() {
                    em.emit_alu_rr(0x09, is64, dreg, breg);
                } else if tid == TypeId::of::<XorOp>() {
                    em.emit_alu_rr(0x31, is64, dreg, breg);
                } else {
                    em.emit_imul_rr(is64, dreg, breg);
                }
                if ty == ScalarTy::I1 {
                    em.emit_and_imm8(dreg, 1);
                }
                em.release_if_dead(av, inst_idx);
                em.release_if_dead(bv, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<ShlOp>()
                || tid == TypeId::of::<LShrOp>()
                || tid == TypeId::of::<AShrOp>()
            {
                let dst = res_id.unwrap();
                let (av, bv) = (opnd(0), opnd(1));
                let ty = em.val_ty[dst as usize];
                // Need shift count in RCX. Spill RCX if occupied.
                em.evict_reg(RCX)?;
                let breg = em.load_val(bv, 1u16 << RCX, inst_idx, sym_lookup, referenced)?;
                em.emit_mov_rr64(RCX, breg);
                let areg = em.load_val(av, 1u16 << RCX, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg((1u16 << RCX) | (1u16 << areg), inst_idx)?;
                em.emit_mov_rr64(dreg, areg);
                let ext = if tid == TypeId::of::<ShlOp>() {
                    4
                } else if tid == TypeId::of::<LShrOp>() {
                    5
                } else {
                    7
                };
                em.emit_shift_cl(dreg, ext, ty);
                if ty == ScalarTy::I1 {
                    em.emit_and_imm8(dreg, 1);
                }
                em.release_if_dead(av, inst_idx);
                em.release_if_dead(bv, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<UDivOp>()
                || tid == TypeId::of::<SDivOp>()
                || tid == TypeId::of::<URemOp>()
                || tid == TypeId::of::<SRemOp>()
            {
                let dst = res_id.unwrap();
                let (av, bv) = (opnd(0), opnd(1));
                let ty = em.val_ty[dst as usize];
                let signed = tid == TypeId::of::<SDivOp>() || tid == TypeId::of::<SRemOp>();
                let is_rem = tid == TypeId::of::<URemOp>() || tid == TypeId::of::<SRemOp>();
                em.evict_reg(RAX)?;
                em.evict_reg(RDX)?;
                let areg =
                    em.load_val(av, (1u16 << RAX) | (1u16 << RDX), inst_idx, sym_lookup, referenced)?;
                let breg = em.load_val(
                    bv,
                    (1u16 << RAX) | (1u16 << RDX) | (1u16 << areg),
                    inst_idx,
                    sym_lookup,
                    referenced,
                )?;
                if signed {
                    em.emit_sext_to_64(RAX, areg, ty);
                    em.emit_sext_to_64(R11, breg, ty);
                    // cqo: sign-extend RAX into RDX:RAX (48 99)
                    em.code.extend_from_slice(&[0x48, 0x99]);
                    // idiv r11 (49 f7 fb)
                    em.code.extend_from_slice(&[0x49, 0xf7, 0xfb]);
                } else {
                    em.emit_zext_to_64(RAX, areg, ty);
                    em.emit_zext_to_64(R11, breg, ty);
                    // xor edx, edx (31 d2)
                    em.code.extend_from_slice(&[0x31, 0xd2]);
                    // div r11 (49 f7 f3)
                    em.code.extend_from_slice(&[0x49, 0xf7, 0xf3]);
                }
                let res_reg = if is_rem { RDX } else { RAX };
                if ty == ScalarTy::I1 {
                    em.emit_and_imm8(res_reg, 1);
                }
                em.release_if_dead(av, inst_idx);
                em.release_if_dead(bv, inst_idx);
                em.bind_result(dst, res_reg);
            } else if tid == TypeId::of::<ICmpOp>() {
                let dst = res_id.unwrap();
                let (av, bv) = (opnd(0), opnd(1));
                let pred = Operation::get_op::<ICmpOp>(o, ctx).unwrap().predicate(ctx);
                let cmp_ty = em.val_ty[av as usize];
                let areg = em.load_val(av, 0, inst_idx, sym_lookup, referenced)?;
                let breg = em.load_val(bv, 1u16 << areg, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg((1u16 << areg) | (1u16 << breg), inst_idx)?;
                if cmp_ty == ScalarTy::I1
                    && matches!(
                        pred,
                        ICmpPredicateAttr::SLT
                            | ICmpPredicateAttr::SLE
                            | ICmpPredicateAttr::SGT
                            | ICmpPredicateAttr::SGE
                    )
                {
                    em.emit_sext_to_64(dreg, areg, ScalarTy::I1);
                    em.emit_sext_to_64(R11, breg, ScalarTy::I1);
                    em.emit_cmp(dreg, R11, ScalarTy::I64);
                } else {
                    em.emit_cmp(areg, breg, cmp_ty);
                }
                em.emit_setcc(dreg, pred);
                em.release_if_dead(av, inst_idx);
                em.release_if_dead(bv, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<SelectOp>() {
                let dst = res_id.unwrap();
                let (cv, tv, fv) = (opnd(0), opnd(1), opnd(2));
                let creg = em.load_val(cv, 0, inst_idx, sym_lookup, referenced)?;
                let treg = em.load_val(tv, 1u16 << creg, inst_idx, sym_lookup, referenced)?;
                let freg = em.load_val(
                    fv,
                    (1u16 << creg) | (1u16 << treg),
                    inst_idx,
                    sym_lookup,
                    referenced,
                )?;
                let dreg = em.alloc_reg(
                    (1u16 << creg) | (1u16 << treg) | (1u16 << freg),
                    inst_idx,
                )?;
                em.emit_mov_rr64(dreg, freg);
                em.emit_test_bit0(creg);
                // cmovne dreg, treg (64-bit)
                em.emit_rex(true, dreg, 0, treg);
                em.code.extend_from_slice(&[0x0f, 0x45, modrm(3, dreg, treg)]);
                em.release_if_dead(cv, inst_idx);
                em.release_if_dead(tv, inst_idx);
                em.release_if_dead(fv, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<ZExtOp>() {
                let dst = res_id.unwrap();
                let av = opnd(0);
                let src_ty = em.val_ty[av as usize];
                let areg = em.load_val(av, 0, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg(1u16 << areg, inst_idx)?;
                em.emit_zext_to_64(dreg, areg, src_ty);
                em.release_if_dead(av, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<SExtOp>() {
                let dst = res_id.unwrap();
                let av = opnd(0);
                let src_ty = em.val_ty[av as usize];
                let areg = em.load_val(av, 0, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg(1u16 << areg, inst_idx)?;
                em.emit_sext_to_64(dreg, areg, src_ty);
                em.release_if_dead(av, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<TruncOp>() {
                let dst = res_id.unwrap();
                let av = opnd(0);
                let dst_ty = em.val_ty[dst as usize];
                let areg = em.load_val(av, 0, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg(1u16 << areg, inst_idx)?;
                em.emit_zext_to_64(dreg, areg, dst_ty);
                em.release_if_dead(av, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<BitcastOp>()
                || tid == TypeId::of::<PtrToIntOp>()
                || tid == TypeId::of::<IntToPtrOp>()
            {
                let dst = res_id.unwrap();
                let av = opnd(0);
                let dst_ty = em.val_ty[dst as usize];
                let areg = em.load_val(av, 0, inst_idx, sym_lookup, referenced)?;
                let dreg = em.alloc_reg(1u16 << areg, inst_idx)?;
                if dst_ty.bits() < 64 {
                    em.emit_zext_to_64(dreg, areg, dst_ty);
                } else {
                    em.emit_mov_rr64(dreg, areg);
                }
                em.release_if_dead(av, inst_idx);
                em.bind_result(dst, dreg);
            } else if tid == TypeId::of::<CallIntrinsicOp>() {
                let iname = st.intrinsics.get(o)?.as_str();
                if matches!(
                    iname,
                    "llvm.lifetime.start" | "llvm.lifetime.end" | "llvm.assume"
                ) {
                    // No-op at O0.
                } else if iname == "llvm.trap" {
                    em.code.extend_from_slice(&[0x0f, 0x0b]); // ud2
                } else if iname == "llvm.expect" {
                    if let Some(dst) = res_id {
                        let av = opnd(0);
                        let areg = em.load_val(av, 0, inst_idx, sym_lookup, referenced)?;
                        let dreg = em.alloc_reg(1u16 << areg, inst_idx)?;
                        em.emit_mov_rr64(dreg, areg);
                        em.release_if_dead(av, inst_idx);
                        em.bind_result(dst, dreg);
                    }
                } else if matches!(iname, "llvm.memcpy" | "llvm.memmove" | "llvm.memset") {
                    let a0 = opnd(0);
                    let a1 = opnd(1);
                    let a2 = opnd(2);
                    em.flush_all_dirty()?;
                    em.clear_cache();
                    em.materialize_into(RDI, a0, sym_lookup, referenced);
                    em.materialize_into(RSI, a1, sym_lookup, referenced);
                    if iname == "llvm.memset" {
                        em.emit_zext_to_64(RSI, RSI, ScalarTy::I8);
                    }
                    em.materialize_into(RDX, a2, sym_lookup, referenced);
                    let lc = match iname {
                        "llvm.memcpy" => LibCall::Memcpy,
                        "llvm.memmove" => LibCall::Memmove,
                        _ => LibCall::Memset,
                    };
                    em.emit_call_reloc(ModuleRelocTarget::LibCall(lc));
                } else {
                    return None;
                }
            } else if tid == TypeId::of::<CallOp>() {
                let call = Operation::get_op::<CallOp>(o, ctx).unwrap();
                let cinfo = &st.calls[o];
                let nopnds = o.deref(ctx).get_num_operands();
                let (callee_target, arg_start) = match call.callee(ctx) {
                    CallOpCallable::Direct(id) => {
                        let sym = st.ident_to_sym.get(&id.to_string())?;
                        let SymRef::Func(fid, true) = sym_lookup(sym)? else {
                            return None;
                        };
                        referenced.insert(fid.as_u32());
                        (Some(ModuleRelocTarget::from(fid)), 0usize)
                    }
                    CallOpCallable::Indirect(_) => (None, 1usize),
                };
                let nargs = nopnds - arg_start;
                if nargs > ARG_REGS.len() {
                    return None;
                }
                // Flush ALL dirty cached values to home slots and clear cache
                // so loading ARG_REGS[0..nargs] can never clobber an unread arg.
                em.flush_all_dirty()?;
                em.clear_cache();
                for k in 0..nargs {
                    let av = opnd(arg_start + k);
                    let r = ARG_REGS[k];
                    em.materialize_into(r, av, sym_lookup, referenced);
                    match cinfo.exts.params.get(k).copied().unwrap_or_default() {
                        ArgExt::Zext => em.emit_zext_to_64(r, r, em.val_ty[av as usize]),
                        ArgExt::Sext => em.emit_sext_to_64(r, r, em.val_ty[av as usize]),
                        _ => {}
                    }
                }
                if let Some(target) = callee_target {
                    em.emit_call_reloc(target);
                } else {
                    let fn_v = opnd(0);
                    em.materialize_into(R11, fn_v, sym_lookup, referenced);
                    // call r11 (41 ff d3)
                    em.code.extend_from_slice(&[0x41, 0xff, 0xd3]);
                }
                if let Some(dst) = res_id {
                    if em.val_ty[dst as usize] == ScalarTy::I1 {
                        em.emit_and_imm8(RAX, 1);
                    }
                    em.bind_result(dst, RAX);
                }
            } else if tid == TypeId::of::<BrOp>() {
                let target_b = o.deref(ctx).get_successor(ctx, 0);
                let ti = bpos[&target_b];
                let nargs = o.deref(ctx).get_num_operands();
                let args: Vec<u32> = (0..nargs).map(&opnd).collect();
                em.flush_cross_block(bi)?;
                em.emit_phi_moves(&args, &block_params[ti], sym_lookup, referenced)?;
                if ti != bi + 1 {
                    em.emit_jmp_rel32(ti);
                }
            } else if tid == TypeId::of::<CondBrOp>() {
                let cb = Operation::get_op::<CondBrOp>(o, ctx).unwrap();
                let cv = opnd(0);
                let t_b = o.deref(ctx).get_successor(ctx, 0);
                let f_b = o.deref(ctx).get_successor(ctx, 1);
                let ti = bpos[&t_b];
                let fi = bpos[&f_b];
                let t_args: Vec<u32> = cb
                    .get_true_dest_operands(ctx)
                    .iter()
                    .map(|v| val_id[v])
                    .collect();
                let f_args: Vec<u32> = cb
                    .get_false_dest_operands(ctx)
                    .iter()
                    .map(|v| val_id[v])
                    .collect();
                em.flush_cross_block(bi)?;
                let creg = em.load_val(cv, 0, inst_idx, sym_lookup, referenced)?;
                em.emit_mov_rr64(R11, creg);
                if t_args.is_empty() && f_args.is_empty() {
                    em.emit_test_bit0(R11);
                    if ti == bi + 1 {
                        // Fall through to true; jz -> false.
                        em.emit_jcc_rel32(0x84, fi);
                    } else {
                        em.emit_jcc_rel32(0x85, ti);
                        if fi != bi + 1 {
                            em.emit_jmp_rel32(fi);
                        }
                    }
                } else {
                    // Edge-trampoline inline: test r11, 1; jz false_edge; <true phis; jmp ti>; false_edge: <false phis; jmp fi>
                    em.emit_test_bit0(R11);
                    let jz_patch = em.code.len() + 2;
                    em.code.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
                    em.emit_phi_moves(&t_args, &block_params[ti], sym_lookup, referenced)?;
                    em.emit_jmp_rel32(ti);
                    let false_off = em.code.len();
                    let rel = (false_off as i64 - (jz_patch as i64 + 4)) as i32;
                    em.code[jz_patch..jz_patch + 4].copy_from_slice(&rel.to_le_bytes());
                    em.emit_phi_moves(&f_args, &block_params[fi], sym_lookup, referenced)?;
                    if fi != bi + 1 {
                        em.emit_jmp_rel32(fi);
                    }
                }
            } else if tid == TypeId::of::<SwitchOp>() {
                let sw = Operation::get_op::<SwitchOp>(o, ctx).unwrap();
                let xv = opnd(0);
                let xty = em.val_ty[xv as usize];
                let cases = sw.cases(ctx);
                if !sw.default_dest_operands(ctx).is_empty()
                    || cases.iter().any(|c| !c.dest_opds.is_empty())
                {
                    return None;
                }
                let def_i = bpos[&sw.default_dest(ctx)];
                em.flush_cross_block(bi)?;
                let xreg = em.load_val(xv, 0, inst_idx, sym_lookup, referenced)?;
                em.emit_zext_to_64(R11, xreg, xty);
                em.clear_cache();
                for c in cases {
                    let cv = mask(c.value.value().to_u128(), xty.bits()) as u64;
                    let ci = bpos[&c.dest];
                    // Compare R11 with imm64 (using RAX as temp; cache cleared after switch).
                    em.emit_mov_imm64(RAX, cv);
                    em.emit_cmp(R11, RAX, ScalarTy::I64);
                    em.emit_jcc_rel32(0x84, ci);
                }
                if def_i != bi + 1 {
                    em.emit_jmp_rel32(def_i);
                }
            } else if tid == TypeId::of::<ReturnOp>() {
                if let Some(rty) = ret_scalar {
                    let rv = opnd(0);
                    let rreg = em.load_val(rv, 0, inst_idx, sym_lookup, referenced)?;
                    if rreg != RAX {
                        em.emit_mov_rr64(RAX, rreg);
                    }
                    match f.exts.ret {
                        ArgExt::Zext => em.emit_zext_to_64(RAX, RAX, rty),
                        ArgExt::Sext => em.emit_sext_to_64(RAX, RAX, rty),
                        _ => {}
                    }
                }
                em.code.extend_from_slice(&[0xc9, 0xc3]); // leave; ret
            } else if tid == TypeId::of::<UnreachableOp>() {
                em.code.extend_from_slice(&[0x0f, 0x0b]); // ud2
            } else {
                return None;
            }
            inst_idx += 1;
        }
    }

    // Pass 3: patch prologue frame size (16-byte aligned) and branch targets.
    let frame_aligned = align_to(em.frame_used as u64, 16) as u32;
    if frame_aligned as u64 > 15 * 1024 {
        return None;
    }
    em.code[frame_patch_off..frame_patch_off + 4].copy_from_slice(&frame_aligned.to_le_bytes());
    for (patch_off, target_bi) in em.jcc_patches {
        let target_off = em.block_offs[target_bi] as i64;
        let rel = (target_off - (patch_off as i64 + 4)) as i32;
        em.code[patch_off..patch_off + 4].copy_from_slice(&rel.to_le_bytes());
    }

    Some(Compiled {
        bytes: em.code,
        relocs: em.relocs,
    })
}

fn block_succs(ctx: &Context, b: Ptr<BasicBlock>) -> Vec<Ptr<BasicBlock>> {
    let Some(term) = b.deref(ctx).get_tail() else {
        return Vec::new();
    };
    if op_cast::<dyn BranchOpInterface>(&*Operation::get_op_dyn(term, ctx)).is_some()
        || Operation::is_op::<BrOp>(term, ctx)
        || Operation::is_op::<CondBrOp>(term, ctx)
        || Operation::is_op::<SwitchOp>(term, ctx)
    {
        let n = term.deref(ctx).get_num_successors();
        (0..n).map(|k| term.deref(ctx).get_successor(ctx, k)).collect()
    } else {
        Vec::new()
    }
}

fn op_eligible_why(
    ctx: &Context,
    st: &State,
    op: Ptr<Operation>,
    sym_lookup: &dyn Fn(&str) -> Option<SymRef>,
) -> Result<(), &'static str> {
    let tid = Operation::op_type_id(op, ctx);
    if tid == TypeId::of::<AllocaOp>()
        || tid == TypeId::of::<ConstantOp>()
        || tid == TypeId::of::<AddressOfOp>()
        || tid == TypeId::of::<UndefOp>()
        || tid == TypeId::of::<PoisonOp>()
        || tid == TypeId::of::<ZeroOp>()
        || tid == TypeId::of::<LoadOp>()
        || tid == TypeId::of::<StoreOp>()
        || tid == TypeId::of::<GetElementPtrOp>()
        || tid == TypeId::of::<AddOp>()
        || tid == TypeId::of::<SubOp>()
        || tid == TypeId::of::<MulOp>()
        || tid == TypeId::of::<UDivOp>()
        || tid == TypeId::of::<SDivOp>()
        || tid == TypeId::of::<URemOp>()
        || tid == TypeId::of::<SRemOp>()
        || tid == TypeId::of::<AndOp>()
        || tid == TypeId::of::<OrOp>()
        || tid == TypeId::of::<XorOp>()
        || tid == TypeId::of::<ShlOp>()
        || tid == TypeId::of::<LShrOp>()
        || tid == TypeId::of::<AShrOp>()
        || tid == TypeId::of::<ICmpOp>()
        || tid == TypeId::of::<SelectOp>()
        || tid == TypeId::of::<ZExtOp>()
        || tid == TypeId::of::<SExtOp>()
        || tid == TypeId::of::<TruncOp>()
        || tid == TypeId::of::<BitcastOp>()
        || tid == TypeId::of::<PtrToIntOp>()
        || tid == TypeId::of::<IntToPtrOp>()
        || tid == TypeId::of::<BrOp>()
        || tid == TypeId::of::<CondBrOp>()
        || tid == TypeId::of::<SwitchOp>()
        || tid == TypeId::of::<ReturnOp>()
        || tid == TypeId::of::<UnreachableOp>()
    {
        if tid == TypeId::of::<StoreOp>() {
            let v = op.deref(ctx).get_operand(ctx, 0);
            if ScalarTy::from_pliron(ctx, v.get_type(ctx)).is_none() {
                return Err("store_ty");
            }
        }
        return Ok(());
    }
    if tid == TypeId::of::<CallIntrinsicOp>() {
        let Some(n) = st.intrinsics.get(op) else {
            return Err("intr:unk");
        };
        if matches!(
            n.as_str(),
            "llvm.lifetime.start"
                | "llvm.lifetime.end"
                | "llvm.assume"
                | "llvm.trap"
                | "llvm.expect"
                | "llvm.memcpy"
                | "llvm.memmove"
                | "llvm.memset"
        ) {
            return Ok(());
        }
        return Err(if n.contains("trap") {
            "intr:trap"
        } else if n.contains("assume") {
            "intr:assume"
        } else if n.contains("expect") {
            "intr:expect"
        } else if n.contains("overflow") {
            "intr:ovf"
        } else if n.contains("ctlz") || n.contains("cttz") || n.contains("ctpop") || n.contains("bswap") {
            "intr:bit"
        } else {
            "intr:other"
        });
    }
    if tid == TypeId::of::<CallOp>() {
        if st.invokes.get(op).is_some() {
            return Err("invoke");
        }
        let Some(cinfo) = st.calls.get(op) else {
            return Err("call:noinfo");
        };
        if cinfo.cc.is_some() || cinfo.tail {
            return Err("call:cc");
        }
        if cinfo.exts.params.iter().any(|e| matches!(e, ArgExt::ByVal(_))) {
            return Err("call:byval");
        }
        let TyK::Func(ret, params, false) = classify(ctx, cinfo.fn_ty) else {
            return Err("call:vararg");
        };
        if params.len() > ARG_REGS.len() {
            return Err("call:args>6");
        }
        if !params
            .iter()
            .all(|&pt| ScalarTy::from_pliron(ctx, pt).is_some())
        {
            return Err("call:param_ty");
        }
        if !matches!(classify(ctx, ret), TyK::Void) && ScalarTy::from_pliron(ctx, ret).is_none() {
            return Err("call:ret_ty");
        }
        let call = Operation::get_op::<CallOp>(op, ctx).unwrap();
        if let CallOpCallable::Direct(id) = call.callee(ctx) {
            let Some(sym) = st.ident_to_sym.get(&id.to_string()) else {
                return Err("call:nosym");
            };
            if !matches!(sym_lookup(sym), Some(SymRef::Func(_, true))) {
                return Err("call:symcc");
            }
        }
        return Ok(());
    }
    if tid == TypeId::of::<ExtractValueOp>() || tid == TypeId::of::<InsertValueOp>() {
        return Err("agg_val");
    }
    if tid == TypeId::of::<AtomicRmwOp>()
        || tid == TypeId::of::<AtomicCmpxchgOp>()
        || tid == TypeId::of::<FenceOp>()
    {
        return Err("atomic");
    }
    Err("other_op")
}

fn sext_val(bits: u128, ty: ScalarTy) -> i64 {
    let b = bits as u64;
    match ty {
        ScalarTy::I1 => if b & 1 != 0 { -1 } else { 0 },
        ScalarTy::I8 => (b as i8) as i64,
        ScalarTy::I16 => (b as i16) as i64,
        ScalarTy::I32 => (b as i32) as i64,
        ScalarTy::I64 | ScalarTy::Ptr => b as i64,
    }
}

#[inline]
fn pool_idx(reg: u8) -> usize {
    POOL.iter().position(|&r| r == reg).unwrap()
}

#[inline]
fn modrm(md: u8, reg: u8, rm: u8) -> u8 {
    ((md & 3) << 6) | ((reg & 7) << 3) | (rm & 7)
}

struct Emitter {
    code: Vec<u8>,
    relocs: Vec<ModuleReloc>,
    frame_used: i32,
    val_ty: Vec<ScalarTy>,
    val_const: Vec<Option<ConstVal>>,
    alloca_off: FxHashMap<u32, i32>,
    last_use: Vec<u32>,
    multi_block: Vec<bool>,
    val_reg: Vec<Option<u8>>,
    val_slot: Vec<Option<i32>>,
    val_dirty: Vec<bool>,
    reg_val: [Option<u32>; 8],
    lru_tick: u32,
    reg_age: [u32; 8],
    block_offs: Vec<u32>,
    jcc_patches: Vec<(usize, usize)>,
}

impl Emitter {
    fn touch(&mut self, slot: usize) {
        self.lru_tick = self.lru_tick.wrapping_add(1);
        self.reg_age[slot] = self.lru_tick;
    }

    fn ensure_slot(&mut self, vid: u32) -> Option<i32> {
        if let Some(off) = self.val_slot[vid as usize] {
            return Some(off);
        }
        let next = align_to(self.frame_used as u64, 8) as i32 + 8;
        if next as u64 > 15 * 1024 {
            return None;
        }
        self.frame_used = next;
        let off = -next;
        self.val_slot[vid as usize] = Some(off);
        Some(off)
    }

    fn alloc_scratch_slot(&mut self) -> Option<i32> {
        let next = align_to(self.frame_used as u64, 8) as i32 + 8;
        if next as u64 > 15 * 1024 {
            return None;
        }
        self.frame_used = next;
        Some(-next)
    }

    fn clear_cache(&mut self) {
        for slot in 0..8 {
            if let Some(v) = self.reg_val[slot].take() {
                self.val_reg[v as usize] = None;
                self.val_dirty[v as usize] = false;
            }
        }
    }

    fn evict_slot(&mut self, slot: usize) -> Option<()> {
        if let Some(v) = self.reg_val[slot].take() {
            let r = POOL[slot];
            if self.val_dirty[v as usize] {
                let off = self.ensure_slot(v)?;
                self.emit_store_rbp(off, r);
                self.val_dirty[v as usize] = false;
            }
            self.val_reg[v as usize] = None;
        }
        Some(())
    }

    fn evict_reg(&mut self, reg: u8) -> Option<()> {
        self.evict_slot(pool_idx(reg))
    }

    fn release_if_dead(&mut self, vid: u32, cur_idx: u32) {
        if self.last_use[vid as usize] <= cur_idx && !self.multi_block[vid as usize] {
            if let Some(r) = self.val_reg[vid as usize].take() {
                self.reg_val[pool_idx(r)] = None;
            }
            self.val_dirty[vid as usize] = false;
        }
    }

    fn flush_all_dirty(&mut self) -> Option<()> {
        for slot in 0..8 {
            if let Some(v) = self.reg_val[slot] {
                if self.val_dirty[v as usize] {
                    let off = self.ensure_slot(v)?;
                    self.emit_store_rbp(off, POOL[slot]);
                    self.val_dirty[v as usize] = false;
                }
            }
        }
        Some(())
    }

    fn flush_cross_block(&mut self, _bi: usize) -> Option<()> {
        for slot in 0..8 {
            if let Some(v) = self.reg_val[slot] {
                if self.val_dirty[v as usize] && self.multi_block[v as usize] {
                    let off = self.ensure_slot(v)?;
                    self.emit_store_rbp(off, POOL[slot]);
                    self.val_dirty[v as usize] = false;
                }
            }
        }
        Some(())
    }

    fn alloc_reg(&mut self, locked_mask: u16, cur_idx: u32) -> Option<u8> {
        // First prefer an empty register or one holding a dead value.
        for slot in 0..8 {
            let r = POOL[slot];
            if locked_mask & (1u16 << r) != 0 {
                continue;
            }
            match self.reg_val[slot] {
                None => {
                    self.touch(slot);
                    return Some(r);
                }
                Some(v) if self.last_use[v as usize] < cur_idx && !self.multi_block[v as usize] => {
                    self.reg_val[slot] = None;
                    self.val_reg[v as usize] = None;
                    self.val_dirty[v as usize] = false;
                    self.touch(slot);
                    return Some(r);
                }
                _ => {}
            }
        }
        // Otherwise evict the least-recently-used unlocked register.
        let mut best: Option<(usize, u32)> = None;
        for slot in 0..8 {
            let r = POOL[slot];
            if locked_mask & (1u16 << r) != 0 {
                continue;
            }
            let age = self.reg_age[slot];
            if best.is_none_or(|(_, ba)| age < ba) {
                best = Some((slot, age));
            }
        }
        let (slot, _) = best?;
        self.evict_slot(slot)?;
        self.touch(slot);
        Some(POOL[slot])
    }

    fn bind_result(&mut self, vid: u32, reg: u8) {
        let slot = pool_idx(reg);
        if let Some(old) = self.reg_val[slot] {
            self.val_reg[old as usize] = None;
        }
        self.reg_val[slot] = Some(vid);
        self.val_reg[vid as usize] = Some(reg);
        self.val_dirty[vid as usize] = true;
        self.touch(slot);
    }

    fn load_val(
        &mut self,
        vid: u32,
        locked_mask: u16,
        cur_idx: u32,
        sym_lookup: &dyn Fn(&str) -> Option<SymRef>,
        referenced: &mut FxHashSet<u32>,
    ) -> Option<u8> {
        if let Some(r) = self.val_reg[vid as usize] {
            self.touch(pool_idx(r));
            return Some(r);
        }
        let r = self.alloc_reg(locked_mask, cur_idx)?;
        self.materialize_into(r, vid, sym_lookup, referenced);
        // Cache only real SSA values (constants/allocas are cheap to remat,
        // but caching them avoids redundant reloads within the same block).
        let slot = pool_idx(r);
        self.reg_val[slot] = Some(vid);
        self.val_reg[vid as usize] = Some(r);
        self.val_dirty[vid as usize] = false;
        self.touch(slot);
        Some(r)
    }

    fn materialize_into(
        &mut self,
        dst_reg: u8,
        vid: u32,
        sym_lookup: &dyn Fn(&str) -> Option<SymRef>,
        referenced: &mut FxHashSet<u32>,
    ) {
        if let Some(r) = self.val_reg[vid as usize] {
            if r != dst_reg {
                self.emit_mov_rr64(dst_reg, r);
            }
            return;
        }
        if let Some(&off) = self.alloca_off.get(&vid) {
            self.emit_lea_rbp(dst_reg, off);
            return;
        }
        if let Some(c) = self.val_const[vid as usize].clone() {
            match c {
                ConstVal::Bits(b) => {
                    let v = match self.val_ty[vid as usize] {
                        ScalarTy::I1 => (b as u64) & 1,
                        ScalarTy::I8 => (b as u64) & 0xff,
                        ScalarTy::I16 => (b as u64) & 0xffff,
                        ScalarTy::I32 => (b as u64) & 0xffff_ffff,
                        ScalarTy::I64 | ScalarTy::Ptr => b as u64,
                    };
                    self.emit_mov_imm64(dst_reg, v);
                }
                ConstVal::Zero | ConstVal::Undef => {
                    self.emit_xor_zero(dst_reg);
                }
                ConstVal::Sym { sym, off } => {
                    let target = match sym_lookup(&sym).expect("verified symbol") {
                        SymRef::Func(fid, _) => {
                            referenced.insert(fid.as_u32());
                            ModuleRelocTarget::from(fid)
                        }
                        SymRef::Data(did, _) => ModuleRelocTarget::from(did),
                    };
                    self.emit_load_got(dst_reg, target);
                    if off != 0 {
                        self.emit_add_imm64(dst_reg, off);
                    }
                }
                _ => unreachable!("filtered in Pass 0"),
            }
            return;
        }
        let off = self.val_slot[vid as usize].expect("spilled cross-block value has home slot");
        self.emit_load_rbp(dst_reg, off);
    }

    /// Cycle-safe parallel assignment of incoming branch args into successor
    /// block param home slots.
    fn emit_phi_moves(
        &mut self,
        args: &[u32],
        params: &[u32],
        sym_lookup: &dyn Fn(&str) -> Option<SymRef>,
        referenced: &mut FxHashSet<u32>,
    ) -> Option<()> {
        if args.is_empty() {
            return Some(());
        }
        if args.len() == 1 {
            let pslot = self.ensure_slot(params[0])?;
            self.materialize_into(R11, args[0], sym_lookup, referenced);
            self.emit_store_rbp(pslot, R11);
            return Some(());
        }
        // Evaluate all incoming args into staging slots first so mutual swaps
        // (e.g. `(a, b) -> (b, a)`) never clobber an unread source.
        let mut stage = Vec::with_capacity(args.len());
        for &a in args {
            let s = self.alloc_scratch_slot()?;
            self.materialize_into(R11, a, sym_lookup, referenced);
            self.emit_store_rbp(s, R11);
            stage.push(s);
        }
        for (s, &p) in stage.into_iter().zip(params) {
            let pslot = self.ensure_slot(p)?;
            self.emit_load_rbp(R11, s);
            self.emit_store_rbp(pslot, R11);
        }
        Some(())
    }

    // ---- Low-level x86-64 encoders ----

    fn emit_rex(&mut self, w: bool, r: u8, x: u8, b: u8) {
        let mut byte = 0x40u8;
        if w {
            byte |= 0x08;
        }
        if r >= 8 {
            byte |= 0x04;
        }
        if x >= 8 {
            byte |= 0x02;
        }
        if b >= 8 {
            byte |= 0x01;
        }
        if byte != 0x40 {
            self.code.push(byte);
        }
    }

    fn emit_rex_byte_op(&mut self, r: u8, b: u8) {
        // Needed for SIL/DIL/SPL/BPL (regs 4..7) as well as R8B..R15B.
        let mut byte = 0x40u8;
        if r >= 8 {
            byte |= 0x04;
        }
        if b >= 8 {
            byte |= 0x01;
        }
        if byte != 0x40 || r >= 4 || b >= 4 {
            self.code.push(byte);
        }
    }

    fn emit_xor_zero(&mut self, reg: u8) {
        self.emit_rex(false, reg, 0, reg);
        self.code.extend_from_slice(&[0x31, modrm(3, reg, reg)]);
    }

    fn emit_mov_rr64(&mut self, dst: u8, src: u8) {
        if dst == src {
            return;
        }
        self.emit_rex(true, src, 0, dst);
        self.code.extend_from_slice(&[0x89, modrm(3, src, dst)]);
    }

    fn emit_mov_imm64(&mut self, dst: u8, imm: u64) {
        if imm == 0 {
            self.emit_xor_zero(dst);
        } else if imm <= u32::MAX as u64 {
            self.emit_rex(false, 0, 0, dst);
            self.code.push(0xb8 + (dst & 7));
            self.code.extend_from_slice(&(imm as u32).to_le_bytes());
        } else {
            self.emit_rex(true, 0, 0, dst);
            self.code.push(0xb8 + (dst & 7));
            self.code.extend_from_slice(&imm.to_le_bytes());
        }
    }

    fn emit_lea_rbp(&mut self, dst: u8, off: i32) {
        self.emit_rex(true, dst, 0, RBP);
        self.code.extend_from_slice(&[0x8d, modrm(2, dst, RBP)]);
        self.code.extend_from_slice(&off.to_le_bytes());
    }

    fn emit_load_rbp(&mut self, dst: u8, off: i32) {
        self.emit_rex(true, dst, 0, RBP);
        self.code.extend_from_slice(&[0x8b, modrm(2, dst, RBP)]);
        self.code.extend_from_slice(&off.to_le_bytes());
    }

    fn emit_store_rbp(&mut self, off: i32, src: u8) {
        self.emit_rex(true, src, 0, RBP);
        self.code.extend_from_slice(&[0x89, modrm(2, src, RBP)]);
        self.code.extend_from_slice(&off.to_le_bytes());
    }

    fn emit_load_got(&mut self, dst: u8, target: ModuleRelocTarget) {
        // mov dst, [rip + disp32] (GOTPCREL)
        self.emit_rex(true, dst, 0, 0);
        self.code.extend_from_slice(&[0x8b, modrm(0, dst, 5)]);
        let offset = self.code.len() as u32;
        self.code.extend_from_slice(&0u32.to_le_bytes());
        self.relocs.push(ModuleReloc {
            kind: Reloc::X86GOTPCRel4,
            offset,
            name: target,
            addend: -4,
        });
    }

    fn emit_call_reloc(&mut self, target: ModuleRelocTarget) {
        self.code.push(0xe8);
        let offset = self.code.len() as u32;
        self.code.extend_from_slice(&0u32.to_le_bytes());
        self.relocs.push(ModuleReloc {
            kind: Reloc::X86CallPLTRel4,
            offset,
            name: target,
            addend: -4,
        });
    }

    fn emit_mem_modrm(&mut self, reg: u8, base: u8) {
        let low = base & 7;
        if low == 4 {
            // RSP/R12 requires SIB byte 0x24.
            self.code.extend_from_slice(&[modrm(0, reg, 4), 0x24]);
        } else if low == 5 {
            // RBP/R13 requires disp8 = 0.
            self.code.extend_from_slice(&[modrm(1, reg, 5), 0x00]);
        } else {
            self.code.push(modrm(0, reg, low));
        }
    }

    fn emit_load_from_reg(&mut self, dst: u8, base: u8, ty: ScalarTy) {
        match ty {
            ScalarTy::I1 | ScalarTy::I8 => {
                // movzx r32, byte [base]
                self.emit_rex(false, dst, 0, base);
                self.code.extend_from_slice(&[0x0f, 0xb6]);
                self.emit_mem_modrm(dst, base);
                if ty == ScalarTy::I1 {
                    self.emit_and_imm8(dst, 1);
                }
            }
            ScalarTy::I16 => {
                // movzx r32, word [base]
                self.emit_rex(false, dst, 0, base);
                self.code.extend_from_slice(&[0x0f, 0xb7]);
                self.emit_mem_modrm(dst, base);
            }
            ScalarTy::I32 => {
                self.emit_rex(false, dst, 0, base);
                self.code.push(0x8b);
                self.emit_mem_modrm(dst, base);
            }
            ScalarTy::I64 | ScalarTy::Ptr => {
                self.emit_rex(true, dst, 0, base);
                self.code.push(0x8b);
                self.emit_mem_modrm(dst, base);
            }
        }
    }

    fn emit_store_to_reg(&mut self, base: u8, src: u8, ty: ScalarTy) {
        match ty {
            ScalarTy::I1 | ScalarTy::I8 => {
                self.emit_rex_byte_op(src, base);
                self.code.push(0x88);
                self.emit_mem_modrm(src, base);
            }
            ScalarTy::I16 => {
                self.code.push(0x66);
                self.emit_rex(false, src, 0, base);
                self.code.push(0x89);
                self.emit_mem_modrm(src, base);
            }
            ScalarTy::I32 => {
                self.emit_rex(false, src, 0, base);
                self.code.push(0x89);
                self.emit_mem_modrm(src, base);
            }
            ScalarTy::I64 | ScalarTy::Ptr => {
                self.emit_rex(true, src, 0, base);
                self.code.push(0x89);
                self.emit_mem_modrm(src, base);
            }
        }
    }

    fn emit_add_rr64(&mut self, dst: u8, src: u8) {
        self.emit_rex(true, src, 0, dst);
        self.code.extend_from_slice(&[0x01, modrm(3, src, dst)]);
    }

    fn emit_add_imm64(&mut self, dst: u8, imm: i64) {
        if let Ok(i32v) = i32::try_from(imm) {
            self.emit_rex(true, 0, 0, dst);
            self.code.extend_from_slice(&[0x81, modrm(3, 0, dst)]);
            self.code.extend_from_slice(&i32v.to_le_bytes());
        } else {
            self.emit_mov_imm64(R11, imm as u64);
            self.emit_add_rr64(dst, R11);
        }
    }

    fn emit_imul_imm64(&mut self, reg: u8, scale: i64) {
        if let Ok(i32v) = i32::try_from(scale) {
            self.emit_rex(true, reg, 0, reg);
            self.code.extend_from_slice(&[0x69, modrm(3, reg, reg)]);
            self.code.extend_from_slice(&i32v.to_le_bytes());
        } else {
            // Preserve `reg` via `imul` only if reg != R11; caller passes R11,
            // so materialize scale into a free step via push/pop if huge.
            self.code.push(0x50); // push rax
            self.emit_mov_imm64(RAX, scale as u64);
            self.emit_imul_rr(true, reg, RAX);
            self.code.push(0x58); // pop rax
        }
    }

    fn emit_alu_rr(&mut self, op: u8, is64: bool, dst: u8, src: u8) {
        self.emit_rex(is64, src, 0, dst);
        self.code.extend_from_slice(&[op, modrm(3, src, dst)]);
    }

    fn emit_imul_rr(&mut self, is64: bool, dst: u8, src: u8) {
        self.emit_rex(is64, dst, 0, src);
        self.code.extend_from_slice(&[0x0f, 0xaf, modrm(3, dst, src)]);
    }

    fn emit_and_imm8(&mut self, dst: u8, imm: u8) {
        self.emit_rex(false, 0, 0, dst);
        self.code.extend_from_slice(&[0x83, modrm(3, 4, dst), imm]);
    }

    fn emit_shift_cl(&mut self, dst: u8, ext: u8, ty: ScalarTy) {
        match ty {
            ScalarTy::I1 | ScalarTy::I8 => {
                self.emit_rex_byte_op(0, dst);
                self.code.extend_from_slice(&[0xd2, modrm(3, ext, dst)]);
            }
            ScalarTy::I16 => {
                self.code.push(0x66);
                self.emit_rex(false, 0, 0, dst);
                self.code.extend_from_slice(&[0xd3, modrm(3, ext, dst)]);
            }
            ScalarTy::I32 => {
                self.emit_rex(false, 0, 0, dst);
                self.code.extend_from_slice(&[0xd3, modrm(3, ext, dst)]);
            }
            ScalarTy::I64 | ScalarTy::Ptr => {
                self.emit_rex(true, 0, 0, dst);
                self.code.extend_from_slice(&[0xd3, modrm(3, ext, dst)]);
            }
        }
    }

    fn emit_zext_to_64(&mut self, dst: u8, src: u8, ty: ScalarTy) {
        match ty {
            ScalarTy::I1 => {
                if dst != src {
                    self.emit_mov_rr64(dst, src);
                }
                self.emit_and_imm8(dst, 1);
            }
            ScalarTy::I8 => {
                self.emit_rex_byte_op(dst, src);
                self.code.extend_from_slice(&[0x0f, 0xb6, modrm(3, dst, src)]);
            }
            ScalarTy::I16 => {
                self.emit_rex(false, dst, 0, src);
                self.code.extend_from_slice(&[0x0f, 0xb7, modrm(3, dst, src)]);
            }
            ScalarTy::I32 => {
                // 32-bit mov zero-extends into 64-bit register.
                self.emit_rex(false, src, 0, dst);
                self.code.extend_from_slice(&[0x89, modrm(3, src, dst)]);
            }
            ScalarTy::I64 | ScalarTy::Ptr => self.emit_mov_rr64(dst, src),
        }
    }

    fn emit_sext_to_64(&mut self, dst: u8, src: u8, ty: ScalarTy) {
        match ty {
            ScalarTy::I1 => {
                // (src & 1) -> neg -> 0 or -1
                if dst != src {
                    self.emit_mov_rr64(dst, src);
                }
                self.emit_and_imm8(dst, 1);
                self.emit_rex(true, 0, 0, dst);
                self.code.extend_from_slice(&[0xf7, modrm(3, 3, dst)]); // neg dst
            }
            ScalarTy::I8 => {
                self.emit_rex(true, dst, 0, src);
                self.code.extend_from_slice(&[0x0f, 0xbe, modrm(3, dst, src)]);
            }
            ScalarTy::I16 => {
                self.emit_rex(true, dst, 0, src);
                self.code.extend_from_slice(&[0x0f, 0xbf, modrm(3, dst, src)]);
            }
            ScalarTy::I32 => {
                // movsxd dst, src32 (REX.W 63)
                self.emit_rex(true, dst, 0, src);
                self.code.extend_from_slice(&[0x63, modrm(3, dst, src)]);
            }
            ScalarTy::I64 | ScalarTy::Ptr => self.emit_mov_rr64(dst, src),
        }
    }

    fn emit_cmp(&mut self, lhs: u8, rhs: u8, ty: ScalarTy) {
        match ty {
            ScalarTy::I1 | ScalarTy::I8 => {
                self.emit_rex_byte_op(rhs, lhs);
                self.code.extend_from_slice(&[0x38, modrm(3, rhs, lhs)]);
            }
            ScalarTy::I16 => {
                self.code.push(0x66);
                self.emit_rex(false, rhs, 0, lhs);
                self.code.extend_from_slice(&[0x39, modrm(3, rhs, lhs)]);
            }
            ScalarTy::I32 => {
                self.emit_rex(false, rhs, 0, lhs);
                self.code.extend_from_slice(&[0x39, modrm(3, rhs, lhs)]);
            }
            ScalarTy::I64 | ScalarTy::Ptr => {
                self.emit_rex(true, rhs, 0, lhs);
                self.code.extend_from_slice(&[0x39, modrm(3, rhs, lhs)]);
            }
        }
    }

    fn emit_setcc(&mut self, dst: u8, pred: ICmpPredicateAttr) {
        let cc = match pred {
            ICmpPredicateAttr::EQ => 0x94,
            ICmpPredicateAttr::NE => 0x95,
            ICmpPredicateAttr::SLT => 0x9c,
            ICmpPredicateAttr::SLE => 0x9e,
            ICmpPredicateAttr::SGT => 0x9f,
            ICmpPredicateAttr::SGE => 0x9d,
            ICmpPredicateAttr::ULT => 0x92,
            ICmpPredicateAttr::ULE => 0x96,
            ICmpPredicateAttr::UGT => 0x97,
            ICmpPredicateAttr::UGE => 0x93,
        };
        self.emit_rex_byte_op(0, dst);
        self.code.extend_from_slice(&[0x0f, cc, modrm(3, 0, dst)]);
        // movzx dst32, dst8
        self.emit_rex_byte_op(dst, dst);
        self.code.extend_from_slice(&[0x0f, 0xb6, modrm(3, dst, dst)]);
    }

    fn emit_test_bit0(&mut self, reg: u8) {
        self.emit_rex_byte_op(0, reg);
        self.code.extend_from_slice(&[0xf6, modrm(3, 0, reg), 1]);
    }

    fn emit_jmp_rel32(&mut self, target_bi: usize) {
        self.code.push(0xe9);
        let patch = self.code.len();
        self.code.extend_from_slice(&0u32.to_le_bytes());
        self.jcc_patches.push((patch, target_bi));
    }

    fn emit_jcc_rel32(&mut self, cc2: u8, target_bi: usize) {
        self.code.extend_from_slice(&[0x0f, cc2]);
        let patch = self.code.len();
        self.code.extend_from_slice(&0u32.to_le_bytes());
        self.jcc_patches.push((patch, target_bi));
    }
}
