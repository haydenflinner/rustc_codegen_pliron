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
use pliron_llvm::ops::{AllocaOp, CallOp, FuncOp, GetElementPtrOp, LoadOp};
use pliron_llvm::types::{ArrayType, PointerType, StructLayout, StructType};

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


