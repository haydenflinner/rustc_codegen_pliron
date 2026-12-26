//! `PLIRON_SLOTPROM_CALLREAD`: do not promote store-only fields (zero direct
//! loads in the function) of a stack slot passed to a bounded (`nocap`) call.
//!
//! Promoting a store-only call-argument struct (e.g. a Rust `FnMut` closure
//! environment initialized once before a loop and passed to a closure call
//! inside the loop) moves the initialization stores into the loop before every
//! call, inserts post-call reload loads, and threads all fields as loop-carried
//! block parameters — blowing through x86-64's 6 callee-saved GPRs and forcing
//! hot-loop spills (`pulldown-cmark` `FirstPass::parse_line`).

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Function, Inst, Opcode};
use pliron_clif_opt::dbglabel::DbgSlots;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::target::Target;
use rustc_hash::FxHashMap;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn calls(f: &Function) -> Vec<Inst> {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode().is_call())
        .collect()
}

fn count(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

/// Closure environment `ss0` initialized once in `block0` with two local
/// `stack_addr`s, never loaded directly, and passed to a `nocap` call in a
/// cold branch inside a loop.
const CLOSURE_ENV_IN_LOOP: &str = "function %f(i64) -> i64 {
    ss0 = explicit_slot 16, align = 8
    ss1 = explicit_slot 8, align = 8
    ss2 = explicit_slot 8, align = 8
    sig0 = (i64, i64)
    fn0 = %cb sig0

block0(v0: i64):
    v1 = stack_addr.i64 ss1
    v2 = stack_addr.i64 ss2
    v3 = stack_addr.i64 ss0
    store.i64 notrap v1, v3
    store.i64 notrap v2, v3+8
    v4 = iconst.i64 0
    jump block1(v4)

block1(v5: i64):
    v6 = icmp.i64 eq v5, v0
    brif v6, block4(v5), block2

block2:
    v7 = iconst.i64 1
    v8 = band v5, v7
    brif v8, block3, block5

block3:
    v9 = stack_addr.i64 ss0
    call fn0(v9, v5)
    jump block5

block5:
    v10 = iconst.i64 1
    v11 = iadd v5, v10
    jump block1(v11)

block4(v12: i64):
    return v12
}";

/// A slot that IS directly loaded AND passed to a `nocap` call must still be
/// promoted (positive control).
const LOADED_AND_CALLED: &str = "function %g(i64) -> i64 {
    ss0 = explicit_slot 8, align = 8
    sig0 = (i64)
    fn0 = %cb sig0

block0(v0: i64):
    v1 = stack_addr.i64 ss0
    store.i64 notrap v0, v1
    v2 = load.i64 notrap v1
    call fn0(v1)
    v3 = load.i64 notrap v1
    v4 = iadd v2, v3
    return v4
}";

/// A store-only slot with NO calls must still be promoted (dead stores gone).
const DEAD_STORE_ONLY: &str = "function %h(i64) -> i64 {
    ss0 = explicit_slot 8, align = 8

block0(v0: i64):
    v1 = stack_addr.i64 ss0
    store.i64 notrap v0, v1
    return v0
}";

fn child_run(flag: &str) {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .env("PLIRON_SLOTPROM_CALLREAD", flag)
        .arg("--exact")
        .arg("verify_inner")
        .arg("--nocapture")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "flag={flag} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn verify_inner() {
    let Ok(flag) = std::env::var("PLIRON_SLOTPROM_CALLREAD") else {
        return;
    };
    let on = flag == "1";
    let dbg = DbgSlots::default();
    let target = Target::host();

    // 1. Closure environment in loop.
    let before = parse(CLOSURE_ENV_IN_LOOP);
    let mut f = before.clone();
    let cfg = ControlFlowGraph::with_function(&f);
    let nocap: FxHashMap<(Inst, u32), u64> = calls(&f).into_iter().map(|c| ((c, 0u32), u64::MAX)).collect();
    pliron_clif_opt::slotprom::run(&mut f, &cfg, &nocap, false, &dbg, &target);
    let block1 = f.layout.blocks().nth(1).unwrap();
    if on {
        // Must leave ss0 in memory: 0 post-call reloads, only the 2 entry stores,
        // and block1 keeps only its single loop counter param.
        assert_eq!(count(&f, Opcode::Load), 0, "must not insert post-call reloads:\n{}", f.display());
        assert_eq!(count(&f, Opcode::Store), 2, "must keep the 2 entry stores only:\n{}", f.display());
        assert_eq!(f.dfg.block_params(block1).len(), 1, "must not add loop-carried params:\n{}", f.display());
    } else {
        // Without the fix, slotprom promotes ss0 and threads 2 extra loop-carried params!
        assert!(f.dfg.block_params(block1).len() >= 3, "expected loop params without fix:\n{}", f.display());
    }
    if let Err(m) = check(&before, &f, &Facts::default(), &Config { trials: 32, ..Config::default() }) {
        panic!("diffcheck mismatch (flag={flag}): {m}\n{}", f.display());
    }

    // 2. Loaded + called slot still promotes when on.
    if on {
        let mut g = parse(LOADED_AND_CALLED);
        let cfg = ControlFlowGraph::with_function(&g);
        let nocap: FxHashMap<(Inst, u32), u64> = calls(&g).into_iter().map(|c| ((c, 0u32), u64::MAX)).collect();
        let k = pliron_clif_opt::slotprom::run(&mut g, &cfg, &nocap, false, &dbg, &target);
        assert!(k > 0, "loaded+called slot must still promote:\n{}", g.display());

        // 3. Dead store-only slot without calls still promotes (eliminates store).
        let mut h = parse(DEAD_STORE_ONLY);
        let cfg = ControlFlowGraph::with_function(&h);
        pliron_clif_opt::slotprom::run(&mut h, &cfg, &FxHashMap::default(), false, &dbg, &target);
        assert_eq!(count(&h, Opcode::Store), 0, "dead store-only slot must still promote:\n{}", h.display());
    }
}

#[test]
fn slotprom_callread_skips_store_only_call_slots() {
    child_run("1");
    child_run("0");
}
