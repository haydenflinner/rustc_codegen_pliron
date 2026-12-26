//! `PLIRON_INDUCT_AMODE_STEP=1`: on targets with scaled addressing
//! (`Target::amode_scale()`), `indvars` normally skips converting a
//! `mem_addr_only` `base + iv*{1,2,4,8}` unless doing so evicts `base`
//! from the loop (`evicts_base`). That eviction only actually happens if
//! every back-edge steps the new pointer param incrementally (`iv` or
//! `iv + invariant`). When a back-edge passes a merged/conditional IV
//! (like `nend` in `csv_core::reader::Reader::read_record`), `edge_value`
//! falls back to `emit_lin` (`base + arg * 8`) inside the loop, keeping
//! `base` live anyway and hoisting the address add out of conditional
//! blocks onto every loop trip.

use cranelift_codegen::ir::{Function, InstructionData, Opcode};
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::indvars;
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::vmap::VMap;

fn count_imul(func: &Function) -> usize {
    let mut n = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if matches!(
                func.dfg.insts[i],
                InstructionData::Binary {
                    opcode: Opcode::Imul,
                    ..
                }
            ) {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn conditional_iv_keeps_scaled_amode_addr() {
    // SAFETY: single test in this binary; honors env override for off-proof.
    unsafe {
        if std::env::var_os("PLIRON_INDUCT_AMODE_STEP").is_none() {
            std::env::set_var("PLIRON_INDUCT_AMODE_STEP", "1");
        }
    }
    let src = "
function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3, v3)

block1(v10: i64, v11: i64):
    v12 = icmp ult v10, v1
    brif v12, block2, block5(v11)

block2:
    v13 = iconst.i64 1
    v14 = band v10, v13
    brif v14, block3, block4(v11)

block3:
    v20 = iconst.i64 8
    v21 = imul v11, v20
    v22 = iadd v0, v21
    store notrap v10, v22
    v23 = iadd v11, v13
    jump block4(v23)

block4(v30: i64):
    v31 = iadd v10, v13
    jump block1(v31, v30)

block5(v40: i64):
    v41 = iadd v40, v0
    return v41
}";
    let mut func = parse_functions(src).unwrap().remove(0);
    let h = func.layout.blocks().nth(1).unwrap();
    let params_before = func.dfg.block_params(h).len();

    let mut an = Analysis::default();
    let mut derived = VMap::default();
    indvars::run(
        &mut func,
        &mut an,
        &pliron_clif_opt::target::Target::host(),
        &mut derived,
    );

    // `block4 -> block1` passes `v30` (a merge of `v11` and `v11 + 1`), so
    // `indvars` would have to recompute `v0 + v30 * 8` unconditionally in
    // `block4`. With `PLIRON_INDUCT_AMODE_STEP=1`, `v0 + v11 * 8` stays in
    // `block3` and no pointer param is added to `block1`.
    assert_eq!(
        func.dfg.block_params(h).len(),
        params_before,
        "expected no derived pointer param for conditional IV:\n{}",
        func.display()
    );
    assert_eq!(
        count_imul(&func),
        1,
        "expected only the conditional block3 imul:\n{}",
        func.display()
    );

    let flags = settings::Flags::new(settings::builder());
    if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
        panic!("indvars produced invalid IR: {e}\n{}", func.display());
    }
}
