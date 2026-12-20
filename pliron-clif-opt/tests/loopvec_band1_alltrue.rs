//! `PLIRON_LOOPVEC_BAND1_ALLTRUE=1`: replace the 4-step `shuffle`+`band`
//! horizontal reduction tree for a 128-bit `band` reduction with
//! `post_mask == Some(1)` with `vall_true(band(v, splat(1)))` (`uminv.16b` on
//! aarch64, `pcmpeq`+`pmovmskb`/`ptest` on x86-64).

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::loopvec::{self, WideCaps};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    }
}

fn count_op(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

#[test]
fn band1_alltrue_replaces_shuffle_tree_and_handles_non_bool_lanes() {
    unsafe {
        std::env::set_var("PLIRON_LOOPVEC_BAND1", "1");
        std::env::set_var("PLIRON_LOOPVEC_BAND1_ALLTRUE", "1");
    }
    let src = r#"
function %f(i64, i64) -> i8 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i8 1
    v4 = iconst.i64 16
    jump block1(v2, v3)

block1(v5: i64, v6: i8):
    v7 = iadd.i64 v0, v5
    v8 = load.i8 notrap v7
    v9 = iadd.i64 v1, v5
    v10 = load.i8 notrap v9
    v11 = icmp eq v8, v10
    v12 = band.i8 v6, v3
    v13 = band.i8 v12, v11
    v14 = iconst.i64 1
    v15 = iadd.i64 v5, v14
    v16 = icmp ult v15, v4
    brif v16, block1(v15, v13), block2

block2:
    v17 = iconst.i8 1
    v18 = band.i8 v13, v17
    v19 = iconst.i8 0
    v20 = select v18, v17, v19
    return v20
}
"#;
    let before = parse(src);
    let mut after = before.clone();
    let n = loopvec::run(
        &mut after,
        &mut Analysis::default(),
        "band1_alltrue",
        &FxHashSet::default(),
        tcfg(),
        true,
        false,
        true,
        &FxHashMap::default(),
        WideCaps::BASE,
    );
    assert!(n >= 1, "loop should vectorize");
    assert!(
        count_op(&after, Opcode::VallTrue) >= 1,
        "expected VallTrue in epilogue:\n{after}"
    );
    assert_eq!(
        count_op(&after, Opcode::Shuffle),
        0,
        "expected zero Shuffle ops in epilogue:\n{after}"
    );
    let res = check(&before, &after, &Facts::default(), &Config::default());
    assert!(res.is_ok(), "diffcheck failed: {res:?}\n{after}");
}
