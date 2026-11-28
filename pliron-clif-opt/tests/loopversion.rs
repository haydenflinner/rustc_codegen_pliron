//! Guard+version loop specialization: the control-flow smallvec shape is
//! cloned once, the pre-loop guard chooses the heap-folded clone, and a
//! structural object write rejects the loop.

use cranelift_codegen::ir::Value;
use rustc_hash::{FxHashMap, FxHashSet};

const SHAPE: &str = r##"function %f(i64, i64) {
block0(v0: i64, v1: i64):
    v100 = iconst.i64 0
    jump block1(v100)

block1(v2: i64):
    v3 = icmp ult v2, v1
    brif v3, block2, block20

block2:
    v10 = iconst.i64 40
    v11 = iadd v0, v10
    v12 = load.i64 notrap v11
    v13 = iconst.i64 5
    v14 = icmp uge v12, v13
    brif v14, block3, block4

block3:
    v20 = iconst.i64 16
    v21 = iadd v0, v20
    v22 = load.i64 notrap v21
    v23 = iconst.i64 8
    v24 = iadd v0, v23
    jump block5(v22, v24, v2)

block4:
    v30 = iconst.i64 8
    v31 = iadd v0, v30
    v32 = iconst.i64 40
    v33 = iadd v0, v32
    jump block5(v31, v33, v2)

block5(v40: i64, v41: i64, v44: i64):
    v42 = load.i64 notrap v41
    v43 = icmp ult v2, v42
    brif v43, block6, block7

block7 cold:
    trap user250

block6:
    v50 = iconst.i64 8
    v51 = imul v2, v50
    v52 = iadd v40, v51
    v53 = iconst.i64 7
    store v53, v52
    v60 = iconst.i64 40
    v61 = iadd v0, v60
    v62 = load.i64 notrap v61
    v63 = iconst.i64 5
    v64 = icmp uge v62, v63
    brif v64, block8, block9

block8:
    v70 = iconst.i64 16
    v71 = iadd v0, v70
    v72 = load.i64 notrap v71
    v73 = iconst.i64 8
    v74 = iadd v0, v73
    jump block10(v72, v74)

block9:
    v80 = iconst.i64 8
    v81 = iadd v0, v80
    v82 = iconst.i64 40
    v83 = iadd v0, v82
    jump block10(v81, v83)

block10(v90: i64, v91: i64):
    v92 = load.i64 notrap v91
    v93 = iconst.i64 1
    v94 = iadd v2, v93
    jump block1(v94)

block20:
    return
}
"##;

fn run_src(src: &str) -> (usize, cranelift_codegen::ir::Function) {
    unsafe { std::env::set_var("PLIRON_LOOPVERSION", "1") };
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let obj = Value::from_u32(0);
    let noalias: FxHashSet<Value> = [obj].into_iter().collect();
    let scoped = FxHashSet::default();
    let nocap = FxHashMap::default();
    let deref: FxHashMap<Value, (u64, bool)> = [(obj, (48, true))].into_iter().collect();
    let target = pliron_clif_opt::target::Target::aarch64();
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let k = pliron_clif_opt::loopversion::run(&mut f, &mut an, &noalias, &scoped, &nocap, &deref, &target, "t");
    (k, f)
}

#[test]
fn versions_spill_test_loop() {
    let (k, f) = run_src(SHAPE);
    assert_eq!(k, 1, "{}", f.display());
    let text = f.display().to_string();
    assert!(text.contains("uextend.i128"), "{text}");
    assert!(text.contains("umax"), "{text}");
    cranelift_codegen::verify_function(&f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

#[test]
fn select_capacity_tests_fold_in_fast_clone() {
    // The same invariant capacity test may feed a select rather than a
    // branch (ifconv can introduce either form around the pass). Branch
    // folding alone misses that half; the fast clone must alias every such
    // compare to true.
    let src = SHAPE.replace(
        "    store v53, v52\n",
        "    v110 = iconst.i64 40\n    v111 = iadd v0, v110\n    v112 = load.i64 notrap v111\n    v113 = iconst.i64 5\n    v114 = icmp uge v112, v113\n    v115 = select v114, v53, v50\n    store v115, v52\n",
    );
    let (k, f) = run_src(&src);
    assert_eq!(k, 1, "{}", f.display());
    let text = f.display().to_string();
    assert!(text.matches(" -> ").count() >= 3, "{text}");
    cranelift_codegen::verify_function(&f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

#[test]
fn structural_object_write_rejects() {
    let src = SHAPE.replace("    store v53, v52\n", "    store v53, v52\n    store v53, v0\n");
    let (k, f) = run_src(&src);
    assert_eq!(k, 0, "{}", f.display());
}

#[test]
fn mismatched_checked_index_rejects() {
    // The dominating length check must be for the exact store index. Here
    // `v2 + 1` is checked while element `v2` is stored: an unrelated (or
    // off-by-one) length check is not evidence that the digit store stays
    // inside the heap allocation.
    let src = SHAPE.replace(
        "    v42 = load.i64 notrap v41\n    v43 = icmp ult v2, v42\n",
        "    v42 = load.i64 notrap v41\n    v200 = iconst.i64 1\n    v201 = iadd v2, v200\n    v43 = icmp ult v201, v42\n",
    );
    let (k, f) = run_src(&src);
    assert_eq!(k, 0, "{}", f.display());
}

#[test]
fn arithmetic_object_copy_store_rejects() {
    // `imul obj, 1` is numerically and provenance-wise the object pointer.
    // Arithmetic opcodes are not inherently clean address roots.
    let src = SHAPE.replace(
        "    store v53, v52\n",
        "    store v53, v52\n    v210 = iconst.i64 1\n    v211 = imul v0, v210\n    store v53, v211\n",
    );
    let (k, f) = run_src(&src);
    assert_eq!(k, 0, "{}", f.display());
}

#[test]
fn escaped_object_provenance_rejects() {
    // If the object pointer escaped before the loop, memory may contain a
    // copy of it; then even innocent-looking index arithmetic can no longer
    // be separated from object provenance by the local SSA taint proof.
    let src = SHAPE.replace(
        "block0(v0: i64, v1: i64):\n    v100 = iconst.i64 0\n",
        "block0(v0: i64, v1: i64):\n    store v0, v1\n    v100 = iconst.i64 0\n",
    );
    let (k, f) = run_src(&src);
    assert_eq!(k, 0, "{}", f.display());
}

#[test]
fn readonly_object_rejects() {
    unsafe { std::env::set_var("PLIRON_LOOPVERSION", "1") };
    let mut f = cranelift_reader::parse_functions(SHAPE).unwrap().remove(0);
    let obj = Value::from_u32(0);
    let noalias: FxHashSet<Value> = [obj].into_iter().collect();
    let scoped = FxHashSet::default();
    let nocap = FxHashMap::default();
    let deref: FxHashMap<Value, (u64, bool)> = [(obj, (48, false))].into_iter().collect();
    let target = pliron_clif_opt::target::Target::aarch64();
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let k = pliron_clif_opt::loopversion::run(&mut f, &mut an, &noalias, &scoped, &nocap, &deref, &target, "t");
    assert_eq!(k, 0, "{}", f.display());
}
