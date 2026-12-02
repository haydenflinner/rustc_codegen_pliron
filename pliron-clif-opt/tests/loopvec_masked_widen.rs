//! Widening reductions whose delta is masked (`acc += (byte as i64) & 1`)
//! must apply the mask to each element lane before the pairwise widening
//! sum. Bitwise-and does not distribute over addition: masking the partial
//! sums instead computes a parity-like result (the bool-count miscompile
//! exposed by always-materialized `trunc i1` masks).

use cranelift_codegen::ir::Function;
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

#[test]
fn masked_widening_sum_is_lane_exact() {
    // sum((mem[i] as u64) & 1) for exactly 64 bytes. The fixed trip count
    // makes the vector loop consume every lane, so a lane-exactness bug is
    // visible without depending on the scalar epilogue.
    let src = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 64
    v97 = iconst.i64 0
    v11 = iconst.i64 1
    jump block1(v97, v97)
block1(v55: i64, v56: i64):
    v61 = iadd.i64 v0, v56
    v94 = uload8.i64 notrap v61
    v78 = iadd v56, v11
    v79 = icmp eq v78, v1
    v72 = band v94, v11
    v74 = iadd v55, v72
    brif v79, block2, block1(v74, v78)
block2:
    return v74
}";
    let before = parse(src);
    let mut after = before.clone();
    let n = run_vec(&mut after, "masked_widening_sum");
    assert!(
        n > 0,
        "masked widening sum did not vectorize\n{}",
        after.display()
    );
    let cfg = Config {
        trials: 32,
        ..Config::default()
    };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("mismatch: {m}\n---- after\n{}", after.display());
    }
}

fn masked_loop(load: &str, mask: &str) -> String {
    format!(
        "function %f(i64) -> i64 {{
block0(v0: i64):
    v1 = iconst.i64 64
    v97 = iconst.i64 0
    v11 = iconst.i64 1
    v12 = iconst.i64 {mask}
    jump block1(v97, v97)
block1(v55: i64, v56: i64):
    v61 = iadd.i64 v0, v56
    v94 = {load}.i64 notrap v61
    v78 = iadd v56, v11
    v79 = icmp eq v78, v1
    v72 = band v94, v12
    v74 = iadd v55, v72
    brif v79, block2, block1(v74, v78)
block2:
    return v74
}}"
    )
}

fn check_correct(before: &Function, after: &Function, name: &str) {
    let cfg = Config {
        trials: 32,
        ..Config::default()
    };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("mismatch in {name}: {m}\n---- after\n{}", after.display());
    }
}

fn check_case(src: &str, name: &str, want_vec: bool) {
    let before = parse(src);
    let mut after = before.clone();
    let n = run_vec(&mut after, name);
    assert_eq!(
        n > 0,
        want_vec,
        "unexpected vectorization decision for {name}\n{}",
        after.display()
    );
    check_correct(&before, &after, name);
}

#[test]
fn signed_and_wide_masks_are_handled_exactly() {
    // A signed byte masked with 0x80 is a zero-extended lane after masking:
    // the bits above the element width are all zero in the wide mask.
    check_case(&masked_loop("sload8", "128"), "sbyte_mask80", true);
    // Mask identity for a signed byte: every above-element bit and the sign
    // bit are kept, so the element lanes may still sign-widen.
    check_case(&masked_loop("sload8", "-1"), "sbyte_maskneg1", true);
    // For an unsigned byte the wide mask's upper bits are irrelevant; only
    // its element-width low bits may be materialized in the vector loop.
    check_case(&masked_loop("uload8", "511"), "ubyte_mask1ff", true);
    // 0x100 keeps a sign-dependent bit above a signed byte but not the bits
    // around it uniformly. That lane cannot be masked before the widening
    // tree; today's loopvec leaves it scalar, and a future exact vector form
    // is fine too — the differential check is the correctness oracle.
    let src = masked_loop("sload8", "256");
    let before = parse(&src);
    let mut after = before.clone();
    run_vec(&mut after, "sbyte_mask100");
    check_correct(&before, &after, "sbyte_mask100");
}
