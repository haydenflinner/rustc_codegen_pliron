//! Tests for `PLIRON_INSLOAD=1` (`ldmerge::merge_insertlane_loads`).

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use pliron_clif_opt::ldmerge::merge_insertlane_loads;

fn verify(f: &Function) {
    let fb = settings::builder();
    let flags = settings::Flags::new(fb);
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| {
        panic!("verifier failed: {e}\n{f}");
    });
}

#[test]
fn merges_contiguous_f32x8_insertlane_chain() {
    let clif = "
function %f(i64) -> f32x8 system_v {
    const0 = 0x0000000000000000000000000000000000000000000000000000000000000000
block0(v0: i64):
    v1 = vconst.f32x8 const0
    v2 = load.f32 notrap v0
    v3 = load.f32 notrap v0+4
    v4 = load.f32 notrap v0+8
    v5 = load.f32 notrap v0+12
    v6 = load.f32 notrap v0+16
    v7 = load.f32 notrap v0+20
    v8 = load.f32 notrap v0+24
    v9 = load.f32 notrap v0+28
    v10 = insertlane v1, v2, 0
    v11 = insertlane v10, v3, 1
    v12 = insertlane v11, v4, 2
    v13 = insertlane v12, v5, 3
    v14 = insertlane v13, v6, 4
    v15 = insertlane v14, v7, 5
    v16 = insertlane v15, v8, 6
    v17 = insertlane v16, v9, 7
    return v17
}";
    let mut f = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let n = merge_insertlane_loads(&mut f);
    verify(&f);
    assert_eq!(n, 1);
    let text = format!("{f}");
    assert!(
        text.contains("load.f32x8 notrap little"),
        "expected wide load.f32x8:\n{text}"
    );
    assert!(!text.contains("insertlane"), "expected insertlanes gone:\n{text}");
    assert!(!text.contains("load.f32 "), "expected scalar loads gone:\n{text}");
}

#[test]
fn rejects_non_contiguous_and_intervening_store() {
    let non_contig = "
function %f(i64) -> f32x4 system_v {
    const0 = 0x00000000000000000000000000000000
block0(v0: i64):
    v1 = vconst.f32x4 const0
    v2 = load.f32 notrap v0
    v3 = load.f32 notrap v0+8
    v4 = load.f32 notrap v0+12
    v5 = load.f32 notrap v0+16
    v6 = insertlane v1, v2, 0
    v7 = insertlane v6, v3, 1
    v8 = insertlane v7, v4, 2
    v9 = insertlane v8, v5, 3
    return v9
}";
    let mut f = cranelift_reader::parse_functions(non_contig).unwrap().remove(0);
    assert_eq!(merge_insertlane_loads(&mut f), 0);

    let with_store = "
function %f(i64, i64, f32) -> f32x4 system_v {
    const0 = 0x00000000000000000000000000000000
block0(v0: i64, v1: i64, v2: f32):
    v3 = vconst.f32x4 const0
    v4 = load.f32 notrap v0
    v5 = load.f32 notrap v0+4
    v6 = load.f32 notrap v0+8
    v7 = load.f32 notrap v0+12
    store notrap v2, v1
    v8 = insertlane v3, v4, 0
    v9 = insertlane v8, v5, 1
    v10 = insertlane v9, v6, 2
    v11 = insertlane v10, v7, 3
    return v11
}";
    let mut f2 = cranelift_reader::parse_functions(with_store).unwrap().remove(0);
    assert_eq!(merge_insertlane_loads(&mut f2), 0);
}
