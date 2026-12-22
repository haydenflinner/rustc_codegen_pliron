//! Regression test for `serde_json-1.0.154` `test_effectively_string_keys`
//! SIGSEGV (`tests/clif/serde_json_deadconst_xzrfold.clif`).
//!
//! Root cause: in `VCode::emit`'s `mirror_dead` (`PLIRON_EMITCSE`), a spill
//! store `r -> s` into `dead_slots` (never emitted) still populated
//! `mirror[r] = s`. When `PLIRON_XZRFOLD` squashed an intervening zero def of
//! `r` and rewrote its spill to `xzr -> other_slot`, `mirror[r] == s`
//! survived to a later rematerialized reload `s -> r` (`mov x0, sp`), causing
//! `mirror_dead` to drop the reload even though `PLIRON_DEADCONST` had already
//! squashed the original `mov x0, sp` def.
//!
//! Verified end-to-end on `serde_json-1.0.154` (`harness/crates.py --tier 2
//! --only serde_json`): pre-fix release SIGSEGV'd (`164/0`); pre-fix release
//! with `PLIRON_EMITCSE=0` passed (`241/0`); post-fix debug passed (`241/0`).

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

const REPRO: &str = include_str!("../../tests/clif/serde_json_deadconst_xzrfold.clif");

const MOV_X0_SP: u32 = 0x9100_03e0; // add x0, sp, #0
const MOV_X8_X0: u32 = 0xaa00_03e8; // orr x8, xzr, x0

fn is_str_xzr_sp(w: u32) -> bool {
    (w & 0xffc0_03ff) == 0xf900_03ff
}

fn branch_target(i: usize, w: u32, len: usize) -> Option<usize> {
    if (w & 0xfc00_0000) != 0x1400_0000 {
        return None;
    }
    let off = (((w & 0x03ff_ffff) as i32) << 6) >> 6;
    let tgt = i as isize + off as isize;
    (tgt >= 0 && (tgt as usize) < len).then_some(tgt as usize)
}

#[test]
fn serde_json_dead_slot_remat_reload_not_dropped() {
    // The repro's spill/remat shape comes from the allocation before
    // `PLIRON_RA2_MOVEHINT` (default 2 since 2026-12-22), which gives the
    // value `x0` directly and leaves no `str xzr` / reload pair to check:
    // pin it off so the test keeps exercising the `mirror_dead` fix. The
    // knob is read once per process (this binary's only test).
    // `PLIRON_ARGREMAT` likewise rebuilds the `mov x0, sp` at the call
    // instead of spilling it: pinned off too.
    unsafe { std::env::set_var("PLIRON_RA2_MOVEHINT", "0") };
    unsafe { std::env::set_var("PLIRON_ARGREMAT", "0") };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("is_pic", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(REPRO).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let words: Vec<u32> = ctx
        .compiled_code()
        .unwrap()
        .code_buffer()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();

    let mut checked = false;
    for i in 0..words.len() {
        // Under `PLIRON_PLACE_OPT=0`, `block21` falls straight through into
        // `block40` (`mov x8, x0`); under `PLIRON_PLACE_OPT=1` (default since
        // 2026-12-20), `block21` ends with `b block40`.
        let enters_block40 = words[i] == MOV_X8_X0
            || branch_target(i, words[i], words.len()).is_some_and(|t| words[t] == MOV_X8_X0);
        if enters_block40 {
            let start = i.saturating_sub(6);
            let win = &words[start..i];
            if let Some(rel_xzr) = win.iter().rposition(|&w| is_str_xzr_sp(w)) {
                checked = true;
                assert!(
                    win[rel_xzr + 1..].contains(&MOV_X0_SP),
                    "missing `mov x0, sp` between `str xzr, [sp, #...]` and `block40` entry at {:#x}: {:08x?}",
                    i * 4,
                    win
                );
            }
        }
    }
    assert!(
        checked,
        "expected `str xzr, [sp, #...]; ...; (mov x8, x0 | b block40)` (block21 -> block40) in repro"
    );
}
