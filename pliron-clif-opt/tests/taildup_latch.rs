//! `taildup::run_latch`: the hot edge into a small shared loop-latch
//! merge gets its own clone when — and only when — the merge isolates a
//! constant-step recurrence whose stepped value is needed elsewhere.

use cranelift_codegen::ir::Function;
use rustc_hash::FxHashMap;

// Post-ivmerge/direct form: `v21 = v10 + 1` is passed through the shared
// latch for header param `v10`, and the cold predecessor also uses `v21`.
const DIRECT_LATCH: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    jump block1(v0)
block1(v10: i64):
    v20 = iconst.i64 1
    v21 = iadd v10, v20
    v22 = icmp ne v21, v0
    v23 = uload8.i32 notrap v10
    brif v22, block3, block2(v21)
block3:
    v40 = iadd v21, v20
    jump block2(v21)
block2(v30: i64):
    v31 = icmp ne v30, v0
    brif v31, block1(v30), block4
block4:
    return v0
}";

// Rotated scan form: the header carries current cursor `v10` and stepped
// cursor `v11`; the latch forwards one and recomputes the other. The cold
// decode arm reads the stepped value for its own continuation cursor.
const ROTATED_LATCH: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = iadd v0, v2
    jump block1(v0, v3)
block1(v10: i64, v11: i64):
    v20 = icmp ne v10, v1
    v21 = uload8.i32 notrap v10
    brif v20, block2, block3(v11)
block2:
    v30 = iadd v11, v2
    jump block3(v30)
block3(v40: i64):
    v41 = iadd v40, v2
    v42 = icmp ne v40, v1
    brif v42, block1(v40, v41), block4
block4:
    return v1
}";

// Same shared-latch skeleton, but the hot stepped value is used only for
// loop carriage. That is the counted-recurrence shape (`chars_alpha`'s
// count): cloning it only perturbs an already mergeable recurrence.
const COUNTED_LATCH: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = iadd v0, v2
    jump block1(v0, v3)
block1(v10: i64, v11: i64):
    v20 = icmp ne v10, v1
    v21 = uload8.i32 notrap v10
    brif v20, block2, block3(v11)
block2:
    jump block3(v10)
block3(v40: i64):
    v41 = iadd v40, v2
    v42 = icmp ne v40, v1
    brif v42, block1(v40, v41), block4
block4:
    return v40
}";

// The rotated profitability shape except that the latch has only the hot
// predecessor. Cloning it cannot isolate anything; accepting it makes the
// private clone recursively match in later rounds (the tokenize cascade).
const SINGLE_PRED_LATCH: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = iadd v0, v2
    jump block1(v0, v3)
block1(v10: i64, v11: i64):
    v20 = icmp ne v10, v1
    v21 = uload8.i32 notrap v10
    brif v20, block2, block3(v11)
block2:
    v30 = iadd v11, v2
    jump block4(v30)
block3(v40: i64):
    v41 = iadd v40, v2
    v42 = icmp ne v40, v1
    brif v42, block1(v40, v41), block4(v40)
block4(v50: i64):
    return v50
}";

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn run(src: &str) -> (Function, usize) {
    let mut f = parse(src);
    let n = pliron_clif_opt::taildup::run_latch(&mut f, &FxHashMap::default());
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    (f, n)
}

#[test]
fn direct_recurrence_edge_gets_a_private_clone() {
    let (f, n) = run(DIRECT_LATCH);
    assert!(n > 0, "{}", f.display());
}

#[test]
fn rotated_scan_recurrence_edge_gets_a_private_clone() {
    let (f, n) = run(ROTATED_LATCH);
    assert!(n > 0, "{}", f.display());
}

#[test]
fn counted_recurrence_without_another_use_is_rejected() {
    let (f, n) = run(COUNTED_LATCH);
    assert_eq!(n, 0, "{}", f.display());
}

#[test]
fn single_predecessor_latch_is_rejected() {
    let (f, n) = run(SINGLE_PRED_LATCH);
    assert_eq!(n, 0, "{}", f.display());
}

#[test]
fn latch_only_rejects_a_plain_non_latch_merge() {
    // Same small brif merge, but it does not branch back through a
    // dominator of the edge source: the latch-only mode must leave it
    // for the wider, separately opt-in taildup modes.
    let (f, n) = run("function %f(i64) -> i64 {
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
    assert_eq!(n, 0, "{}", f.display());
}
