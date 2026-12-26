//! `PLIRON_IVCMP_PEEL=1`: peel one constant `iadd` from `icmp eq|ne (iadd (iadd p, base), c), end`
//! or `icmp eq|ne (iadd (iadd p, c), base), end` (`ivptr::run_index` leaves this
//! shape in `from_iter`'s `to_ascii_lowercase` loop). Reuses an existing `p + c`
//! step in the block when present; otherwise folds `- c` into the preheader bound.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Function, InstructionData, Opcode, ValueDef};
use pliron_clif_opt::diffcheck::{check, Config, Facts};
use std::process::Command;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn run(f: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(f);
    let dt = DominatorTree::with_function(f, &cfg);
    let mut la = cranelift_codegen::loop_analysis::LoopAnalysis::new();
    la.compute(f, &cfg, &dt);
    pliron_clif_opt::ivcmp::run(f, &dt, &la)
}

fn icmp_uses_nested_add(f: &Function) -> bool {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b)).any(|i| {
        let InstructionData::IntCompare { args, .. } = f.dfg.insts[i] else {
            return false;
        };
        args.iter().any(|&a| {
            let a = f.dfg.resolve_aliases(a);
            matches!(f.dfg.value_def(a), ValueDef::Result(d, _)
                if matches!(f.dfg.insts[d], InstructionData::Binary { opcode: Opcode::Iadd, .. }))
        })
    })
}

#[test]
fn ivcmp_peel_reuses_step_and_matches_interpreter() {
    if let Ok(mode) = std::env::var("PLIRON_IVCMP_PEEL_CHILD") {
        // Case 1: `s = (src + i) + 1`, with `i' = i + 1` already in the block.
        let src_case1 = "
function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3)
block1(v4: i64):
    v5 = iadd v0, v4
    v6 = iconst.i64 1
    v7 = iadd v4, v6
    v8 = iadd v5, v6
    v9 = icmp ne v8, v1
    brif v9, block1(v7), block2(v7)
block2(v10: i64):
    return v10
}";
        // Case 2: `s = (i + 1) + src`, no existing `i + 1` before compare.
        let src_case2 = "
function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3)
block1(v4: i64):
    v6 = iconst.i64 1
    v7 = iadd v4, v6
    v8 = iadd v7, v0
    v9 = icmp ne v8, v1
    brif v9, block1(v7), block2(v4)
block2(v10: i64):
    return v10
}";
        // Case 3: no existing `i + 1` in the block — folds `- 1` into preheader bound.
        let src_case3 = "
function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v3)
block1(v4: i64):
    v5 = iadd v0, v4
    v6 = iconst.i64 1
    v8 = iadd v5, v6
    v9 = icmp ne v8, v1
    v7 = iadd v4, v6
    brif v9, block1(v7), block2(v4)
block2(v10: i64):
    return v10
}";
        for (idx, src) in [src_case1, src_case2, src_case3].into_iter().enumerate() {
            let before = parse(src);
            let mut after = before.clone();
            let n = run(&mut after);
            if mode == "1" {
                assert_eq!(n, 1, "case {idx} should rewrite:\n{}", after.display());
                check(&before, &after, &Facts::default(), &Config::default())
                    .unwrap_or_else(|e| panic!("case {idx}: {e}\n{}", after.display()));
                if idx == 2 {
                    assert!(
                        !icmp_uses_nested_add(&after),
                        "case 2 should compare param directly:\n{}",
                        after.display()
                    );
                }
            } else {
                assert_eq!(n, 0, "case {idx} should not rewrite when off");
            }
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    for val in ["0", "1"] {
        let out = Command::new(&exe)
            .arg("--exact")
            .arg("ivcmp_peel_reuses_step_and_matches_interpreter")
            .env("PLIRON_IVCMP_PEEL_CHILD", val)
            .env("PLIRON_IVCMP_PEEL", val)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "val={val} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
