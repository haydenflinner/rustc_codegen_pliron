//! `PLIRON_MUL_SHL_FOLD=1`: folds `(x << k) * C` into `x * (C << k)`
//! (and `0` when `C << k` wraps to zero), matching LLVM on multiplicative
//! hashes such as `lz4_flex::HashTable4K::get_hash_at`.

use cranelift_codegen::ir::Opcode;

fn run_peep(src: &str) -> cranelift_codegen::ir::Function {
    unsafe {
        std::env::set_var("PLIRON_MUL_SHL_FOLD", "1");
    }
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let _ = pliron_clif_opt::clifpeep::iconst128(&mut f, true, false, false);
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    f
}

#[test]
fn mul_shl_folds_lz4_hash_and_zero_wrap() {
    let src = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 24
    v2 = ishl v0, v1
    v3 = iconst.i64 0x0000_00cf_1bbc_dcbb
    v4 = imul v2, v3
    return v4
}";
    let f = run_peep(src);
    let text = f.display().to_string();
    assert!(!text.contains("ishl"), "expected shift folded into multiplier:\n{text}");
    let want = (0x0000_00cf_1bbc_dcbbu64 << 24) as i64;
    assert!(
        text.contains(&format!("iconst.i64 {want}")),
        "expected folded multiplier {want} (0xcf1bbcdcbb000000):\n{text}"
    );

    // Commuted operand order (`C * (x << 2)`) on i32 where `C << 2` wraps to 0.
    let src_zero = "function %g(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 2
    v2 = ishl v0, v1
    v3 = iconst.i32 0x4000_0000
    v4 = imul v3, v2
    return v4
}";
    let g = run_peep(src_zero);
    let gtext = g.display().to_string();
    let has_imul = g
        .layout
        .blocks()
        .flat_map(|b| g.layout.block_insts(b))
        .any(|i| g.dfg.insts[i].opcode() == Opcode::Imul);
    assert!(!has_imul, "expected zero-wrapped product folded:\n{gtext}");
    assert!(gtext.contains("iconst.i32 0"), "{gtext}");
}
