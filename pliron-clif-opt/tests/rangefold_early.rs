//! `char::is_alphabetic`'s `'a'..='z' | 'A'..='Z'` as lowering leaves it
//! (bench kernel `chars_alpha`,
//! `docs/history/2026-12-21-chars-alpha-attrib.md`): a four-branch chain
//! with one hit edge and one miss edge. `rangefold` merges it into the
//! case-folded `(c | 32) - 97 u< 26`. In the real loop `ifconv2` turns the
//! second interval into a `select` (its hit edge feeds the count's join),
//! after which the late round no longer merges the pair: this is the shape
//! `PLIRON_RANGEFOLD_EARLY` folds ahead of `ifconv2`.

use cranelift_codegen::ir::{Function, InstructionData, Opcode};
use cranelift_codegen::settings;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::rangefold;

/// The loop body of `s.chars().filter(|c| c.is_alphabetic()).count()`
/// after lowering: `v0` is the decoded char, `v1` the running count. The
/// call to `unicode::Alphabetic` is replaced by a pure stand-in so the
/// function can be interpreted.
const ALPHA: &str = r#"
function %alpha(i32, i64) -> i64 {
block0(v0: i32, v1: i64):
    v101 = iconst.i32 97
    v2 = icmp uge v0, v101
    brif v2, block1, block2

block1:
    v102 = iconst.i32 123
    v3 = icmp ult v0, v102
    brif v3, block5, block2

block2:
    v103 = iconst.i32 65
    v4 = icmp uge v0, v103
    brif v4, block3, block4

block3:
    v104 = iconst.i32 91
    v5 = icmp ult v0, v104
    brif v5, block5, block4

block4:
    v105 = iconst.i32 170
    v6 = icmp ult v0, v105
    brif v6, block7, block8

block7:
    v7 = iconst.i8 0
    jump block6(v7)

block8:
    v106 = iconst.i32 1
    v8 = band v0, v106
    v9 = ireduce.i8 v8
    jump block6(v9)

block5:
    v10 = iconst.i8 1
    jump block6(v10)

block6(v11: i8):
    v12 = uextend.i64 v11
    v13 = iadd v1, v12
    return v13
}
"#;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn verify(f: &Function) {
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

/// Branches, in blocks reachable from the entry, that test one of the
/// four interval bounds.
fn bound_tests(f: &Function) -> usize {
    let mut g = f.clone();
    pliron_clif_opt::jumpthread::remove_unreachable_blocks(&mut g);
    let mut n = 0;
    for b in g.layout.blocks() {
        let Some(t) = g.layout.last_inst(b) else { continue };
        let InstructionData::Brif { arg, .. } = g.dfg.insts[t] else { continue };
        let Some(c) = g.dfg.value_def(arg).inst() else { continue };
        if let InstructionData::IntCompare { opcode: Opcode::Icmp, args, .. } = g.dfg.insts[c] {
            let k = g.dfg.value_def(args[1]).inst().and_then(|d| match g.dfg.insts[d] {
                InstructionData::UnaryImm { imm, .. } => Some(imm.bits()),
                _ => None,
            });
            if matches!(k, Some(97 | 123 | 65 | 91)) {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn rangefold_merges_the_letter_chain() {
    let before = parse(ALPHA);
    let mut f = before.clone();
    assert!(rangefold::run(&mut f) > 0, "{}", f.display());
    verify(&f);
    assert_eq!(bound_tests(&f), 0, "{}", f.display());
    let cfg = Config { trials: 512, ..Config::default() };
    let s = check(&before, &f, &Facts::default(), &cfg).unwrap_or_else(|m| panic!("{m}\n{}", f.display()));
    assert!(s.compared >= 256, "{} compared ({:?})", s.compared, s.why);
}

/// `char::is_whitespace`'s `' ' | '\t'..='\r'`: one interval and one
/// equality, no pair to merge. The early round leaves it as it is, for
/// `bittab` to turn into a bit test (as offset tests it cost tokenize 15%
/// more instructions).
const SPACE: &str = r#"
function %space(i32, i64) -> i64 {
block0(v0: i32, v1: i64):
    v101 = iconst.i32 32
    v2 = icmp eq v0, v101
    brif v2, block5, block1

block1:
    v102 = iconst.i32 9
    v3 = icmp uge v0, v102
    brif v3, block2, block4

block2:
    v103 = iconst.i32 14
    v4 = icmp ult v0, v103
    brif v4, block5, block4

block4:
    v104 = iconst.i32 128
    v5 = icmp ult v0, v104
    brif v5, block7, block5

block7:
    v7 = iconst.i8 0
    jump block6(v7)

block5:
    v10 = iconst.i8 1
    jump block6(v10)

block6(v11: i8):
    v12 = uextend.i64 v11
    v13 = iadd v1, v12
    return v13
}
"#;

#[test]
fn early_round_takes_the_letter_pair() {
    let before = parse(ALPHA);
    let mut f = before.clone();
    assert!(rangefold::run_early(&mut f) > 0, "{}", f.display());
    verify(&f);
    assert_eq!(bound_tests(&f), 0, "{}", f.display());
}

#[test]
fn early_round_leaves_a_lone_interval() {
    let before = parse(SPACE);
    let mut f = before.clone();
    assert_eq!(rangefold::run_early(&mut f), 0);
    assert_eq!(f.display().to_string(), before.display().to_string());
    // The late round still takes it.
    assert!(rangefold::run(&mut f) > 0, "{}", f.display());
}
