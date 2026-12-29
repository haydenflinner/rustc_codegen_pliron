//! Regression test for `PLIRON_INSFMA=1`: fold a full-width `insertlane`
//! chain of `fma(shared_a, w_k, extractlane(prev, k))` into a single vector
//! `fma(splat(shared_a), wvec, acc)` (CubeCL `direct_conv2d` `nin_1_nout_16`).

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::ldmerge;

fn verify(f: &Function) {
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| {
        panic!("verifier failed: {e}\n{f}");
    });
}

#[test]
fn folds_full_f32x4_insertlane_fma_chain() {
    let clif = "
function %f(f32x4, f32, f32, f32, f32, f32) -> f32x4 system_v {
block0(v0: f32x4, v1: f32, v2: f32, v3: f32, v4: f32, v5: f32):
    v10 = extractlane v0, 0
    v11 = fma v1, v2, v10
    v12 = insertlane v0, v11, 0
    v20 = extractlane v12, 1
    v21 = fma v1, v3, v20
    v22 = insertlane v12, v21, 1
    v30 = extractlane v22, 2
    v31 = fma v1, v4, v30
    v32 = insertlane v22, v31, 2
    v40 = extractlane v32, 3
    v41 = fma v1, v5, v40
    v42 = insertlane v32, v41, 3
    return v42
}";
    let mut f = parse_functions(clif).unwrap().remove(0);
    let n = ldmerge::merge_insertlane_fma(&mut f);
    verify(&f);
    let text = format!("{f}");
    assert_eq!(n, 1, "expected 1 folded insfma chain:\n{text}");
    assert!(
        text.contains("splat.f32x4") && text.contains("scalar_to_vector.f32x4"),
        "expected splat + scalar_to_vector:\n{text}"
    );
    assert!(
        !text.contains("extractlane"),
        "expected all extractlanes removed:\n{text}"
    );
    assert_eq!(
        text.matches("fma ").count(),
        1,
        "expected single vector fma:\n{text}"
    );
}

#[test]
fn rejects_mismatched_shared_scalar() {
    let clif = "
function %f(f32x4, f32, f32, f32, f32, f32, f32) -> f32x4 system_v {
block0(v0: f32x4, v1: f32, v2: f32, v3: f32, v4: f32, v5: f32, v6: f32):
    v10 = extractlane v0, 0
    v11 = fma v1, v2, v10
    v12 = insertlane v0, v11, 0
    v20 = extractlane v12, 1
    v21 = fma v1, v3, v20
    v22 = insertlane v12, v21, 1
    v30 = extractlane v22, 2
    v31 = fma v6, v4, v30
    v32 = insertlane v22, v31, 2
    v40 = extractlane v32, 3
    v41 = fma v1, v5, v40
    v42 = insertlane v32, v41, 3
    return v42
}";
    let mut f = parse_functions(clif).unwrap().remove(0);
    let n = ldmerge::merge_insertlane_fma(&mut f);
    verify(&f);
    assert_eq!(n, 0, "must not fold mismatched shared scalar:\n{f}");
}
