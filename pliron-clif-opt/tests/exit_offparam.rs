//! `PLIRON_EXIT_OFFPARAM=1`: drop a loop-exit block parameter that equals
//! another parameter plus a constant offset on every incoming edge, when its
//! in-loop edge argument is an `iadd`/`isub` whose only use is that exit edge.
//! Models `quicksort`'s 2x-unrolled partition loop (`v_mid = cur + 16` dead
//! inside the loop alongside `v_next = cur + 32`, with pre-loop entry passing
//! `base + 16` and `base + 32`).

use cranelift_codegen::Context;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck;

fn host_isa() -> std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap()
}

/// 2x-unrolled scan loop exiting to `block2(next, mid)` where on both the
/// pre-loop edge (`block0 -> block2`) and the in-loop exit edge
/// (`block1 -> block2`), `mid == next - 16`.
const QUICKSORT_EXIT_CLIF: &str = "function %f(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 16
    v4 = iconst.i64 32
    v5 = iadd v0, v3
    v6 = iadd v0, v4
    v7 = icmp ugt v2, v3
    brif v7, block1(v5), block2(v6, v5)

block1(v10: i64):
    v11 = iconst.i64 16
    v12 = iconst.i64 32
    v13 = iadd v10, v11
    v14 = iadd v10, v12
    v15 = icmp uge v14, v1
    brif v15, block2(v14, v13), block1(v14)

block2(v20: i64, v21: i64):
    v22 = bxor v20, v21
    v23 = iadd v22, v2
    return v23
}";

/// Negative case: incoming edges have DIFFERENT offsets (`-16` vs `-8`),
/// so the transform must NOT drop the parameter.
const MISMATCHED_OFFSET_CLIF: &str = "function %g(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 8
    v4 = iconst.i64 32
    v5 = iadd v0, v3
    v6 = iadd v0, v4
    v7 = icmp ugt v2, v3
    brif v7, block1(v5), block2(v6, v5)

block1(v10: i64):
    v11 = iconst.i64 16
    v12 = iconst.i64 32
    v13 = iadd v10, v11
    v14 = iadd v10, v12
    v15 = icmp uge v14, v1
    brif v15, block2(v14, v13), block1(v14)

block2(v20: i64, v21: i64):
    v22 = bxor v20, v21
    v23 = iadd v22, v2
    return v23
}";

fn optimize_func(clif: &str) -> (Function, Function) {
    let orig: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let isa = host_isa();
    let mut ctx = Context::for_function(orig.clone());
    ctx.optimize(&*isa, &mut cranelift_codegen::control::ControlPlane::default())
        .unwrap();
    (orig, ctx.func)
}

#[test]
fn drops_dead_in_loop_offset_exit_param() {
    let (orig, opt) = optimize_func(QUICKSORT_EXIT_CLIF);
    // Semantic equivalence via interpreter diffcheck.
    assert!(
        diffcheck::check(&orig, &opt, &diffcheck::Facts::default(), &diffcheck::Config::default())
            .is_ok(),
        "diffcheck mismatch:\n{}",
        opt.display()
    );
    let txt = format!("{}", opt.display());
    // `block2` should have only ONE parameter (not two), and `block1` should
    // contain only ONE `iadd` (the +32 step, not the dead +16 exit offset).
    let b1 = txt
        .split("\nblock1(")
        .nth(1)
        .and_then(|s| s.split("\nblock2(").next())
        .expect("block1 present");
    let b1_iadds = b1.matches("iadd ").count();
    assert_eq!(
        b1_iadds, 1,
        "expected only 1 iadd in loop block1 (dead +16 dropped), got {b1_iadds}:\n{txt}"
    );
    let b2_hdr = txt
        .lines()
        .find(|l| l.starts_with("block2("))
        .expect("block2 header");
    assert!(
        !b2_hdr.contains(','),
        "expected block2 to have 1 param after dropping offset param, got: {b2_hdr}\n{txt}"
    );
}

#[test]
fn preserves_mismatched_offset_exit_param() {
    let (orig, opt) = optimize_func(MISMATCHED_OFFSET_CLIF);
    assert!(
        diffcheck::check(&orig, &opt, &diffcheck::Facts::default(), &diffcheck::Config::default())
            .is_ok(),
        "diffcheck mismatch:\n{}",
        opt.display()
    );
    let txt = format!("{}", opt.display());
    let b2_hdr = txt
        .lines()
        .find(|l| l.starts_with("block2("))
        .expect("block2 header");
    assert!(
        b2_hdr.contains(','),
        "mismatched offsets must preserve both block2 params: {b2_hdr}\n{txt}"
    );
}
