//! x86-64 deferred jump tables use signed table-relative 32-bit entries:
//! the dispatch is the same four instructions as the stock inline form
//! (`lea; movslq; add; jmp`) while the table itself is emitted after all
//! code. This runs every arm and checks that the legacy narrow form's
//! padding/second-base `lea` did not return.

// r[verify clif.vendor.jt]
#![cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]

mod jtcommon;
use jtcommon::*;

fn lea_rip(b: &[u8], i: usize) -> Option<(usize, usize)> {
    if i + 7 > b.len() || b[i] & 0xf8 != 0x48 || b[i + 1] != 0x8d || b[i + 2] & 0xc7 != 0x05 {
        return None;
    }
    let d = i32::from_le_bytes(b[i + 3..i + 7].try_into().unwrap());
    Some((i + 7, (i as i64 + 7 + d as i64) as usize))
}

/// Length of a `movslq (base,index,4), r64` starting at `i`.
fn movslq_len(b: &[u8], i: usize) -> Option<usize> {
    let rex = usize::from(b[i] & 0xf8 == 0x48);
    let j = i + rex;
    if rex == 0 || b.get(j) != Some(&0x63) {
        return None;
    }
    let modrm = *b.get(j + 1)?;
    if modrm & 7 != 4 {
        return None; // the indexed amode always has a SIB byte
    }
    let disp = match modrm >> 6 {
        0 => 0,
        1 => 1,
        2 => 4,
        _ => return None,
    };
    Some(rex + 2 + 1 + disp)
}

#[test]
fn deferred_signed_table32_runs_without_narrow_dispatch_overhead() {
    narrow_on();
    // SAFETY: this is the only test in the binary and it sets the value
    // before compiling.
    unsafe { std::env::set_var("PLIRON_JT_X64_NARROW", "0") };
    let src = "function %f(i32, i64) -> i64 {
block0(v0: i32, v1: i64):
    br_table v0, block1, [block2, block3, block1, block4]
block1:
    v1012 = iconst.i64 -1
    v2 = iadd v1, v1012
    return v2
block2:
    v1013 = iconst.i64 2
    v3 = iadd v1, v1013
    return v3
block3:
    v1014 = iconst.i64 3
    v4 = iadd v1, v1014
    return v4
block4:
    v1015 = iconst.i64 4
    v5 = iadd v1, v1015
    return v5
}
";
    let code = compile(src);
    let b = &code.bytes;
    let mut found = None;
    for i in 0..b.len().saturating_sub(16) {
        let Some((load, table)) = lea_rip(b, i) else {
            continue;
        };
        let Some(len) = movslq_len(b, load) else {
            continue;
        };
        found = Some((i, load, table, len));
        break;
    }
    let (dispatch, load, table, load_len) = found.expect("no lea+movslq dispatch");
    assert!(
        table > dispatch + 20,
        "table stayed inline: dispatch={dispatch:#x} table={table:#x}"
    );
    assert!(
        !b[load..load + load_len].contains(&0x90),
        "entry load contains width-reservation padding"
    );
    assert_ne!(b[load + load_len], 0x90, "width-reservation NOP after load");
    assert!(
        lea_rip(b, load + load_len).is_none(),
        "legacy narrow format's second base lea is present"
    );
    assert_eq!((b.len() - table) % 4, 0, "unaligned/trailing table bytes");
    let n = (b.len() - table) / 4;
    assert_eq!(n, 5, "four arms plus the default slot");
    let entries: Vec<i32> = (0..n)
        .map(|k| i32::from_le_bytes(b[table + 4 * k..table + 4 * k + 4].try_into().unwrap()))
        .collect();
    assert!(
        entries.iter().any(|&e| e < 0),
        "targets should precede the deferred table"
    );
    for &e in &entries {
        let target = (table as i64 + e as i64) as usize;
        assert!(
            target < b.len(),
            "entry target outside function: {entries:#x?}"
        );
    }

    let f: extern "C" fn(i32, i64) -> i64 = unsafe { std::mem::transmute(code.entry()) };
    for (i, want) in [(0, 12), (1, 13), (2, 9), (3, 14), (4, 9), (100, 9)] {
        assert_eq!(f(i, 10), want, "index {i}");
    }
}
