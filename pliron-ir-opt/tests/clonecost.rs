// Measurement-only (not a correctness test): per-op cost of in-context
// body cloning (`clone_blocks_into`) vs parsing vs raw op creation. This
// is the feasibility input for cross-CGU construction sharing: a
// cross-context replication must pay at least the op-recreation cost
// measured here, plus type/attr re-interning. Run:
//   cargo test -p pliron-ir-opt --test clonecost --release -- --nocapture

use pliron::builtin::ops::ModuleOp;
use pliron::context::{Context, Ptr};
use pliron::irbuild::cloning::{IrMapping, clone_blocks_into};
use pliron::irbuild::rewriter::{IRRewriter, Rewriter};
use pliron::irfmt::parsers::spaced;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron_ir_opt::inline::{blocks, ops};
use pliron::irbuild::listener::DummyListener;

/// Build a body with a realistic copy-shape op mix: constants, arithmetic
/// with flag attrs, memory ops with align attrs, gep, icmp+cond_br,
/// a direct call, branches over several blocks. Repeated to ~`mul` ops.
fn body(mul: usize) -> String {
    // Shape verified against the parser: adds with flag attrs, constants,
    // cond_br/br chains over several blocks (the erase_reuse test shape),
    // scaled by chaining `mul` arithmetic ops.
    let mut body = String::new();
    body.push_str("    one = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;\n");
    body.push_str("    a0 = llvm.add x, one <{nsw=false,nuw=false}>: builtin.integer i32;\n");
    for i in 1..mul {
        body.push_str(&format!("    a{i} = llvm.add a{}, one <{{nsw=false,nuw=false}}>: builtin.integer i32;\n", i - 1));
    }
    let last = mul - 1;
    format!(
        "builtin.module @m {{\n^block_0_0():\n  llvm.func @f: llvm.func <builtin.integer i32(builtin.integer i32, builtin.integer i1) variadic = false> [] {{\n  ^entry_block_1_0(x: builtin.integer i32, c: builtin.integer i1):\n{body}    llvm.cond_br if c ^block_2_0() else ^block_3_0()\n  ^block_2_0():\n    d = llvm.add a{last}, one <{{nsw=false,nuw=false}}>: builtin.integer i32;\n    llvm.br ^block_3_0()\n  ^block_3_0():\n    llvm.return d\n  }}\n}}\n"
    )
}

fn module(ctx: &mut Context, text: &str) -> Ptr<Operation> {
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, text).expect("parse");
    Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation()
}

fn func(ctx: &Context, m: Ptr<Operation>, n: usize) -> Ptr<Operation> {
    blocks(ctx, m)
        .into_iter()
        .flat_map(|b| ops(ctx, b))
        .filter(|&op| Operation::is_op::<pliron_llvm::ops::FuncOp>(op, ctx))
        .nth(n)
        .unwrap()
}

fn body_op_count(ctx: &Context, f: Ptr<Operation>) -> usize {
    blocks(ctx, f).into_iter().map(|b| ops(ctx, b).len()).sum()
}

#[test]
fn clone_cost_per_op() {
    let ctx = &mut Context::new();
    let text = body(200);
    let m = module(ctx, &text);
    let f = func(ctx, m, 0);
    let nops = body_op_count(ctx, f);
    println!("body ops: {nops}");

    // Warm clone once to measure the mapping behavior, then timed reps.
    let src = blocks(ctx, f);
    let region = src[0].deref(ctx).get_parent_region().unwrap();
    let mut rw = IRRewriter::<DummyListener>::default();

    // clone into the SAME region at its end? No — clone_blocks_into
    // appends the blocks into dest_region. Use the func's own region;
    // each rep appends another copy (memory grows, fine for a bench).
    let reps = 50;
    // warmup
    for _ in 0..5 {
        let mut map = IrMapping::new();
        clone_blocks_into(&src, region, ctx, &mut rw, &mut map);
    }
    let t = std::time::Instant::now();
    for _ in 0..reps {
        let mut map = IrMapping::new();
        clone_blocks_into(&src, region, ctx, &mut rw, &mut map);
    }
    let el = t.elapsed().as_secs_f64();
    println!(
        "in-context clone: {:.1} ns/op ({:.3} ms for {} reps x {} ops)",
        el * 1e9 / (reps * nops) as f64,
        el * 1e3,
        reps,
        nops
    );

    // Floor: raw unlinked op creation (arena insert + pools, no list
    // insertion, no mapping) — the part any replication must pay.
    {
        use pliron::builtin::types::{IntegerType, Signedness};
        use pliron_llvm::ops::UndefOp;
        let ctx2 = &mut Context::new();
        let ty = IntegerType::get(ctx2, 32, Signedness::Signless).into();
        let reps = 200 * nops;
        let t = std::time::Instant::now();
        let mut keep = Vec::new();
        for _ in 0..reps {
            keep.push(UndefOp::new(ctx2, ty).get_operation());
        }
        let el = t.elapsed().as_secs_f64();
        println!("raw undef-op creation: {:.1} ns/op", el * 1e9 / reps as f64);
        drop(keep);
    }

    // Reference: text parse cost per op (loose upper bound for any
    // serialization-shaped replication).
    let t = std::time::Instant::now();
    let reps = 5;
    for _ in 0..reps {
        let ctx2 = &mut Context::new();
        let _ = module(ctx2, &text);
    }
    let el = t.elapsed().as_secs_f64();
    println!("text parse: {:.1} ns/op", el * 1e9 / (reps * nops) as f64);
}
