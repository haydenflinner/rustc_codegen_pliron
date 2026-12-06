//! i64 signed min/max reductions: the vector accumulator identity is the
//! signed extreme, not a shifted all-ones mask. wasm seed 170 reduced an
//! i64 `min` loop to -1 because the i64 smin identity was -1.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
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

fn run_vec(f: &mut Function, name: &str) -> usize {
    pliron_clif_opt::loopvec::run(
        f,
        &mut Analysis::default(),
        name,
        &FxHashSet::default(),
        tcfg(),
        true,
        false,
        true,
        &FxHashMap::default(),
        pliron_clif_opt::loopvec::WideCaps::BASE,
    )
}

fn check_reduction(name: &str, op: &str, init: &str) {
    // Make the smax inputs certainly negative: the old i64 identity of 0
    // is otherwise hidden by almost any random positive input.
    let upd = if op == "smax" {
        "v12 = bor v9, v5\n    v10 = smax v7, v12"
    } else {
        "v10 = smin v7, v9"
    };
    let src = format!("function %f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
    v2 = iconst.i64 8
    v3 = imul v1, v2
    v4 = iadd v0, v3
    v5 = iconst.i64 {init}
    jump block1(v0, v5)
block1(v6: i64, v7: i64):
    v8 = icmp ult v6, v4
    brif v8, block2, block5
block2:
    v9 = load.i64 notrap v6
    {upd}
    v11 = iadd v6, v2
    jump block1(v11, v10)
block5:
    return v7
}}");
    let before = parse(&src);
    let mut after = before.clone();
    assert!(run_vec(&mut after, name) > 0, "{name} did not vectorize\n{}", after.display());
    assert!(after.layout.blocks().flat_map(|b| after.layout.block_insts(b)).any(|i| {
        after.dfg.inst_results(i).iter().any(|&r| after.dfg.value_type(r).is_vector())
            || matches!(after.dfg.insts[i].opcode(), Opcode::Shuffle | Opcode::Splat)
    }));
    let cfg = Config { trials: 32, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("mismatch: {m}\n---- after\n{}", after.display());
    }
}

#[test]
fn i64_smin_reduction_identity() {
    check_reduction("i64_smin_identity", "smin", "0x7fffffffffffffff");
}

#[test]
fn i64_smax_reduction_identity() {
    check_reduction("i64_smax_identity", "smax", "-9223372036854775808");
}
