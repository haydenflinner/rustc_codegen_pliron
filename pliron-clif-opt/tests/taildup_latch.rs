//! `taildup::run_latch`: the hot edge into a small shared loop-latch
//! merge gets its own clone. The scan-loop recurrence then no longer
//! shares the latch block parameter web with the slow continuations.

use cranelift_codegen::ir::Function;
use rustc_hash::FxHashMap;

const LATCH: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    jump block1(v0)
block1(v10: i64):
    v20 = iconst.i64 1
    v21 = iadd v10, v20
    v22 = icmp ne v21, v0
    v23 = uload8.i32 notrap v10
    brif v22, block3, block2(v21)
block3:
    jump block2(v21)
block2(v30: i64):
    v31 = icmp ne v30, v0
    brif v31, block1(v30), block4
block4:
    return v0
}";

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

#[test]
fn latch_edge_gets_a_private_clone() {
    let mut f = parse(LATCH);
    let blocks0 = f.layout.blocks().count();
    let n = pliron_clif_opt::taildup::run_latch(&mut f, &FxHashMap::default());
    assert!(n > 0, "{}", f.display());
    assert!(f.layout.blocks().count() > blocks0, "{}", f.display());
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

#[test]
fn latch_only_rejects_a_plain_non_latch_merge() {
    // Same small brif merge, but it does not branch back through a
    // dominator of the edge source: the latch-only mode must leave it
    // for the wider, separately opt-in taildup modes.
    let mut f = parse("function %f(i64) -> i64 {
block0(v0: i64):
    v1 = icmp ne v0, v0
    brif v1, block1, block2
block1:
    v2 = iconst.i64 0
    jump block3(v2)
block2:
    jump block3(v0)
block3(v10: i64):
    v11 = icmp ne v10, v0
    brif v11, block4, block5
block4:
    return v10
block5:
    return v0
}");
    let n = pliron_clif_opt::taildup::run_latch(&mut f, &FxHashMap::default());
    assert_eq!(n, 0, "{}", f.display());
}
