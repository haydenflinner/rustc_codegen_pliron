//! `PLIRON_WASM_DIV64`: on a target with no one-instruction 64-bit
//! multiply-high (wasm32), an i64 division by a constant that `divconst`
//! cannot narrow to 32 bits stays a division, in `divconst` and in the
//! egraph's `arithmetic.isle` rules. `i64.div_u` is one wasm op; the
//! magic-number expansion builds the 64x64 high half from four 32-bit
//! products (~60 ops). dragon's `format_exact` divides a bignum by 10^9
//! limb by limb (`div_2pow10`, 113 steps a call): strwork on wasm went from
//! +7.8% to +2.0% against LLVM, which keeps `i64.div_u` there too.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

/// `div_rem_small(10^9)`'s limb step: `(rem << 32 | limb) / 10^9` and the
/// remainder.
const LIMB: &str = "function %f(i64, i64) -> i64, i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 32
    v3 = ishl v0, v2
    v4 = bor v3, v1
    v5 = iconst.i64 1000000000
    v6 = udiv v4, v5
    v7 = urem v4, v5
    return v6, v7
}";

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn count(f: &Function, ops: &[Opcode]) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| ops.contains(&f.dfg.insts[i].opcode()))
        .count()
}

const DIVS: &[Opcode] = &[Opcode::Udiv, Opcode::Urem, Opcode::Sdiv, Opcode::Srem];

fn divconst(src: &str, keep: bool) -> (Function, Function) {
    let before = parse(src);
    let mut after = before.clone();
    let old = cranelift_codegen::pliron_set_div64_keep(keep);
    pliron_clif_opt::divconst::run(&mut after, true);
    cranelift_codegen::pliron_set_div64_keep(old);
    (before, after)
}

#[test]
fn divconst_keeps_an_unbounded_i64_division_on_wasm() {
    let (before, after) = divconst(LIMB, true);
    assert_eq!(count(&after, DIVS), 2, "both divisions stay:\n{}", after.display());
    assert_eq!(count(&after, &[Opcode::Umulhi]), 0, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();

    // Off (native, or the knob unset): the magic multiply as before.
    let (before, after) = divconst(LIMB, false);
    assert_eq!(count(&after, DIVS), 0, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();
}

/// A dividend proved below 2^32 still narrows to the 32-bit expansion: the
/// knob only keeps what would otherwise be a 64-bit multiply-high.
#[test]
fn divconst_still_narrows_a_bounded_i64_division() {
    let src = "function %f(i32) -> i64 {
block0(v0: i32):
    v1 = uextend.i64 v0
    v2 = iconst.i64 5
    v3 = urem v1, v2
    return v3
}";
    let (before, after) = divconst(src, true);
    assert_eq!(count(&after, DIVS), 0, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();
}

/// Signed i64 divisions never narrow, so they stay too.
#[test]
fn divconst_keeps_a_signed_i64_division() {
    let src = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 -7
    v2 = sdiv v0, v1
    return v2
}";
    let (before, after) = divconst(src, true);
    assert_eq!(count(&after, DIVS), 1, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();
}

#[cfg(target_arch = "aarch64")]
fn egraph(src: &str, keep: bool) -> Function {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let mut ctx = Context::for_function(parse(src));
    let old = cranelift_codegen::pliron_set_div64_keep(keep);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    cranelift_codegen::pliron_set_div64_keep(old);
    ctx.func
}

#[cfg(target_arch = "aarch64")]
#[test]
fn egraph_keeps_i64_divisions_by_constants_when_asked() {
    let f = egraph(LIMB, true);
    assert_eq!(count(&f, DIVS), 2, "{}", f.display());
    let f = egraph(LIMB, false);
    assert_eq!(count(&f, DIVS), 0, "magic multiply off the knob:\n{}", f.display());
    // i32 divisions are a 32-bit multiply-high on wasm too: unchanged.
    let f = egraph(
        "function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 10
    v2 = udiv v0, v1
    return v2
}",
        true,
    );
    assert_eq!(count(&f, DIVS), 0, "{}", f.display());
}
