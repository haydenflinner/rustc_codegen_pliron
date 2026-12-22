//! PLIRON: `PLIRON_WTREE_EFFECT=1` lets a single-use value of any
//! single-result op (here, calls) sit in its consumer's operand tree when
//! only pure ops lie between the two, instead of a `local.set` and a
//! `local.get`. A call result read after a load or another call must keep
//! its local: moving the call would reorder it with those effects.
//!
//! `g(x)` updates memory (`m = m * 3 + x`) and returns the new word. `f(x)`
//! calls `g` twice with a load between, and its result depends on the
//! order of all three: a wrong sink changes it. Compiled with and without
//! the knob, re-parsed and interpreted; the knob must shrink `f`.

use std::sync::Mutex;
use waffle::*;

static ENV: Mutex<()> = Mutex::new(());

fn op(b: &mut FunctionBody, blk: Block, o: Operator, args: &[Value], ty: Type) -> Value {
    b.add_op(blk, o, args, &[ty])
}

fn k32(b: &mut FunctionBody, blk: Block, v: u32) -> Value {
    op(b, blk, Operator::I32Const { value: v }, &[], Type::I32)
}

fn build(module: &mut Module) -> Func {
    let mem = module.memories.push(MemoryData {
        initial_pages: 1,
        maximum_pages: None,
        segments: vec![],
    });
    let ma = MemoryArg { align: 2, offset: 0, memory: mem };
    let sig = module.signatures.push(SignatureData {
        params: vec![Type::I32],
        returns: vec![Type::I32],
    });

    // g(x): m = m * 3 + x; return m
    let mut g = FunctionBody::new(module, sig);
    let e = g.entry;
    let x = g.blocks[e].params[0].1;
    let a0 = k32(&mut g, e, 0);
    let m = op(&mut g, e, Operator::I32Load { memory: ma }, &[a0], Type::I32);
    let three = k32(&mut g, e, 3);
    let m3 = op(&mut g, e, Operator::I32Mul, &[m, three], Type::I32);
    let n = op(&mut g, e, Operator::I32Add, &[m3, x], Type::I32);
    let a1 = k32(&mut g, e, 0);
    g.add_op(e, Operator::I32Store { memory: ma }, &[a1, n], &[]);
    g.set_terminator(e, Terminator::Return { values: vec![n] });
    let gf = module.funcs.push(FuncDecl::Body(sig, "g".into(), g));

    // f(x): c = g(x); l = load m; d = g(l); r = ((c + 1) * 7) ^ d; store m = 1; return r - d
    let mut f = FunctionBody::new(module, sig);
    let e = f.entry;
    let x = f.blocks[e].params[0].1;
    let c = op(&mut f, e, Operator::Call { function_index: gf }, &[x], Type::I32);
    let a0 = k32(&mut f, e, 0);
    let l = op(&mut f, e, Operator::I32Load { memory: ma }, &[a0], Type::I32);
    let d = op(&mut f, e, Operator::Call { function_index: gf }, &[l], Type::I32);
    let one = k32(&mut f, e, 1);
    let c1 = op(&mut f, e, Operator::I32Add, &[c, one], Type::I32);
    let seven = k32(&mut f, e, 7);
    let c7 = op(&mut f, e, Operator::I32Mul, &[c1, seven], Type::I32);
    let r = op(&mut f, e, Operator::I32Xor, &[c7, d], Type::I32);
    // A call used once right away: `g(r)`'s result only feeds the sub.
    let h = op(&mut f, e, Operator::Call { function_index: gf }, &[r], Type::I32);
    let s = op(&mut f, e, Operator::I32Sub, &[h, d], Type::I32);
    f.set_terminator(e, Terminator::Return { values: vec![s] });
    module.funcs.push(FuncDecl::Body(sig, "f".into(), f))
}

fn reference(x: u32, m0: u32) -> u32 {
    fn g(m: &mut u32, v: u32) -> u32 {
        *m = m.wrapping_mul(3).wrapping_add(v);
        *m
    }
    let mut m = m0;
    let c = g(&mut m, x);
    let l = m;
    let d = g(&mut m, l);
    let r = (c.wrapping_add(1).wrapping_mul(7)) ^ d;
    let h = g(&mut m, r);
    h.wrapping_sub(d)
}

fn run(on: bool) -> usize {
    let _g = ENV.lock().unwrap();
    std::env::set_var("PLIRON_WTREE_EFFECT", if on { "1" } else { "0" });
    let mut module = Module::empty();
    build(&mut module);
    let bytes = module.to_wasm_bytes().expect("compile");
    std::env::remove_var("PLIRON_WTREE_EFFECT");
    if let Some(d) = std::env::var_os("TREE_EFFECT_DUMP") {
        std::fs::write(format!("{}/{}.wasm", d.to_string_lossy(), on), &bytes).unwrap();
    }
    let mut m2 = Module::from_wasm_bytes(&bytes, &FrontendOptions::default()).expect("reparse");
    m2.expand_all_funcs().expect("expand");
    let f = m2.funcs.iter().nth(1).expect("f, the second function");
    for x in [0u32, 1, 5, 1000, 0x8000_0000, u32::MAX] {
        // Memory starts zeroed in each fresh context.
        let mut cx = InterpContext::new(&m2).expect("interp");
        let r = cx.call(&m2, f, &[ConstVal::I32(x)]).ok().expect("returns");
        assert_eq!(r[0], ConstVal::I32(reference(x, 0)), "on={on} x={x:#x}");
    }
    bytes.len()
}

#[test]
fn tree_effect_keeps_order_and_shrinks() {
    let off = run(false);
    let on = run(true);
    assert!(on < off, "effectful sinks did not shrink: {} >= {}", on, off);
}
