//! `PLIRON_MERGETHREAD_BACKEDGE`: specialize loop back-edges passing
//! constants through a small storing merge block (`uextend; iadd; store;
//! icmp eq n, 16; brif`), leaving exit edges on the shared merge block and
//! folding its `brif` to a `jump` when all remaining edges decide the exit.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

const CHUNK_LOOP: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    jump block1(v0)
block1(v3: i64):
    v4 = isub v1, v3
    v5 = iconst.i64 16
    v6 = icmp uge v4, v5
    brif v6, block2, block7(v3)
block2:
    v7 = uload8.i32 notrap v3
    v8 = iconst.i32 0
    v9 = icmp eq v7, v8
    v10 = iconst.i32 16
    brif v9, block5(v10), block3
block3:
    v11 = iconst.i32 1
    v12 = icmp eq v7, v11
    v13 = iconst.i32 1
    v14 = iconst.i32 2
    brif v12, block5(v13), block4
block4:
    jump block5(v14)
block5(v15: i32):
    v16 = uextend.i64 v15
    v17 = iadd v3, v16
    store.i64 notrap v17, v2
    v18 = iconst.i32 16
    v19 = icmp eq v15, v18
    brif v19, block1(v17), block6(v17)
block6(v20: i64):
    return v20
block7(v21: i64):
    return v21
}";

#[test]
fn specializes_chunk_loop_backedge_and_folds_exit_merge() {
    if std::env::var_os("PLIRON_MERGETHREAD_BACKEDGE").is_none() {
        // SAFETY: passing `PLIRON_MERGETHREAD_BACKEDGE=0` overrides this to
        // verify the test fails without the transform.
        unsafe { std::env::set_var("PLIRON_MERGETHREAD_BACKEDGE", "1"); }
    }
    let before: Function = cranelift_reader::parse_functions(CHUNK_LOOP).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::mergethread::run(&mut after);
    assert!(k >= 1, "expected mergethread backedge to fire:\n{}", after.display());

    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&after, &flags).expect("valid CLIF after mergethread_backedge");

    // `block5`'s `brif` must have folded to a `jump` because every remaining
    // edge passes `1` or `2` (`!= 16`), leaving only 3 `brif`s in the function
    // instead of 4.
    let brifs = after
        .layout
        .blocks()
        .filter(|&b| {
            after
                .layout
                .last_inst(b)
                .is_some_and(|i| after.dfg.insts[i].opcode() == Opcode::Brif)
        })
        .count();
    assert_eq!(brifs, 3, "expected merge brif to fold to jump:\n{}", after.display());

    let cfg = Config { trials: 128, ..Config::default() };
    let facts = Facts::default();
    if let Err(m) = check(&before, &after, &facts, &cfg) {
        panic!("{m}\n{}", after.display());
    }
}
