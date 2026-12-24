//! `PLIRON_A64_STMERGE` (inside `nstmerge`): a vector's lanes stored one by
//! one, in order, become one vector store. Its own test binary: the knob is
//! read once per process.

use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn diff(before: &cranelift_codegen::ir::Function, after: &cranelift_codegen::ir::Function) {
    let cfg = Config { trials: 256, ..Config::default() };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}

/// `PLIRON_A64_STMERGE`: a vector's lanes stored one by one, in order, at
/// consecutive offsets (SLP_ACC's accumulator written back to `dst[0..4]`)
/// are one store of the vector. Out of order they stay.
#[test]
fn lanes_stored_in_order_are_one_vector_store() {
    unsafe { std::env::set_var("PLIRON_A64_STMERGE", "1") };
    let shape = |order: [u8; 4]| {
        let mut body = String::new();
        for (j, &l) in order.iter().enumerate() {
            body.push_str(&format!("    v{a} = extractlane v3, {l}\n    store notrap v{a}, v9+{off}\n", a = 10 + j, off = 4 * j));
        }
        format!(
            "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.f32x4 notrap v0
    v2 = load.f32x4 notrap v0+16
    v3 = fmul v1, v2
{body}    return
}}"
        )
    };
    let before = cranelift_reader::parse_functions(&shape([0, 1, 2, 3])).unwrap().remove(0);
    let mut after = before.clone();
    assert_eq!(pliron_clif_opt::ldn::run_narrow(&mut after), 1);
    let text = after.display().to_string();
    assert_eq!(text.matches("store").count(), 1, "{text}");
    diff(&before, &after);
    let mut f = cranelift_reader::parse_functions(&shape([0, 2, 1, 3])).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::ldn::run_narrow(&mut f), 0, "{}", f.display());
}

/// The lanes' stores go through `p + 16` and negative offsets from it, as
/// `memrebase` leaves them (`v638`, `v689-12`, ..): one group by root and
/// summed offset.
#[test]
fn lanes_through_a_rebased_pointer_are_one_vector_store() {
    unsafe { std::env::set_var("PLIRON_A64_STMERGE", "1") };
    let src = "function %f(i64, i64) {
block0(v0: i64, v9: i64):
    v1 = load.f32x4 notrap v0
    v2 = load.f32x4 notrap v0+16
    v3 = fmul v1, v2
    v4 = iconst.i64 16
    v5 = iadd v9, v4
    v10 = extractlane v3, 0
    store notrap v10, v9
    v11 = extractlane v3, 1
    store notrap v11, v5-12
    v12 = extractlane v3, 2
    store notrap v12, v5-8
    v13 = extractlane v3, 3
    store notrap v13, v5-4
    return
}";
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    assert_eq!(pliron_clif_opt::ldn::run_narrow(&mut after), 1);
    let text = after.display().to_string();
    assert_eq!(text.matches("store").count(), 1, "{text}");
    diff(&before, &after);
}
