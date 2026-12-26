//! Regression test for `PLIRON_INLINE_LOOPENG_WARMLEAF`: a single-caller
//! non-EH looping callee whose only calls are cold panic/bounds checks
//! (`ci.nwarm == 0 && !ci.eh`, e.g. `sha512::rounds_0_63_avx2`) passes the
//! `loopeng` guard when `PLIRON_INLINE_LOOPENG_WARMLEAF=1` and stays out of
//! line when `=0`, while a callee with a warm call stays out of line in both.

use cranelift_module::Linkage;
use pliron::builtin::op_interfaces::SymbolOpInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::context::Context;
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron_ir_opt::inline::{
    Mode, blocks, ops, run, with_lean_for_test, with_loopeng_leaf_for_test,
    with_loopeng_warmleaf_for_test,
};
use pliron_ir_opt::state::{CallInfo, Exts, FuncInfo, State};
use pliron_llvm::ops::{CallOp, FuncOp};

#[test]
fn loopeng_warmleaf_inlines_cold_only_leaf_loop() {
    const I64: &str = "builtin.integer i64";
    const I1: &str = "builtin.integer i1";
    const FT: &str =
        "llvm.func <builtin.integer i64(builtin.integer i64, builtin.integer i1) variadic = false>";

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

    let build_src = |warm_call: bool| {
        let body_blend = adds("a", 600);
        let blend = if warm_call {
            format!(
                "  llvm.func @blend: {FT} [] {{\n  ^entry(x: {I64}, c: {I1}):\n{body_blend}    e = llvm.call @ext (x, c) : {FT};\n    llvm.br ^hdr()\n  ^hdr():\n    llvm.cond_br if c ^hdr() else ^exit()\n  ^exit():\n    llvm.return a599\n  }};\n"
            )
        } else {
            // Cold panic call in a dead/cold unreachable-terminated block: `ncalls == 1`, `nwarm == 0`.
            format!(
                "  llvm.func @blend: {FT} [] {{\n  ^entry(x: {I64}, c: {I1}):\n{body_blend}    llvm.cond_br if c ^hdr() else ^cold()\n  ^cold():\n    e = llvm.call @panic_bounds (x, c) : {FT};\n    llvm.unreachable\n  ^hdr():\n    llvm.cond_br if c ^hdr() else ^exit()\n  ^exit():\n    llvm.return a599\n  }};\n"
            )
        };
        let body_stage = adds("s", 2200);
        let stage = format!(
            "  llvm.func @stage: {FT} [] {{\n  ^entry(x: {I64}, c: {I1}):\n{body_stage}    r = llvm.call @blend (x, c) : {FT};\n    llvm.br ^hdr()\n  ^hdr():\n    llvm.cond_br if c ^hdr() else ^exit()\n  ^exit():\n    llvm.return r\n  }}\n"
        );
        format!(
            "\nbuiltin.module @m {{\n^block_0_0():\n  llvm.func @ext: {FT} [];\n  llvm.func @panic_bounds: {FT} [];\n{blend}{stage}}}\n"
        )
    };

    let run_case = |warmleaf: bool, warm_call: bool| -> usize {
        let ctx = &mut Context::new();
        let ir = build_src(warm_call);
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
                    linkage: if sym == "blend" { Linkage::Local } else { Linkage::Export },
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: sym == "panic_bounds",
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
                        let noret = callee_sym == "panic_bounds";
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
                                noret,
                            },
                        );
                    }
                }
            }
        }
        let mut adj = None;
        with_lean_for_test(0, || {
            with_loopeng_leaf_for_test(true, || {
                with_loopeng_warmleaf_for_test(warmleaf, || {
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
            })
        });
        // Count remaining calls to `@blend` inside `@stage`.
        blocks(ctx, st.funcs["stage"].op)
            .into_iter()
            .flat_map(|b| ops(ctx, b))
            .filter(|&o| {
                Operation::get_op::<CallOp>(o, ctx)
                    .and_then(|c| c.get_attr_llvm_call_callee(ctx))
                    .is_some_and(|id| AsRef::<str>::as_ref(id.as_ref()) == "blend")
            })
            .count()
    };

    assert_eq!(
        run_case(false, false),
        1,
        "without PLIRON_INLINE_LOOPENG_WARMLEAF, cold panic call keeps @blend out of line"
    );
    assert_eq!(
        run_case(true, false),
        0,
        "with PLIRON_INLINE_LOOPENG_WARMLEAF, cold-only @blend inlines into @stage"
    );
    assert_eq!(
        run_case(true, true),
        1,
        "a callee with a warm call must stay out of line even with PLIRON_INLINE_LOOPENG_WARMLEAF"
    );
}
