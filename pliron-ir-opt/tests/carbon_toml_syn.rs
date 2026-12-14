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

