//! `PLIRON_PLACE_MERGE` (default on = `5`, `=0` off): multi-exit / switch
//! merge deferral + hottest-arm fallthrough swap in `placement.rs`.
//!
//! When a merge block `M` has unplaced non-back-edge predecessors whose sum
//! exceeds `tail -> M` or whose largest peer is at least `0.25 * w`, defer
//! `M` so its sibling arms are emitted contiguously right before `M` and jump
//! forward instead of getting stranded after `M` with backward jumps; then
//! swap the hottest single-successor arm in the contiguous run right before
//! `M` so it keeps the fallthrough slot. An asymmetric `if/else` (e.g. 89/11
//! via `unlikely`) stays un-deferred so the hot arm still falls through to `M`.

use cranelift_codegen::pliron_place;
use std::process::Command;

fn multi_exit_graph() -> (Vec<Vec<usize>>, Vec<bool>, Vec<bool>, Vec<Vec<bool>>) {
    let succs = vec![
        vec![1],       // 0
        vec![2, 3],    // 1
        vec![4, 9],    // 2 -> 4 (0.25), 9 (0.25)
        vec![6, 7],    // 3 -> 6 (0.25), 7 (0.25)
        vec![8],       // 4 -> 8 (0.375)
        vec![8],       // 5 -> 8 (0.125)
        vec![8],       // 6 -> 8 (0.25)
        vec![8],       // 7 -> 8 (0.25)
        vec![10],      // 8: merge
        vec![4, 5],    // 9 -> 4 (0.125), 5 (0.125)
        vec![],        // 10: exit
    ];
    let n = succs.len();
    let cold = vec![false; n];
    let empty = vec![false; n];
    let unlikely = succs.iter().map(|s| vec![false; s.len()]).collect();
    (succs, cold, empty, unlikely)
}

fn asymmetric_diamond() -> (Vec<Vec<usize>>, Vec<bool>, Vec<bool>, Vec<Vec<bool>>) {
    // 0 -> 1 (hot, 0.89), 2 (unlikely, 0.11); both -> 3 -> 4.
    let succs = vec![
        vec![1, 2], // 0
        vec![3],    // 1 (0.89)
        vec![3],    // 2 (0.11)
        vec![4],    // 3: merge
        vec![],     // 4: exit
    ];
    let cold = vec![false; 5];
    let empty = vec![false; 5];
    let unlikely = vec![vec![false, true], vec![false], vec![false], vec![false], vec![]];
    (succs, cold, empty, unlikely)
}

const CHILD: &str = "place_merge_child_hidden";

fn run_child(mode: Option<&str>) -> String {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["--ignored", "--exact", CHILD, "--nocapture"]);
    match mode {
        Some(m) => {
            cmd.env("PLIRON_PLACE_MERGE", m);
        }
        None => {
            cmd.env_remove("PLIRON_PLACE_MERGE");
        }
    }
    let out = cmd.output().expect("spawn child test");
    assert!(
        out.status.success(),
        "child failed for mode={mode:?}:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
#[ignore]
fn place_merge_child_hidden() {
    let (succs, cold, empty, unlikely) = multi_exit_graph();
    let (order, _) = pliron_place(0, &succs, &cold, &empty, &unlikely).unwrap();
    println!("MULTI={order:?}");

    let (succs2, cold2, empty2, unlikely2) = asymmetric_diamond();
    let (order2, _) = pliron_place(0, &succs2, &cold2, &empty2, &unlikely2).unwrap();
    println!("ASYM={order2:?}");
}

fn parse_vec(out: &str, key: &str) -> Vec<usize> {
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or_else(|| panic!("missing {key} in:\n{out}"));
    line.trim()
        .trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect()
}

#[test]
fn place_merge_defers_multi_exit_and_preserves_hot_diamond() {
    // Baseline (off): strands at least one arm after merge 8.
    let off = run_child(Some("0"));
    let ord0 = parse_vec(&off, "MULTI=");
    let pos0 = |b: usize| ord0.iter().position(|&x| x == b).unwrap();
    assert!(
        [4usize, 5, 6, 7].iter().any(|&a| pos0(a) > pos0(8)),
        "expected PLIRON_PLACE_MERGE=0 to strand an arm after b8: {ord0:?}"
    );

    // Default (5): all arms precede merge 8, hottest in the contiguous run
    // immediately before b8 (b6 or b7 at freq 0.25, not b5 at 0.125) gets the
    // fallthrough slot, and an 89/11 asymmetric diamond still keeps hot b1
    // falling through into merge b3.
    let on = run_child(None);
    let ord5 = parse_vec(&on, "MULTI=");
    let pos5 = |b: usize| ord5.iter().position(|&x| x == b).unwrap();
    let p_merge = pos5(8);
    for a in [4usize, 5, 6, 7] {
        assert!(
            pos5(a) < p_merge,
            "arm b{a} (pos {}) placed after merge b8 (pos {p_merge}): {ord5:?}",
            pos5(a)
        );
    }
    assert!(
        matches!(ord5[p_merge - 1], 6 | 7),
        "expected a 0.25-weight arm right before b8, got b{}: {ord5:?}",
        ord5[p_merge - 1]
    );

    let asym5 = parse_vec(&on, "ASYM=");
    assert_eq!(
        asym5,
        vec![0, 1, 3, 4, 2],
        "expected 89/11 diamond to keep hot arm b1 falling through to b3: {asym5:?}"
    );
}
