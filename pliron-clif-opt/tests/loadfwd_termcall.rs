//! `PLIRON_LOADFWD_TERMCALL=1`: a `noalias` pointer passed only to terminal
//! calls (`return_call`, `return_call_indirect`, or `call`/`call_indirect`
//! followed only by `return`/`trap` or a 1-hop pure `jump` to `return`/`trap`)
//! stays bounded in `ncc` (no later memory operation in this function can
//! observe any capture performed by the terminal callee).
//!
//! Covers:
//! - positive 1: `return_call fn1(v0, v1)` keeps `noalias` `v0` bounded so
//!   `store [v1]` does not kill `load [v0]`.
//! - positive 2: cold `v5 = call fn0(v0); return v5` keeps `noalias` `v0`
//!   bounded so `store [v1]` does not kill `load [v0]`.
//! - positive 3: `call fn0(v0); jump block_ret(v5)` where `block_ret` only
//!   returns keeps `noalias` `v0` bounded.
//! - adversarial negative 1: non-terminal `call fn0(v0)` followed by a store
//!   and reload MUST still escape `v0`.
//! - adversarial negative 2: `call fn0(v0)` inside a loop (back-edge) MUST
//!   still escape `v0`.
//! - adversarial negative 3: `call fn0(v0); jump block_ret` where `block_ret`
//!   has a `store` before `return` MUST still escape `v0`.

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Function, Opcode, Value};
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::{loadfwd, proots};
use rustc_hash::{FxHashMap, FxHashSet};

fn set_termcall() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // SAFETY: runs once before any test calls loadfwd; honors env override for off-proof.
        unsafe {
            if std::env::var_os("PLIRON_LOADFWD_TERMCALL").is_none() {
                std::env::set_var("PLIRON_LOADFWD_TERMCALL", "1");
            }
        }
    });
}

fn run_lf(src: &str, noalias_idxs: &[usize]) -> (Function, usize) {
    set_termcall();
    let mut func = parse_functions(src).unwrap().remove(0);
    let entry = func.layout.entry_block().unwrap();
    let params = func.dfg.block_params(entry).to_vec();
    let noalias: FxHashSet<Value> = noalias_idxs.iter().map(|&i| params[i]).collect();
    let cfg = ControlFlowGraph::with_function(&func);
    let pf = proots::facts_cfg(&func, &cfg);
    let ps = proots::alias_of(&pf);
    let k = loadfwd::run(
        &mut func,
        &cfg,
        &pf,
        &ps,
        &noalias,
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
    );
    let flags = settings::Flags::new(settings::builder());
    if let Err(e) = cranelift_codegen::verify_function(&func, &flags) {
        panic!("loadfwd produced invalid IR: {e}\n{}", func.display());
    }
    (func, k)
}

fn count_loads(func: &Function) -> usize {
    let mut n = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if matches!(
                func.dfg.insts[i].opcode(),
                Opcode::Load | Opcode::Uload8 | Opcode::Sload8
            ) {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn termcall_return_call_shelters_noalias() {
    let src = r#"
function u0:0(i64, i64, i64) -> i64 tail {
    sig0 = (i64, i64) -> i64 tail
    fn0 = u0:1 sig0

block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v0
    store.i64 notrap v2, v1
    v4 = load.i64 notrap v0
    v5 = iadd v3, v4
    store.i64 notrap v5, v1+8
    return_call fn0(v0, v1)
}
"#;
    let (f, k) = run_lf(src, &[0]);
    assert!(k >= 1, "expected loadfwd to forward second load of v0:\n{}", f.display());
    assert_eq!(count_loads(&f), 1, "second load of v0 should be eliminated:\n{}", f.display());
}

#[test]
fn termcall_cold_call_return_shelters_noalias() {
    let src = r#"
function u0:0(i64, i64, i64, i8) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = u0:1 sig0

block0(v0: i64, v1: i64, v2: i64, v3: i8):
    brif v3, block1, block2

block1:
    v4 = call fn0(v0)
    return v4

block2:
    v5 = load.i64 notrap v0
    store.i64 notrap v2, v1
    v6 = load.i64 notrap v0
    v7 = iadd v5, v6
    return v7
}
"#;
    let (f, k) = run_lf(src, &[0]);
    assert!(k >= 1, "expected cold call+return to keep v0 bounded:\n{}", f.display());
    assert_eq!(count_loads(&f), 1, "second load of v0 should be eliminated:\n{}", f.display());
}

#[test]
fn termcall_one_hop_pure_jump_to_return_shelters_noalias() {
    let src = r#"
function u0:0(i64, i64, i64, i8) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = u0:1 sig0

block0(v0: i64, v1: i64, v2: i64, v3: i8):
    brif v3, block1, block2

block1:
    v4 = call fn0(v0)
    jump block3(v4)

block3(v8: i64):
    return v8

block2:
    v5 = load.i64 notrap v0
    store.i64 notrap v2, v1
    v6 = load.i64 notrap v0
    v7 = iadd v5, v6
    return v7
}
"#;
    let (f, k) = run_lf(src, &[0]);
    assert!(k >= 1, "expected 1-hop pure jump to return to keep v0 bounded:\n{}", f.display());
    assert_eq!(count_loads(&f), 1, "second load of v0 should be eliminated:\n{}", f.display());
}

#[test]
fn adversarial_non_terminal_call_still_escapes() {
    // `fn0(v0)` may store `v0` into a global that `v1` also aliases via another
    // mechanism, or `v1` could be fetched from `fn0`; in general, a non-terminal
    // call followed by memory ops MUST NOT be treated as bounded.
    let src = r#"
function u0:0(i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = u0:1 sig0

block0(v0: i64, v1: i64):
    v2 = call fn0(v0)
    v3 = load.i64 notrap v0
    store.i64 notrap v1, v2
    v4 = load.i64 notrap v0
    v5 = iadd v3, v4
    return v5
}
"#;
    let (f, k) = run_lf(src, &[0]);
    assert_eq!(k, 0, "non-terminal call returning pointer must NOT shelter v0:\n{}", f.display());
    assert_eq!(count_loads(&f), 2, "second load must survive store through call result:\n{}", f.display());
}

#[test]
fn adversarial_loop_call_still_escapes() {
    let src = r#"
function u0:0(i64, i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = u0:1 sig0

block0(v0: i64, v1: i64, v2: i64):
    jump block1(v1, v2)

block1(v3: i64, v4: i64):
    v5 = load.i64 notrap v0
    store.i64 notrap v5, v3
    v6 = load.i64 notrap v0
    v7 = call fn0(v0)
    v8 = iconst.i64 1
    v9 = isub v4, v8
    brif v9, block1(v7, v9), block2(v6)

block2(v10: i64):
    return v10
}
"#;
    let (f, k) = run_lf(src, &[0]);
    assert_eq!(k, 0, "loop call escaping v0 into back-edge arg must NOT shelter v0:\n{}", f.display());
    assert_eq!(count_loads(&f), 2, "second load must survive store through v3:\n{}", f.display());
}

#[test]
fn adversarial_one_hop_jump_with_mem_op_still_escapes() {
    let src = r#"
function u0:0(i64, i64, i64) -> i64 system_v {
    sig0 = (i64) -> i64 system_v
    fn0 = u0:1 sig0

block0(v0: i64, v1: i64, v2: i64):
    v3 = call fn0(v0)
    jump block1(v3)

block1(v4: i64):
    v5 = load.i64 notrap v0
    store.i64 notrap v2, v4
    v6 = load.i64 notrap v0
    v7 = iadd v5, v6
    return v7
}
"#;
    let (f, k) = run_lf(src, &[0]);
    assert_eq!(k, 0, "1-hop jump to block with memory ops must NOT treat call as terminal:\n{}", f.display());
    assert_eq!(count_loads(&f), 2, "second load must survive store through v4:\n{}", f.display());
}
