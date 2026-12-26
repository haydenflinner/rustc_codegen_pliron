//! `PLIRON_LOADFWD_LOADADD=1`: a `noalias` pointer whose only dynamic-offset
//! arithmetic (`iadd(base + k, dyn_idx)`) feeds `Load` addresses stays
//! isolated in `loadfwd`, while `dyn_owner` ensures stores through `base`
//! still kill cached reads through those derived addresses.
//!
//! Covers:
//! - positive: `store [v0]` (isolated via load-only `iadd`) does not clobber
//!   `load.i8 [v1 + v2]` (the `csv_core::reader::Reader::read_record` `b41`
//!   `v77` reload).
//! - positive: `store [v3]` (unrelated pointer) does not clobber `load [v0]`
//!   (`self.line`).
//! - soundness negative 1: `store [v0 + 0]` MUST kill a cached load through
//!   `v0 + dyn_idx` (`dyn_owner` invalidation).
//! - soundness negative 2: `iadd(v0, dyn_idx)` feeding a `Store` marks `v0`
//!   escaped (so `store [v0]` must clobber `load [v1]`).
//! - soundness negative 3: `iadd(v0, v1)` combining two `noalias` params
//!   marks both escaped.

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::types::I64;
use cranelift_codegen::ir::{Function, Opcode, Value};
use cranelift_codegen::settings;
use cranelift_reader::parse_functions;
use pliron_clif_opt::{loadfwd, proots};
use rustc_hash::{FxHashMap, FxHashSet};

fn set_loadadd() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // SAFETY: runs once before any test calls loadfwd; honors env override for off-proof.
        unsafe {
            if std::env::var_os("PLIRON_LOADFWD_LOADADD").is_none() {
                std::env::set_var("PLIRON_LOADFWD_LOADADD", "1");
            }
        }
    });
}

fn run_lf(src: &str, noalias_idxs: &[usize]) -> (Function, usize) {
    set_loadadd();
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
fn load_only_dyn_add_keeps_noalias_isolated() {
    let src = "
function %f(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v10 = iadd v1, v2
    v11 = load.i8 notrap v10
    v12 = uextend.i64 v11
    v13 = iconst.i64 280
    v14 = iadd v0, v13
    v15 = iadd v14, v12
    v16 = load.i8 notrap v15
    v17 = load.i64 notrap v0
    v18 = uextend.i64 v16
    v19 = iadd v17, v18
    store notrap v19, v0
    v20 = load.i8 notrap v10
    store notrap v20, v3
    v21 = load.i64 notrap v0
    return v21
}";
    let (func, _) = run_lf(src, &[0, 1, 3]);
    // Both `load.i8 v10` (v20) and `load.i64 v0` (v21) should forward:
    // only 3 loads remain (v11, v16, v17).
    assert_eq!(
        count_loads(&func),
        3,
        "expected v20 and v21 to forward:\n{}",
        func.display()
    );
    let _ = I64;
}

#[test]
fn store_to_base_kills_dyn_load_derived_from_it() {
    let src = "
function %f(i64, i64) -> i8 {
block0(v0: i64, v1: i64):
    v10 = iadd v0, v1
    v11 = load.i8 notrap v10
    v12 = iconst.i64 99
    store notrap v12, v0
    v13 = load.i8 notrap v10
    v14 = iadd v11, v13
    return v14
}";
    let (func, _) = run_lf(src, &[0]);
    // `v1` may be `0`, so `store [v0]` may overwrite `[v0 + v1]`: both loads
    // must remain.
    assert_eq!(
        count_loads(&func),
        2,
        "store to base failed to kill dyn-offset load:\n{}",
        func.display()
    );
}

#[test]
fn dyn_add_feeding_store_still_escapes_base() {
    let src = "
function %f(i64, i64, i64) -> i8 {
block0(v0: i64, v1: i64, v2: i64):
    v10 = load.i8 notrap v2
    v11 = iadd v0, v1
    store notrap v10, v11
    v12 = load.i8 notrap v2
    v13 = iadd v10, v12
    return v13
}";
    let (func, _) = run_lf(src, &[0]);
    // `v11` feeds a store, so `v0` is NOT load-only and stays escaped;
    // `store [v11]` must kill `load [v2]`.
    assert_eq!(
        count_loads(&func),
        2,
        "dyn-add store should have escaped v0 and killed v12:\n{}",
        func.display()
    );
}

#[test]
fn iadd_of_two_noalias_params_stays_escaped() {
    let src = "
function %f(i64, i64, i64) -> i8 {
block0(v0: i64, v1: i64, v2: i64):
    v10 = iadd v0, v1
    v11 = load.i8 notrap v10
    v12 = load.i8 notrap v2
    store notrap v12, v0
    v13 = load.i8 notrap v10
    v14 = load.i8 notrap v2
    v15 = iadd v11, v13
    v16 = iadd v15, v14
    return v16
}";
    let (func, _) = run_lf(src, &[0, 1]);
    // `v10` combines two `cand` roots, so `v0` must NOT stay isolated and
    // `store [v0]` must kill BOTH `v11` (`v10`) and `v12` (`v2`).
    assert_eq!(
        count_loads(&func),
        4,
        "iadd of two noalias params must keep both escaped:\n{}",
        func.display()
    );
}
