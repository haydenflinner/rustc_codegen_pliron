//! satclamp: the clamps of Rust's `f as u8` (`umin(umax(fcvt_to_uint_sat.i32
//! f, 0), 255)`) under num-traits' `f > -1.0 && f < 256.0` check. `umax v, 0`
//! always goes; the `umin` goes only where a dominating edge bounds `f`
//! below `K + 1`. Differentially checked.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

fn run(src: &str) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let mut an = Analysis::default();
    let (cfg, dt) = an.cfg_dt(&after);
    let (cfg, dt) = (cfg.clone(), dt.clone());
    let k = pliron_clif_opt::satclamp::run(&mut after, &cfg, &dt);
    (before, after, k)
}

fn checked(before: &Function, after: &Function) {
    let cfg = Config { trials: 512, ..Config::default() };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}

fn has(f: &Function, s: &str) -> bool {
    f.display().to_string().contains(s)
}

/// `bound` is the constant of the `f < bound` test, `swap` puts the test on
/// the else edge as `f >= bound`.
fn numcast(bound: &str, swap: bool) -> String {
    let (cc, t, e) = if swap { ("ge", "block3", "block2") } else { ("lt", "block2", "block3") };
    format!(
        "function %f(f32) -> i8 {{
block0(v0: f32):
    v1 = f32const -0x1.000000p0
    v2 = fcmp gt v0, v1
    brif v2, block1, block3
block1:
    v3 = f32const {bound}
    v4 = fcmp {cc} v0, v3
    brif v4, {t}, {e}
block2:
    v5 = fcvt_to_uint_sat.i32 v0
    v6 = iconst.i32 0
    v7 = umax v5, v6
    v8 = iconst.i32 255
    v9 = umin v7, v8
    v10 = ireduce.i8 v9
    return v10
block3:
    v11 = iconst.i8 7
    return v11
}}"
    )
}

#[test]
fn numcast_u8_clamps_go() {
    for swap in [false, true] {
        let (before, after, k) = run(&numcast("0x1.000000p8", swap));
        assert_eq!(k, 2, "{}", after.display());
        assert!(!has(&after, "umin") && !has(&after, "umax"), "{}", after.display());
        checked(&before, &after);
    }
}

/// `f < 256.5` lets 256.25 through, which the clamp turns into 255: only
/// `umax` goes.
#[test]
fn loose_bound_keeps_umin() {
    let (before, after, k) = run(&numcast("0x1.010000p8", false));
    assert_eq!(k, 1, "{}", after.display());
    assert!(has(&after, "umin") && !has(&after, "umax"), "{}", after.display());
    checked(&before, &after);
}

/// The bound holds on the other edge: the conversion's block is reached
/// when `f >= 256.0`, the clamp stays.
#[test]
fn wrong_edge_keeps_umin() {
    let src = numcast("0x1.000000p8", false).replace("brif v4, block2, block3", "brif v4, block3, block2");
    let (before, after, k) = run(&src);
    assert_eq!(k, 1, "{}", after.display());
    assert!(has(&after, "umin"), "{}", after.display());
    checked(&before, &after);
}
