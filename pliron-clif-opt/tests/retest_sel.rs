//! `PLIRON_RETEST_SEL`: a `select` on the third compare of an `Ord::cmp`
//! cascade (`eq`, then `ult`, then `select (ugt)`, as an early egraph and
//! if-conversion leave it) folds to its arm, and the cascade then collapses
//! into one `select (ult)` (petgraph's `BinaryHeap` sift-down under
//! `PLIRON_EGSAFE_I128`). Differentially checked.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};

const SIFT: &str = "function %f(i32, i32, i64, i64) -> i64 {
block0(v0: i32, v1: i32, v2: i64, v3: i64):
    v4 = icmp eq v0, v1
    brif v4, block3(v2), block1
block1:
    v5 = icmp ult v0, v1
    brif v5, block3(v3), block2
block2:
    v6 = icmp ugt v0, v1
    v7 = select v6, v2, v3
    jump block3(v7)
block3(v8: i64):
    return v8
}";

fn run(sel: &str) -> (Function, Function, usize) {
    // SAFETY: every test in this binary sets the same values first.
    unsafe {
        std::env::set_var("PLIRON_RETEST_TRICHOTOMY", "1");
        std::env::set_var("PLIRON_RETEST_SEL", sel);
    }
    let before = cranelift_reader::parse_functions(SIFT).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::edgeknown::retests(&mut after);
    (before, after, k)
}

fn count(f: &Function, op: &str) -> usize {
    f.display().to_string().lines().filter(|l| l.contains(&format!("= {op} ")) || l.trim_start().starts_with(op)).count()
}

#[test]
fn decided_select_collapses_the_cascade() {
    let (before, after, k) = run("1");
    assert!(k >= 2, "{}", after.display());
    let text = after.display().to_string();
    assert_eq!(count(&after, "brif"), 0, "the cascade is one select:\n{text}");
    assert!(!text.contains("ugt"), "the third compare is gone:\n{text}");
    cranelift_codegen::verify_function(&after, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap();
    let cfg = Config { trials: 256, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{text}");
    }
}
