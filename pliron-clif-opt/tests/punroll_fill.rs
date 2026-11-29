//! `punroll` on a pure splat fill of unknown length (`vec![elem; n]` /
//! `extend_with`): every memory effect is a store of a loop-invariant
//! value, so the K unrolled copies are independent and the amortized
//! control flow is the loop's whole cost. With `PLIRON_PUNROLL_FILL=1`
//! the counted-unknown-length rule relaxes for these; without it the
//! loop stays rolled (the generic counted rule).

use cranelift_codegen::ir::{Function, Inst, Opcode};
use cranelift_codegen::settings;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

/// HuffmanCode's `spec_from_elem` fill, post-rotation: a 4-byte element
/// stored as i16+i8 per iteration (byte 3 is padding — never stored),
/// pointer and index stepping in lockstep, `i + 1 < n` latch test.
const FILL: &str = "function %f(i64, i16, i8, i64) {
block0(v0: i64, v1: i16, v2: i8, v3: i64):
    v4 = iconst.i64 0
    v5 = icmp ult v4, v3
    brif v5, block1(v0, v4), block3
block1(v10: i64, v11: i64):
    store.i16 notrap v1, v10
    store.i8 notrap v2, v10+2
    v13 = iconst.i64 1
    v14 = iadd v11, v13
    v15 = iconst.i64 4
    v16 = iadd v10, v15
    v17 = icmp ult v14, v3
    brif v17, block1(v16, v14), block3
block3:
    return
}";

fn knobs_on() {
    // SAFETY: one test binary, the knob is set before any pass reads it.
    unsafe {
        std::env::set_var("PLIRON_PUNROLL_FILL", "1");
    }
}

fn insts(f: &Function) -> impl Iterator<Item = Inst> + '_ {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b))
}

fn stores(f: &Function) -> usize {
    insts(f)
        .filter(|&i| matches!(f.dfg.insts[i].opcode(), Opcode::Store | Opcode::Istore8))
        .count()
}

#[test]
fn pure_fill_unrolls_despite_unknown_length() {
    knobs_on();
    let before = cranelift_reader::parse_functions(FILL).unwrap().remove(0);
    let mut f = before.clone();
    let mut an = Analysis::default();
    let n = pliron_clif_opt::punroll::run(&mut f, &mut an, "fill", &Default::default(), false);
    assert!(n > 0, "fill not unrolled:\n{}", f.display());
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(&f, &flags).unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    // K copies of the two-store body inside one group block (a peel-only
    // outcome — the default without the knob — copies the body too, but
    // into single-element blocks of two stores each).
    let max_stores = f
        .layout
        .blocks()
        .map(|b| {
            f.layout
                .block_insts(b)
                .filter(|&i| matches!(f.dfg.insts[i].opcode(), Opcode::Store | Opcode::Istore8))
                .count()
        })
        .max()
        .unwrap_or(0);
    assert!(max_stores >= 8, "no group copies:\n{}", f.display());
    assert!(stores(&f) >= 6, "no group copies:\n{}", f.display());
    check(&before, &f, &Facts::default(), &Config::default()).unwrap_or_else(|m| panic!("{m}"));
}

#[test]
fn variant_store_is_not_a_fill() {
    knobs_on();
    // Same loop, but the stored value is computed per iteration: the
    // generic counted rule must keep it rolled.
    const VAR: &str = "function %f(i64, i16, i8, i64) {
block0(v0: i64, v1: i16, v2: i8, v3: i64):
    v4 = iconst.i64 0
    v5 = icmp ult v4, v3
    brif v5, block1(v0, v4), block3
block1(v10: i64, v11: i64):
    v20 = ireduce.i16 v11
    store.i16 notrap v20, v10
    store.i8 notrap v2, v10+2
    v13 = iconst.i64 1
    v14 = iadd v11, v13
    v15 = iconst.i64 4
    v16 = iadd v10, v15
    v17 = icmp ult v14, v3
    brif v17, block1(v16, v14), block3
block3:
    return
}";
    let before = cranelift_reader::parse_functions(VAR).unwrap().remove(0);
    let mut f = before.clone();
    let mut an = Analysis::default();
    pliron_clif_opt::punroll::run(&mut f, &mut an, "fill", &Default::default(), false);
    // A peel may copy the body, but no block may hold a whole unrolled
    // group: at most one element (two stores) per block.
    let max_stores = f
        .layout
        .blocks()
        .map(|b| {
            f.layout
                .block_insts(b)
                .filter(|&i| matches!(f.dfg.insts[i].opcode(), Opcode::Store | Opcode::Istore8))
                .count()
        })
        .max()
        .unwrap_or(0);
    assert!(max_stores <= 2, "variant store loop unrolled:\n{}", f.display());
}
