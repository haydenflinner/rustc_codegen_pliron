//! `PLIRON_SATCLAMP_VEC`: loopvec keeps the scalar clamp's `umax v, 0` as a
//! lane op; unsigned, it is `v`. Its own test binary: the knob is read once
//! per process.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

#[test]
fn vector_umax_zero_goes() {
    // SAFETY: the only test in this binary; nothing reads the environment yet.
    unsafe { std::env::set_var("PLIRON_SATCLAMP_VEC", "1") };
    let src = "function %f(f32x4) -> i32x4 {
block0(v0: f32x4):
    v1 = fcvt_to_uint_sat.i32x4 v0
    v2 = iconst.i32 0
    v3 = splat.i32x4 v2
    v4 = umax v1, v3
    v5 = iconst.i32 255
    v6 = splat.i32x4 v5
    v7 = umax v3, v4
    v8 = umin v7, v6
    return v8
}";
    let before: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let mut an = Analysis::default();
    let (cfg, dt) = an.cfg_dt(&after);
    let (cfg, dt) = (cfg.clone(), dt.clone());
    let k = pliron_clif_opt::satclamp::run(&mut after, &cfg, &dt);
    assert!(k >= 2, "{}", after.display());
    // The `umin` now reads the conversion itself.
    let umin = after.layout.block_insts(after.layout.entry_block().unwrap()).find(|&i| {
        after.dfg.insts[i].opcode() == cranelift_codegen::ir::Opcode::Umin
    });
    let a0 = after.dfg.inst_args(umin.unwrap())[0];
    assert_eq!(after.dfg.resolve_aliases(a0).as_u32(), 1, "{}", after.display());
    let cfg = Config { trials: 512, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}
