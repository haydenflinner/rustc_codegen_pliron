//! `rangefold` rewrites the first interval's `brif` to branch on the
//! merged test, with the second interval's miss edge as its own miss
//! edge. When the second interval's blocks have another predecessor, that
//! `brif` stays, and the two must not share one `BlockCall` value list: a
//! later pass that edits one edge's arguments would rewrite the other's
//! too. `cparm`'s parameter drops stripped such a list twice and indexed
//! past its end (binggan's `LenWithoutControlChars`, x86-64, found by the
//! 2026-12-22 x86-64 crates sweep).

use cranelift_codegen::ir::Function;
use pliron_clif_opt::pipeline::shared_block_call;
use pliron_clif_opt::rangefold;

/// `'a'..='z' | 'A'..='Z'` (as `rangefold_early.rs`), with a second way
/// into the upper-case test (`v2`) and a parameter on the miss block.
const SRC: &str = r#"
function %alpha(i32, i64, i8) -> i64 {
block0(v0: i32, v1: i64, v2: i8):
    brif v2, block2, block9

block9:
    v101 = iconst.i32 97
    v3 = icmp uge v0, v101
    brif v3, block1, block2

block1:
    v102 = iconst.i32 123
    v4 = icmp ult v0, v102
    brif v4, block5, block2

block2:
    v103 = iconst.i32 65
    v5 = icmp uge v0, v103
    brif v5, block3, block4(v1)

block3:
    v104 = iconst.i32 91
    v6 = icmp ult v0, v104
    brif v6, block5, block4(v1)

block4(v20: i64):
    return v20

block5:
    v10 = iconst.i64 1
    v11 = iadd v1, v10
    return v11
}
"#;

#[test]
fn rangefold_does_not_share_a_surviving_branchs_miss_edge() {
    let mut f: Function = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    assert!(rangefold::run_with(&mut f, 1) > 0, "no fold:\n{}", f.display());
    if let Some((a, b)) = shared_block_call(&f) {
        panic!("{a} and {b} share one branch argument list:\n{}", f.display());
    }
}
