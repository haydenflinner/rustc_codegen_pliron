//! `PLIRON_BAND_NEGBOOL`: fold `x & -cond` (where `cond` is an `icmp`) into
//! `select(cond, x, 0)`, turning `cmp; cset; neg; and` into `cmp/tst; csel`
//! without disturbing `PLIRON_XORSEL`.

use cranelift_codegen::Context;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};

fn optimize(clif: &str) -> Function {
    if std::env::var_os("PLIRON_BAND_NEGBOOL").is_none() {
        // SAFETY: `PLIRON_BAND_NEGBOOL=0` overrides this to verify the test
        // fails without the transform.
        unsafe { std::env::set_var("PLIRON_BAND_NEGBOOL", "1"); }
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(flags)
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut cranelift_codegen::control::ControlPlane::default())
        .unwrap();
    ctx.func
}

fn has_op(f: &Function, op: Opcode) -> bool {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .any(|i| f.dfg.insts[i].opcode() == op)
}

#[test]
fn folds_band_neg_uextend_icmp_both_orders() {
    let clif_r = "
function %mask_r(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = band v1, v2
    v4 = iconst.i64 0
    v5 = icmp ne v3, v4
    v6 = uextend.i64 v5
    v7 = ineg v6
    v8 = band v0, v7
    return v8
}";
    let f = optimize(clif_r);
    assert!(has_op(&f, Opcode::Select), "{f}");
    assert!(!has_op(&f, Opcode::Ineg), "{f}");

    let clif_l = "
function %mask_l(i32, i32, i32) -> i32 {
block0(v0: i32, v1: i32, v2: i32):
    v3 = icmp slt v1, v2
    v4 = uextend.i32 v3
    v5 = ineg v4
    v6 = band v5, v0
    return v6
}";
    let f = optimize(clif_l);
    assert!(has_op(&f, Opcode::Select), "{f}");
    assert!(!has_op(&f, Opcode::Ineg), "{f}");
}

#[test]
fn preserves_xorsel_min_fold() {
    let min_clif = "
function %min_hack(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = bxor v0, v1
    v3 = icmp slt v0, v1
    v4 = uextend.i64 v3
    v5 = ineg v4
    v6 = band v2, v5
    v7 = bxor v6, v1
    return v7
}";
    let f = optimize(min_clif);
    assert!(has_op(&f, Opcode::Smin), "{f}");
    assert!(!has_op(&f, Opcode::Bxor), "{f}");
}
