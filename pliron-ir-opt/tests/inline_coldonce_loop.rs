//! `PLIRON_INLINE_COLDONCE_LOOP=1`: a `#[cold]` single-caller callee
//! containing a loop does not get the free single-site inline into a
//! non-`#[cold]` caller, while loop-free `#[cold]` shims, `#[cold]`
//! callers, and `#[inline]`-hinted cold callees keep single-site inlining.

use cranelift_module::Linkage;
use pliron::builtin::op_interfaces::{CallOpCallable, CallOpInterface, SymbolOpInterface};
use pliron::builtin::ops::ModuleOp;
use pliron::context::{Context, Ptr};
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron_ir_opt::inline::{self, Mode, blocks, ops};
use pliron_ir_opt::state::{CallInfo, Exts, FuncInfo, State};
use pliron_llvm::ops::{CallOp, FuncOp};

fn build_module() -> String {
    // Give each cold callee enough ops (> limit / COLD_W = 160) so the
    // score path rejects it and only the `free` single-caller rule decides.
    let mut pad = String::new();
    for i in 0..175 {
        let prev = if i == 0 {
            "x".to_string()
        } else {
            format!("t{i}")
        };
        let next = format!("t{}", i + 1);
        pad.push_str(&format!(
            "    {next} = llvm.add {prev}, k1 <{{nsw=false,nuw=false}}>: builtin.integer i64;\n"
        ));
    }
    format!(
        r#"
builtin.module @m {{
^block_0_0():
  llvm.func @cold_loop: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    k0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    k1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    llvm.br ^hdr(n)
  ^hdr(x: builtin.integer i64):
{pad}
    c = llvm.icmp t175 <EQ> k0 : builtin.integer i1;
    llvm.cond_br if c ^exit() else ^hdr(t175)
  ^exit():
    llvm.return t175
  }};

  llvm.func @cold_noloop: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(x: builtin.integer i64):
    k1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
{pad}
    llvm.return t175
  }};

  llvm.func @cold_loop_for_cold_caller: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    k0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    k1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    llvm.br ^hdr(n)
  ^hdr(x: builtin.integer i64):
{pad}
    c = llvm.icmp t175 <EQ> k0 : builtin.integer i1;
    llvm.cond_br if c ^exit() else ^hdr(t175)
  ^exit():
    llvm.return t175
  }};

  llvm.func @cold_hint_loop: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    k0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    k1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    llvm.br ^hdr(n)
  ^hdr(x: builtin.integer i64):
{pad}
    c = llvm.icmp t175 <EQ> k0 : builtin.integer i1;
    llvm.cond_br if c ^exit() else ^hdr(t175)
  ^exit():
    llvm.return t175
  }};

  llvm.func @hot_wrapper_loop: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    r = llvm.call @cold_loop (n) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.return r
  }};

  llvm.func @hot_wrapper_noloop: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    r = llvm.call @cold_noloop (n) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.return r
  }};

  llvm.func @cold_caller: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    r = llvm.call @cold_loop_for_cold_caller (n) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.return r
  }};

  llvm.func @hot_wrapper_hint: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    r = llvm.call @cold_hint_loop (n) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.return r
  }}
}}
"#
    )
}

fn setup(ctx: &mut Context) -> (State, Ptr<Operation>) {
    let src = build_module();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &src).expect("parse");
    let mop = Operation::get_op::<ModuleOp>(m, ctx)
        .unwrap()
        .get_operation();
    let mut st = State::default();
    for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
        let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else {
            continue;
        };
        let sym = f.get_symbol_name(ctx).to_string();
        st.ident_to_sym.insert(sym.clone(), sym.clone());
        let cold = sym.starts_with("cold_");
        let inline_hint = sym == "cold_hint_loop";
        let linkage = if sym.starts_with("hot_") || sym == "cold_caller" {
            Linkage::Export
        } else {
            Linkage::Local
        };
        st.funcs.insert(
            sym.clone(),
            FuncInfo {
                op: fop,
                ty: f.get_type(ctx).into(),
                linkage,
                exts: Exts::default(),
                no_inline: false,
                always_inline: false,
                inline_hint,
                cold,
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
    }
    let fn_tys: Vec<(String, _)> = st
        .funcs
        .iter()
        .map(|(k, v)| (k.clone(), v.ty))
        .collect();
    let fn_ty_map: std::collections::HashMap<_, _> = fn_tys.into_iter().collect();
    for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
        if !Operation::is_op::<FuncOp>(fop, ctx) {
            continue;
        }
        for b in blocks(ctx, fop) {
            for op in ops(ctx, b) {
                if let Some(call) = Operation::get_op::<CallOp>(op, ctx) {
                    let CallOpCallable::Direct(sym_ref) = call.callee(ctx) else {
                        panic!("expected direct callee");
                    };
                    let callee = sym_ref.to_string();
                    let fn_ty = fn_ty_map[&callee];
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
                            callee: Some(callee),
                            noret: false,
                        },
                    );
                }
            }
        }
    }
    (st, mop)
}

fn has_call(ctx: &Context, st: &State, fn_name: &str) -> bool {
    let fop = st.funcs[fn_name].op;
    blocks(ctx, fop)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .any(|op| Operation::is_op::<CallOp>(op, ctx))
}

#[test]
fn cold_looping_callee_not_free_inlined_into_hot_caller() {
    if std::env::var_os("PLIRON_INLINE_COLDONCE_LOOP").is_none() {
        unsafe { std::env::set_var("PLIRON_INLINE_COLDONCE_LOOP", "1") };
    }
    // Isolate `COLDONCE_LOOP` from the broader `COLDONCE_HOT` default so this
    // test continues to verify the loop/non-loop distinction directly.
    if std::env::var_os("PLIRON_INLINE_COLDONCE_HOT").is_none() {
        unsafe { std::env::set_var("PLIRON_INLINE_COLDONCE_HOT", "0") };
    }
    let ctx = &mut Context::new();
    let (mut st, _mop) = setup(ctx);
    let mut adj = None;
    inline::run(
        ctx,
        &mut st,
        Mode {
            small: false,
            small_limit: 512,
            hot: 3,
        },
        None,
        false,
        None,
        &mut adj,
    );
    // Hot wrapper must NOT absorb the #[cold] looping single-caller callee.
    assert!(
        has_call(ctx, &st, "hot_wrapper_loop"),
        "#[cold] looping callee should stay out of line from hot caller"
    );
    // Loop-free #[cold] shim still free-inlines into hot caller.
    assert!(
        !has_call(ctx, &st, "hot_wrapper_noloop"),
        "loop-free #[cold] callee should still free-inline"
    );
    // #[cold] looping callee still free-inlines into a #[cold] caller.
    assert!(
        !has_call(ctx, &st, "cold_caller"),
        "#[cold] looping callee should still free-inline into #[cold] caller"
    );
    // #[cold] #[inline] looping callee still respects inline hint.
    assert!(
        !has_call(ctx, &st, "hot_wrapper_hint"),
        "#[inline]-hinted #[cold] looping callee should still free-inline"
    );
}
