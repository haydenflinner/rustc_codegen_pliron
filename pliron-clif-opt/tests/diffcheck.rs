//! The differential checker must flag real behavior changes and stay quiet
//! on equivalent rewrites and on runs that hit undefined behavior.

use cranelift_codegen::ir::{Function, Value};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use rustc_hash::FxHashSet;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn cfg() -> Config {
    Config {
        trials: 32,
        ..Config::default()
    }
}

#[test]
fn equivalent_rewrite_passes() {
    let a = parse(
        "function %f(i64) -> i64 { block0(v0: i64): v9 = iconst.i64 2 v1 = iadd v0, v9 return v1 }",
    );
    let b = parse(
        "function %f(i64) -> i64 { block0(v0: i64): v9 = iconst.i64 1 v1 = iadd v0, v9 v2 = iadd v1, v9 return v2 }",
    );
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.compared, 32);
}

// r[verify verify.diffcheck.observe]
#[test]
// r[verify clif.diffcheck.observe]
fn wrong_constant_is_caught() {
    let a = parse(
        "function %f(i32) -> i32 { block0(v0: i32): v9 = iconst.i32 2 v1 = iadd v0, v9 return v1 }",
    );
    let b = parse(
        "function %f(i32) -> i32 { block0(v0: i32): v9 = iconst.i32 3 v1 = iadd v0, v9 return v1 }",
    );
    assert!(check(&a, &b, &Facts::default(), &cfg()).is_err());
}

#[test]
fn dropped_store_through_pointer_is_caught() {
    let a = parse("function %f(i64, i32) { block0(v0: i64, v1: i32): store v1, v0+8 return }");
    let b = parse("function %f(i64, i32) { block0(v0: i64, v1: i32): return }");
    let m = check(&a, &b, &Facts::default(), &cfg()).unwrap_err();
    assert!(m.to_string().contains("bytes written"), "{m}");
}

#[test]
fn load_forwarded_across_clobbering_call_is_caught() {
    // A callee that may write memory can change *p between the two loads.
    let a = parse(
        "function %f(i64) -> i32 {
            sig0 = (i64)
            fn0 = %g sig0
        block0(v0: i64):
            v1 = load.i32 v0
            call fn0(v0)
            v2 = load.i32 v0
            v3 = iadd v1, v2
            return v3
        }",
    );
    let b = parse(
        "function %f(i64) -> i32 {
            sig0 = (i64)
            fn0 = %g sig0
        block0(v0: i64):
            v1 = load.i32 v0
            call fn0(v0)
            v3 = iadd v1, v1
            return v3
        }",
    );
    assert!(check(&a, &b, &Facts::default(), &cfg()).is_err());
}

// r[verify verify.diffcheck.inconclusive]
#[test]
// r[verify clif.diffcheck.sound]
fn trapping_original_is_not_a_mismatch() {
    let a = parse("function %f(i32) -> i32 { block0(v0: i32): trap user1 }");
    let b = parse("function %f(i32) -> i32 { block0(v0: i32): v1 = iconst.i32 0 return v1 }");
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.compared, 0);
    assert_eq!(s.inconclusive, 32);
}

#[test]
fn loop_and_memcpy_libcall() {
    // Sum of n bytes, n clamped to 16; copies 8 bytes first via memcpy.
    let src = |k: i64| {
        format!(
            "function %f(i64, i64) -> i64 {{
                sig0 = (i64, i64, i64) system_v
                fn0 = %Memcpy sig0
            block0(v0: i64, v1: i64):
                v2 = iconst.i64 8
                v19 = iconst.i64 64
                v20 = iadd v0, v19
                call fn0(v20, v0, v2)
                v18 = iconst.i64 15
                v3 = band v1, v18
                v4 = iconst.i64 0
                jump block1(v4, v4)
            block1(v5: i64, v6: i64):
                v7 = icmp ult v5, v3
                brif v7, block2, block3
            block2:
                v8 = iadd v20, v5
                v9 = uload8.i64 v8
                v10 = iadd v6, v9
                v17 = iconst.i64 1
                v11 = iadd v5, v17
                jump block1(v11, v10)
            block3:
                v16 = iconst.i64 {k}
                v12 = iadd v6, v16
                return v12
            }}"
        )
    };
    let a = parse(&src(0));
    let s = check(&a, &parse(&src(0)), &Facts::default(), &cfg()).unwrap();
    assert!(s.compared >= 24, "{s:?}");
    assert!(check(&a, &parse(&src(1)), &Facts::default(), &cfg()).is_err());
}

#[test]
fn self_recursion_runs_for_real() {
    // Recursive sum 0..=n (n clamped to 31) vs the same as a loop: equal.
    let rec = parse(
        "function %f(i64) -> i64 {
            sig0 = (i64) -> i64
            fn0 = %f sig0
        block0(v0: i64):
            v1 = iconst.i64 31
            v2 = band v0, v1
            brif v2, block1, block2
        block1:
            v3 = iconst.i64 1
            v4 = isub v2, v3
            v5 = call fn0(v4)
            v6 = iadd v2, v5
            return v6
        block2:
            return v2
        }",
    );
    let lp = parse(
        "function %f(i64) -> i64 {
        block0(v0: i64):
            v1 = iconst.i64 31
            v2 = band v0, v1
            v3 = iconst.i64 0
            jump block1(v2, v3)
        block1(v4: i64, v5: i64):
            brif v4, block2, block3
        block2:
            v6 = iadd v5, v4
            v7 = iconst.i64 1
            v8 = isub v4, v7
            jump block1(v8, v6)
        block3:
            return v5
        }",
    );
    let s = check(&rec, &lp, &Facts::default(), &cfg()).unwrap();
    assert!(s.compared >= 24, "{s:?}");
}

#[test]
// r[verify clif.vendor.interp]
fn vector_built_from_i128_matches_stack_roundtrip() {
    // vecslot's rewrite: spill bytes to a slot and reload as i64x2, versus
    // building the vector with iconcat + bitcast. Equal.
    let a = parse(
        "function %f(i64) {
            ss0 = explicit_slot 16, align = 8
        block0(v0: i64):
            v1 = stack_addr.i64 ss0
            v2 = iconst.i8 50
            store v2, v1
            v3 = iconst.i64 0
            store v3, v1+1
            v4 = iconst.i32 0
            store v4, v1+9
            v5 = iconst.i16 0
            store v5, v1+13
            v6 = iconst.i8 0
            store v6, v1+15
            v7 = load.i64x2 v1
            store v7, v0
            return
        }",
    );
    let b = parse(
        "function %f(i64) {
        block0(v0: i64):
            v1 = iconst.i64 50
            v2 = iconst.i64 0
            v3 = iconcat v1, v2
            v4 = bitcast.i64x2 little v3
            store v4, v0
            return
        }",
    );
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.compared, 32);
}

#[test]
fn saved_clif_round_trips_symbol_names() {
    let src = "function %f() -> i64 {
        gv0 = symbol colocated u1:5
    block0:
        v0 = symbol_value.i64 gv0
        return v0
    }";
    let f = parse(src);
    assert!(f.display().to_string().contains("userextname0"));
    let text = pliron_clif_opt::diffcheck::clif_text(&f);
    assert!(text.contains("symbol colocated u1:5"), "{text}");
    let g = parse(&text);
    assert_eq!(g.display().to_string(), f.display().to_string());
}

#[test]
fn zero_size_slot_address_is_valid() {
    // A ZST local's address is computed but never dereferenced.
    let a = parse("function %f() -> i64 { block0: v0 = iconst.i64 1 return v0 }");
    let b = parse(
        "function %f() -> i64 {
            ss0 = explicit_slot 0, align = 8
        block0:
            v1 = stack_addr.i64 ss0
            v2 = iconst.i64 1
            return v2
        }",
    );
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.compared, 32);
}

#[test]
fn nonnull_load_fact_is_honored() {
    // `v1` comes from a `!nonnull` load, so folding `v1 != 0` to true is
    // allowed; runs where the load yields 0 are undefined, not mismatches.
    let a = parse(
        "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = load.i64 notrap v0
            v2 = iconst.i64 0
            v3 = icmp ne v1, v2
            return v3
        }",
    );
    let b = parse(
        "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = load.i64 notrap v0
            v3 = iconst.i8 1
            return v3
        }",
    );
    // Without the fact, a zero in memory exposes the fold.
    let cfg = Config {
        trials: 64,
        ..Config::default()
    };
    assert!(check(&a, &b, &Facts::default(), &cfg).is_err());
    let nn: FxHashSet<Value> = [Value::from_u32(1)].into_iter().collect();
    let facts = Facts {
        nonnull: Some(&nn),
        ..Facts::default()
    };
    check(&a, &b, &facts, &cfg).unwrap();
}

#[test]
fn derived_offset_fact_is_honored() {
    // `v3 = v1 - 1` is an inbounds offset of `v1` (`derived`): non-null
    // whenever `v1` is, so folding `v3 == 0` under `v1 != 0` is allowed. A
    // run where it comes out 0 anyway is undefined, not a mismatch
    // (cranelift-codegen corpus: `DebugMap::entries` over a hashbrown
    // iterator — a stub call returned 32 into `bucket - 32`, `jtround`
    // had folded the `Option<&T>` test and the loop never left).
    let a = parse(
        "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = load.i64 notrap v0
            v9 = iconst.i64 0
            v2 = icmp eq v1, v9
            brif v2, block2, block1
        block1:
            v8 = iconst.i64 -1
            v3 = iadd v1, v8
            v4 = icmp eq v3, v9
            return v4
        block2:
            v5 = iconst.i8 2
            return v5
        }",
    );
    let b = parse(
        "function %f(i64) -> i8 {
        block0(v0: i64):
            v1 = load.i64 notrap v0
            v9 = iconst.i64 0
            v2 = icmp eq v1, v9
            brif v2, block2, block1
        block1:
            v4 = iconst.i8 0
            return v4
        block2:
            v5 = iconst.i8 2
            return v5
        }",
    );
    let cfg = Config {
        trials: 256,
        ..Config::default()
    };
    // Without the fact a 1 in memory exposes the fold.
    assert!(check(&a, &b, &Facts::default(), &cfg).is_err());
    let mut derived = pliron_clif_opt::vmap::VMap::default();
    derived.insert(Value::from_u32(3), Value::from_u32(1));
    let facts = Facts {
        derived: Some(&derived),
        ..Facts::default()
    };
    let s = check(&a, &b, &facts, &cfg).unwrap();
    assert!(s.compared > 0 && s.inconclusive > 0, "{s:?}");
}

#[test]
fn slot_address_arithmetic_may_move() {
    // `fn0` returns a pointer into the buffer it was given; the function
    // passes `end - buf` on. The stub's result does not follow the buffer,
    // so the difference is whatever the slot's address makes it: merging
    // the dead `ss0` away moves `ss1` and with it that value. Not a
    // mismatch (serde_json `Number`'s `Display` under slotmerge) — but a
    // changed constant still is.
    let a = parse(
        "function %f(i64) -> i64 {
            ss0 = explicit_slot 8, align = 8
            ss1 = explicit_slot 24, align = 8
            sig0 = (i64) -> i64
            sig1 = (i64, i64) -> i64
            fn0 = u0:7 sig0
            fn1 = u0:8 sig1
        block0(v0: i64):
            v1 = stack_addr.i64 ss1
            v2 = call fn0(v1)
            v3 = isub v2, v1
            v4 = iconst.i64 7
            v5 = call fn1(v3, v4)
            return v5
        }",
    );
    let moved = parse(
        "function %f(i64) -> i64 {
            ss1 = explicit_slot 24, align = 8
            sig0 = (i64) -> i64
            sig1 = (i64, i64) -> i64
            fn0 = u0:7 sig0
            fn1 = u0:8 sig1
        block0(v0: i64):
            v1 = stack_addr.i64 ss1
            v2 = call fn0(v1)
            v3 = isub v2, v1
            v4 = iconst.i64 7
            v5 = call fn1(v3, v4)
            return v5
        }",
    );
    let s = check(&a, &moved, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.compared + s.inconclusive, 32);
    let wrong = parse(
        "function %f(i64) -> i64 {
            ss1 = explicit_slot 24, align = 8
            sig0 = (i64) -> i64
            sig1 = (i64, i64) -> i64
            fn0 = u0:7 sig0
            fn1 = u0:8 sig1
        block0(v0: i64):
            v1 = stack_addr.i64 ss1
            v2 = call fn0(v1)
            v3 = isub v2, v1
            v4 = iconst.i64 8
            v5 = call fn1(v3, v4)
            return v5
        }",
    );
    assert!(check(&a, &wrong, &Facts::default(), &cfg()).is_err());
}

#[test]
fn call_stub_respects_operand_extent() {
    // `fn0` takes `&mut RawVecInner`, the first 16 bytes of a 24-byte
    // `String` slot: it cannot reach `len` at +16, so slotprom keeps `len`
    // in a register across the call. The stub must not clobber it either
    // (regex-syntax `repeat_char` in the wider corpora: a false mismatch).
    let a = parse(
        "function %f() -> i64 {
            ss0 = explicit_slot 24, align = 8
            sig0 = (i64)
            fn0 = u0:7 sig0
        block0:
            v1 = stack_addr.i64 ss0
            v2 = iconst.i64 5
            store notrap v2, v1
            store notrap v2, v1+8
            store notrap v2, v1+16
            call fn0(v1)
            v3 = load.i64 notrap v1+16
            v4 = load.i64 notrap v1
            v5 = iadd v3, v4
            return v5
        }",
    );
    let b = parse(
        "function %f() -> i64 {
            ss0 = explicit_slot 24, align = 8
            sig0 = (i64)
            fn0 = u0:7 sig0
        block0:
            v1 = stack_addr.i64 ss0
            v2 = iconst.i64 5
            store notrap v2, v1
            store notrap v2, v1+8
            store notrap v2, v1+16
            call fn0(v1)
            v4 = load.i64 notrap v1
            v5 = iadd v2, v4
            return v5
        }",
    );
    // Unbounded operand: the callee may write `len`, forwarding it is wrong.
    assert!(check(&a, &b, &Facts::default(), &cfg()).is_err());
    let facts = Facts {
        stub_extent: [(("u0:7".to_string(), 0), 16)].into_iter().collect(),
        ..Facts::default()
    };
    let s = check(&a, &b, &facts, &cfg()).unwrap();
    assert_eq!(s.compared, 32);
    // The bytes inside the extent are still clobbered: forwarding the
    // first word across the call is caught.
    let c = parse(
        "function %f() -> i64 {
            ss0 = explicit_slot 24, align = 8
            sig0 = (i64)
            fn0 = u0:7 sig0
        block0:
            v1 = stack_addr.i64 ss0
            v2 = iconst.i64 5
            store notrap v2, v1
            store notrap v2, v1+8
            store notrap v2, v1+16
            call fn0(v1)
            v5 = iadd v2, v2
            return v5
        }",
    );
    assert!(check(&a, &c, &facts, &cfg()).is_err());
}

#[test]
fn corpus_self_symbol_binds_to_its_func_id() {
    // A corpus dump names the function by symbol; its callees are
    // `u0:<FuncId>`. Only a call whose `names` entry is that symbol is a
    // self-call. (Replays used to assume id 0 and `tailrec` looped on calls
    // to whatever `u0:0` was: invalid IR on `jumpthread::round`'s closure.)
    let text = "; diffcheck-facts: nonnull= noalias= self=_RNvself
; diffcheck-nocap: fn0:0:16
; diffcheck-names: fn0:_RNvother,fn1:_RNvself
function %f(i64) -> i64 {
    sig0 = (i64) -> i64
    fn0 = u0:0 sig0
    fn1 = u0:9 sig0
block0(v0: i64):
    v1 = call fn0(v0)
    v2 = call fn1(v1)
    return v2
}";
    let f = parse(text);
    let mut facts = pliron_clif_opt::diffcheck::OwnedFacts::parse(text);
    facts.bind_self(&f);
    assert_eq!(facts.self_name.as_deref(), Some("u0:9"));
    assert_eq!(facts.self_symbol.as_deref(), Some("_RNvself"));
    assert_eq!(facts.stub_extent.get(&("u0:0".to_string(), 0)), Some(&16));
    // No self-call in the text: no id (not 0).
    let text = text.replace("fn1:_RNvself", "fn1:_RNvthird");
    let mut facts = pliron_clif_opt::diffcheck::OwnedFacts::parse(&text);
    facts.bind_self(&f);
    assert_eq!(facts.self_name, None);
}

// r[verify verify.diffcheck.inconclusive]
#[test]
fn uninit_slot_bytes_may_reshuffle() {
    // slotmerge folds an output slot onto a live one: bytes the original
    // left unwritten read back as the slot-mate's real data instead of
    // the interpreter's zero fill. Legal — those bytes were never
    // defined — so the differing lanes are excused, not a mismatch.
    let a = parse(
        "function %f() -> i64 {
            ss0 = explicit_slot 8, align = 8
            ss1 = explicit_slot 16, align = 8
        block0:
            v1 = stack_addr.i64 ss0
            v2 = stack_addr.i64 ss1
            v5 = iconst.i16 0x6261
            store v5, v2+6
            v8 = load.i8 v2
            v3 = iconst.i32 0x785c
            store v3, v1
            v6 = iconst.i16 0x30
            store v6, v1+4
            v4 = load.i64 v1
            return v4
        }",
    );
    // The merged body: ss0's accesses land on ss1, so the load's top two
    // bytes observe the table bytes (0x6162), not uninit.
    let b = parse(
        "function %f() -> i64 {
            ss1 = explicit_slot 16, align = 8
        block0:
            v2 = stack_addr.i64 ss1
            v5 = iconst.i16 0x6261
            store v5, v2+6
            v8 = load.i8 v2
            v3 = iconst.i32 0x785c
            store v3, v2
            v6 = iconst.i16 0x30
            store v6, v2+4
            v4 = load.i64 v2
            return v4
        }",
    );
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.inconclusive, 32, "{s:?}");

    // The same rewrite with a wrong *written* byte is still a miscompile:
    // determined bytes must survive any transform.
    let c = parse(
        "function %f() -> i64 {
            ss1 = explicit_slot 16, align = 8
        block0:
            v2 = stack_addr.i64 ss1
            v5 = iconst.i16 0x6261
            store v5, v2+6
            v8 = load.i8 v2
            v3 = iconst.i32 0x785d
            store v3, v2
            v6 = iconst.i16 0x30
            store v6, v2+4
            v4 = load.i64 v2
            return v4
        }",
    );
    assert!(check(&a, &c, &Facts::default(), &cfg()).is_err());
}

#[test]
fn noalias_param_memory_is_not_reachable_from_other_memory() {
    // `v1` is noalias, so a pointer loaded from `v0`'s memory can't point
    // into it: forwarding `*v1` across a call given that pointer is fine.
    let src = |reload: bool| {
        format!(
            "function %f(i64, i64) -> i64 {{
                sig0 = (i64)
                fn0 = %g sig0
            block0(v0: i64, v1: i64):
                v2 = load.i64 notrap v1
                v3 = load.i64 notrap v0
                call fn0(v3)
                {}
                v5 = iadd v2, v4
                return v5
            }}",
            if reload {
                "v4 = load.i64 notrap v1"
            } else {
                "v4 -> v2"
            }
        )
    };
    let (a, b) = (parse(&src(true)), parse(&src(false)));
    // The clobber needs the seeded pointer to land on `*v1` exactly: rare.
    let cfg = Config {
        trials: 2000,
        ..Config::default()
    };
    assert!(check(&a, &b, &Facts::default(), &cfg).is_err());
    let na: FxHashSet<Value> = [Value::from_u32(1)].into_iter().collect();
    let facts = Facts {
        noalias: Some(&na),
        ..Facts::default()
    };
    check(&a, &b, &facts, &cfg).unwrap();
}

/// A copy of a padded struct through a slot writes the padding (uninit,
/// zero by the interpreter's convention); storing the fields one by one
/// leaves the destination's padding alone. Both are right. The write
/// lists differ in which addresses they hold (a list holds the bytes that
/// ended up different from the seeded memory), and that alone used to be
/// reported: 7 functions of the dsa corpus, `ImportTable::hint_name`
/// among them, after slotmerge. A wrong field byte is still a mismatch.
#[test]
fn uninit_bytes_written_to_memory_are_not_pinned() {
    let a = parse(
        "function %f(i64, i16, i32) {
            ss0 = explicit_slot 8, align = 4
        block0(v0: i64, v1: i16, v2: i32):
            v3 = stack_addr.i64 ss0
            store v1, v3
            store v2, v3+4
            v4 = load.i64 v3
            store v4, v0
            return
        }",
    );
    let b = parse(
        "function %f(i64, i16, i32) {
        block0(v0: i64, v1: i16, v2: i32):
            store v1, v0
            store v2, v0+4
            return
        }",
    );
    check(&a, &b, &Facts::default(), &cfg()).unwrap();
    let c = parse(
        "function %f(i64, i16, i32) {
        block0(v0: i64, v1: i16, v2: i32):
            store v1, v0
            v3 = iconst.i32 1
            v4 = bxor v2, v3
            store v4, v0+4
            return
        }",
    );
    assert!(check(&a, &c, &Facts::default(), &cfg()).is_err());
}

/// `fadd` of two NaNs returns one operand's bits, so swapping the operands
/// changes the sign and payload of the sum. No language pins those, and
/// `norm` already forgives them in returned values; stored to memory they
/// are bytes and were compared exactly (`commute` on 6 float-heavy
/// functions of the dsa corpus). Arithmetic NaNs are canonical in both
/// runs now. `fneg` is exact on a NaN and must stay checked.
#[test]
fn arithmetic_nan_bits_in_memory_are_not_pinned() {
    let body = |sum: &str| {
        format!(
            "function %f(i64) {{
            block0(v0: i64):
                v1 = iconst.i32 0x7ffd_2cf6
                v2 = iconst.i32 0xffc0_0001
                v3 = bitcast.f32 v1
                v4 = bitcast.f32 v2
                {sum}
                store v5, v0
                return
            }}"
        )
    };
    let a = parse(&body("v5 = fadd v3, v4"));
    let b = parse(&body("v5 = fadd v4, v3"));
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.compared, 32, "{s:?}");
    let c = parse(&body("v5 = fneg v3"));
    let d = parse(&body("v5 = fabs v3"));
    assert!(check(&c, &d, &Facts::default(), &cfg()).is_err());
}

/// The same rule lane by lane: `slp` makes a scalar `fadd` a lane of a
/// vector one, and the two produce NaNs of different signs (rustfft's
/// `Butterfly32<f64>`, the one appbench-ext corpus mismatch: `+NaN`
/// stored before the step, `-NaN` after). A `-NaN` operand propagates
/// through a vector `fadd` with its sign, the scalar one is made
/// canonical: without lanes, the stores differ.
#[test]
fn arithmetic_nan_lanes_in_memory_are_not_pinned() {
    let head = "function %f(i64) {
            block0(v0: i64):
                v1 = iconst.i32 0xffc0_0001
                v2 = bitcast.f32 v1
                v3 = f32const 0.0";
    let a = parse(&format!(
        "{head}
                v4 = fadd v2, v3
                store v4, v0
                return
            }}"
    ));
    let b = parse(&format!(
        "{head}
                v5 = splat.f32x4 v2
                v6 = splat.f32x4 v3
                v7 = fadd v5, v6
                v4 = extractlane v7, 0
                store v4, v0
                return
            }}"
    ));
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap();
    assert_eq!(s.compared, 32, "{s:?}");
    // An exact lane op still is: `fneg` flips the sign.
    let c = parse(&format!(
        "{head}
                v5 = splat.f32x4 v2
                v7 = fneg v5
                v4 = extractlane v7, 0
                store v4, v0
                return
            }}"
    ));
    assert!(check(&a, &c, &Facts::default(), &cfg()).is_err());
}

/// Distinct stack slots are distinct objects: a write inside one never
/// changes another, however large the slot is. The sandbox gave every
/// slot one 4 KiB page, so the store at byte 4096 of the 8 KiB `ss1` hit
/// `ss2` in the original and the load came back as the argument instead
/// of 7. Once slotmerge had put `ss2`'s bytes on `ss0`, ahead of the
/// large slot, the rewritten function read the 7 it should: reported as
/// a mismatch (`robust::incircleadapt` in the dsa corpus: two
/// `[f64; 1152]` arrays, the rewritten function "trapping" in a bounds
/// check the original never reached).
#[test]
fn large_slot_does_not_overlap_its_neighbours() {
    let before = "function %f(i64) -> i64 {
            ss0 = explicit_slot 8
            ss1 = explicit_slot 8192
            ss2 = explicit_slot 8
        block0(v0: i64):
            v1 = iconst.i64 7
            v2 = stack_addr.i64 ss2
            store v1, v2
            v3 = stack_addr.i64 ss1
            store v0, v3+4096
            v4 = load.i64 v2
            return v4
        }";
    // What slotmerge leaves: `ss2` folded onto the dead `ss0`.
    let merged = |ret: &str| {
        format!(
            "function %f(i64) -> i64 {{
            ss0 = explicit_slot 8
            ss1 = explicit_slot 8192
            ss2 = explicit_slot 0
        block0(v0: i64):
            v1 = iconst.i64 7
            v2 = stack_addr.i64 ss0
            store v1, v2
            v3 = stack_addr.i64 ss1
            store v0, v3+4096
            v4 = load.i64 v2
            v5 = iconst.i64 1
            v6 = iadd v4, v5
            return {ret}
        }}"
        )
    };
    let (a, b) = (parse(before), parse(&merged("v4")));
    let s = check(&a, &b, &Facts::default(), &cfg()).unwrap_or_else(|m| panic!("{m}"));
    assert_eq!(s.compared, 32);
    // The same with the roles swapped: the layout is the pair's, not the
    // running function's.
    let s = check(&b, &a, &Facts::default(), &cfg()).unwrap_or_else(|m| panic!("{m}"));
    assert_eq!(s.compared, 32);
    // A wrong value out of the small slot is still a mismatch...
    assert!(check(&a, &parse(&merged("v6")), &Facts::default(), &cfg()).is_err());
    // ...and so is one out of the large slot's bytes past the first page.
    let big = |k: u32| {
        parse(&format!(
            "function %f(i64) -> i64 {{
            ss0 = explicit_slot 8192
            ss1 = explicit_slot 8
        block0(v0: i64):
            v1 = stack_addr.i64 ss0
            store v0, v1+4096
            v2 = iconst.i64 9
            v3 = stack_addr.i64 ss1
            store v2, v3
            v4 = load.i64 v1+4096
            v5 = iconst.i64 {k}
            v6 = iadd v4, v5
            return v6
        }}"
        ))
    };
    assert_eq!(check(&big(0), &big(0), &Facts::default(), &cfg()).unwrap().compared, 32);
    assert!(check(&big(0), &big(1), &Facts::default(), &cfg()).is_err());
    // The original alone must read back what it stored past the first
    // page, not the 9 stored to the next slot: against a function that
    // returns the argument.
    let ident = parse("function %f(i64) -> i64 { block0(v0: i64): return v0 }");
    let s = check(&big(0), &ident, &Facts::default(), &cfg()).unwrap_or_else(|m| panic!("{m}"));
    assert_eq!(s.compared, 32);
}

/// A call's out-slot behind a large slot is still found by the stub (it
/// maps an address back to its slot), and the fill stays inside it.
#[test]
fn stub_finds_slots_behind_a_large_one() {
    let f = |add: u32| {
        parse(&format!(
            "function %f() -> i64, i64 {{
            ss0 = explicit_slot 12288
            ss1 = explicit_slot 16
            ss2 = explicit_slot 8
            sig0 = (i64)
            fn0 = %g sig0
        block0:
            v0 = iconst.i64 3
            v1 = stack_addr.i64 ss2
            store v0, v1
            v2 = stack_addr.i64 ss1
            call fn0(v2)
            v3 = load.i64 v2+8
            v4 = load.i64 v1
            v5 = iconst.i64 {add}
            v6 = iadd v3, v5
            return v6, v4
        }}"
        ))
    };
    let s = check(&f(0), &f(0), &Facts::default(), &cfg()).unwrap_or_else(|m| panic!("{m}"));
    assert_eq!(s.compared, 32);
    // The fill of `ss1` reaches the caller's result (a zero there would
    // be the frame's fill, the stub having missed the slot), and `ss2`
    // keeps its 3.
    let konst = parse(
        "function %f() -> i64, i64 {
            ss0 = explicit_slot 12288
            ss1 = explicit_slot 16
            ss2 = explicit_slot 8
            sig0 = (i64)
            fn0 = %g sig0
        block0:
            v2 = stack_addr.i64 ss1
            call fn0(v2)
            v3 = iconst.i64 0
            v4 = iconst.i64 3
            return v3, v4
        }",
    );
    assert!(check(&f(0), &konst, &Facts::default(), &cfg()).is_err(), "the stub did not fill ss1");
    assert!(check(&f(0), &f(1), &Facts::default(), &cfg()).is_err());
}

/// The original branches on a frame word it never wrote and copies
/// another one to the caller's memory (an enum built by storing its tag,
/// then copied whole: `self.frontiter = None`). Neither word has a value
/// the program determines, so a rewrite may leave anything in the copied
/// bytes (slotmerge puts the slot on storage with stale contents). The
/// rerun under the other stack fill is how the checker finds such bytes;
/// here it follows the branch the zero fill skipped and loads through a
/// pointer made of fill bytes, which the interpreter reports as a panic
/// (`op with notrap flag should not trap`), not a trap. That rerun used
/// to "say nothing" and the report stood (`FlattenCompat::next` in the
/// dsa corpus, aarch64 `emit` in clcg).
#[test]
fn rerun_that_does_not_return_pins_nothing() {
    // `guard`: the test of the never-written word and the load behind it.
    let orig = |guard: bool| {
        parse(&format!(
            "function %f(i64) {{
            ss0 = explicit_slot 16
        block0(v0: i64):
            v1 = stack_addr.i64 ss0
            v2 = load.i64 v1
            v3 = load.i64 v1+8
            {}
        block1:
            v4 = iconst.i64 255
            v5 = band v2, v4
            v6 = iconst.i64 36
            v7 = ishl v5, v6
            v8 = load.i64 notrap v7
            jump block2
        block2:
            store v3, v0
            v9 = iconst.i64 7
            store v9, v0+8
            return
        }}",
            if guard { "brif v2, block1, block2" } else { "jump block2" }
        ))
    };
    // The rewritten function: other bytes where the never-written word
    // went, and `seven` at the word the program does determine.
    let after = |seven: u32| {
        parse(&format!(
            "function %f(i64) {{
        block0(v0: i64):
            v1 = iconst.i64 0x5555_5555_5555_5555
            store v1, v0
            v2 = iconst.i64 {seven}
            store v2, v0+8
            return
        }}"
        ))
    };
    let s = check(&orig(true), &after(7), &Facts::default(), &cfg()).unwrap_or_else(|m| panic!("{m}"));
    // Not a comparison either: the trials are inconclusive, with the reason.
    assert_eq!((s.compared, s.inconclusive), (0, 32));
    assert!(s.why.as_deref().is_some_and(|w| w.contains("other stack fill")), "{:?}", s.why);
    // Without the branch the rerun returns and says which bytes are
    // pinned: the copied word still is not, the 7 is.
    assert!(check(&orig(false), &after(7), &Facts::default(), &cfg()).is_ok());
    let m = check(&orig(false), &after(8), &Facts::default(), &cfg()).unwrap_err();
    assert!(m.to_string().contains("determined bytes differ"), "{m}");
    // And a function with no never-written byte in it is compared in
    // full, whatever its rewrite does.
    let init = parse(
        "function %f(i64) {
            ss0 = explicit_slot 16
        block0(v0: i64):
            v1 = stack_addr.i64 ss0
            v2 = iconst.i64 0
            store v2, v1
            store v2, v1+8
            v3 = load.i64 v1+8
            store v3, v0
            v9 = iconst.i64 7
            store v9, v0+8
            return
        }",
    );
    assert!(check(&init, &after(7), &Facts::default(), &cfg()).is_err());
}
