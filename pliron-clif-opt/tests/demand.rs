//! demand: under serde_json's SWAR mask (`0x8080..`), `c ^ 0xdd..` and
//! `c ^ 0xa3..` (folded `!(c ^ 0x22..)`, `!(c ^ 0x5c..)`) read only bits
//! where they equal `!c`; they become `bnot c` and the three `band`s
//! factor into one. A constant that differs from `!c`/`c` on a demanded
//! bit stays. Differentially checked.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

const SRC: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0xdfdf_dfdf_dfdf_dfe0
    v2 = iadd v0, v1
    v3 = bnot v0
    v4 = band v2, v3
    v5 = iconst.i64 0x2222_2222_2222_2222
    v6 = bxor v0, v5
    v7 = iconst.i64 0xfefe_fefe_fefe_feff
    v8 = iadd v6, v7
    v9 = iconst.i64 0xdddd_dddd_dddd_dddd
    v10 = bxor v0, v9
    v11 = band v8, v10
    v12 = iconst.i64 0x5c5c_5c5c_5c5c_5c5c
    v13 = bxor v0, v12
    v14 = iadd v13, v7
    v15 = iconst.i64 0xa3a3_a3a3_a3a3_a3a3
    v16 = bxor v0, v15
    v17 = band v14, v16
    v18 = bor v4, v11
    v19 = bor v17, v18
    v20 = iconst.i64 0x8080_8080_8080_8080
    v21 = band v19, v20
    return v21
}";

/// Live `op` insts (result used); the rewrite leaves dead ones for DCE.
fn count(f: &Function, op: Opcode) -> usize {
    let used: std::collections::HashSet<_> = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .flat_map(|i| f.dfg.inst_values(i).map(|v| f.dfg.resolve_aliases(v)).collect::<Vec<_>>())
        .collect();
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op && used.contains(&f.dfg.first_result(i)))
        .count()
}

fn run(src: &str) -> (Function, Function) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    pliron_clif_opt::demand::run(&mut after);
    cranelift_codegen::verify_function(&after, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();
    let s = check(&before, &after, &Facts::default(), &Config { trials: 256, ..Config::default() })
        .unwrap_or_else(|m| panic!("{m}\n{}", after.display()));
    assert!(s.compared > 0);
    (before, after)
}

#[test]
fn swar_nots_share_one_band() {
    let (before, after) = run(SRC);
    assert_eq!(count(&before, Opcode::Band), 4);
    // The three `x & !c` terms factor: one `band` with `!c`, plus the mask.
    assert_eq!(count(&after, Opcode::Band), 2, "{}", after.display());
}

#[test]
fn constant_clear_on_demanded_bits_is_the_value() {
    // 0x5d.. has bit 7 clear in every byte: under the mask `c ^ 0x5d..`
    // reads like `c` itself (and `c ^ 0xa3..` still becomes `!c`).
    let src = SRC.replace("0xdddd_dddd_dddd_dddd", "0x5d5d_5d5d_5d5d_5d5d");
    let (before, after) = run(&src);
    assert_eq!(count(&after, Opcode::Bxor), count(&before, Opcode::Bxor) - 2, "{}", after.display());
}

#[test]
fn constant_mixed_on_demanded_bits_stays() {
    // Bit 7 set in some bytes only: neither `c` nor `!c` on those bits;
    // only `c ^ 0xa3..` goes.
    let src = SRC.replace("0xdddd_dddd_dddd_dddd", "0xdd5d_dddd_dddd_dddd");
    let (before, after) = run(&src);
    assert_eq!(count(&after, Opcode::Bxor), count(&before, Opcode::Bxor) - 1, "{}", after.display());
}

// httparse's `match_header_value_char_8_swar`: the unmasked `lt | eq_del`
// feeds both `band 0x8080_8080` and `offsetnz`'s byte-0 check
// `icmp eq (band (ireduce.i8 raw), -128), 0` (or `icmp ule (band raw, 255), 127`).
const HTTPARSE_IREDUCE_SRC: &str = "function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 0x2020_2020
    v2 = isub v0, v1
    v3 = bnot v0
    v4 = band v2, v3
    v5 = iconst.i32 0x7f7f_7f7f
    v6 = bxor v0, v5
    v7 = iconst.i32 0x0101_0101
    v8 = isub v6, v7
    v9 = iconst.i32 -2139062144
    v10 = bxor v0, v9
    v11 = band v8, v10
    v12 = bor v4, v11
    v13 = band v12, v9
    v14 = ireduce.i8 v12
    v15 = iconst.i8 -128
    v16 = band v14, v15
    v17 = iconst.i8 0
    v18 = icmp eq v16, v17
    v19 = uextend.i32 v18
    v20 = bor v13, v19
    return v20
}";

const HTTPARSE_ICMP_SRC: &str = "function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 0x2020_2020
    v2 = isub v0, v1
    v3 = bnot v0
    v4 = band v2, v3
    v5 = iconst.i32 0x7f7f_7f7f
    v6 = bxor v0, v5
    v7 = iconst.i32 0x0101_0101
    v8 = isub v6, v7
    v9 = iconst.i32 -2139062144
    v10 = bxor v0, v9
    v11 = band v8, v10
    v12 = bor v4, v11
    v13 = band v12, v9
    v14 = iconst.i32 255
    v15 = band v12, v14
    v16 = iconst.i32 127
    v17 = icmp ule v15, v16
    v18 = uextend.i32 v17
    v19 = bor v13, v18
    return v19
}";

fn run_ext(src: &str, ext: bool) -> (Function, Function) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    pliron_clif_opt::demand::run_with_ext(&mut after, ext);
    cranelift_codegen::verify_function(
        &after,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap();
    let s = check(
        &before,
        &after,
        &Facts::default(),
        &Config { trials: 512, ..Config::default() },
    )
    .unwrap_or_else(|m| panic!("{m}\n{}", after.display()));
    assert!(s.compared > 0);
    (before, after)
}

#[test]
fn ext_factors_swar_through_ireduce_band_128() {
    let (b_off, a_off) = run_ext(HTTPARSE_IREDUCE_SRC, false);
    assert_eq!(count(&a_off, Opcode::Bxor), count(&b_off, Opcode::Bxor), "ext=false must not rewrite");
    assert_eq!(count(&a_off, Opcode::Band), count(&b_off, Opcode::Band));

    let (b_on, a_on) = run_ext(HTTPARSE_IREDUCE_SRC, true);
    assert_eq!(count(&a_on, Opcode::Bxor), count(&b_on, Opcode::Bxor) - 1, "{}", a_on.display());
    assert_eq!(count(&a_on, Opcode::Band), count(&b_on, Opcode::Band) - 1, "{}", a_on.display());
}

#[test]
fn ext_factors_swar_through_icmp_ule_127() {
    let (b_off, a_off) = run_ext(HTTPARSE_ICMP_SRC, false);
    assert_eq!(count(&a_off, Opcode::Bxor), count(&b_off, Opcode::Bxor), "ext=false must not rewrite");

    let (b_on, a_on) = run_ext(HTTPARSE_ICMP_SRC, true);
    assert_eq!(count(&a_on, Opcode::Bxor), count(&b_on, Opcode::Bxor) - 1, "{}", a_on.display());
    assert_eq!(count(&a_on, Opcode::Band), count(&b_on, Opcode::Band) - 1, "{}", a_on.display());
}

#[test]
fn ext_keeps_xor_when_icmp_reads_low_bits() {
    // `<=u 126` depends on bit 0..6 as well, so `v12`'s low bits stay demanded.
    let src = HTTPARSE_ICMP_SRC.replace("iconst.i32 127", "iconst.i32 126");
    let (b_on, a_on) = run_ext(&src, true);
    assert_eq!(count(&a_on, Opcode::Bxor), count(&b_on, Opcode::Bxor), "{}", a_on.display());
}

// Post-`mergechain` shape in httparse: `v12` flows across `brif` into a
// block parameter of `block2` before `ireduce.i8; band -128`.
const HTTPARSE_BRIF_PARAM_SRC: &str = "function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 0x2020_2020
    v2 = isub v0, v1
    v3 = bnot v0
    v4 = band v2, v3
    v5 = iconst.i32 0x7f7f_7f7f
    v6 = bxor v0, v5
    v7 = iconst.i32 0x0101_0101
    v8 = isub v6, v7
    v9 = iconst.i32 -2139062144
    v10 = bxor v0, v9
    v11 = band v8, v10
    v12 = bor v4, v11
    v13 = band v12, v9
    v14 = iconst.i32 0
    v15 = icmp eq v13, v14
    brif v15, block1, block2(v12, v13)

block1:
    v16 = iconst.i32 4
    return v16

block2(v17: i32, v18: i32):
    v19 = ireduce.i8 v17
    v20 = iconst.i8 -128
    v21 = band v19, v20
    v22 = iconst.i8 0
    v23 = icmp eq v21, v22
    v24 = uextend.i32 v23
    v25 = bor v18, v24
    return v25
}";

#[test]
fn ext_factors_swar_across_brif_block_param() {
    let (b_off, a_off) = run_ext(HTTPARSE_BRIF_PARAM_SRC, false);
    assert_eq!(count(&a_off, Opcode::Bxor), count(&b_off, Opcode::Bxor), "ext=false must not rewrite");

    let (b_on, a_on) = run_ext(HTTPARSE_BRIF_PARAM_SRC, true);
    assert_eq!(count(&a_on, Opcode::Bxor), count(&b_on, Opcode::Bxor) - 1, "{}", a_on.display());
    assert_eq!(count(&a_on, Opcode::Band), count(&b_on, Opcode::Band) - 1, "{}", a_on.display());
}
