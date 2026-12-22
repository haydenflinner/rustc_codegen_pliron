//! `PLIRON_PUNROLL_COUNTED_VEC=1`: `punroll` unrolls a counted loop of
//! unknown length when its body works on vectors. appbench-ext's `for v in
//! &mut buf { v.re *= s; v.im *= s }` over `Complex<f64>` is one `f64x2`
//! load, multiply and store a trip after `slp`, and stayed rolled (6 x86-64
//! instructions an element, LLVM's interleaved loop 3.75). Without the
//! knob this loop stays rolled.
//!
//! The knobs are read once per process; this binary turns the one on.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

const VEC: &str = "function %f(i64, i64, f64) {
block0(v0: i64, v1: i64, v2: f64):
    v3 = splat.f64x2 v2
    jump block1(v0)
block1(v10: i64):
    v11 = icmp eq v10, v1
    brif v11, block3, block2
block2:
    v12 = load.f64x2 notrap v10
    v13 = fmul v12, v3
    store notrap v13, v10
    v14 = iconst.i64 16
    v15 = iadd v10, v14
    jump block1(v15)
block3:
    return
}";

fn unrolled(src: &str) -> (Function, Function, usize) {
    // SAFETY: the only test in this binary sets it before any pass reads it.
    unsafe { std::env::set_var("PLIRON_PUNROLL_COUNTED_VEC", "1") };
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut f = before.clone();
    let n = pliron_clif_opt::punroll::run(&mut f, &mut Analysis::default(), "countedvec", &Default::default(), false);
    (before, f, n)
}

fn count(f: &Function, op: Opcode) -> usize {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b)).filter(|&i| f.dfg.insts[i].opcode() == op).count()
}

#[test]
fn vector_counted_loop_of_unknown_length_unrolls() {
    let (before, f, n) = unrolled(VEC);
    assert!(n > 0, "vector loop not unrolled:\n{}", f.display());
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(&f, &flags).unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    assert!(count(&f, Opcode::Fmul) >= 3, "no group copies:\n{}", f.display());
    check(&before, &f, &Facts::default(), &Config::default()).unwrap_or_else(|m| panic!("{m}\n{}", f.display()));
}
