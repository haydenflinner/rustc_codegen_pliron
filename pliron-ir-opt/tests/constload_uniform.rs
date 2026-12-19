//! `PLIRON_CONSTLOAD_UNIFORM=1` folds a non-volatile `i8` load from an
//! `inbounds` (possibly dynamic) GEP rooted at an immutable, non-reloc
//! global whose bytes are all identical (e.g. `core::fmt`'s 64-byte `ZEROES`).
//! Non-`inbounds` GEPs, volatile loads, mixed-byte globals, and mutable
//! globals must NOT fold.

use cranelift_module::Linkage;
use pliron::builtin::op_interfaces::SymbolOpInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{IntegerType, Signedness};
use pliron::context::Context;
use pliron::irfmt::parsers::spaced;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron::printable::Printable;
use pliron_ir_opt::constload::{ImageCache, run_fn};
use pliron_ir_opt::sroa::mk_const;
use pliron_ir_opt::state::{ConstVal, Exts, FuncInfo, GlobalInfo, State};
use pliron_llvm::ops::{FuncOp, GetElementPtrOp, LoadOp};
use pliron_llvm::types::{ArrayType, PointerType};

const SRC: &str = r#"
builtin.module @m {
^block_0_0():
  llvm.func @fold_inbounds_uniform: llvm.func <builtin.integer i8(llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(base: llvm.ptr (0), idx: builtin.integer i64):
    p = llvm.gep <builtin.integer i8> (base, idx)[OperandIdx(1)] : llvm.ptr (0);
    v = llvm.load p : builtin.integer i8;
    llvm.return v
  };
  llvm.func @skip_no_inbounds: llvm.func <builtin.integer i8(llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(base: llvm.ptr (0), idx: builtin.integer i64):
    p = llvm.gep <builtin.integer i8> (base, idx)[OperandIdx(1)] : llvm.ptr (0);
    v = llvm.load p : builtin.integer i8;
    llvm.return v
  };
  llvm.func @skip_volatile: llvm.func <builtin.integer i8(llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(base: llvm.ptr (0), idx: builtin.integer i64):
    p = llvm.gep <builtin.integer i8> (base, idx)[OperandIdx(1)] : llvm.ptr (0);
    v = llvm.load p : builtin.integer i8;
    llvm.return v
  };
  llvm.func @skip_mixed: llvm.func <builtin.integer i8(llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(base: llvm.ptr (0), idx: builtin.integer i64):
    p = llvm.gep <builtin.integer i8> (base, idx)[OperandIdx(1)] : llvm.ptr (0);
    v = llvm.load p : builtin.integer i8;
    llvm.return v
  };
  llvm.func @skip_mutable: llvm.func <builtin.integer i8(llvm.ptr (0), builtin.integer i64) variadic = false> [] {
  ^entry(base: llvm.ptr (0), idx: builtin.integer i64):
    p = llvm.gep <builtin.integer i8> (base, idx)[OperandIdx(1)] : llvm.ptr (0);
    v = llvm.load p : builtin.integer i8;
    llvm.return v
  }
}
"#;

fn setup(ctx: &mut Context) -> State {
    let m_op = parse_from_str(spaced(Operation::top_level_parser()), ctx, SRC).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m_op, ctx)
        .expect("module")
        .get_operation();
    let mut st = State::default();
    let ptr = PointerType::get(ctx, 0).into();
    let i8t = IntegerType::get(ctx, 8, Signedness::Signless).into();
    let arr8 = ArrayType::get(ctx, i8t, 8).into();

    let g_unif = mk_const(ctx, &mut st, arr8, ConstVal::Bytes(vec![b'0'; 8]));
    let g_mix = mk_const(
        ctx,
        &mut st,
        arr8,
        ConstVal::Bytes(b"00000001".to_vec()),
    );
    for (name, init, mutable) in [
        ("zeroes", g_unif, false),
        ("mixed", g_mix, false),
        ("mut_zeroes", g_unif, true),
    ] {
        st.globals.insert(
            name.to_string(),
            GlobalInfo {
                ty: arr8,
                init: Some(init),
                align: 1,
                mutable,
                tls: false,
                linkage: Linkage::Local,
                used: false,
                section: None,
            },
        );
    }

    let syms = [
        ("fold_inbounds_uniform", "zeroes", true, false),
        ("skip_no_inbounds", "zeroes", false, false),
        ("skip_volatile", "zeroes", true, true),
        ("skip_mixed", "mixed", true, false),
        ("skip_mutable", "mut_zeroes", true, false),
    ];
    let ops: Vec<_> = pliron_ir_opt::inline::blocks(ctx, m)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
        .collect();
    for op in ops {
        let Some(f) = Operation::get_op::<FuncOp>(op, ctx) else {
            continue;
        };
        let name = f.get_symbol_name(ctx).to_string();
        let &(_, sym, inbounds, volatile) = syms.iter().find(|s| s.0 == name).unwrap();
        let block = f.get_entry_block(ctx).unwrap();
        let base_arg = block.deref(ctx).get_argument(ctx, 0);
        let sym_c = mk_const(
            ctx,
            &mut st,
            ptr,
            ConstVal::Sym {
                sym: sym.to_string(),
                off: 0,
            },
        );
        base_arg.replace_all_uses_with(ctx, &sym_c);
        let insts: Vec<_> = block.deref(ctx).iter(ctx).collect();
        for inst in insts {
            if Operation::is_op::<GetElementPtrOp>(inst, ctx) && inbounds {
                st.inbounds.insert(inst);
            }
            if Operation::is_op::<LoadOp>(inst, ctx) && volatile {
                st.volatile.insert(inst);
            }
        }
        st.funcs.insert(
            name,
            FuncInfo {
                op,
                ty: f.get_type(ctx).into(),
                exts: Exts::default(),
                linkage: Linkage::Export,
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
    st
}

#[test]
fn constload_uniform_byte_load() {
    if std::env::var_os("PLIRON_CONSTLOAD_UNIFORM").is_none() {
        // SAFETY: unit test binary owns the single process env before cfg init.
        unsafe { std::env::set_var("PLIRON_CONSTLOAD_UNIFORM", "1") };
    }
    let mut ctx = Context::new();
    let mut st = setup(&mut ctx);
    let mut images = ImageCache::default();
    let names: Vec<String> = st.funcs.keys().cloned().collect();
    let mut counts = std::collections::BTreeMap::new();
    for name in names {
        let fop = st.funcs[&name].op;
        let n = run_fn(&mut ctx, &mut st, fop, &mut images);
        counts.insert(name, n);
    }
    let disp = st.funcs["fold_inbounds_uniform"].op.disp(&ctx).to_string();
    assert_eq!(counts["fold_inbounds_uniform"], 1, "expected fold:\n{disp}");
    assert!(
        !disp.contains("llvm.load"),
        "load should be erased:\n{disp}"
    );
    assert_eq!(counts["skip_no_inbounds"], 0, "must not fold non-inbounds");
    assert_eq!(counts["skip_volatile"], 0, "must not fold volatile");
    assert_eq!(counts["skip_mixed"], 0, "must not fold mixed-byte global");
    assert_eq!(counts["skip_mutable"], 0, "must not fold mutable global");
}
