//! `punroll` through the merged latch's join (`PLIRON_LOOPROT_MERGE`):
//! the multi-latch scan-loop merge threads the carried state through the
//! merged join's block params, and the rotated counting test then reads
//! the join's params instead of the header's. zopfli's HistogramCombine
//! scan (target/lrmerge-work/hc-lit-looprot-m1.clif, the compression
//! +13k of docs/history/2026-12-02-looprot-merge-matrix.md) is exactly
//! this shape: both arms step the cursor uniformly, the end pointer is
//! carried unchanged — an invariant in fact, but visible to `latch_count`
//! only as a param of the join block, which dominates nothing.
//!
//! `PLIRON_PUNROLL_JOIN` resolves such single-valued joins back along
//! the incoming edges: every arm feeding the slot the same value means
//! the join param *is* that value. The counting test then reads the
//! affine recurrence and the invariant bound exactly as it did in the
//! unmerged multi-latch shape, and the region unrolls flat again.
//!
//! Red verification: with the knob unset (or the resolution removed) the
//! bound is a param of the dominated join block, `latch_count` rejects
//! it and nothing unrolls — the `unrolled` assertion fails.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings;
use pliron_clif_opt::pipeline::Analysis;

/// The rotated+merged scan loop: `block2` is the loop header (cursor,
/// end), `block5` the byte test and dispatch, `block3`/`block4` the scan
/// arms (both step the cursor by one, uniformly), `block10` the merged
/// join whose brif is the counting latch. The end pointer never changes
/// anywhere — but the latch test reads it as the join's param `v21`.
const MERGED_SCAN: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block1(v0, v1)
block1(v4: i64, v5: i64):
    v6 = icmp ult v4, v5
    brif v6, block2(v4, v5), block9
block2(v16: i64, v17: i64):
    jump block5
block5:
    v30 = uload8.i64 notrap v16
    v31 = iconst.i64 0
    v32 = icmp eq v30, v31
    v33 = iconst.i64 1
    v11 = iadd v16, v33
    brif v32, block3, block4
block3:
    store.i8 notrap v31, v16
    jump block10(v11, v17)
block4:
    jump block10(v11, v17)
block10(v20: i64, v21: i64):
    v22 = icmp ult v20, v21
    brif v22, block2(v20, v21), block9
block9:
    v23 = iconst.i64 0
    return v23
}";

/// The knob is read once per process: set it before the first pass call.
fn join_on() {
    // SAFETY: every test in this binary sets the same value before
    // anything reads it.
    unsafe {
        std::env::set_var("PLIRON_PUNROLL_JOIN", "1");
    }
}

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn verify(f: &Function) {
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

#[test]
fn merged_scan_loop_unrolls_through_the_join() {
    join_on();
    let mut f = parse(MERGED_SCAN);
    let mut an = Analysis::default();
    let n = pliron_clif_opt::punroll::run(&mut f, &mut an, "punrolljoin", &Default::default(), false);
    assert!(n > 0, "merged scan loop not unrolled:\n{}", f.display());
    verify(&f);
    // The flat unroll clones the byte test once per copy: several
    // `uload8`s where the rolled loop has one.
    let loads = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Uload8)
        .count();
    assert!(loads >= 4, "scan body not cloned:\n{}", f.display());
}

/// The resolution must not invent invariance: an arm that carries the
/// bound slot *divergently* (here the match arm shrinks the end pointer)
/// is a genuinely different value on each edge — no counting latch, no
/// unroll, with or without the through-join read.
#[test]
fn divergent_bound_slot_stays_rolled() {
    join_on();
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block1(v0, v1)
block1(v4: i64, v5: i64):
    v6 = icmp ult v4, v5
    brif v6, block2(v4, v5), block9
block2(v16: i64, v17: i64):
    jump block5
block5:
    v30 = uload8.i64 notrap v16
    v31 = iconst.i64 0
    v32 = icmp eq v30, v31
    v33 = iconst.i64 1
    v11 = iadd v16, v33
    v34 = isub v17, v33
    brif v32, block3, block4
block3:
    jump block10(v11, v34)
block4:
    jump block10(v11, v17)
block10(v20: i64, v21: i64):
    v22 = icmp ult v20, v21
    brif v22, block2(v20, v21), block9
block9:
    v23 = iconst.i64 0
    return v23
}";
    let mut f = parse(src);
    let mut an = Analysis::default();
    let n = pliron_clif_opt::punroll::run(&mut f, &mut an, "punrolljoin", &Default::default(), false);
    assert_eq!(n, 0, "divergent bound slot unrolled:\n{}", f.display());
    verify(&f);
}
