//! PLIRON: `PLIRON_WCOAL_EDGE=1` merges a block parameter's local with an
//! edge argument's local when they do not interfere. Shapes where a wrong
//! merge would show: a rotating loop (`(a, b) -> (b, a + b)`, the swap
//! problem), a loop whose parameter is read after the next value is
//! computed, and a join reached from three edges with different
//! arguments. Each is compiled with and without the knob, re-parsed and
//! interpreted over a range of inputs.

use std::sync::Mutex;
use waffle::*;

static ENV: Mutex<()> = Mutex::new(());

fn sig2(module: &mut Module) -> Signature {
    module.signatures.push(SignatureData {
        params: vec![Type::I32, Type::I32],
        returns: vec![Type::I32],
    })
}

fn k(body: &mut FunctionBody, blk: Block, v: u32) -> Value {
    body.add_op(blk, Operator::I32Const { value: v }, &[], &[Type::I32])
}

fn op(body: &mut FunctionBody, blk: Block, o: Operator, a: Value, b: Value) -> Value {
    body.add_op(blk, o, &[a, b], &[Type::I32])
}

fn to(block: Block, args: Vec<Value>) -> BlockTarget {
    BlockTarget { block, args }
}

/// fib(n, x): `loop(i, a, b): if i <u n -> loop(i+1, b, a+b) else exit(a ^ x)`.
fn fib(module: &mut Module) -> (Signature, FunctionBody) {
    let sig = sig2(module);
    let mut b = FunctionBody::new(module, sig);
    let e = b.entry;
    let (n, x) = (b.blocks[e].params[0].1, b.blocks[e].params[1].1);
    let z = k(&mut b, e, 0);
    let one = k(&mut b, e, 1);
    let lp = b.add_block();
    let body = b.add_block();
    let exit = b.add_block();
    let i = b.add_blockparam(lp, Type::I32);
    let a = b.add_blockparam(lp, Type::I32);
    let c = b.add_blockparam(lp, Type::I32);
    let lt = op(&mut b, lp, Operator::I32LtU, i, n);
    let one2 = k(&mut b, body, 1);
    let i1 = op(&mut b, body, Operator::I32Add, i, one2);
    let s = op(&mut b, body, Operator::I32Add, a, c);
    let r = op(&mut b, exit, Operator::I32Xor, a, x);
    b.set_terminator(e, Terminator::Br { target: to(lp, vec![z, z, one]) });
    b.set_terminator(lp, Terminator::CondBr { cond: lt, if_true: to(body, vec![]), if_false: to(exit, vec![]) });
    b.set_terminator(body, Terminator::Br { target: to(lp, vec![i1, c, s]) });
    b.set_terminator(exit, Terminator::Return { values: vec![r] });
    (sig, b)
}

fn fib_ref(n: u32, x: u32) -> u32 {
    let (mut a, mut c) = (0u32, 1u32);
    for _ in 0..n {
        let s = a.wrapping_add(c);
        a = c;
        c = s;
    }
    a ^ x
}

/// late(n, x): `loop(i, acc): if i <u n -> body` where `body` computes
/// `i1 = i + 1` and then still reads `i` (`acc + i * x`) before the back
/// edge `loop(i1, acc')`; exit returns `acc`.
fn late(module: &mut Module) -> (Signature, FunctionBody) {
    let sig = sig2(module);
    let mut b = FunctionBody::new(module, sig);
    let e = b.entry;
    let (n, x) = (b.blocks[e].params[0].1, b.blocks[e].params[1].1);
    let z = k(&mut b, e, 0);
    let lp = b.add_block();
    let body = b.add_block();
    let exit = b.add_block();
    let i = b.add_blockparam(lp, Type::I32);
    let acc = b.add_blockparam(lp, Type::I32);
    let lt = op(&mut b, lp, Operator::I32LtU, i, n);
    let one = k(&mut b, body, 1);
    let i1 = op(&mut b, body, Operator::I32Add, i, one);
    let m = op(&mut b, body, Operator::I32Mul, i, x);
    let acc1 = op(&mut b, body, Operator::I32Add, acc, m);
    let acc2 = op(&mut b, body, Operator::I32Xor, acc1, i1);
    b.set_terminator(e, Terminator::Br { target: to(lp, vec![z, x]) });
    b.set_terminator(lp, Terminator::CondBr { cond: lt, if_true: to(body, vec![]), if_false: to(exit, vec![]) });
    b.set_terminator(body, Terminator::Br { target: to(lp, vec![i1, acc2]) });
    b.set_terminator(exit, Terminator::Return { values: vec![acc] });
    (sig, b)
}

fn late_ref(n: u32, x: u32) -> u32 {
    let mut acc = x;
    for i in 0..n {
        acc = acc.wrapping_add(i.wrapping_mul(x)) ^ i.wrapping_add(1);
    }
    acc
}

/// join(s, x): three edges into `j(p, q)`: `(x, s)`, `(s, x)`, `(x+s, x)`
/// picked by `s & 3`; `j` returns `p * 3 - q`.
fn join(module: &mut Module) -> (Signature, FunctionBody) {
    let sig = sig2(module);
    let mut b = FunctionBody::new(module, sig);
    let e = b.entry;
    let (s, x) = (b.blocks[e].params[0].1, b.blocks[e].params[1].1);
    let three = k(&mut b, e, 3);
    let sel = op(&mut b, e, Operator::I32And, s, three);
    let sum = op(&mut b, e, Operator::I32Add, x, s);
    let j = b.add_block();
    let p = b.add_blockparam(j, Type::I32);
    let q = b.add_blockparam(j, Type::I32);
    let three2 = k(&mut b, j, 3);
    let p3 = op(&mut b, j, Operator::I32Mul, p, three2);
    let r = op(&mut b, j, Operator::I32Sub, p3, q);
    b.set_terminator(
        e,
        Terminator::Select {
            value: sel,
            targets: vec![to(j, vec![x, s]), to(j, vec![s, x]), to(j, vec![sum, x])],
            default: to(j, vec![x, s]),
        },
    );
    b.set_terminator(j, Terminator::Return { values: vec![r] });
    (sig, b)
}

fn join_ref(s: u32, x: u32) -> u32 {
    let (p, q) = match s & 3 {
        1 => (s, x),
        2 => (x.wrapping_add(s), x),
        _ => (x, s),
    };
    p.wrapping_mul(3).wrapping_sub(q)
}

type Shape = (fn(&mut Module) -> (Signature, FunctionBody), fn(u32, u32) -> u32);

fn run(on: bool, shape: Shape) -> usize {
    run_val(on, false, shape)
}

/// `val`: `PLIRON_WCOAL_VAL=1` (value-level moves) on top.
fn run_val(on: bool, val: bool, shape: Shape) -> usize {
    let _g = ENV.lock().unwrap();
    if on {
        std::env::set_var("PLIRON_WCOAL_EDGE", "1");
    } else {
        // Default on since 2026-11-17: off has to be asked for.
        std::env::set_var("PLIRON_WCOAL_EDGE", "0");
    }
    // Default on since 2026-12-21: off has to be asked for.
    std::env::set_var("PLIRON_WCOAL_VAL", if val { "1" } else { "0" });
    let mut module = Module::empty();
    let (sig, body) = (shape.0)(&mut module);
    body.validate().expect("valid");
    module.funcs.push(FuncDecl::Body(sig, "f".into(), body));
    let bytes = module.to_wasm_bytes().expect("compile");
    std::env::remove_var("PLIRON_WCOAL_EDGE");
    std::env::remove_var("PLIRON_WCOAL_VAL");
    let mut m2 = Module::from_wasm_bytes(&bytes, &FrontendOptions::default()).expect("reparse");
    m2.expand_all_funcs().expect("expand");
    let f = m2.funcs.iter().next().expect("one function");
    let mut cx = InterpContext::new(&m2).expect("interp");
    for a in [0u32, 1, 2, 3, 7, 12, 30] {
        for x in [0u32, 1, 5, 1000] {
            let r = cx
                .call(&m2, f, &[ConstVal::I32(a), ConstVal::I32(x)])
                .ok()
                .expect("returns");
            assert_eq!(r[0], ConstVal::I32((shape.1)(a, x)), "on={} a={} x={}", on, a, x);
        }
    }
    bytes.len()
}

/// dead_sibling(n, x): `loop(i, dead, acc)` where `dead` is an unused middle
/// blockparam of the same type as `acc` (passed 0 on entry and 0 on backedge).
/// `coalesce_holes` must mark `dead` interfering with `acc` so `dead` cannot
/// share `acc`'s local and clobber `acc` on incoming edge copies
/// (`pulldown-cmark` `cgu=1` `GenericShunt::next`).
fn dead_sibling(module: &mut Module) -> (Signature, FunctionBody) {
    let sig = sig2(module);
    let mut b = FunctionBody::new(module, sig);
    let e = b.entry;
    let (n, x) = (b.blocks[e].params[0].1, b.blocks[e].params[1].1);
    let z = k(&mut b, e, 0);
    let lp = b.add_block();
    let body = b.add_block();
    let exit = b.add_block();
    let i = b.add_blockparam(lp, Type::I32);
    let _dead = b.add_blockparam(lp, Type::I32);
    let acc = b.add_blockparam(lp, Type::I32);
    let lt = op(&mut b, lp, Operator::I32LtU, i, n);
    let one = k(&mut b, body, 1);
    let z2 = k(&mut b, body, 0);
    let i1 = op(&mut b, body, Operator::I32Add, i, one);
    let acc1 = op(&mut b, body, Operator::I32Add, acc, i1);
    b.set_terminator(e, Terminator::Br { target: to(lp, vec![z, z, x]) });
    b.set_terminator(
        lp,
        Terminator::CondBr {
            cond: lt,
            if_true: to(body, vec![]),
            if_false: to(exit, vec![]),
        },
    );
    b.set_terminator(body, Terminator::Br { target: to(lp, vec![i1, z2, acc1]) });
    b.set_terminator(exit, Terminator::Return { values: vec![acc] });
    (sig, b)
}

fn dead_sibling_ref(n: u32, x: u32) -> u32 {
    let mut acc = x;
    for i in 0..n {
        acc = acc.wrapping_add(i + 1);
    }
    acc
}

#[test]
fn edge_coalescing_keeps_semantics() {
    for shape in [
        (fib as fn(&mut Module) -> (Signature, FunctionBody), fib_ref as fn(u32, u32) -> u32),
        (late, late_ref),
        (join, join_ref),
        (dead_sibling, dead_sibling_ref),
    ] {
        let off = run(false, shape);
        let on = run(true, shape);
        assert!(on <= off, "edge coalescing grew the body: {} > {}", on, off);
    }
}

/// branchy(n, x): the back edge's arguments are computed in the loop body
/// and passed from two different predecessors:
/// `lp(i, acc): i <u n ? body : exit(acc)`;
/// `body: i1 = i + 1; a1 = acc ^ i1; a1 & 1 ? odd : even`;
/// `odd: lp(i1, a1)`, `even: lp(i1, a1 + x)`.
fn branchy(module: &mut Module) -> (Signature, FunctionBody) {
    let sig = sig2(module);
    let mut b = FunctionBody::new(module, sig);
    let e = b.entry;
    let (n, x) = (b.blocks[e].params[0].1, b.blocks[e].params[1].1);
    let z = k(&mut b, e, 0);
    let lp = b.add_block();
    let body = b.add_block();
    let odd = b.add_block();
    let even = b.add_block();
    let exit = b.add_block();
    let i = b.add_blockparam(lp, Type::I32);
    let acc = b.add_blockparam(lp, Type::I32);
    let lt = op(&mut b, lp, Operator::I32LtU, i, n);
    let one = k(&mut b, body, 1);
    let i1 = op(&mut b, body, Operator::I32Add, i, one);
    let a1 = op(&mut b, body, Operator::I32Xor, acc, i1);
    let one2 = k(&mut b, body, 1);
    let c = op(&mut b, body, Operator::I32And, a1, one2);
    let a2 = op(&mut b, even, Operator::I32Add, a1, x);
    b.set_terminator(e, Terminator::Br { target: to(lp, vec![z, x]) });
    b.set_terminator(lp, Terminator::CondBr { cond: lt, if_true: to(body, vec![]), if_false: to(exit, vec![]) });
    b.set_terminator(body, Terminator::CondBr { cond: c, if_true: to(odd, vec![]), if_false: to(even, vec![]) });
    b.set_terminator(odd, Terminator::Br { target: to(lp, vec![i1, a1]) });
    b.set_terminator(even, Terminator::Br { target: to(lp, vec![i1, a2]) });
    b.set_terminator(exit, Terminator::Return { values: vec![acc] });
    (sig, b)
}

fn branchy_ref(n: u32, x: u32) -> u32 {
    let mut acc = x;
    for i in 0..n {
        let a1 = acc ^ i.wrapping_add(1);
        acc = if a1 & 1 != 0 { a1 } else { a1.wrapping_add(x) };
    }
    acc
}

/// `PLIRON_WCOAL_VAL=1` moves single values between locals when the locals
/// interfere only through other values packed into them. Same shapes,
/// interpreted; never larger than edge coalescing alone.
#[test]
fn value_level_coalescing_keeps_semantics() {
    let mut sizes = Vec::new();
    for shape in [
        (fib as fn(&mut Module) -> (Signature, FunctionBody), fib_ref as fn(u32, u32) -> u32),
        (late, late_ref),
        (join, join_ref),
        (dead_sibling, dead_sibling_ref),
        (branchy, branchy_ref),
    ] {
        let edge = run_val(true, false, shape);
        let val = run_val(true, true, shape);
        assert!(val <= edge, "value-level coalescing grew the body: {} > {}", val, edge);
        sizes.push((edge, val));
    }
    // branchy's back-edge arguments conflict with their parameters only
    // through packed values (145 -> 133 bytes, 2026-12-21).
    let (edge, val) = sizes[4];
    assert!(val < edge, "value-level coalescing found nothing in branchy: {} vs {}", val, edge);
}

/// Seeded random CFGs: `n` blocks, each with a fuel parameter and up to
/// four more, a few ops, and a branch block that picks one of two random
/// successors with random arguments (values of the block above it, so
/// arguments defined outside their predecessor are common). Fuel runs out
/// into the exit block, so every run ends. Compiled with all coalescing off
/// and with `PLIRON_WCOAL_VAL`, both interpreted over the same inputs.
fn random_body(module: &mut Module, seed: u64) -> (Signature, FunctionBody) {
    random_body_x(module, seed, false)
}

/// `random_body`; with `cross`, every block also reads the first block's
/// parameters (it dominates them all, and the back edges into it rewrite
/// them), and the exit returns one of them too: values live across edges
/// and on the way out of loops.
fn random_body_x(module: &mut Module, seed: u64, cross: bool) -> (Signature, FunctionBody) {
    random_body_xi(module, seed, cross, false)
}

/// `random_body_x`; with `iv`, each step block also reads its block's
/// fuel parameter below the step (`p + c`, `p - c`, `p == c`) and passes
/// those on its edges, without passing `p` itself: the shape
/// `PLIRON_WIVREBASE` rewrites.
fn random_body_xi(module: &mut Module, seed: u64, cross: bool, iv: bool) -> (Signature, FunctionBody) {
    let mut st = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let mut rnd = |m: u64| -> u64 {
        st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (st >> 33) % m
    };
    let sig = sig2(module);
    let mut b = FunctionBody::new(module, sig);
    let e = b.entry;
    let (n, x) = (b.blocks[e].params[0].1, b.blocks[e].params[1].1);
    let nb = 3 + rnd(5) as usize;
    let exit = b.add_block();
    let r = b.add_blockparam(exit, Type::I32);
    let mut blocks = Vec::new();
    for _ in 0..nb {
        let blk = b.add_block();
        let np = 1 + rnd(5) as usize;
        let ps: Vec<Value> = (0..np).map(|_| b.add_blockparam(blk, Type::I32)).collect();
        blocks.push((blk, ps));
    }
    let rx = op(&mut b, exit, Operator::I32Xor, r, x);
    let rx = if cross {
        let p0 = *blocks[0].1.last().unwrap();
        op(&mut b, exit, Operator::I32Add, rx, p0)
    } else {
        rx
    };
    b.set_terminator(exit, Terminator::Return { values: vec![rx] });
    let ops = [Operator::I32Add, Operator::I32Xor, Operator::I32Sub, Operator::I32Mul];
    let fifteen = k(&mut b, e, 15);
    let fuel0 = op(&mut b, e, Operator::I32And, n, fifteen);
    let mut entry_args = vec![fuel0];
    for _ in 1..blocks[0].1.len() {
        entry_args.push(if rnd(2) == 0 { x } else { n });
    }
    b.set_terminator(e, Terminator::Br { target: to(blocks[0].0, entry_args) });
    for i in 0..nb {
        let (blk, ps) = blocks[i].clone();
        let mut vals: Vec<Value> = ps.clone();
        vals.push(x);
        if cross && i > 0 {
            vals.extend(blocks[0].1.iter().copied());
        }
        if iv {
            // Every read of a fuel parameter is rebaseable (`p + c`,
            // `p == 0` below), above the step too: a rewrite that ignored
            // dominance would read the stepped value before it exists.
            vals.retain(|v| !blocks.iter().any(|(_, bps)| bps[0] == *v));
            let c0 = k(&mut b, blk, 1 + rnd(5) as u32);
            let pre = op(&mut b, blk, Operator::I32Add, ps[0], c0);
            vals.push(pre);
        }
        for _ in 0..rnd(4) {
            let a = vals[rnd(vals.len() as u64) as usize];
            let c = vals[rnd(vals.len() as u64) as usize];
            let o = ops[rnd(4) as usize].clone();
            let v = op(&mut b, blk, o, a, c);
            vals.push(v);
        }
        let zero = k(&mut b, blk, 0);
        let done = op(&mut b, blk, Operator::I32Eq, ps[0], zero);
        let mid = b.add_block();
        let res = vals[rnd(vals.len() as u64) as usize];
        b.set_terminator(blk, Terminator::CondBr { cond: done, if_true: to(exit, vec![res]), if_false: to(mid, vec![]) });
        let one = k(&mut b, mid, 1);
        let fuel = op(&mut b, mid, Operator::I32Sub, ps[0], one);
        if iv {
            // Below the step: rebaseable reads of `ps[0]` only.
            let c1 = k(&mut b, mid, rnd(7) as u32);
            let q1 = op(&mut b, mid, Operator::I32Add, ps[0], c1);
            let c2 = k(&mut b, mid, rnd(4) as u32);
            let q2 = op(&mut b, mid, Operator::I32Sub, ps[0], c2);
            let c3 = k(&mut b, mid, rnd(3) as u32);
            let q3 = op(&mut b, mid, Operator::I32Eq, ps[0], c3);
            let q4 = op(&mut b, mid, Operator::I32Add, q1, q3);
            vals.extend([q2, q4]);
        }
        let pick = vals[rnd(vals.len() as u64) as usize];
        let bit = op(&mut b, mid, Operator::I32And, pick, one);
        let mut tgt = |b: &mut FunctionBody| -> BlockTarget {
            let (t, tps) = &blocks[rnd(nb as u64) as usize];
            let mut args = vec![fuel];
            for _ in 1..tps.len() {
                args.push(vals[rnd(vals.len() as u64) as usize]);
            }
            let _ = b;
            to(*t, args)
        };
        let (tt, tf) = (tgt(&mut b), tgt(&mut b));
        b.set_terminator(mid, Terminator::CondBr { cond: bit, if_true: tt, if_false: tf });
    }
    (sig, b)
}

fn compile_and_run(seed: u64, mode: &[(&str, &str)]) -> (usize, Vec<ConstVal>) {
    compile_and_run_x(seed, mode, false)
}

fn compile_and_run_x(seed: u64, mode: &[(&str, &str)], cross: bool) -> (usize, Vec<ConstVal>) {
    compile_and_run_xi(seed, mode, cross, false)
}

fn compile_and_run_xi(
    seed: u64,
    mode: &[(&str, &str)],
    cross: bool,
    iv: bool,
) -> (usize, Vec<ConstVal>) {
    let _g = ENV.lock().unwrap();
    for (k, v) in mode {
        std::env::set_var(k, v);
    }
    let mut module = Module::empty();
    let (sig, body) = random_body_xi(&mut module, seed, cross, iv);
    body.validate().expect("valid");
    module.funcs.push(FuncDecl::Body(sig, "f".into(), body));
    let bytes = module.to_wasm_bytes();
    for (k, _) in mode {
        std::env::remove_var(k);
    }
    let bytes = bytes.unwrap_or_else(|e| panic!("seed {}: compile: {}", seed, e));
    let mut m2 = Module::from_wasm_bytes(&bytes, &FrontendOptions::default()).expect("reparse");
    m2.expand_all_funcs().expect("expand");
    let f = m2.funcs.iter().next().expect("one function");
    let mut cx = InterpContext::new(&m2).expect("interp");
    let mut out = Vec::new();
    for a in [0u32, 1, 2, 5, 9, 15, 0x1234_5677] {
        for x in [0u32, 3, 0x8000_0001] {
            // A miscompiled loop may never end: a bounded run fails instead.
            cx.fuel = 10_000_000;
            let r = cx
                .call(&m2, f, &[ConstVal::I32(a), ConstVal::I32(x)])
                .ok()
                .unwrap_or_else(|e| panic!("seed {}: ({}, {}): {}", seed, a, x, e));
            out.push(r[0].clone());
        }
    }
    (bytes.len(), out)
}

#[test]
fn value_level_coalescing_random_cfgs() {
    let off = [("PLIRON_WCOAL", "0")];
    let val = [("PLIRON_WCOAL_VAL", "1")];
    let (mut s_off, mut s_val) = (0, 0);
    for seed in 0..400u64 {
        let (a, ra) = compile_and_run(seed, &off);
        let (b, rb) = compile_and_run(seed, &val);
        assert_eq!(ra, rb, "seed {}: PLIRON_WCOAL_VAL changed results", seed);
        s_off += a;
        s_val += b;
    }
    assert!(s_val < s_off, "{} >= {}", s_val, s_off);
}

/// `PLIRON_WBACKBRIF=1` closes loops with one `br_if` and moves the back
/// edge's parameter transfer ahead of it, onto the exit path too; the
/// random CFGs (with values live across edges and out of loops) must
/// compute the same results, and the rewrite must fire.
#[test]
fn back_edge_brif_random_cfgs() {
    let off = [("PLIRON_WBACKBRIF", "0")];
    let on = [("PLIRON_WBACKBRIF", "1")];
    let (mut s_off, mut s_on) = (0, 0);
    for cross in [false, true] {
        for seed in 0..600u64 {
            let (a, ra) = compile_and_run_x(seed, &off, cross);
            let (b, rb) = compile_and_run_x(seed, &on, cross);
            assert_eq!(ra, rb, "seed {} cross {}: PLIRON_WBACKBRIF changed results", seed, cross);
            s_off += a;
            s_on += b;
        }
    }
    assert!(s_on < s_off, "{} >= {}", s_on, s_off);
}

/// `PLIRON_WTHREAD=1` moves branches to the outermost label that is the
/// same place and drops tail `br`s that go where the body falls anyway; the
/// random CFGs must compute the same results, and it must fire.
#[test]
fn branch_threading_random_cfgs() {
    let off = [("PLIRON_WTHREAD", "0")];
    let on = [("PLIRON_WTHREAD", "1")];
    let before = waffle::THREADED.load(std::sync::atomic::Ordering::Relaxed);
    let (mut s_off, mut s_on) = (0, 0);
    for cross in [false, true] {
        for seed in 0..600u64 {
            let (a, ra) = compile_and_run_x(seed, &off, cross);
            let (b, rb) = compile_and_run_x(seed, &on, cross);
            assert_eq!(ra, rb, "seed {} cross {}: PLIRON_WTHREAD changed results", seed, cross);
            s_off += a;
            s_on += b;
        }
    }
    let fired = waffle::THREADED.load(std::sync::atomic::Ordering::Relaxed) - before;
    assert!(fired > 0, "threading never fired");
    assert!(s_on <= s_off, "{} > {}", s_on, s_off);
}

/// `PLIRON_WBRIF`'s modes rewrite different subsets of the `if`s into
/// `block`+`br_if` (`=lean`: inside loops and loop guards only); every
/// mode, with branch threading on top, must compute what `=0` computes,
/// and `=lean` must not be larger than the full rewrite.
#[test]
fn wbrif_modes_random_cfgs() {
    let modes: [[(&str, &str); 1]; 4] = [
        [("PLIRON_WBRIF", "0")],
        [("PLIRON_WBRIF", "all")],
        [("PLIRON_WBRIF", "lean")],
        [("PLIRON_WBRIF", "exit")],
    ];
    let mut sizes = [0usize; 4];
    for cross in [false, true] {
        for seed in 0..400u64 {
            let (s0, r0) = compile_and_run_x(seed, &modes[0], cross);
            sizes[0] += s0;
            for (k, m) in modes.iter().enumerate().skip(1) {
                let (s, r) = compile_and_run_x(seed, m, cross);
                assert_eq!(r0, r, "seed {} cross {}: PLIRON_WBRIF={} changed results", seed, cross, m[0].1);
                sizes[k] += s;
            }
        }
    }
    assert!(sizes[2] <= sizes[1], "lean {} > full {}", sizes[2], sizes[1]);
}

/// `PLIRON_WDCE=1` deletes unused pure instructions (the random bodies
/// compute ops nobody reads); results must not change and the module must
/// shrink.
#[test]
fn dce_random_cfgs() {
    let off = [("PLIRON_WDCE", "0")];
    let on = [("PLIRON_WDCE", "1")];
    let (mut s_off, mut s_on, mut grew) = (0, 0, 0);
    for cross in [false, true] {
        for seed in 0..400u64 {
            let (a, ra) = compile_and_run_x(seed, &off, cross);
            let (b, rb) = compile_and_run_x(seed, &on, cross);
            assert_eq!(ra, rb, "seed {} cross {}: PLIRON_WDCE changed results", seed, cross);
            if b > a {
                grew += 1;
            }
            s_off += a;
            s_on += b;
        }
    }
    // Fewer values can change the allocator's packing: a few bodies may
    // come out a little larger, the total may not.
    eprintln!("dce: {} -> {} bytes, {} of 800 bodies larger", s_off, s_on, grew);
    assert!(s_on < s_off, "{} >= {}", s_on, s_off);
    assert!(grew < 40, "{} bodies larger", grew);
}

/// `PLIRON_WIVREBASE=1` rewrites reads of a loop parameter below its step
/// (`p + c`, `p - c`, `p == c`) onto the stepped value; the random CFGs
/// with such reads must compute the same results (with values live across
/// edges too), under every combination with the coalescer and back-edge
/// `br_if`, and the rewrite must remove copies.
#[test]
fn iv_rebase_random_cfgs() {
    let mut s = [0usize; 2];
    for cross in [false, true] {
        for seed in 0..500u64 {
            for extra in [[("PLIRON_WBACKBRIF", "1"), ("PLIRON_WCOAL_VAL", "1")], [("PLIRON_WBACKBRIF", "0"), ("PLIRON_WCOAL", "0")]] {
                let off = [("PLIRON_WIVREBASE", "0"), extra[0], extra[1]];
                let on = [("PLIRON_WIVREBASE", "1"), extra[0], extra[1]];
                let (a, ra) = compile_and_run_xi(seed, &off, cross, true);
                let (b, rb) = compile_and_run_xi(seed, &on, cross, true);
                assert_eq!(ra, rb, "seed {} cross {} {:?}: PLIRON_WIVREBASE changed results", seed, cross, extra);
                if extra[0].1 == "1" {
                    s[0] += a;
                    s[1] += b;
                }
            }
        }
    }
    assert!(s[1] < s[0], "{} >= {}", s[1], s[0]);
}
