//! `PLIRON_BCHECK_NESTONE`: a loop nested in another is not versioned for
//! a single check. core's bignum `mul_inner` (`ret[i + j]` in
//! `for (j, &b) in bb.iter().enumerate()`, inside the loop over `i`): the
//! guard is rebuilt on every outer trip, with an overflow test per term,
//! to save one compare and branch per inner trip, and the inner loop runs
//! a handful of trips. The same loop on its own still versions.

use pliron_clif_opt::pipeline::Analysis;

/// `for j in 0..len { ret[i + j] += bb[j] }`, `ret` 20 long, `i` an argument.
const FLAT: &str = "function %f(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 20
    v7 = iconst.i64 3
    jump block1(v4, v4)
block1(v10: i64, v11: i64):
    v12 = icmp uge v10, v2
    brif v12, block2, block3
block2:
    return v11
block3:
    v13 = iadd v3, v10
    v14 = icmp uge v13, v6
    brif v14, block9, block4
block4:
    v15 = ishl v13, v7
    v16 = iadd v0, v15
    v17 = load.i64 notrap v16
    v18 = ishl v10, v7
    v19 = iadd v1, v18
    v20 = load.i64 notrap v19
    v21 = iadd v17, v20
    store notrap v21, v16
    v22 = iadd v11, v21
    v23 = iadd v10, v5
    jump block1(v23, v22)
block9 cold:
    trap user1
}";

/// The same inner loop, `i` the counter of an enclosing loop to `v3`.
const NESTED: &str = "function %f(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 20
    v7 = iconst.i64 3
    jump block5(v4, v4)
block5(v30: i64, v31: i64):
    v32 = icmp uge v30, v3
    brif v32, block2, block6
block6:
    jump block1(v4, v31)
block1(v10: i64, v11: i64):
    v12 = icmp uge v10, v2
    brif v12, block7, block3
block7:
    v33 = iadd v30, v5
    jump block5(v33, v11)
block2:
    return v31
block3:
    v13 = iadd v30, v10
    v14 = icmp uge v13, v6
    brif v14, block9, block4
block4:
    v15 = ishl v13, v7
    v16 = iadd v0, v15
    v17 = load.i64 notrap v16
    v18 = ishl v10, v7
    v19 = iadd v1, v18
    v20 = load.i64 notrap v19
    v21 = iadd v17, v20
    store notrap v21, v16
    v22 = iadd v11, v21
    v23 = iadd v10, v5
    jump block1(v23, v22)
block9 cold:
    trap user1
}";

fn run(src: &str) -> usize {
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let n = pliron_clif_opt::bcheck::run(&mut f, &mut Analysis::default(), "t", true);
    cranelift_codegen::verifier::verify_function(&f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    n
}

#[test]
fn a_nested_loop_is_not_versioned_for_one_check() {
    // This test binary holds only this test: the knob is read once.
    unsafe { std::env::set_var("PLIRON_BCHECK_NESTONE", "1") };
    assert!(run(FLAT) > 0, "the loop on its own should version");
    assert_eq!(run(NESTED), 0, "nested, one check: no versioning");
}
