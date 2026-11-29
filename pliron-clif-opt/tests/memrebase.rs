//! `memrebase`: a rotated loop's memory access on the pre-update cursor
/// (`uload8 p+1` dominated by the recurrence step `w = iadd p, 1` that
/// the back edge passes to `p`) re-bases onto the step (`uload8 w+0`) —
/// the same ring address, and the pre-update cursor can die at the step
/// instead of forcing a back-edge copy (`compress_inner`'s per-byte
/// `mov`). Differentially checked.

use cranelift_codegen::ir::{Function, InstructionData};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::target::Target;

// The compress_inner shape: block2's `uload8 v7+1` is dominated by the
// step `v11 = iadd v7, 1` that the back edge passes to `v7`.
const ROT: &str = "function %t(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = iconst.i32 0
    jump block2(v0, v3)
block2(v7: i64, v8: i32):
    v10 = iconst.i64 1
    v11 = iadd v7, v10
    v13 = icmp eq v11, v1
    brif v13, block5, block3
block3:
    v14 = uload8.i32 notrap v7+1
    v15 = iadd.i32 v8, v14
    jump block2(v11, v15)
block5:
    return v1
}";

// The same loop, but the read is at offset 0: post-index territory,
// memrebase must not touch it.
const ZERO: &str = "function %t(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = iconst.i32 0
    jump block2(v0, v3)
block2(v7: i64, v8: i32):
    v10 = iconst.i64 1
    v11 = iadd v7, v10
    v13 = icmp eq v11, v1
    brif v13, block5, block3
block3:
    v14 = uload8.i32 notrap v7
    v15 = iadd.i32 v8, v14
    jump block2(v11, v15)
block5:
    return v1
}";

// The read is not dominated by the step (it is in the step's own block,
// ahead of it): unchanged.
const BEFORE: &str = "function %t(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = iconst.i32 0
    jump block2(v0, v3)
block2(v7: i64, v8: i32):
    v14 = uload8.i32 notrap v7+1
    v10 = iconst.i64 1
    v11 = iadd v7, v10
    v13 = icmp eq v11, v1
    brif v13, block5, block2(v11, v8)
block5:
    return v1
}";

// The `iadd` is not the value the back edge passes (the loop carries
// something else): no recurrence, no rewrite.
const NORECUR: &str = "function %t(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i32 0
    jump block2(v0, v3)
block2(v7: i64, v8: i32):
    v10 = iconst.i64 1
    v11 = iadd v7, v10
    v13 = icmp eq v11, v1
    brif v13, block5, block3
block3:
    v14 = uload8.i32 notrap v7+1
    jump block2(v2, v14)
block5:
    return v1
}";

// A store is a memory access too.
const STORE: &str = "function %t(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block2(v0)
block2(v7: i64):
    v10 = iconst.i64 8
    v11 = iadd v7, v10
    v13 = icmp eq v11, v1
    brif v13, block5, block3
block3:
    v14 = iconst.i32 7
    store.i32 notrap v14, v7+8
    jump block2(v11)
block5:
    return v1
}";

// The adjusted offset would not encode: step +1, read at -300 becomes
// -301, outside the signed-9-bit window and negative (no scaled uimm12).
const NOENCODE: &str = "function %t(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = iconst.i32 0
    jump block2(v0, v3)
block2(v7: i64, v8: i32):
    v10 = iconst.i64 1
    v11 = iadd v7, v10
    v13 = icmp eq v11, v1
    brif v13, block5, block3
block3:
    v14 = uload8.i32 notrap v7-300
    v15 = iadd.i32 v8, v14
    jump block2(v11, v15)
block5:
    return v1
}";

// The counted loop: `icmp ne v7, 2` reads the pre-update counter after
// the step `v11 = isub v7, 1` — equality rebases exactly to
// `icmp ne v11, 1`.
const CMPCOUNT: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v20 = iconst.i64 10
    jump block2(v20)
block2(v7: i64):
    v10 = iconst.i64 1
    v11 = isub v7, v10
    v12 = iconst.i64 2
    v13 = icmp ne v7, v12
    brif v13, block3, block5
block3:
    jump block2(v11)
block5:
    return v7
}";

// The bound is a loop-invariant value, not a constant: the offset
// `v1 + 1` is hoisted ahead of the loop and the test reads the step.
const CMPINV: &str = "function %t(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block2(v0)
block2(v7: i64):
    v10 = iconst.i64 1
    v11 = iadd v7, v10
    v13 = icmp eq v7, v1
    brif v13, block5, block3
block3:
    jump block2(v11)
block5:
    return v7
}";

// Ordered compares are not ring bijections: `icmp ult` must stay.
const CMPORD: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v20 = iconst.i64 10
    jump block2(v20)
block2(v7: i64):
    v10 = iconst.i64 1
    v11 = isub v7, v10
    v12 = iconst.i64 2
    v13 = icmp ult v7, v12
    brif v13, block3, block5
block3:
    jump block2(v11)
block5:
    return v7
}";

// The compare is ahead of the step in the step's own block: not
// dominated, unchanged.
const CMPBEFORE: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v20 = iconst.i64 10
    jump block2(v20)
block2(v7: i64):
    v12 = iconst.i64 2
    v13 = icmp ne v7, v12
    v10 = iconst.i64 1
    v11 = isub v7, v10
    brif v13, block3, block5
block3:
    jump block2(v11)
block5:
    return v7
}";

// A zero test is `cbz`/`cbnz` on aarch64 — the branch is the compare —
// and the rebased test against `0 + J` never is one. The rewrite would
// trade the copy for a `cmp` in the same loop: it must not fire.
const CMPZERO: &str = "function %t(i64) -> i64 {
block0(v0: i64):
    v20 = iconst.i64 10
    jump block2(v20)
block2(v7: i64):
    v10 = iconst.i64 1
    v11 = isub v7, v10
    v12 = iconst.i64 0
    v13 = icmp ne v7, v12
    brif v13, block3, block5
block3:
    jump block2(v11)
block5:
    return v7
}";

fn run(src: &str) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut f = before.clone();
    let n = pliron_clif_opt::rebase::run_mem(&mut f, &mut Analysis::default(), Target::aarch64());
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    (before, f, n)
}

fn diffcheck(before: &Function, f: &Function) {
    let mut cfg = Config::default();
    cfg.trials = 64;
    if let Err(m) = check(before, f, &Facts::default(), &cfg) {
        panic!("{m}\n{}", f.display());
    }
}

/// The base operand and offset of the first `uload8`/`store` in the
/// function, for shape assertions.
fn mem_ops(f: &Function) -> Vec<(cranelift_codegen::ir::Value, i32)> {
    let mut out = Vec::new();
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            match f.dfg.insts[i] {
                InstructionData::Load { arg, offset, .. } => out.push((arg, i32::from(offset))),
                InstructionData::Store { args, offset, .. } => out.push((args[1], i32::from(offset))),
                _ => {}
            }
        }
    }
    out
}

#[test]
fn rotated_read_rebases_onto_the_step() {
    let (before, f, n) = run(ROT);
    assert_eq!(n, 1, "{}", f.display());
    // The load now reads the step `v11` with offset 0.
    let ops = mem_ops(&f);
    assert_eq!(ops.len(), 1, "{}", f.display());
    assert_eq!(ops[0].1, 0, "{}", f.display());
    diffcheck(&before, &f);
}

#[test]
fn zero_offset_is_post_index_territory() {
    let (_, f, n) = run(ZERO);
    assert_eq!(n, 0, "{}", f.display());
}

#[test]
fn use_before_the_step_stays() {
    let (_, f, n) = run(BEFORE);
    assert_eq!(n, 0, "{}", f.display());
}

#[test]
fn no_recurrence_no_rewrite() {
    let (_, f, n) = run(NORECUR);
    assert_eq!(n, 0, "{}", f.display());
}

#[test]
fn stores_rebase_too() {
    let (before, f, n) = run(STORE);
    assert_eq!(n, 1, "{}", f.display());
    let ops = mem_ops(&f);
    assert_eq!(ops[0].1, 0, "{}", f.display());
    diffcheck(&before, &f);
}

#[test]
fn unencodable_offset_stays() {
    let (_, f, n) = run(NOENCODE);
    assert_eq!(n, 0, "{}", f.display());
}

/// The icmp operand pairs in the function, for shape assertions.
fn cmp_ops(f: &Function) -> Vec<(cranelift_codegen::ir::Value, cranelift_codegen::ir::Value)> {
    let mut out = Vec::new();
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if let InstructionData::IntCompare { args, .. } = f.dfg.insts[i] {
                out.push((args[0], args[1]));
            }
        }
    }
    out
}

#[test]
fn counted_loop_compare_rebases() {
    let (before, f, n) = run(CMPCOUNT);
    assert_eq!(n, 1, "{}", f.display());
    // The compare no longer reads the pre-update param v7.
    let cmps = cmp_ops(&f);
    assert_eq!(cmps.len(), 1, "{}", f.display());
    let v7 = cranelift_codegen::ir::Value::from_u32(7);
    assert!(
        cmps[0].0 != v7 && cmps[0].1 != v7,
        "compare still reads the pre-update counter\n{}",
        f.display()
    );
    diffcheck(&before, &f);
}

#[test]
fn invariant_bound_hoists_the_offset() {
    let (before, f, n) = run(CMPINV);
    assert_eq!(n, 1, "{}", f.display());
    let v7 = cranelift_codegen::ir::Value::from_u32(7);
    let cmps = cmp_ops(&f);
    assert!(
        cmps[0].0 != v7 && cmps[0].1 != v7,
        "compare still reads the pre-update param\n{}",
        f.display()
    );
    diffcheck(&before, &f);
}

#[test]
fn ordered_compare_stays() {
    let (_, f, n) = run(CMPORD);
    assert_eq!(n, 0, "{}", f.display());
}

#[test]
fn compare_before_the_step_stays() {
    let (_, f, n) = run(CMPBEFORE);
    assert_eq!(n, 0, "{}", f.display());
}

#[test]
fn zero_test_stays_cbz() {
    let (_, f, n) = run(CMPZERO);
    assert_eq!(n, 0, "{}", f.display());
}
