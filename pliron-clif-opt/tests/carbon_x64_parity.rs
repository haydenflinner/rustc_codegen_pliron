//! x86-64 lowering, egraph, placement, and Win64 Tail ABI regressions.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use std::str::FromStr;

fn isa_for_triple(triple: &str, enable_sse41: bool) -> std::sync::Arc<dyn TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let t = target_lexicon::Triple::from_str(triple).unwrap();
    let mut isa_b = cranelift_codegen::isa::lookup(t).unwrap();
    if enable_sse41 {
        isa_b.enable("has_sse41").unwrap();
    }
    isa_b.finish(flags).unwrap()
}

fn compile_disasm_and_size(triple: &str, enable_sse41: bool, clif: &str) -> (String, usize) {
    let isa = isa_for_triple(triple, enable_sse41);
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let cc = ctx.compiled_code().unwrap();
    (cc.vcode.clone().unwrap(), cc.code_buffer().len())
}

#[test]
fn dominance_add_reassoc_hoists_invariant_probe_base() {
    // Mirrors miniz_oxide `compress_inner`'s unrolled hash-chain probe address:
    // `dict_base + ((probe_pos + match_len) + (-1))` across probes where
    // `dict_base` (v0) and `match_len` (v1) dominate per-probe `probe_pos`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %probe(i64, i64, i64, i16) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i16):
    jump block1(v2)

block1(v4: i64):
    v5 = uload16.i64 notrap v4
    v100 = iconst.i64 0x7fff
    v6 = band.i64 v5, v100
    v7 = iadd.i64 v1, v6
    v8 = iconst.i64 -1
    v9 = iadd.i64 v7, v8
    v10 = iadd.i64 v0, v9
    v11 = load.i16 notrap v10
    v12 = icmp eq v11, v3
    brif v12, block4(v6), block2(v6)

block2(v13: i64):
    v101 = iconst.i64 1
    v14 = ishl.i64 v13, v101
    v15 = iadd.i64 v4, v14
    v16 = uload16.i64 notrap v15
    v102 = iconst.i64 0x7fff
    v17 = band.i64 v16, v102
    v18 = iadd.i64 v17, v1
    v19 = iconst.i64 -1
    v20 = iadd.i64 v18, v19
    v21 = iadd.i64 v0, v20
    v22 = load.i16 notrap v21
    v23 = icmp eq v22, v3
    brif v23, block4(v17), block3(v15)

block3(v24: i64):
    v25 = icmp ne v24, v0
    brif v25, block1(v24), block4(v24)

block4(v26: i64):
    return v26
}",
    );
    // `v0 + v1` should be computed once in block0; the two probes fold `-1`
    // directly into `-1(base, probe)` with no per-probe `leaq` for `v1 + probe`.
    let lea_count = asm.matches("lea").count();
    assert!(
        lea_count <= 2,
        "expected invariant base+len sum to hoist without per-probe lea (got {lea_count}):\n{asm}"
    );
}

#[test]
fn select_with_known_nonzero_arms_folds_eq_zero_to_boolean_and() {
    // Mirrors `regex_syntax::try_is_word_character` Result<bool, bool> niche check:
    // `eq(select(c1, select(c2, 0, select(c3, 2, 255)), select(c3, 2, 255)), 0)`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %niche_range(i32, i32, i32, i8) -> i8 system_v {
block0(v0: i32, v1: i32, v2: i32, v3: i8):
    v4 = icmp ule v1, v0
    v5 = icmp ule v0, v2
    v6 = iconst.i8 0
    v7 = iconst.i8 2
    v8 = iconst.i8 255
    v9 = select.i8 v3, v7, v8
    v10 = select.i8 v5, v6, v9
    v11 = select.i8 v4, v10, v9
    v12 = icmp eq v11, v6
    return v12
}",
    );
    assert!(
        !asm.contains("cmov"),
        "niche-nonzero select==0 should fold to boolean ops without cmov:\n{asm}"
    );
}

#[test]
fn dominance_add_reassoc_preserves_multi_use_and_prehoisted_adds() {
    // Mirrors `compress_inner`'s hash-insertion loop:
    // 1. `pos = dict_pos + idx` has multiple uses (stored + indexed) and must
    //    NOT be reassociated into `(dict_base + dict_pos) + idx` alongside `pos`.
    // 2. `(dict_base + 0x1_0000_0000) + idx` has `dict_base` strictly dominating
    //    `idx` with a >32-bit offset and must stay hoisted in `block0`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %hash_insert(i64, i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v10 = iconst.i64 0x1_0000_0000
    v11 = iadd.i64 v0, v10
    jump block1(v2)

block1(v4: i64):
    v5 = iadd.i64 v1, v4
    store notrap v5, v3
    v6 = iadd.i64 v0, v5
    v7 = uload8.i64 notrap v6
    v8 = iadd.i64 v11, v4
    v9 = uload8.i64 notrap v8
    v12 = iadd.i64 v7, v9
    v13 = iconst.i64 1
    v14 = iadd.i64 v4, v13
    v15 = iconst.i64 0x10000
    v16 = icmp ult v14, v15
    brif v16, block1(v14), block2(v12)

block2(v17: i64):
    return v17
}",
    );
    let block1_asm = asm
        .split("block1:")
        .nth(1)
        .unwrap_or(&asm)
        .split("block3:")
        .next()
        .unwrap_or("");
    assert!(
        !block1_asm.contains("4294967296") && !block1_asm.contains("0x100000000"),
        "pre-hoisted `dict_base + 0x1_0000_0000` must remain hoisted out of block1:\n{asm}"
    );
    assert_eq!(
        block1_asm.matches("lea").count(),
        2,
        "expected only `pos = dict_pos + idx` and `idx + 1` leas in block1 without duplicating multi-use sum:\n{asm}"
    );
}

#[test]
fn select_zero_eq_does_not_expand_runtime_value_select() {
    // Mirrors `tiny_skia` pixel alpha check `select(mask_cond, src_alpha, 255) == 0`:
    // `src_alpha` is an arbitrary runtime value (not a `{0, nonzero}` niche tree),
    // so `PLIRON_SELECT_ZERO_EQ` must leave `cmov` intact rather than emitting
    // two `setcc`s + `and`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %alpha_zero(i8, i32) -> i8 system_v {
block0(v0: i8, v1: i32):
    v2 = iconst.i32 255
    v3 = iconst.i32 0
    v4 = select.i32 v0, v1, v2
    v5 = icmp eq v4, v3
    return v5
}",
    );
    assert!(
        asm.contains("cmov"),
        "runtime-data select==0 should keep cmov rather than dual-setcc expansion:\n{asm}"
    );
}

#[test]
fn reloadfold_folds_immediate_cmp_and_self_test_into_spill_slot() {
    // Load 9 non-sinkable values before a clobbering call (exceeding the 6
    // SysV callee-saved GPRs so at least 3 spill to `%rsp` stack slots), then
    // compare each against an immediate (`42`) or zero (`0`) after the call.
    // Dead spill reloads must fold directly into `cmpq $imm, off(%rsp)`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %spill_cmp(i64) -> i64 system_v {
    sig0 = () system_v
    fn0 = %callee sig0

block0(v0: i64):
    v1 = load.i64 notrap v0
    v2 = load.i64 notrap v0+8
    v3 = load.i64 notrap v0+16
    v4 = load.i64 notrap v0+24
    v5 = load.i64 notrap v0+32
    v6 = load.i64 notrap v0+40
    v7 = load.i64 notrap v0+48
    v8 = load.i64 notrap v0+56
    v9 = load.i64 notrap v0+64
    call fn0()
    v10 = iconst.i64 42
    v11 = iconst.i64 0
    v21 = icmp eq v1, v10
    v22 = icmp eq v2, v10
    v23 = icmp eq v3, v10
    v24 = icmp eq v4, v10
    v25 = icmp eq v5, v11
    v26 = icmp eq v6, v11
    v27 = icmp eq v7, v11
    v28 = icmp eq v8, v11
    v29 = icmp eq v9, v10
    v31 = uextend.i64 v21
    v32 = uextend.i64 v22
    v33 = uextend.i64 v23
    v34 = uextend.i64 v24
    v35 = uextend.i64 v25
    v36 = uextend.i64 v26
    v37 = uextend.i64 v27
    v38 = uextend.i64 v28
    v39 = uextend.i64 v29
    v40 = iadd.i64 v31, v32
    v41 = iadd.i64 v40, v33
    v42 = iadd.i64 v41, v34
    v43 = iadd.i64 v42, v35
    v44 = iadd.i64 v43, v36
    v45 = iadd.i64 v44, v37
    v46 = iadd.i64 v45, v38
    v47 = iadd.i64 v46, v39
    return v47
}",
    );
    let folded_cmps = asm
        .lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("cmpq $") && t.contains("(%rsp)")
        })
        .count();
    assert!(
        folded_cmps >= 3,
        "expected >=3 spilled immediate/zero compares to fold into `cmpq $imm, off(%rsp)` (got {folded_cmps}):\n{asm}"
    );
}

#[test]
fn band_masks_use_movzx_and_32bit_andl() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %masks(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0xffff
    v4 = band.i64 v0, v3
    v5 = iconst.i64 0xff
    v6 = band.i64 v1, v5
    v7 = iconst.i64 0x7fff
    v8 = band.i64 v2, v7
    v9 = iadd.i64 v4, v6
    v10 = iadd.i64 v9, v8
    return v10
}",
    );
    assert!(asm.contains("movzwl"), "expected movzwl for & 0xffff:\n{asm}");
    assert!(asm.contains("movzbl"), "expected movzbl for & 0xff:\n{asm}");
    assert!(
        !asm.contains("andq"),
        "positive 32-bit masks on i64 should use andl/movzx without REX.W andq:\n{asm}"
    );
}

#[test]
fn i16_bit_test_avoids_0x66_testw_lcp_stall_and_narrows_low_byte() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %huff_test(i16, i64) -> i64 system_v {
block0(v0: i16, v1: i64):
    v2 = iconst.i16 -32768
    v3 = band.i16 v0, v2
    brif v3, block1, block2

block1:
    v4 = iconst.i64 3
    v5 = band.i64 v1, v4
    brif v5, block3, block2

block2:
    v6 = iconst.i64 0
    return v6

block3:
    v7 = iconst.i64 1
    return v7
}",
    );
    assert!(
        !asm.contains("testw"),
        "16-bit register immediate test should widen to testl to avoid 0x66 LCP stall:\n{asm}"
    );
    assert!(asm.contains("testl"), "expected testl for 0x8000 mask:\n{asm}");
    assert!(asm.contains("testb"), "expected testb for low-byte mask:\n{asm}");
}

#[test]
fn baseline_sse2_i32x4_gather_uses_balanced_punpck_tree() {
    let (asm_sse2, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %gather4(i32, i32, i32, i32) -> i32x4 system_v {
block0(v0: i32, v1: i32, v2: i32, v3: i32):
    v4 = splat.i32x4 v0
    v5 = insertlane.i32x4 v4, v1, 1
    v6 = insertlane.i32x4 v5, v2, 2
    v7 = insertlane.i32x4 v6, v3, 3
    return v7
}",
    );
    assert!(
        !asm_sse2.contains("pshufd") && !asm_sse2.contains("shufps"),
        "SSE2 4-lane gather should use punpckldq+punpcklqdq instead of pshufd+shufps:\n{asm_sse2}"
    );
    assert_eq!(asm_sse2.matches("punpckldq").count(), 2, "expected 2 punpckldq:\n{asm_sse2}");
    assert_eq!(asm_sse2.matches("punpcklqdq").count(), 1, "expected 1 punpcklqdq:\n{asm_sse2}");

    let (asm_sse41, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        true,
        "
function %gather4_sse41(i32, i32, i32, i32) -> i32x4 system_v {
block0(v0: i32, v1: i32, v2: i32, v3: i32):
    v4 = splat.i32x4 v0
    v5 = insertlane.i32x4 v4, v1, 1
    v6 = insertlane.i32x4 v5, v2, 2
    v7 = insertlane.i32x4 v6, v3, 3
    return v7
}",
    );
    assert!(
        !asm_sse41.contains("pshufd"),
        "SSE4.1 4-lane gather should elide dead pshufd splat:\n{asm_sse41}"
    );
    assert_eq!(asm_sse41.matches("pinsrd").count(), 3, "expected 3 pinsrd:\n{asm_sse41}");
}

#[test]
fn f32x4_gather_from_scalar_loads_avoids_128bit_sink_and_shufps_chain() {
    // Regression for tiny_skia_path: `b` and `d` are 32-bit `load.f32`s and
    // must materialize via `movss` (`put_in_xmm`), never `put_in_xmm_mem_128`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %gather_f32x4(i64) -> f32x4 system_v {
block0(v0: i64):
    v1 = load.f32 notrap v0
    v2 = load.f32 notrap v0+8
    v3 = load.f32 notrap v0+16
    v4 = load.f32 notrap v0+24
    v5 = splat.f32x4 v1
    v6 = insertlane.f32x4 v5, v2, 1
    v7 = insertlane.f32x4 v6, v3, 2
    v8 = insertlane.f32x4 v7, v4, 3
    return v8
}",
    );
    assert_eq!(asm.matches("unpcklps").count(), 2, "expected 2 unpcklps:\n{asm}");
    assert_eq!(asm.matches("movlhps").count(), 1, "expected 1 movlhps:\n{asm}");
    assert!(!asm.contains("shufps"), "expected no serial shufps chain:\n{asm}");
}

#[test]
fn win64_tail_callconv_avoids_callee_saved_xmm6_7_when_xmm0_5_suffice() {
    // 6 live f32 values across an inner block (no calls): fits in volatile
    // xmm0..xmm5 without touching callee-saved xmm6..xmm15 on Windows Tail.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-pc-windows-msvc",
        false,
        "
function %win_tail_xmm(i64) -> f32 tail {
block0(v0: i64):
    v1 = load.f32 notrap v0
    v2 = load.f32 notrap v0+4
    v3 = load.f32 notrap v0+8
    v4 = load.f32 notrap v0+12
    v5 = load.f32 notrap v0+16
    v6 = load.f32 notrap v0+20
    v7 = fadd.f32 v1, v2
    v8 = fadd.f32 v3, v4
    v9 = fadd.f32 v5, v6
    v10 = fmul.f32 v7, v8
    v11 = fadd.f32 v10, v9
    v12 = fsub.f32 v11, v1
    v13 = fsub.f32 v12, v3
    v14 = fsub.f32 v13, v5
    return v14
}",
    );
    assert!(
        !asm.contains("%xmm6") && !asm.contains("%xmm7"),
        "Windows CallConv::Tail should prefer volatile xmm0-5 before callee-saved xmm6-7:\n{asm}"
    );
}

#[test]
fn latch_eq_shift_eliminates_backedge_copy_in_counted_loop() {
    // Mirrors `compress_inner`'s 3-probe loop latch:
    // `v_next = iadd.i32 v_iv, -1; v_cmp = icmp ne v_iv, 2; brif v_cmp, loop(v_next), exit`.
    // Shifting `v_iv != 2` -> `v_next != 1` kills `v_iv` at `v_next`, allowing
    // in-place `addl $-1, %reg` with no two-register `lea` + backedge `mov`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %probe_latch(i64, i32) -> i64 system_v {
block0(v0: i64, v1: i32):
    jump block1(v0, v1)

block1(v2: i64, v3: i32):
    v4 = uload16.i64 notrap v2
    v5 = icmp eq v4, v0
    brif v5, block3(v4), block2

block2:
    v6 = iconst.i64 2
    v7 = iadd.i64 v2, v6
    v8 = iconst.i32 -1
    v9 = iadd.i32 v3, v8
    v10 = iconst.i32 2
    v11 = icmp ne v3, v10
    brif v11, block1(v7, v9), block3(v7)

block3(v12: i64):
    return v12
}",
    );
    assert!(
        asm.contains("cmpl $1,") || asm.contains("cmpl $0x1,"),
        "expected latch compare shifted from `$2` to `$1` on updated IV:\n{asm}"
    );
    let latch_section = asm
        .split("; block2")
        .nth(1)
        .and_then(|s| s.split("\nblock").next())
        .unwrap_or("");
    assert!(
        !latch_section.is_empty() && !latch_section.contains("mov"),
        "expected in-place latch update with zero register copy in block2:\n{asm}"
    );
}

#[test]
fn latch_eq_shift_handles_dual_sibling_latches_sharing_header_iv() {
    // Mirrors `compress_inner`'s nested 3-probe loop where the header `v_chain`
    // IV (`v4`) is decremented and compared against `2` in TWO sibling latches
    // (`block3` returning to inner header `block2`, and `block4` returning to
    // outer header `block1`), giving `v4` 4 global uses (2 per latch) while
    // `v4` is dead on exit from each latch. Both latches must shift `$2` -> `$1`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %dual_latch(i64, i32, i64) -> i64 system_v {
block0(v0: i64, v1: i32, v2: i64):
    jump block1(v0, v1)

block1(v3: i64, v4: i32):
    jump block2(v3, v4)

block2(v5: i64, v6: i32):
    v7 = uload16.i64 notrap v5
    v8 = icmp eq v7, v2
    brif v8, block4, block3

block3:
    v9 = iconst.i64 2
    v10 = iadd.i64 v5, v9
    v11 = iconst.i32 -1
    v12 = iadd.i32 v6, v11
    v13 = iconst.i32 2
    v14 = icmp ne v6, v13
    brif v14, block2(v10, v12), block5(v10)

block4:
    v15 = iconst.i64 4
    v16 = iadd.i64 v5, v15
    v17 = iconst.i32 -1
    v18 = iadd.i32 v6, v17
    v19 = iconst.i32 2
    v20 = icmp ne v6, v19
    brif v20, block1(v16, v18), block5(v16)

block5(v21: i64):
    return v21
}",
    );
    assert!(
        !asm.contains("cmpl $2,") && !asm.contains("cmpl $0x2,"),
        "expected both sibling latches to shift `cmpl $2` -> `cmpl $1`:\n{asm}"
    );
}

#[test]
fn guard_hoist_lifts_loop_invariant_guard_past_notrap_header_guards() {
    // Mirrors `compress_inner`'s 3-guard entry chain (`uload16 == 0 -> exit`,
    // `dist > max_dist -> exit`, `match_len >= 0x103 -> exit`): `match_len` (v1)
    // is loop-invariant and all three guards exit to `block4(v0)` with zero
    // side effects, so `v1 >= 0x103` must hoist into the preheader (`block0`).
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %guard_chain(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0)

block1(v3: i64):
    v4 = uload16.i64 notrap v3
    v5 = iconst.i64 0
    v6 = icmp eq v4, v5
    brif v6, block4(v0), block2

block2:
    v7 = icmp ugt v4, v2
    brif v7, block4(v0), block3

block3:
    v8 = iconst.i64 0x103
    v9 = icmp uge v1, v8
    brif v9, block4(v0), block5

block5:
    v10 = iconst.i64 2
    v11 = iadd.i64 v3, v10
    v12 = icmp ne v11, v2
    brif v12, block1(v11), block4(v0)

block4(v13: i64):
    return v13
}",
    );
    let pre_asm = asm.split("block1:").next().unwrap_or("");
    let post_asm = asm.split("block1:").nth(1).unwrap_or("");
    assert!(
        pre_asm.contains("0x103") || pre_asm.contains("259"),
        "expected invariant `0x103` guard hoisted into preheader before loop:\n{asm}"
    );
    assert!(
        !post_asm.contains("0x103") && !post_asm.contains("259"),
        "expected invariant `0x103` guard removed from loop body:\n{asm}"
    );
}

#[test]
fn guard_hoist_skips_non_lcssa_loop_exit_using_header_value() {
    // Regression test (`aho-corasick` EntryLivein): when `block4` is dominated
    // by `block1` and directly uses SSA values defined inside the loop (`v3`,
    // `v4`) without taking them as block parameters, hoisting `block2`'s
    // invariant guard into `block0 -> block4` would bypass `block1` and break
    // SSA dominance. `guard_hoist` must leave such non-LCSSA loops untouched.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %non_lcssa_guard(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0)

block1(v3: i64):
    v4 = uload16.i64 notrap v3
    v5 = iconst.i64 0
    v6 = icmp eq v4, v5
    brif v6, block4, block2

block2:
    v8 = iconst.i64 0x103
    v9 = icmp uge v1, v8
    brif v9, block4, block5

block5:
    v10 = iconst.i64 2
    v11 = iadd.i64 v3, v10
    v12 = icmp ne v11, v2
    brif v12, block1(v11), block4

block4:
    v13 = iadd.i64 v3, v4
    return v13
}",
    );
    assert!(
        asm.contains("retq"),
        "non-LCSSA loop exit must compile cleanly without breaking SSA dominance:\n{asm}"
    );
}

#[test]
fn x64_zero_flags_folds_dead_flag_mov0_to_xor_and_preserves_flagdup() {
    // 1. Passing `0` as a block argument (`gen_zero`) where flags are dead
    //    before `jmp`/`ret` must emit compact `xorl` instead of `movl $0`.
    let (asm_dead, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %zero_edge(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = icmp eq v0, v1
    brif v3, block1, block2(v2)

block1:
    v4 = iadd.i64 v0, v1
    jump block2(v4)

block2(v5: i64):
    return v5
}",
    );
    assert!(
        !asm_dead.contains("movl $0,") && !asm_dead.contains("movl $0x0,"),
        "dead-flag zero block argument should fold `movl $0` to `xorl`:\n{asm_dead}"
    );

    // 2. Mirrors `try_is_word_character`: `iconst 0` materialized between two
    //    `select`s sharing the same `icmp ule v0, v1` condition must switch from
    //    flag-clobbering `xorl` to `movl $0` so `PLIRON_FLAGDUP` elides the
    //    second `cmp`.
    let (asm_dup, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %two_cmovs_with_zero(i32, i32, i64, i64, i64) -> i64 system_v {
block0(v0: i32, v1: i32, v2: i64, v3: i64, v4: i64):
    v5 = icmp ule v0, v1
    v6 = iconst.i64 0x638
    v7 = select.i64 v5, v2, v6
    v8 = iconst.i64 0xc7
    v9 = select.i64 v5, v3, v8
    v10 = iconst.i64 0
    v11 = select.i64 v5, v4, v10
    v12 = iadd.i64 v7, v9
    v13 = iadd.i64 v12, v11
    return v13
}",
    );
    let cmpl_count = asm_dup.matches("cmpl").count();
    assert_eq!(
        cmpl_count, 1,
        "expected single `cmpl` across all three selects without `xorl` clobbering flags (got {cmpl_count}):\n{asm_dup}"
    );
}

#[test]
fn stack_slot_byte_fwd_eliminates_unaligned_option_chunk_store_reload_stalls() {
    // Mirrors `miniz_oxide::inflate::core::decompress_fast`'s 5-byte
    // `Option<[u8; 4]>` refill (`store.i32 word, ss0+1; store.i8 0, ss0;
    // lo = load.i32 ss0; hi = load.i8 ptr+3; store.i32 lo, ss1; store.i8 hi, ss1+4;
    // brif (ireduce.i8(lo) & 1), none, some { load.i32 ss1+1 }`):
    // byte-level forwarding + egraph + constant-brif folding must collapse the
    // entire sequence to a single 32-bit load + shift + or with zero stack frame
    // accesses and zero discriminant tests.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %option_chunk_refill(i64, i64, i32) -> i64 system_v {
    ss0 = explicit_slot 8, align = 8
    ss1 = explicit_slot 8, align = 8

block0(v0: i64, v1: i64, v2: i32):
    v3 = stack_addr.i64 ss0
    v4 = stack_addr.i64 ss1
    v5 = load.i32 notrap v0
    store notrap v5, v3+1
    v6 = iconst.i8 0
    store notrap v6, v3
    v7 = load.i32 notrap v3
    v8 = load.i8 notrap v0+3
    store notrap v7, v4
    store notrap v8, v4+4
    v9 = ireduce.i8 v7
    v10 = iconst.i8 1
    v11 = band.i8 v9, v10
    brif v11, block1, block2

block1:
    jump block3(v1)

block2:
    v12 = load.i32 notrap v4+1
    v13 = uextend.i64 v12
    v14 = ishl.i64 v13, v2
    v15 = bor.i64 v1, v14
    jump block3(v15)

block3(v16: i64):
    return v16
}",
    );
    assert!(
        !asm.contains("(%rsp)"),
        "expected all non-escaping 5-byte Option<[u8;4]> stack stores/loads eliminated:\n{asm}"
    );
    assert!(
        !asm.contains("testb"),
        "expected constant Some discriminant test folded away completely:\n{asm}"
    );
}

#[test]
fn cold_join_param_proj_eliminates_per_probe_mask_copies_in_hash_chain() {
    // Mirrors `miniz_oxide::deflate::core::compress_inner`'s unrolled hash-chain
    // probes: each probe computes `masked = probe & 0x7fff`, then branches on
    // match equality to `block3(probe, dist)` where `probe` is only used via
    // `probe & 0x7fff` across `block3` and its dominated `block8`. Forwarding
    // precomputed `masked` kills `probe` at `probe & 0x7fff` in each probe and
    // eliminates the duplicate post-join `0x7fff` masks.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %hash_probes(i64, i64, i64, i64, i16, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i16, v5: i64):
    v7 = iconst.i64 0xffff
    v8 = iconst.i64 0x7fff
    v10 = uload16.i64 notrap v1
    jump block6(v10)

block6(v36: i64):
    v11 = isub.i64 v0, v36
    v12 = band.i64 v11, v7
    v13 = icmp ugt v12, v5
    brif v13, block4(v0), block1

block1:
    v14 = band.i64 v36, v8
    v15 = iadd.i64 v2, v14
    v16 = load.i16 notrap v15-1
    v17 = icmp eq v16, v4
    brif v17, block3(v36, v12), block2

block2:
    v18 = iadd.i64 v14, v14
    v19 = iadd.i64 v3, v18
    v20 = uload16.i64 notrap v19
    v21 = isub.i64 v0, v20
    v22 = band.i64 v21, v7
    v23 = icmp ugt v22, v5
    brif v23, block4(v0), block5

block5:
    v24 = band.i64 v20, v8
    v25 = iadd.i64 v2, v24
    v26 = load.i16 notrap v25-1
    v27 = icmp eq v26, v4
    brif v27, block3(v20, v22), block7

block7:
    v37 = iadd.i64 v24, v24
    v38 = iadd.i64 v3, v37
    v39 = uload16.i64 notrap v38
    brif v39, block6(v39), block4(v24)

block3(v28: i64, v31: i64):
    v29 = band.i64 v28, v8
    brif v31, block8, block4(v29)

block8:
    v33 = band.i64 v28, v8
    v34 = iadd.i64 v31, v33
    return v34

block4(v35: i64):
    return v35
}",
    );
    let and_7fff = asm.matches("0x7fff").count() + asm.matches("32767").count();
    assert_eq!(
        and_7fff, 2,
        "expected `block3..block8` duplicate `0x7fff` mask eliminated so only the 2 probes mask by 0x7fff (got {and_7fff}):\n{asm}"
    );
}

#[test]
fn stack_slot_byte_fwd_eliminates_stores_on_slot_shared_with_cold_sret_call() {
    // Mirrors `decompress_fast` after `slotmerge` coalesces the 5-byte
    // `Option<[u8; 4]>` refill slot with a cold 24-byte `sret` call buffer:
    // byte-liveness DSE proves bytes 0..8 are killed by the unconditional
    // post-`sret` load on an uninitialized-from-entry path, deleting all
    // hot-path refill stack stores while preserving the cold `sret` call/loads.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %refill_with_cold_sret(i64, i64, i64) -> i64 system_v {
    ss0 = explicit_slot 24, align = 8
    sig0 = (i64 sret, i64) system_v
    fn0 = u0:1 sig0

block0(v0: i64, v1: i64, v2: i64):
    brif v2, block1, block4

block1:
    v3 = load.i32 notrap v0
    v4 = stack_addr.i64 ss0
    store notrap v3, v4+1
    v5 = iconst.i8 0
    store notrap v5, v4
    v6 = load.i32 notrap v4
    v7 = load.i8 notrap v0+3
    store notrap v7, v4+4
    v8 = ireduce.i8 v6
    v9 = iconst.i8 1
    v10 = band v8, v9
    brif v10, block3, block2

block2:
    v11 = stack_addr.i64 ss0
    v12 = load.i32 notrap v11+1
    v13 = uextend.i64 v12
    v14 = bor v1, v13
    return v14

block3:
    return v1

block4:
    v15 = stack_addr.i64 ss0
    call fn0(v15, v0)
    v16 = load.i64 notrap v15
    v17 = load.i64 notrap v15+8
    v18 = iadd v16, v17
    return v18
}",
    );
    assert!(
        !asm.contains("1(%rsp)") && !asm.contains("4(%rsp)"),
        "expected unaligned +1/+4 refill stores/loads on sret-shared slot eliminated:\n{asm}"
    );
}

#[test]
fn narrow_band_cse_deduplicates_i64_and_i32_ring_buffer_masks() {
    // Mirrors `miniz_oxide::deflate::core::compress_inner`'s dictionary
    // insertion sites (`dict.b[(pos + 1) & 0x7fff] = byte; if (((pos + 1) as u32)
    // & 0x7fff) < 0x101 { dict.b[((pos + 1) & 0x7fff) + 0x8000] = byte; }`),
    // where `extends.isle` pushes `ireduce.i32` through `band` and `iadd`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %dict_insert(i64, i64, i64, i8) system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i8):
    v4 = iadd.i64 v1, v2
    v5 = iconst.i64 1
    v6 = iadd.i64 v4, v5
    v7 = iconst.i64 0x7fff
    v8 = band.i64 v6, v7
    v9 = iadd.i64 v0, v8
    store notrap v3, v9
    v10 = ireduce.i32 v8
    v11 = iconst.i32 0x101
    v12 = icmp ult v10, v11
    brif v12, block1, block2

block1:
    store notrap v3, v9+0x8000
    jump block2

block2:
    return
}",
    );
    let and_7fff = asm.matches("0x7fff").count() + asm.matches("32767").count();
    assert_eq!(
        and_7fff, 1,
        "expected parallel i64 and i32 `0x7fff` ring-buffer masks deduplicated to 1 `and` (got {and_7fff}):\n{asm}"
    );
}

#[test]
fn merge_single_pred_jumps_fuses_trampoline_and_sinks_lhs_load_into_cmp() {
    // Mirrors `regex_syntax::try_is_word_character`'s unrolled binary search
    // steps (`block47 -> block123 -> block122 -> block50`): contracting the
    // single-predecessor `Jump` chain brings `load.i32 notrap v5+8` and its
    // `icmp ugt` into the same block so x64 `sink_load` emits a single CISC
    // `cmpl %edx, 8(%rdi, %rsi, 8)` with no standalone `movl` load.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %bsearch_step(i64, i64, i32) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i32):
    v3 = iconst.i64 3
    v4 = ishl.i64 v1, v3
    v5 = iadd.i64 v0, v4
    v6 = load.i32 notrap v5+8
    jump block1(v1)

block1(v7: i64):
    jump block2(v7)

block2(v8: i64):
    v9 = icmp ugt v6, v2
    v10 = iconst.i64 1
    v11 = iadd.i64 v8, v10
    v12 = select.i64 v9, v8, v11
    return v12
}",
    );
    assert!(
        !asm.contains("movl 8("),
        "expected cross-trampoline load sunk directly into `cmpl` with no `movl 8(...)`:\n{asm}"
    );
    assert!(
        asm.lines().any(|l| l.contains("cmpl") && l.contains("8(%rdi")),
        "expected `cmpl` with folded SIB memory operand `8(%rdi, %rsi, 8)`:\n{asm}"
    );
}

#[test]
fn affine_const_select_cse_collapses_binary_search_root_selects() {
    // Mirrors `regex_syntax::try_is_word_character`'s root binary search where
    // constant folding turns `base = select(c, 0, 398)`, `mid = base + 199`,
    // and `off = mid << 3` into three separate constant `select`s (`(0, 398)`,
    // `(199, 597)`, `(1592, 4776)`). Restoring the affine relation collapses
    // the three root `cmov`s to one and lets `load.i32 notrap v0+3184` sink
    // directly into `cmpl`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %bsearch_root(i64, i32) -> i64 system_v {
block0(v0: i64, v1: i32):
    v2 = load.i32 notrap v0+3184
    v3 = icmp ugt v2, v1
    v4 = iconst.i64 0
    v5 = iconst.i64 398
    v6 = select.i64 v3, v4, v5
    v7 = iconst.i64 199
    v8 = iconst.i64 597
    v9 = select.i64 v3, v7, v8
    v10 = iconst.i64 1592
    v11 = iconst.i64 4776
    v12 = select.i64 v3, v10, v11
    v13 = iadd.i64 v0, v12
    v14 = load.i32 notrap v13+8
    v15 = icmp ugt v14, v1
    v16 = select.i64 v15, v6, v9
    return v16
}",
    );
    let cmov_count = asm.matches("cmov").count();
    assert_eq!(
        cmov_count, 2,
        "expected 3 root constant `cmov`s collapsed to 1 (2 `cmov`s total including step 2, got {cmov_count}):\n{asm}"
    );
    assert!(
        !asm.contains("movl 0xc70(") && !asm.contains("movl 3184("),
        "expected root `load.i32 notrap v0+3184` sunk into `cmpl` once 3 selects collapse to 1:\n{asm}"
    );
}

#[test]
fn dedup_single_pred_alu_eliminates_remat_sub_in_direct_successor() {
    // Mirrors `regex_syntax::try_is_word_character`'s ASCII digit check
    // (`block21 -> block120`): the egraph elaborator rematerializes `v0 + (-48)`
    // into `block2` even though `block0` is `block2`'s sole predecessor and
    // computed `v0 + (-48)` right before its terminator.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %ascii_digit_or_mask(i64) -> i64 system_v {
block0(v0: i64):
    v1 = iconst.i64 -48
    v2 = iadd.i64 v0, v1
    v3 = iconst.i64 10
    v4 = icmp ult v2, v3
    brif v4, block1, block2

block1:
    v5 = iconst.i64 1
    return v5

block2:
    v6 = iconst.i64 42
    v7 = band.i64 v2, v6
    return v7
}",
    );
    let sub48 = asm.matches("-0x30(").count()
        + asm.matches("-48(").count()
        + asm.matches("$0x30,").count()
        + asm.matches("$48,").count();
    assert_eq!(
        sub48, 1,
        "expected `v0 - 48` computed once in `block0` and reused in single-pred `block2` (got {sub48}):\n{asm}"
    );
}

#[test]
fn const_bittest_uses_macro_fusable_testb_and_testl_instead_of_reg_bt() {
    // Mirrors `miniz_oxide::deflate::core::compress_block` (`flags >>= 1; if (flags & 1) != 0`),
    // where `ushr` has two uses so `(flags >> 1) & 1` survives into ISLE lowering.
    // Lowering must emit `testb $2` / `testl $0x1000` / `btq $40` with zero
    // scratch-register `mov $k, %reg; bt %reg, %flags`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %bittest_const(i32, i64) -> i32 system_v {
block0(v0: i32, v1: i64):
    v2 = iconst.i32 1
    v3 = ushr.i32 v0, v2
    v4 = band.i32 v3, v2
    brif v4, block1, block2

block1:
    v5 = iconst.i32 12
    v6 = ushr.i32 v0, v5
    v7 = band.i32 v6, v2
    v8 = iadd.i32 v3, v6
    brif v7, block3(v8), block2

block2:
    v9 = iconst.i64 40
    v10 = iconst.i64 1
    v11 = ushr.i64 v1, v9
    v12 = band.i64 v11, v10
    v13 = ireduce.i32 v11
    brif v12, block3(v13), block3(v3)

block3(v14: i32):
    return v14
}",
    );
    assert!(
        !asm.contains("btl"),
        "expected no register-register `btl` for constant bit indices:\n{asm}"
    );
    assert!(
        asm.contains("testb $2,") || asm.contains("testb $0x2,"),
        "expected `testb $0x2` for `(v0 >> 1) & 1`:\n{asm}"
    );
    assert!(
        asm.contains("testl $0x1000,") || asm.contains("testl $4096,"),
        "expected `testl $0x1000` for `(v0 >> 12) & 1`:\n{asm}"
    );
    assert!(
        asm.contains("btq $0x28,") || asm.contains("btq $40,"),
        "expected immediate `btq $40` for `(v1 >> 40) & 1`:\n{asm}"
    );
}

#[test]
fn i16_non_simm8_immediate_cmp_avoids_0x66_cmpw_lcp_stall() {
    // Mirrors `miniz_oxide::deflate::core::compress_block` (`if dist_u16 >= 0x200`),
    // avoiding 6-cycle Intel `0x66 0x81` `cmpw $imm16` Length-Changing Prefix stalls.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %cmpw_lcp(i16, i16) -> i64 system_v {
block0(v0: i16, v1: i16):
    v2 = iconst.i16 0x200
    v3 = icmp uge v0, v2
    brif v3, block1, block2

block1:
    v4 = iconst.i16 -300
    v5 = icmp slt v1, v4
    v6 = uextend.i64 v5
    return v6

block2:
    v7 = iconst.i64 0
    return v7
}",
    );
    assert!(
        !asm.contains("cmpw"),
        "expected non-simm8 `$I16` immediate compares widened to `cmpl` to avoid 0x66 LCP stall:\n{asm}"
    );
    assert_eq!(
        asm.matches("cmpl").count(),
        2,
        "expected 2 widened `cmpl` compares:\n{asm}"
    );
}

#[test]
fn join_shift_unpack_cancels_32bit_option_char_shift_roundtrip() {
    // Mirrors `regex_automata` `LookMatcher::is_word_unicode_negate` where every
    // incoming UTF-8 decode arm shifts a 32-bit `char` left by 32 into an `i64`
    // join parameter `p`, and the join block immediately shifts `p` right by 32.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %unpack_char(i64, i32, i8) -> i32 system_v {
block0(v0: i64, v1: i32, v2: i8):
    v3 = iconst.i64 32
    brif v2, block1, block2

block1:
    v4 = uload8.i64 notrap v0
    v5 = ishl.i64 v4, v3
    jump block3(v5)

block2:
    v6 = uextend.i64 v1
    v7 = ishl.i64 v6, v3
    jump block3(v7)

block3(v8: i64):
    v9 = ushr.i64 v8, v3
    v10 = ireduce.i32 v9
    return v10
}",
    );
    assert!(
        !asm.contains("$0x20,") && !asm.contains("$32,"),
        "expected all `shl $32` / `shr $32` roundtrip shifts eliminated:\n{asm}"
    );
}

#[test]
fn const_join_thread_bypasses_utf8_width_join_on_ascii_fast_path() {
    // Mirrors `regex_automata` `LookMatcher::is_word_unicode_negate`'s 2-block
    // UTF-8 width join diamond (`idx < end`, ASCII arm passes `width = 1`,
    // multi-byte arms pass `width = 2` or `3`, `j1` checks `width > end - idx`,
    // `j2` checks `width == 1`). Both `j1` and `j2` collapse on the ASCII arm
    // and `j2`'s `width == 1` branch folds away on the `{2, 3}` arms too.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %utf8_fast(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp uge v1, v2
    brif v3, block7, block1

block1:
    v4 = iadd.i64 v0, v1
    v5 = uload8.i64 notrap v4
    v6 = iconst.i64 0x80
    v7 = band.i64 v5, v6
    v8 = iconst.i64 1
    brif v7, block2, block4(v8)

block2:
    v9 = iconst.i64 0xe0
    v10 = icmp ult v5, v9
    v11 = iconst.i64 2
    brif v10, block4(v11), block3

block3:
    v12 = iconst.i64 3
    jump block4(v12)

block4(v13: i64):
    v14 = isub.i64 v2, v1
    v15 = icmp ugt v13, v14
    brif v15, block7, block5

block5:
    v16 = iconst.i64 1
    v17 = icmp eq v13, v16
    brif v17, block6, block8

block6:
    return v5

block7:
    v18 = iconst.i64 0
    return v18

block8:
    v19 = iadd.i64 v5, v13
    return v19
}",
    );
    assert!(
        !asm.contains("cmpq $1,")
            && !asm.contains("cmpq $0x1,")
            && !asm.contains("movl $1,")
            && !asm.contains("movl $0x1,"),
        "expected ASCII `width = 1` fast path threaded and `width == 1` compare eliminated on all paths:\n{asm}"
    );
}

#[test]
fn join_proj_submask_recovery_forwards_single_dist_and_recovers_ring_index() {
    // Mirrors `miniz_oxide::deflate::core::compress_inner`'s hash-chain match
    // join (`440afe`): each probe computes `dist = (cur - probe) & 0xffff` and
    // `idx = probe & 0x7fff`, then branches on match equality to `block3(probe)`
    // where BOTH `(cur - probe) & 0xffff` AND `probe & 0x7fff` are used.
    // Because `0x7fff` is a submask of `0xffff = 2^16 - 1`, `((cur - dist) & 0x7fff)`
    // recovers `probe & 0x7fff` bit-identically from `dist` alone (`1 -> 1` param,
    // zero extra block parameters, eliminating the `0xffff` recomputation in `block3`).
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %probe_submask(i64, i64, i64, i64, i16, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i16, v5: i64):
    v7 = iconst.i64 0xffff
    v8 = iconst.i64 0x7fff
    v10 = uload16.i64 notrap v1
    v11 = isub.i64 v0, v10
    v12 = band.i64 v11, v7
    v13 = icmp ugt v12, v5
    brif v13, block4(v0), block1

block1:
    v14 = band.i64 v10, v8
    v15 = iadd.i64 v2, v14
    v16 = load.i16 notrap v15
    v17 = icmp eq v16, v4
    brif v17, block3(v10), block2

block2:
    v18 = iadd.i64 v14, v14
    v19 = iadd.i64 v3, v18
    v20 = uload16.i64 notrap v19
    v21 = isub.i64 v0, v20
    v22 = band.i64 v21, v7
    v23 = icmp ugt v22, v5
    brif v23, block4(v0), block5

block5:
    v24 = band.i64 v20, v8
    v25 = iadd.i64 v2, v24
    v26 = load.i16 notrap v25
    v27 = icmp eq v26, v4
    brif v27, block3(v20), block4(v24)

block3(v28: i64):
    v29 = isub.i64 v0, v28
    v30 = band.i64 v29, v7
    v31 = band.i64 v28, v8
    v32 = iadd.i64 v30, v31
    return v32

block4(v35: i64):
    return v35
}",
    );
    // Only the 2 probe blocks compute `& 0xffff` (`movzwl` / `andl $0xffff`);
    // `block3`'s 3rd `& 0xffff` recomputation is eliminated by forwarding `dist`.
    let mask_ffff = asm.matches("0xffff").count()
        + asm.matches("65535").count()
        + asm.matches("movzwl %").count();
    assert_eq!(
        mask_ffff, 2,
        "expected `block3`'s `(cur - probe) & 0xffff` recomputation eliminated so only the 2 probes mask by 0xffff (got {mask_ffff}):\n{asm}"
    );
}

#[test]
fn zext_load_unsigned_ordered_and_rhs_cmp_fold_to_memory_cmpb() {
    // Mirrors `PikeVM::search_imp`'s NFA byte-range transition checks:
    // `start <=_u byte && byte <=_u end && tag <_u 200` where `start`, `end`,
    // and `tag` are single-use `uload8.i32`s and `byte` is zero-extended to 8 bits.
    // All three comparisons must sink their `uload8` directly into `cmpb` with
    // zero standalone `movzbl` loads.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %nfa_byte_range(i64, i32) -> i32 system_v {
block0(v0: i64, v1: i32):
    v2 = iconst.i32 255
    v3 = band.i32 v1, v2
    v4 = uload8.i32 notrap v0
    v5 = icmp ugt v4, v3
    brif v5, block3, block1

block1:
    v6 = uload8.i32 notrap v0+1
    v7 = icmp ugt v3, v6
    brif v7, block3, block2

block2:
    v8 = uload8.i32 notrap v0+2
    v9 = iconst.i32 200
    v10 = icmp uge v8, v9
    v11 = iconst.i32 1
    v12 = iconst.i32 0
    v13 = select.i32 v10, v12, v11
    return v13

block3:
    v14 = iconst.i32 0
    return v14
}",
    );
    assert!(
        !asm.lines().any(|l| l.contains("movzbl") && l.contains('(')),
        "expected all three `uload8` unsigned ordered compares (LHS reg, RHS reg, high-u8 imm) sunk into `cmpb` with zero memory `movzbl` loads:\n{asm}"
    );
    let cmpb_cnt = asm.matches("cmpb ").count();
    assert_eq!(
        cmpb_cnt, 3,
        "expected 3 `cmpb` memory comparisons (got {cmpb_cnt}):\n{asm}"
    );
}

#[test]
fn merge_single_pred_jumps_fuses_small_in_loop_split_blocks_by_default() {
    // Verifies `merge_single_pred_jumps` contracts small call-free single-pred
    // `Jump` blocks inside loops by default (`mode == 1`, disabled under `=0`
    // or `=2` acyclic-only), enabling load sinking and submask probe recovery
    // across `compress_inner`'s hash-chain loop.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %in_loop_split(i64, i64, i32) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i32):
    v3 = iconst.i64 0
    jump block1(v3)

block1(v4: i64):
    v5 = icmp ult v4, v1
    brif v5, block2, block4

block2:
    v6 = iconst.i64 2
    v7 = ishl.i64 v4, v6
    v8 = iadd.i64 v0, v7
    v9 = load.i32 notrap v8
    jump block3

block3:
    v10 = icmp ugt v9, v2
    v11 = iconst.i64 1
    v12 = iconst.i64 2
    v13 = select.i64 v10, v11, v12
    v14 = iadd.i64 v4, v13
    jump block1(v14)

block4:
    return v4
}",
    );
    assert!(
        !asm.contains("movl ("),
        "expected small in-loop `block2 -> jump block3` contracted so `load.i32` sinks directly into `cmpl`:\n{asm}"
    );
}

#[test]
fn unaligned_stack_slot_128bit_load_does_not_sink_into_legacy_sse_paddq() {
    // Regression for `<flate2::zio::mem::Decompress as Ops>::run` `#GP` fault:
    // `to_amode` folds `load.i64x2 notrap (stack_addr ss0+8)` into
    // `SyntheticAmode::SlotOffset { simm32: 8 }`. On baseline non-AVX x86-64,
    // legacy SSE `paddq mem, %xmm` requires 16-byte alignment and faults with
    // `#GP` at `ss0 + 8` (`0x18(%rsp)`). `SyntheticAmode::aligned()` must return
    // `false` so `load_xmm_unaligned` emits `movdqu` + register-register `paddq`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %slot_plus_8_paddq(i64) -> i64x2 system_v {
    ss0 = explicit_slot 24, align = 8
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v2 = load.i64x2 notrap v0+8
    v3 = load.i64x2 notrap v1+8
    v4 = iadd.i64x2 v2, v3
    return v4
}",
    );
    assert!(
        !asm.lines().any(|l| l.contains("paddq") && l.contains('(')),
        "expected unaligned `ss0+8` 128-bit load NOT sunk into legacy SSE `paddq mem, %xmm` (would `#GP`):\n{asm}"
    );
    let movdqu_cnt = asm.matches("movdqu ").count();
    assert_eq!(
        movdqu_cnt, 2,
        "expected 2 unaligned `movdqu` loads before register-register `paddq` (got {movdqu_cnt}):\n{asm}"
    );
}

#[test]
fn alu16_simm8_encodes_0x66_0x83_without_lcp_stall_and_wide_shl_uses_shll() {
    // Mirrors `miniz_oxide::deflate::core::compress_inner`:
    // 1. `d.stats.lit[sym] += 1` (`addw $1, (%rdi)`) must encode as 4-byte
    //    `66 83 07 01` (`0x66 0x83 /0 ib`, zero Intel LCP stall) instead of
    //    5-byte `66 81 07 01 00` (`0x66 0x81 /0 iw`, 6-cycle LCP decoder stall).
    // 2. `hash = ((hash << 5) ^ byte)` (`ishl.i16` feeding `bxor.i16`) must use
    //    32-bit `shll $5` instead of 16-bit `shlw $5` (avoiding `0x66` +
    //    16-bit -> 32-bit partial-register stall).
    let isa = isa_for_triple("x86_64-unknown-linux-gnu", false);
    let f: Function = cranelift_reader::parse_functions(
        "
function %lit_freq_and_hash(i64, i16, i16) -> i16 system_v {
block0(v0: i64, v1: i16, v2: i16):
    v3 = load.i16 notrap v0
    v4 = iconst.i16 1
    v5 = iadd.i16 v3, v4
    store notrap v5, v0
    v6 = iconst.i16 5
    v7 = ishl.i16 v1, v6
    v8 = bxor.i16 v7, v2
    return v8
}",
    )
    .unwrap()
    .remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let cc = ctx.compiled_code().unwrap();
    let asm = cc.vcode.as_deref().unwrap();
    let bytes = cc.code_buffer();
    assert!(
        bytes.windows(4).any(|w| w == [0x66, 0x83, 0x07, 0x01]),
        "expected `addw $1, (%rdi)` encoded as LCP-free `[0x66, 0x83, 0x07, 0x01]`, got bytes {bytes:02x?}\n{asm}"
    );
    assert!(
        !bytes.windows(3).any(|w| w == [0x66, 0x81, 0x07]),
        "unexpected `0x66 0x81` LCP-stalling encoding in bytes {bytes:02x?}\n{asm}"
    );
    assert!(
        asm.contains("shll ") && !asm.contains("shlw "),
        "expected `ishl.i16(..., 5)` widened to 32-bit `shll` with no `shlw` partial-register write:\n{asm}"
    );
}

#[test]
fn reload_cse_forwards_live_gpr_into_anymem_stack_use() {
    // Mirrors `miniz_oxide` `decompress_fast` / `compress_inner`: fourteen
    // values stay live in registers across three rounds of stores, so the
    // fifteenth (`v2`, used once per round) lives in a spill slot and gets a
    // reload at each register-only use (`store notrap v2, ..`). The compare
    // right behind that store takes `v2` as an `OperandConstraint::Any`
    // operand, which regalloc2 serves from the slot (`cmpq slot(%rsp), %rdx`)
    // although the reload's register still holds it. `reload_cse`
    // (`PLIRON_RELOADCSE_ANY`) must rewrite that operand to the register.
    // With the knob off the `cmpq` reads the stack and this test fails.
    const LIVE: usize = 14;
    const ROUNDS: usize = 3;
    let mut clif = String::from(
        "function %anymem_spill_fwd(i64, i64) -> i64 system_v {\nblock0(v0: i64, v1: i64):\n",
    );
    clif += "    v2 = load.i64 notrap v0+800\n";
    for i in 0..LIVE {
        clif += &format!("    v{} = load.i64 notrap v0+{}\n", 10 + i, 8 * i);
    }
    for r in 0..ROUNDS {
        for i in 0..LIVE {
            clif += &format!("    store notrap v{}, v1+{}\n", 10 + i, 8 * i + 1000 * r);
        }
        clif += &format!("    store notrap v2, v1+{}\n", 900 + 1000 * r);
        clif += &format!("    v{} = icmp eq v11, v2\n", 100 + 2 * r);
        clif += &format!("    v{} = uextend.i64 v{}\n", 101 + 2 * r, 100 + 2 * r);
        clif += &format!("    store notrap v{}, v1+{}\n", 101 + 2 * r, 908 + 1000 * r);
    }
    clif += "    return v10\n}";
    let (asm, _) = compile_disasm_and_size("x86_64-unknown-linux-gnu", false, &clif);
    assert!(
        asm.lines().any(|l| l.contains("cmpq")),
        "expected a 64-bit compare of the spilled value:\n{asm}"
    );
    assert!(
        !asm.lines()
            .any(|l| l.contains("cmpq") && l.contains("(%rsp)")),
        "expected `reload_cse` to forward live GPR into `cmpq` `Any`-stack operand with no `cmpq ...(%rsp)`:\n{asm}"
    );
}

#[test]
fn sink_reduce_load_and_rhs_exact_cmp_fold_to_memory_cmpw_cmpb() {
    // Mirrors `miniz_oxide::deflate::core::compress_inner`:
    // 1. `v_red = ireduce.i16(uload16.i32 notrap v_ptr); icmp eq v_lhs_i16, v_red`
    //    must sink directly into `cmpw (%rdi), %si` with zero `movzwl` or scratch GPR.
    // 2. RHS exact-width `load.i16` (`icmp eq v_lhs_i16, load.i16(v_ptr+2)`) must
    //    sink into `cmpw 2(%rdi), %si`.
    // 3. LHS upper-half byte constant vs RHS `ireduce.i8(sload8.i64)` (`icmp ult 200, v_red8`)
    //    must sink into `cmpb $200, 4(%rdi)` without panicking `is_imm8`.
    let isa = isa_for_triple("x86_64-unknown-linux-gnu", false);
    let f: Function = cranelift_reader::parse_functions(
        "
function %match_cmpw_rhs(i64, i16) -> i8 system_v {
block0(v0: i64, v1: i16):
    v2 = uload16.i32 notrap v0
    v3 = ireduce.i16 v2
    v4 = icmp eq v1, v3
    v5 = load.i16 notrap v0+2
    v6 = icmp eq v1, v5
    v7 = sload8.i64 notrap v0+4
    v8 = ireduce.i8 v7
    v9 = iconst.i8 200
    v10 = icmp ult v9, v8
    v11 = band.i8 v4, v6
    v12 = band.i8 v11, v10
    return v12
}",
    )
    .unwrap()
    .remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = ctx.compiled_code().unwrap().vcode.as_deref().unwrap();
    assert!(
        !asm.lines()
            .any(|l| (l.contains("movzw") || l.contains("movsb")) && l.contains('(')),
        "expected reduced/RHS narrow loads sunk directly into `cmpw`/`cmpb` with no memory `movzw*`/`movsb*`:\n{asm}"
    );
    let cmpw_mem = asm
        .lines()
        .filter(|l| l.contains("cmpw ") && l.contains('('))
        .count();
    let cmpb_mem = asm
        .lines()
        .filter(|l| l.contains("cmpb ") && l.contains('('))
        .count();
    assert_eq!(
        (cmpw_mem, cmpb_mem),
        (2, 1),
        "expected 2 `cmpw` and 1 `cmpb` memory compares, got ({cmpw_mem}, {cmpb_mem}):\n{asm}"
    );
}

#[test]
fn slot_dse_eliminates_orphaned_enum_stores_after_const_join_thread() {
    // Mirrors `miniz_oxide::inflate::core::decompress_fast` 5-byte `Option<u32>`
    // refill stack slot (`[tag: u8 at +0, word: u32 at +1]`):
    // - `ss0` has only stores left (loads already eliminated upstream).
    // - `ss1` packs `(0, word)` on the fast `len >= 4` branch and `(1, undef)`
    //   on the slow branch, joining at `block3(v_tag)` -> `brif v_tag, slow, fast`.
    //   After `const_join_thread` + `merge_single_pred_jumps` bypass `block3`,
    //   the post-threading `stack_slot_byte_fwd` (`PLIRON_SLOT_BYTEFWD_POST`) forwards
    //   `load.i32 ss1+1` to `v_word` and removes every dead stack store.
    let isa = isa_for_triple("x86_64-unknown-linux-gnu", false);
    let f: Function = cranelift_reader::parse_functions(
        "
function %refill_option_u32(i64, i64) -> i32 system_v {
    ss0 = explicit_slot 5
    ss1 = explicit_slot 5
block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss0
    v3 = iconst.i32 7
    store notrap v3, v2+1
    v4 = iconst.i8 0
    store notrap v4, v2
    v5 = iconst.i64 4
    v6 = icmp uge v1, v5
    brif v6, block1, block2

block1:
    v7 = load.i32 notrap v0
    v8 = stack_addr.i64 ss1
    store notrap v7, v8+1
    v9 = iconst.i8 0
    store notrap v9, v8
    jump block3(v9)

block2:
    v10 = stack_addr.i64 ss1
    v11 = iconst.i8 1
    store notrap v11, v10
    jump block3(v11)

block3(v12: i8):
    brif v12, block5, block4

block4:
    v13 = stack_addr.i64 ss1
    v14 = load.i32 notrap v13+1
    return v14

block5:
    v15 = iconst.i32 -1
    return v15
}",
    )
    .unwrap()
    .remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = ctx.compiled_code().unwrap().vcode.as_deref().unwrap();
    assert!(
        !asm.contains("(%rsp)"),
        "expected all dead `Option<u32>` stack-slot stores eliminated after join threading:\n{asm}"
    );
}

#[test]
fn slot_dse_handles_more_than_32_eligible_slots() {
    // `PLIRON_SLOT_BYTEFWD_POST` raises `stack_slot_byte_fwd`'s slot cap from 32 to 128.
    // Forty eligible slots: the even ones hold the same value on both paths
    // into `block3` (their loads forward), the odd ones differ (their loads
    // stay, so the per-slot dead-store pass runs on them). Both paths index
    // per-slot tables with slot numbers of 32 and above.
    const N: usize = 40;
    let mut clif = String::from("function %many_slots(i64, i64) -> i64 system_v {\n");
    for i in 0..N {
        clif += &format!("    ss{i} = explicit_slot 8, align = 8\n");
    }
    clif += "block0(v0: i64, v1: i64):\n";
    for i in 0..N {
        clif += &format!("    v{} = stack_addr.i64 ss{i}\n", 100 + i);
        clif += &format!("    store notrap v0, v{}\n", 100 + i);
    }
    clif += "    brif v1, block1, block2\n\nblock1:\n";
    for i in (1..N).step_by(2) {
        clif += &format!("    store notrap v1, v{}\n", 100 + i);
    }
    clif += "    jump block3\n\nblock2:\n    jump block3\n\nblock3:\n";
    clif += "    v300 = iconst.i64 0\n";
    for i in 0..N {
        clif += &format!("    v{} = load.i64 notrap v{}\n", 200 + i, 100 + i);
        clif += &format!("    v{} = iadd v{}, v{}\n", 301 + i, 300 + i, 200 + i);
    }
    clif += &format!("    return v{}\n}}", 300 + N);
    let (asm, _) = compile_disasm_and_size("x86_64-unknown-linux-gnu", false, &clif);
    let stack_reads = asm
        .lines()
        .filter(|l| l.contains("(%rsp)") && !l.trim_start().starts_with("movq %"))
        .count();
    assert!(
        stack_reads <= N / 2,
        "expected the {} same-on-both-paths slots forwarded, got {stack_reads} stack reads:\n{asm}",
        N / 2
    );
}

#[test]
fn i16_non_simm8_immediate_cmp_against_memory_avoids_0x66_cmpw_lcp_stall() {
    // A sinkable exact-width `$I16` load (direct, or `ireduce.i16(uload16)`
    // under `PLIRON_X64_SINK_REDUCE_LOAD`) compared with a non-`simm8`
    // constant must not become `cmpw $imm16, mem` (`0x66 0x81`): it takes the
    // widened `cmpl $imm32` form like the register case.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %cmpw_mem_lcp(i64) -> i8 system_v {
block0(v0: i64):
    v1 = uload16.i32 notrap v0
    v2 = ireduce.i16 v1
    v3 = iconst.i16 0x200
    v4 = icmp uge v2, v3
    v5 = load.i16 notrap v0+2
    v6 = iconst.i16 -300
    v7 = icmp slt v5, v6
    v8 = band v4, v7
    return v8
}",
    );
    assert!(
        !asm.contains("cmpw"),
        "expected non-simm8 `$I16` memory compares widened to `cmpl`:\n{asm}"
    );
}

/// A function shaped like miniz_oxide's `compress_inner` around its
/// match-length loop: `live` values loaded up front and stored twice per trip
/// of a loop nested `nest` deep (so they outweigh everything else), and beside
/// that loop a small word-compare loop (`block80`/`block81`) that reads none of
/// them, all inside two more loops.
fn through_values_around_compare_loop(live: usize, nest: usize, tail: usize) -> String {
    use std::fmt::Write;
    let mut o = String::from(
        "function %hole(i64, i64, i64) -> i64 system_v {\nblock0(v0: i64, v1: i64, v2: i64):\n",
    );
    for i in 0..live {
        writeln!(o, "    v{} = load.i64 notrap v0+{}", 10 + i, 8 * i).unwrap();
    }
    o.push_str(
        "    v400 = iconst.i64 -1
    v402 = iconst.i64 1
    v403 = iconst.i64 16
    jump block30(v2)

block30(v300: i64):
    jump block31(v2)

block31(v301: i64):
    jump block1(v2)

block1(v3: i64):
",
    );
    for d in 0..nest {
        writeln!(o, "    jump block{}(v2)\n\nblock{}(v{}: i64):", 10 + d, 10 + d, 100 + d).unwrap();
    }
    for k in 0..2 {
        for i in 0..live {
            writeln!(o, "    store notrap v{}, v1+{}", 10 + i, 8 * i + 512 * k).unwrap();
        }
    }
    // `tail` divisions in the innermost block, behind the last store of a
    // through value: each needs `rax` and `rdx`.
    for i in 0..tail {
        writeln!(o, "    v{} = load.i64 notrap v1+{}", 600 + 3 * i, 3000 + 16 * i).unwrap();
        writeln!(o, "    v{} = load.i64 notrap v1+{}", 601 + 3 * i, 3008 + 16 * i).unwrap();
        writeln!(o, "    v{} = udiv v{}, v{}", 602 + 3 * i, 600 + 3 * i, 601 + 3 * i).unwrap();
        writeln!(o, "    store notrap v{}, v1+{}", 602 + 3 * i, 3000 + 16 * i).unwrap();
    }
    for d in (0..nest).rev() {
        let n = 150 + d;
        writeln!(o, "    v{n} = iadd v{}, v400", 100 + d).unwrap();
        writeln!(o, "    brif v{n}, block{}(v{n}), block{}\n\nblock{}:", 10 + d, 50 + d, 50 + d).unwrap();
    }
    o.push_str(
        "    v200 = load.i64 notrap v1+4000
    v201 = load.i64 notrap v1+4008
    v202 = load.i64 notrap v1+4016
    v203 = iconst.i64 0
    jump block80(v200, v203)

block80(v210: i64, v211: i64):
    v213 = iadd v210, v201
    v500 = load.i64 notrap v210
    v501 = load.i64 notrap v213
    v502 = bxor v500, v501
    v503 = load.i64 notrap v210+8
    v504 = load.i64 notrap v213+8
    v505 = bxor v503, v504
    v506 = bor v502, v505
    brif v506, block82(v210, v211), block81

block81:
    v216 = iadd v210, v403
    v217 = iadd v211, v402
    v218 = icmp slt v217, v202
    brif v218, block80(v216, v217), block82(v216, v217)

block82(v220: i64, v221: i64):
    store notrap v220, v1+4024
    store notrap v221, v1+4032
    v230 = iadd v3, v400
    brif v230, block1(v230), block90

block90:
    v321 = iadd v301, v400
    brif v321, block31(v321), block96

block96:
    v320 = iadd v300, v400
    brif v320, block30(v320), block95

block95:
    return v10
}
",
    );
    o
}

#[test]
fn hole_eviction_keeps_compare_loop_state_in_registers() {
    // `PLIRON_RA2_HOLEVICT` (default on, `=0` off). Fourteen values are live
    // across the compare loop and heavier than its cursor, counter and loaded
    // words, so without the hole eviction the loop loses every register and
    // carries its state through `(%rsp)` (six stack accesses in `block80`).
    // With it, through values are split around the loop instead.
    let clif = through_values_around_compare_loop(14, 4, 0);
    let (asm, _) = compile_disasm_and_size("x86_64-unknown-linux-gnu", false, &clif);
    let mut stack_refs = std::collections::HashMap::<&str, usize>::new();
    let mut cur = "";
    for line in asm.lines() {
        if line.starts_with("block") && line.contains(':') {
            cur = line.split("; ").nth(1).unwrap_or("").trim();
        } else if line.contains("(%rsp)") {
            *stack_refs.entry(cur).or_default() += 1;
        }
    }
    let n = |b: &str| stack_refs.get(b).copied().unwrap_or(0);
    assert!(asm.contains("; block80") && asm.contains("; block81"), "loop blocks not found:\n{asm}");
    assert_eq!(n("block80"), 0, "compare loop header touches the stack:\n{asm}");
    assert!(n("block81") <= 1, "compare loop latch touches the stack {} times:\n{asm}", n("block81"));
}

/// Compiles a loop that leaves from its header over an edge with a move
/// (`block3` takes `v3` twice, in two registers) and prints how many
/// instructions the header holds.
#[test]
#[ignore]
fn edgehoist_freq_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %ehfreq(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v0+16
    v4 = iconst.i64 -1
    brif v2, block1, block3(v1, v2)

block1:
    v5 = load.i64 notrap v0
    brif v5, block2, block3(v3, v3)

block2:
    v6 = iadd v5, v4
    store notrap v6, v0
    jump block1

block3(v8: i64, v9: i64):
    v10 = isub v8, v9
    return v10
}",
    );
    let (mut n, mut inside) = (0, false);
    for line in asm.lines() {
        if line.starts_with("block") && line.contains(':') {
            inside = line.split("; ").nth(1).unwrap_or("").trim() == "block1";
        } else if inside && !line.trim().is_empty() {
            n += 1;
        }
    }
    println!("{asm}");
    println!("HEADERINSTS={n}");
}

#[test]
fn edgehoist_leaves_the_moves_of_a_loop_exit_on_the_exit() {
    // `PLIRON_EH_FREQ=1`. EDGEHOIST moves an edge block's moves ahead of the
    // conditional branch to save the edge its jump; they then run on both
    // ways out. The loop here leaves from its header over an edge that
    // copies `v3` into a second register, and with the hoist every trip
    // made that copy (in miniz_oxide's hash-chain walk the hoisted moves
    // were reloads of what the code behind the loop reads).
    let Some(off) = run_child_test("edgehoist_freq_child", &[("PLIRON_EH_FREQ", "0")]) else {
        return;
    };
    let on = run_child_test("edgehoist_freq_child", &[("PLIRON_EH_FREQ", "1")]).unwrap();
    assert_eq!(child_count(&off, "HEADERINSTS="), 4, "the shape no longer shows the hoist:\n{off}");
    assert_eq!(child_count(&on, "HEADERINSTS="), 3, "{on}");
    assert!(on.contains("; block1->block3"), "the exit edge lost its block:\n{on}");
}

/// Compiles a diamond whose `brif` has one pure-forward edge block and one
/// fallthrough block, both forwarding the same spilled values to the join,
/// and prints how many stack loads the fallthrough block holds.
#[test]
#[ignore]
fn emitcse_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %emitcse(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v10 = load.i64 notrap v0+0
    v11 = load.i64 notrap v0+8
    v12 = load.i64 notrap v0+16
    v13 = load.i64 notrap v0+24
    v14 = load.i64 notrap v0+32
    v15 = load.i64 notrap v0+40
    v16 = load.i64 notrap v0+48
    v17 = load.i64 notrap v0+56
    v18 = load.i64 notrap v0+64
    v19 = load.i64 notrap v0+72
    v20 = load.i64 notrap v0+80
    v21 = load.i64 notrap v0+88
    v22 = load.i64 notrap v0+96
    v23 = load.i64 notrap v0+104
    v24 = load.i64 notrap v0+112
    v25 = load.i64 notrap v0+120
    v26 = load.i64 notrap v0+128
    v27 = load.i64 notrap v0+136
    v28 = load.i64 notrap v0+144
    v29 = load.i64 notrap v0+152
    v30 = load.i64 notrap v0+160
    v31 = load.i64 notrap v0+168
    v32 = load.i64 notrap v0+176
    v33 = load.i64 notrap v0+184
    v34 = load.i64 notrap v0+192
    v35 = load.i64 notrap v0+200
    v36 = load.i64 notrap v0+208
    v37 = load.i64 notrap v0+216
    brif v1, block2(v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29, v30, v31, v32, v33, v34, v35, v36, v37), block3(v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29, v30, v31, v32, v33, v34, v35, v36, v37)

block3(v40: i64, v41: i64, v42: i64, v43: i64, v44: i64, v45: i64, v46: i64, v47: i64, v48: i64, v49: i64, v50: i64, v51: i64, v52: i64, v53: i64, v54: i64, v55: i64, v56: i64, v57: i64, v58: i64, v59: i64, v60: i64, v61: i64, v62: i64, v63: i64, v64: i64, v65: i64, v66: i64, v67: i64):
    jump block4(v40, v41, v42, v43, v44, v45, v46, v47, v48, v49, v50, v51, v52, v53, v54, v55, v56, v57, v58, v59, v60, v61, v62, v63, v64, v65, v66, v67)

block2(v70: i64, v71: i64, v72: i64, v73: i64, v74: i64, v75: i64, v76: i64, v77: i64, v78: i64, v79: i64, v80: i64, v81: i64, v82: i64, v83: i64, v84: i64, v85: i64, v86: i64, v87: i64, v88: i64, v89: i64, v90: i64, v91: i64, v92: i64, v93: i64, v94: i64, v95: i64, v96: i64, v97: i64):
    v130 = load.i64 notrap v0+224
    jump block4(v70, v71, v72, v73, v74, v75, v76, v77, v78, v79, v80, v81, v82, v83, v84, v85, v86, v87, v88, v89, v90, v91, v92, v93, v94, v95, v96, v97)

block4(v100: i64, v101: i64, v102: i64, v103: i64, v104: i64, v105: i64, v106: i64, v107: i64, v108: i64, v109: i64, v110: i64, v111: i64, v112: i64, v113: i64, v114: i64, v115: i64, v116: i64, v117: i64, v118: i64, v119: i64, v120: i64, v121: i64, v122: i64, v123: i64, v124: i64, v125: i64, v126: i64, v127: i64):
    v140 = iadd v100, v101
    v141 = iadd v140, v102
    v142 = iadd v141, v103
    v143 = iadd v142, v104
    v144 = iadd v143, v105
    v145 = iadd v144, v106
    v146 = iadd v145, v107
    v147 = iadd v146, v108
    v148 = iadd v147, v109
    v149 = iadd v148, v110
    v150 = iadd v149, v111
    v151 = iadd v150, v112
    v152 = iadd v151, v113
    v153 = iadd v152, v114
    v154 = iadd v153, v115
    v155 = iadd v154, v116
    v156 = iadd v155, v117
    v157 = iadd v156, v118
    v158 = iadd v157, v119
    v159 = iadd v158, v120
    v160 = iadd v159, v121
    v161 = iadd v160, v122
    v162 = iadd v161, v123
    v163 = iadd v162, v124
    v164 = iadd v163, v125
    v165 = iadd v164, v126
    v166 = iadd v165, v127
    return v166}",
    );
    let (mut loads, mut inside) = (0, false);
    for line in asm.lines() {
        if line.starts_with("block") && line.contains(':') {
            inside = line.split("; ").nth(1).unwrap_or("").trim() == "block2";
        } else if inside && line.contains("(%rsp), %") {
            loads += 1;
        }
    }
    println!("{asm}");
    println!("FALLLOADS={loads}");
}

#[test]
fn emitcse_drops_the_reload_the_edgehoist_left_on_both_exits() {
    // `PLIRON_EMITCSE` (default on, `=0` off). EDGEHOIST splices the edge block's
    // slot->preg fills ahead of the conditional, where they run on both
    // ways out; the fallthrough block's own fills of the same slots into
    // the same join-parameter pregs are then dead, but no regalloc-level
    // pass can see that — the moves execute in CFG-edge position only
    // after the emit-time hoist (search_imp's `EH b902 e=Block(903)`
    // triple). The emit-order mirror suppresses them.
    let Some(off) = run_child_test("emitcse_child", &[("PLIRON_EMITCSE", "0")]) else {
        return;
    };
    let on = run_child_test("emitcse_child", &[("PLIRON_EMITCSE", "1")]).unwrap();
    let (off_n, on_n) = (child_count(&off, "FALLLOADS="), child_count(&on, "FALLLOADS="));
    assert!(
        off_n >= 10,
        "the fixture lost its spill fills — re-shape it: off={off_n}\n{off}"
    );
    // How many fills survive the mirror depends on which parameter vregs
    // ra2 reseats in the upstream value's own slot — the count is
    // allocation luck, so the assertion is that suppression fires at
    // all: on this fixture it drops exactly one (`stack15->p15i`).
    assert!(
        on_n < off_n,
        "expected at least one hoisted fill dropped: off={off_n} on={on_n}\n{on}"
    );
}

/// Compiles `through_values_around_compare_loop` with a division behind the
/// last store of the innermost block, and prints how many stack loads that
/// block and its back edge hold.
#[test]
#[ignore]
fn looptrim_child() {
    let env = |k: &str, d: usize| std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d);
    let clif = through_values_around_compare_loop(env("LOOPTRIM_TEST_LIVE", 10), 4, env("LOOPTRIM_TEST_TAIL", 1));
    let (asm, _) = compile_disasm_and_size("x86_64-unknown-linux-gnu", false, &clif);
    let (mut n, mut inside) = (0, false);
    for line in asm.lines() {
        if line.starts_with("block") && line.contains(':') {
            inside = line.split("; ").nth(1).unwrap_or("").trim().starts_with("block13");
        } else if inside && line.contains("(%rsp), %") {
            n += 1;
        }
    }
    println!("{asm}");
    println!("INNERLOADS={n}");
}

#[test]
fn looptrim_keeps_a_cut_value_in_its_register_to_the_back_edge() {
    // `PLIRON_RA2_LOOPTRIM=2` (opt-in). The hole eviction cuts through
    // values at the compare loop's entry, and the piece ahead of the cut
    // ended at its last use in block order: a store in the innermost block
    // of the nest. The division behind that store took `rax` and `rdx` from
    // two of them, and the block's back edge reloaded both on every trip.
    // With the knob the pieces reach the back edge, cannot have those two
    // registers and take free ones. (Ten through values: with twelve no
    // register is free and the knob makes this shape worse, 2 loads -> 4.)
    let Some(off) = run_child_test("looptrim_child", &[("PLIRON_RA2_LOOPTRIM", "0")]) else {
        return;
    };
    let on = run_child_test("looptrim_child", &[("PLIRON_RA2_LOOPTRIM", "2")]).unwrap();
    let (off_n, on_n) = (child_count(&off, "INNERLOADS="), child_count(&on, "INNERLOADS="));
    assert_eq!(off_n, 2, "the shape no longer shows the reloads:\n{off}");
    assert_eq!(on_n, 0, "{on}");
}

/// Compiles a table walk whose header parameter is the address of its load,
/// computed on the back edge and ahead of the preheader that hands it on,
/// and counts the scaled `lea`s and scaled loads of the loop block.
#[test]
#[ignore]
fn addr_param_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %walk(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iadd v1, v1
    v4 = iadd v3, v0
    v8 = iconst.i64 -1
    brif v2, block3(v4), block2(v1)

block3(v20: i64):
    jump block1(v20, v2)

block1(v5: i64, v6: i64):
    v7 = uload16.i64 notrap v5
    v9 = iadd v6, v8
    v10 = iadd v7, v7
    v11 = iadd v10, v0
    brif v9, block1(v11, v9), block2(v7)

block2(v12: i64):
    return v12
}",
    );
    let (mut lea, mut scaled, mut inside) = (0, 0, false);
    for line in asm.lines() {
        if line.starts_with("block") && line.contains(':') {
            inside = line.split("; ").nth(1).unwrap_or("").trim().starts_with("block1");
        } else if inside {
            lea += (line.contains("leaq") && line.contains(", 2), %")) as usize;
            scaled += (line.contains("movzwl") && line.contains(", 2), %")) as usize;
        }
    }
    println!("{asm}");
    println!("LOOPLEA={lea}");
    println!("SCALEDLOAD={scaled}");
}

#[test]
fn addr_param_goes_back_into_the_addressing_mode() {
    // `PLIRON_X64_ADDRPARAM` (default `1` for x86-64, `=0` off). `paramsink`
    // leaves a loop header whose parameter is `&table[pos]`, computed on
    // every edge: an `lea` a trip, on the dependency chain of the load, for
    // an address the load forms for nothing as `(table, pos, 2)`
    // (miniz_oxide's hash-chain walk). With the knob the parameter is `pos`
    // again.
    let Some(off) = run_child_test("addr_param_child", &[("PLIRON_X64_ADDRPARAM", "0")]) else {
        return;
    };
    let on = run_child_test("addr_param_child", &[("PLIRON_X64_ADDRPARAM", "1")]).unwrap();
    assert_eq!(child_count(&off, "LOOPLEA="), 1, "the shape no longer shows the edge lea:\n{off}");
    assert_eq!(child_count(&off, "SCALEDLOAD="), 0, "{off}");
    assert_eq!(child_count(&on, "LOOPLEA="), 0, "{on}");
    assert_eq!(child_count(&on, "SCALEDLOAD="), 1, "{on}");
}

/// Compiles a function whose only call is a tail call and one that also
/// makes a regular call, and counts the instructions that move `%rsp`.
#[test]
#[ignore]
fn tail_leaf_child() {
    let adj = |clif: &str| {
        let (asm, _) = compile_disasm_and_size("x86_64-unknown-linux-gnu", false, clif);
        println!("{asm}");
        asm.lines()
            .filter(|l| l.contains("%rsp") && (l.contains("sub") || l.contains("add") || l.contains("lea")))
            .count()
    };
    let fwd = adj(
        "
function %fwd(i64, i64) -> i64 tail {
    fn0 = colocated %callee(i64, i64) -> i64 tail
block0(v0: i64, v1: i64):
    brif v0, block1, block2

block1:
    return_call fn0(v1, v0)

block2:
    return v1
}",
    );
    let mix = adj(
        "
function %mix(i64, i64) -> i64 tail {
    fn0 = colocated %callee(i64, i64) -> i64 tail
block0(v0: i64, v1: i64):
    v2 = call fn0(v0, v1)
    return_call fn0(v2, v2)
}",
    );
    println!("FWDADJ={fwd}");
    println!("MIXADJ={mix}");
}

#[test]
fn tail_only_function_has_no_alignment_pad() {
    // `PLIRON_X64_TAILLEAF=1` (opt-in). Without a frame pointer a function
    // that calls carries 8 bytes so `%rsp` is 16-aligned at its call sites.
    // One whose only calls are tail calls has dropped its frame when it
    // jumps: the allocator shims were `sub $8, %rsp; add $8, %rsp; jmp`.
    // A function that also makes a regular call keeps the pad.
    let Some(off) = run_child_test("tail_leaf_child", &[("PLIRON_X64_TAILLEAF", "0")]) else {
        return;
    };
    let on = run_child_test("tail_leaf_child", &[("PLIRON_X64_TAILLEAF", "1")]).unwrap();
    assert!(child_count(&off, "FWDADJ=") >= 2, "the shape no longer shows the pad:\n{off}");
    assert_eq!(child_count(&on, "FWDADJ="), 0, "{on}");
    // (The listing shows the tail call's own frame teardown as part of
    // `return_call_known`: one line, the `sub`.)
    assert!(child_count(&on, "MIXADJ=") >= 1, "a regular call needs the pad:\n{on}");
    assert_eq!(child_count(&on, "MIXADJ="), child_count(&off, "MIXADJ="), "{on}");
}

/// Compiles a load and a store through `select c, 0, p` addresses, then the
/// shapes that must keep the select, and counts the conditional moves.
#[test]
#[ignore]
fn null_select_child() {
    let cmovs = |clif: &str| {
        let (asm, _) = compile_disasm_and_size("x86_64-unknown-linux-gnu", false, clif);
        println!("{asm}");
        asm.lines().filter(|l| l.contains("cmov")).count()
    };
    let fold = cmovs(
        "
function %next(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp eq v0, v1
    v4 = iconst.i64 0
    v5 = select v3, v4, v0
    v6 = sload8.i64 notrap v5
    v7 = icmp eq v2, v1
    v8 = select v7, v2, v4
    store notrap v6, v8+16
    return v6
}",
    );
    let keep = cmovs(
        "
function %keep(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp eq v0, v1
    v4 = iconst.i64 0
    v5 = select v3, v4, v0
    v6 = sload8.i64 v5
    v7 = select v3, v4, v2
    v8 = sload8.i64 notrap v7+8192
    v9 = select v3, v1, v2
    v10 = sload8.i64 notrap v9
    v11 = iadd v6, v8
    v12 = iadd v11, v10
    v13 = icmp eq v2, v1
    v14 = select v13, v4, v2
    v15 = sload8.i64 notrap v14
    v16 = iadd v12, v15
    v17 = iadd v16, v14
    return v17
}",
    );
    println!("FOLDCMOV={fold}");
    println!("KEEPCMOV={keep}");
}

#[test]
fn null_select_address_is_the_other_arm() {
    // `PLIRON_NULLSEL=1` (opt-in). `unwrap_unchecked` on the `Option<&T>` a
    // slice iterator's `next` built leaves `select c, 0, p` as the address
    // of a `notrap` access: the access cannot fault, so the address is `p`.
    // An access that may trap, one a page or more past null, a select
    // without a null arm and one that has another use keep theirs.
    let Some(off) = run_child_test("null_select_child", &[("PLIRON_NULLSEL", "0")]) else {
        return;
    };
    let on = run_child_test("null_select_child", &[("PLIRON_NULLSEL", "1")]).unwrap();
    assert_eq!(child_count(&off, "FOLDCMOV="), 2, "the shape no longer shows the selects:\n{off}");
    assert_eq!(child_count(&on, "FOLDCMOV="), 0, "{on}");
    assert_eq!(child_count(&off, "KEEPCMOV="), 4, "{off}");
    assert_eq!(child_count(&on, "KEEPCMOV="), 4, "{on}");
}

/// Compiles a struct-returning function whose calls are all on one side of
/// its first branch and counts the frame instructions ahead of that branch.
#[test]
#[ignore]
fn sw_sret_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %next(i64 sret, i64) system_v {
    ss0 = explicit_slot 24, align = 8
    sig0 = (i64, i64) system_v
    fn0 = colocated %fill sig0

block0(v0: i64, v1: i64):
    v2 = load.i8 notrap v1
    brif v2, block1, block2

block1:
    v3 = load.i64 notrap v1+16
    store notrap v3, v0
    return

block2:
    v4 = stack_addr.i64 ss0
    v8 = iconst.i64 8
    v5 = iadd v1, v8
    call fn0(v4, v5)
    v6 = load.i64 notrap v4
    store notrap v6, v0
    call fn0(v4, v5)
    v7 = load.i64 notrap v4+8
    store notrap v7, v0+8
    return
}",
    );
    println!("{asm}");
    let frame = asm
        .lines()
        .map(str::trim)
        .take_while(|l| !(l.starts_with('j') && !l.starts_with("jmp")))
        .filter(|l| l.starts_with("push") || (l.contains("%rsp") && (l.starts_with("sub") || l.starts_with("lea"))))
        .count();
    let pushes = asm.lines().filter(|l| l.trim().starts_with("push")).count();
    println!("ENTRYFRAME={frame}");
    println!("PUSHES={pushes}");
}

#[test]
fn shrink_wrap_region_returns_its_own_copy_of_the_sret_pointer() {
    // `PLIRON_SW_SRET=1` (opt-in). x86-64 returns the struct-return pointer
    // in `%rax`, and every `return` read it from the parameter's register:
    // the parameter was live across the calls of the shrink-wrap region, got
    // a callee-saved register at the entry, and the saves stayed at the
    // entry. With the knob the region's returns read the split block's copy
    // and the path without calls runs without a frame.
    let Some(off) = run_child_test("sw_sret_child", &[("PLIRON_SW_SRET", "0")]) else {
        return;
    };
    let on = run_child_test("sw_sret_child", &[("PLIRON_SW_SRET", "1")]).unwrap();
    assert!(child_count(&off, "ENTRYFRAME=") >= 1, "the shape no longer saves at the entry:\n{off}");
    assert_eq!(child_count(&on, "ENTRYFRAME="), 0, "{on}");
    assert!(child_count(&on, "PUSHES=") >= 1, "the calling side still saves:\n{on}");
}

#[test]
fn stack_slot_byte_fwd_tracks_slot_offsets_exactly() {
    // Fuzz seed 202817: an address `stack_addr + i64::MAX`. The offset was
    // tracked with saturating arithmetic, and `offset + width <= size`
    // wrapped at `i64::MAX`, so the store counted as inside the slot and
    // the forwarding walk indexed the slot's 16 bytes at `i64::MAX`.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %huge_offset(i64) -> i64 system_v {
    ss0 = explicit_slot 16, align = 8

block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v2 = iconst.i64 0x7fff_ffff_ffff_ffff
    v3 = iadd v1, v2
    store notrap v0, v3
    v4 = load.i64 notrap v1
    return v4
}",
    );
    assert!(asm.contains("ret"), "{asm}");

    // A sum that saturated came back wrong: `((ss0 + 8) + MAX) - MAX` was
    // tracked as `ss0 + 0`, and the load of the second word was forwarded
    // from the store of the first.
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %saturated_offset(i64, i64) -> i64 system_v {
    ss0 = explicit_slot 16, align = 8

block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss0
    store notrap v0, v2
    store notrap v1, v2+8
    v3 = iconst.i64 8
    v4 = iadd v2, v3
    v5 = iconst.i64 0x7fff_ffff_ffff_ffff
    v6 = iadd v4, v5
    v7 = isub v6, v5
    v8 = load.i64 notrap v7
    return v8
}",
    );
    assert!(
        !asm.contains("movq %rdi, %rax"),
        "the load of the slot's second word must not read the first word's value:\n{asm}"
    );
}

/// Length of the x86-64 instruction at `code[at..]` and its first opcode
/// byte (`0x0f00 | second byte` for the two-byte map), for the few forms the
/// compare chain of `jcc_align_child` compiles to. Anything else panics: add
/// it here rather than guess a length.
fn x64_len(code: &[u8], at: usize) -> (usize, u16) {
    let mut i = at;
    while code[i] == 0x66 {
        i += 1;
    }
    let rex_w = code[i] & 0xf8 == 0x48;
    if code[i] & 0xf0 == 0x40 {
        i += 1;
    }
    // Bytes of a ModRM operand at `code[m..]`: ModRM, SIB, displacement.
    let modrm = |m: usize| -> usize {
        let b = code[m];
        let (md, rm) = (b >> 6, b & 7);
        let sib = usize::from(md != 3 && rm == 4);
        let disp = match md {
            0 if rm == 5 || (rm == 4 && code[m + 1] & 7 == 5) => 4,
            1 => 1,
            2 => 4,
            _ => 0,
        };
        1 + sib + disp
    };
    let op = code[i];
    let (len, key) = match op {
        0x00..=0x03 | 0x08..=0x0b | 0x20..=0x23 | 0x28..=0x2b | 0x30..=0x33 | 0x38..=0x3b
        | 0x84..=0x8b | 0x8d => (1 + modrm(i + 1), op as u16),
        0x83 => (2 + modrm(i + 1), op as u16),
        0x81 | 0xc7 => (5 + modrm(i + 1), op as u16),
        0xb8..=0xbf => (if rex_w { 9 } else { 5 }, op as u16),
        0x50..=0x5f | 0x90 | 0xc3 => (1, op as u16),
        0x70..=0x7f | 0xeb => (2, op as u16),
        0xe9 => (5, op as u16),
        0x0f => {
            let op2 = code[i + 1];
            let l = match op2 {
                0x80..=0x8f => 6,
                0x0b => 2,
                0x1f | 0x40..=0x4f | 0x90..=0x9f | 0xb6 | 0xb7 | 0xbe | 0xbf => 2 + modrm(i + 2),
                _ => panic!("x64_len: 0f {op2:02x} at {at}"),
            };
            (l, 0x0f00 | op2 as u16)
        }
        _ => panic!("x64_len: {op:02x} at {at}"),
    };
    (i - at + len, key)
}

/// Forty `cmp r, r; jcc` pairs in a row, compiled; prints how many branch
/// units (the `jcc` with the compare fused to it, or a `jmp`) cross a 32-byte
/// boundary or end on one. Run by `jcc_align_keeps_branches_off_32_byte_boundaries`
/// under each setting of the knob, which the backend reads once per process.
#[test]
#[ignore]
fn jcc_align_child() {
    use std::fmt::Write;
    let conds = ["eq", "ne", "ult", "ugt", "slt", "sgt", "ule", "uge"];
    let mut clif = String::from(
        "function %jcc(i64, i64, i64, i64, i64) -> i64 system_v {\nblock0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64):\n    jump block1\n\n",
    );
    let n = 40;
    for k in 1..=n {
        let (a, b) = (k % 5, (k % 5 + 1 + (k / 5) % 4) % 5);
        writeln!(clif, "block{k}:\n    v{} = icmp {} v{a}, v{b}\n    brif v{}, block99, block{}\n", 100 + k, conds[k % 8], 100 + k, k + 1).unwrap();
    }
    writeln!(clif, "block{}:\n    v90 = iconst.i64 0\n    return v90\n\nblock99:\n    v91 = iconst.i64 1\n    return v91\n}}", n + 1).unwrap();
    let isa = isa_for_triple("x86_64-unknown-linux-gnu", false);
    let f: Function = cranelift_reader::parse_functions(&clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let cc = ctx.compiled_code().unwrap();
    let code = cc.code_buffer();
    let (mut at, mut prev, mut units, mut straddles) = (0usize, None::<(usize, u16)>, 0, 0);
    while at < code.len() {
        let (len, key) = x64_len(code, at);
        let jcc = matches!(key, 0x70..=0x7f | 0x0f80..=0x0f8f);
        if jcc || matches!(key, 0xeb | 0xe9) {
            // `cmp r/m, r` or `cmp r, r/m` right before a `jcc` fuses with it.
            let start = match prev {
                Some((p, 0x38..=0x3b)) if jcc => p,
                _ => at,
            };
            units += 1;
            straddles += usize::from(start / 32 != (at + len) / 32);
        }
        prev = Some((at, key));
        at += len;
    }
    println!("JCC_UNITS={units} JCC_STRADDLES={straddles} JCC_FNALIGN={}", cc.buffer.min_alignment);
}

#[test]
fn jcc_align_keeps_branches_off_32_byte_boundaries() {
    // `PLIRON_X64_JCCALIGN=1`: no `jcc`, compare fused with a `jcc`, or `jmp`
    // of a block that is not cold crosses a 32-byte boundary or ends on one
    // (the buffer pads ahead of it), and the function is aligned to 32 bytes
    // so that its offsets are addresses modulo 32. On Skylake-family cores
    // with the microcode fix for the jump-conditional-code erratum such a
    // branch keeps its whole 32-byte window out of the decoded-uop cache.
    // Without the knob some of the forty pairs do straddle.
    let exe = std::env::current_exe().unwrap();
    let run = |mode: &str| -> Option<(usize, usize, usize)> {
        let out = std::process::Command::new(&exe)
            .args(["--exact", "jcc_align_child", "--ignored", "--nocapture", "--test-threads=1"])
            .env("PLIRON_X64_JCCALIGN", mode)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let get = |k: &str| -> Option<usize> {
            let rest = &text[text.find(k)? + k.len()..];
            rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())].parse().ok()
        };
        Some((get("JCC_UNITS=")?, get("JCC_STRADDLES=")?, get("JCC_FNALIGN=")?))
    };
    // A runner that is not the libtest binary (the JIT test loop) cannot
    // re-run one test in a child process.
    let Some((units, straddles, align)) = run("1") else {
        assert!(
            !exe.file_name().is_some_and(|n| n.to_string_lossy().starts_with("carbon_x64_parity")),
            "the child test printed no counts"
        );
        return;
    };
    assert!(units >= 40, "{units} branch units decoded");
    assert_eq!(straddles, 0, "branches on a 32-byte boundary with PLIRON_X64_JCCALIGN=1");
    assert!(align >= 32, "function alignment {align}");
    let (units0, straddles0, _) = run("0").unwrap();
    assert!(units0 >= 40, "{units0} branch units decoded");
    assert!(straddles0 > 0, "no branch straddles without the knob: the test checks nothing");
}

/// Runs one `#[ignore]`d test of this binary in a child process with `envs`
/// set and returns its stdout: the backend reads a knob once per process.
/// `None` when the runner is not the libtest binary (the JIT test loop).
fn run_child_test(name: &str, envs: &[(&str, &str)]) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    if !exe.file_name()?.to_string_lossy().starts_with("carbon_x64_parity") {
        return None;
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "child test {name} failed:\n{}", String::from_utf8_lossy(&out.stdout));
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The number after `key` in a child test's output.
fn child_count(text: &str, key: &str) -> usize {
    let rest = &text[text.find(key).unwrap_or_else(|| panic!("no {key} in:\n{text}")) + key.len()..];
    rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())].parse().unwrap()
}

/// Compiles the shapes of `mul_hilo_and_mask_zx` and prints instruction
/// counts from their listings.
#[test]
#[ignore]
fn mul_hilo_mask_zx_child() {
    let triple = "x86_64-unknown-linux-gnu";
    let lines = |asm: &str, pat: &str| asm.lines().filter(|l| l.contains(pat)).count();
    let (asm, _) = compile_disasm_and_size(
        triple,
        false,
        "function %fold(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = imul v0, v1
    v3 = umulhi v1, v0
    v4 = bxor v2, v3
    return v4
}",
    );
    println!("UMUL={}", lines(&asm, "mul"));
    let (asm, _) = compile_disasm_and_size(
        triple,
        false,
        "function %sfold(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = smulhi v0, v1
    v3 = imul v0, v1
    v4 = bxor v2, v3
    return v4
}",
    );
    println!("SMUL={}", lines(&asm, "mul"));
    // Not fused: the two multiplies have different operands.
    let (asm, _) = compile_disasm_and_size(
        triple,
        false,
        "function %other(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = imul v0, v1
    v4 = umulhi v0, v2
    v5 = bxor v3, v4
    return v5
}",
    );
    println!("OTHERMUL={}", lines(&asm, "mul"));
    let (asm, _) = compile_disasm_and_size(
        triple,
        false,
        "function %mask(i8x16, i8x16) -> i64 system_v {
block0(v0: i8x16, v1: i8x16):
    v2 = icmp eq v0, v1
    v3 = vhigh_bits.i32 v2
    v4 = ireduce.i16 v3
    v5 = uextend.i64 v4
    return v5
}",
    );
    println!("MASKEXT={} MASKMOVS={}", lines(&asm, "movz"), lines(&asm, "mov"));
    let (asm, _) = compile_disasm_and_size(
        triple,
        false,
        "function %maskne(i8x16, i8x16) -> i8 system_v {
block0(v0: i8x16, v1: i8x16):
    v2 = icmp eq v0, v1
    v3 = vhigh_bits.i32 v2
    v4 = ireduce.i16 v3
    v5 = iconst.i16 0
    v6 = icmp ne v4, v5
    return v6
}",
    );
    println!("MASKTESTW={} MASKTESTL={}", lines(&asm, "testw"), lines(&asm, "testl"));
    // An `i16x8` mask reduced to `i8` loses nothing either, but only the
    // 16-bit narrowing of a 16-lane mask is matched: this one keeps its
    // extension.
    let (asm, _) = compile_disasm_and_size(
        triple,
        false,
        "function %mask4(i32x4, i32x4) -> i64 system_v {
block0(v0: i32x4, v1: i32x4):
    v2 = icmp eq v0, v1
    v3 = vhigh_bits.i32 v2
    v4 = ireduce.i8 v3
    v5 = uextend.i64 v4
    return v5
}",
    );
    println!("MASK4EXT={}", lines(&asm, "movz"));
}

#[test]
fn mul_hilo_and_mask_zx() {
    // `PLIRON_X64_MULHILO=1`: `imul a, b` and `umulhi a, b` (or `smulhi`) of
    // one block are one widening `mul` (foldhash's folded multiply was `mul`
    // for the high half plus `imul` for the low one).
    // `PLIRON_MASKZX=1`: the `i32` mask of a 16-lane vector narrowed to `i16`
    // is widened again without an instruction and compared at 32 bits
    // (hashbrown's group mask: `pmovmskb; movzwl` on every probe).
    let Some(off) = run_child_test("mul_hilo_mask_zx_child", &[("PLIRON_X64_MULHILO", "0"), ("PLIRON_MASKZX", "0")])
    else {
        return;
    };
    let on = run_child_test("mul_hilo_mask_zx_child", &[("PLIRON_X64_MULHILO", "1"), ("PLIRON_MASKZX", "1")]).unwrap();
    assert_eq!(child_count(&off, "UMUL="), 2, "{off}");
    assert_eq!(child_count(&on, "UMUL="), 1, "{on}");
    assert_eq!(child_count(&off, "SMUL="), 2, "{off}");
    assert_eq!(child_count(&on, "SMUL="), 1, "{on}");
    assert_eq!(child_count(&on, "OTHERMUL="), 2, "{on}");
    assert_eq!(child_count(&off, "MASKEXT="), 1, "{off}");
    assert_eq!(child_count(&on, "MASKEXT="), 0, "{on}");
    assert_eq!(child_count(&off, "MASKTESTW="), 1, "{off}");
    assert_eq!((child_count(&on, "MASKTESTW="), child_count(&on, "MASKTESTL=")), (0, 1), "{on}");
    assert_eq!(child_count(&on, "MASK4EXT="), 1, "{on}");
}

/// A function whose only `i128` value belongs to an instruction that has left
/// the layout (what `wide128` leaves of a split multiply), compiled; prints
/// how many times the duplicated sum is computed.
#[test]
#[ignore]
fn egraph_safe_live_child() {
    let isa = isa_for_triple("x86_64-unknown-linux-gnu", false);
    let build = |clif: &str| -> Context {
        let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
        let mut ctx = Context::for_function(f);
        ctx.set_disasm(true);
        ctx
    };
    let dead_wide = "function %f(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = uextend.i128 v0
    v3 = iadd v0, v1
    v4 = iadd v0, v1
    v5 = imul v3, v4
    return v5
}";
    let mut ctx = build(dead_wide);
    let wide = ctx
        .func
        .layout
        .block_insts(ctx.func.layout.entry_block().unwrap())
        .find(|&i| ctx.func.dfg.insts[i].opcode() == cranelift_codegen::ir::Opcode::Uextend)
        .unwrap();
    ctx.func.layout.remove_inst(wide);
    println!("DEADWIDE_SAFE={}", u8::from(ctx.egraph_safe()));
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = ctx.compiled_code().unwrap().vcode.clone().unwrap();
    println!("DEADWIDE_SUMS={}", asm.lines().filter(|l| l.contains("lea") || l.contains("add")).count());
    // The same value still in the layout: not safe, whatever the knob says.
    let ctx = build(dead_wide);
    println!("LIVEWIDE_SAFE={}", u8::from(ctx.egraph_safe()));
    // A live `i128` block parameter with no instruction producing one.
    let ctx = build(
        "function %g(i64, i128) -> i64 system_v {
block0(v0: i64, v1: i128):
    return v0
}",
    );
    println!("PARAMWIDE_SAFE={}", u8::from(ctx.egraph_safe()));
}

#[test]
fn egraph_safe_counts_only_values_in_the_layout() {
    // `PLIRON_EGSAFE_LIVE=1`: an `i128` value whose instruction left the
    // layout no longer keeps the whole function away from the egraph (every
    // function that inlined foldhash's folded multiply: hashbrown's probe
    // loops went without GVN). A wide value still in the layout, or a wide
    // block parameter, keeps it away as before. The `i128` cases need
    // `PLIRON_EGSAFE_I128=0` since that is default on (2026-12-22).
    let Some(off) = run_child_test("egraph_safe_live_child", &[("PLIRON_EGSAFE_LIVE", "0"), ("PLIRON_EGSAFE_I128", "0")]) else {
        return;
    };
    let on = run_child_test("egraph_safe_live_child", &[("PLIRON_EGSAFE_LIVE", "1"), ("PLIRON_EGSAFE_I128", "0")]).unwrap();
    assert_eq!((child_count(&off, "DEADWIDE_SAFE="), child_count(&off, "DEADWIDE_SUMS=")), (0, 2), "{off}");
    assert_eq!((child_count(&on, "DEADWIDE_SAFE="), child_count(&on, "DEADWIDE_SUMS=")), (1, 1), "{on}");
    assert_eq!((child_count(&on, "LIVEWIDE_SAFE="), child_count(&on, "PARAMWIDE_SAFE=")), (0, 0), "{on}");
}

/// num-bigint's `mac_with_carry` loop (`add_mul_vvw` in `montgomery`) as
/// rustc leaves it: `Range::next` computes `i + 1` at the top of the body,
/// the limbs are read and written at `base + i * 8`, and the `u128`
/// product keeps the function out of the egraph, so nothing moves the
/// step to its use. Prints the loop's instruction count and its `lea`s
/// into another register.
#[test]
#[ignore]
fn step_sink_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "
function %mac(i64, i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    v40 = uextend.i128 v3
    v41 = icmp ult v4, v2
    brif v41, block1(v4, v4), block2(v4)

block1(v5: i64, v6: i64):
    v7 = iconst.i64 1
    v8 = iadd v5, v7
    v9 = iconst.i64 8
    v10 = imul v5, v9
    v11 = iadd v0, v10
    v12 = iadd v1, v10
    v13 = load.i64 notrap v11
    v14 = load.i64 notrap v12
    v15 = uextend.i128 v13
    v16 = imul v15, v40
    v17 = uextend.i128 v14
    v18 = iadd v16, v17
    v19 = uextend.i128 v6
    v20 = iadd v18, v19
    v21, v22 = isplit v20
    store notrap v21, v12
    v23 = icmp ult v8, v2
    brif v23, block1(v8, v22), block2(v22)

block2(v24: i64):
    return v24
}",
    );
    println!("{asm}");
    // The loop: from the block holding the multiply to its back branch.
    let lines: Vec<&str> = asm.lines().map(str::trim).collect();
    let mul = lines.iter().position(|l| l.starts_with("mul")).expect("no mul");
    let start = lines[..mul].iter().rposition(|l| l.starts_with("block")).unwrap() + 1;
    let end = mul + lines[mul..].iter().position(|l| l.starts_with("jb") || l.starts_with("jnb")).unwrap();
    let body = &lines[start..=end];
    let insts = body.iter().filter(|l| !l.is_empty() && !l.starts_with("block") && !l.ends_with(':')).count();
    println!("LOOPINSTS={insts}");
    // A `lea k(%a), %b` into another register: the step kept apart from
    // the index it reads.
    let lea2 = body
        .iter()
        .filter(|l| l.starts_with("lea"))
        .filter(|l| {
            let src = l.split('(').nth(1).and_then(|r| r.split(')').next()).unwrap_or("");
            !l.trim_end().ends_with(src)
        })
        .count();
    println!("LOOPLEA2={lea2}");
}

#[test]
fn step_sink_moves_a_loop_step_below_its_folded_reads() {
    // `PLIRON_STEPSINK=1` (opt-in): `i + 1` computed ahead of loads and a
    // store that fold `i * 8` into their address needs a second register
    // (`lea 1(%r), %r2`) and a copy on the back edge; sunk to the latch
    // compare it steps the index's own register (12 -> 11 instructions).
    // The shape is the one the egraph skips: `PLIRON_EGSAFE_I128=0` since
    // that is default on (2026-12-22).
    let Some(off) = run_child_test("step_sink_child", &[("PLIRON_STEPSINK", "0"), ("PLIRON_EGSAFE_I128", "0")]) else {
        return;
    };
    let on = run_child_test("step_sink_child", &[("PLIRON_STEPSINK", "1"), ("PLIRON_EGSAFE_I128", "0")]).unwrap();
    assert_eq!(child_count(&off, "LOOPLEA2="), 1, "the shape no longer shows the early step:\n{off}");
    assert_eq!(child_count(&on, "LOOPLEA2="), 0, "{on}");
    assert_eq!(child_count(&on, "LOOPINSTS=") + 1, child_count(&off, "LOOPINSTS="), "{off}\n{on}");
}

/// Instruction count of the loop that `marker` (a mnemonic prefix) is in:
/// from the block holding it to its back branch (`jb`/`jnz`).
fn loop_insts<'a>(asm: &'a str, marker: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = asm.lines().map(str::trim).collect();
    let m = lines.iter().position(|l| l.starts_with(marker)).unwrap_or_else(|| panic!("no {marker}:\n{asm}"));
    let start = lines[..m].iter().rposition(|l| l.starts_with("block")).unwrap() + 1;
    let end = m + lines[m..]
        .iter()
        .position(|l| l.starts_with("jb") || l.starts_with("jnz") || l.starts_with("jnb"))
        .unwrap();
    lines[start..=end]
        .iter()
        .copied()
        .filter(|l| !l.is_empty() && !l.starts_with("block") && !l.ends_with(':'))
        .collect()
}

/// Compiles a loop whose test `postinc_ne` left on the stepped register
/// (`i + 1 != n + 1`) and prints the loop's instruction count.
#[test]
#[ignore]
fn lftr_keep_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "function %f(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = icmp ult v3, v2
    v20 = iconst.i64 1
    v21 = iadd v2, v20
    brif v4, block1(v3, v3), block2(v3)

block1(v5: i64, v6: i64):
    v7 = iconst.i64 8
    v8 = imul v5, v7
    v9 = iadd v0, v8
    v10 = load.i64 notrap v9
    v11 = iadd v6, v10
    v12 = iadd v1, v8
    store notrap v11, v12
    v13 = iconst.i64 1
    v14 = iadd v5, v13
    v16 = icmp ne v14, v21
    brif v16, block1(v14, v11), block2(v11)

block2(v17: i64):
    return v17
}",
    );
    println!("{asm}");
    println!("LOOPINSTS={}", loop_insts(&asm, "add").len());
}

#[test]
fn lftr_keep_leaves_the_loop_test_on_the_stepped_register() {
    // `PLIRON_LFTR_KEEP` (default on for x86-64): the egraph's `a+k == b+k` cancel rules
    // (`icmp.isle`, `cprop.isle`) undid `postinc_ne`'s `i+1 != n+1` against
    // a hoisted `n+1`: `lea 1(%i), %t; cmp %n, %i; mov %t, %i` on the back
    // edge. Kept, the step is in place (`inc`/`lea` into `%i`; one fewer).
    let Some(off) = run_child_test("lftr_keep_child", &[("PLIRON_LFTR_KEEP", "0")]) else {
        return;
    };
    let on = run_child_test("lftr_keep_child", &[("PLIRON_LFTR_KEEP", "1")]).unwrap();
    assert_eq!(child_count(&on, "LOOPINSTS=") + 1, child_count(&off, "LOOPINSTS="), "{off}\n{on}");
}

/// The `montgomery` limb shape with the low half read by `ireduce` next to
/// the `isplit`, compiled with `PLIRON_EGSAFE_I128=1` (the egraph sees the
/// `i128`): prints how many `imul`s the loop holds.
#[test]
#[ignore]
fn egsafe_i128_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "function %mac(i64, i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    v40 = uextend.i128 v3
    v41 = icmp ult v4, v2
    brif v41, block1(v4, v4), block2(v4)

block1(v5: i64, v6: i64):
    v9 = iconst.i64 8
    v10 = imul v5, v9
    v11 = iadd v0, v10
    v12 = iadd v1, v10
    v13 = load.i64 notrap v11
    v14 = load.i64 notrap v12
    v15 = uextend.i128 v13
    v16 = imul v15, v40
    v17 = uextend.i128 v14
    v18 = iadd v16, v17
    v30, v31 = isplit v18
    v32 = ireduce.i64 v18
    v33 = iadd v6, v32
    v34 = icmp ugt v32, v33
    v35 = uextend.i64 v34
    store notrap v33, v12
    v36 = iadd v31, v35
    v7 = iconst.i64 1
    v8 = iadd v5, v7
    v23 = icmp ult v8, v2
    brif v23, block1(v8, v36), block2(v36)

block2(v24: i64):
    return v24
}",
    );
    println!("{asm}");
    println!("IMUL={}", loop_insts(&asm, "mul").iter().filter(|l| l.starts_with("imul")).count());
}

#[test]
#[ignore = "child process of egsafe_i128_narrows_a_single_use_truncated_product"]
fn egsafe_i128_single_use_child() {
    let (asm, _) = compile_disasm_and_size(
        "x86_64-unknown-linux-gnu",
        false,
        "function %lo(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = uextend.i128 v0
    v4 = uextend.i128 v1
    v5 = imul v3, v4
    v6 = uextend.i128 v2
    v7 = iadd v5, v6
    v8 = ireduce.i64 v7
    return v8
}",
    );
    println!("{asm}");
    let count = |p: &str| {
        asm.lines().filter(|l| l.split_whitespace().next().is_some_and(|m| m.starts_with(p))).count()
    };
    // `mulq` is the widening multiply (`mulq; addq; adcq` for the whole
    // `i128`), `imulq` the 64-bit one.
    println!("WIDE={} NARROW={}", count("mul"), count("imul"));
}

#[test]
fn egsafe_i128_narrows_a_single_use_truncated_product() {
    // The other side of the guard above: an `i128` whose only use is the
    // `ireduce` is narrowed (`pliron_reduce_push_ok`), so the low half of
    // `a * b + c` is one 64-bit `imul`, not the 128-bit multiply sequence.
    let Some(on) = run_child_test("egsafe_i128_single_use_child", &[("PLIRON_EGSAFE_I128", "1")]) else {
        return;
    };
    assert_eq!((child_count(&on, "WIDE="), child_count(&on, "NARROW=")), (0, 1), "{on}");
}

#[test]
fn egsafe_i128_keeps_the_low_limb_on_the_wide_multiply() {
    // `PLIRON_EGSAFE_I128=1` (opt-in): `ireduce` pushed through an `i128`
    // `iadd`/`imul` (`extends.isle`) built a second, narrow `imul` for the
    // low limb next to the `mulq` whose high half stays live: num-bigint's
    // `montgomery` ran +34% instructions. The push-down takes sources of at
    // most 64 bits.
    let Some(on) = run_child_test("egsafe_i128_child", &[("PLIRON_EGSAFE_I128", "1")]) else {
        return;
    };
    assert_eq!(child_count(&on, "IMUL="), 0, "{on}");
}
