//! `PLIRON_PLACE_OPT_JMP`: in `PLIRON_PLACE_OPT`'s local-search cost model,
//! charge `freq[b] * COND_INST_COST` for missed fallthrough `jmp`s omitted by
//! the original taken-transfer-only cost.
//!
//! - `=1`: charges 1-successor blocks missing fallthrough.
//! - `=2`: charges both 1- and 2-distinct-successor blocks missing all
//!   successors (full parity with `layout_cost`, including `jcc` + `jmp`).
//!
//! For a simple top-tested loop `0 -> 1 -> (2, 3), 2 -> 1`, `[0, 1, 2, 3]` and
//! `[0, 2, 1, 3]` tie on taken-transfer mass when `0` is a 1-succ entry block,
//! leaving the backward `jmp` from `2` to `1`. Charging `COND_INST_COST` for
//! the missed fallthrough breaks the tie in favor of bottom-tested `[0, 2, 1, 3]`
//! whenever the backedge is hotter than loop entry.
//!
//! For a 2-succ guarded loop `0 -> (1, 3), 1 -> (2, 3), 2 -> 1` with a
//! short-trip/low-backedge ratio where `freq[0]` > `freq[2]` (e.g. cold
//! backedge), breaking `0`'s fallthrough into `1` forces `0` to emit
//! `jcc 1; jmp 3`. `=1` omits that `COND_INST_COST` on 2-succ block `0`,
//! while `=2` charges it and preserves `0`'s fallthrough.

use cranelift_codegen::pliron_place;
use std::process::Command;

fn top_tested_loop() -> (Vec<Vec<usize>>, Vec<bool>, Vec<bool>, Vec<Vec<bool>>) {
    // 0: entry -> 1
    // 1: header -> 2 (back-body, hot), 3 (exit)
    // 2: body/latch -> 1
    // 3: exit
    let succs = vec![
        vec![1],    // 0
        vec![2, 3], // 1
        vec![1],    // 2
        vec![],     // 3
    ];
    let n = succs.len();
    let cold = vec![false; n];
    let empty = vec![false; n];
    let unlikely = succs.iter().map(|s| vec![false; s.len()]).collect();
    (succs, cold, empty, unlikely)
}

fn two_succ_steal_graph() -> (Vec<Vec<usize>>, Vec<bool>, Vec<bool>, Vec<Vec<bool>>) {
    // 0 (1.0): 2-succ -> 1 (0.5), 2 (0.5)
    // 1 (0.5): 2-succ -> 3 (0.25), 4 (0.25)
    // 2 (0.5): 2-succ -> 5 (0.25), 6 (0.25)
    // 5 (0.25): 1-succ -> 3
    // 6 (0.25): 1-succ -> 4  (defers merge 4 after 6 via PLACE_MERGE=5!)
    //
    // Chain-walk order (PLACE_MERGE=5 defers both 3 and 4):
    //   [0, 1, 2, 5, 3, 6, 4], where next[1] = 2 misses BOTH successors of
    //   2-succ block 1 (emitting `jcc + jmp` at freq 0.5) while 1-succ block
    //   5 falls through to 3 (saving `jmp` at freq 0.25).
    // Moving 3 behind 1 gives [0, 1, 3, 2, 5, 6, 4]:
    //   taken-transfer delta: -0.25 (1->3) + 0.25 (5->3) = 0 (tie!).
    //   =0: ties, leaves [0, 1, 2, 5, 3, 6, 4] (1 misses both 3 and 4).
    //   =1: sees +0.25*COND penalty on 5, omits -0.5*COND saving on 1 -> leaves broken!
    //   =2: charges -0.5*COND saving on 2-succ 1 (> +0.25*COND on 5) -> repairs to [0, 1, 3, 2, 5, 6, 4]!
    let succs = vec![
        vec![1, 2], // 0
        vec![3, 4], // 1
        vec![5, 6], // 2
        vec![],     // 3
        vec![],     // 4
        vec![3],    // 5
        vec![4],    // 6
    ];
    let n = succs.len();
    let cold = vec![false; n];
    let empty = vec![false; n];
    let unlikely = succs.iter().map(|s| vec![false; s.len()]).collect();
    (succs, cold, empty, unlikely)
}

const CHILD: &str = "place_opt_jmp_child_hidden";

fn run_child(opt_jmp: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--ignored", "--exact", CHILD, "--nocapture"])
        .env("PLIRON_PLACE_ROT", "0")
        .env("PLIRON_PLACE_OPT", "1")
        .env("PLIRON_PLACE_OPT_JMP", opt_jmp)
        .output()
        .expect("spawn child test");
    assert!(
        out.status.success(),
        "child failed for PLIRON_PLACE_OPT_JMP={opt_jmp}:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn parse_ord(stdout: &str, key: &str) -> Vec<usize> {
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or_else(|| panic!("missing {key} in:\n{stdout}"));
    line.trim()
        .trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect()
}

#[test]
#[ignore]
fn place_opt_jmp_child_hidden() {
    let (succs, cold, empty, unlikely) = top_tested_loop();
    let (order, _) = pliron_place(0, &succs, &cold, &empty, &unlikely).unwrap();
    println!("ORD={order:?}");

    let (s2, c2, e2, u2) = two_succ_steal_graph();
    let (o2, _) = pliron_place(0, &s2, &c2, &e2, &u2).unwrap();
    println!("TWO={o2:?}");
}

#[test]
fn place_opt_jmp_rotates_top_tested_loop() {
    let on0 = run_child("0");
    let off = parse_ord(&on0, "ORD=");
    assert_eq!(
        off,
        vec![0, 1, 2, 3],
        "expected PLIRON_PLACE_OPT_JMP=0 to leave top-tested [0, 1, 2, 3] with backward jmp: {off:?}"
    );

    let on1 = run_child("1");
    let ord1 = parse_ord(&on1, "ORD=");
    assert_eq!(
        ord1,
        vec![0, 2, 1, 3],
        "expected PLIRON_PLACE_OPT_JMP=1 to rotate loop to bottom-tested [0, 2, 1, 3]: {ord1:?}"
    );

    let on2 = run_child("2");
    let ord2 = parse_ord(&on2, "ORD=");
    assert_eq!(
        ord2,
        vec![0, 2, 1, 3],
        "expected PLIRON_PLACE_OPT_JMP=2 to rotate loop to bottom-tested [0, 2, 1, 3]: {ord2:?}"
    );

    // 2-succ fallthrough repair: =0 and =1 leave 2-succ block 1 missing both
    // successors (3 and 4, emitting `jcc + jmp` at freq 0.5) while 1-succ 5
    // falls through to 3 (freq 0.25); =2 charges 1's extra `jmp` and moves 3
    // right behind 1.
    let two0 = parse_ord(&on0, "TWO=");
    let two1 = parse_ord(&on1, "TWO=");
    let two2 = parse_ord(&on2, "TWO=");
    let p1 = |o: &[usize]| o.iter().position(|&x| x == 1).unwrap();
    assert_ne!(
        two0.get(p1(&two0) + 1).copied(),
        Some(3),
        "expected PLIRON_PLACE_OPT_JMP=0 to leave 2-succ block 1 missing both arms: {two0:?}"
    );
    assert_ne!(
        two1.get(p1(&two1) + 1).copied(),
        Some(3),
        "expected PLIRON_PLACE_OPT_JMP=1 to leave 2-succ block 1 missing both arms: {two1:?}"
    );
    assert_eq!(
        two2.get(p1(&two2) + 1).copied(),
        Some(3),
        "expected PLIRON_PLACE_OPT_JMP=2 to repair 2-succ block 1's fallthrough to 3: {two2:?}"
    );
}
