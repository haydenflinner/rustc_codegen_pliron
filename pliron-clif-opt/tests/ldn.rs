//! `ldn`: interleaved vector accesses built from byte shuffles become
//! aarch64 structure loads and stores (`a64_ld3`/`a64_ld4`/`a64_st3`/
//! `a64_st4`). The shapes are the ones `loopvec`'s interleave groups emit
//! (`build_lanes`: a chain of two-input `i8x16` shuffles). Each rewrite is
//! differentially checked against the interpreter's semantics of the new
//! ops.

use pliron_clif_opt::diffcheck::{Config, Facts, check};

/// `[..]` mask bytes taking element `e` (of `eb` bytes) of the concatenation
/// `srcs` (indices into `loads`) for lane `k` from the given pair.
fn field_shuffles(s: usize, eb: usize, f: usize, loads: &[&str], first: usize, out: &mut String, tmp: &mut usize) -> String {
    // Lanes of field f: element k*s+f lives in load (k*s+f)*eb/16.
    let n = 16 / eb;
    let src = |k: usize| ((k * s + f) * eb) / 16;
    let byte = |k: usize, b: usize| ((k * s + f) * eb) % 16 + b;
    // First shuffle: the first two distinct loads; later: one more load.
    let mut srcs: Vec<usize> = Vec::new();
    for k in 0..n {
        if !srcs.contains(&src(k)) {
            srcs.push(src(k));
        }
    }
    let mut acc = String::new();
    for step in 0..srcs.len().saturating_sub(1).max(1) {
        let (a, bsrc) = if step == 0 {
            (loads[srcs[0]].to_string(), srcs.get(1).copied().unwrap_or(srcs[0]))
        } else {
            (acc.clone(), srcs[step + 1])
        };
        let mut m = vec![0usize; 16];
        for k in 0..n {
            for b in 0..eb {
                let i = k * eb + b;
                m[i] = if step == 0 {
                    if src(k) == srcs[0] {
                        byte(k, b)
                    } else if src(k) == bsrc {
                        16 + byte(k, b)
                    } else {
                        0
                    }
                } else if src(k) == bsrc {
                    16 + byte(k, b)
                } else {
                    i
                };
            }
        }
        let ms: Vec<String> = m.iter().map(|x| x.to_string()).collect();
        let name = format!("v{}", first + *tmp);
        *tmp += 1;
        out.push_str(&format!("    {name} = shuffle {a}, {}, [{}]\n", loads[bsrc], ms.join(" ")));
        acc = name;
    }
    acc
}

fn run_ldn(src: &str) -> (cranelift_codegen::ir::Function, cranelift_codegen::ir::Function) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    pliron_clif_opt::ldn::run(&mut after);
    (before, after)
}

fn diff(before: &cranelift_codegen::ir::Function, after: &cranelift_codegen::ir::Function) {
    let cfg = Config { trials: 256, ..Config::default() };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}

/// Three fields of RGB `f32` pixels (image's `clamp_rgb_luma` after
/// loopvec): one `a64_ld3`, the nine shuffles and three loads gone.
#[test]
fn rgb_f32_fields_are_one_ld3() {
    let mut body = String::new();
    let loads = ["v1", "v2", "v3"];
    let mut tmp = 0;
    let mut fields = Vec::new();
    for f in 0..3 {
        fields.push(field_shuffles(3, 4, f, &loads, 100, &mut body, &mut tmp));
    }
    let src = format!(
        "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = load.i8x16 notrap v0+32
{body}    v50 = bitcast.f32x4 little {f0}
    v51 = bitcast.f32x4 little {f1}
    v52 = bitcast.f32x4 little {f2}
    v53 = fadd v50, v51
    v54 = fmul v53, v52
    store notrap v54, v9
    return
}}",
        f0 = fields[0],
        f1 = fields[1],
        f2 = fields[2]
    );
    let (before, after) = run_ldn(&src);
    let text = after.display().to_string();
    assert!(text.contains("a64_ld3"), "{text}");
    assert!(!text.contains("shuffle"), "{text}");
    assert!(!text.contains("load.i8x16"), "{text}");
    diff(&before, &after);
}

/// RGBA bytes, only R, G and B read (alpha ignored): `a64_ld4` with the
/// fourth result unused.
#[test]
fn rgba_u8_fields_are_one_ld4() {
    let mut body = String::new();
    let loads = ["v1", "v2", "v3", "v4"];
    let mut tmp = 0;
    let mut fields = Vec::new();
    for f in 0..3 {
        fields.push(field_shuffles(4, 1, f, &loads, 100, &mut body, &mut tmp));
    }
    let src = format!(
        "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = load.i8x16 notrap v0+32
    v4 = load.i8x16 notrap v0+48
{body}    v53 = iadd {f0}, {f1}
    v54 = isub v53, {f2}
    store notrap v54, v9
    return
}}",
        f0 = fields[0],
        f1 = fields[1],
        f2 = fields[2]
    );
    let (before, after) = run_ldn(&src);
    let text = after.display().to_string();
    assert!(text.contains("a64_ld4"), "{text}");
    assert!(!text.contains("shuffle"), "{text}");
    diff(&before, &after);
}

/// A load read for itself too stays: no structure load (it would load the
/// bytes twice).
#[test]
fn load_with_another_use_stays() {
    let mut body = String::new();
    let loads = ["v1", "v2", "v3"];
    let mut tmp = 0;
    let f0 = field_shuffles(3, 4, 0, &loads, 100, &mut body, &mut tmp);
    let src = format!(
        "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = load.i8x16 notrap v0+32
{body}    v53 = iadd {f0}, v2
    store notrap v53, v9
    return
}}"
    );
    let (_, after) = run_ldn(&src);
    let text = after.display().to_string();
    assert!(!text.contains("a64_ld3"), "{text}");
}

/// A store between the group's loads that may alias it: no structure load
/// (it would read the old bytes of the third vector).
#[test]
fn store_between_loads_blocks() {
    let mut body = String::new();
    let loads = ["v1", "v2", "v3"];
    let mut tmp = 0;
    let mut fields = Vec::new();
    for f in 0..3 {
        fields.push(field_shuffles(3, 4, f, &loads, 100, &mut body, &mut tmp));
    }
    let src = format!(
        "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    store notrap v1, v9
    v3 = load.i8x16 notrap v0+32
{body}    v53 = iadd {f0}, {f1}
    v54 = iadd v53, {f2}
    store notrap v54, v9
    return
}}",
        f0 = fields[0],
        f1 = fields[1],
        f2 = fields[2]
    );
    let (_, after) = run_ldn(&src);
    let text = after.display().to_string();
    assert!(!text.contains("a64_ld3"), "{text}");
}

/// Three field vectors interleaved into three stores (RGB out): one
/// `a64_st3`.
#[test]
fn three_fields_interleaved_are_one_st3() {
    // Output vector m, lane j (4-byte elements): element e = 4m + j is
    // field e % 3, lane e / 3.
    let mut body = String::new();
    let fv = ["v1", "v2", "v3"];
    let mut n = 100;
    let mut outs = Vec::new();
    for m in 0..3 {
        // Which fields feed vector m, in order of appearance.
        let mut srcs: Vec<usize> = Vec::new();
        for j in 0..4 {
            let e = 4 * m + j;
            if !srcs.contains(&(e % 3)) {
                srcs.push(e % 3);
            }
        }
        let mut acc = String::new();
        for step in 0..srcs.len() - 1 {
            let (a, bsrc) = if step == 0 { (fv[srcs[0]].to_string(), srcs[1]) } else { (acc.clone(), srcs[step + 1]) };
            let mut mk = vec![0usize; 16];
            for j in 0..4 {
                let e = 4 * m + j;
                let (f, k) = (e % 3, e / 3);
                for b in 0..4 {
                    let i = j * 4 + b;
                    mk[i] = if step == 0 {
                        if f == srcs[0] { k * 4 + b } else if f == bsrc { 16 + k * 4 + b } else { 0 }
                    } else if f == bsrc {
                        16 + k * 4 + b
                    } else {
                        i
                    };
                }
            }
            let ms: Vec<String> = mk.iter().map(|x| x.to_string()).collect();
            let name = format!("v{n}");
            n += 1;
            body.push_str(&format!("    {name} = shuffle {a}, {}, [{}]\n", fv[bsrc], ms.join(" ")));
            acc = name;
        }
        outs.push(acc);
    }
    let src = format!(
        "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = load.i8x16 notrap v0+64
{body}    store notrap {o0}, v9
    store notrap {o1}, v9+16
    store notrap {o2}, v9+32
    return
}}",
        o0 = outs[0],
        o1 = outs[1],
        o2 = outs[2]
    );
    let (before, after) = run_ldn(&src);
    let text = after.display().to_string();
    assert!(text.contains("a64_st3"), "{text}");
    assert!(!text.contains("shuffle"), "{text}");
    diff(&before, &after);
}

/// RGBA `f32` pixels copied to RGB (image's `(4, 3)` alpha drop after
/// loopvec): each output vector is shuffled straight from the input
/// loads, so no field vector exists; the loads are field sources of the
/// store: `a64_ld4` then `a64_st3`.
#[test]
fn rgba_to_rgb_copy_is_ld4_st3() {
    let loads = ["v1", "v2", "v3", "v4"];
    let mut body = String::new();
    let mut n = 100;
    let mut outs = Vec::new();
    for m in 0..3 {
        // Output element e = 4m + j: pixel e / 3, channel e % 3, input
        // element 4 * pixel + channel.
        let src = |j: usize| {
            let e = 4 * m + j;
            let ie = 4 * (e / 3) + e % 3;
            (ie * 4 / 16, (ie * 4) % 16)
        };
        let mut srcs: Vec<usize> = Vec::new();
        for j in 0..4 {
            if !srcs.contains(&src(j).0) {
                srcs.push(src(j).0);
            }
        }
        let mut acc = String::new();
        for step in 0..srcs.len().saturating_sub(1).max(1) {
            let (a, bsrc) = if step == 0 {
                (loads[srcs[0]].to_string(), *srcs.get(1).unwrap_or(&srcs[0]))
            } else {
                (acc.clone(), srcs[step + 1])
            };
            let mut mk = vec![0usize; 16];
            for j in 0..4 {
                let (l, byte) = src(j);
                for b in 0..4 {
                    let i = j * 4 + b;
                    mk[i] = if step == 0 {
                        if l == srcs[0] { byte + b } else if l == bsrc { 16 + byte + b } else { 0 }
                    } else if l == bsrc {
                        16 + byte + b
                    } else {
                        i
                    };
                }
            }
            let ms: Vec<String> = mk.iter().map(|x| x.to_string()).collect();
            let name = format!("v{n}");
            n += 1;
            body.push_str(&format!("    {name} = shuffle {a}, {}, [{}]\n", loads[bsrc], ms.join(" ")));
            acc = name;
        }
        outs.push(acc);
    }
    let src = format!(
        "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = load.i8x16 notrap v0+32
    v4 = load.i8x16 notrap v0+48
{body}    store notrap {o0}, v9
    store notrap {o1}, v9+16
    store notrap {o2}, v9+32
    return
}}",
        o0 = outs[0],
        o1 = outs[1],
        o2 = outs[2]
    );
    let (before, after) = run_ldn(&src);
    let text = after.display().to_string();
    assert!(text.contains("a64_ld4") && text.contains("a64_st3"), "{text}");
    assert!(!text.contains("shuffle") && !text.contains("load.i8x16"), "{text}");
    diff(&before, &after);
}

/// Four `u32x4 -> u8` narrowings stored a word each (image's luma loop:
/// `as u8` on every lane, one 4-byte store per vector): one 16-byte store
/// of a `uzp1` tree (`nstmerge`).
#[test]
fn narrow_word_stores_are_one_uzp1_store() {
    let mut body = String::new();
    for j in 0..4 {
        body.push_str(&format!(
            "    v{a} = shuffle v{s}, v{s}, [0 4 8 12 0 4 8 12 0 4 8 12 0 4 8 12]
    v{b} = bitcast.i32x4 little v{a}
    v{c} = extractlane v{b}, 0
    store notrap v{c}, v9+{off}\n",
            s = 1 + j,
            a = 20 + 3 * j,
            b = 21 + 3 * j,
            c = 22 + 3 * j,
            off = 4 * j
        ));
    }
    let src = format!(
        "function %f(i64, i64) {{
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = load.i8x16 notrap v0+32
    v4 = load.i8x16 notrap v0+48
{body}    return
}}"
    );
    let before = cranelift_reader::parse_functions(&src).unwrap().remove(0);
    let mut after = before.clone();
    assert_eq!(pliron_clif_opt::ldn::run_narrow(&mut after), 1);
    let text = after.display().to_string();
    assert_eq!(text.matches("store").count(), 1, "{text}");
    assert!(!text.contains("extractlane"), "{text}");
    diff(&before, &after);
}

/// A load between the word stores may read one of them: no merge.
#[test]
fn narrow_word_stores_with_a_load_between_stay() {
    let src = "function %f(i64, i64) -> i32 {
block0(v0: i64, v9: i64):
    v1 = load.i8x16 notrap v0
    v2 = load.i8x16 notrap v0+16
    v3 = shuffle v1, v2, [0 4 8 12 16 20 24 28 0 4 8 12 16 20 24 28]
    v4 = bitcast.i32x4 little v3
    v5 = extractlane v4, 0
    v6 = extractlane v4, 1
    v7 = extractlane v4, 2
    v8 = extractlane v4, 3
    store notrap v5, v9
    v10 = load.i32 notrap v9
    store notrap v6, v9+4
    store notrap v7, v9+8
    store notrap v8, v9+12
    return v10
}";
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    assert_eq!(pliron_clif_opt::ldn::run_narrow(&mut after), 0);
}
