//! `maskbic` (`PLIRON_A64_MASKBIC=1`, aarch64): rewrite `x & ((1 << n) - 1)`
//! to `x & ~(-1 << n)` so AArch64 `band_not` lowers to `lsl; bic` without
//! `sub #1`, sharing one `iconst -1` across multiple extractions in a block.
//! Differentially checked against the CLIF interpreter.

use cranelift_codegen::Context;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn count_op(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

fn ensure_default_on() {
    if std::env::var_os("PLIRON_A64_MASKBIC").is_none() {
        unsafe { std::env::set_var("PLIRON_A64_MASKBIC", "1") };
    }
}

#[test]
fn rewrites_dynamic_low_mask_and_emits_bic() {
    ensure_default_on();
    // `peek_bits_triple`-like shape: both `iadd(ishl(1, n), -1)` and `isub(ishl(1, n), 1)`.
    let src = r#"
function %triple(i64, i8, i8) -> i64 {
block0(v0: i64, v1: i8, v2: i8):
    v3 = iconst.i64 1
    v4 = iconst.i64 -1
    v5 = ishl v3, v1
    v6 = iadd v5, v4
    v7 = band v0, v6
    v8 = ishl v3, v2
    v9 = isub v8, v3
    v10 = band v7, v9
    return v10
}
"#;
    let before: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::maskbic::run(&mut after);
    assert_eq!(k, 2, "expected 2 masks rewritten:\n{}", after.display());
    assert_eq!(count_op(&after, Opcode::Bnot), 2, "{after}");
    assert_eq!(count_op(&after, Opcode::Iadd), 0, "{after}");
    assert_eq!(count_op(&after, Opcode::Isub), 0, "{after}");
    assert_eq!(count_op(&after, Opcode::Ishl), 2, "{after}");

    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verifier::verify_function(&after, &flags).unwrap();
    let cfg = Config {
        trials: 512,
        ..Config::default()
    };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{after}");
    }

    // Verify AArch64 lowering emits `bic` and zero `sub`.
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup("aarch64-unknown-linux-gnu".parse().unwrap())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let mut ctx = Context::for_function(after);
    ctx.set_disasm(true);
    let code = ctx
        .compile(&*isa, &mut cranelift_codegen::control::ControlPlane::default())
        .unwrap();
    let dis = code.vcode.as_deref().unwrap();
    assert!(dis.contains("bic "), "expected bic in disasm:\n{dis}");
    assert!(!dis.contains("sub "), "unexpected sub in disasm:\n{dis}");
}

#[test]
fn skips_const_shift_and_non_band_mask_use() {
    ensure_default_on();
    let const_sh = r#"
function %const_sh(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 1
    v2 = iconst.i64 5
    v3 = ishl v1, v2
    v4 = isub v3, v1
    v5 = band v0, v4
    return v5
}
"#;
    let mut f1: Function = cranelift_reader::parse_functions(const_sh).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::maskbic::run(&mut f1), 0);

    // Mask also returned directly (non-band use) -> must not rewrite.
    let multi_use = r#"
function %multi(i64, i8) -> i64, i64 {
block0(v0: i64, v1: i8):
    v2 = iconst.i64 1
    v3 = ishl v2, v1
    v4 = isub v3, v2
    v5 = band v0, v4
    return v5, v4
}
"#;
    let mut f2: Function = cranelift_reader::parse_functions(multi_use).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::maskbic::run(&mut f2), 0);
}

#[test]
fn same_block_shls_used_in_reverse_band_order_preserve_dominance() {
    ensure_default_on();
    // Regression for brotli v7.0.0 (`rust-compression`) ICE:
    // `v5` (`ishl` #1) precedes `v7` (`ishl` #2) in `block0`, while `band` of
    // mask #2 precedes `band` of mask #1. `neg1_cache` keyed by `(shl_blk, ty)`
    // must insert `iconst -1` at the start of `shl_blk` so it dominates both
    // `ishl`s regardless of `band` discovery order.
    let src = r#"
function %rev_order(i64, i64, i8, i8) -> i64 {
block0(v0: i64, v1: i64, v2: i8, v3: i8):
    v4 = iconst.i64 1
    v5 = ishl v4, v2
    v6 = isub v5, v4
    v7 = ishl v4, v3
    v8 = isub v7, v4
    v9 = band v1, v8
    v10 = band v0, v6
    v11 = iadd v9, v10
    return v11
}
"#;
    let before: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::maskbic::run(&mut after);
    assert_eq!(k, 2, "expected 2 masks rewritten:\n{}", after.display());

    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verifier::verify_function(&after, &flags).unwrap();
    let cfg = Config {
        trials: 256,
        ..Config::default()
    };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{after}");
    }
}
