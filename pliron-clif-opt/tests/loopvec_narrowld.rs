//! `PLIRON_VEC_NARROWLD=1`: a loop whose lane values all have one width
//! but whose accesses do not (image's `cast_pixels`: `u8` channels widened,
//! converted and scaled into an `[f32; 1024]` buffer) is converted at that
//! width. The narrow stream loads `vf` bytes at a time and widens them; the
//! `fcvt_from_uint` between the `i32` and `f32` lanes is a lane op. Without
//! the knob loopvec refuses it ("mixed elem types"). Checked against the
//! interpreter at trip counts around the vector tiers.
//!
//! `jumpthread::remove_dead_webs` (run after `selknown` under
//! `PLIRON_SELKNOWN_VEC=1`): a loop-carried param read only by a select
//! that goes back around the loop is dead; `remove_dead_params` counts the
//! select as a use, and loopvec refused the loop ("non-linear param").

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

fn run_vec(f: &mut Function) -> usize {
    // The knob is parsed once per process; every test here wants it on.
    unsafe { std::env::set_var("PLIRON_VEC_NARROWLD", "1") };
    pliron_clif_opt::loopvec::run(
        f,
        &mut Analysis::default(),
        "narrowld",
        &FxHashSet::default(),
        TargetFrontendConfig { default_call_conv: CallConv::SystemV, pointer_width: PointerWidth::U64, page_size_align_log2: 12 },
        true,
        false,
        true,
        &FxHashMap::default(),
        pliron_clif_opt::loopvec::WideCaps::BASE,
    )
}

fn vector_ops(f: &Function) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| {
            f.dfg.inst_results(i).iter().chain(f.dfg.inst_args(i).first()).any(|&r| f.dfg.value_type(r).is_vector())
                && matches!(f.dfg.insts[i].opcode(), Opcode::Store | Opcode::FcvtFromUint | Opcode::FcvtFromSint)
        })
        .count()
}

/// `out[i] = cvt(load8(in + i)) * k` for `i` in `0..n`: `in` a byte slot,
/// `out` a 4-byte-element slot whose base `stack_addr` sits in the body
/// (as the pipeline leaves `cast_pixels`' buffer). `signed` picks
/// `sload8`/`fcvt_from_sint`; `int` stores `x + 3` as `i32` instead.
fn expand(n: u32, mask: Option<u32>, signed: bool, int: bool) -> String {
    let bound = match mask {
        Some(m) => format!("v30 = iconst.i64 {m}\n    v2 = band v0, v30"),
        None => format!("v2 = iconst.i64 {n}"),
    };
    let ld = if signed { "sload8" } else { "uload8" };
    let body = if int {
        "v12 = iconst.i32 3\n    v13 = iadd v8, v12".to_string()
    } else {
        let cvt = if signed { "fcvt_from_sint" } else { "fcvt_from_uint" };
        format!("v9 = {cvt}.f32 v8\n    v12 = f32const 0x1.010102p-8\n    v13 = fmul v9, v12")
    };
    format!(
        "function %f(i64) {{
    ss0 = explicit_slot 256, align = 16
    ss1 = explicit_slot 1024, align = 16
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    {bound}
    v3 = iconst.i64 0
    jump block1(v3)
block1(v4: i64):
    v5 = icmp ult v4, v2
    brif v5, block2, block3
block2:
    v6 = iadd v1, v4
    v8 = {ld}.i32 notrap v6
    {body}
    v14 = stack_addr.i64 ss1
    v15 = iconst.i64 4
    v16 = imul v4, v15
    v17 = iadd v14, v16
    store notrap v13, v17
    v18 = iconst.i64 1
    v19 = iadd v4, v18
    jump block1(v19)
block3:
    return
}}"
    )
}

#[test]
fn byte_to_float_map_is_vectorized() {
    for (signed, int) in [(false, false), (true, false), (false, true), (true, true)] {
        let before = cranelift_reader::parse_functions(&expand(0, Some(255), signed, int)).unwrap().remove(0);
        let mut after = before.clone();
        let k = run_vec(&mut after);
        assert!(k >= 1, "signed={signed} int={int}: not vectorized\n{}", after.display());
        assert!(vector_ops(&after) >= 2, "signed={signed} int={int}: no vector stores\n{}", after.display());
    }
}

#[test]
fn byte_to_float_map_matches_the_interpreter() {
    for (signed, int) in [(false, false), (true, false), (false, true), (true, true)] {
        for n in [0, 1, 3, 4, 5, 15, 16, 17, 31, 63, 64, 65, 200, 255] {
            let before = cranelift_reader::parse_functions(&expand(n, None, signed, int)).unwrap().remove(0);
            let mut after = before.clone();
            run_vec(&mut after);
            let cfg = Config { trials: 4, ..Config::default() };
            if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
                panic!("signed={signed} int={int} n={n}: {m}\n---- after\n{}", after.display());
            }
        }
        let before = cranelift_reader::parse_functions(&expand(0, Some(255), signed, int)).unwrap().remove(0);
        let mut after = before.clone();
        run_vec(&mut after);
        let cfg = Config { trials: 64, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("signed={signed} int={int} masked n: {m}\n---- after\n{}", after.display());
        }
    }
}

/// An outer loop around an inner byte loop, both carrying `p`: the inner
/// header's `select c, q, p` hands it back around and out to the outer
/// header, which passes it in again. Nothing else reads it.
const DEAD_WEB: &str = "function %f(i64) -> i64 {
    ss0 = explicit_slot 256, align = 16
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v2 = iconst.i64 0
    v3 = iconst.i64 15
    v40 = band v0, v3
    jump block1(v2, v2, v2)
block1(v4: i64, v5: i64, v6: i64):
    v7 = icmp ult v4, v40
    brif v7, block2(v2, v5), block5
block2(v8: i64, v9: i64):
    v10 = iadd v1, v8
    v11 = icmp ult v8, v3
    v12 = select v11, v10, v9
    brif v11, block3, block4(v12)
block3:
    v13 = load.i8 notrap v10
    v14 = iconst.i8 1
    v15 = iadd v13, v14
    store notrap v15, v10
    v16 = iconst.i64 1
    v17 = iadd v8, v16
    jump block2(v17, v12)
block4(v18: i64):
    v19 = iconst.i64 1
    v20 = iadd v4, v19
    v21 = iadd v6, v19
    jump block1(v20, v18, v21)
block5:
    return v6
}";

#[test]
fn dead_select_web_params_go() {
    let before = cranelift_reader::parse_functions(DEAD_WEB).unwrap().remove(0);
    let mut after = before.clone();
    let cfg = ControlFlowGraph::with_function(&after);
    let n = pliron_clif_opt::jumpthread::remove_dead_webs(&mut after, &cfg, None);
    // `v5`, `v9`, `v18` go; `v6` is returned and stays.
    assert_eq!(n, 3, "{}", after.display());
    assert!(
        !after.layout.blocks().flat_map(|b| after.layout.block_insts(b)).any(|i| after.dfg.insts[i].opcode() == Opcode::Select),
        "the select feeding only dead params stays\n{}",
        after.display()
    );
    // The plain pass keeps them: the select reads `v9`.
    let mut plain = before.clone();
    let cfg = ControlFlowGraph::with_function(&plain);
    assert_eq!(pliron_clif_opt::jumpthread::remove_dead_params(&mut plain, &cfg), 0, "{}", plain.display());
    let ccfg = Config { trials: 32, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &ccfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}

/// `PLIRON_VEC_ILV=1`: `dst[i][c] = f(src[i][c])` for `c` in `0..3`, `src`
/// 4 elements a pixel and `dst` 3 (image's RGBA -> RGB). `ty` is the
/// element (`f32` or `i8`); `add` makes `f` an add of 1 instead of a copy.
fn rgba_to_rgb(n: u32, mask: Option<u32>, ty: &str, add: bool) -> String {
    let eb: u32 = if ty == "f32" { 4 } else { 1 };
    let bound = match mask {
        Some(m) => format!("v30 = iconst.i64 {m}\n    v2 = band v0, v30"),
        None => format!("v2 = iconst.i64 {n}"),
    };
    let one = if ty == "f32" { "f32const 0x1.0p0".to_string() } else { format!("iconst.{ty} 1") };
    let op = if ty == "f32" { "fadd" } else { "iadd" };
    let mut body = String::new();
    for c in 0..3u32 {
        let (l, x, sa, da, k) = (100 + c, 110 + c, 120 + c, 130 + c, 140 + c);
        body += &format!("v{k} = iconst.i64 {}\n    ", c * eb);
        body += &format!("v{sa} = iadd v8, v{k}\n    v{l} = load.{ty} notrap v{sa}\n    ");
        let stored = if add {
            body += &format!("v{x} = {op} v{l}, v29\n    ");
            x
        } else {
            l
        };
        body += &format!("v{da} = iadd v9, v{k}\n    store notrap v{stored}, v{da}\n    ");
    }
    format!(
        "function %f(i64) {{
    ss0 = explicit_slot 1024, align = 16
    ss1 = explicit_slot 1024, align = 16
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v3 = stack_addr.i64 ss1
    v29 = {one}
    {bound}
    v4 = iconst.i64 0
    v12 = iconst.i64 {s4}
    v13 = iconst.i64 {s3}
    v14 = iconst.i64 1
    jump block1(v4)
block1(v5: i64):
    v6 = icmp ult v5, v2
    brif v6, block2, block3
block2:
    v7 = imul v5, v12
    v8 = iadd v1, v7
    v10 = imul v5, v13
    v9 = iadd v3, v10
    {body}v11 = iadd v5, v14
    jump block1(v11)
block3:
    return
}}",
        s4 = 4 * eb,
        s3 = 3 * eb
    )
}

fn run_ilv(f: &mut Function) -> usize {
    unsafe { std::env::set_var("PLIRON_VEC_ILV", "1") };
    run_vec(f)
}

fn shuffles(f: &Function) -> usize {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b)).filter(|&i| f.dfg.insts[i].opcode() == Opcode::Shuffle).count()
}

#[test]
fn rgba_to_rgb_is_an_interleave_group() {
    for (ty, add) in [("f32", false), ("i8", false), ("f32", true), ("i8", true)] {
        let max = if ty == "f32" { 63 } else { 255 };
        let before = cranelift_reader::parse_functions(&rgba_to_rgb(0, Some(max), ty, add)).unwrap().remove(0);
        let mut after = before.clone();
        let k = run_ilv(&mut after);
        assert!(k >= 1, "{ty} add={add}: not vectorized\n{}", after.display());
        assert!(shuffles(&after) >= 3, "{ty} add={add}: no shuffles\n{}", after.display());
    }
}

#[test]
fn rgba_to_rgb_matches_the_interpreter() {
    for (ty, add) in [("f32", false), ("i8", false), ("f32", true), ("i8", true)] {
        let max = if ty == "f32" { 63 } else { 255 };
        for n in [0, 1, 3, 4, 5, 15, 16, 17, 31, 32, 33, 63, 64, 65, 100] {
            if n > max {
                continue;
            }
            let before = cranelift_reader::parse_functions(&rgba_to_rgb(n, None, ty, add)).unwrap().remove(0);
            let mut after = before.clone();
            run_ilv(&mut after);
            let cfg = Config { trials: 4, ..Config::default() };
            if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
                panic!("{ty} add={add} n={n}: {m}\n---- after\n{}", after.display());
            }
        }
        let before = cranelift_reader::parse_functions(&rgba_to_rgb(0, Some(max), ty, add)).unwrap().remove(0);
        let mut after = before.clone();
        run_ilv(&mut after);
        let cfg = Config { trials: 64, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("{ty} add={add} masked n: {m}\n---- after\n{}", after.display());
        }
    }
}

/// `dst[i] = src[i][0] + src[i][1] + src[i][2]`, `src` 4 floats a pixel:
/// a load group without its last field. Its wide loads read the skipped
/// field of the last pixel too, so the vector count leaves the last
/// iteration to the scalar loop (`src` ends at the last pixel's third float).
fn rgb_sum(n: u32) -> String {
    format!(
        "function %f(i64) {{
    ss0 = explicit_slot {sz}, align = 16
    ss1 = explicit_slot 1024, align = 16
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v3 = stack_addr.i64 ss1
    v2 = iconst.i64 {n}
    v4 = iconst.i64 0
    v12 = iconst.i64 16
    v13 = iconst.i64 4
    v14 = iconst.i64 1
    v15 = iconst.i64 8
    jump block1(v4)
block1(v5: i64):
    v6 = icmp ult v5, v2
    brif v6, block2, block3
block2:
    v7 = imul v5, v12
    v8 = iadd v1, v7
    v20 = load.f32 notrap v8
    v21 = iadd v8, v13
    v22 = load.f32 notrap v21
    v23 = iadd v8, v15
    v24 = load.f32 notrap v23
    v25 = fadd v20, v22
    v26 = fadd v25, v24
    v10 = imul v5, v13
    v9 = iadd v3, v10
    store notrap v26, v9
    v11 = iadd v5, v14
    jump block1(v11)
block3:
    return
}}",
        sz = 16 * n.max(1) - 4
    )
}

#[test]
fn rgb_sum_with_a_gap_matches_the_interpreter() {
    for n in [1, 4, 5, 8, 15, 16, 17, 32, 33, 63] {
        let before = cranelift_reader::parse_functions(&rgb_sum(n)).unwrap().remove(0);
        let mut after = before.clone();
        let k = run_ilv(&mut after);
        if n >= 17 {
            assert!(k >= 1 && shuffles(&after) >= 3, "n={n}: not an interleave group\n{}", after.display());
        }
        let cfg = Config { trials: 4, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("n={n}: {m}\n---- after\n{}", after.display());
        }
    }
}

/// Luma clamp: `dst[i] = clamp(round(src[i] * 255.0)) as u8`, `src` an
/// `f32` slot and `dst` a byte slot (image's `f32 -> u8` luma store). Under
/// `PLIRON_VEC_NARROWLD` the `ireduce.i8` store narrows the `i32` lanes
/// (`narrow_lanes`) and `a64_frinta` is a lane op.
fn clamp_store(n: u32, mask: Option<u32>) -> String {
    let bound = match mask {
        Some(m) => format!("v30 = iconst.i64 {m}\n    v2 = band v0, v30"),
        None => format!("v2 = iconst.i64 {n}"),
    };
    format!(
        "function %f(i64) {{
    ss0 = explicit_slot 1024, align = 16
    ss1 = explicit_slot 256, align = 16
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v40 = stack_addr.i64 ss1
    {bound}
    v3 = iconst.i64 0
    jump block1(v3)
block1(v4: i64):
    v5 = icmp ult v4, v2
    brif v5, block2, block3
block2:
    v6 = iconst.i64 4
    v7 = imul v4, v6
    v8 = iadd v1, v7
    v9 = load.f32 notrap v8
    v10 = f32const 0x1.fe0000p7
    v11 = fmul v9, v10
    v12 = a64_frinta v11
    v13 = fcvt_to_uint_sat.i32 v12
    v14 = iconst.i32 0
    v15 = iconst.i32 255
    v16 = umax v13, v14
    v17 = umin v16, v15
    v18 = ireduce.i8 v17
    v19 = iadd v40, v4
    store notrap v18, v19
    v20 = iconst.i64 1
    v21 = iadd v4, v20
    jump block1(v21)
block3:
    return
}}"
    )
}

#[test]
fn clamp_to_byte_store_is_vectorized() {
    let before = cranelift_reader::parse_functions(&clamp_store(0, Some(255))).unwrap().remove(0);
    let mut after = before.clone();
    let k = run_vec(&mut after);
    assert!(k >= 1, "not vectorized\n{}", after.display());
    let vfr = after
        .layout
        .blocks()
        .flat_map(|b| after.layout.block_insts(b))
        .filter(|&i| {
            after.dfg.insts[i].opcode() == Opcode::A64Frinta
                && after.dfg.value_type(after.dfg.first_result(i)).is_vector()
        })
        .count();
    assert!(vfr >= 1, "no vector frinta\n{}", after.display());
}

#[test]
fn clamp_to_byte_store_matches_the_interpreter() {
    for n in [0, 1, 3, 4, 5, 15, 16, 17, 31, 63, 64, 65, 200, 255] {
        let before = cranelift_reader::parse_functions(&clamp_store(n, None)).unwrap().remove(0);
        let mut after = before.clone();
        run_vec(&mut after);
        let cfg = Config { trials: 4, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("n={n}: {m}\n---- after\n{}", after.display());
        }
    }
    let before = cranelift_reader::parse_functions(&clamp_store(0, Some(255))).unwrap().remove(0);
    let mut after = before.clone();
    run_vec(&mut after);
    let cfg = Config { trials: 64, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("masked n: {m}\n---- after\n{}", after.display());
    }
}

/// `PLIRON_UNROLL_NULLFOLD`'s top-page rule: after `load [p]`, `p == -4`
/// (an unrolled slice iterator's `p + 4 == 0`) is false. Without the
/// dominating access, or with a constant outside the top page, it stays.
const TOP_PAGE: &str = "function %f(i64, i64) -> i32 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 -4
    v3 = icmp eq v1, v2
    brif v3, block3, block1
block1:
    v4 = load.i32 notrap v0
    v5 = icmp eq v0, v2
    brif v5, block3, block2
block2:
    v6 = iconst.i64 -8192
    v7 = icmp ne v0, v6
    v8 = uextend.i32 v7
    v9 = iadd v4, v8
    return v9
block3:
    v10 = iconst.i32 7
    return v10
}";

#[test]
fn top_page_test_after_an_access_folds() {
    let before = cranelift_reader::parse_functions(TOP_PAGE).unwrap().remove(0);
    let mut after = before.clone();
    let cfg = ControlFlowGraph::with_function(&after);
    // `v5` only: `v3` tests a value nothing loads, `v7` a constant two
    // pages down.
    assert_eq!(pliron_clif_opt::jumpthread::fold_top_page_tests(&mut after, &cfg), 1, "{}", after.display());
    let s = after.display().to_string();
    assert!(s.contains("v3 = icmp eq v1, v2") && s.contains("v7 = icmp.i64 ne v0, v6"), "{s}");
    assert!(!s.contains("v5 = icmp"), "{s}");
}

/// `PLIRON_LDFWD_PUN`: an `i32` store read back as `f32` forwards
/// through a `bitcast` (an `array::IntoIter` copies `[f32; 3]` as words).
const PUN: &str = "function %f(i64) -> f32 {
    ss0 = explicit_slot 16, align = 16
block0(v0: i64):
    v1 = load.i32 notrap v0
    v2 = stack_addr.i64 ss0
    store notrap v1, v2+8
    v3 = load.f32 notrap v2+8
    return v3
}";

#[test]
fn int_store_forwards_to_a_float_load() {
    unsafe { std::env::set_var("PLIRON_LDFWD_PUN", "1") };
    let before = cranelift_reader::parse_functions(PUN).unwrap().remove(0);
    let mut after = before.clone();
    let cfg = ControlFlowGraph::with_function(&after);
    let pf = pliron_clif_opt::proots::facts_cfg(&after, &cfg);
    let ps = pliron_clif_opt::proots::alias_of(&pf);
    let n = pliron_clif_opt::loadfwd::run(
        &mut after,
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
    assert!(n >= 1, "{}", after.display());
    let s = after.display().to_string();
    assert!(s.contains("bitcast.f32") && !s.contains("load.f32"), "{s}");
    let cfg = Config { trials: 16, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}

/// `PLIRON_VEC_NNTHREAD`'s slot pun (`slotpun`, in `vecprep`): image's luma
/// loop stores its `[f32; 2]` coefficient pair (`v0`, one `i64`) into a
/// closure slot every trip and reads it back as two `f32`s, then
/// `dst[i] = clamp(round(src[i] * c0 + c1)) as u8`. `escape` also stores
/// the slot's address, so its bytes could be named elsewhere.
fn coef_slot(n: u32, escape: bool) -> String {
    let esc = if escape { "store notrap v50, v1" } else { "" };
    format!(
        "function %f(i64) {{
    ss0 = explicit_slot 1024, align = 16
    ss1 = explicit_slot 256, align = 16
    ss2 = explicit_slot 16, align = 8
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v40 = stack_addr.i64 ss1
    v2 = iconst.i64 {n}
    v3 = iconst.i64 0
    jump block1(v3)
block1(v4: i64):
    v5 = icmp ult v4, v2
    brif v5, block2, block3
block2:
    v50 = stack_addr.i64 ss2
    store.i64 notrap v0, v50
    {esc}
    v51 = load.f32 notrap v50
    v52 = load.f32 notrap v50+4
    v6 = iconst.i64 4
    v7 = imul v4, v6
    v8 = iadd v1, v7
    v9 = load.f32 notrap v8
    v53 = fmul v9, v51
    v54 = fadd v53, v52
    v10 = f32const 0x1.fe0000p7
    v11 = fmul v54, v10
    v12 = a64_frinta v11
    v13 = fcvt_to_uint_sat.i32 v12
    v14 = iconst.i32 0
    v15 = iconst.i32 255
    v16 = umax v13, v14
    v17 = umin v16, v15
    v18 = ireduce.i8 v17
    v19 = iadd v40, v4
    store notrap v18, v19
    v20 = iconst.i64 1
    v21 = iadd v4, v20
    jump block1(v21)
block3:
    return
}}"
    )
}

fn all_blocks(f: &Function) -> FxHashSet<cranelift_codegen::ir::Block> {
    f.layout.blocks().collect()
}

fn slot_accesses(f: &Function) -> usize {
    let s = f.display().to_string();
    s.lines().filter(|l| (l.contains("load") || l.contains("store")) && l.contains("v50")).count()
}

#[test]
fn slot_pun_forwards_the_coefficient_pair_and_drops_its_store() {
    for n in [0, 1, 5, 17, 64, 200] {
        let before = cranelift_reader::parse_functions(&coef_slot(n, false)).unwrap().remove(0);
        let mut after = before.clone();
        let k = { let bs = all_blocks(&after); pliron_clif_opt::slotpun::run(&mut after, &bs, true) };
        // Two loads forwarded, the store dropped.
        assert_eq!(k, 3, "n={n}\n{}", after.display());
        assert_eq!(slot_accesses(&after), 0, "n={n}\n{}", after.display());
        let s = after.display().to_string();
        assert!(s.contains("ushr") && s.contains("bitcast.f32"), "{s}");
        let cfg = Config { trials: 8, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("n={n}: {m}\n---- after\n{}", after.display());
        }
    }
}

#[test]
fn slot_pun_lets_loopvec_take_the_luma_loop() {
    let before = cranelift_reader::parse_functions(&coef_slot(200, false)).unwrap().remove(0);
    let mut plain = before.clone();
    assert_eq!(run_vec(&mut plain), 0, "the slot round trip is an `addr` bail\n{}", plain.display());
    let mut after = before.clone();
    { let bs = all_blocks(&after); pliron_clif_opt::slotpun::run(&mut after, &bs, true) };
    pliron_clif_opt::jumpthread::remove_dead_insts(&mut after, true);
    assert!(run_vec(&mut after) >= 1, "not vectorized\n{}", after.display());
    let cfg = Config { trials: 8, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}

#[test]
fn slot_pun_leaves_an_escaping_slot_and_a_big_endian_target() {
    let before = cranelift_reader::parse_functions(&coef_slot(17, true)).unwrap().remove(0);
    let mut after = before.clone();
    assert_eq!({ let bs = all_blocks(&after); pliron_clif_opt::slotpun::run(&mut after, &bs, true) }, 0, "{}", after.display());
    let before = cranelift_reader::parse_functions(&coef_slot(17, false)).unwrap().remove(0);
    let mut after = before.clone();
    // Only the narrowing pun needs little-endian; both loads are narrower.
    assert_eq!({ let bs = all_blocks(&after); pliron_clif_opt::slotpun::run(&mut after, &bs, false) }, 0, "{}", after.display());
}
