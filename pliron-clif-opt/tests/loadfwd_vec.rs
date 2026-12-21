//! Vector/scalar load forwarding (`PLIRON_VEC_LOADFWD=1`):
//! - scalar loads (`load`/`uloadN`/`sloadN`) from a 128-bit vector store via
//!   `extractlane`,
//! - 128-bit vector loads from contiguous scalar/sub-vector stores via
//!   `splat` + `insertlane`, or from two 64-bit halves via `splat` +
//!   `insertlane 1` + `bitcast`.
//! Little-endian only; big-endian stores and loads are skipped.

use cranelift_codegen::ir::{Function, InstructionData};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use rustc_hash::{FxHashMap, FxHashSet};

fn run_lf(f: &mut Function) {
    unsafe { std::env::set_var("PLIRON_VEC_LOADFWD", "1") };
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(f);
    let pf = pliron_clif_opt::proots::facts_cfg(f, &cfg);
    let ps = pliron_clif_opt::proots::alias_of(&pf);
    pliron_clif_opt::loadfwd::run(
        f,
        &cfg,
        &pf,
        &ps,
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
    );
}

fn loads(f: &Function) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| matches!(f.dfg.insts[i], InstructionData::Load { .. }))
        .count()
}

fn verify_and_diff(before: &Function, after: &Function) {
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(after, &flags)
        .unwrap_or_else(|e| panic!("{e}\n{}", after.display()));
    let s = check(
        before,
        after,
        &Facts::default(),
        &Config {
            trials: 128,
            ..Config::default()
        },
    )
    .unwrap_or_else(|m| panic!("{m}\n{}", after.display()));
    assert!(s.compared > 0, "{:?}", s.why);
}

#[test]
fn vec_extract_forwards_scalar_and_narrow_loads() {
    const SRC: &str = "function %t(i64x2, i64) -> i64, i64, i64, i32 {
    ss0 = explicit_slot 16
block0(v0: i64x2, v1: i64):
    v2 = stack_addr.i64 ss0
    store.i64x2 notrap v0, v2
    v3 = load.i64 notrap v2
    v4 = load.i64 notrap v2+8
    v5 = uload32.i64 notrap v2+4
    v6 = sload8.i32 notrap v2+9
    store.i64 notrap v2, v1
    return v3, v4, v5, v6
}";
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    run_lf(&mut f);
    assert_eq!(loads(&f), 0, "loads left:\n{}", f.display());
    verify_and_diff(&before, &f);
}

#[test]
fn vec_build_forwards_mixed_scalar_and_subvector_stores() {
    const SRC: &str = "function %t(f32, f32, f32x2, i64) -> f32x4 {
    ss0 = explicit_slot 16
block0(v0: f32, v1: f32, v2: f32x2, v3: i64):
    v4 = stack_addr.i64 ss0
    store.f32 notrap v0, v4
    store.f32 notrap v1, v4+4
    store.f32x2 notrap v2, v4+8
    v5 = load.f32x4 notrap v4
    store.i64 notrap v4, v3
    return v5
}";
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    run_lf(&mut f);
    assert_eq!(loads(&f), 0, "loads left:\n{}", f.display());
    verify_and_diff(&before, &f);
}

#[test]
fn vec_build_forwards_pair64_to_i32x4() {
    const SRC: &str = "function %t(i64, i64, i64) -> i32x4 {
    ss0 = explicit_slot 16
block0(v0: i64, v1: i64, v2: i64):
    v3 = stack_addr.i64 ss0
    store.i64 notrap v0, v3
    store.i64 notrap v1, v3+8
    v4 = load.i32x4 notrap v3
    store.i64 notrap v3, v2
    return v4
}";
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    run_lf(&mut f);
    assert_eq!(loads(&f), 0, "loads left:\n{}", f.display());
    verify_and_diff(&before, &f);
}

#[test]
fn vec_extract_skips_big_endian_store() {
    const SRC: &str = "function %t(i64x2, i64) -> i64 {
    ss0 = explicit_slot 16
block0(v0: i64x2, v1: i64):
    v2 = stack_addr.i64 ss0
    store.i64x2 big notrap v0, v2
    v3 = load.i64 little notrap v2
    store.i64 notrap v2, v1
    return v3
}";
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    run_lf(&mut f);
    assert_eq!(loads(&f), 1, "must not forward across big-endian store:\n{}", f.display());
}

#[test]
fn vec_extract_prefers_direct_lane_over_joined_i64() {
    const SRC: &str = "function %t(i32x4, i64) -> i32, i32, i64, i32 {
    ss0 = explicit_slot 16
block0(v0: i32x4, v1: i64):
    v2 = stack_addr.i64 ss0
    store.i32x4 notrap v0, v2
    v3 = load.i32 notrap v2
    v4 = load.i32 notrap v2+4
    v5 = load.i64 notrap v2
    v6 = load.i32 notrap v2+4
    store.i64 notrap v2, v1
    return v3, v4, v5, v6
}";
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    run_lf(&mut f);
    assert_eq!(loads(&f), 0, "loads left:\n{}", f.display());
    let text = f.display().to_string();
    assert!(!text.contains("bor"), "expected direct extractlane, not join:\n{text}");
    verify_and_diff(&before, &f);
}
