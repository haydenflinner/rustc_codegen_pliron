//! `PLIRON_IDIOM2` (step `loopidiom2`, after `bcheck`): a zero fill loop
//! that still carries its invariant base and end around the back edge, as
//! the first `loopidiom` sees it (`vec![None; n]` of a type without
//! `IsZero`: regex-automata's `create_captures`). That run bails ("loop def
//! in edge arg"); after `cparm` drops the invariant params the same loop
//! is a `memset`. Without the second run loopvec took it and emitted a
//! 512-byte store loop with tails.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashSet;
use target_lexicon::PointerWidth;

/// Zero `n = v0 & 63` words of a stack slot from a pointer `p` running to
/// `end = base + 8n`, the bound on the left (`end > p`), with `base` and
/// `end` passed back around the loop as rustc's MIR leaves them. Returns
/// two words of the slot, which a first loop filled with `!i`, so the
/// interpreter sees the zeros.
const FILL: &str = "function %f(i64, i64) -> i64 {
    ss0 = explicit_slot 512, align = 16
block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss0
    v3 = iconst.i64 63
    v4 = band v0, v3
    v5 = iconst.i64 3
    v6 = ishl v4, v5
    v7 = iadd v2, v6
    v8 = iconst.i64 0
    v9 = iconst.i64 -1
    v40 = iconst.i64 0
    jump block5(v40)
block5(v41: i64):
    v46 = iconst.i64 64
    v42 = icmp ult v41, v46
    brif v42, block6, block1(v2, v2, v7)
block6:
    v43 = ishl v41, v5
    v44 = iadd v2, v43
    v47 = bxor v41, v9
    store.i64 notrap v47, v44
    v48 = iconst.i64 1
    v45 = iadd v41, v48
    jump block5(v45)
block1(v10: i64, v11: i64, v12: i64):
    v13 = icmp ugt v12, v11
    brif v13, block2, block3
block2:
    store.i64 notrap v8, v11
    v14 = iconst.i64 8
    v15 = iadd v11, v14
    jump block1(v10, v15, v12)
block3:
    v26 = iconst.i64 58
    v20 = ushr v1, v26
    v21 = ishl v20, v5
    v22 = iadd v10, v21
    v23 = load.i64 notrap v22
    v24 = load.i64 notrap v10
    v25 = iadd v23, v24
    return v25
}";

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig { default_call_conv: CallConv::SystemV, pointer_width: PointerWidth::U64, page_size_align_log2: 12 }
}

fn idiom(f: &mut Function) -> usize {
    pliron_clif_opt::loopidiom::run(f, &mut Analysis::default(), &FxHashSet::default(), tcfg(), "fill")
}

fn calls(f: &Function) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Call)
        .count()
}

#[test]
fn fill_with_invariant_params_needs_cparm_first() {
    let mut f = cranelift_reader::parse_functions(FILL).unwrap().remove(0);
    assert_eq!(idiom(&mut f), 0, "the first loopidiom is expected to bail here\n{}", f.display());
    pliron_clif_opt::clifpeep::cparm(&mut f);
    assert_eq!(idiom(&mut f), 1, "not a memset after cparm\n{}", f.display());
    assert_eq!(calls(&f), 1, "no memset call\n{}", f.display());
}

#[test]
fn fill_after_cparm_matches_the_interpreter() {
    let before = cranelift_reader::parse_functions(FILL).unwrap().remove(0);
    let mut after = before.clone();
    pliron_clif_opt::clifpeep::cparm(&mut after);
    idiom(&mut after);
    let cfg = Config { trials: 64, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}
