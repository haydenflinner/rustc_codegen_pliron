//! Zero-operand symbol materializations keep the hoist the pipeline
//! gave them (`PLIRON_ELABKEEP_SYM`, opt-in; vendored Cranelift,
//! `Elaborator::keep_out_of_loop` + the `orig_block` recording in
//! `egraph/mod.rs`).
//!
//! `ELABKEEP` records an instruction's original block only when it has
//! a non-constant operand, so a `symbol_value` licm hoisted out of a
//! loop was never remembered and `keep_out_of_loop` could not apply;
//! independently the keep's operand-use rule breaks vacuously on an
//! empty operand list. The elaborator then placed the instruction at
//! its in-loop uses: on aarch64 mach-o a non-colocated table base came
//! back as `adrp`+GOT-`ldr` per iteration per use arm (brotli
//! `EstimateBitCostsForLiterals`: two per iteration of the bit-cost
//! scan loop, plus two per `CompareAndPushToQueue` call).
//!
//! The knob is read once per process (`OnceLock`), so this binary sets
//! it before its first compile and every test here runs with it on.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{Block, Function};
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::settings::{self, Configurable};

fn isa() -> std::sync::Arc<dyn TargetIsa> {
    // SAFETY: every test sets the same value before any compile reads
    // it; nothing else in this binary reads the env.
    unsafe {
        std::env::set_var("PLIRON_ELABKEEP_SYM", "1");
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(flags)
        .unwrap()
}

/// The scan shape of `elabkeep.rs`: an outer loop (block1) around a
/// byte scan (header block3, body block4) whose exit comes before the
/// body in the domtree preorder, so the elaborator pops the loop's
/// stack entry early and invariants land in the body. Here the scan
/// indexes a table whose address the preheader block2 computes — the
/// position the pipeline's licm leaves a `symbol_value` in. Without
/// the keep the materialization sinks to its use in the body.
const SCAN: &str = "
function %f(i64, i64, i64) -> i64 apple_aarch64 {
    gv0 = symbol userextname0
block0(v0: i64, v1: i64, v2: i64):
    v10 = load.i64 v0
    v11 = load.i64 v0+8
    v28 = icmp ult v10, v11
    brif v28, block2(v10, v11), block8

block8:
    jump block2(v11, v10)

block2(v12: i64, v13: i64):
    v3 = iconst.i64 0
    v30 = symbol_value.i64 gv0
    brif v13, block3(v12, v3), block6(v3)

block3(v14: i64, v15: i64):
    v16 = load.i8 v14
    v17 = uextend.i64 v16
    v18 = iconst.i64 10
    v19 = icmp ult v17, v18
    brif v19, block4, block5

block4:
    v31 = iadd v30, v14
    v29 = load.i8 v31
    v32 = uextend.i64 v29
    v20 = iconst.i64 1
    v21 = iadd v14, v20
    v22 = iadd v15, v32
    v24 = icmp ne v21, v13
    brif v24, block3(v21, v22), block6(v22)

block5:
    jump block6(v15)

block6(v25: i64):
    return v25
}";


#[test]
fn got_address_stays_out_of_loop() {
    let isa = isa();
    let f: Function = cranelift_reader::parse_functions(SCAN).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    let f = ctx.func;
    // The preheader block2 is where the pipeline's licm puts the
    // `symbol_value`; the pop-on-leave elaboration sinks it to its use
    // in the scan body without the keep.
    let mut def_block = None;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == cranelift_codegen::ir::Opcode::SymbolValue {
                assert!(def_block.is_none(), "sunk and duplicated:\n{}", f.display());
                def_block = Some(b);
            }
        }
    }
    // Ahead of the scan loop: the preheader block2, or the entry when
    // the walk reaches past the outer loop too. Without the keep the
    // use in the scan body (block4) pulls it inside.
    assert!(
        matches!(def_block, Some(b) if b == Block::new(2) || b == Block::new(0)),
        "{}",
        f.display()
    );
}

/// A dependent-arithmetic padding chain of `n` instructions on an
/// opaque input, its last value in `w{n}`: nothing an egraph round can
/// fold or eliminate, so the loop body keeps its size across rounds.
fn pad(n: usize, input: &str) -> String {
    // v900+i: value names must be `v`-prefixed for the parser.
    let mut out = String::new();
    out.push_str(&format!("    v900 = iadd {input}, {input}\n"));
    for i in 2..=n {
        out.push_str(&format!("    v{} = iadd v{}, {input}\n", 900 + i - 1, 900 + i - 2));
    }
    out
}

/// The scan shape, but the scan body is padded past
/// `PLIRON_ELABKEEP_SYMLIM` (default 128 incoming instructions). The
/// discrimination must veto the keep: the hoist commits a register
/// across every loop it escapes, and escaping a big loop costs the hot
/// paths more than the re-materialization (`decompress` +51k exact in
/// session rm; partial escapes measured even worse in session ed, so
/// the veto is all-or-nothing). Without the veto the materialization
/// lands ahead of the loop exactly as in `got_address_stays_out_of_loop`.
fn big_scan(padding: usize) -> String {
    let pad = pad(padding, "v17");
    let _ = padding;
    format!(
        "
function %f(i64, i64, i64) -> i64 apple_aarch64 {{
    gv0 = symbol userextname0
block0(v0: i64, v1: i64, v2: i64):
    v10 = load.i64 v0
    v11 = load.i64 v0+8
    v28 = icmp ult v10, v11
    brif v28, block2(v10, v11), block8

block8:
    jump block2(v11, v10)

block2(v12: i64, v13: i64):
    v3 = iconst.i64 0
    v30 = symbol_value.i64 gv0
    brif v13, block3(v12, v3), block6(v3)

block3(v14: i64, v15: i64):
    v16 = load.i8 v14
    v17 = uextend.i64 v16
    v18 = iconst.i64 10
    v19 = icmp ult v17, v18
    brif v19, block4, block5

block4:
    v31 = iadd v30, v14
    v29 = load.i8 v31
    v32 = uextend.i64 v29
{pad}    v23 = iadd v32, v{last}
    v20 = iconst.i64 1
    v21 = iadd v14, v20
    v22 = iadd v15, v23
    v24 = icmp ne v21, v13
    brif v24, block3(v21, v22), block6(v22)

block5:
    jump block6(v15)

block6(v25: i64):
    return v25
}}",
        last = 900 + padding - 1
    )
}

fn compile(src: &str) -> Function {
    let isa = isa();
    let f: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.func
}

fn sym_def_depth(f: &Function) -> i32 {
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    use cranelift_codegen::loop_analysis::LoopAnalysis;
    let mut cfg = ControlFlowGraph::new();
    let mut dom = DominatorTree::new();
    let mut la = LoopAnalysis::new();
    cfg.compute(f);
    dom.compute(f, &cfg);
    la.compute(f, &cfg, &dom);
    let mut depth = -1;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == cranelift_codegen::ir::Opcode::SymbolValue {
                assert!(depth == -1, "sunk and duplicated:\n{}", f.display());
                depth = la.loop_level(b).level() as i32;
            }
        }
    }
    depth
}

#[test]
fn big_use_loop_vetoes_keep() {
    // 340 padding + the scan body is well past the default 256 cap.
    let f = compile(&big_scan(340));
    // The scan loop nest is far over the cap: no keep, the
    // materialization sinks to its in-loop use (depth >= 1).
    assert_eq!(sym_def_depth(&f), 1, "{}", f.display());
}

#[test]
fn padded_scan_control_keep_fires() {
    // The same scan shape at a fraction of the cap: the keep fires as
    // in the unpadded scan — the veto is about loop size, not the
    // padding chain's presence.
    let f = compile(&big_scan(20));
    assert_eq!(sym_def_depth(&f), 0, "{}", f.display());
}
