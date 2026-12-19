//! `PLIRON_PLACE_ROT=1`: loops with an empty (jump-only) header block skipped
//! at emit time must still get fallthrough credit in `layout_cost` so the
//! body rotates ahead of the latch/test block.

use cranelift_codegen::pliron_place;
use std::process::Command;

fn empty_header_loop() -> (Vec<Vec<usize>>, Vec<bool>, Vec<bool>, Vec<Vec<bool>>) {
    // 0 -> 1(empty header) -> 2(loop test: stay 3 or exit 4)
    // 3(body) -> 1(empty header)
    // 4(exit)
    let succs = vec![
        vec![1],    // 0: entry
        vec![2],    // 1: empty header
        vec![3, 4], // 2: test (stay -> 3, exit -> 4)
        vec![1],    // 3: body -> empty header
        vec![],     // 4: exit
    ];
    let n = succs.len();
    let cold = vec![false; n];
    let empty = vec![false, true, false, false, false];
    let unlikely = succs.iter().map(|s| vec![false; s.len()]).collect();
    (succs, cold, empty, unlikely)
}

#[test]
fn place_rot_rotates_empty_header_loop() {
    if std::env::var("PLIRON_PLACE_ROT").as_deref() != Ok("1") {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "place_rot_rotates_empty_header_loop",
                "--nocapture",
            ])
            .env("PLIRON_PLACE_ROT", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }

    let (succs, cold, empty, unlikely) = empty_header_loop();
    let (order, _) = pliron_place(0, &succs, &cold, &empty, &unlikely).unwrap();
    let emitted: Vec<usize> = order.into_iter().filter(|&b| !empty[b]).collect();
    let p2 = emitted.iter().position(|&b| b == 2).unwrap();
    let p3 = emitted.iter().position(|&b| b == 3).unwrap();
    assert!(
        p3 < p2,
        "expected body (3) rotated before test (2) with empty header (1); emitted={emitted:?}"
    );
}
