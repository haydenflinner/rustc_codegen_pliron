//! `slprec`: png's Paeth unfilter as one vector tree a pixel. The
//! predictor reads the pixel to its left, which the previous trip just
//! wrote, so the loop cannot be vectorized across pixels; the channels of
//! one pixel are independent, and that is what LLVM's SLP vectorizer packs
//! (the left and upper-left pixels ride the back edge in vector registers).
//! The loop below is the CLIF `png::filter::unfilter` reaches after `fuse`,
//! one copy of the channel body per byte of a pixel. Each width is run in
//! the interpreter before and after the step on a range of rows.

use cranelift_codegen::data_value::DataValue;
use cranelift_codegen::ir::Function;
use cranelift_interpreter::environment::FunctionStore;
use cranelift_interpreter::interpreter::{Interpreter, InterpreterState};
use cranelift_interpreter::step::ControlFlow;
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashSet;

const PIXELS: usize = 4;

/// `cur[i] += paeth(a, b, c)` over `PIXELS` pixels of `k` bytes in two
/// stack rows filled from the arguments; returns the first 16 bytes of
/// the current row.
fn src(k: usize) -> String {
    let row = k * PIXELS;
    let mut s = format!(
        "function %t(i64, i64, i64, i64) -> i64, i64 {{
    ss0 = explicit_slot {sz}, align = 8
    ss1 = explicit_slot {sz}, align = 8
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = stack_addr.i64 ss0
    v5 = stack_addr.i64 ss1
    store notrap v0, v4
    store notrap v1, v4+8
    store notrap v2, v5
    store notrap v3, v5+8
    v6 = iconst.i64 {PIXELS}
    v7 = iconst.i8 0
    jump block1(v4, v5, v6",
        sz = row.max(16) + 16,
    );
    for _ in 0..2 * k {
        s.push_str(", v7");
    }
    s.push_str(")\n");
    // Header: cursor, upper cursor, count, then (a_j, c_j) per channel.
    s.push_str("block1(v10: i64, v11: i64, v12: i64");
    for j in 0..k {
        s.push_str(&format!(", a{j}: i8, c{j}: i8"));
    }
    s.push_str("):\n    v13 = iconst.i64 0\n    v14 = icmp ne v12, v13\n    brif v14, block2, block3\n");
    s.push_str("block2:\n");
    let mut back = Vec::new();
    for j in 0..k {
        s.push_str(&format!(
            "    x{j} = load.i8 notrap v10+{j}
    u{j} = uload8.i32 notrap v11+{j}
    b{j} = ireduce.i16 u{j}
    cw{j} = uextend.i16 c{j}
    pa{j} = isub b{j}, cw{j}
    apa{j} = iabs pa{j}
    aw{j} = uextend.i16 a{j}
    pb{j} = isub aw{j}, cw{j}
    apb{j} = iabs pb{j}
    pc{j} = iadd pa{j}, pb{j}
    apc{j} = iabs pc{j}
    m{j} = smin apb{j}, apa{j}
    lt{j} = icmp slt apb{j}, apa{j}
    bb{j} = ireduce.i8 u{j}
    sx{j} = select lt{j}, bb{j}, a{j}
    lu{j} = icmp slt apc{j}, m{j}
    sy{j} = select.i8 lu{j}, c{j}, sx{j}
    y{j} = iadd x{j}, sy{j}
    store notrap y{j}, v10+{j}
"
        ));
        back.push(format!("y{j}, bb{j}"));
    }
    s.push_str(&format!(
        "    v23 = iconst.i64 {k}
    v20 = iadd v10, v23
    v21 = iadd v11, v23
    v24 = iconst.i64 -1
    v22 = iadd v12, v24
    jump block1(v20, v21, v22, {})
block3:
    v30 = stack_addr.i64 ss0
    v31 = load.i64 notrap v30
    v32 = load.i64 notrap v30+8
    return v31, v32
}}",
        back.join(", ")
    ));
    // Value names must be `vN`: number the symbolic ones.
    number(&s)
}

/// Rename every `[a-z]+[0-9]*` value token that is not a `vN`, type,
/// opcode or keyword: the ones `src` invents carry a digit suffix and a
/// letter prefix other than `v`/`ss`/`block`.
fn number(s: &str) -> String {
    let prefixes = ["x", "u", "b", "cw", "pa", "apa", "aw", "pb", "apb", "pc", "apc", "m", "lt", "bb", "sx", "sy", "lu", "y", "a", "c"];
    let mut map = std::collections::HashMap::new();
    let mut next = 100;
    let mut out = String::new();
    let mut tok = String::new();
    let flush = |tok: &mut String, out: &mut String, map: &mut std::collections::HashMap<String, usize>, next: &mut usize| {
        let split = tok.find(|c: char| c.is_ascii_digit());
        let sym = split.is_some_and(|i| {
            let (p, d) = tok.split_at(i);
            prefixes.contains(&p) && d.chars().all(|c| c.is_ascii_digit())
        });
        if sym {
            let n = *map.entry(tok.clone()).or_insert_with(|| {
                *next += 1;
                *next
            });
            out.push_str(&format!("v{n}"));
        } else {
            out.push_str(tok);
        }
        tok.clear();
    };
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            tok.push(ch);
        } else {
            flush(&mut tok, &mut out, &mut map, &mut next);
            out.push(ch);
        }
    }
    flush(&mut tok, &mut out, &mut map, &mut next);
    out
}

fn eval(f: &Function, args: [i64; 4]) -> (i64, i64) {
    let mut fs = FunctionStore::default();
    fs.add(f.name.to_string(), f);
    let mut it = Interpreter::new(InterpreterState::default().with_function_store(fs));
    let a: Vec<DataValue> = args.iter().map(|&x| DataValue::I64(x)).collect();
    match it.call_by_name(&f.name.to_string(), &a).unwrap() {
        ControlFlow::Return(r) => match (&r[0], &r[1]) {
            (DataValue::I64(x), DataValue::I64(y)) => (*x, *y),
            o => panic!("{o:?}"),
        },
        _ => panic!("no return"),
    }
}

fn check(k: usize) {
    let mut f = cranelift_reader::parse_functions(&src(k)).unwrap().remove(0);
    let before = f.clone();
    let n = pliron_clif_opt::slprec::run(&mut f, &mut Analysis::default(), &FxHashSet::default(), true);
    assert_eq!(n, 1, "slprec did not take the {k}-byte loop:\n{}", f.display());
    cranelift_codegen::verify_function(&f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..64 {
        let mut args = [0i64; 4];
        for a in &mut args {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *a = x as i64;
        }
        assert_eq!(eval(&before, args), eval(&f, args), "{k}-byte pixels, rows {args:x?}:\n{}", f.display());
    }
}

#[test]
fn paeth_three_byte_pixels() {
    check(3);
}

#[test]
fn paeth_four_byte_pixels() {
    check(4);
}

#[test]
fn paeth_six_byte_pixels() {
    check(6);
}
