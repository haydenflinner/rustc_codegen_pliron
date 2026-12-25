//! `PLIRON_LOOPROT_XPRED` and `PLIRON_LOOPROT_SUCCSINK`: `take(n)` over a
//! slice iterator, once its `Option` join is threaded, is a header chain of
//! two exit tests that both go to one exit block reading the accumulator
//! (image's `filter_symmetric_row` tap loop). Without `XPRED` rotation bails
//! (the second test's edge cannot feed the exit's new parameter) and every
//! trip ends in `jump header`. Without `SUCCSINK` the header's offset
//! `s = i * 4`, read only by the body, becomes a carried parameter.
//!
//! The process reads `PLIRON_*` once: run with `PLIRON_LOOPROT_XPRED=0` or
//! `PLIRON_LOOPROT_SUCCSINK=0` to see the tests fail.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::vmap::VMap;
use rustc_hash::FxHashMap;

fn rotate(src: &str) -> (Function, Function, usize) {
    for k in ["PLIRON_LOOPROT_XPRED", "PLIRON_LOOPROT_SUCCSINK"] {
        if std::env::var(k).is_err() {
            unsafe { std::env::set_var(k, "1") };
        }
    }
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::looprot::run_with(
        &mut after,
        &mut Analysis::default(),
        &mut VMap::default(),
        false,
        &FxHashMap::default(),
    );
    (before, after, k)
}

/// Jumps to `block1` (the header) left in the function.
fn jumps_to_header(f: &Function) -> usize {
    let h = f.layout.blocks().nth(1).unwrap();
    f.layout
        .blocks()
        .filter_map(|b| f.layout.last_inst(b))
        .filter(|&t| f.dfg.insts[t].opcode() == Opcode::Jump)
        .filter(|&t| {
            f.dfg.insts[t].branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)[0]
                .block(&f.dfg.value_lists)
                == h
        })
        .count()
}

/// `for (i, &c) in k.iter().take(n).enumerate() { acc += c + a[i * 4] }`:
/// `block1` tests the take counter, `block2` the iterator's end, both exit
/// to `block4`, which returns the accumulator. `v13 = i * 4` is computed in
/// the header and read only by the body.
const TAKE: &str = "function %f(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    jump block1(v0, v1, v4, v4)
block1(v10: i64, v11: i64, v12: i64, v20: i64):
    v5 = iconst.i64 2
    v13 = ishl v20, v5
    v14 = icmp eq v10, v4
    brif v14, block4, block2
block2:
    v15 = icmp eq v11, v2
    brif v15, block4, block3
block3:
    v16 = uload8.i64 notrap v11
    v21 = iadd v3, v13
    v22 = uload8.i64 notrap v21
    v17 = iadd v12, v16
    v23 = iadd v17, v22
    v6 = iconst.i64 -1
    v18 = iadd v10, v6
    v7 = iconst.i64 1
    v19 = iadd v11, v7
    v24 = iadd v20, v7
    jump block1(v18, v19, v23, v24)
block4:
    return v12
}";

#[test]
fn a_two_test_header_chain_rotates() {
    let (before, after, k) = rotate(TAKE);
    assert_eq!(k, 1, "not rotated:\n{}", after.display());
    // The entry's jump and the latch; afterwards only the entry.
    assert_eq!(jumps_to_header(&before), 2);
    assert_eq!(jumps_to_header(&after), 1, "latch still jumps to the header:\n{}", after.display());
    let cfg = Config { trials: 128, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}

#[test]
fn the_body_offset_is_not_carried() {
    let (_, after, k) = rotate(TAKE);
    assert_eq!(k, 1, "not rotated:\n{}", after.display());
    // `block2` is the rotated loop's header: counter, cursor, accumulator
    // and index, not also `i * 4`.
    let b2 = after.layout.blocks().nth(2).unwrap();
    assert_eq!(after.dfg.block_params(b2).len(), 4, "{}", after.display());
    // The shift sits in the body, under the end test.
    let shl = after
        .layout
        .blocks()
        .find(|&b| after.layout.block_insts(b).any(|i| after.dfg.insts[i].opcode() == Opcode::Ishl))
        .unwrap();
    assert_ne!(shl, after.layout.blocks().nth(1).unwrap(), "{}", after.display());
}
