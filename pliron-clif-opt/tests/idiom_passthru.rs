//! `PLIRON_IDIOM_PASSTHRU=1`: a zero fill loop that passes values it never
//! changes through its body block's own params (`brif c, body(a, b),
//! exit(a, b)`, as lowering leaves them) and whose exit block reads an
//! invariant header param directly is a `memset` in the first `loopidiom`.
//! Without the knob the copies make the header params `Other` ("exit
//! args") and the outside read a "loop def in edge arg"; `cparm` drops the
//! params only later, by which time loopvec has taken the loop (zstd's
//! `v[len..len + n].fill(0)` once `Vec::extend_with` is inlined into
//! `add_data`: a countdown vector loop that `punroll` does not unroll).

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashSet;
use target_lexicon::PointerWidth;

/// Fill `n = v0 & 63` words of a slot with `!i`, then zero words `len..len
/// + m` (`len = v1 & 31`, `m = (v1 >> 8) & 31`) by a counter `i < m`;
/// `a = v0` and `b = v1` ride the header and the body block's params, the
/// exit reads `a` from the header and `b` from its own param. Returns
/// slot words picked by `v0` and `v1` plus `a` and `b`.
const FILL: &str = "function %f(i64, i64) -> i64 {
    ss0 = explicit_slot 512, align = 16
block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss0
    v5 = iconst.i64 3
    v9 = iconst.i64 -1
    v40 = iconst.i64 0
    jump block5(v40)
block5(v41: i64):
    v46 = iconst.i64 64
    v42 = icmp ult v41, v46
    brif v42, block6, block7
block6:
    v43 = ishl v41, v5
    v44 = iadd v2, v43
    v47 = bxor v41, v9
    store.i64 notrap v47, v44
    v48 = iconst.i64 1
    v45 = iadd v41, v48
    jump block5(v45)
block7:
    v50 = iconst.i64 31
    v51 = band v1, v50
    v52 = iconst.i64 8
    v53 = ushr v1, v52
    v54 = band v53, v50
    v55 = ishl v51, v5
    v56 = iadd v2, v55
    v8 = iconst.i64 0
    jump block1(v8, v0, v1)
block1(v10: i64, v11: i64, v12: i64):
    v13 = icmp ult v10, v54
    brif v13, block2(v11, v12), block3(v12)
block2(v20: i64, v21: i64):
    v22 = ishl v10, v5
    v23 = iadd v56, v22
    store.i64 notrap v8, v23
    v24 = iconst.i64 1
    v25 = iadd v10, v24
    jump block1(v25, v20, v21)
block3(v30: i64):
    v31 = iconst.i64 63
    v32 = band v0, v31
    v33 = ishl v32, v5
    v34 = iadd v2, v33
    v35 = load.i64 notrap v34
    v36 = iadd v35, v11
    v37 = iadd v36, v30
    return v37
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
fn passthru_fill_is_a_memset_and_matches_the_interpreter() {
    unsafe { std::env::set_var("PLIRON_IDIOM_PASSTHRU", "1") };
    let before = cranelift_reader::parse_functions(FILL).unwrap().remove(0);
    let mut after = before.clone();
    let n = idiom(&mut after);
    assert!(n >= 1 && calls(&after) == 1, "not a memset\n{}", after.display());
    let cfg = Config { trials: 64, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}
