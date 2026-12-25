//! `PLIRON_BITCAST_CHAIN=1`: a chain of little-endian bitcasts reads only
//! its source's bytes, so `bitcast.T (bitcast.U x)` is `bitcast.T x` and a
//! chain whose ends agree is its source. `vmull_p64`'s `p128` went
//! `i64x2 -> i8x16 -> i128 -> i64x2`, the `i128` a general-register pair
//! on aarch64.

use cranelift_codegen::ir::Opcode;
use pliron_clif_opt::clifpeep::bitcast_pairs_with;
use pliron_clif_opt::diffcheck::{Config, Facts, check};

const SRC: &str = "function %f(i64x2, i64x2) -> i64x2 {
block0(v0: i64x2, v1: i64x2):
    v2 = bxor v0, v1
    v3 = bitcast.i8x16 little v2
    v4 = bitcast.i128 little v3
    v5 = bitcast.i64x2 little v4
    v6 = bitcast.i32x4 little v4
    v7 = bitcast.i64x2 little v6
    v8 = iadd v5, v7
    return v8
}";

fn live_bitcasts(f: &cranelift_codegen::ir::Function) -> usize {
    let mut g = f.clone();
    pliron_clif_opt::jumpthread::remove_dead_insts(&mut g, true);
    g.layout
        .blocks()
        .flat_map(|b| g.layout.block_insts(b).collect::<Vec<_>>())
        .filter(|&i| g.dfg.insts[i].opcode() == Opcode::Bitcast)
        .count()
}

#[test]
fn a_bitcast_chain_ends_at_its_source() {
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut off = before.clone();
    bitcast_pairs_with(&mut off, false);
    assert_eq!(live_bitcasts(&off), 5, "{}", off.display());
    let mut f = before.clone();
    assert!(bitcast_pairs_with(&mut f, true) > 0);
    assert_eq!(live_bitcasts(&f), 0, "{}", f.display());
    let cfg = Config { trials: 2000, ..Config::default() };
    if let Err(m) = check(&before, &f, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", f.display());
    }
}

#[test]
fn a_big_endian_link_stops_the_chain() {
    let src = SRC.replace("v4 = bitcast.i128 little v3", "v4 = bitcast.i128 big v3");
    let mut f = cranelift_reader::parse_functions(&src).unwrap().remove(0);
    bitcast_pairs_with(&mut f, true);
    // `v3`'s cast stays (the `big` link reads it), `v6 -> v7` folds to `v4`.
    assert!(live_bitcasts(&f) >= 2, "{}", f.display());
}
