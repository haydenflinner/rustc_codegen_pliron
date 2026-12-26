//! `PLIRON_LOADPRE_DEPTH` and `PLIRON_LOADPRE_X64_NORMW` tests.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, MemFlagsData, Opcode, Signature, UserFuncName, types,
};
use cranelift_codegen::isa::CallConv;
use pliron_clif_opt::{loadfwd, proots};
use rustc_hash::{FxHashMap, FxHashSet};

fn run_lf(func: &mut Function, is_x64: bool) {
    loadfwd::LF_X64.with(|c| c.set(is_x64));
    let cfg = ControlFlowGraph::with_function(func);
    let mut na = FxHashSet::default();
    let p0 = func.dfg.block_params(func.layout.entry_block().unwrap())[0];
    na.insert(p0);
    let mut deref = FxHashMap::default();
    deref.insert(p0, (16u64, false));
    let pf = proots::facts_cfg(func, &cfg);
    let ps = proots::alias_of(&pf);
    loadfwd::run_deref(
        func,
        &cfg,
        &pf,
        &ps,
        &na,
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
        &deref,
        None,
    );
}

/// Post-loop exit block `b_exit` (depth 0) merges `b0` (where `[p+0]` is
/// stored) with inner-loop latch `b_loop` (depth 1, where `[p+0]` is not
/// available). `PLIRON_LOADPRE_DEPTH=1` must NOT insert a compensating load
/// inside `b_loop`.
fn build_postloop_exit_load() -> Function {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let b0 = func.dfg.make_block();
    let b_pre = func.dfg.make_block();
    let b_loop = func.dfg.make_block();
    let b_exit = func.dfg.make_block();
    for b in [b0, b_pre, b_loop, b_exit] {
        func.layout.append_block(b);
    }
    let p = func.dfg.append_block_param(b0, types::I64);
    let n = func.dfg.append_block_param(b0, types::I64);
    let i = func.dfg.append_block_param(b_loop, types::I64);
    let flags = MemFlagsData::new().with_notrap();

    let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
    let z = cur.ins().iconst(types::I64, 0);
    let c = cur.ins().icmp(IntCC::Equal, n, z);
    cur.ins().store(flags, n, p, 0);
    cur.ins().brif(c, b_exit, &[], b_pre, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(b_pre);
    // Clobber p+0 on an unrelated call or opaque write path? Use a different
    // store via a second param or a simple loop without p+0 available:
    // Actually store to p+0 only on the b0->b_exit path (via a helper block),
    // wait: simpler, store in b0, clobber in b_loop? No, if b_loop clobbers,
    // b_loop doesn't preserve; in encode_sequences b_pre had a call so p+0 was
    // NOT available entering b_loop, and b_loop did NOT touch p+0.
    let mut csig = Signature::new(CallConv::Fast);
    csig.params.push(AbiParam::new(types::I64));
    let esig = cur.func.import_signature(csig);
    let ext = cur.func.dfg.ext_funcs.push(cranelift_codegen::ir::ExtFuncData {
        name: cranelift_codegen::ir::ExternalName::user(Default::default()),
        signature: esig,
        colocated: false,
        patchable: false,
    });
    cur.ins().call(ext, &[p]);
    cur.ins().jump(b_loop, &[n.into()]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(b_loop);
    let one = cur.ins().iconst(types::I64, 1);
    let next = cur.ins().isub(i, one);
    let done = cur.ins().icmp(IntCC::Equal, next, z);
    cur.ins().brif(done, b_exit, &[], b_loop, &[next.into()]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(b_exit);
    let v = cur.ins().load(types::I64, flags, p, 0);
    cur.ins().return_(&[v]);
    func
}

/// Diamond merging `b_left` (`[p+0]` available) and `b_right` (missing) into
/// `b_join` with RMW `v = load [p+0]; v2 = iadd v, 1; store v2, [p+0]`.
fn build_x64_rmw_diamond() -> Function {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let b0 = func.dfg.make_block();
    let b_left = func.dfg.make_block();
    let b_right = func.dfg.make_block();
    let b_join = func.dfg.make_block();
    for b in [b0, b_left, b_right, b_join] {
        func.layout.append_block(b);
    }
    let p = func.dfg.append_block_param(b0, types::I64);
    let cond = func.dfg.append_block_param(b0, types::I64);
    let flags = MemFlagsData::new().with_notrap();

    let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
    let z = cur.ins().iconst(types::I64, 0);
    let c = cur.ins().icmp(IntCC::Equal, cond, z);
    cur.ins().brif(c, b_left, &[], b_right, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(b_left);
    cur.ins().store(flags, cond, p, 0);
    cur.ins().jump(b_join, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(b_right);
    cur.ins().jump(b_join, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(b_join);
    let v = cur.ins().load(types::I64, flags, p, 0);
    let one = cur.ins().iconst(types::I64, 1);
    let v2 = cur.ins().iadd(v, one);
    cur.ins().store(flags, v2, p, 0);
    cur.ins().return_(&[z]);
    func
}

fn block_loads(func: &Function, idx: usize) -> usize {
    let b = func.layout.blocks().nth(idx).unwrap();
    func.layout
        .block_insts(b)
        .filter(|&i| func.dfg.insts[i].opcode() == Opcode::Load)
        .count()
}

#[test]
fn loadpre_guards_inner() {
    if let Ok(mode) = std::env::var("TEST_LOADPRE_GUARD_MODE") {
        match mode.as_str() {
            "depth_off" => {
                let mut f = build_postloop_exit_load();
                run_lf(&mut f, true);
                // Without PLIRON_LOADPRE_DEPTH, PRE hoists the post-loop load
                // into b_loop (block 2)!
                assert_eq!(block_loads(&f, 2), 1, "expected hoist into loop without guard:\n{f}");
            }
            "depth_on" => {
                let mut f = build_postloop_exit_load();
                run_lf(&mut f, true);
                // With PLIRON_LOADPRE_DEPTH=1, b_loop stays load-free and
                // b_exit keeps its post-loop load.
                assert_eq!(block_loads(&f, 2), 0, "must not hoist into inner loop:\n{f}");
                assert_eq!(block_loads(&f, 3), 1, "post-loop load stays in b_exit:\n{f}");
            }
            "rmw_off" => {
                let mut f = build_x64_rmw_diamond();
                run_lf(&mut f, true);
                assert_eq!(block_loads(&f, 2), 1, "expected hoist into b_right without guard:\n{f}");
            }
            "rmw_on_x64" => {
                let mut f = build_x64_rmw_diamond();
                run_lf(&mut f, true);
                assert_eq!(block_loads(&f, 2), 0, "must not hoist RMW load on x64:\n{f}");
                assert_eq!(block_loads(&f, 3), 1, "RMW load stays in b_join:\n{f}");
            }
            "rmw_on_a64" => {
                let mut f = build_x64_rmw_diamond();
                run_lf(&mut f, false);
                assert_eq!(block_loads(&f, 2), 1, "aarch64 still hoists non-x64 RMW:\n{f}");
            }
            _ => panic!("unknown mode {mode}"),
        }
    }
}

#[test]
fn loadpre_depth_and_x64_normw() {
    let exe = std::env::current_exe().unwrap();
    for (mode, envs) in [
        ("depth_off", vec![("PLIRON_LOADPRE_DEPTH", "0")]),
        ("depth_on", vec![("PLIRON_LOADPRE_DEPTH", "1")]),
        ("rmw_off", vec![("PLIRON_LOADPRE_X64_NORMW", "0")]),
        ("rmw_on_x64", vec![("PLIRON_LOADPRE_X64_NORMW", "1")]),
        ("rmw_on_a64", vec![("PLIRON_LOADPRE_X64_NORMW", "1")]),
    ] {
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--exact")
            .arg("loadpre_guards_inner")
            .env("TEST_LOADPRE_GUARD_MODE", mode);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "mode {mode} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
