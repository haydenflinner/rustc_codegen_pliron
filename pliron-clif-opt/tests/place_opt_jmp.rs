//! `PLIRON_PLACE_OPT_JMP`: in `PLIRON_PLACE_OPT`'s local-search cost model,
//! charge `freq[b] * COND_INST_COST` for a single-successor block that does not
//! fall through to its target (the unconditional `jmp` omitted by the original
//! taken-transfer-only cost).
//!
//! For a simple top-tested loop `0 -> 1 -> (2, 3), 2 -> 1`, `[0, 1, 2, 3]` and
//! `[0, 2, 1, 3]` tie on taken-transfer mass when `0` is a 1-succ entry block,
//! leaving the backward `jmp` from `2` to `1`. Charging `COND_INST_COST` for
//! the missed fallthrough breaks the tie in favor of bottom-tested `[0, 2, 1, 3]`
//! whenever the backedge is hotter than loop entry.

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

const CHILD: &str = "place_opt_jmp_child_hidden";

fn run_child(opt_jmp: &str) -> Vec<usize> {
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
    let stdout = String::from_utf8(out.stdout).unwrap();
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("ORD="))
        .unwrap_or_else(|| panic!("missing ORD= in:\n{stdout}"));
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
}

#[test]
fn place_opt_jmp_rotates_top_tested_loop() {
    let off = run_child("0");
    assert_eq!(
        off,
        vec![0, 1, 2, 3],
        "expected PLIRON_PLACE_OPT_JMP=0 to leave top-tested [0, 1, 2, 3] with backward jmp: {off:?}"
    );

    let on = run_child("1");
    assert_eq!(
        on,
        vec![0, 2, 1, 3],
        "expected PLIRON_PLACE_OPT_JMP=1 to rotate loop to bottom-tested [0, 2, 1, 3]: {on:?}"
    );
}
