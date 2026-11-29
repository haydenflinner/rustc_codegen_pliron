//! dupweb: two params of one block that receive the identical SSA value on
//! every incoming edge are one value in two registers — the merge drops one
//! param and strips the slot from every edge. The divergent-edge case (the
//! regex exec_at shape: same value on the fast edges, provably different
//! values on a slow edge) must NOT merge.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

/// Loop whose header carries (x, x) on both the entry and the back edge.
const DUP: &str = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block1(v0, v0, v1)

block1(v2: i64, v3: i64, v4: i64):
    v106 = iconst.i64 1
    v5 = iadd v2, v106
    v6 = iadd v3, v2
    v7 = icmp ult v5, v4
    brif v7, block1(v5, v5, v4), block2(v6)

block2(v8: i64):
    return v8
}
";

#[test]
fn exact_duplicate_merges() {
    let before = parse(DUP);
    let mut after = before.clone();
    let k = pliron_clif_opt::dupweb::run(&mut after, &mut Analysis::default());
    assert!(k > 0, "nothing merged:\n{}", after.display());
    let text = after.display().to_string();
    // The header keeps two params, not three.
    assert!(
        text.lines().any(|l| l.starts_with("block1(") && l.matches(',').count() == 1),
        "header still carries the duplicate:\n{text}"
    );
    // Edges pass two args, not three.
    assert!(
        !text.lines().any(|l| l.contains("block1(") && l.matches(',').count() == 2 && !l.starts_with("block1(")),
        "an edge still passes three args:\n{text}"
    );
    let facts = Facts::default();
    let cfg = Config::default();
    if let Err(m) = check(&before, &after, &facts, &cfg) {
        panic!("{m}\n---- after\n{text}");
    }
}

/// The regex exec_at shape: positions equal on the fast edges, distinct on
/// one slow edge — merging is unsound and must not happen.
const DIVERGENT: &str = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block1(v0, v0, v1)

block1(v2: i64, v3: i64, v4: i64):
    v106 = iconst.i64 1
    v5 = iadd v2, v106
    v6 = iadd v3, v2
    v7 = icmp ult v5, v4
    brif v7, block1(v5, v5, v4), block3

block3:
    v107 = iconst.i64 7
    v9 = iadd v3, v107
    v10 = icmp ugt v9, v106
    brif v10, block1(v5, v9, v4), block2(v6)

block2(v8: i64):
    return v8
}
";

#[test]
fn divergent_pair_stays() {
    let mut f = parse(DIVERGENT);
    let n = pliron_clif_opt::dupweb::run(&mut f, &mut Analysis::default());
    assert_eq!(n, 0, "divergent pair merged:\n{}", f.display());
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&f, &flags).unwrap();
}
