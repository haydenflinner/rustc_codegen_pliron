//! core's `from_str_radix` digit loop (bench kernel `parse_only`,
//! `docs/history/2026-12-21-parse-only-attrib.md`): `while let [c, rest @
//! ..] = digits` under `digits.len() <= 8`.
//!
//! - `PLIRON_CMPCANCEL_SUB`: `cparm` merges the length counter into the
//!   pointer, so the exit test is `(p + 1 - p0) != len0`; `cmpcancel`
//!   makes it `p + 1 != p0 + len0` with the sum outside the loop.
//! - `PLIRON_BUNROLL_UB`: the loop's trip count is bounded only by the
//!   `len <= 8` fact above it; `bunroll` clones it `9` times, the
//!   original loop staying as the tail.
//!
//! Both differentially checked.

use cranelift_codegen::ir::{Function, InstructionData, Opcode, ValueDef};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::cmpcancel;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

fn knobs() {
    unsafe {
        std::env::set_var("PLIRON_CMPCANCEL_SUB", "1");
        std::env::set_var("PLIRON_BUNROLL_UB", "1");
    }
}

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn verify(f: &Function) {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

fn diff(before: &Function, after: &Function) {
    let cfg = Config { trials: 256, ..Config::default() };
    match check(before, after, &Facts::default(), &cfg) {
        Err(m) => panic!("{m}\n{}", after.display()),
        Ok(s) => assert!(s.compared >= 128, "{} compared, {} inconclusive ({:?})", s.compared, s.inconclusive, s.why),
    }
}

/// The digit loop as `cparm` leaves it: the pointer is the only counter,
/// the length is `len0 - (p - p0)`.
const MERGED: &str = "function %f(i64, i64) -> i32 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 7
    v3 = band v1, v2
    v4 = iconst.i64 1
    v5 = iadd v3, v4
    v6 = iconst.i32 0
    jump block1(v0, v6)
block1(v10: i64, v11: i32):
    v12 = uload8.i32 notrap v10
    v13 = iconst.i32 10
    v14 = imul v11, v13
    v15 = iadd v14, v12
    v16 = iadd v10, v4
    v17 = isub v16, v0
    v18 = icmp ne v17, v5
    brif v18, block1(v16, v15), block2
block2:
    return v15
}";

#[test]
fn cmpcancel_sub_tests_the_end_pointer() {
    knobs();
    let before = parse(MERGED);
    let mut after = before.clone();
    assert_eq!(cmpcancel::run_with(&mut after, false), 1, "{}", after.display());
    verify(&after);
    // The exit test compares the stepped pointer with `p0 + n`, built in
    // the entry block.
    let h = after.layout.blocks().nth(1).unwrap();
    let t = after.layout.last_inst(h).unwrap();
    let InstructionData::Brif { arg, .. } = after.dfg.insts[t] else { panic!() };
    let ValueDef::Result(ci, _) = after.dfg.value_def(arg) else { panic!() };
    let InstructionData::IntCompare { args, .. } = after.dfg.insts[ci] else { panic!() };
    let ValueDef::Result(ri, _) = after.dfg.value_def(args[1]) else { panic!("{}", after.display()) };
    assert_eq!(after.dfg.insts[ri].opcode(), Opcode::Iadd, "{}", after.display());
    assert_eq!(after.layout.inst_block(ri), after.layout.entry_block(), "{}", after.display());
    let ValueDef::Result(li, _) = after.dfg.value_def(args[0]) else { panic!() };
    assert_eq!(after.layout.inst_block(li), Some(h), "{}", after.display());
    diff(&before, &after);
}

/// `(a - p) == b` reads as `p == a - b`; a subtraction with another use
/// stays.
#[test]
fn cmpcancel_sub_reversed_and_shared() {
    knobs();
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 7
    v19 = band v1, v2
    v20 = iconst.i64 1
    v3 = iadd v19, v20
    v4 = iadd v0, v3
    v5 = iconst.i64 0
    jump block1(v0, v5)
block1(v10: i64, v11: i64):
    v12 = uload8.i64 notrap v10
    v13 = iadd v11, v12
    v14 = iconst.i64 1
    v15 = iadd v10, v14
    v16 = isub v4, v15
    v17 = icmp ne v16, v5
    brif v17, block1(v15, v13), block2
block2:
    return v13
}";
    let before = parse(src);
    let mut after = before.clone();
    assert_eq!(cmpcancel::run_with(&mut after, false), 1, "{}", after.display());
    verify(&after);
    diff(&before, &after);

    let shared = src.replace("return v13", "v18 = iadd v13, v16\n    return v18");
    let mut f = parse(&shared);
    assert_eq!(cmpcancel::run_with(&mut f, false), 0, "{}", f.display());
}

/// An operand defined in the loop is not moved out.
#[test]
fn cmpcancel_sub_keeps_a_varying_bound() {
    knobs();
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    jump block1(v0, v2)
block1(v10: i64, v11: i64):
    v12 = uload8.i64 notrap v10
    v14 = iconst.i64 1
    v15 = iadd v10, v14
    v13 = iadd v11, v14
    v16 = isub v15, v0
    v17 = icmp ne v16, v12
    brif v17, block1(v15, v13), block2
block2:
    return v13
}";
    let mut f = parse(src);
    assert_eq!(cmpcancel::run_with(&mut f, false), 0, "{}", f.display());
}

/// The loop as `bunroll` sees it: `(ptr, len, acc)`, `len` stepped down,
/// tested `len >= 1` at the header, under `len <= 8` (`len = n & 15`:
/// half the inputs take the other path). Bytes under 200 are digits.
const DIGITS: &str = "function %f(i64, i64) -> i32 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 15
    v3 = band v1, v2
    v4 = iconst.i64 8
    v5 = icmp ule v3, v4
    v6 = iconst.i32 0
    brif v5, block1(v0, v3, v6), block4
block1(v10: i64, v11: i64, v12: i32):
    v13 = iconst.i64 1
    v14 = icmp uge v11, v13
    brif v14, block2, block3(v12)
block2:
    v15 = uload8.i32 notrap v10
    v16 = iconst.i32 200
    v17 = icmp ult v15, v16
    brif v17, block5, block4
block5:
    v18 = iconst.i32 10
    v20 = imul v12, v18
    v21 = iadd v20, v15
    v22 = iadd v10, v13
    v23 = isub v11, v13
    jump block1(v22, v23, v21)
block3(v30: i32):
    return v30
block4:
    v40 = iconst.i32 -1
    return v40
}";

fn header_copies(f: &Function) -> usize {
    // Blocks that test a length against 1: the original header and its
    // clones.
    f.layout
        .blocks()
        .filter(|&b| {
            f.layout.block_insts(b).any(|i| {
                matches!(f.dfg.insts[i], InstructionData::IntCompare { cond, .. }
                    if cond == cranelift_codegen::ir::condcodes::IntCC::UnsignedGreaterThanOrEqual)
            })
        })
        .count()
}

#[test]
fn bunroll_ub_clones_a_fact_bounded_loop() {
    knobs();
    let before = parse(DIGITS);
    let mut after = before.clone();
    let n = pliron_clif_opt::bunroll::run(&mut after, &mut Analysis::default());
    assert_eq!(n, 1, "{}", after.display());
    verify(&after);
    // Nine header visits (`len` 8..0) plus the original loop, which the
    // last copy (`len == 0`, its test now a jump out) no longer enters.
    assert_eq!(header_copies(&after), 10, "{}", after.display());
    let h = after.layout.blocks().nth(1).unwrap();
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(&after);
    let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(&after, &cfg);
    assert!(!dt.is_reachable(h), "the tail loop is still entered:\n{}", after.display());
    diff(&before, &after);
}

/// Without the `len <= 8` fact there is no bound and no unroll.
#[test]
fn bunroll_ub_needs_the_fact() {
    knobs();
    let src = DIGITS.replace("brif v5, block1(v0, v3, v6), block4", "jump block1(v0, v1, v6)");
    let mut f = parse(&src);
    let n = pliron_clif_opt::bunroll::run(&mut f, &mut Analysis::default());
    assert_eq!(n, 0, "{}", f.display());
}

/// A bound above `MAX_ITERS` header visits is left alone.
#[test]
fn bunroll_ub_respects_the_cap() {
    knobs();
    let src = DIGITS.replace("v2 = iconst.i64 15", "v2 = iconst.i64 63").replace("v4 = iconst.i64 8", "v4 = iconst.i64 40");
    let mut f = parse(&src);
    let n = pliron_clif_opt::bunroll::run(&mut f, &mut Analysis::default());
    assert_eq!(n, 0, "{}", f.display());
}

/// A test on `len - 1` (a negative offset) proves no bound: `len - 1`
/// wraps above the limit when `len` is 0.
#[test]
fn bunroll_ub_rejects_a_negative_offset() {
    knobs();
    let src = DIGITS.replace(
        "    v14 = icmp uge v11, v13\n",
        "    v50 = isub v11, v13\n    v14 = icmp uge v50, v13\n",
    );
    assert_ne!(src, DIGITS);
    let mut f = parse(&src);
    let n = pliron_clif_opt::bunroll::run(&mut f, &mut Analysis::default());
    assert_eq!(n, 0, "{}", f.display());
}
