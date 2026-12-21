//! `PLIRON_COUNT_SWAP=1`: `loopidiom::count` reads an exit test whose
//! induction variable is the right operand (`icmp ugt n, i`, what
//! `slice::reverse`'s `while i < n` lowers to) as `i < n`. Without it the
//! test stayed `ugt` and loopvec bailed (`trips_idx ... ugt`), so `sortw`'s
//! 200k-element reverses ran a scalar swap; LLVM vectorizes them with
//! `ldp q; ext; stp q`. Checked against the interpreter at trip counts
//! around each vector tier.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

fn run_vec(f: &mut Function) -> usize {
    // The knob is parsed once per process; every test here wants it on.
    unsafe { std::env::set_var("PLIRON_COUNT_SWAP", "1") };
    pliron_clif_opt::loopvec::run(
        f,
        &mut Analysis::default(),
        "revswap",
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
            matches!(f.dfg.insts[i].opcode(), Opcode::Load | Opcode::Store)
                && f.dfg.inst_results(i).iter().chain(f.dfg.inst_args(i).first()).any(|&r| f.dfg.value_type(r).is_vector())
        })
        .count()
}

/// `slice::reverse` on a `[u64; 2 * n]` stack slot, `n` the half length:
/// `swap(a[i], b[n - 1 - i])` for `i` in `0..n`, with `b = a + n`. The
/// exit test keeps the bound on the left (`n > i`). `n` is `param & mask`
/// when `mask` is given, else the constant `n`.
fn revswap(n: u32, mask: Option<u32>) -> String {
    let bound = match mask {
        Some(m) => format!("v30 = iconst.i64 {m}\n    v2 = band v0, v30"),
        None => format!("v2 = iconst.i64 {n}"),
    };
    format!(
        "function %f(i64) {{
    ss0 = explicit_slot 1024, align = 16
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    {bound}
    v3 = iconst.i64 0
    v20 = iconst.i64 3
    v21 = ishl v2, v20
    v22 = iadd v1, v21
    v23 = iconst.i64 1
    v24 = isub v2, v23
    jump block1(v3)
block1(v4: i64):
    v5 = icmp ugt v2, v4
    brif v5, block2, block3
block2:
    v6 = ishl v4, v20
    v7 = iadd v1, v6
    v8 = load.i64 notrap v7
    v9 = isub v24, v4
    v10 = ishl v9, v20
    v11 = iadd v22, v10
    v12 = load.i64 notrap v11
    store notrap v12, v7
    store notrap v8, v11
    v13 = iadd v4, v23
    jump block1(v13)
block3:
    return
}}"
    )
}

#[test]
fn reverse_swap_with_bound_on_the_left_is_vectorized() {
    let before = cranelift_reader::parse_functions(&revswap(0, Some(63))).unwrap().remove(0);
    let mut after = before.clone();
    let k = run_vec(&mut after);
    assert!(k >= 1, "not vectorized\n{}", after.display());
    assert!(vector_ops(&after) >= 4, "no vector loads/stores\n{}", after.display());
}

#[test]
fn reverse_swap_matches_the_interpreter() {
    for n in [0, 1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63] {
        let before = cranelift_reader::parse_functions(&revswap(n, None)).unwrap().remove(0);
        let mut after = before.clone();
        run_vec(&mut after);
        let cfg = Config { trials: 4, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("n={n}: {m}\n---- after\n{}", after.display());
        }
    }
    let before = cranelift_reader::parse_functions(&revswap(0, Some(63))).unwrap().remove(0);
    let mut after = before.clone();
    run_vec(&mut after);
    let cfg = Config { trials: 64, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("masked n: {m}\n---- after\n{}", after.display());
    }
}
