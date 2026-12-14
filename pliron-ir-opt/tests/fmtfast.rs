//! `fmtfast` rewrites the two single-write `core::fmt::write` shapes the
//! backend can prove from rustc's byte-encoded format templates:
//!
//! - the odd low-bit `Arguments` encoding is one static `write_str`;
//! - template bytes `C0 00` are one default-formatting placeholder, and a
//!   placeholder whose formatter is `<&str as Display>::fmt` is one
//!   `write_str` of the captured string.
//!
//! Anything less certain (a two-placeholder template, another formatter, a
//! mutable vtable, or argument memory without one dominating initializer)
//! must keep the original call.

use cranelift_module::Linkage;
use pliron::builtin::op_interfaces::SymbolOpInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{IntegerType, Signedness};
use pliron::context::{Context, Ptr};
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron::printable::Printable;
use pliron_ir_opt::constload::ImageCache;
use pliron_ir_opt::fmtfast;
use pliron_ir_opt::sroa::mk_const;
use pliron_ir_opt::state::{ConstVal, Exts, FuncInfo, GlobalInfo, State};
use pliron_llvm::ops::FuncOp;
use pliron_llvm::types::{ArrayType, PointerType};

const SRC: &str = r#"
builtin.module @m {
^block_0_0():
  llvm.func @x4core3fmt5write: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false> [];
  llvm.func @xwrite_str: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(out: llvm.ptr (0), data: llvm.ptr (0), len: builtin.integer i64):
    z = llvm.constant <builtin.integer <0: i1>> : builtin.integer i1;
    llvm.return z
  };
  llvm.func @caller_static: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false> [] {
  ^entry(out: llvm.ptr (0), vt: llvm.ptr (0), templ: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    shl = llvm.shl one, one <{nsw=false,nuw=false}>: builtin.integer i64;
    bits = llvm.or shl, one : builtin.integer i64;
    args = llvm.inttoptr bits to llvm.ptr (0);
    r = llvm.call @x4core3fmt5write (out, vt, templ, args) : llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    llvm.return r
  };
  llvm.func @caller_str: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), builtin.integer i64, llvm.ptr (0)) variadic = false> [] {
  ^entry(out: llvm.ptr (0), vt: llvm.ptr (0), templ: llvm.ptr (0), sp: llvm.ptr (0), sl: builtin.integer i64, fmt: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    obj = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    objl = llvm.gep <builtin.integer i8> (obj, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *obj <- sp [align : 8];
    llvm.store *objl <- sl [align : 8];
    rt = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    rtl = llvm.gep <builtin.integer i8> (rt, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *rt <- obj [align : 8];
    llvm.store *rtl <- fmt [align : 8];
    pi = llvm.ptrtoint rt to builtin.integer i64;
    low = llvm.and pi, one : builtin.integer i64;
    isodd = llvm.icmp low <EQ> one : builtin.integer i1;
    llvm.cond_br if isodd ^dead() else ^live()
  ^dead():
    sh = llvm.lshr pi, one : builtin.integer i64;
    scratch = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *scratch <- sh [align : 8];
    llvm.br ^cont()
  ^live():
    llvm.br ^cont()
  ^cont():
    r = llvm.call @x4core3fmt5write (out, vt, templ, rt) : llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    llvm.return r
  };
  llvm.func @caller_live_leak: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), builtin.integer i64, llvm.ptr (0)) variadic = false> [] {
  ^entry(out: llvm.ptr (0), vt: llvm.ptr (0), templ: llvm.ptr (0), sp: llvm.ptr (0), sl: builtin.integer i64, fmt: llvm.ptr (0)):
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    obj = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    objl = llvm.gep <builtin.integer i8> (obj, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *obj <- sp [align : 8];
    llvm.store *objl <- sl [align : 8];
    rt = llvm.alloca [llvm.array [16 x builtin.integer i8] x one] : llvm.ptr (0);
    rtl = llvm.gep <builtin.integer i8> (rt, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *rt <- obj [align : 8];
    llvm.store *rtl <- fmt [align : 8];
    pi = llvm.ptrtoint rt to builtin.integer i64;
    low = llvm.and pi, one : builtin.integer i64;
    isodd = llvm.icmp low <EQ> one : builtin.integer i1;
    llvm.cond_br if isodd ^dead() else ^live()
  ^dead():
    llvm.br ^cont()
  ^live():
    sh = llvm.lshr pi, one : builtin.integer i64;
    scratch = llvm.alloca [llvm.array [8 x builtin.integer i8] x one] : llvm.ptr (0);
    llvm.store *scratch <- sh [align : 8];
    llvm.br ^cont()
  ^cont():
    r = llvm.call @x4core3fmt5write (out, vt, templ, rt) : llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0)) variadic = false>;
    llvm.return r
  };
  llvm.func @caller_pair: llvm.func <builtin.integer i1(llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), llvm.ptr (0), builtin.integer i64, llvm.ptr (0)) variadic = false> [] {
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
  }
}
"#;

fn populate(ctx: &Context, m: Ptr<Operation>) -> State {
    let mut st = State::default();
    for fop in pliron_ir_opt::inline::blocks(ctx, m)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
    {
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
    st
}

fn seed_globals(ctx: &mut Context, st: &mut State) {
    let ptr = PointerType::get(ctx, 0).into();
    let zero = mk_const(ctx, st, ptr, ConstVal::Zero);
    let ws = mk_const(
        ctx,
        st,
        ptr,
        ConstVal::Sym {
            sym: "xwrite_str".to_string(),
            off: 0,
        },
    );
    let vtty = ArrayType::get(ctx, ptr, 4).into();
    let vt = mk_const(ctx, st, vtty, ConstVal::Agg(vec![zero, zero, zero, ws]));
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
    let tty = ArrayType::get(ctx, i8t, 2).into();
    let templ = mk_const(ctx, st, tty, ConstVal::Bytes(vec![0xC0, 0]));
    st.globals.insert(
        "templglob".to_string(),
        GlobalInfo {
            ty: tty,
            init: Some(templ),
            align: 1,
            mutable: false,
            tls: false,
            linkage: Linkage::Local,
            used: false,
            section: None,
        },
    );
}

fn seed_pair_template(ctx: &mut Context, st: &mut State) {
    let i8t = IntegerType::get(ctx, 8, Signedness::Signless).into();
    let tty = ArrayType::get(ctx, i8t, 3).into();
    let templ = mk_const(ctx, st, tty, ConstVal::Bytes(vec![0xC0, 0xC0, 0]));
    st.globals.insert(
        "templpairglob".to_string(),
        GlobalInfo {
            ty: tty,
            init: Some(templ),
            align: 1,
            mutable: false,
            tls: false,
            linkage: Linkage::Local,
            used: false,
            section: None,
        },
    );
}

fn sym_ptr(sym: &str) -> ConstVal {
    ConstVal::Sym {
        sym: sym.to_string(),
        off: 0,
    }
}

// r[verify iropt.fmtfast]
#[test]
fn single_write_fmt_calls_become_write_str() {
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, SRC).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx)
        .unwrap()
        .get_operation();
    let mut st = populate(ctx, m);
    seed_globals(ctx, &mut st);
    seed_pair_template(ctx, &mut st);

    for (fname, args) in [
        ("caller_static", 3),
        ("caller_str", 6),
        ("caller_pair", 6),
        ("caller_live_leak", 6),
    ] {
        let fop = st.funcs[fname].op;
        let entry = pliron_ir_opt::inline::blocks(ctx, fop)[0];
        let arg = |i| entry.deref(ctx).get_argument(ctx, i);
        st.consts.insert(arg(1), sym_ptr("vtglob"));
        st.consts.insert(arg(2), sym_ptr("templglob"));
        let _ = args;
    }
    for fname in ["caller_str", "caller_pair", "caller_live_leak"] {
        let fop = st.funcs[fname].op;
        let entry = pliron_ir_opt::inline::blocks(ctx, fop)[0];
        st.consts.insert(
            entry.deref(ctx).get_argument(ctx, 5),
            sym_ptr("x4core3fmtReNtB6_7Display3fmt"),
        );
    }
    let fop = st.funcs["caller_pair"].op;
    let entry = pliron_ir_opt::inline::blocks(ctx, fop)[0];
    st.consts.insert(
        entry.deref(ctx).get_argument(ctx, 2),
        sym_ptr("templpairglob"),
    );

    let mut images = ImageCache::default();
    let n = fmtfast::run(ctx, &mut st, &mut images);
    assert_eq!(
        n,
        3,
        "all single-write shapes and the infallible pair must rewrite\nstatic:\n{}\ndynamic:\n{}",
        st.funcs["caller_static"].op.disp(ctx),
        st.funcs["caller_str"].op.disp(ctx)
    );
    for fname in ["caller_static", "caller_str", "caller_pair"] {
        let text = st.funcs[fname].op.disp(ctx).to_string();
        assert!(
            !text.contains("llvm.call @x4core3fmt5write"),
            "{fname} kept core::fmt::write:\n{text}"
        );
        assert!(
            text.contains("llvm.call @xwrite_str"),
            "{fname} did not call write_str:\n{text}"
        );
    }
    let dynamic = st.funcs["caller_str"].op.disp(ctx).to_string();
    assert_eq!(
        dynamic.matches("llvm.call @xwrite_str").count(),
        1,
        "one write for one placeholder:\n{dynamic}"
    );
    assert_eq!(
        dynamic.matches("llvm.load").count(),
        2,
        "the captured &str pair is loaded once:\n{dynamic}"
    );
    let pair = st.funcs["caller_pair"].op.disp(ctx).to_string();
    assert_eq!(
        pair.matches("llvm.call @xwrite_str").count(),
        2,
        "two adjacent default placeholders become two writes:\n{pair}"
    );
    assert_eq!(
        pair.matches("llvm.load").count(),
        4,
        "each captured &str pair is loaded once:\n{pair}"
    );
    let leak = st.funcs["caller_live_leak"].op.disp(ctx).to_string();
    assert!(
        leak.contains("llvm.call @x4core3fmt5write"),
        "a live-path ptrtoint leak must keep core::fmt::write:\n{leak}"
    );
}

// r[verify iropt.fmtfast]
#[test]
fn unproven_formatter_keeps_core_fmt_write() {
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, SRC).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx)
        .unwrap()
        .get_operation();
    let mut st = populate(ctx, m);
    seed_globals(ctx, &mut st);
    let fop = st.funcs["caller_str"].op;
    let entry = pliron_ir_opt::inline::blocks(ctx, fop)[0];
    st.consts
        .insert(entry.deref(ctx).get_argument(ctx, 1), sym_ptr("vtglob"));
    st.consts
        .insert(entry.deref(ctx).get_argument(ctx, 2), sym_ptr("templglob"));
    st.consts.insert(
        entry.deref(ctx).get_argument(ctx, 5),
        sym_ptr("some_other_formatter"),
    );
    let mut images = ImageCache::default();
    assert_eq!(fmtfast::run(ctx, &mut st, &mut images), 0);
    let text = fop.disp(ctx).to_string();
    assert!(
        text.contains("llvm.call @x4core3fmt5write"),
        "unproven formatter was rewritten:\n{text}"
    );
}
