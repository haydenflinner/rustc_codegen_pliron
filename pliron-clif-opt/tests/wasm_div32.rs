//! `PLIRON_WASM_DIV32`: on wasm, a 32-bit (or narrower) division by a
//! constant that is not a power of two stays a division, in `divconst` and
//! in the egraph's `arithmetic.isle` rules, and an i64 division `divconst`
//! narrows becomes an `i32.div_u`/`i32.rem_u` instead of the 32-bit magic
//! multiply. `i32.div_u` is one wasm op; the expansion is about ten
//! (`extend; const; i64.mul; const 32; shr_u; wrap`, plus the fixup and the
//! shift), and V8's TurboFan reduces a constant divisor itself. Powers of
//! two still become shifts and masks.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{Function, Opcode, types};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn insts(f: &Function) -> impl Iterator<Item = cranelift_codegen::ir::Inst> + '_ {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b))
}

fn count(f: &Function, ops: &[Opcode]) -> usize {
    insts(f).filter(|&i| ops.contains(&f.dfg.insts[i].opcode())).count()
}

const DIVS: &[Opcode] = &[Opcode::Udiv, Opcode::Urem, Opcode::Sdiv, Opcode::Srem];
const MULHI: &[Opcode] = &[Opcode::Umulhi, Opcode::Smulhi, Opcode::Imul];

/// Every kind of division by a non-power-of-two constant at 32, 16 and 8
/// bits, and one power of two.
const ALL32: &str = "function %f(i32, i16, i8) -> i32, i32, i32, i32, i16, i8, i32 {
block0(v0: i32, v1: i16, v2: i8):
    v3 = iconst.i32 10
    v4 = udiv v0, v3
    v5 = urem v0, v3
    v6 = iconst.i32 -7
    v7 = sdiv v0, v6
    v8 = srem v0, v6
    v9 = iconst.i16 100
    v10 = udiv v1, v9
    v11 = iconst.i8 3
    v12 = sdiv v2, v11
    v13 = iconst.i32 16
    v14 = udiv v0, v13
    return v4, v5, v7, v8, v10, v12, v14
}";

fn divconst(src: &str, keep32: bool) -> (Function, Function) {
    let before = parse(src);
    let mut after = before.clone();
    let old = cranelift_codegen::pliron_set_div32_keep(keep32);
    pliron_clif_opt::divconst::run(&mut after, true);
    cranelift_codegen::pliron_set_div32_keep(old);
    (before, after)
}

#[test]
fn divconst_keeps_32_bit_divisions_by_constants_on_wasm() {
    let (before, after) = divconst(ALL32, true);
    // Six non-power-of-two divisions stay; the power of two is a shift.
    assert_eq!(count(&after, DIVS), 6, "{}", after.display());
    assert_eq!(count(&after, MULHI), 0, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();

    // Off: the magic multiply, as before.
    let (before, after) = divconst(ALL32, false);
    assert_eq!(count(&after, DIVS), 0, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();
}

/// A bounded i64 dividend still narrows, but to an i32 division.
#[test]
fn divconst_narrows_a_bounded_i64_division_to_an_i32_division() {
    let src = "function %f(i32) -> i64, i64 {
block0(v0: i32):
    v1 = uextend.i64 v0
    v2 = iconst.i64 1000000000
    v3 = udiv v1, v2
    v4 = urem v1, v2
    return v3, v4
}";
    let (before, after) = divconst(src, true);
    let i32_divs = insts(&after)
        .filter(|&i| {
            DIVS.contains(&after.dfg.insts[i].opcode())
                && after.dfg.value_type(after.dfg.first_result(i)) == types::I32
        })
        .count();
    assert_eq!(i32_divs, 2, "{}", after.display());
    assert_eq!(count(&after, DIVS), 2, "{}", after.display());
    assert_eq!(count(&after, MULHI), 0, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();
}

#[cfg(target_arch = "aarch64")]
fn egraph(src: &str, keep32: bool) -> Function {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let mut ctx = Context::for_function(parse(src));
    let old = cranelift_codegen::pliron_set_div32_keep(keep32);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    cranelift_codegen::pliron_set_div32_keep(old);
    ctx.func
}

#[cfg(target_arch = "aarch64")]
#[test]
fn egraph_keeps_32_bit_divisions_by_constants_when_asked() {
    let f = egraph(ALL32, true);
    assert_eq!(count(&f, DIVS), 6, "{}", f.display());
    let f = egraph(ALL32, false);
    assert_eq!(count(&f, DIVS), 0, "magic multiply off the knob:\n{}", f.display());
}

/// `x % 3 != 0` after `divchk`: the remainder is dead. Kept as a division
/// it would stay (a division counts as trapping) and be copied by every
/// unroll; a divisor that cannot trap lets `divconst` delete it.
#[test]
fn divconst_deletes_a_dead_kept_division() {
    let src = "function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 3
    v2 = srem v0, v1
    v3 = iconst.i32 5
    v4 = sdiv v0, v3
    return v4
}";
    let (before, after) = divconst(src, true);
    // The dead `srem` by 3 goes; the live `sdiv` by 5 stays.
    assert_eq!(count(&after, &[Opcode::Srem]), 0, "{}", after.display());
    assert_eq!(count(&after, &[Opcode::Sdiv]), 1, "{}", after.display());
    check(&before, &after, &Facts::default(), &Config::default()).unwrap();
}
