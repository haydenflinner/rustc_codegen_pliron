//! `PLIRON_UNROLL_EXITMERGE`: a constant-trip loop with a kept data exit
//! whose path joins the exhausted path before a loop value is read
//! (httparse's `offsetnz`: `clz`'s found-a-byte return and its `8` meet
//! in the caller's `8 + clz(high)`, which then passes the iterator's
//! carried byte on). No kept exit dominates the read, so without the
//! merge parameter `close_exits` refused the whole unroll.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

/// `h = 7; for i in 0..8 { b = (x >> 8i) & 255; if b != 0 { break i }
/// h = h * 31 + b + i } else { 8 }; return pos << 32 | h`: the running
/// hash `h` (a header parameter) is read at the join of both exits.
const SRC: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = iconst.i64 7
    jump block1(v1, v2)
block1(v3: i64, v4: i64):
    v5 = iconst.i64 8
    v6 = icmp ult v3, v5
    brif v6, block2, block3
block2:
    v7 = iconst.i64 8
    v8 = imul v3, v7
    v9 = ushr v0, v8
    v10 = iconst.i64 255
    v11 = band v9, v10
    v12 = iconst.i64 1
    v13 = iadd v3, v12
    v14 = iconst.i64 31
    v15 = imul v4, v14
    v16 = iadd v15, v11
    v17 = iadd v16, v3
    v18 = iconst.i64 0
    v19 = icmp eq v11, v18
    brif v19, block1(v13, v17), block4
block3:
    v20 = iconst.i64 8
    jump block5(v20)
block4:
    jump block5(v3)
block5(v21: i64):
    v22 = iconst.i64 32
    v23 = ishl v21, v22
    v24 = bor v23, v4
    return v24
}";

fn has_back_edge(f: &Function) -> bool {
    let order: Vec<_> = f.layout.blocks().collect();
    let pos = |b| order.iter().position(|&x| x == b).unwrap();
    order.iter().any(|&b| {
        let t = f.layout.last_inst(b).unwrap();
        f.dfg.insts[t]
            .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
            .iter()
            .any(|bc| pos(bc.block(&f.dfg.value_lists)) <= pos(b))
    })
}

#[test]
fn a_read_at_the_join_of_a_kept_exit_and_the_exhausted_path_unrolls() {
    // This test binary holds only this test: the knobs are read once.
    unsafe { std::env::set_var("PLIRON_UNROLL_EXITS", "8") };
    unsafe { std::env::set_var("PLIRON_UNROLL_EXITMERGE", "1") };
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    assert!(has_back_edge(&before));
    let mut f: Function = before.clone();
    let n = pliron_clif_opt::unroll::run_with(
        &mut f,
        &mut Analysis::default(),
        &rustc_hash::FxHashSet::default(),
        &pliron_clif_opt::vmap::VMap::default(),
        &std::collections::HashMap::default(),
        false,
    );
    pliron_clif_opt::jumpthread::remove_unreachable_blocks(&mut f);
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(&before, &f, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", f.display());
    }
    assert_eq!(n, 1, "the loop did not unroll:\n{}", f.display());
    assert!(!has_back_edge(&f), "a loop is left:\n{}", f.display());
    cranelift_codegen::verifier::verify_function(&f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}
