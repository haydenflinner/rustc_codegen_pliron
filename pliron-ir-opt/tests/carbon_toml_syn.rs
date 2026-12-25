//! Regression tests for `carbon/toml-syn-iropt` IR optimizations.

use cranelift_module::Linkage;
use pliron::builtin::op_interfaces::SymbolOpInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{IntegerType, Signedness};
use pliron::context::{Context, Ptr};
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron::r#type::TypeHandle;
use pliron_ir_opt::cleanup::{Pure, has_loop};
use pliron_ir_opt::constload::ImageCache;
use pliron_ir_opt::inline::{blocks, ops};
use pliron_ir_opt::sroa::mk_const;
use pliron_ir_opt::state::{ConstVal, Exts, FuncInfo, GlobalInfo, State};
use pliron_llvm::ops::{AllocaOp, CallOp, CondBrOp, ConstantOp, FuncOp, GetElementPtrOp, LoadOp};
use pliron_llvm::types::{ArrayType, PointerType, StructLayout, StructType};
use rustc_hash::FxHashMap;

/// Exact post-SROA shape of `["r\"", "r#\"", "b\"", "br#"].iter().any(|p| input.starts_with(p))`:
/// - promoted pointer cursor alloca `cur_slot` stepping `@prefixes + 0 .. @prefixes + 64` by 16
/// - relocation-bearing immutable global `@prefixes: [{ptr, i64}; 4]`
/// - early data-dependent `.any()` exit AND a 2-hop exit-cone panic block reading in-loop `plen`
const SLICE_ITER_ANY_SRC: &str = r#"
builtin.module @m {
^block_0_0():
  llvm.func @memcmp: llvm.func <builtin.integer i32(llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false> [];
  llvm.func @slice_fail: llvm.func <llvm.void(builtin.integer i64, builtin.integer i64) variadic = false> [];
  llvm.func @check_prefix: llvm.func <builtin.integer i1(llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(in_ptr: llvm.ptr (0), in_len: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    sixtyfour = llvm.constant <builtin.integer <64: i64>> : builtin.integer i64;
    zero32 = llvm.constant <builtin.integer <0: i32>> : builtin.integer i32;
    t1 = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
    f0 = llvm.constant <builtin.integer <0: i1>> : builtin.integer i1;
    tbl = llvm.undef : llvm.ptr (0);
    cur_slot = llvm.alloca [llvm.ptr (0) x one] : llvm.ptr (0);
    end_ptr = llvm.gep <builtin.integer i8> (tbl, sixtyfour)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *cur_slot <- tbl;
    llvm.br ^hdr()
  ^hdr():
    cur = llvm.load cur_slot : llvm.ptr (0);
    done = llvm.icmp cur <EQ> end_ptr : builtin.integer i1;
    llvm.cond_br if done ^exit_false() else ^step()
  ^step():
    next = llvm.gep <builtin.integer i8> (cur, sixteen)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *cur_slot <- next;
    pptr = llvm.load cur : llvm.ptr (0);
    plen_addr = llvm.gep <builtin.integer i8> (cur, eight)[OperandIdx(1)] : llvm.ptr (0);
    plen = llvm.load plen_addr : builtin.integer i64;
    enough = llvm.icmp in_len <UGE> plen : builtin.integer i1;
    llvm.cond_br if enough ^chk_bounds() else ^latch()
  ^chk_bounds():
    ok_b = llvm.icmp plen <ULE> in_len : builtin.integer i1;
    llvm.cond_br if ok_b ^do_cmp() else ^fail_hop()
  ^fail_hop():
    llvm.br ^fail_sink()
  ^fail_sink():
    fc = llvm.call @slice_fail (plen, in_len) : llvm.func <llvm.void(builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.unreachable
  ^do_cmp():
    mc = llvm.call @memcmp (pptr, in_ptr, plen) : llvm.func <builtin.integer i32(llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
    hit = llvm.icmp mc <EQ> zero32 : builtin.integer i1;
    llvm.cond_br if hit ^exit_true() else ^latch()
  ^latch():
    llvm.br ^hdr()
  ^exit_true():
    llvm.return t1
  ^exit_false():
    llvm.return f0
  }
}
"#;

fn setup_slice_iter_module(ctx: &mut Context) -> (State, Ptr<Operation>) {
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, SLICE_ITER_ANY_SRC)
        .expect("parse");
    let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let mut st = State::default();

    for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
        let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else {
            continue;
        };
        let sym = f.get_symbol_name(ctx).to_string();
        st.ident_to_sym.insert(sym.clone(), sym.clone());
        st.funcs.insert(
            sym,
            FuncInfo {
                op: fop,
                ty: f.get_type(ctx).into(),
                linkage: Linkage::Local,
                exts: Exts::default(),
                no_inline: false,
                always_inline: false,
                inline_hint: false,
                cold: false,
                nounwind: false,
                odr: false,
                sret_ty: None,
                frozen: Vec::new(),
                noalias: Vec::new(),
                nonnull: Vec::new(),
                ret_nonnull: 0,
                nparams: 2,
                tail_cc: false,
                target_features: 0,
            },
        );
    }

    let f = st.funcs["check_prefix"].op;
    let ptr_ty: TypeHandle = PointerType::get(ctx, 0).into();
    let i64_ty: TypeHandle = IntegerType::get(ctx, 64, Signedness::Signless).into();
    let i8_ty: TypeHandle = IntegerType::get(ctx, 8, Signedness::Signless).into();

    // Build `@prefixes: [{ptr, i64}; 4]` with pointer relocations to `@p0..@p3` and lengths `[2, 3, 2, 3]`.
    let pair_ty: TypeHandle =
        StructType::get_unnamed(ctx, (vec![ptr_ty, i64_ty], StructLayout::Unpacked)).into();
    let arr_ty: TypeHandle = ArrayType::get(ctx, pair_ty, 4).into();
    let lens = [2u128, 3, 2, 3];
    let mut elems = Vec::new();
    for (idx, &len) in lens.iter().enumerate() {
        let psym = format!("p{idx}");
        let bytes_ty: TypeHandle = ArrayType::get(ctx, i8_ty, len as u64).into();
        let binit = mk_const(ctx, &mut st, bytes_ty, ConstVal::Bytes(vec![b'r'; len as usize]));
        st.globals.insert(
            psym.clone(),
            GlobalInfo {
                ty: bytes_ty,
                init: Some(binit),
                align: 1,
                mutable: false,
                tls: false,
                linkage: Linkage::Local,
                used: false,
                section: None,
            },
        );
        let pv = mk_const(ctx, &mut st, ptr_ty, ConstVal::Sym { sym: psym, off: 0 });
        let lv = mk_const(ctx, &mut st, i64_ty, ConstVal::Bits(len));
        let pair_v = mk_const(ctx, &mut st, pair_ty, ConstVal::Agg(vec![pv, lv]));
        elems.push(pair_v);
    }
    let arr_init = mk_const(ctx, &mut st, arr_ty, ConstVal::Agg(elems));
    st.globals.insert(
        "prefixes".to_string(),
        GlobalInfo {
            ty: arr_ty,
            init: Some(arr_init),
            align: 8,
            mutable: false,
            tls: false,
            linkage: Linkage::Local,
            used: false,
            section: None,
        },
    );

    let entry = blocks(ctx, f)[0];
    let eops = ops(ctx, entry);
    // Register side-table constants for `one`, `eight`, `sixteen`, `sixtyfour`, `zero32`, `t1`, `f0`, `tbl`.
    st.consts.insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
    st.consts.insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(8));
    st.consts.insert(eops[2].deref(ctx).get_result(ctx, 0), ConstVal::Bits(16));
    st.consts.insert(eops[3].deref(ctx).get_result(ctx, 0), ConstVal::Bits(64));
    st.consts.insert(eops[4].deref(ctx).get_result(ctx, 0), ConstVal::Bits(0));
    st.consts.insert(eops[5].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
    st.consts.insert(eops[6].deref(ctx).get_result(ctx, 0), ConstVal::Bits(0));
    st.consts.insert(
        eops[7].deref(ctx).get_result(ctx, 0),
        ConstVal::Sym {
            sym: "prefixes".to_string(),
            off: 0,
        },
    );
    let cur_slot = eops[8].deref(ctx).get_result(ctx, 0);
    assert!(Operation::is_op::<AllocaOp>(eops[8], ctx));
    st.allocas.insert(cur_slot, (8, 8));
    st.promoted.insert(cur_slot, ptr_ty);

    // Ensure `end_ptr` GEP resolves cleanly.
    assert!(Operation::is_op::<GetElementPtrOp>(eops[9], ctx));

    (st, f)
}

#[test]
fn slice_iter_any_unrolls_and_folds_reloc_table_loads() {
    // Baseline without `irunroll`: `constload` alone cannot fold any load
    // through the loop-carried pointer `cur`, leaving the loop and 1 `memcmp`.
    {
        let ctx = &mut Context::new();
        let (mut st, f) = setup_slice_iter_module(ctx);
        let mut images = ImageCache::default();
        let folded = pliron_ir_opt::constload::run_fn(ctx, &mut st, f, &mut images);
        assert_eq!(folded, 0, "loop-carried pointer blocks constload without irunroll");
        assert!(has_loop(ctx, f), "loop remains without irunroll");
    }

    // With `irunroll`: the 4-element pointer loop fully unrolls, the tail loop
    // and write-only `cur_slot` alloca are eliminated, and `constload` folds
    // all 4 `(ptr, len)` pairs from `@prefixes` into `@p0..@p3` and `[2, 3, 2, 3]`.
    let ctx = &mut Context::new();
    let (mut st, f) = setup_slice_iter_module(ctx);
    let pure = Pure::new();
    let mut images = ImageCache::default();
    let n = pliron_ir_opt::irunroll::run_fn(ctx, &mut st, &pure, &mut images, f);
    assert_eq!(n, 1, "expected 1 loop unrolled");
    assert!(!has_loop(ctx, f), "residual loop tail must be folded away");

    let all_ops: Vec<Ptr<Operation>> = blocks(ctx, f)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .collect();
    let remaining_loads = all_ops
        .iter()
        .filter(|&&o| Operation::is_op::<LoadOp>(o, ctx))
        .count();
    assert_eq!(remaining_loads, 0, "all cursor and table loads must fold away");
    let remaining_allocas = all_ops
        .iter()
        .filter(|&&o| Operation::is_op::<AllocaOp>(o, ctx))
        .count();
    assert_eq!(remaining_allocas, 0, "write-only cursor alloca must be erased");

    let memcmps: Vec<Ptr<Operation>> = all_ops
        .into_iter()
        .filter(|&o| {
            Operation::get_op::<CallOp>(o, ctx).is_some_and(|c| {
                c.get_attr_llvm_call_callee(ctx)
                    .is_some_and(|id| AsRef::<str>::as_ref(id.as_ref()) == "memcmp")
            })
        })
        .collect();
    assert_eq!(memcmps.len(), 4, "expected 4 unrolled memcmp calls");

    let expected = [("p0", 2u128), ("p1", 3), ("p2", 2), ("p3", 3)];
    for (call, (exp_sym, exp_len)) in memcmps.into_iter().zip(expected) {
        let p_arg = call.deref(ctx).get_operand(ctx, 0);
        let len_arg = call.deref(ctx).get_operand(ctx, 2);
        assert_eq!(
            st.consts.get(p_arg),
            Some(&ConstVal::Sym {
                sym: exp_sym.to_string(),
                off: 0
            }),
            "memcmp ptr arg should fold to @{exp_sym}"
        );
        assert_eq!(
            st.consts.get(len_arg),
            Some(&ConstVal::Bits(exp_len)),
            "memcmp len arg should fold to {exp_len}"
        );
    }

    // Verify SSA dominance (`Dom`) is intact across all blocks including the
    // 2-hop LCSSA-repaired `fail_sink` exit cone.
    let dom = pliron_ir_opt::domcheck::Dom::new(ctx, &st, f).expect("dom");
    for b in blocks(ctx, f) {
        assert!(dom.contains(b), "unreachable block survived");
        let bops = ops(ctx, b);
        for (oi, &op) in bops.iter().enumerate() {
            for v in op.deref(ctx).operands(ctx) {
                if let Some(dop) = v.defining_op() {
                    if let Some(db) = dop.deref(ctx).get_parent_block() {
                        if db == b {
                            let dpos = bops.iter().position(|&x| x == dop).unwrap();
                            assert!(dpos < oi, "use before def in same block");
                        } else {
                            assert!(dom.dominates(db, b), "op def must dominate use");
                        }
                    }
                } else if let Some(db) = v.defining_block() {
                    assert!(dom.dominates(db, b), "block arg must dominate use");
                }
            }
        }
    }
}

/// Regression test (`adler2::Adler32::write_slice`): an inlined array `AllocaOp`
/// defined in a non-entry block must keep all unrolled `gep(arr, k * stride)`
/// instructions dominated by `arr`'s defining `AllocaOp`.
#[test]
fn non_entry_alloca_cursor_keeps_gep_dominated_by_alloca() {
    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64(builtin.integer i1) variadic = false> [] {
  ^entry(flag: builtin.integer i1):
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    llvm.cond_br if flag ^inlined() else ^ret_zero()
  ^ret_zero():
    llvm.return z
  ^inlined():
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    twentyfour = llvm.constant <builtin.integer <24: i64>> : builtin.integer i64;
    arr = llvm.alloca [llvm.array [3 x builtin.integer i64] x one] : llvm.ptr (0);
    cur_slot = llvm.alloca [llvm.ptr (0) x one] : llvm.ptr (0);
    acc_slot = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    end_ptr = llvm.gep <builtin.integer i8> (arr, twentyfour)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *arr <- eight;
    llvm.store *cur_slot <- arr;
    llvm.store *acc_slot <- z;
    llvm.br ^hdr()
  ^hdr():
    cur = llvm.load cur_slot : llvm.ptr (0);
    done = llvm.icmp cur <EQ> end_ptr : builtin.integer i1;
    llvm.cond_br if done ^exit() else ^body()
  ^body():
    next = llvm.gep <builtin.integer i8> (cur, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *cur_slot <- next;
    val = llvm.load cur : builtin.integer i64;
    old = llvm.load acc_slot : builtin.integer i64;
    sum = llvm.add old, val <{nsw=false,nuw=false}> : builtin.integer i64;
    llvm.store *acc_slot <- sum;
    llvm.br ^hdr()
  ^exit():
    res = llvm.load acc_slot : builtin.integer i64;
    llvm.return res
  }
}
"#;
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
    let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let f = blocks(ctx, mop)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
        .unwrap();
    let mut st = State::default();
    let ptr_ty: TypeHandle = PointerType::get(ctx, 0).into();
    let i64_ty: TypeHandle = IntegerType::get(ctx, 64, Signedness::Signless).into();
    let bs = blocks(ctx, f);
    st.consts
        .insert(ops(ctx, bs[0])[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(0));
    let inl_ops = ops(ctx, bs[2]);
    st.consts
        .insert(inl_ops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
    st.consts
        .insert(inl_ops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(8));
    st.consts
        .insert(inl_ops[2].deref(ctx).get_result(ctx, 0), ConstVal::Bits(24));
    let arr = inl_ops[3].deref(ctx).get_result(ctx, 0);
    let cur_slot = inl_ops[4].deref(ctx).get_result(ctx, 0);
    let acc_slot = inl_ops[5].deref(ctx).get_result(ctx, 0);
    st.allocas.insert(arr, (24, 8));
    st.allocas.insert(cur_slot, (8, 8));
    st.promoted.insert(cur_slot, ptr_ty);
    st.allocas.insert(acc_slot, (8, 8));
    st.promoted.insert(acc_slot, i64_ty);

    let pure = Pure::new();
    let mut images = ImageCache::default();
    let n = pliron_ir_opt::irunroll::run_fn(ctx, &mut st, &pure, &mut images, f);
    assert_eq!(n, 1);
    assert!(!has_loop(ctx, f));

    let dom = pliron_ir_opt::domcheck::Dom::new(ctx, &st, f).expect("dom");
    for b in blocks(ctx, f) {
        let bops = ops(ctx, b);
        for (oi, &op) in bops.iter().enumerate() {
            for v in op.deref(ctx).operands(ctx) {
                if let Some(dop) = v.defining_op()
                    && let Some(db) = dop.deref(ctx).get_parent_block()
                {
                    if db == b {
                        let dpos = bops.iter().position(|&x| x == dop).unwrap();
                        assert!(dpos < oi, "use before def in same block");
                    } else {
                        assert!(dom.dominates(db, b), "op def must dominate use");
                    }
                }
            }
        }
    }
}

/// Regression test (image-webp 0.2.5 `lossy::prediction::predict_4x4`): a
/// counted loop whose body holds a promoted slot (an inlined callee's
/// scalar local) that a cold exit path reads again. Unrolling would carry
/// each copy's slot out to the exit as a block argument, but lowering keeps
/// a promoted alloca as SSA variables with no address to pass: "value used
/// before its definition was lowered ... defined by `llvm.alloca`".
/// `plan_lcssa_repair` refuses such a loop.
#[test]
fn irunroll_keeps_promoted_slots_out_of_exit_block_args() {
    use pliron_llvm::ops::StoreOp;
    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @slice_fail: llvm.func <llvm.void(builtin.integer i64) variadic = false> [];
  llvm.func @f: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {
  ^entry(lim: builtin.integer i64):
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    three = llvm.constant <builtin.integer <3: i64>> : builtin.integer i64;
    i_slot = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *i_slot <- z;
    llvm.br ^hdr()
  ^hdr():
    i = llvm.load i_slot : builtin.integer i64;
    done = llvm.icmp i <EQ> three : builtin.integer i1;
    llvm.cond_br if done ^exit() else ^body()
  ^body():
    s = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *s <- i;
    v = llvm.load s : builtin.integer i64;
    bad = llvm.icmp v <UGT> lim : builtin.integer i1;
    llvm.cond_br if bad ^fail() else ^latch()
  ^latch():
    nx = llvm.add i, one <{nsw=false,nuw=false}> : builtin.integer i64;
    llvm.store *i_slot <- nx;
    llvm.br ^hdr()
  ^fail():
    x = llvm.load s : builtin.integer i64;
    fc = llvm.call @slice_fail (x) : llvm.func <llvm.void(builtin.integer i64) variadic = false>;
    llvm.unreachable
  ^exit():
    llvm.return z
  }
}
"#;
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
    let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let f = blocks(ctx, mop)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .filter(|&o| Operation::is_op::<FuncOp>(o, ctx))
        .last()
        .unwrap();
    let mut st = State::default();
    let i64_ty: TypeHandle = IntegerType::get(ctx, 64, Signedness::Signless).into();
    let bs = blocks(ctx, f);
    let eops = ops(ctx, bs[0]);
    for (k, c) in [(0, 0u128), (1, 1), (2, 3)] {
        st.consts.insert(eops[k].deref(ctx).get_result(ctx, 0), ConstVal::Bits(c));
    }
    let i_slot = eops[3].deref(ctx).get_result(ctx, 0);
    st.allocas.insert(i_slot, (8, 8));
    st.promoted.insert(i_slot, i64_ty);
    let s = ops(ctx, bs[2])[0].deref(ctx).get_result(ctx, 0);
    st.allocas.insert(s, (8, 8));
    st.promoted.insert(s, i64_ty);

    let pure = Pure::new();
    let mut images = ImageCache::default();
    pliron_ir_opt::irunroll::run_fn(ctx, &mut st, &pure, &mut images, f);

    // Every remaining use of a promoted slot is a load's address or a
    // store's address: what lowering's variables can stand for.
    for b in blocks(ctx, f) {
        for op in ops(ctx, b) {
            let is_load = Operation::is_op::<LoadOp>(op, ctx);
            let is_store = Operation::is_op::<StoreOp>(op, ctx);
            for (k, v) in op.deref(ctx).operands(ctx).enumerate() {
                if !st.promoted.contains(v) {
                    continue;
                }
                let ok = (is_load && k == 0) || (is_store && k == 1);
                assert!(ok, "promoted slot used by `{}`", Operation::get_opid(op, ctx));
            }
        }
    }
}

/// Regression test (`syn::buffer::Entry` in `peek_punct` / `peek_keyword`):
/// `discr = select(raw >= 2, zext(raw - 2) + 1, 0)` compared against `4`
/// (`Entry::End`) and switched over `1..=4` folds directly to `raw == 5` and
/// `llvm.switch raw` with cases `2..=5`.
#[test]
fn niche_discr_folds_entry_compare_and_switch() {
    use pliron_llvm::ops::{ICmpOp, SelectOp, SwitchOp};

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @peek_entry: llvm.func <builtin.integer i64(builtin.integer i32) variadic = false> [] {
  ^entry(raw: builtin.integer i32):
    c2 = llvm.constant <builtin.integer <2: i32>> : builtin.integer i32;
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    c99 = llvm.constant <builtin.integer <99: i64>> : builtin.integer i64;
    sub = llvm.sub raw, c2 <{nsw=false,nuw=false}> : builtin.integer i32;
    ext = llvm.zext <nneg=false> sub to builtin.integer i64;
    tag = llvm.add ext, c1 <{nsw=false,nuw=false}> : builtin.integer i64;
    is_niche = llvm.icmp raw <UGE> c2 : builtin.integer i1;
    discr = llvm.select is_niche ? tag : c0 : builtin.integer i64;
    is_end = llvm.icmp discr <EQ> c4 : builtin.integer i1;
    llvm.cond_br if is_end ^ret_end() else ^sw()
  ^ret_end():
    llvm.return c99
  ^sw():
    llvm.switch discr, ^ret_group() [
      { <1: i64>: ^ret_ident() },
      { <2: i64>: ^ret_punct() }
    ]
  ^ret_group():
    llvm.return c0
  ^ret_ident():
    llvm.return c1
  ^ret_punct():
    llvm.return c4
  }
}
"#;
    let build = |ctx: &mut Context| -> (State, Ptr<Operation>) {
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let f = blocks(ctx, mop)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let mut st = State::default();
        let eops = ops(ctx, blocks(ctx, f)[0]);
        st.consts.insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(2));
        st.consts.insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Zero);
        st.consts.insert(eops[2].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
        st.consts.insert(eops[3].deref(ctx).get_result(ctx, 0), ConstVal::Bits(4));
        st.consts.insert(eops[4].deref(ctx).get_result(ctx, 0), ConstVal::Bits(99));
        (st, f)
    };

    // Baseline without `fold_niche_discr`: `clean_fn` keeps `SelectOp` alive.
    {
        let ctx = &mut Context::new();
        let (mut st, f) = build(ctx);
        pliron_ir_opt::cleanup::clean_fn(ctx, &mut st, &Pure::new(), f);
        let selects = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<SelectOp>(o, ctx))
            .count();
        assert_eq!(selects, 1, "SelectOp remains without fold_niche_discr");
    }

    // With `fold_niche_discr` + `clean_fn`: `SelectOp` dies completely, `is_end`
    // becomes `icmp raw == 5`, and `SwitchOp` switches directly on `raw` (cases `2, 3`).
    let ctx = &mut Context::new();
    let (mut st, f) = build(ctx);
    let folds = pliron_ir_opt::instcombine::fold_niche_discr(ctx, &mut st, f);
    assert_eq!(folds, 2, "both icmp and switch on discr must fold");
    pliron_ir_opt::cleanup::clean_fn(ctx, &mut st, &Pure::new(), f);

    let all_ops: Vec<Ptr<Operation>> = blocks(ctx, f)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .collect();
    let selects = all_ops
        .iter()
        .filter(|&&o| Operation::is_op::<SelectOp>(o, ctx))
        .count();
    assert_eq!(selects, 0, "niche SelectOp must be dead and erased");

    let raw = blocks(ctx, f)[0].deref(ctx).get_argument(ctx, 0);
    let icmps: Vec<Ptr<Operation>> = all_ops
        .iter()
        .copied()
        .filter(|&o| Operation::is_op::<ICmpOp>(o, ctx))
        .collect();
    assert_eq!(icmps.len(), 1, "only single raw == 5 icmp remains");
    assert_eq!(icmps[0].deref(ctx).get_operand(ctx, 0), raw);
    assert_eq!(
        st.consts.get(icmps[0].deref(ctx).get_operand(ctx, 1)),
        Some(&ConstVal::Bits(5))
    );

    let sw_op = all_ops
        .into_iter()
        .find(|&o| Operation::is_op::<SwitchOp>(o, ctx))
        .unwrap();
    assert_eq!(sw_op.deref(ctx).get_operand(ctx, 0), raw);
    let sw = Operation::get_op::<SwitchOp>(sw_op, ctx).unwrap();
    let cvals: Vec<u128> = sw.cases(ctx).into_iter().map(|c| c.value.value().to_u128()).collect();
    assert_eq!(cvals, vec![2, 3]);
}

/// Regression test (`PLIRON_PARTINLINE_MULTI`):
/// 1. `drop_glue::<Option<Box<Expr>>>` with `llvm.ptrtoint` pointer-niche
///    check and dead `assume` `icmp` extracts a null-skip guard and propagates
///    bottom-up through wrapper `drop_glue::<LocalInit>`.
/// 2. `drop_glue::<Decor>` with two fields (`*p == -1` and `*(p + 24) == -1`)
///    and `llvm.void` continuation block args extracts a 2-stage conjunctive
///    guard (`if *p == -1 && *(p + 24) == -1 { skip }`).
/// 3. Calls inside doomed `_Unwind_Resume` cleanup blocks are not bloated.
#[test]
fn partinline_multi_extracts_optbox_and_multistage_decor_guards() {
    use pliron_llvm::ops::{CondBrOp, ICmpOp};

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @__rust_dealloc: llvm.func <llvm.void(llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false> [];
  llvm.func @drop_raw_string_inner: llvm.func <llvm.void(llvm.ptr (0)) variadic = false> [];
  llvm.func @_Unwind_Resume: llvm.func <llvm.void(llvm.ptr (0)) variadic = false> [];

  llvm.func @_RINvNtCs1_4core3ptr9drop_glue6OptBoxE: llvm.func <llvm.void(llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c8 = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    cmax = llvm.constant <builtin.integer <9223372036854775807: i64>> : builtin.integer i64;
    rawp = llvm.load p [align : 8] : llvm.ptr (0);
    addr = llvm.ptrtoint rawp to builtin.integer i64;
    dead_assume = llvm.icmp addr <ULE> cmax : builtin.integer i1;
    is_null = llvm.icmp addr <EQ> c0 : builtin.integer i1;
    llvm.cond_br if is_null ^done() else ^non_null()
  ^non_null():
    dc = llvm.call @__rust_dealloc (rawp, c8, c8) : llvm.func <llvm.void(llvm.ptr (0), builtin.integer i64, builtin.integer i64) variadic = false>;
    llvm.br ^done()
  ^done(vdone: llvm.void):
    llvm.return
  };

  llvm.func @_RINvNtCs1_4core3ptr9drop_glue9LocalInitE: llvm.func <llvm.void(llvm.ptr (0)) variadic = false> [] {
  ^entry(vp: llvm.ptr (0)):
    rc = llvm.call @_RINvNtCs1_4core3ptr9drop_glue6OptBoxE (vp) : llvm.func <llvm.void(llvm.ptr (0)) variadic = false>;
    llvm.return
  };

  llvm.func @_RINvNtCs1_4core3ptr9drop_glue5DecorE: llvm.func <llvm.void(llvm.ptr (0)) variadic = false> [] {
  ^entry(dp: llvm.ptr (0)):
    neg1 = llvm.constant <builtin.integer <-1: i64>> : builtin.integer i64;
    c24 = llvm.constant <builtin.integer <24: i64>> : builtin.integer i64;
    t0 = llvm.load dp [align : 8] : builtin.integer i64;
    p_none = llvm.icmp t0 <EQ> neg1 : builtin.integer i1;
    llvm.cond_br if p_none ^after_prefix() else ^drop_prefix()
  ^drop_prefix():
    c_p = llvm.call @drop_raw_string_inner (dp) : llvm.func <llvm.void(llvm.ptr (0)) variadic = false>;
    llvm.br ^after_prefix()
  ^after_prefix(vp0: llvm.void):
    sp = llvm.gep <builtin.integer i8> (dp, c24)[OperandIdx(1)] : llvm.ptr (0);
    t1 = llvm.load sp [align : 8] : builtin.integer i64;
    s_none = llvm.icmp t1 <EQ> neg1 : builtin.integer i1;
    llvm.cond_br if s_none ^ret_blk() else ^drop_suffix()
  ^drop_suffix():
    c_s = llvm.call @drop_raw_string_inner (sp) : llvm.func <llvm.void(llvm.ptr (0)) variadic = false>;
    llvm.br ^ret_blk()
  ^ret_blk(vp1: llvm.void):
    llvm.return
  };

  llvm.func @on_keyval: llvm.func <llvm.void(llvm.ptr (0), llvm.ptr (0), builtin.integer i1) variadic = false> [] {
  ^entry(init_p: llvm.ptr (0), dec_p: llvm.ptr (0), unwind_flag: builtin.integer i1):
    llvm.cond_br if unwind_flag ^cleanup() else ^live()
  ^live():
    c_v = llvm.call @_RINvNtCs1_4core3ptr9drop_glue9LocalInitE (init_p) : llvm.func <llvm.void(llvm.ptr (0)) variadic = false>;
    c_d = llvm.call @_RINvNtCs1_4core3ptr9drop_glue5DecorE (dec_p) : llvm.func <llvm.void(llvm.ptr (0)) variadic = false>;
    llvm.return
  ^cleanup():
    c_u = llvm.call @_RINvNtCs1_4core3ptr9drop_glue5DecorE (dec_p) : llvm.func <llvm.void(llvm.ptr (0)) variadic = false>;
    u_r = llvm.call @_Unwind_Resume (dec_p) : llvm.func <llvm.void(llvm.ptr (0)) variadic = false>;
    llvm.unreachable
  }
}
"#;

    let build = |ctx: &mut Context| -> State {
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = f.get_symbol_name(ctx).to_string();
            let nparams = blocks(ctx, fop)
                .first()
                .map(|b| b.deref(ctx).get_num_arguments())
                .unwrap_or(0);
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: f.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        let ob_eops = ops(ctx, blocks(ctx, st.funcs["_RINvNtCs1_4core3ptr9drop_glue6OptBoxE"].op)[0]);
        st.consts.insert(ob_eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Zero);
        st.consts.insert(ob_eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(8));
        st.consts.insert(
            ob_eops[2].deref(ctx).get_result(ctx, 0),
            ConstVal::Bits(i64::MAX as u128),
        );
        let dec_eops = ops(ctx, blocks(ctx, st.funcs["_RINvNtCs1_4core3ptr9drop_glue5DecorE"].op)[0]);
        st.consts.insert(
            dec_eops[0].deref(ctx).get_result(ctx, 0),
            ConstVal::Bits(u64::MAX as u128),
        );
        st.consts.insert(dec_eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(24));
        st
    };

    // Baseline (`multi = false`): 0 guards extracted or copied.
    {
        let ctx = &mut Context::new();
        let mut st = build(ctx);
        let n = pliron_ir_opt::partinline::run_with_multi(ctx, &mut st, false);
        assert_eq!(n, 0, "legacy single-stage partinline extracts neither OptBox nor Decor");
    }

    // With `multi = true`:
    // - `OptBox` guard copied into `LocalInit` (1 site),
    // - `LocalInit` guard + 2-stage `Decor` guard copied into `on_keyval`'s `^live` block (2 sites),
    // - `^cleanup` (`_Unwind_Resume` doomed block) skipped! Total = 3 sites.
    let ctx = &mut Context::new();
    let mut st = build(ctx);
    let n = pliron_ir_opt::partinline::run_with_multi(ctx, &mut st, true);
    assert_eq!(n, 3, "OptBox->LocalInit plus LocalInit and 2-stage Decor into live caller");

    let caller = st.funcs["on_keyval"].op;
    let dom = pliron_ir_opt::domcheck::Dom::new(ctx, &st, caller).expect("dom");
    for b in blocks(ctx, caller) {
        let bops = ops(ctx, b);
        for (oi, &op) in bops.iter().enumerate() {
            for v in op.deref(ctx).operands(ctx) {
                if let Some(dop) = v.defining_op()
                    && let Some(db) = dop.deref(ctx).get_parent_block()
                {
                    if db == b {
                        let dpos = bops.iter().position(|&x| x == dop).unwrap();
                        assert!(dpos < oi, "use before def in same block");
                    } else {
                        assert!(dom.dominates(db, b), "op def must dominate use");
                    }
                }
            }
        }
    }

    let caller_ops: Vec<Ptr<Operation>> = blocks(ctx, caller)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .collect();
    let cbrs = caller_ops
        .iter()
        .filter(|&&o| Operation::is_op::<CondBrOp>(o, ctx))
        .count();
    assert_eq!(cbrs, 4, "1 entry + 1 LocalInit guard + 2 Decor stage cond_brs");
    let icmps = caller_ops
        .iter()
        .filter(|&&o| Operation::is_op::<ICmpOp>(o, ctx))
        .count();
    assert_eq!(icmps, 3, "dead assume icmp sliced out; only 3 guard icmps cloned");
}

/// Regression test (`t = move s; StorageDead(s); use(t)` under `PLIRON_SRCFWD_ALLOCA=1`):
/// - `ls = llvm.lifetime.start(16, s)` sits immediately after `s = llvm.alloca` (`a_op.get_next(ctx)`!)
/// - `memcpy(t, s + 8, 8)` moves the upper 8B field (`roff = 8 > 0`, exercising `ptr_plus` after erase!)
/// - `le_s = llvm.lifetime.end(16, s)` ends `s`'s MIR scope *before* `r = llvm.load t` runs!
/// Forwarding `t` onto `s + 8` MUST erase `s`'s stale `lifetime.start`/`lifetime.end` markers so
/// neither `slotmerge` nor `ltundef` treats `s` as dead before the rebased `load(s + 8)`, and
/// `ptr_plus` must not anchor on the erased `ls` op.
#[test]
fn srcfwd_alloca_erases_source_lifetime_end_before_rebased_read() {
    use pliron_llvm::ops::CallIntrinsicOp;

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @move_chain: llvm.func <builtin.integer i64() variadic = false> [] {
  ^entry():
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    val = llvm.constant <builtin.integer <42: i64>> : builtin.integer i64;
    t = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
    s = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    ls = llvm.call_intrinsic @"llvm.lifetime.start" (sixteen, s) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    s_hi = llvm.gep <builtin.integer i8> (s, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *s_hi <- val;
    lt = llvm.call_intrinsic @"llvm.lifetime.start" (eight, t) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    mc = llvm.call_intrinsic @"llvm.memcpy" (t, s_hi, eight) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
    le_s = llvm.call_intrinsic @"llvm.lifetime.end" (sixteen, s) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    r = llvm.load t : builtin.integer i64;
    le_t = llvm.call_intrinsic @"llvm.lifetime.end" (eight, t) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    llvm.return r
  }
}
"#;

    let build = |ctx: &mut Context| {
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        let f = blocks(ctx, mop)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let func = Operation::get_op::<FuncOp>(f, ctx).unwrap();
        st.funcs.insert(
            "move_chain".to_string(),
            FuncInfo {
                op: f,
                ty: func.get_type(ctx).into(),
                linkage: Linkage::Local,
                exts: Exts::default(),
                no_inline: false,
                always_inline: false,
                inline_hint: false,
                cold: false,
                nounwind: true,
                odr: false,
                sret_ty: None,
                frozen: Vec::new(),
                noalias: Vec::new(),
                nonnull: Vec::new(),
                ret_nonnull: 0,
                nparams: 0,
                tail_cc: false,
                target_features: 0,
            },
        );
        let eops = ops(ctx, blocks(ctx, f)[0]);
        st.consts
            .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(8));
        st.consts
            .insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(16));
        st.consts
            .insert(eops[2].deref(ctx).get_result(ctx, 0), ConstVal::Bits(42));
        let t_val = eops[3].deref(ctx).get_result(ctx, 0);
        let s_val = eops[4].deref(ctx).get_result(ctx, 0);
        st.allocas.insert(t_val, (8, 8));
        st.allocas.insert(s_val, (16, 8));
        st.intrinsics
            .insert(eops[5], "llvm.lifetime.start".to_string());
        st.intrinsics
            .insert(eops[8], "llvm.lifetime.start".to_string());
        st.intrinsics.insert(eops[9], "llvm.memcpy".to_string());
        st.intrinsics
            .insert(eops[10], "llvm.lifetime.end".to_string());
        st.intrinsics
            .insert(eops[12], "llvm.lifetime.end".to_string());
        (st, f)
    };

    // Baseline (`alloca = false`): `t`, `s`, and `memcpy` all remain untouched.
    {
        let ctx = &mut Context::new();
        let (mut st, f) = build(ctx);
        pliron_ir_opt::memcpyopt::with_srcfwd_opts_for_test(false, false, false, false, false, || {
            pliron_ir_opt::memcpyopt::run_srcfwd(ctx, &mut st);
        });
        let n_allocas = ops(ctx, blocks(ctx, f)[0])
            .into_iter()
            .filter(|&o| Operation::is_op::<AllocaOp>(o, ctx))
            .count();
        assert_eq!(n_allocas, 2, "without PLIRON_SRCFWD_ALLOCA, temp t remains");
    }

    // With `PLIRON_SRCFWD_ALLOCA=1`: `t` and `memcpy` are eliminated AND `s`'s stale
    // `lifetime.start`/`lifetime.end` markers are erased cleanly before `ptr_plus(s, 8)`.
    {
        let ctx = &mut Context::new();
        let (mut st, f) = build(ctx);
        pliron_ir_opt::memcpyopt::with_srcfwd_opts_for_test(true, false, false, false, false, || {
            pliron_ir_opt::memcpyopt::run_srcfwd(ctx, &mut st);
        });
        let rem_ops = ops(ctx, blocks(ctx, f)[0]);
        let n_allocas = rem_ops
            .iter()
            .filter(|&&o| Operation::is_op::<AllocaOp>(o, ctx))
            .count();
        assert_eq!(n_allocas, 1, "temp t must be eliminated");
        let n_intrs = rem_ops
            .iter()
            .filter(|&&o| Operation::is_op::<CallIntrinsicOp>(o, ctx))
            .count();
        assert_eq!(
            n_intrs, 0,
            "memcpy AND stale source lifetime.start/end markers must all be erased"
        );
        let dom = pliron_ir_opt::domcheck::Dom::new(ctx, &st, f).expect("dom");
        assert!(dom.contains(blocks(ctx, f)[0]));
    }

    // Conversely, when `le_s` sits *after* `r = llvm.load t` (`lifetime(t) ⊆ lifetime(s)`),
    // `s`'s `ls` and `le_s` markers remain exact and MUST be preserved for `ltundef`/`slotmerge`.
    let enclosing_src = src.replace(
        "    le_s = llvm.call_intrinsic @\"llvm.lifetime.end\" (sixteen, s) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;\n    r = llvm.load t : builtin.integer i64;",
        "    r = llvm.load t : builtin.integer i64;\n    le_s = llvm.call_intrinsic @\"llvm.lifetime.end\" (sixteen, s) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;",
    );
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &enclosing_src).expect("parse");
    let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let mut st = State::default();
    let f = blocks(ctx, mop)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
        .unwrap();
    let func = Operation::get_op::<FuncOp>(f, ctx).unwrap();
    st.funcs.insert(
        "move_chain".to_string(),
        FuncInfo {
            op: f,
            ty: func.get_type(ctx).into(),
            linkage: Linkage::Local,
            exts: Exts::default(),
            no_inline: false,
            always_inline: false,
            inline_hint: false,
            cold: false,
            nounwind: true,
            odr: false,
            sret_ty: None,
            frozen: Vec::new(),
            noalias: Vec::new(),
            nonnull: Vec::new(),
            ret_nonnull: 0,
            nparams: 0,
            tail_cc: false,
            target_features: 0,
        },
    );
    let eops = ops(ctx, blocks(ctx, f)[0]);
    st.consts
        .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(8));
    st.consts
        .insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(16));
    st.consts
        .insert(eops[2].deref(ctx).get_result(ctx, 0), ConstVal::Bits(42));
    st.allocas
        .insert(eops[3].deref(ctx).get_result(ctx, 0), (8, 8));
    st.allocas
        .insert(eops[4].deref(ctx).get_result(ctx, 0), (16, 8));
    st.intrinsics
        .insert(eops[5], "llvm.lifetime.start".to_string());
    st.intrinsics
        .insert(eops[8], "llvm.lifetime.start".to_string());
    st.intrinsics.insert(eops[9], "llvm.memcpy".to_string());
    st.intrinsics
        .insert(eops[11], "llvm.lifetime.end".to_string());
    st.intrinsics
        .insert(eops[12], "llvm.lifetime.end".to_string());
    pliron_ir_opt::memcpyopt::with_srcfwd_opts_for_test(true, false, false, false, false, || {
        pliron_ir_opt::memcpyopt::run_srcfwd(ctx, &mut st);
    });
    let rem_ops = ops(ctx, blocks(ctx, f)[0]);
    let n_intrs = rem_ops
        .iter()
        .filter(|&&o| Operation::is_op::<CallIntrinsicOp>(o, ctx))
        .count();
    assert_eq!(
        n_intrs, 2,
        "enclosing source lifetime.start and lifetime.end markers must be preserved"
    );
}

/// Regression test (`PLIRON_SRCFWD_CALLARG=1`):
/// `memcpy(t, s, 16); call @fmt_val(t, out)` where arg 0 of `@fmt_val` is `nocap + readonly`
/// (`arg_extent = [(16, 8), (8, 8)]`) forwards `t` directly to `s` when `s` is 8-byte aligned,
/// refuses without `PLIRON_SRCFWD_CALLARG`, and refuses when `s` is under-aligned (`align = 4`)
/// or when arg 0 is neither `readonly` nor `writefx`-clean.
#[test]
fn srcfwd_callarg_forwards_readonly_nocap_temp_copy_and_rejects_unaligned_or_mutating() {
    use pliron_ir_opt::state::CallInfo;
    use pliron_llvm::ops::CallIntrinsicOp;

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @fmt_val: llvm.func <llvm.void(llvm.ptr (0), llvm.ptr (0)) variadic = false> [];
  llvm.func @caller: llvm.func <llvm.void(llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(out: llvm.ptr (0), x: builtin.integer i64):
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    s = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    t = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    llvm.store *s <- x;
    mc = llvm.call_intrinsic @"llvm.memcpy" (t, s, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
    c = llvm.call @fmt_val (t, out) : llvm.func <llvm.void(llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    llvm.return
  }
}
"#;

    let run_case = |callarg: bool, s_align: u64, arg0_ro: bool| -> (usize, usize) {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        let mut fmt_ty = None;
        let mut caller_op = None;
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            if sym == "fmt_val" {
                fmt_ty = Some(func.get_type(ctx).into());
            } else if sym == "caller" {
                caller_op = Some(fop);
            }
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 2,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        let f = caller_op.unwrap();
        let eops = ops(ctx, blocks(ctx, f)[0]);
        st.consts
            .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(16));
        let s_val = eops[1].deref(ctx).get_result(ctx, 0);
        let t_val = eops[2].deref(ctx).get_result(ctx, 0);
        st.allocas.insert(s_val, (16, s_align));
        st.allocas.insert(t_val, (16, 8));
        st.intrinsics.insert(eops[4], "llvm.memcpy".to_string());
        st.calls.insert(
            eops[5],
            CallInfo {
                fn_ty: fmt_ty.unwrap(),
                exts: Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: Some(Box::new([true, false])),
                sret_nocap: false,
                arg_extent: Some(Box::new([(16, 8), (8, 8)])),
                arg_noalias: Some(Box::new([true, true])),
                arg_byval_ro: Some(Box::new([false, false])),
                arg_ro: Some(Box::new([arg0_ro, false])),
                bb: false,
                callee: Some("fmt_val".to_string()),
                noret: false,
            },
        );

        pliron_ir_opt::memcpyopt::with_srcfwd_opts_for_test(
            true,
            false,
            false,
            false,
            callarg,
            || {
                pliron_ir_opt::memcpyopt::run_srcfwd(ctx, &mut st);
            },
        );

        let rem = ops(ctx, blocks(ctx, f)[0]);
        let allocas = rem
            .iter()
            .filter(|&&o| Operation::is_op::<AllocaOp>(o, ctx))
            .count();
        let memcpys = rem
            .iter()
            .filter(|&&o| Operation::is_op::<CallIntrinsicOp>(o, ctx))
            .count();
        (allocas, memcpys)
    };

    assert_eq!(
        run_case(false, 8, true),
        (2, 1),
        "without PLIRON_SRCFWD_CALLARG, call arg blocks srcfwd"
    );
    assert_eq!(
        run_case(true, 4, true),
        (2, 1),
        "under-aligned source alloca (align 4 < req 8) must be rejected"
    );
    assert_eq!(
        run_case(true, 8, false),
        (2, 1),
        "non-readonly call arg must be rejected"
    );
    assert_eq!(
        run_case(true, 8, true),
        (1, 0),
        "with PLIRON_SRCFWD_CALLARG=1, aligned readonly nocap call arg forwards to s and kills memcpy"
    );
}

/// Regression test (`sha2::sha256::soft::compress` 16-byte `[u32; 4]` move handoff):
/// when a non-escaped same-size `+0` alloca `s` moves into `t` inside one basic block
/// (`ls(16, s) .. store(s) .. lt(16, t) .. memcpy(t, s, 16) .. le_s(16, s) .. load(t) .. le_t(16, t)`),
/// `srcfwd` splices the lifetime window to `[ls(16, s) .. le_t(16, s)]` (2 markers on `s`)
/// rather than dropping `s`'s markers and letting promoted loop variables carry across backedges.
#[test]
fn srcfwd_alloca_splices_same_size_single_block_lifetime_window() {
    use pliron_llvm::ops::CallIntrinsicOp;

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @sha_round_handoff: llvm.func <builtin.integer i64() variadic = false> [] {
  ^entry():
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    val = llvm.constant <builtin.integer <99: i64>> : builtin.integer i64;
    t = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    s = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    ls = llvm.call_intrinsic @"llvm.lifetime.start" (sixteen, s) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    llvm.store *s <- val;
    lt = llvm.call_intrinsic @"llvm.lifetime.start" (sixteen, t) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    mc = llvm.call_intrinsic @"llvm.memcpy" (t, s, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
    le_s = llvm.call_intrinsic @"llvm.lifetime.end" (sixteen, s) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    r = llvm.load t : builtin.integer i64;
    le_t = llvm.call_intrinsic @"llvm.lifetime.end" (sixteen, t) : llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>;
    llvm.return r
  }
}
"#;

    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
    let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let mut st = State::default();
    let f = blocks(ctx, mop)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
        .unwrap();
    let func = Operation::get_op::<FuncOp>(f, ctx).unwrap();
    st.funcs.insert(
        "sha_round_handoff".to_string(),
        FuncInfo {
            op: f,
            ty: func.get_type(ctx).into(),
            linkage: Linkage::Local,
            exts: Exts::default(),
            no_inline: false,
            always_inline: false,
            inline_hint: false,
            cold: false,
            nounwind: true,
            odr: false,
            sret_ty: None,
            frozen: Vec::new(),
            noalias: Vec::new(),
            nonnull: Vec::new(),
            ret_nonnull: 0,
            nparams: 0,
            tail_cc: false,
            target_features: 0,
        },
    );
    let eops = ops(ctx, blocks(ctx, f)[0]);
    st.consts
        .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(16));
    st.consts
        .insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(99));
    let t_val = eops[2].deref(ctx).get_result(ctx, 0);
    let s_val = eops[3].deref(ctx).get_result(ctx, 0);
    st.allocas.insert(t_val, (16, 16));
    st.allocas.insert(s_val, (16, 16));
    st.intrinsics
        .insert(eops[4], "llvm.lifetime.start".to_string());
    st.intrinsics
        .insert(eops[6], "llvm.lifetime.start".to_string());
    st.intrinsics.insert(eops[7], "llvm.memcpy".to_string());
    st.intrinsics
        .insert(eops[8], "llvm.lifetime.end".to_string());
    st.intrinsics
        .insert(eops[10], "llvm.lifetime.end".to_string());

    pliron_ir_opt::memcpyopt::with_srcfwd_opts_for_test(true, false, false, false, false, || {
        pliron_ir_opt::memcpyopt::run_srcfwd(ctx, &mut st);
    });

    let rem = ops(ctx, blocks(ctx, f)[0]);
    let allocas: Vec<_> = rem
        .iter()
        .copied()
        .filter(|&o| Operation::is_op::<AllocaOp>(o, ctx))
        .collect();
    assert_eq!(allocas.len(), 1, "temp t eliminated, only s remains");
    let intrs: Vec<_> = rem
        .iter()
        .copied()
        .filter(|&o| Operation::is_op::<CallIntrinsicOp>(o, ctx))
        .collect();
    assert_eq!(
        intrs.len(),
        2,
        "spliced window must keep exactly 2 lifetime markers [lifetime.start(s) .. lifetime.end(s)]"
    );
    assert_eq!(
        st.intrinsics.get(intrs[0]).map(|s| s.as_str()),
        Some("llvm.lifetime.start")
    );
    assert_eq!(
        st.intrinsics.get(intrs[1]).map(|s| s.as_str()),
        Some("llvm.lifetime.end")
    );
    assert_eq!(intrs[0].deref(ctx).get_operand(ctx, 1), s_val);
    assert_eq!(
        intrs[1].deref(ctx).get_operand(ctx, 1),
        s_val,
        "le_t must be rebased onto s"
    );
}

/// Regression test (`winnow::token::take_till1` in `take_while::{closure#0}` / `TryMap::parse_next`):
/// a zero-warm-call leaf (`ci.nwarm == 0`) with >320 raw scaffolding ops (`ConstantOp` / `BrOp` /
/// `AllocaOp`) whose specialized cost is tiny inlines into a small non-loop wrapper (`size <= 600`)
/// under `PLIRON_INLINE_SPECLEAF=1`, while staying out-of-line without `PLIRON_INLINE_SPECLEAF`,
/// at in-loop call sites (`PikeVM::search_imp`), or when carrying warm calls (`ci.nwarm > 0`).
#[test]
fn inline_specleaf_inlines_scaffolding_heavy_leaf_into_small_wrapper_only() {
    use pliron_ir_opt::inline::{Mode, run, with_lean_for_test, with_specleaf_for_test};
    use pliron_ir_opt::state::CallInfo;

    let mut body = String::new();
    for k in 0..1000 {
        body.push_str(&format!(
            "    c{k} = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;\n"
        ));
    }
    let build_src = |warm_helper: bool| {
        let warm_call = if warm_helper {
            "    w = llvm.call @ext_warm (x) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;\n"
        } else {
            ""
        };
        format!(
            r#"
builtin.module @m {{
^block_0_0():
  llvm.func @ext_warm: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [];
  llvm.func @leaf_scan: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
{body}{warm_call}    res = llvm.add x, c0 <{{nsw=false,nuw=false}}> : builtin.integer i64;
    llvm.return res
  }};
  llvm.func @small_wrapper: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(a: builtin.integer i64):
    r = llvm.call @leaf_scan (a) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.return r
  }};
  llvm.func @loop_caller: llvm.func <builtin.integer i64(builtin.integer i64, builtin.integer i1) variadic = false> [] {{
  ^entry(a: builtin.integer i64, cond: builtin.integer i1):
    llvm.br ^hdr()
  ^hdr():
    r = llvm.call @leaf_scan (a) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.cond_br if cond ^hdr() else ^exit()
  ^exit():
    llvm.return r
  }}
}}
"#
        )
    };

    let run_case = |specleaf: bool, warm_helper: bool| -> (usize, usize) {
        let ctx = &mut Context::new();
        let ir = build_src(warm_helper);
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym.clone(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Export,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: if sym == "loop_caller" { 2 } else { 1 },
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        // Populate `st.consts` and `st.calls` for all `ConstantOp`s and `CallOp`s.
        for fop in st.funcs.values().map(|fi| fi.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fop) {
                for op in ops(ctx, b) {
                    if op.deref(ctx).get_num_results() == 1
                        && Operation::get_opid(op, ctx).to_string() == "llvm.constant"
                    {
                        st.consts
                            .insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
                    }
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        let fn_ty = st.funcs[&callee_sym].ty;
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty,
                                exts: Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee_sym),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }

        let mut adj = None;
        with_specleaf_for_test(specleaf, || {
            pliron_ir_opt::inline::with_twopass_for_test(0, || {
                run(
                    ctx,
                    &mut st,
                    Mode {
                        small: false,
                        small_limit: 50,
                        hot: 1,
                    },
                    None,
                    false,
                    None,
                    &mut adj,
                );
            });
        });

        let count_calls = |sym: &str| -> usize {
            blocks(ctx, st.funcs[sym].op)
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .filter(|&o| Operation::is_op::<CallOp>(o, ctx))
                .count()
        };
        (count_calls("small_wrapper"), count_calls("loop_caller"))
    };

    // `PLIRON_INLINE_LEAN` pinned off: its default depends on the host
    // (`PLIRON_INLINE_LEAN_X64`), and it takes this leaf by itself (below).
    assert_eq!(
        with_lean_for_test(0, || run_case(false, false)),
        (1, 1),
        "without PLIRON_INLINE_SPECLEAF, 362-op raw leaf stays out-of-line (t=320)"
    );
    assert_eq!(
        with_lean_for_test(0, || run_case(true, true)),
        (1, 1),
        "callee with a warm call (ci.nwarm > 0) must NOT get the specleaf waiver"
    );
    assert_eq!(
        with_lean_for_test(0, || run_case(true, false)),
        (0, 1),
        "PLIRON_INLINE_SPECLEAF=1 inlines 0-warm-call leaf into small_wrapper while leaving loop_caller untouched"
    );
    // The same leaf is a lean wrapper: scaffolding that folds away, no call.
    assert_eq!(
        with_lean_for_test(20, || run_case(false, false)),
        (0, 0),
        "PLIRON_INLINE_LEAN=20 takes the scaffolding-only leaf at both sites without PLIRON_INLINE_SPECLEAF"
    );
}

/// Regression test (`PLIRON_SRCFWD_PHITOUCH`):
/// when source alloca `s` flows through a branch block parameter (`^join(p)`)
/// into a `nocapture` read-only call (`@inspect_ro`) before an unrelated
/// nonlocal-writing call (`@touch_heap`), `src_touches` without `phitouch`
/// treats the branch operand as an address escape (`captured = true`) and
/// blocks `srcfwd` on `t = memcpy(s)`. With `PLIRON_SRCFWD_PHITOUCH=1`,
/// `src_touches` follows `succ_param`, proves `s` never escaped, and forwards
/// `@fmt_ro(t)` directly to `s`.
#[test]
fn srcfwd_phitouch_follows_block_param_without_false_capture() {
    use pliron_ir_opt::state::CallInfo;
    use pliron_llvm::ops::CallIntrinsicOp;

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @inspect_ro: llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false> [];
  llvm.func @touch_heap: llvm.func <builtin.integer i64() variadic = false> [];
  llvm.func @fmt_ro: llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false> [];
  llvm.func @caller: llvm.func <builtin.integer i64(builtin.integer i1, builtin.integer i64) variadic = false> [] {
  ^entry(flag: builtin.integer i1, x: builtin.integer i64):
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    s = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    other = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    t = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    llvm.store *s <- x;
    llvm.store *other <- x;
    mc = llvm.call_intrinsic @"llvm.memcpy" (t, s, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
    llvm.cond_br if flag ^left() else ^right()
  ^left():
    llvm.br ^join(s)
  ^right():
    llvm.br ^join(other)
  ^join(p: llvm.ptr (0)):
    v0 = llvm.call @inspect_ro (p) : llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false>;
    v1 = llvm.call @touch_heap () : llvm.func <builtin.integer i64() variadic = false>;
    v2 = llvm.call @fmt_ro (t) : llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false>;
    llvm.return v2
  }
}
"#;

    let run_case = |phitouch: bool| -> (usize, usize) {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        let mut caller_op = None;
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            if sym == "caller" {
                caller_op = Some(fop);
            }
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 2,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        let f = caller_op.unwrap();
        let bbs = blocks(ctx, f);
        let eops = ops(ctx, bbs[0]);
        st.consts
            .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(16));
        st.allocas
            .insert(eops[1].deref(ctx).get_result(ctx, 0), (16, 8));
        st.allocas
            .insert(eops[2].deref(ctx).get_result(ctx, 0), (16, 8));
        st.allocas
            .insert(eops[3].deref(ctx).get_result(ctx, 0), (16, 8));
        st.intrinsics.insert(eops[6], "llvm.memcpy".to_string());

        let jops = ops(ctx, bbs[3]);
        st.calls.insert(
            jops[0],
            CallInfo {
                fn_ty: st.funcs["inspect_ro"].ty,
                exts: Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: Some(Box::new([true])),
                sret_nocap: false,
                arg_extent: Some(Box::new([(16, 8)])),
                arg_noalias: Some(Box::new([true])),
                arg_byval_ro: Some(Box::new([false])),
                arg_ro: Some(Box::new([true])),
                bb: false,
                callee: Some("inspect_ro".to_string()),
                noret: false,
            },
        );
        st.calls.insert(
            jops[1],
            CallInfo {
                fn_ty: st.funcs["touch_heap"].ty,
                exts: Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: None,
                sret_nocap: false,
                arg_extent: None,
                arg_noalias: None,
                arg_byval_ro: None,
                arg_ro: None,
                bb: false,
                callee: Some("touch_heap".to_string()),
                noret: false,
            },
        );
        st.calls.insert(
            jops[2],
            CallInfo {
                fn_ty: st.funcs["fmt_ro"].ty,
                exts: Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: Some(Box::new([true])),
                sret_nocap: false,
                arg_extent: Some(Box::new([(16, 8)])),
                arg_noalias: Some(Box::new([true])),
                arg_byval_ro: Some(Box::new([false])),
                arg_ro: Some(Box::new([true])),
                bb: false,
                callee: Some("fmt_ro".to_string()),
                noret: false,
            },
        );

        pliron_ir_opt::memcpyopt::with_srcfwd_opts_for_test(
            true,
            false,
            true,
            false,
            true,
            || {
                pliron_ir_opt::memcpyopt::with_srcfwd_phi_for_test(false, phitouch, || {
                    pliron_ir_opt::memcpyopt::run_srcfwd(ctx, &mut st);
                });
            },
        );

        let rem = ops(ctx, blocks(ctx, f)[0]);
        let allocas = rem
            .iter()
            .filter(|&&o| Operation::is_op::<AllocaOp>(o, ctx))
            .count();
        let memcpys = rem
            .iter()
            .filter(|&&o| Operation::is_op::<CallIntrinsicOp>(o, ctx))
            .count();
        (allocas, memcpys)
    };

    assert_eq!(
        run_case(false),
        (3, 1),
        "without PLIRON_SRCFWD_PHITOUCH, branch operand marks s captured and blocks srcfwd"
    );
    assert_eq!(
        run_case(true),
        (2, 0),
        "with PLIRON_SRCFWD_PHITOUCH=1, succ_param walk proves s uncaptured and kills memcpy"
    );
}

/// Soundness regression test (`PLIRON_SRCFWD_BPSRC` capture propagation):
/// when block parameter `sv` merges `(a1, a2)` into `memcpy(t, sv, 16)` and
/// `a1` was passed to a capturing call (`@stash_ptr`, NOT `nocapture`) before
/// the branch, a subsequent `@mutate_stashed()` call between `memcpy(t, sv, 16)`
/// and `load(t)` can mutate `a1` through the stashed pointer, so `srcfwd` MUST
/// refuse to forward `t` onto `sv`. When `@stash_ptr` is `nocapture`, forwarding
/// succeeds and eliminates `t` + `memcpy`.
#[test]
fn srcfwd_bpsrc_rejects_captured_edge_alloca_with_nonlocal_write() {
    use pliron_ir_opt::state::CallInfo;
    use pliron_llvm::ops::CallIntrinsicOp;

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @stash_ptr: llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false> [];
  llvm.func @mutate_stashed: llvm.func <builtin.integer i64() variadic = false> [];
  llvm.func @caller: llvm.func <builtin.integer i64(builtin.integer i1, builtin.integer i64) variadic = false> [] {
  ^entry(flag: builtin.integer i1, x: builtin.integer i64):
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    a1 = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    a2 = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    t = llvm.alloca [builtin.integer i8 x sixteen] : llvm.ptr (0);
    llvm.store *a1 <- x;
    llvm.store *a2 <- x;
    s0 = llvm.call @stash_ptr (a1) : llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false>;
    llvm.cond_br if flag ^left() else ^right()
  ^left():
    llvm.br ^join(a1)
  ^right():
    llvm.br ^join(a2)
  ^join(sv: llvm.ptr (0)):
    mc = llvm.call_intrinsic @"llvm.memcpy" (t, sv, sixteen) : llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
    m0 = llvm.call @mutate_stashed () : llvm.func <builtin.integer i64() variadic = false>;
    r = llvm.load t : builtin.integer i64;
    llvm.return r
  }
}
"#;

    let run_case = |stash_nocap: bool| -> (usize, usize) {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        let mut caller_op = None;
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            if sym == "caller" {
                caller_op = Some(fop);
            }
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 2,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        let f = caller_op.unwrap();
        let bbs = blocks(ctx, f);
        let eops = ops(ctx, bbs[0]);
        st.consts
            .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(16));
        st.allocas
            .insert(eops[1].deref(ctx).get_result(ctx, 0), (16, 8));
        st.allocas
            .insert(eops[2].deref(ctx).get_result(ctx, 0), (16, 8));
        st.allocas
            .insert(eops[3].deref(ctx).get_result(ctx, 0), (16, 8));
        st.calls.insert(
            eops[6],
            CallInfo {
                fn_ty: st.funcs["stash_ptr"].ty,
                exts: Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: Some(Box::new([stash_nocap])),
                sret_nocap: false,
                arg_extent: Some(Box::new([(16, 8)])),
                arg_noalias: Some(Box::new([true])),
                arg_byval_ro: Some(Box::new([false])),
                arg_ro: Some(Box::new([true])),
                bb: false,
                callee: Some("stash_ptr".to_string()),
                noret: false,
            },
        );
        let jops = ops(ctx, bbs[3]);
        st.intrinsics.insert(jops[0], "llvm.memcpy".to_string());
        st.calls.insert(
            jops[1],
            CallInfo {
                fn_ty: st.funcs["mutate_stashed"].ty,
                exts: Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: None,
                sret_nocap: false,
                arg_extent: None,
                arg_noalias: None,
                arg_byval_ro: None,
                arg_ro: None,
                bb: false,
                callee: Some("mutate_stashed".to_string()),
                noret: false,
            },
        );

        pliron_ir_opt::memcpyopt::with_srcfwd_opts_for_test(
            true,
            false,
            false,
            false,
            false,
            || {
                pliron_ir_opt::memcpyopt::with_srcfwd_phi_for_test(true, true, || {
                    pliron_ir_opt::memcpyopt::run_srcfwd(ctx, &mut st);
                });
            },
        );

        let allocas = ops(ctx, blocks(ctx, f)[0])
            .iter()
            .filter(|&&o| Operation::is_op::<AllocaOp>(o, ctx))
            .count();
        let memcpys = ops(ctx, blocks(ctx, f)[3])
            .iter()
            .filter(|&&o| Operation::is_op::<CallIntrinsicOp>(o, ctx))
            .count();
        (allocas, memcpys)
    };

    assert_eq!(
        run_case(false),
        (3, 1),
        "capturing call on edge alloca a1 must set captured=true and block BParam srcfwd across nonlocal write"
    );
    assert_eq!(
        run_case(true),
        (2, 0),
        "nocapture call on edge alloca a1 keeps BParam uncaptured and allows srcfwd"
    );
}

/// Regression test (`PLIRON_SROA_POSTSIMP` + `PLIRON_FOLD_PTRINT`):
/// after SROA promotes `Arguments::from_str("[")` (`inttoptr((1 << 1) | 1)` ->
/// `ptrtoint` -> `& 1 == 1`) and an `rt::Argument` array (`align = 8`,
/// `ptrtoint(rt) & 1 == 1`), `post_simplify_fn` folds both `CondBrOp`s to
/// unconditional `BrOp`s and erases the dead `core::fmt::write` slow-path block
/// plus the dead static-string arm, and folds `inttoptr(8) != null` (`NonNull::dangling()`).
#[test]
fn sroa_postsimp_folds_ptrint_tag_and_aligned_alloca_lowbit_branches() {
    use pliron_ir_opt::cleanup::with_fold_ptrint_for_test;
    use pliron_ir_opt::domcheck::Dom;
    use pliron_ir_opt::sroa::post_simplify_fn;
    use pliron_ir_opt::state::CallInfo;
    use pliron_llvm::ops::CondBrOp;

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @slow_fmt_write: llvm.func <builtin.integer i64() variadic = false> [];
  llvm.func @fast_write_str: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [];
  llvm.func @doc_fmt: llvm.func <builtin.integer i64() variadic = false> [] {
  ^entry():
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    nullp = llvm.constant <builtin.integer <0: i64>> : llvm.ptr (0);
    rt = llvm.alloca [builtin.integer i8 x eight] : llvm.ptr (0);
    sh = llvm.shl one, one <{nsw=false,nuw=false}> : builtin.integer i64;
    tagged = llvm.or sh, one : builtin.integer i64;
    aptr = llvm.inttoptr tagged to llvm.ptr (0);
    aint = llvm.ptrtoint aptr to builtin.integer i64;
    alow = llvm.and aint, one : builtin.integer i64;
    is_static = llvm.icmp alow <EQ> one : builtin.integer i1;
    llvm.cond_br if is_static ^fast() else ^slow()
  ^fast():
    alen = llvm.lshr aint, one : builtin.integer i64;
    r0 = llvm.call @fast_write_str (alen) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.br ^next(r0)
  ^slow():
    r1 = llvm.call @slow_fmt_write () : llvm.func <builtin.integer i64() variadic = false>;
    llvm.br ^next(r1)
  ^next(acc: builtin.integer i64):
    rt_int = llvm.ptrtoint rt to builtin.integer i64;
    rt_low = llvm.and rt_int, one : builtin.integer i64;
    rt_odd = llvm.icmp rt_low <EQ> one : builtin.integer i1;
    llvm.cond_br if rt_odd ^dead_static() else ^real_args()
  ^dead_static():
    r2 = llvm.call @slow_fmt_write () : llvm.func <builtin.integer i64() variadic = false>;
    llvm.return r2
  ^real_args():
    dang = llvm.inttoptr eight to llvm.ptr (0);
    nn = llvm.icmp dang <NE> nullp : builtin.integer i1;
    nnz = llvm.zext <nneg=false> nn to builtin.integer i64;
    out = llvm.add acc, nnz <{nsw=false,nuw=false}> : builtin.integer i64;
    llvm.return out
  }
}
"#;

    let run_case = |ptrint: bool| -> (usize, usize) {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        let mut doc_op = None;
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            if sym == "doc_fmt" {
                doc_op = Some(fop);
            }
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 0,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        let f = doc_op.unwrap();
        let bbs = blocks(ctx, f);
        let eops = ops(ctx, bbs[0]);
        st.consts
            .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
        st.consts
            .insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(8));
        st.consts
            .insert(eops[2].deref(ctx).get_result(ctx, 0), ConstVal::Zero);
        st.allocas
            .insert(eops[3].deref(ctx).get_result(ctx, 0), (8, 8));
        for b in &bbs {
            for op in ops(ctx, *b) {
                if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                    && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                {
                    let callee = AsRef::<str>::as_ref(id.as_ref()).to_string();
                    st.calls.insert(
                        op,
                        CallInfo {
                            fn_ty: st.funcs[&callee].ty,
                            exts: Exts::default(),
                            foreign: false,
                            cc: None,
                            tail: false,
                            nocap: None,
                            sret_nocap: false,
                            arg_extent: None,
                            arg_noalias: None,
                            arg_byval_ro: None,
                            arg_ro: None,
                            bb: false,
                            callee: Some(callee),
                            noret: false,
                        },
                    );
                }
            }
        }

        with_fold_ptrint_for_test(ptrint, || {
            post_simplify_fn(ctx, &mut st, f);
        });
        assert!(Dom::new(ctx, &st, f).is_some(), "SSA dominance must hold");

        let all_ops: Vec<Ptr<Operation>> =
            blocks(ctx, f).into_iter().flat_map(|b| ops(ctx, b)).collect();
        let cond_brs = all_ops
            .iter()
            .filter(|&&o| Operation::is_op::<CondBrOp>(o, ctx))
            .count();
        let slow_calls = all_ops
            .iter()
            .filter(|&&o| {
                st.calls
                    .get(o)
                    .and_then(|c| c.callee.as_deref())
                    == Some("slow_fmt_write")
            })
            .count();
        (cond_brs, slow_calls)
    };

    assert_eq!(
        run_case(false),
        (2, 2),
        "without PLIRON_FOLD_PTRINT, both ptrtoint branches and slow_fmt_write arms survive"
    );
    assert_eq!(
        run_case(true),
        (0, 0),
        "with PLIRON_FOLD_PTRINT=1, post_simplify_fn folds both ptrtoint branches and erases dead slow_fmt_write arms"
    );
}

/// Regression test (`PLIRON_FMTFAST_EXT`):
/// 1. A 2-piece `core::fmt::write` invoke (`st.invokes` with a 0-arg landing pad)
///    on an infallible `write_str` rewrites into 2 `write_str` invokes in split
///    blocks while preserving valid SSA dominance (`Dom::new`).
/// 2. A 1-piece `core::fmt::write` with a dynamic SSA `vtable` (`&mut Formatter`
///    / `&mut dyn Write`) and `<&&str as Display>::fmt` (`RRe`) rewrites into
///    loading `*(vtable + 3 * ptr_bytes)` and an indirect `write_str` call.
#[test]
fn fmtfast_ext_rewrites_multipiece_invoke_and_dynamic_vtable_single_piece() {
    use pliron::builtin::types::{IntegerType, Signedness};
    use pliron::printable::Printable;
    use pliron_ir_opt::constload::ImageCache;
    use pliron_ir_opt::domcheck::Dom;
    use pliron_ir_opt::fmtfast::{self, with_fmtfast_ext_for_test};
    use pliron_ir_opt::sroa::mk_const;
    use pliron_ir_opt::state::{CallInfo, GlobalInfo};
    use pliron_llvm::types::{ArrayType, PointerType};

    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @x4core3fmt5write: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false> [];
  llvm.func @_Unwind_Resume: llvm.func <builtin.integer i64() variadic = false> [];
  llvm.func @xwrite_str: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(out: llvm.ptr (0), data: llvm.ptr (0), len: builtin.integer i64):
    z = llvm.constant <builtin.integer <0: i1>> : builtin.integer i1;
    llvm.return z
  };
  llvm.func @caller_invoke_pair: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), builtin.integer i64, llvm.ptr (0)) variadic = false> [] {
  ^entry(out: llvm.ptr (0), vt: llvm.ptr (0), templ: llvm.ptr (0), sp: llvm.ptr (0), sl: builtin.integer i64, fmt: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    twentyfour = llvm.constant <builtin.integer <24: i64>> : builtin.integer i64;
    obj = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    objl = llvm.gep <builtin.integer i8> (obj, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *obj <- sp [align : 8];
    llvm.store *objl <- sl [align : 8];
    rt = llvm.alloca [llvm.array [32 x builtin.integer i8] x one] : llvm.ptr (0);
    rt0f = llvm.gep <builtin.integer i8> (rt, eight)[OperandIdx(1)] : llvm.ptr (0);
    rt1v = llvm.gep <builtin.integer i8> (rt, sixteen)[OperandIdx(1)] : llvm.ptr (0);
    rt1f = llvm.gep <builtin.integer i8> (rt, twentyfour)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *rt <- obj [align : 8];
    llvm.store *rt0f <- fmt [align : 8];
    llvm.store *rt1v <- obj [align : 8];
    llvm.store *rt1f <- fmt [align : 8];
    r = llvm.call @x4core3fmt5write (out, vt, templ, rt) : llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    llvm.return r
  ^pad():
    _u = llvm.call @_Unwind_Resume () : llvm.func <builtin.integer i64() variadic = false>;
    llvm.unreachable
  };
  llvm.func @caller_dyn_rre: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), builtin.integer i64, llvm.ptr (0)) variadic = false> [] {
  ^entry(out: llvm.ptr (0), dyn_vt: llvm.ptr (0), templ: llvm.ptr (0), sp: llvm.ptr (0), sl: builtin.integer i64, fmt: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    obj = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    objl = llvm.gep <builtin.integer i8> (obj, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *obj <- sp [align : 8];
    llvm.store *objl <- sl [align : 8];
    ref_obj = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *ref_obj <- obj [align : 8];
    rt = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    rtl = llvm.gep <builtin.integer i8> (rt, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *rt <- ref_obj [align : 8];
    llvm.store *rtl <- fmt [align : 8];
    r = llvm.call @x4core3fmt5write (out, dyn_vt, templ, rt) : llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    llvm.return r
  }
}
"#;

    let run_case = |ext: bool| -> (usize, String, String) {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let id = f.get_symbol_name(ctx);
            let sym = id.to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.sym_to_ident.insert(sym.clone(), id);
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: f.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 0,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        for fi in st.funcs.values().map(|f| f.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fi) {
                for op in ops(ctx, b) {
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty: st.funcs[&callee].ty,
                                exts: Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }
        let ptr = PointerType::get(ctx, 0).into();
        let zero = mk_const(ctx, &mut st, ptr, ConstVal::Zero);
        let ws = mk_const(
            ctx,
            &mut st,
            ptr,
            ConstVal::Sym {
                sym: "xwrite_str".to_string(),
                off: 0,
            },
        );
        let vtty = ArrayType::get(ctx, ptr, 4).into();
        let vt = mk_const(ctx, &mut st, vtty, ConstVal::Agg(vec![zero, zero, zero, ws]));
        st.globals.insert(
            "vtglob".to_string(),
            GlobalInfo {
                ty: vtty,
                init: Some(vt),
                align: st.target.ptr_bytes(),
                mutable: false,
                tls: false,
                linkage: Linkage::Local,
                used: false,
                section: None,
            },
        );
        let i8t = IntegerType::get(ctx, 8, Signedness::Signless).into();
        for (gname, bytes) in [
            ("templ1", vec![0xC0, 0]),
            ("templ2", vec![0xC0, 0xC0, 0]),
        ] {
            let tty = ArrayType::get(ctx, i8t, bytes.len() as u64).into();
            let t = mk_const(ctx, &mut st, tty, ConstVal::Bytes(bytes));
            st.globals.insert(
                gname.to_string(),
                GlobalInfo {
                    ty: tty,
                    init: Some(t),
                    align: 1,
                    mutable: false,
                    tls: false,
                    linkage: Linkage::Local,
                    used: false,
                    section: None,
                },
            );
        }

        let inv_f = st.funcs["caller_invoke_pair"].op;
        let inv_bbs = blocks(ctx, inv_f);
        st.consts.insert(
            inv_bbs[0].deref(ctx).get_argument(ctx, 1),
            ConstVal::Sym {
                sym: "vtglob".to_string(),
                off: 0,
            },
        );
        st.consts.insert(
            inv_bbs[0].deref(ctx).get_argument(ctx, 2),
            ConstVal::Sym {
                sym: "templ2".to_string(),
                off: 0,
            },
        );
        st.consts.insert(
            inv_bbs[0].deref(ctx).get_argument(ctx, 5),
            ConstVal::Sym {
                sym: "x4core3fmtReNtB6_7Display3fmt".to_string(),
                off: 0,
            },
        );
        let inv_call = ops(ctx, inv_bbs[0])
            .into_iter()
            .find(|&o| Operation::is_op::<CallOp>(o, ctx))
            .unwrap();
        st.invokes.insert(ctx, inv_call, (inv_bbs[1], false));

        let dyn_f = st.funcs["caller_dyn_rre"].op;
        let dyn_entry = blocks(ctx, dyn_f)[0];
        st.consts.insert(
            dyn_entry.deref(ctx).get_argument(ctx, 2),
            ConstVal::Sym {
                sym: "templ1".to_string(),
                off: 0,
            },
        );
        st.consts.insert(
            dyn_entry.deref(ctx).get_argument(ctx, 5),
            ConstVal::Sym {
                sym: "x4core3fmtRReNtB7_7Display3fmt".to_string(),
                off: 0,
            },
        );

        let mut images = ImageCache::default();
        let n = with_fmtfast_ext_for_test(ext, || fmtfast::run(ctx, &mut st, &mut images));
        assert!(Dom::new(ctx, &st, inv_f).is_some(), "Dom must hold on invoke rewrite");
        assert!(Dom::new(ctx, &st, dyn_f).is_some(), "Dom must hold on dyn-vtable rewrite");
        (
            n,
            inv_f.disp(ctx).to_string(),
            dyn_f.disp(ctx).to_string(),
        )
    };

    let (n0, _, _) = run_case(false);
    assert_eq!(
        n0, 0,
        "without PLIRON_FMTFAST_EXT, multi-piece invoke and dynamic-vtable RRe sites stay unrewritten"
    );
    let (n1, inv_ir, dyn_ir) = run_case(true);
    assert_eq!(n1, 2, "with PLIRON_FMTFAST_EXT=1, both sites rewrite");
    assert_eq!(
        inv_ir.matches("llvm.call @xwrite_str").count(),
        2,
        "invoke pair must become two direct write_str invokes:\n{inv_ir}"
    );
    assert!(
        !dyn_ir.contains("x4core3fmt5write") && dyn_ir.contains("llvm.call "),
        "dynamic-vtable RRe site must become an indirect write_str call:\n{dyn_ir}"
    );
}

#[test]
fn deadback_collapses_one_trip_punct_loop_in_simplify_fn() {
    use pliron::builtin::types::{IntegerType, Signedness};
    use pliron::printable::Printable;
    use pliron_ir_opt::cleanup::{Pure, simplify_fn, with_deadback_for_test};
    use pliron_ir_opt::constload::ImageCache;
    use pliron_ir_opt::domcheck::Dom;
    use pliron_ir_opt::sroa::mk_const;
    use pliron_ir_opt::state::GlobalInfo;
    use pliron_llvm::types::ArrayType;

    // Mirrors `<Comma as syn::token::Token>::peek` after inlining `peek_punct(cursor, ",")`:
    // scalar slot `i_slot` initialized to `0`, `ptr_slot` initialized to `@comma_str` (`b","`),
    // loop loads `b0 = *ptr_slot`, branches on `(b0 & 0x80) != 0` to a multibyte arm, else checks
    // `*cursor == 44`, then `if *i_slot == 0 { return 1 } else { *i_slot += 1; *ptr_slot += 1; loop }`.
    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @comma_peek: llvm.func <builtin.integer i1(llvm.ptr (0)) variadic = false> [] {
  ^entry(cur: llvm.ptr (0)):
    one64 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    zero64 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    hi_mask = llvm.constant <builtin.integer <128: i8>> : builtin.integer i8;
    zero8 = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
    comma32 = llvm.constant <builtin.integer <44: i32>> : builtin.integer i32;
    tok_sym = llvm.constant <builtin.integer <0: i64>> : llvm.ptr (0);
    t_one = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
    f_zero = llvm.constant <builtin.integer <0: i1>> : builtin.integer i1;
    i_slot = llvm.alloca [builtin.integer i64 x one64] : llvm.ptr (0);
    p_slot = llvm.alloca [llvm.ptr (0) x one64] : llvm.ptr (0);
    llvm.store *i_slot <- zero64;
    llvm.store *p_slot <- tok_sym;
    llvm.br ^hdr()
  ^hdr():
    p_cur = llvm.load p_slot : llvm.ptr (0);
    b0 = llvm.load p_cur : builtin.integer i8;
    hi = llvm.and b0, hi_mask : builtin.integer i8;
    is_utf8 = llvm.icmp hi <NE> zero8 : builtin.integer i1;
    llvm.cond_br if is_utf8 ^utf8() else ^ascii()
  ^utf8():
    p_u = llvm.gep <builtin.integer i8> (p_cur, one64)[OperandIdx(1)] : llvm.ptr (0);
    b1 = llvm.load p_u : builtin.integer i8;
    u_ok = llvm.icmp b1 <NE> zero8 : builtin.integer i1;
    llvm.cond_br if u_ok ^ascii() else ^ret_false()
  ^ascii():
    ch = llvm.load cur : builtin.integer i32;
    b0_32 = llvm.zext <nneg=false> b0 to builtin.integer i32;
    eq_ch = llvm.icmp ch <EQ> b0_32 : builtin.integer i1;
    llvm.cond_br if eq_ch ^chk_last() else ^ret_false()
  ^chk_last():
    i_cur = llvm.load i_slot : builtin.integer i64;
    is_last = llvm.icmp i_cur <EQ> zero64 : builtin.integer i1;
    llvm.cond_br if is_last ^ret_true() else ^latch()
  ^latch():
    i_nxt = llvm.add i_cur, one64 <{nsw=false,nuw=false}> : builtin.integer i64;
    p_nxt = llvm.gep <builtin.integer i8> (p_cur, one64)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *i_slot <- i_nxt;
    llvm.store *p_slot <- p_nxt;
    llvm.br ^hdr()
  ^ret_true():
    llvm.return t_one
  ^ret_false():
    llvm.return f_zero
  }
}
"#;

    let run_case = |deadback: bool| {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        let f = blocks(ctx, mop)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .find(|&o| Operation::is_op::<FuncOp>(o, ctx))
            .unwrap();
        let func = Operation::get_op::<FuncOp>(f, ctx).unwrap();
        st.funcs.insert(
            "comma_peek".to_string(),
            FuncInfo {
                op: f,
                ty: func.get_type(ctx).into(),
                linkage: Linkage::Local,
                exts: Exts::default(),
                no_inline: false,
                always_inline: false,
                inline_hint: false,
                cold: false,
                nounwind: true,
                odr: false,
                sret_ty: None,
                frozen: Vec::new(),
                noalias: Vec::new(),
                nonnull: Vec::new(),
                ret_nonnull: 0,
                nparams: 1,
                tail_cc: false,
                target_features: 0,
            },
        );
        let eops = ops(ctx, blocks(ctx, f)[0]);
        st.consts
            .insert(eops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
        st.consts
            .insert(eops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(0));
        st.consts
            .insert(eops[2].deref(ctx).get_result(ctx, 0), ConstVal::Bits(128));
        st.consts
            .insert(eops[3].deref(ctx).get_result(ctx, 0), ConstVal::Bits(0));
        st.consts
            .insert(eops[4].deref(ctx).get_result(ctx, 0), ConstVal::Bits(44));
        st.consts.insert(
            eops[5].deref(ctx).get_result(ctx, 0),
            ConstVal::Sym {
                sym: "comma_rodata".to_string(),
                off: 0,
            },
        );
        st.consts
            .insert(eops[6].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
        st.consts
            .insert(eops[7].deref(ctx).get_result(ctx, 0), ConstVal::Bits(0));
        st.allocas
            .insert(eops[8].deref(ctx).get_result(ctx, 0), (8, 8));
        st.allocas
            .insert(eops[9].deref(ctx).get_result(ctx, 0), (8, 8));

        let i8t = IntegerType::get(ctx, 8, Signedness::Signless).into();
        let arr_ty = ArrayType::get(ctx, i8t, 1).into();
        let init_v = mk_const(ctx, &mut st, arr_ty, ConstVal::Bytes(vec![b',']));
        st.globals.insert(
            "comma_rodata".to_string(),
            GlobalInfo {
                ty: arr_ty,
                init: Some(init_v),
                align: 1,
                mutable: false,
                tls: false,
                linkage: Linkage::Local,
                used: false,
                section: None,
            },
        );

        let pure = Pure::new();
        let mut images = ImageCache::default();
        with_deadback_for_test(deadback, || {
            simplify_fn(ctx, &mut st, &pure, &mut images, f);
        });
        assert!(Dom::new(ctx, &st, f).is_some(), "Dom must hold");
        let n_loads = blocks(ctx, f)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<LoadOp>(o, ctx))
            .count();
        (pliron_ir_opt::cleanup::has_loop(ctx, f), n_loads, f.disp(ctx).to_string())
    };

    let (loop0, loads0, _) = run_case(false);
    assert!(loop0, "without PLIRON_DEADBACK, the 1-trip loop backedge stays alive");
    assert!(loads0 >= 3, "without PLIRON_DEADBACK, p_slot/rodata/i_slot loads remain");

    let (loop1, loads1, ir1) = run_case(true);
    assert!(
        !loop1,
        "with PLIRON_DEADBACK=1, the unreachable latch backedge is eliminated:\n{ir1}"
    );
    assert_eq!(
        loads1, 1,
        "only the single runtime `*cur` load should survive after folding `@comma_rodata[0]`:\n{ir1}"
    );
}

#[test]
fn partinline_peek_extracts_fast_false_guard_with_rodata_and_local_slot_folding() {
    use pliron::builtin::types::{IntegerType, Signedness};
    use pliron::printable::Printable;
    use pliron_ir_opt::domcheck::Dom;
    use pliron_ir_opt::partinline::{run_with_multi, with_peek_for_test};
    use pliron_ir_opt::sroa::mk_const;
    use pliron_ir_opt::state::{CallInfo, GlobalInfo};
    use pliron_llvm::types::ArrayType;

    // Models `syn::token::parsing::peek_punct(cur, scope, tok_ptr, tok_len) -> i1`
    // (> 24 ops so out-of-line), storing `tok_ptr` and `cur` into local allocas in `^entry`,
    // folding `tok_len == 0` -> false, `*tok_ptr` (`.rodata` `","`) -> 44, `(44 & 0x80) != 0` -> false,
    // then checking `tag = *(i32 *)cur`: Stage 0 `tag <u 2 -> slow_group`, Stage 1 `tag != 3 -> return false`!
    let src = r#"
builtin.module @m {
^block_0_0():
  llvm.func @peek_punct: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(cur: llvm.ptr (0), scope: llvm.ptr (0), tok_p: llvm.ptr (0), tok_n: builtin.integer i64):
    one64 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    zero64 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    hi8 = llvm.constant <builtin.integer <128: i8>> : builtin.integer i8;
    zero8 = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
    two32 = llvm.constant <builtin.integer <2: i32>> : builtin.integer i32;
    three32 = llvm.constant <builtin.integer <3: i32>> : builtin.integer i32;
    four64 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    apos32 = llvm.constant <builtin.integer <39: i32>> : builtin.integer i32;
    t_one = llvm.constant <builtin.integer <1: i1>> : builtin.integer i1;
    f_zero = llvm.constant <builtin.integer <0: i1>> : builtin.integer i1;
    cur_slot = llvm.alloca [llvm.ptr (0) x one64] : llvm.ptr (0);
    tok_slot = llvm.alloca [llvm.ptr (0) x one64] : llvm.ptr (0);
    ret_slot = llvm.alloca [builtin.integer i8 x one64] : llvm.ptr (0);
    llvm.store *cur_slot <- cur;
    llvm.store *tok_slot <- tok_p;
    is_empty = llvm.icmp tok_n <EQ> zero64 : builtin.integer i1;
    llvm.cond_br if is_empty ^ret_f() else ^hdr()
  ^hdr():
    tp = llvm.load tok_slot : llvm.ptr (0);
    b0 = llvm.load tp : builtin.integer i8;
    b_hi = llvm.and b0, hi8 : builtin.integer i8;
    is_mb = llvm.icmp b_hi <NE> zero8 : builtin.integer i1;
    llvm.cond_br if is_mb ^mb() else ^ascii()
  ^mb():
    tp1 = llvm.gep <builtin.integer i8> (tp, one64)[OperandIdx(1)] : llvm.ptr (0);
    mb1 = llvm.load tp1 : builtin.integer i8;
    mb_ok = llvm.icmp mb1 <NE> zero8 : builtin.integer i1;
    llvm.cond_br if mb_ok ^ascii() else ^ret_f()
  ^ascii():
    cp = llvm.load cur_slot : llvm.ptr (0);
    tag = llvm.load cp : builtin.integer i32;
    is_grp = llvm.icmp tag <ULT> two32 : builtin.integer i1;
    llvm.cond_br if is_grp ^grp() else ^chk_punct()
  ^grp():
    g_p = llvm.gep <builtin.integer i8> (cp, four64)[OperandIdx(1)] : llvm.ptr (0);
    g_v = llvm.load g_p : builtin.integer i32;
    g_eq = llvm.icmp g_v <EQ> two32 : builtin.integer i1;
    llvm.cond_br if g_eq ^chk_punct() else ^ret_f()
  ^chk_punct():
    not_punct = llvm.icmp tag <NE> three32 : builtin.integer i1;
    llvm.cond_br if not_punct ^ret_f() else ^full_match()
  ^full_match():
    ch_p = llvm.gep <builtin.integer i8> (cp, four64)[OperandIdx(1)] : llvm.ptr (0);
    ch_v = llvm.load ch_p : builtin.integer i32;
    is_ap = llvm.icmp ch_v <EQ> apos32 : builtin.integer i1;
    llvm.cond_br if is_ap ^ret_f() else ^cmp_ch()
  ^cmp_ch():
    b32 = llvm.zext <nneg=false> b0 to builtin.integer i32;
    m_ok = llvm.icmp ch_v <EQ> b32 : builtin.integer i1;
    llvm.cond_br if m_ok ^ret_t() else ^ret_f()
  ^ret_t():
    llvm.return t_one
  ^ret_f():
    llvm.store *ret_slot <- zero8;
    r_b = llvm.load ret_slot : builtin.integer i8;
    r_i1 = llvm.icmp r_b <NE> zero8 : builtin.integer i1;
    llvm.return r_i1
  };
  llvm.func @parse_caller: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0)) variadic = false> [] {
  ^entry(c: llvm.ptr (0), s: llvm.ptr (0)):
    p_sym = llvm.constant <builtin.integer <0: i64>> : llvm.ptr (0);
    len1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    got = llvm.call @peek_punct (c, s, p_sym, len1) : llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>;
    llvm.return got
  }
}
"#;

    let run_case = |peek: bool| {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for op in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(op, ctx) else {
                continue;
            };
            let name = func.get_symbol_name(ctx).to_string();
            st.funcs.insert(
                name,
                FuncInfo {
                    op,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 0,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        let pf = st.funcs["peek_punct"].op;
        let pe = ops(ctx, blocks(ctx, pf)[0]);
        for (idx, val) in [
            (0, 1u128),
            (1, 0),
            (2, 128),
            (3, 0),
            (4, 2),
            (5, 3),
            (6, 4),
            (7, 39),
            (8, 1),
            (9, 0),
        ] {
            st.consts
                .insert(pe[idx].deref(ctx).get_result(ctx, 0), ConstVal::Bits(val));
        }
        let cf = st.funcs["parse_caller"].op;
        let ce = ops(ctx, blocks(ctx, cf)[0]);
        st.consts.insert(
            ce[0].deref(ctx).get_result(ctx, 0),
            ConstVal::Sym {
                sym: "comma_lit".to_string(),
                off: 0,
            },
        );
        st.consts
            .insert(ce[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
        st.calls.insert(
            ce[2],
            CallInfo {
                fn_ty: st.funcs["peek_punct"].ty,
                exts: Exts::default(),
                foreign: false,
                cc: None,
                tail: false,
                nocap: None,
                sret_nocap: false,
                arg_extent: None,
                arg_noalias: None,
                arg_byval_ro: None,
                arg_ro: None,
                bb: false,
                callee: Some("peek_punct".to_string()),
                noret: false,
            },
        );
        let i8t = IntegerType::get(ctx, 8, Signedness::Signless).into();
        let arr_ty = ArrayType::get(ctx, i8t, 1).into();
        let init_v = mk_const(ctx, &mut st, arr_ty, ConstVal::Bytes(vec![b',']));
        st.globals.insert(
            "comma_lit".to_string(),
            GlobalInfo {
                ty: arr_ty,
                init: Some(init_v),
                align: 1,
                mutable: false,
                tls: false,
                linkage: Linkage::Local,
                used: false,
                section: None,
            },
        );

        let n = with_peek_for_test(peek, || run_with_multi(ctx, &mut st, true));
        assert!(Dom::new(ctx, &st, cf).is_some(), "Dom must hold on parse_caller");
        let caller_loads = blocks(ctx, cf)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<LoadOp>(o, ctx))
            .count();
        let caller_cbrs = blocks(ctx, cf)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<CondBrOp>(o, ctx))
            .count();
        (n, caller_loads, caller_cbrs, cf.disp(ctx).to_string())
    };

    let (n0, loads0, cbrs0, _) = run_case(false);
    assert_eq!(n0, 0, "without PLIRON_PARTINLINE_PEEK, i1 peek_punct call is untouched");
    assert_eq!((loads0, cbrs0), (0, 0));

    let (n1, loads1, cbrs1, ir1) = run_case(true);
    assert_eq!(n1, 1, "with PLIRON_PARTINLINE_PEEK=1, peek_punct site gets fast-false guard");
    assert_eq!(
        loads1, 1,
        "only 1 runtime load (`*cur`) should be cloned (`.rodata` and local slots folded):\n{ir1}"
    );
    assert_eq!(
        cbrs1, 2,
        "2-stage guard (`tag <u 2` and `tag != 3 -> cont(false)`) expected:\n{ir1}"
    );
}

#[test]
fn inline_specleaf_mode3_inlines_sret_closure_leaf_and_skips_scalar_return() {
    use pliron_ir_opt::inline::{Mode, run, with_lean_for_test, with_specleaf_mode_for_test};
    use pliron_ir_opt::state::{ArgExt, CallInfo};

    let mut body = String::new();
    for k in 0..1000 {
        body.push_str(&format!(
            "    c{k} = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;\n"
        ));
    }
    let ir = format!(
        r#"
builtin.module @m {{
^block_0_0():
  llvm.func @scalar_hash: llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false> [] {{
  ^entry(env: llvm.ptr (0)):
{body}    v = llvm.load env : builtin.integer i64;
    res = llvm.add v, c0 <{{nsw=false,nuw=false}}> : builtin.integer i64;
    llvm.return res
  }};
  llvm.func @sret_scan: llvm.func <llvm.void(llvm.ptr (0), llvm.ptr (0)) variadic = false> [] {{
  ^entry(out: llvm.ptr (0), env: llvm.ptr (0)):
{body}    v = llvm.load env : builtin.integer i64;
    res = llvm.add v, c0 <{{nsw=false,nuw=false}}> : builtin.integer i64;
    llvm.store *out <- res;
    llvm.return
  }};
  llvm.func @call_scalar_1: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *slot <- x;
    r = llvm.call @scalar_hash (slot) : llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false>;
    llvm.return r
  }};
  llvm.func @call_scalar_2: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    slot = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *slot <- x;
    r = llvm.call @scalar_hash (slot) : llvm.func <builtin.integer i64(llvm.ptr (0)) variadic = false>;
    llvm.return r
  }};
  llvm.func @call_sret_1: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    out = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    env = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *env <- x;
    _c = llvm.call @sret_scan (out, env) : llvm.func <llvm.void(llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    r = llvm.load out : builtin.integer i64;
    llvm.return r
  }};
  llvm.func @call_sret_2: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    out = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    env = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *env <- x;
    _c = llvm.call @sret_scan (out, env) : llvm.func <llvm.void(llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    r = llvm.load out : builtin.integer i64;
    llvm.return r
  }}
}}
"#
    );

    let run_mode = |mode: u8| -> (usize, usize) {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym: String = func.get_symbol_name(ctx).to_string();
            let exts = if sym == "sret_scan" {
                Exts {
                    params: vec![ArgExt::SRet, ArgExt::None],
                    ret: ArgExt::None,
                    sret_size: 8,
                }
            } else {
                Exts::default()
            };
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Export,
                    exts,
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 0,
                    tail_cc: false,
                    target_features: 0,
                },
            );
            for b in blocks(ctx, fop) {
                for op in ops(ctx, b) {
                    if Operation::is_op::<ConstantOp>(op, ctx) {
                        st.consts
                            .insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
                    } else if Operation::is_op::<AllocaOp>(op, ctx) {
                        st.allocas
                            .insert(op.deref(ctx).get_result(ctx, 0), (8, 8));
                    }
                }
            }
        }
        for fi in st.funcs.values().map(|f| f.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fi) {
                for op in ops(ctx, b) {
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty: st.funcs[&callee_sym].ty,
                                exts: st.funcs[&callee_sym].exts.clone(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee_sym),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }
        let mut adj = None;
        with_specleaf_mode_for_test(mode, || {
            pliron_ir_opt::inline::with_twopass_for_test(0, || {
                run(
                    ctx,
                    &mut st,
                    Mode {
                        small: false,
                        small_limit: 50,
                        hot: 1,
                    },
                    None,
                    false,
                    None,
                    &mut adj,
                );
            });
        });
        let count_calls = |sym: &str| {
            blocks(ctx, st.funcs[sym].op)
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .filter(|&o| Operation::is_op::<CallOp>(o, ctx))
                .count()
        };
        (count_calls("call_scalar_1"), count_calls("call_sret_1"))
    };

    // `PLIRON_INLINE_LEAN` pinned off: its default depends on the host.
    assert_eq!(
        with_lean_for_test(0, || run_mode(0)),
        (1, 1),
        "mode 0 keeps both >1000-op callees out-of-line"
    );
    assert_eq!(with_lean_for_test(0, || run_mode(2)), (0, 0), "mode 2 inlines both scalar and sret leaves");
    assert_eq!(
        with_lean_for_test(0, || run_mode(3)),
        (1, 0),
        "mode 3 inlines sret+alloca combinator leaf while keeping scalar-return hash_one out-of-line"
    );
}





/// `PLIRON_INLINE_LEAN_DISC`: a wrapper stays as lean as it was once it has
/// absorbed a lean wrapper of its own. `@rv` is scaffolding around one call
/// (toml_edit's `drop_glue::<RawVec<u8>>`), `@mid` fifteen real ops and a
/// call to it (`drop_glue::<RawString>`), `@host` calls `@mid` six times
/// (`Value::decorated`). With `@rv` in `@mid`, `@mid` scores as its own
/// sixteen ops, passes the plain test and used to be charged to `@host`:
/// ninety ops that take `@host` past its callers' threshold. With the knob
/// `@mid` is still the lean wrapper it was, `@host` scores as before, and
/// its callers inline it.
#[test]
fn inline_lean_disc_keeps_a_wrapper_lean_after_it_absorbs_one() {
    use pliron_ir_opt::inline::{Mode, run, with_lean_disc_for_test, with_lean_for_test};
    use pliron_ir_opt::state::CallInfo;

    const I64: &str = "builtin.integer i64";
    const FT: &str = "llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>";
    let add = |r: &str, a: &str, b: &str| format!("    {r} = llvm.add {a}, {b} <{{nsw=false,nuw=false}}> : {I64};\n");
    let build_src = |real: usize| {
        let mut rv = String::new();
        for k in 0..400 {
            rv.push_str(&format!("    c{k} = llvm.constant <builtin.integer <1: i64>> : {I64};\n"));
        }
        let mut mid = add("m0", "x", "x");
        for k in 1..15 {
            mid.push_str(&add(&format!("m{k}"), &format!("m{}", k - 1), "x"));
        }
        let mut host = add("h0", "x", "x");
        for k in 1..real {
            host.push_str(&add(&format!("h{k}"), &format!("h{}", k - 1), "x"));
        }
        let mut prev = format!("h{}", real - 1);
        for k in 0..6 {
            host.push_str(&format!("    r{k} = llvm.call @mid ({prev}) : {FT};\n"));
            prev = format!("r{k}");
        }
        format!(
            r#"
builtin.module @m {{
^block_0_0():
  llvm.func @sink: {FT} [];
  llvm.func @rv: {FT} [] {{
  ^entry(x: {I64}):
{rv}    r = llvm.call @sink (x) : {FT};
    llvm.return r
  }};
  llvm.func @mid: {FT} [] {{
  ^entry(x: {I64}):
{mid}    r = llvm.call @rv (m14) : {FT};
    llvm.return r
  }};
  llvm.func @host: {FT} [] {{
  ^entry(x: {I64}):
{host}    llvm.return {prev}
  }};
  llvm.func @top_a: {FT} [] {{
  ^entry(x: {I64}):
    r = llvm.call @host (x) : {FT};
    llvm.return r
  }};
  llvm.func @top_b: {FT} [] {{
  ^entry(x: {I64}):
    r = llvm.call @host (x) : {FT};
    s = llvm.add r, x <{{nsw=false,nuw=false}}> : {I64};
    llvm.return s
  }}
}}
"#
        )
    };

    // Calls left in `@top_a`: 1 while `@host` is a call, 6 (`@sink`) once
    // it is inlined.
    let run_case = |real: usize, lean: usize, disc: bool| -> usize {
        let ctx = &mut Context::new();
        let ir = build_src(real);
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym.clone(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Export,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 1,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        // Populate `st.consts` and `st.calls` for all `ConstantOp`s and `CallOp`s.
        for fop in st.funcs.values().map(|fi| fi.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fop) {
                for op in ops(ctx, b) {
                    if op.deref(ctx).get_num_results() == 1
                        && Operation::get_opid(op, ctx).to_string() == "llvm.constant"
                    {
                        st.consts
                            .insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
                    }
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        let fn_ty = st.funcs[&callee_sym].ty;
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty,
                                exts: Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee_sym),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }

        let mut adj = None;
        with_lean_for_test(lean, || {
            with_lean_disc_for_test(disc, || {
                pliron_ir_opt::inline::with_twopass_for_test(0, || {
                    run(
                        ctx,
                        &mut st,
                        Mode {
                            small: false,
                            small_limit: 50,
                            hot: 1,
                        },
                        None,
                        false,
                        None,
                        &mut adj,
                    );
                });
            })
        });
        blocks(ctx, st.funcs["top_a"].op)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<CallOp>(o, ctx))
            .count()
    };

    // 140 real ops in `@host`: inside the window (about 100 to 190) where
    // the ninety ops decide.
    assert_eq!(run_case(140, 0, false), 1, "no lean wrappers: `@mid` is charged to `@host`, which stays a call");
    assert_eq!(
        run_case(140, 24, false),
        1,
        "PLIRON_INLINE_LEAN alone: `@mid` with `@rv` inside passes the plain score and is charged to `@host`"
    );
    assert_eq!(
        run_case(140, 24, true),
        6,
        "PLIRON_INLINE_LEAN_DISC: `@mid` is still a lean wrapper, `@host` scores as before and is inlined"
    );
    // A `@host` too big either way stays a call.
    assert_eq!(run_case(240, 24, true), 1);
}

/// `RawVecInner::deallocate` in the 8-app bench: a wrapper small enough to
/// pass the plain score (59 raw ops against a threshold of 320) and called
/// from more than a thousand drop glues. The wrapper test ran only for a
/// callee the score refused, so this one was never found lean and `fanin`
/// kept every call. `PLIRON_INLINE_LEAN_FANIN=1` runs the test when `fanin`
/// is what would refuse; a callee that is not a wrapper stays a call.
#[test]
fn inline_lean_fanin_exempts_a_wrapper_that_passes_the_plain_score() {
    use pliron_ir_opt::inline::{Mode, run, with_lean_fanin_for_test, with_lean_for_test};
    use pliron_ir_opt::state::CallInfo;

    const I64: &str = "builtin.integer i64";
    const FT: &str = "llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>";
    const CALLERS: usize = 40;
    // `scaffold` free ops (constants) and `real` adds: raw size
    // `scaffold + real`, lean size about `real`.
    let build_src = |scaffold: usize, real: usize| {
        let mut w = String::new();
        for k in 0..scaffold {
            w.push_str(&format!("    c{k} = llvm.constant <builtin.integer <1: i64>> : {I64};\n"));
        }
        w.push_str(&format!("    a0 = llvm.add x, x <{{nsw=false,nuw=false}}> : {I64};\n"));
        for k in 1..real {
            w.push_str(&format!("    a{k} = llvm.add a{}, x <{{nsw=false,nuw=false}}> : {I64};\n", k - 1));
        }
        let mut callers = String::new();
        for k in 0..CALLERS {
            callers.push_str(&format!(
                "  llvm.func @c{k}: {FT} [] {{\n  ^entry(x: {I64}):\n    r = llvm.call @w (x) : {FT};\n    llvm.return r\n  }};\n"
            ));
        }
        format!(
            r#"
builtin.module @m {{
^block_0_0():
  llvm.func @sink: {FT} [];
{callers}  llvm.func @w: {FT} [] {{
  ^entry(x: {I64}):
{w}    r = llvm.call @sink (a{last}) : {FT};
    llvm.return r
  }}
}}
"#,
            last = real - 1
        )
    };

    // Callers (of the forty) that still call `@w`.
    let run_case = |scaffold: usize, real: usize, lean: usize, mode: u8| -> usize {
        let ctx = &mut Context::new();
        let ir = build_src(scaffold, real);
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym.clone(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Export,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 1,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        for fop in st.funcs.values().map(|fi| fi.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fop) {
                for op in ops(ctx, b) {
                    if op.deref(ctx).get_num_results() == 1
                        && Operation::get_opid(op, ctx).to_string() == "llvm.constant"
                    {
                        st.consts
                            .insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
                    }
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        let fn_ty = st.funcs[&callee_sym].ty;
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty,
                                exts: Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee_sym),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }

        let mut adj = None;
        with_lean_for_test(lean, || {
            with_lean_fanin_for_test(mode, || {
                pliron_ir_opt::inline::with_twopass_for_test(0, || {
                    run(
                        ctx,
                        &mut st,
                        Mode {
                            small: false,
                            small_limit: 50,
                            hot: 1,
                        },
                        None,
                        false,
                        None,
                        &mut adj,
                    );
                });
            })
        });
        (0..CALLERS)
            .filter(|k| {
                blocks(ctx, st.funcs[&format!("c{k}")].op)
                    .into_iter()
                    .flat_map(|b| ops(ctx, b))
                    .filter_map(|o| Operation::get_op::<CallOp>(o, ctx))
                    .any(|c| {
                        c.get_attr_llvm_call_callee(ctx)
                            .is_some_and(|id| AsRef::<str>::as_ref(id.as_ref()) == "w")
                    })
            })
            .count()
    };

    // 100 scaffolding ops around 4 real ones and a call: passes the score,
    // and forty callers are too many for `fanin`.
    assert_eq!(run_case(100, 4, 32, 0), CALLERS, "the wrapper test does not run: `fanin` keeps every call");
    assert_eq!(run_case(100, 4, 32, 1), 0, "PLIRON_INLINE_LEAN_FANIN: a lean wrapper is exempt from `fanin`");
    assert_eq!(run_case(100, 4, 32, 2), 0);
    assert_eq!(run_case(100, 4, 0, 1), CALLERS, "the knob does nothing without PLIRON_INLINE_LEAN");
    // The same raw size, all of it real work: not a wrapper, `fanin` stands.
    assert_eq!(run_case(4, 100, 32, 1), CALLERS);
    assert_eq!(run_case(4, 100, 32, 2), CALLERS);
}

/// winnow's `take_while(0.., (b' ', b'\t')).parse_next(input)` after the
/// constructor is inlined: the caller stores a constant configuration into
/// one slot, copies it to a second and passes that slot's address to a
/// large callee whose first branch tests the configuration.
/// `PLIRON_INLINE_SPECREF` sizes the callee with those bytes known, so the
/// arm the constant selects is all that counts. A configuration the caller
/// does not know, or overwrote with a runtime value, keeps the raw size.
#[test]
fn inline_specref_sizes_callee_by_constants_passed_through_a_stack_slot() {
    use pliron_ir_opt::inline::{Mode, run, with_specref_for_test};
    use pliron_ir_opt::state::CallInfo;
    use pliron_llvm::ops::CallIntrinsicOp;

    let mut slow = String::from("    a0 = llvm.add x, one <{nsw=false,nuw=false}> : builtin.integer i64;\n");
    for k in 1..1500 {
        slow.push_str(&format!(
            "    a{k} = llvm.add a{}, one <{{nsw=false,nuw=false}}> : builtin.integer i64;\n",
            k - 1
        ));
    }
    let scan_ty = "llvm.func <builtin.integer i64(llvm.ptr (0), builtin.integer i64) variadic = false>";
    let cpy_ty = "llvm.func <llvm.void (llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false>";
    let consts = r#"    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    two = llvm.constant <builtin.integer <2: i64>> : builtin.integer i64;
    seven = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    sixteen = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
"#;
    let ir = format!(
        r#"
builtin.module @m {{
^block_0_0():
  llvm.func @scan: {scan_ty} [] {{
  ^entry(env: llvm.ptr (0), x: builtin.integer i64):
{consts}    lo_addr = llvm.gep <builtin.integer i8> (env, eight)[OperandIdx(1)] : llvm.ptr (0);
    mode = llvm.load env : builtin.integer i64;
    is0 = llvm.icmp mode <EQ> zero : builtin.integer i1;
    llvm.cond_br if is0 ^fast() else ^slow()
  ^fast():
    lo = llvm.load lo_addr : builtin.integer i64;
    r = llvm.add x, lo <{{nsw=false,nuw=false}}> : builtin.integer i64;
    llvm.return r
  ^slow():
{slow}    llvm.return a1499
  }};
  llvm.func @call_const: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
{consts}    cfg = llvm.alloca [builtin.integer i64 x two] : llvm.ptr (0);
    env = llvm.alloca [builtin.integer i64 x two] : llvm.ptr (0);
    cfg_hi = llvm.gep <builtin.integer i8> (cfg, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *cfg <- zero;
    llvm.store *cfg_hi <- seven;
    mc = llvm.call_intrinsic @"llvm.memcpy" (env, cfg, sixteen) : {cpy_ty};
    r = llvm.call @scan (env, x) : {scan_ty};
    llvm.return r
  }};
  llvm.func @call_chain: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
{consts}    cfg = llvm.alloca [builtin.integer i64 x two] : llvm.ptr (0);
    llvm.br ^init(cfg, zero)
  ^init(p: llvm.ptr (0), m: builtin.integer i64):
    llvm.store *p <- m;
    llvm.br ^go()
  ^go():
    r = llvm.call @scan (cfg, x) : {scan_ty};
    llvm.return r
  }};
  llvm.func @call_var: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
{consts}    cfg = llvm.alloca [builtin.integer i64 x two] : llvm.ptr (0);
    llvm.store *cfg <- x;
    r = llvm.call @scan (cfg, x) : {scan_ty};
    llvm.return r
  }};
  llvm.func @call_clobbered: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
{consts}    cfg = llvm.alloca [builtin.integer i64 x two] : llvm.ptr (0);
    llvm.store *cfg <- zero;
    llvm.store *cfg <- x;
    r = llvm.call @scan (cfg, x) : {scan_ty};
    llvm.return r
  }}
}}
"#
    );

    let run_with = |on: bool| -> [usize; 4] {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            st.funcs.insert(
                func.get_symbol_name(ctx).to_string(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Export,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 0,
                    tail_cc: false,
                    target_features: 0,
                },
            );
            for op in blocks(ctx, fop).into_iter().flat_map(|b| ops(ctx, b)) {
                if let Some(c) = Operation::get_op::<ConstantOp>(op, ctx) {
                    let bits = c
                        .get_value(ctx)
                        .as_any()
                        .downcast_ref::<pliron::builtin::attributes::IntegerAttr>()
                        .expect("integer constant")
                        .value()
                        .to_u128();
                    st.consts.insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(bits));
                } else if Operation::is_op::<AllocaOp>(op, ctx) {
                    st.allocas.insert(op.deref(ctx).get_result(ctx, 0), (16, 8));
                } else if Operation::is_op::<CallIntrinsicOp>(op, ctx) {
                    st.intrinsics.insert(op, "llvm.memcpy".to_string());
                }
            }
        }
        for fi in st.funcs.values().map(|f| f.op).collect::<Vec<_>>() {
            for op in blocks(ctx, fi).into_iter().flat_map(|b| ops(ctx, b)) {
                if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                    && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                {
                    let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                    st.calls.insert(
                        op,
                        CallInfo {
                            fn_ty: st.funcs[&callee_sym].ty,
                            exts: st.funcs[&callee_sym].exts.clone(),
                            foreign: false,
                            cc: None,
                            tail: false,
                            nocap: None,
                            sret_nocap: false,
                            arg_extent: None,
                            arg_noalias: None,
                            arg_byval_ro: None,
                            arg_ro: None,
                            bb: false,
                            callee: Some(callee_sym),
                            noret: false,
                        },
                    );
                }
            }
        }
        let mut adj = None;
        with_specref_for_test(on, || {
            run(
                ctx,
                &mut st,
                Mode {
                    small: false,
                    small_limit: 50,
                    hot: 1,
                },
                None,
                false,
                None,
                &mut adj,
            );
        });
        ["call_const", "call_chain", "call_var", "call_clobbered"].map(|sym| {
            blocks(ctx, st.funcs[sym].op)
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .filter(|&o| Operation::is_op::<CallOp>(o, ctx))
                .count()
        })
    };

    assert_eq!(run_with(false), [1, 1, 1, 1], "raw size keeps the 1500-op callee a call everywhere");
    assert_eq!(
        run_with(true),
        [0, 0, 1, 1],
        "constant configuration behind the pointer (through a copy, through a block parameter) \
         inlines; an unknown or overwritten one does not"
    );
}

/// What `PLIRON_INLINE_SPECREF` leaves behind: once it has inlined a
/// combinator's dispatch, the scan loop under it is a call again, with the
/// byte set it compares against in the caller's slot (winnow's `take_till1`
/// under `take_while(1.., BASIC_UNESCAPED)`: 878 raw ops, most of them slot
/// traffic). `PLIRON_INLINE_SPECREF_LEAN` scores a callee with no warm call
/// by its lean size where the site passes constants by reference, and looks
/// for them behind a conditional branch too.
#[test]
fn inline_specref_lean_scores_a_leaf_by_its_lean_size_where_the_site_passes_constants_by_reference() {
    use pliron_ir_opt::inline::{Mode, run, with_specref_for_test, with_specref_lean_for_test};
    use pliron_ir_opt::state::CallInfo;
    use pliron_llvm::ops::CallIntrinsicOp;

    // 600 stores to the callee's own slot (32 bytes: over
    // `PLIRON_INLINE_SMALLSLOT`, so the two-pass score still counts them,
    // the baseline this test needs): raw ops the CLIF pipeline
    // removes, and nothing in the lean count (with them the callee is over
    // the threshold of 320, and under the caller's growth budget). Behind
    // them 100 adds of real work: more than a wrapper
    // (`PLIRON_INLINE_LEAN`), less than the threshold.
    let mut traffic = String::new();
    for _ in 0..600 {
        traffic.push_str("    llvm.store *tmp <- x;\n");
    }
    let mut work = String::from("    a0 = llvm.add x, lo <{nsw=false,nuw=false}> : builtin.integer i64;\n");
    for k in 1..100 {
        work.push_str(&format!(
            "    a{k} = llvm.add a{}, one <{{nsw=false,nuw=false}}> : builtin.integer i64;\n",
            k - 1
        ));
    }
    let scan_ty = "llvm.func <builtin.integer i64(llvm.ptr (0), builtin.integer i64) variadic = false>";
    let ext_ty = "llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>";
    let consts = r#"    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    seven = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
"#;
    let scan = |name: &str, extra: &str| {
        format!(
            r#"  llvm.func @{name}: {scan_ty} [] {{
  ^entry(set: llvm.ptr (0), x: builtin.integer i64):
{consts}    tmp = llvm.alloca [llvm.array [32 x builtin.integer i8] x one] : llvm.ptr (0);
{traffic}    lo = llvm.load set : builtin.integer i64;
{work}    hit = llvm.icmp a99 <EQ> lo : builtin.integer i1;
    llvm.cond_br if hit ^yes() else ^no()
  ^yes():
{extra}    llvm.return a99
  ^no():
    llvm.return zero
  }};
"#
        )
    };
    let ir = format!(
        r#"
builtin.module @m {{
^block_0_0():
  llvm.func @ext: {ext_ty} [];
{}{}  llvm.func @call_const: {ext_ty} [] {{
  ^entry(x: builtin.integer i64):
{consts}    set = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *set <- seven;
    r = llvm.call @scan (set, x) : {scan_ty};
    llvm.return r
  }};
  llvm.func @call_branch: {ext_ty} [] {{
  ^entry(x: builtin.integer i64):
{consts}    set = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *set <- seven;
    none = llvm.icmp x <EQ> zero : builtin.integer i1;
    llvm.cond_br if none ^skip() else ^go()
  ^go():
    r = llvm.call @scan (set, x) : {scan_ty};
    llvm.return r
  ^skip():
    llvm.return zero
  }};
  llvm.func @call_var: {ext_ty} [] {{
  ^entry(x: builtin.integer i64):
{consts}    set = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *set <- x;
    r = llvm.call @scan (set, x) : {scan_ty};
    llvm.return r
  }};
  llvm.func @call_join: {ext_ty} [] {{
  ^entry(x: builtin.integer i64):
{consts}    set = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *set <- seven;
    none = llvm.icmp x <EQ> zero : builtin.integer i1;
    llvm.cond_br if none ^other() else ^go()
  ^other():
    llvm.store *set <- x;
    llvm.br ^go()
  ^go():
    r = llvm.call @scan (set, x) : {scan_ty};
    llvm.return r
  }};
  llvm.func @call_twice: {ext_ty} [] {{
  ^entry(x: builtin.integer i64):
{consts}    set = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *set <- seven;
    r = llvm.call @scan (set, x) : {scan_ty};
    llvm.store *set <- seven;
    q = llvm.call @scan (set, r) : {scan_ty};
    llvm.return q
  }};
  llvm.func @call_warm: {ext_ty} [] {{
  ^entry(x: builtin.integer i64):
{consts}    set = llvm.alloca [builtin.integer i64 x one] : llvm.ptr (0);
    llvm.store *set <- seven;
    r = llvm.call @scan_w (set, x) : {scan_ty};
    llvm.return r
  }}
}}
"#,
        scan("scan", ""),
        scan("scan_w", &format!("    e = llvm.call @ext (x) : {ext_ty};\n")),
    );

    let run_with = |specref: bool, lean: bool| -> [usize; 6] {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            st.funcs.insert(
                func.get_symbol_name(ctx).to_string(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Export,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 0,
                    tail_cc: false,
                    target_features: 0,
                },
            );
            for op in blocks(ctx, fop).into_iter().flat_map(|b| ops(ctx, b)) {
                if let Some(c) = Operation::get_op::<ConstantOp>(op, ctx) {
                    let bits = c
                        .get_value(ctx)
                        .as_any()
                        .downcast_ref::<pliron::builtin::attributes::IntegerAttr>()
                        .expect("integer constant")
                        .value()
                        .to_u128();
                    st.consts.insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(bits));
                } else if Operation::is_op::<AllocaOp>(op, ctx) {
                    // The callee's own `tmp` (in its entry, which has
                    // arguments) is 32 bytes, the callers' `set` 16.
                    let big = op.deref(ctx).get_parent_block().is_some_and(|b| b.deref(ctx).get_num_arguments() == 2);
                    st.allocas.insert(op.deref(ctx).get_result(ctx, 0), (if big { 32 } else { 16 }, 8));
                } else if Operation::is_op::<CallIntrinsicOp>(op, ctx) {
                    st.intrinsics.insert(op, "llvm.memcpy".to_string());
                }
            }
        }
        for fi in st.funcs.values().map(|f| f.op).collect::<Vec<_>>() {
            for op in blocks(ctx, fi).into_iter().flat_map(|b| ops(ctx, b)) {
                if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                    && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                {
                    let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                    st.calls.insert(
                        op,
                        CallInfo {
                            fn_ty: st.funcs[&callee_sym].ty,
                            exts: st.funcs[&callee_sym].exts.clone(),
                            foreign: false,
                            cc: None,
                            tail: false,
                            nocap: None,
                            sret_nocap: false,
                            arg_extent: None,
                            arg_noalias: None,
                            arg_byval_ro: None,
                            arg_ro: None,
                            bb: false,
                            callee: Some(callee_sym),
                            noret: false,
                        },
                    );
                }
            }
        }
        if specref && lean {
            // The leaf's size as the rule sees it: the adds, the load, the
            // test and its branch; the 600 stores to its own slot count
            // for nothing.
            let pure = pliron_ir_opt::cleanup::Pure::new();
            let scan = st.funcs["scan"].op;
            let raw = pliron_ir_opt::inline_cost::spec_cost(ctx, &st, scan, &[]).n;
            let lean_n = pliron_ir_opt::inline_cost::lean_cost_ref(ctx, &st, scan, &[], &pure, &[]).n;
            assert_eq!((raw, lean_n), (705, 105));
        }
        let mut adj = None;
        with_specref_for_test(specref, || {
            with_specref_lean_for_test(lean, || {
                run(
                    ctx,
                    &mut st,
                    Mode {
                        small: false,
                        small_limit: 50,
                        hot: 1,
                    },
                    None,
                    false,
                    None,
                    &mut adj,
                );
            })
        });
        ["call_const", "call_branch", "call_var", "call_join", "call_warm", "call_twice"].map(|sym| {
            blocks(ctx, st.funcs[sym].op)
                .into_iter()
                .flat_map(|b| ops(ctx, b))
                .filter(|&o| {
                    Operation::get_op::<CallOp>(o, ctx)
                        .and_then(|c| c.get_attr_llvm_call_callee(ctx))
                        .is_some_and(|id| AsRef::<str>::as_ref(id.as_ref()).starts_with("scan"))
                })
                .count()
        })
    };

    let calls = [1, 1, 1, 1, 1, 2];
    assert_eq!(run_with(true, false), calls, "705 raw ops, and no dispatch for the constant to fold: a call");
    assert_eq!(run_with(false, true), calls, "the rule is part of `PLIRON_INLINE_SPECREF`");
    assert_eq!(
        run_with(true, true),
        [0, 0, 1, 1, 1, 0],
        "a constant set behind the pointer, straight ahead of the call or ahead of the branch that \
         guards it, inlines the leaf; a set that is unknown, or known on one of two paths into the \
         call's block, does not, nor does a callee that calls out on its warm path. Two sites in one \
         caller both go in: its growth budget (1,280) is charged 105 a site, not 705"
    );
}

/// proc-macro2's `literal_nocapture` tries `string(input)`, then
/// `byte_string(input)`, ...: each a large function that returns "no"
/// after looking at one byte. `PLIRON_FASTPATH` clones the blocks that run
/// before a callee does anything (here: spill a parameter, test the
/// length, load and test the first byte) in front of the call, and the
/// call stays behind them for the paths that leave those blocks. A callee
/// that writes through a parameter first has no such blocks.
#[test]
fn fastpath_clones_the_effect_free_prefix_of_a_fail_fast_callee() {
    use pliron::printable::Printable;
    use pliron_ir_opt::domcheck::Dom;
    use pliron_ir_opt::fastpath::{region_of, run, with_mode_for_test};
    use pliron_ir_opt::state::CallInfo;
    use pliron_llvm::ops::{CallIntrinsicOp, ReturnOp, StoreOp};

    const I64: &str = "builtin.integer i64";
    const FT: &str = "llvm.func <builtin.integer i64(llvm.ptr (0), builtin.integer i64) variadic = false>";
    const LT: &str = "llvm.func <llvm.void (builtin.integer i64, llvm.ptr (0)) variadic = false>";
    // The part behind the guard: over `PLIRON_FASTPATH_MIN` ops.
    let mut pad = format!("    w0 = llvm.add n2, n2 <{{nsw=false,nuw=false}}> : {I64};\n");
    for k in 1..320 {
        pad.push_str(&format!("    w{k} = llvm.add w{}, n2 <{{nsw=false,nuw=false}}> : {I64};\n", k - 1));
    }
    // `first`: what the callee does first in its entry block.
    let lexer = |name: &str, byte: u8, first: &str| {
        format!(
            r#"  llvm.func @{name}: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    zero = llvm.constant <builtin.integer <0: i64>> : {I64};
    one = llvm.constant <builtin.integer <1: i64>> : {I64};
    q = llvm.constant <builtin.integer <{byte}: i8>> : builtin.integer i8;
    slot = llvm.alloca [{I64} x one] : llvm.ptr (0);
    ls = llvm.call_intrinsic @"llvm.lifetime.start" (one, slot) : {LT};
{first}    llvm.store *slot <- n;
    empty = llvm.icmp n <EQ> zero : builtin.integer i1;
    llvm.cond_br if empty ^fail() else ^first()
  ^first():
    b = llvm.load p : builtin.integer i8;
    isq = llvm.icmp b <EQ> q : builtin.integer i1;
    llvm.cond_br if isq ^work() else ^fail()
  ^work():
    n2 = llvm.load slot : {I64};
{pad}    r = llvm.call @work (p, w319) : {FT};
    llvm.return r
  ^fail():
    llvm.return zero
  }};
"#
        )
    };
    // `digits`: a loop that ends on its first byte unless that is a digit.
    let looper = format!(
        r#"  llvm.func @lex_l: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    zero = llvm.constant <builtin.integer <0: i64>> : {I64};
    one = llvm.constant <builtin.integer <1: i64>> : {I64};
    q = llvm.constant <builtin.integer <48: i8>> : builtin.integer i8;
    llvm.br ^hdr(zero)
  ^hdr(i: {I64}):
    done = llvm.icmp i <EQ> n : builtin.integer i1;
    llvm.cond_br if done ^out(i) else ^body()
  ^body():
    b = llvm.load p : builtin.integer i8;
    isd = llvm.icmp b <EQ> q : builtin.integer i1;
    i2 = llvm.add i, one <{{nsw=false,nuw=false}}> : {I64};
    llvm.cond_br if isd ^hdr(i2) else ^out(i)
  ^out(k: {I64}):
    none = llvm.icmp k <EQ> zero : builtin.integer i1;
    llvm.cond_br if none ^fail() else ^work()
  ^work():
    n2 = llvm.add k, k <{{nsw=false,nuw=false}}> : {I64};
{pad}    r = llvm.call @work (p, w319) : {FT};
    llvm.return r
  ^fail():
    llvm.return zero
  }};
"#
    );
    // What inlining an `sret` helper leaves: the helper's body writes its
    // result through a block parameter, which is the outer function's own
    // slot on the one edge in (`lex_s`), or the outer function's parameter
    // (`lex_p`: the caller's memory).
    let through = |name: &str, target: &str| {
        format!(
            r#"  llvm.func @{name}: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    zero = llvm.constant <builtin.integer <0: i64>> : {I64};
    one = llvm.constant <builtin.integer <1: i64>> : {I64};
    slot = llvm.alloca [{I64} x one] : llvm.ptr (0);
    llvm.br ^inl({target})
  ^inl(out: llvm.ptr (0)):
    llvm.store *out <- n;
    empty = llvm.icmp n <EQ> zero : builtin.integer i1;
    llvm.cond_br if empty ^fail() else ^work()
  ^work():
    n2 = llvm.load slot : {I64};
{pad}    r = llvm.call @work (p, w319) : {FT};
    llvm.return r
  ^fail():
    llvm.return zero
  }};
"#
        )
    };
    let two = |name: &str, a: &str, b: &str| {
        format!(
            r#"  llvm.func @{name}: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    x = llvm.call @{a} (p, n) : {FT};
    y = llvm.call @{b} (p, n) : {FT};
    s = llvm.add x, y <{{nsw=false,nuw=false}}> : {I64};
    llvm.return s
  }};
"#
        )
    };
    let src = format!(
        r#"
builtin.module @m {{
^block_0_0():
  llvm.func @work: {FT} [];
{}{}{}{}{}{}{}{}{}{}{}{}{}{looper}{}{}{}{}{}  llvm.func @try2: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    zero = llvm.constant <builtin.integer <0: i64>> : {I64};
    x = llvm.call @lex_g (p, n) : {FT};
    hit = llvm.icmp x <NE> zero : builtin.integer i1;
    llvm.cond_br if hit ^done(x) else ^next()
  ^next():
    y = llvm.call @lex_h (p, n) : {FT};
    llvm.br ^done(y)
  ^done(v: {I64}):
    llvm.return v
  }};
  llvm.func @both: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    x = llvm.call @lex_i (p, n) : {FT};
    llvm.br ^next()
  ^next():
    y = llvm.call @lex_j (p, n) : {FT};
    s = llvm.add x, y <{{nsw=false,nuw=false}}> : {I64};
    llvm.return s
  }};
  llvm.func @fld: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    one = llvm.constant <builtin.integer <1: i64>> : {I64};
    q = llvm.gep <builtin.integer i8> (p, one)[OperandIdx(1)] : llvm.ptr (0);
    m = llvm.add n, one <{{nsw=false,nuw=false}}> : {I64};
    x = llvm.call @lex_c (p, n) : {FT};
    y = llvm.call @lex_d (q, m) : {FT};
    s = llvm.add x, y <{{nsw=false,nuw=false}}> : {I64};
    llvm.return s
  }};
  llvm.func @arms: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    zero = llvm.constant <builtin.integer <0: i64>> : {I64};
    one = llvm.constant <builtin.integer <1: i64>> : {I64};
    llvm.br ^hdr(zero)
  ^hdr(i: {I64}):
    odd = llvm.trunc i to builtin.integer i1;
    llvm.cond_br if odd ^a() else ^b()
  ^a():
    x = llvm.call @lex_e (p, n) : {FT};
    llvm.br ^latch(x)
  ^b():
    y = llvm.call @lex_f (p, n) : {FT};
    llvm.br ^latch(y)
  ^latch(v: {I64}):
    i2 = llvm.add i, one <{{nsw=false,nuw=false}}> : {I64};
    done = llvm.icmp i2 <EQ> n : builtin.integer i1;
    llvm.cond_br if done ^out() else ^hdr(i2)
  ^out():
    llvm.return v
  }};
  llvm.func @one: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    x = llvm.call @lex_a (p, n) : {FT};
    llvm.return x
  }};
  llvm.func @mk: {FT} [] {{
  ^entry(p: llvm.ptr (0), n: {I64}):
    one = llvm.constant <builtin.integer <1: i64>> : {I64};
    s = llvm.alloca [{I64} x one] : llvm.ptr (0);
    ls = llvm.call_intrinsic @"llvm.lifetime.start" (one, s) : {LT};
    llvm.store *s <- n;
    x = llvm.call @lex_c (p, n) : {FT};
    v = llvm.load s : {I64};
    le = llvm.call_intrinsic @"llvm.lifetime.end" (one, s) : {LT};
    y = llvm.call @lex_d (p, v) : {FT};
    r = llvm.add x, y <{{nsw=false,nuw=false}}> : {I64};
    llvm.return r
  }}
}}
"#,
        lexer("lex_a", 34, ""),
        lexer("lex_b", 98, ""),
        lexer("lex_c", 99, ""),
        lexer("lex_d", 100, ""),
        lexer("lex_e", 101, ""),
        lexer("lex_f", 102, ""),
        lexer("lex_g", 103, ""),
        lexer("lex_h", 104, ""),
        lexer("lex_i", 105, ""),
        lexer("lex_j", 106, ""),
        // Writes the caller's memory before it tests anything.
        lexer("lex_w", 39, "    llvm.store *p <- q;\n"),
        two("alt", "lex_a", "lex_b"),
        two("wr", "lex_w", "lex_w"),
        two("lp", "lex_l", "lex_l"),
        through("lex_s", "slot"),
        through("lex_p", "p"),
        two("sr", "lex_s", "lex_s"),
        two("pr", "lex_p", "lex_p"),
    );

    struct Shape {
        calls: Vec<String>,
        cond_brs: usize,
        loads: usize,
        returns: usize,
        stores: usize,
        entry_calls: usize,
        markers: Vec<String>,
        ir: String,
    }
    let run_case = |mode: u8| -> (usize, FxHashMap<&'static str, Shape>) {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &src).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym.clone(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    linkage: Linkage::Export,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: true,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 2,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        for fop in st.funcs.values().map(|fi| fi.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fop) {
                for op in ops(ctx, b) {
                    if Operation::is_op::<ConstantOp>(op, ctx) {
                        st.consts.insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(1));
                    }
                    if Operation::is_op::<AllocaOp>(op, ctx) {
                        st.allocas.insert(op.deref(ctx).get_result(ctx, 0), (8, 8));
                    }
                    if Operation::is_op::<CallIntrinsicOp>(op, ctx) {
                        let end = op.disp(ctx).to_string().contains("llvm.lifetime.end");
                        let name = if end { "llvm.lifetime.end" } else { "llvm.lifetime.start" };
                        st.intrinsics.insert(op, name.to_string());
                    }
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        let fn_ty = st.funcs[&callee_sym].ty;
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty,
                                exts: Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee_sym),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }
        if mode == 0 {
            // `lex_a`'s region: `entry` (8 ops), `first` (3), `fail` (1).
            // Without the slot, its marker and store, the constants and
            // the `return`, five are left: two tests, two branches and
            // the load of the byte. A region is taken whole or not at all.
            let (pure, f) = (Pure::new(), st.funcs["lex_a"].op);
            let size = |max: usize| region_of(ctx, &st, &pure, f, max).map(|r| (r.blocks.len(), r.ops, r.lean, r.exits));
            assert_eq!(size(96), Ok((3, 12, 5, 1)));
            assert_eq!(size(5), Ok((3, 12, 5, 1)));
            assert_eq!(size(4), Err("region too big"));
            // `lex_l`: all but `work`; the edge back to the loop's header
            // is cut.
            let r = region_of(ctx, &st, &pure, st.funcs["lex_l"].op, 96).ok().unwrap();
            assert_eq!((r.blocks.len(), r.cut.len(), r.exits), (5, 1, 2));
            assert_eq!(region_of(ctx, &st, &pure, st.funcs["lex_w"].op, 96).err(), Some("entry has effects"));
        }
        let n = with_mode_for_test(mode, || run(ctx, &mut st));
        let mut shapes = FxHashMap::default();
        for name in ["alt", "one", "wr", "mk", "lp", "sr", "pr", "fld", "arms", "try2", "both", "lex_a"] {
            let f = st.funcs[name].op;
            assert!(Dom::new(ctx, &st, f).is_some(), "definitions dominate uses in {name}:\n{}", f.disp(ctx));
            let bs = blocks(ctx, f);
            let all: Vec<_> = bs.iter().flat_map(|b| ops(ctx, *b)).collect();
            let callee_of = |o: &Ptr<Operation>| {
                Operation::get_op::<CallOp>(*o, ctx)
                    .and_then(|c| c.get_attr_llvm_call_callee(ctx).map(|id| AsRef::<str>::as_ref(id.as_ref()).to_string()))
            };
            for &o in &all {
                if callee_of(&o).is_some() {
                    assert!(st.calls.contains(o), "a call in {name} lost its CallInfo");
                }
                if Operation::is_op::<AllocaOp>(o, ctx) {
                    assert!(st.allocas.contains(o.deref(ctx).get_result(ctx, 0)), "an alloca in {name} is not registered");
                }
            }
            shapes.insert(
                name,
                Shape {
                    calls: all.iter().filter_map(callee_of).collect(),
                    cond_brs: all.iter().filter(|&&o| Operation::is_op::<CondBrOp>(o, ctx)).count(),
                    loads: all.iter().filter(|&&o| Operation::is_op::<LoadOp>(o, ctx)).count(),
                    returns: all.iter().filter(|&&o| Operation::is_op::<ReturnOp>(o, ctx)).count(),
                    stores: all.iter().filter(|&&o| Operation::is_op::<StoreOp>(o, ctx)).count(),
                    entry_calls: ops(ctx, bs[0]).iter().filter(|o| callee_of(o).is_some()).count(),
                    markers: all.iter().filter_map(|&o| st.intrinsics.get(o).cloned()).collect(),
                    ir: f.disp(ctx).to_string(),
                },
            );
        }
        (n, shapes)
    };
    let untouched = |s: &Shape, calls: &[&str]| {
        assert_eq!(s.calls, calls, "{}", s.ir);
        assert_eq!((s.cond_brs, s.loads, s.stores, s.entry_calls), (0, 0, 0, calls.len()), "{}", s.ir);
        assert!(s.markers.is_empty(), "{}", s.ir);
    };

    // Off: nothing changes.
    let (n, s) = run_case(0);
    assert_eq!(n, 0);
    untouched(&s["alt"], &["lex_a", "lex_b"]);
    untouched(&s["one"], &["lex_a"]);
    let callee_before = (s["lex_a"].cond_brs, s["lex_a"].loads, s["lex_a"].returns, s["lex_a"].markers.clone());
    assert_eq!(callee_before.3, ["llvm.lifetime.start"]);

    // `=1`: an alternation. `try2` calls `lex_h` only when `lex_g` found
    // nothing: same input, the first call's block dominates the second's,
    // and the function returns from the first without the second.
    let (n, s) = run_case(1);
    assert_eq!(n, 2, "both calls of `try2`:\n{}", s["try2"].ir);
    let try2 = &s["try2"];
    assert_eq!(try2.calls.len(), 2, "{}", try2.ir);
    assert_eq!(try2.entry_calls, 0, "no call runs before its guard:\n{}", try2.ir);
    // Its own test and two tests a clone.
    assert_eq!((try2.cond_brs, try2.loads, try2.stores), (5, 2, 2), "{}", try2.ir);
    // Not one: two calls in a row, in one block (`alt`) or in two
    // (`both`): the second always runs.
    untouched(&s["alt"], &["lex_a", "lex_b"]);
    assert_eq!((s["both"].calls.len(), s["both"].cond_brs, s["both"].loads), (2, 0, 0), "{}", s["both"].ir);
    assert_eq!(s["mk"].entry_calls, 2, "{}", s["mk"].ir);
    // `fld` passes its two callees different things (drop glue going from
    // field to field).
    untouched(&s["fld"], &["lex_c", "lex_d"]);
    untouched(&s["one"], &["lex_a"]);
    // The arms of a `match` take the same input, but one of them runs:
    // neither dominates the other.
    let arms = &s["arms"];
    assert_eq!(arms.calls, ["lex_e", "lex_f"], "{}", arms.ir);
    assert_eq!((arms.cond_brs, arms.loads, arms.stores), (2, 0, 0), "{}", arms.ir);

    // `=2`: a caller with two candidate sites.
    let (n, s) = run_case(2);
    assert_eq!(n, 16, "both calls of `alt`, `mk`, `lp`, `sr`, `fld`, `arms`, `try2` and `both`:\n{}", s["alt"].ir);
    assert_eq!(s["fld"].entry_calls, 0);
    let alt = &s["alt"];
    // Both calls are still there (the slow path), behind the clones of two
    // tests and one load of the first byte each; the slot spill came along
    // and the callee's `return`s became jumps.
    assert_eq!(alt.calls.len(), 2, "{}", alt.ir);
    assert!(alt.calls.contains(&"lex_a".to_string()) && alt.calls.contains(&"lex_b".to_string()));
    assert_eq!(alt.entry_calls, 0, "no call runs before its guard:\n{}", alt.ir);
    assert_eq!((alt.cond_brs, alt.loads, alt.stores, alt.returns), (4, 2, 2, 1), "{}", alt.ir);
    // The clones' slots carry no markers (live for the whole function).
    assert!(alt.markers.is_empty(), "{}", alt.ir);
    // A caller's own markers stay, the ones behind the call included: its
    // slot is still dead after `lifetime.end` and not before `start`.
    let mk = &s["mk"];
    assert_eq!(mk.markers, ["llvm.lifetime.start", "llvm.lifetime.end"], "{}", mk.ir);
    assert_eq!((mk.cond_brs, mk.loads, mk.stores, mk.entry_calls), (4, 3, 3, 0), "{}", mk.ir);
    untouched(&s["one"], &["lex_a"]);
    // A loop's clone is its first iteration: the header's test, the
    // byte's load and test, and the test behind the loop; the edge back
    // to the header goes to the call.
    let lp = &s["lp"];
    assert_eq!(lp.calls, ["lex_l", "lex_l"], "{}", lp.ir);
    assert_eq!((lp.cond_brs, lp.loads, lp.stores, lp.returns, lp.entry_calls), (6, 2, 0, 1, 0), "{}", lp.ir);
    // A store through a block parameter that can only be the callee's own
    // slot is a store to that slot; one that is the callee's parameter is
    // not.
    let sr = &s["sr"];
    assert_eq!((sr.calls.len(), sr.cond_brs, sr.stores, sr.entry_calls), (2, 2, 2, 0), "{}", sr.ir);
    untouched(&s["pr"], &["lex_p", "lex_p"]);
    // `lex_w` stores through its parameter first: running that twice is
    // not running it once.
    untouched(&s["wr"], &["lex_w", "lex_w"]);
    let la = &s["lex_a"];
    assert_eq!((la.cond_brs, la.loads, la.returns, la.markers.clone()), callee_before, "the callee is not changed");

    // `=3`: single sites too.
    let (n, s) = run_case(3);
    assert_eq!(n, 17);
    let one = &s["one"];
    assert_eq!(one.calls, ["lex_a"], "{}", one.ir);
    assert_eq!((one.cond_brs, one.loads, one.stores, one.returns, one.entry_calls), (2, 1, 1, 1, 0), "{}", one.ir);
    untouched(&s["wr"], &["lex_w", "lex_w"]);
}

/// `PLIRON_INLINE_LOOPENG_LEAF`: the single-caller rule does not merge two
/// looping bodies of over 500 ops into a frame of over 2,500 (miniz_oxide's
/// `compress_inner` taking its three engines). tiny-skia's lowp blend
/// stages are `p.r = f(..); p.g = f(..); p.b = f(..); p.a = f(..)` with a
/// closure per channel over `[u16; 16]`: lane loops and no call. The fourth
/// closure met the guard and stayed a call that takes four vectors by
/// reference. Under the knob a callee with no call at all is not an engine.
#[test]
fn inline_loopeng_leaf_exempts_a_call_free_looping_leaf_from_the_engine_guard() {
    use pliron_ir_opt::inline::{Mode, run, with_lean_for_test, with_loopeng_leaf_for_test};
    use pliron_ir_opt::state::CallInfo;

    const I64: &str = "builtin.integer i64";
    const I1: &str = "builtin.integer i1";
    const FT: &str =
        "llvm.func <builtin.integer i64(builtin.integer i64, builtin.integer i1) variadic = false>";
    // `n` chained adds on `x`, the last one named `{p}{n-1}`.
    let adds = |p: &str, n: usize| {
        let mut w = format!("    {p}0 = llvm.add x, x <{{nsw=false,nuw=false}}> : {I64};\n");
        for k in 1..n {
            w.push_str(&format!(
                "    {p}{k} = llvm.add {p}{}, x <{{nsw=false,nuw=false}}> : {I64};\n",
                k - 1
            ));
        }
        w
    };
    // `n` ops, then `tail` (a call or nothing), then a loop.
    let looping = |name: &str, n: usize, tail: &str| {
        format!(
            "  llvm.func @{name}: {FT} [] {{\n  ^entry(x: {I64}, c: {I1}):\n{body}{tail}    llvm.br ^hdr()\n  ^hdr():\n    llvm.cond_br if c ^hdr() else ^exit()\n  ^exit():\n    llvm.return a{last}\n  }};\n",
            body = adds("a", n),
            last = n - 1,
        )
    };
    let build_src = |callee_calls: bool| {
        let leaf_tail = if callee_calls {
            format!("    e = llvm.call @ext (x, c) : {FT};\n")
        } else {
            String::new()
        };
        let stage_tail = format!("    r = llvm.call @blend (x, c) : {FT};\n");
        format!(
            "\nbuiltin.module @m {{\n^block_0_0():\n  llvm.func @ext: {FT} [];\n{blend}{stage}}}\n",
            blend = looping("blend", 600, &leaf_tail),
            stage = looping("stage", 2200, &stage_tail).trim_end_matches(";\n").to_string() + "\n",
        )
    };

    // Calls left in `@stage`.
    let run_case = |knob: bool, callee_calls: bool| -> usize {
        let ctx = &mut Context::new();
        let ir = build_src(callee_calls);
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym.clone(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    // `@blend` is a private function with one call site.
                    linkage: if sym == "blend" { Linkage::Local } else { Linkage::Export },
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 2,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        for fop in st.funcs.values().map(|fi| fi.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fop) {
                for op in ops(ctx, b) {
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        let fn_ty = st.funcs[&callee_sym].ty;
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty,
                                exts: Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee_sym),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }
        let mut adj = None;
        with_lean_for_test(0, || {
            with_loopeng_leaf_for_test(knob, || {
                run(
                    ctx,
                    &mut st,
                    Mode {
                        small: false,
                        small_limit: 50,
                        hot: 1,
                    },
                    None,
                    false,
                    None,
                    &mut adj,
                );
            })
        });
        blocks(ctx, st.funcs["stage"].op)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| Operation::is_op::<CallOp>(o, ctx))
            .count()
    };

    assert_eq!(run_case(false, false), 1, "the guard keeps a 600-op looping callee out of a 2,200-op looping caller");
    assert_eq!(run_case(true, false), 0, "a callee with no call is leaf arithmetic, not an engine");
    // With a call of its own the callee is what the guard is for: its one
    // call to `@blend` stays (the count is `@stage`'s own calls).
    assert_eq!(run_case(true, true), 1, "an engine that calls out stays out of line under the knob");
    assert_eq!(run_case(false, true), 1);
}

/// `PLIRON_INLINE_ONCE_DEVIRT`: wasm's single-caller mode 3 keeps a callee
/// with a loop out of a caller with a loop, unless the site hands the
/// callee a constant vtable that feeds its indirect call (hashbrown's
/// `reserve_rehash` -> `rehash_in_place(&dyn Fn)`). The vtable reaches the
/// site through a block parameter, as it does once `reserve_rehash_inner`
/// is inlined in the same round.
#[test]
fn inline_once_devirt_takes_a_looping_callee_whose_vtable_is_constant_at_the_site() {
    use pliron_ir_opt::inline::{Mode, run, with_once_devirt_for_test};
    use pliron_ir_opt::state::CallInfo;

    const I64: &str = "builtin.integer i64";
    const I1: &str = "builtin.integer i1";
    const PTR: &str = "llvm.ptr (0)";
    let ft_hook = format!("llvm.func <{I64}({I64}) variadic = false>");
    let ft_rip = format!("llvm.func <{I64}({I64}, {PTR}, {I1}) variadic = false>");
    let ft_stage = format!("llvm.func <{I64}({I64}, {PTR}, {I1}) variadic = false>");
    let mut adds = format!("    a0 = llvm.add x, x <{{nsw=false,nuw=false}}> : {I64};\n");
    for k in 1..300 {
        adds.push_str(&format!(
            "    a{k} = llvm.add a{}, x <{{nsw=false,nuw=false}}> : {I64};\n",
            k - 1
        ));
    }
    // `vt_src`: how `@stage` gets the vtable; `in_loop`: the site is in
    // `@stage`'s loop.
    let build_src = |vt_src: &str, in_loop: bool| {
        let rip = format!(
            "  llvm.func @rip: {ft_rip} [] {{\n  ^entry(x: {I64}, vt: {PTR}, c: {I1}):\n    fp = llvm.load vt : {PTR};\n{adds}    r = llvm.call fp (a299) : {ft_hook};\n    llvm.br ^hdr()\n  ^hdr():\n    llvm.cond_br if c ^hdr() else ^exit()\n  ^exit():\n    llvm.return r\n  }};\n"
        );
        let vt = match vt_src {
            "const" => format!("    v = llvm.addressof @vtab : {PTR};\n"),
            _ => format!("    v = llvm.load p : {PTR};\n"),
        };
        let stage = if in_loop {
            format!(
                "  llvm.func @stage: {ft_stage} [] {{\n  ^entry(x: {I64}, p: {PTR}, c: {I1}):\n{vt}    llvm.br ^hdr(v)\n  ^hdr(w: {PTR}):\n    s = llvm.call @rip (x, w, c) : {ft_rip};\n    llvm.cond_br if c ^hdr(w) else ^exit()\n  ^exit():\n    llvm.return x\n  }}\n"
            )
        } else {
            format!(
                "  llvm.func @stage: {ft_stage} [] {{\n  ^entry(x: {I64}, p: {PTR}, c: {I1}):\n{vt}    llvm.br ^pre(v)\n  ^pre(w: {PTR}):\n    s = llvm.call @rip (x, w, c) : {ft_rip};\n    llvm.br ^hdr()\n  ^hdr():\n    llvm.cond_br if c ^hdr() else ^exit()\n  ^exit():\n    llvm.return s\n  }}\n"
            )
        };
        format!("\nbuiltin.module @m {{\n^block_0_0():\n{rip}{stage}}}\n")
    };

    // Direct calls of `@rip` left in `@stage`.
    let run_case = |knob: bool, vt_src: &str, in_loop: bool| -> usize {
        let ctx = &mut Context::new();
        let ir = build_src(vt_src, in_loop);
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let mut st = State::default();
        for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
            let Some(func) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = func.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym.clone(),
                FuncInfo {
                    op: fop,
                    ty: func.get_type(ctx).into(),
                    // `@rip` is a private function with one call site.
                    linkage: if sym == "rip" { Linkage::Local } else { Linkage::Export },
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 3,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        for fop in st.funcs.values().map(|fi| fi.op).collect::<Vec<_>>() {
            for b in blocks(ctx, fop) {
                for op in ops(ctx, b) {
                    if let Some(c) = Operation::get_op::<CallOp>(op, ctx)
                        && let Some(id) = c.get_attr_llvm_call_callee(ctx)
                    {
                        let callee_sym = AsRef::<str>::as_ref(id.as_ref()).to_string();
                        let fn_ty = st.funcs[&callee_sym].ty;
                        st.calls.insert(
                            op,
                            CallInfo {
                                fn_ty,
                                exts: Exts::default(),
                                foreign: false,
                                cc: None,
                                tail: false,
                                nocap: None,
                                sret_nocap: false,
                                arg_extent: None,
                                arg_noalias: None,
                                arg_byval_ro: None,
                                arg_ro: None,
                                bb: false,
                                callee: Some(callee_sym),
                                noret: false,
                            },
                        );
                    }
                }
            }
        }
        let mut adj = None;
        with_once_devirt_for_test(knob, || {
            // Wasm's small mode: `PLIRON_INLINE_ONCE_WASM=3` applies.
            run(
                ctx,
                &mut st,
                Mode {
                    small: true,
                    small_limit: 50,
                    hot: 1,
                },
                None,
                false,
                None,
                &mut adj,
            );
        });
        blocks(ctx, st.funcs["stage"].op)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| {
                Operation::get_op::<CallOp>(o, ctx)
                    .and_then(|c| c.get_attr_llvm_call_callee(ctx).map(|id| AsRef::<str>::as_ref(id.as_ref()) == "rip"))
                    .unwrap_or(false)
            })
            .count()
    };

    assert_eq!(run_case(false, "const", false), 1, "mode 3 keeps a looping callee out of a looping caller");
    assert_eq!(run_case(true, "const", false), 0, "a constant vtable at the site devirtualizes the callee: inline it");
    assert_eq!(run_case(true, "load", false), 1, "a vtable loaded from memory devirtualizes nothing");
    assert_eq!(run_case(true, "const", true), 1, "a site inside the caller's loop stays a call");
}
