//! `PLIRON_DERIVED_LOOPPARAM=1`: drop a loop-header block parameter `p_gap`
//! that equals `base + (p_idx << shift)` (`shift` in 0..=4) on every incoming
//! edge (including `arg_idx = 0, arg_gap = base` on entry), even when `p_idx`
//! has a non-constant branchless update (`num_lt += is_lt` in Rust `quicksort`).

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

/// Branchless partition loop: `block1(ptr, num_lt, gap)` where on entry
/// `num_lt = 0, gap = base` and on backedge `gap' = base + (num_lt' << 4)`.
/// `num_lt'` is a `select` (non-constant step), so `ivptr` cannot touch it.
const QUICKSORT_GAP_CLIF: &str = "function %part(i64, i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    jump block1(v0, v4, v1)

block1(v10: i64, v11: i64, v12: i64):
    v13 = load.i64 notrap v10
    v14 = load.i64 notrap v12
    store notrap v13, v12
    store notrap v14, v10
    v15 = icmp slt v13, v3
    v16 = iconst.i64 1
    v17 = iadd v11, v16
    v18 = select v15, v17, v11
    v19 = iconst.i64 4
    v20 = ishl v18, v19
    v21 = iadd v1, v20
    v22 = iconst.i64 16
    v23 = iadd v10, v22
    v24 = icmp ult v23, v2
    brif v24, block1(v23, v18, v21), block2(v18)

block2(v30: i64):
    return v30
}";

#[test]
fn drops_derived_scaled_pointer_loop_param() {
    let orig: Function = cranelift_reader::parse_functions(QUICKSORT_GAP_CLIF)
        .unwrap()
        .remove(0);
    let isa = host_isa();
    let mut ctx = Context::for_function(orig.clone());
    ctx.optimize(&*isa, &mut cranelift_codegen::control::ControlPlane::default())
        .unwrap();
    let opt = ctx.func;
    assert!(
        diffcheck::check(&orig, &opt, &diffcheck::Facts::default(), &diffcheck::Config::default())
            .is_ok(),
        "diffcheck mismatch:\n{}",
        opt.display()
    );
    let txt = format!("{}", opt.display());
    let b1_hdr = txt
        .lines()
        .find(|l| l.starts_with("block1("))
        .expect("block1 header");
    assert_eq!(
        b1_hdr.matches(',').count(),
        1,
        "expected block1 to have 2 params (ptr, num_lt) after dropping derived gap, got: {b1_hdr}\n{txt}"
    );
}
