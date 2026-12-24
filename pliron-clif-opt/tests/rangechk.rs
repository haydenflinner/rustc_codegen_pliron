//! rangechk: `&v[s..s + K]`'s two bounds checks (`s > s + K`, then
//! `s + K > len`, both to the panic) as one `(s | (K - 1)) >= len` when `K`
//! is a power of two and `s` a multiple of `K`. Differentially checked,
//! including the one `s` whose end wraps.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

fn run(src: &str) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let mut an = Analysis::default();
    let (cfg, dt) = an.cfg_dt(&after);
    let (cfg, dt) = (cfg.clone(), dt.clone());
    let k = pliron_clif_opt::rangechk::run(&mut after, &cfg, &dt);
    (before, after, k)
}

fn checked(before: &Function, after: &Function) {
    let cfg = Config { trials: 1024, ..Config::default() };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}

fn count(f: &Function, s: &str) -> usize {
    f.display().to_string().matches(s).count()
}

/// `s = idx << shift`, `end = s + k`; `fail2` is the second check's
/// failing destination.
fn slice(idx: &str, shift: u32, k: &str, fail2: &str) -> String {
    format!(
        "function %f(i64, i64, i64) -> i64 {{
block0(v0: i64, v1: i64, v2: i64):
    v3 = {idx}
    v4 = iconst.i64 {shift}
    v5 = ishl v3, v4
    v6 = iconst.i64 {k}
    v7 = iadd v5, v6
    v8 = icmp ugt v5, v7
    brif v8, block1, block2
block1:
    v9 = iconst.i64 -1
    return v9
block2:
    v10 = icmp ule v7, v2
    brif v10, block3, {fail2}
block3:
    v11 = isub v7, v5
    return v11
block4:
    v12 = iconst.i64 -2
    return v12
}}"
    )
}

#[test]
fn pixel_slice_checks_merge() {
    let (before, after, k) = run(&slice("iadd v0, v1", 2, "4", "block1"));
    assert_eq!(k, 1, "{}", after.display());
    assert_eq!(count(&after, "brif"), 1, "{}", after.display());
    assert_eq!(count(&after, "bor"), 1, "{}", after.display());
    checked(&before, &after);
}

/// `s = 2^64 - 8` or `2^64 - 4` (its end wraps), `len` in the top eight
/// values: both sides of both checks.
#[test]
fn wrapping_end_still_panics() {
    let src = slice("bor v0, v1", 2, "4", "block1")
        .replace("v3 = bor v0, v1", "v20 = iconst.i64 0x3fff_ffff_ffff_fffe\n    v21 = iconst.i64 1\n    v22 = band v0, v21\n    v3 = bor v22, v20")
        .replace("v8 = icmp ugt v5, v7", "v23 = iconst.i64 -8\n    v24 = bor v2, v23\n    v8 = icmp ugt v5, v7")
        .replace("v10 = icmp ule v7, v2", "v10 = icmp ule v7, v24");
    let (before, after, k) = run(&src);
    assert_eq!(k, 1, "{}", after.display());
    checked(&before, &after);
}

/// `s` a multiple of 2 with `K = 4`, `K = 3`, and a second check that
/// fails somewhere else: nothing changes.
#[test]
fn refusals() {
    for src in [
        slice("iadd v0, v1", 1, "4", "block1"),
        slice("iadd v0, v1", 2, "3", "block1"),
        slice("iadd v0, v1", 2, "4", "block4"),
    ] {
        let (_, after, k) = run(&src);
        assert_eq!(k, 0, "{}", after.display());
    }
}
