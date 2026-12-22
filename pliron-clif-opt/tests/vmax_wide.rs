//! `clifpeep::vmax` on an `i128`: a shift has no `u64` bound there. The
//! ceiling is the "unknown" `u64::MAX`, never a shifted mask. A shift of 64
//! or more overflowed in a debug build. Fuzz seeds 1276, 2542, 30177 and
//! 5042 hit it once `PLIRON_EGSAFE_I128` let the egraph into such functions.

use pliron_clif_opt::clifpeep::vmax;

fn bound(op: &str, k: i64) -> u64 {
    let src = format!(
        "function %f(i128) -> i128 {{
block0(v0: i128):
    v1 = iconst.i64 {k}
    v2 = {op}.i128 v0, v1
    return v2
}}"
    );
    let f = cranelift_reader::parse_functions(&src).unwrap().remove(0);
    let v2 = f.dfg.values().last().unwrap();
    vmax(&f, v2)
}

#[test]
fn wide_shifts_have_no_u64_bound() {
    for k in [1, 3, 63, 64, 65, 100, 127] {
        assert_eq!(bound("ushr", k), u64::MAX, "ushr {k}");
        assert_eq!(bound("ishl", k), u64::MAX, "ishl {k}");
    }
}
