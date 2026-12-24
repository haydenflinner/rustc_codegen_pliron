//! `PLIRON_SLP_ACC_INIT=1`: the initial vector of an `SLP_ACC` group whose
//! lanes are `c[k] * s` (adjacent loads times one scalar: image's
//! `filter_symmetric_row`) is a vector load times a splat, not a `splat` and
//! three `insertlane`s of the scalar products. Its own test binary: the knob
//! is read once per process.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashSet;

fn count(f: &Function, op: Opcode) -> usize {
    f.layout.blocks().map(|b| f.layout.block_insts(b).filter(|&i| f.dfg.insts[i].opcode() == op).count()).sum()
}

/// `t_k = c[k] * s; for j in 0..n { t_k += q[4j + k] } out[k] = t_k`, with
/// `c` at `v0`, `q` at `v0 + 64`, `out` at `v0 + 32`. `order` permutes the
/// init loads' lanes; `clobber` stores between the first and last init load.
fn shape(n: u32, order: [u32; 4], clobber: bool) -> String {
    let ld: String = order
        .iter()
        .enumerate()
        .map(|(k, &o)| {
            let mut s = format!("    v{} = load.f32 notrap v0+{}\n", 10 + k, 4 * o);
            if clobber && k == 1 {
                s.push_str("    store notrap v3, v0+8\n");
            }
            s
        })
        .collect();
    format!(
        "function %f(i64, f32) {{
block0(v0: i64, v3: f32):
{ld}    v20 = fmul v10, v3
    v21 = fmul v11, v3
    v22 = fmul v12, v3
    v23 = fmul v13, v3
    v1 = iconst.i64 64
    v2 = iadd v0, v1
    v4 = iconst.i64 {n}
    jump block1(v20, v21, v22, v23, v2, v4)
block1(v30: f32, v31: f32, v32: f32, v33: f32, v34: i64, v35: i64):
    v36 = iconst.i64 0
    v37 = icmp eq v35, v36
    brif v37, block3, block2
block2:
    v40 = load.f32 notrap v34
    v41 = load.f32 notrap v34+4
    v42 = load.f32 notrap v34+8
    v43 = load.f32 notrap v34+12
    v50 = fadd v30, v40
    v51 = fadd v31, v41
    v52 = fadd v32, v42
    v53 = fadd v33, v43
    v60 = iconst.i64 16
    v61 = iadd v34, v60
    v62 = iconst.i64 1
    v63 = isub v35, v62
    jump block1(v50, v51, v52, v53, v61, v63)
block3:
    store notrap v30, v0+32
    store notrap v31, v0+36
    store notrap v32, v0+40
    store notrap v33, v0+44
    return
}}"
    )
}

fn run(f: &mut Function) {
    unsafe { std::env::set_var("PLIRON_SLP_ACC_INIT", "1") };
    pliron_clif_opt::slp::run(f, &mut Analysis::default(), &FxHashSet::default(), true, false);
}

#[test]
fn acc_init_is_a_vector_tree() {
    for n in [0, 1, 2, 5] {
        let before = cranelift_reader::parse_functions(&shape(n, [0, 1, 2, 3], false)).unwrap().remove(0);
        let mut after = before.clone();
        run(&mut after);
        let text = after.display().to_string();
        assert_eq!(count(&after, Opcode::Insertlane), 0, "{text}");
        assert!(text.contains("load.f32x4"), "{text}");
        let cfg = Config { trials: 256, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("n={n}: {m}\n{text}");
        }
    }
}

/// Lanes out of order, or a store between the init loads, keep the gather
/// (and stay correct).
#[test]
fn acc_init_refuses_permuted_or_clobbered_loads() {
    for (order, clobber) in [([0, 2, 1, 3], false), ([0, 1, 2, 3], true)] {
        let before = cranelift_reader::parse_functions(&shape(3, order, clobber)).unwrap().remove(0);
        let mut after = before.clone();
        run(&mut after);
        let text = after.display().to_string();
        assert!(count(&after, Opcode::Insertlane) > 0, "{order:?} {clobber}: {text}");
        let cfg = Config { trials: 256, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("{order:?} {clobber}: {m}\n{text}");
        }
    }
}
