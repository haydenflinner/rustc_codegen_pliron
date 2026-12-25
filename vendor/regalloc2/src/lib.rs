/*
 * The following license applies to this file, which derives many
 * details (register and constraint definitions, for example) from the
 * files `BacktrackingAllocator.h`, `BacktrackingAllocator.cpp`,
 * `LIR.h`, and possibly definitions in other related files in
 * `js/src/jit/`:
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/.
 */

#![allow(dead_code)]
#![allow(clippy::all)]
#![no_std]

// PLIRON: also under `std`, for the runtime `PLIRON_RA2_*` knobs.
#[cfg(any(feature = "fuzzing", feature = "std"))]
extern crate std;

extern crate alloc;

// Even when trace logging is disabled, the trace macro has a significant
// performance cost so we disable it in release builds.
macro_rules! trace {
    ($($tt:tt)*) => {
        if cfg!(feature = "trace-log") {
            ::log::trace!($($tt)*);
        }
    };
}

// PLIRON: `explain!` prints allocation decisions (splits, evictions,
// minimal-bundle fallbacks) for the function being allocated on this
// thread when `set_explain(true)` was called for it (Cranelift sets it
// from `PLIRON_RA_EXPLAIN=<symbol substring>`).
#[cfg(feature = "std")]
std::thread_local! {
    static EXPLAIN: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// PLIRON: turn allocation-decision logging on or off for this thread.
pub fn set_explain(on: bool) {
    #[cfg(feature = "std")]
    EXPLAIN.with(|e| e.set(on));
    #[cfg(not(feature = "std"))]
    let _ = on;
}

/// PLIRON: is allocation-decision logging on for this thread?
pub fn explain_on() -> bool {
    #[cfg(feature = "std")]
    return EXPLAIN.with(|e| e.get());
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: `PLIRON_RA2_FREQSPLIT=1` (opt-in): move a split to the
/// cheapest block boundary before the conflict (see `process_bundle`).
pub(crate) fn freqsplit_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_FREQSPLIT").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: `PLIRON_RA2_USESPLIT` (default on since 2026-11-18; `=0` off):
/// before falling back to minimal bundles at `MAX_SPLITS`, cut the
/// bundle at its largest use-free gap so dense use clusters stay
/// non-minimal (LLVM local / use-cluster split). Single-block only
/// unless `USESPLIT_MULTIBLOCK=1`. Gap floor 128. blake3
/// `compress_in_place` −154k non-nop; blind-sig −41k at GAP=128
/// (GAP=8 cost blind-sig +47k).
/// PLIRON: `PLIRON_RA2_MAXSPLITS=<n>` (default 4 since 2026-11-20;
/// upstream's `MAX_SPLITS_PER_SPILLSET` is 2): how many times one value's
/// bundles split before the minimal-bundle fallback (a reload at every use).
pub(crate) fn max_splits() -> u8 {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_MAXSPLITS").ok().and_then(|v| v.parse().ok()).unwrap_or(4)
        })
    }
    #[cfg(not(feature = "std"))]
    4
}

pub(crate) fn usesplit_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_USESPLIT").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// PLIRON: `PLIRON_RA2_USESPLIT_GAP` (default 128): minimum instruction
/// gap between uses for a use-cluster split.
pub(crate) fn usesplit_min_gap() -> usize {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_USESPLIT_GAP")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n >= 2)
                .unwrap_or(128)
        })
    }
    #[cfg(not(feature = "std"))]
    128
}

/// PLIRON: `PLIRON_RA2_USESPLIT_MULTIBLOCK=1` — allow use-cluster splits
/// across block boundaries (default off: single-block bundles only).
pub(crate) fn usesplit_multiblock() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_USESPLIT_MULTIBLOCK").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON `PLIRON_RA2_MINCLUS` (opt-in): in the minimal-bundle fallback,
/// consecutive register-uses of one vreg in one block within
/// `PLIRON_RA2_MINCLUS_SPAN` instructions form one bundle covering first
/// to last use, so a single reload serves the cluster when a register
/// stays free across it (LLVM's wider spill-reload ranges); uses the
/// fallback cannot cluster keep their per-use minimal bundles.
/// `=1` gives the cluster its ordinary spill weight. (A minimal-bundle
/// grade, i.e. always-evict, was measured negative: evicting the bundles
/// squatting a cluster's span only relocates their reloads.)
pub(crate) fn minclus_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static M: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *M.get_or_init(|| {
            std::env::var("PLIRON_RA2_MINCLUS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        })
    }
    #[cfg(not(feature = "std"))]
    0
}

pub(crate) fn minclus_on() -> bool {
    minclus_mode() != 0
}

/// PLIRON: `PLIRON_RA2_MINCLUS_SPAN` (default 192): maximum instruction
/// span, first use's instruction to last use's, of one use cluster.
pub(crate) fn minclus_span() -> usize {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_MINCLUS_SPAN")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n >= 2)
                .unwrap_or(192)
        })
    }
    #[cfg(not(feature = "std"))]
    192
}

/// PLIRON: `PLIRON_RA_STATS=1` — print one `ra2stats:` line per allocated
/// function (also on when `explain_on`).
pub fn ra_stats_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA_STATS").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}


/// PLIRON: `PLIRON_RA2_LOOPSPLIT` (default 16): split a bundle at the
/// boundaries of the small loop around its hottest use (see
/// `process_bundle`).
pub(crate) fn loopsplit_on() -> bool {
    loopsplit_max() > 0
}

/// PLIRON: `PLIRON_RA2_LOOPSPLIT=<n>`: 0 off, 1 any cycle, larger
/// values the biggest cycle (in instructions) a bundle is isolated to. A
/// piece that keeps its register across a 300-instruction loop for one
/// cold use starves the values that loop really runs on; across an
/// 8-instruction scan loop it is the whole point.
pub(crate) fn loopsplit_max() -> usize {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *ON.get_or_init(|| match std::env::var("PLIRON_RA2_LOOPSPLIT").ok().and_then(|v| v.parse::<usize>().ok()) {
            Some(1) => usize::MAX,
            Some(n) => n,
            // Default 16 (2026-11-13): pulldown-cmark -1.9% instructions,
            // the other seven held-out programs within 0.3%; 40 and
            // above cost rust-protobuf and rust-compression up to 1%.
            None => 16,
        })
    }
    #[cfg(not(feature = "std"))]
    0
}

/// PLIRON: `PLIRON_RA2_REMATW` mode. Rematerializable bundles take a
/// reduced spill weight instead of the long-range sqrt favor
/// (`ion/process.rs`). Default `7` since 2026-11-18 (`=0` off): `/2` only
/// when the bundle has at least `REMATW_MINUSSES` uses (default 8).
/// Modes: 1 always `/2`; 2 `/2` no-call; 3 `/2` call-cross; 4 always `/4`;
/// 5 `/2` if `prio > 64`; 6 `/2` if uses ≤ `REMATW_MAXUSES`; 7 `/2` if
/// uses ≥ `REMATW_MINUSSES`. Plain `1`/`3`/`5` all left protobuf
/// `merge_loop` at +205k; `6` lost pulldown's win; `7` keeps pulldown
/// (−0.21% non-nop, copies=2) with protobuf +0.017%.
pub(crate) fn rematw_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| match std::env::var("PLIRON_RA2_REMATW") {
            Ok(s) if s == "0" => 0,
            Ok(s) => s
                .parse::<u8>()
                .ok()
                .filter(|m| (1..=7).contains(m))
                .unwrap_or(7),
            Err(_) => 7,
        })
    }
    #[cfg(not(feature = "std"))]
    7
}

/// PLIRON: `PLIRON_RA2_REMATW_MAXUSES` (default 4): use-count cap for
/// rematw mode 6.
pub(crate) fn rematw_maxuses() -> usize {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_REMATW_MAXUSES")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n >= 1)
                .unwrap_or(4)
        })
    }
    #[cfg(not(feature = "std"))]
    4
}

/// PLIRON: `PLIRON_RA2_REMATW_MINUSSES` (default 8): use-count floor for
/// rematw mode 7.
pub(crate) fn rematw_minusses() -> usize {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_REMATW_MINUSSES")
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n >= 1)
                .unwrap_or(8)
        })
    }
    #[cfg(not(feature = "std"))]
    8
}


/// PLIRON: a numeric `PLIRON_RA2_*` knob read once.
#[cfg(feature = "std")]
fn env_f32(name: &str, cell: &'static std::sync::OnceLock<f32>, default: f32) -> f32 {
    *cell.get_or_init(|| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|k| k.is_finite())
            .unwrap_or(default)
    })
}

/// PLIRON: `PLIRON_RA2_HOLEVICT` (default on, `=0` off): a bundle inside
/// one small cycle that is about to be split takes a register from
/// bundles that only pass through the cycle; those are split around it
/// (`ion/holevict.rs`).
pub(crate) fn holevict_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_HOLEVICT").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// PLIRON: `PLIRON_RA2_LOOPTRIM` (opt-in): a split piece keeps the blocks
/// behind its last use that jump back into it, and the blocks ahead of its
/// first use that it jumps back to (`Env::looptrim_end`,
/// `Env::looptrim_start` in `ion/process.rs`). `=1` every trimmed split,
/// `=2` only the cuts a hole eviction makes (`ion/holevict.rs`).
pub(crate) fn looptrim_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *C.get_or_init(|| match std::env::var("PLIRON_RA2_LOOPTRIM").as_deref() {
            Ok("1") => 1,
            Ok("2") => 2,
            _ => 0,
        })
    }
    #[cfg(not(feature = "std"))]
    0
}

/// PLIRON: `PLIRON_RA2_HOLEVICT_MAX` (default 32): the biggest cycle, in
/// instructions, `PLIRON_RA2_HOLEVICT` frees a register over.
pub(crate) fn holevict_max() -> usize {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_HOLEVICT_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(32)
        })
    }
    #[cfg(not(feature = "std"))]
    32
}

/// PLIRON: `PLIRON_RA2_HOLEVICT_RATIO` (default 2): the loop bundle's use
/// weight must be at least this many times the cost of the moves on the
/// cycle's entry and exit edges, per bundle cut.
pub(crate) fn holevict_ratio() -> f32 {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_HOLEVICT_RATIO", &C, 2.0)
    }
    #[cfg(not(feature = "std"))]
    2.0
}

/// PLIRON: `PLIRON_RA2_HOLEVICT_PER` (default 2): holes cut per spillset.
pub(crate) fn holevict_per() -> u8 {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_HOLEVICT_PER").ok().and_then(|v| v.parse().ok()).unwrap_or(2)
        })
    }
    #[cfg(not(feature = "std"))]
    2
}

/// PLIRON: `PLIRON_RA2_FIXDETACH` (default 4, `=0` off): a bundle that needs
/// one fixed register and cannot have it is cut around its fixed uses
/// (`ion/fixdetach.rs`). `=1`: all fixed operands; `=2`: only when the first
/// fixed operand is a use, not a definition; `=3`: only in place of the fall
/// back to per-use bundles, when the split budget is used up; `=4`: only when
/// the first fixed operand is a definition (entry arg or call result); `=5`:
/// entry-inst defs only; `=6`: non-entry defs only.
pub(crate) fn fixdetach_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_FIXDETACH").ok().and_then(|v| v.parse().ok()).unwrap_or(4))
    }
    #[cfg(not(feature = "std"))]
    4
}

/// PLIRON: `PLIRON_RA2_FIXDETACH_MAX` (default 8): cuts per spillset.
pub(crate) fn fixdetach_max() -> u8 {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_FIXDETACH_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(8)
        })
    }
    #[cfg(not(feature = "std"))]
    8
}

/// PLIRON: `PLIRON_RA2_REGION` (default `1` since 2026-11-18, `=0` off):
/// min-cut region splitting (`ion/regionsplit.rs`) before the split at
/// the first conflict. Mode 2 requeues multi-block stack components whole.
pub(crate) fn region_on() -> bool {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION", &C, 1.0) != 0.0
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: the `PLIRON_RA2_REGION` mode: 1 block-local stack pieces, 2
/// stack components of several blocks requeued whole. Default 1.
pub(crate) fn region_mode() -> u32 {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION", &C, 1.0) as u32
    }
    #[cfg(not(feature = "std"))]
    1
}

/// PLIRON: `PLIRON_RA2_REGION_MAX` (default 4): region splits per
/// spillset (each must shrink the register part; this bounds the work).
pub(crate) fn region_max() -> u8 {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION_MAX", &C, 4.0).clamp(1.0, 200.0) as u8
    }
    #[cfg(not(feature = "std"))]
    4
}

/// PLIRON: `PLIRON_RA2_SPILLHOIST` (default on since 2026-11-18, `=0`
/// off): one spill store at the definition replaces a vreg's stores when
/// that is cheaper (`ion/spillhoist.rs`).
pub(crate) fn spillhoist_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_SPILLHOIST").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: `PLIRON_RA2_SLOTLIVE` (default on since 2026-12-11, `=0` off):
/// spill slots are shared by
/// live ranges, not spillset extents (`ion/spill.rs`).
pub(crate) fn slotlive_on() -> bool {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_SLOTLIVE", &C, 1.0) != 0.0
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: `PLIRON_RA2_SLOTLIVE_PROBES` (default 32): existing slots a
/// spillset is tried against under `SLOTLIVE` (upstream: 10).
pub(crate) fn slotlive_probes() -> usize {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_SLOTLIVE_PROBES", &C, 32.0).max(1.0) as usize
    }
    #[cfg(not(feature = "std"))]
    32
}

/// PLIRON: `PLIRON_RA2_REGION_TIE=1` (opt-in): among region split
/// candidates of equal gain, the register free in more blocks first.
/// Off by default. Written for blake3's loop-exit reloads; not yet
/// remeasured after the 2026-11-18 spillhoist / SRCVREG fix.
pub(crate) fn region_tie() -> bool {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION_TIE", &C, 0.0) != 0.0
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: `PLIRON_RA2_POTTS_OIDX` (default 1 since 2026-12-24, `=0` off): `potts_build` finds a
/// value's branch-argument entries through a per-vreg start index built
/// once per function instead of a binary search per build. Compile time
/// only.
pub(crate) fn potts_oidx() -> bool {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_POTTS_OIDX", &C, 1.0) != 0.0
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: `PLIRON_RA2_REGION_WALK` (default 1 since 2026-12-24, `=0` off): the region split's
/// per-register free test walks the register's allocation map once along
/// the bundle's pieces (in order) instead of one `range` probe per piece.
/// Compile time only: the same entries are found.
pub(crate) fn region_walk() -> bool {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION_WALK", &C, 1.0) != 0.0
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON: `PLIRON_RA2_REGION_K` (default 8): registers whose cut is
/// solved, the ones with the largest possible gain.
pub(crate) fn region_k() -> usize {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION_K", &C, 8.0).max(1.0) as usize
    }
    #[cfg(not(feature = "std"))]
    8
}

/// PLIRON: `PLIRON_RA2_REGION_CAP` (default 2 since 2026-11-18): uses an
/// S block is charged for at most (a block-local piece reloads once per
/// stretch). Was 1; 2 wins pulldown/blind-sig/html with compression
/// +0.017% (`docs/history/2026-11-18-ra-night.md`).
pub(crate) fn region_use_cap() -> u32 {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION_CAP", &C, 2.0).max(1.0) as u32
    }
    #[cfg(not(feature = "std"))]
    2
}

/// PLIRON: `PLIRON_RA2_REGION_MAXB` (default 2048): bundles live in more
/// blocks are left to the ordinary split.
pub(crate) fn region_max_blocks() -> usize {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION_MAXB", &C, 2048.0).max(2.0) as usize
    }
    #[cfg(not(feature = "std"))]
    2048
}

/// PLIRON: `PLIRON_RA2_REGION_RATIO` (default 1.0): the cut must cost
/// less than this times putting the whole bundle on the stack.
pub(crate) fn region_ratio() -> f32 {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        env_f32("PLIRON_RA2_REGION_RATIO", &C, 1.0)
    }
    #[cfg(not(feature = "std"))]
    1.0
}

/// PLIRON: `PLIRON_RA2_NOPINMERGE` (default on, `=0` off): refuse
/// blockparam merges that would spread a `FixedReg`/`FixedStack`
/// requirement onto an unconstrained bundle whose ranges cross a fixed
/// reservation (clobber) of that preg — the pin would force split+fill
/// at every clobber where the unmerged edge move is cheaper (see
/// `merge.rs`). Held-out A/B neutral (0.991 [0.967,1.035]) with a
/// measured win on the motivating function (HqZopfli −14% `[sp]`
/// accesses, ~6% faster).
pub(crate) fn nopinmerge_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_NOPINMERGE").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// PLIRON (`PLIRON_RA2_RELOADCOPY`, default on since 2026-11-23, `=0`
/// off): `ion/postopt.rs`'s reload-into-copy rewrite (`reload_into_copy`).
pub(crate) fn reloadcopy_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_RELOADCOPY").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// PLIRON (`PLIRON_RA2_POSTOPT=<bits>`, default 15 since 2026-11-17,
/// `=0` off): post-allocation spill-traffic cleanup, see
/// `ion/postopt.rs`. 1 = redundant reloads, 2 = reloads served from
/// another register, 4 = redundant spill stores, 8 = dead spill stores.
/// Executed instructions (docs/regalloc.md): seven held-out programs
/// fewer (pulldown-cmark -73k, blind-sig -41k, html-rewriter -33k), blake3
/// unchanged; regalloc overhead lower or equal in all eight.
pub(crate) fn postopt_bits() -> u32 {
    #[cfg(feature = "std")]
    {
        static BITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *BITS.get_or_init(|| {
            std::env::var("PLIRON_RA2_POSTOPT").ok().and_then(|v| v.parse().ok()).unwrap_or(15)
        })
    }
    #[cfg(not(feature = "std"))]
    0
}

/// PLIRON (`PLIRON_RA2_SRCVREG`, default on since 2026-11-17, `=0` off): a
/// block-parameter move's `edit_vregs` entry names the branch argument's
/// vreg instead of the parameter's. See `ion/moves.rs`. Executed
/// instructions (docs/regalloc.md): pulldown-cmark -130k, html-rewriter
/// -57k, rust-protobuf -54k, blind-sig -38k, regex -4.5k, blake3 0,
/// rust-json +615 of 51.5M.
pub(crate) fn srcvreg_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_SRCVREG").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON (`PLIRON_RA2_STORESINK=1`, opt-in): sink a spill store sitting at
/// `Before(branch)` into its unique live successor block when every other
/// successor is dead for that slot (zero code-size growth). Targets
/// `dijkstra`'s `hashbrown` probe-loop `stur x2, [sp, #0xe0]`.
pub(crate) fn storesink_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_STORESINK").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON (`PLIRON_RA2_EDGESINK`, default on since 2026-12-22, `=0` off): a block every predecessor of
/// which ends in the same move group ahead of an operand-free jump to it
/// takes that group once at its start (`ion::postopt::edge_sink`).
pub(crate) fn edgesink_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_EDGESINK").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON (`PLIRON_RA2_MOVESTATS=1`, reporting only): every move the
/// allocator emits, register-to-register and through memory, tallied by
/// why it exists (`MV_NAMES`, `ion/moves.rs`), each weighted by its
/// block's frequency relative to the entry (`Function::block_hotness`,
/// else `8^loop depth`; capped at 512), in thousandths. Read with
/// `movestats_snapshot`.
pub(crate) fn movestats_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_MOVESTATS").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// Move kinds of `PLIRON_RA2_MOVESTATS`; index `k` counts reg-reg moves,
/// `16 + k` moves with a stack side.
pub const MV_NAMES: [&str; 16] = [
    "split",       // same vreg, two ranges in one block (not a fixed use)
    "split-fixed", // same vreg, the new range starts at a fixed-register use
    "xblock",      // same vreg, different allocations across a block edge
    "bp-merged",   // blockparam move, param and input merged before splitting
    "bp-overlap",  // blockparam move, merge refused: live ranges overlap (def upstream)
    "bp-req",      // blockparam move, merge refused: requirements / pin
    "bp-other",    // blockparam move, merge refused: complexity, class, pinned
    "multifixed",  // one vreg in two fixed registers at one instruction
    "reuse",       // reused-input copy
    "?",           // scratch / unknown
    "bp-ovl-br",   // as bp-overlap, the input defined in the branching pred
    "bp-ovl-3rd",  // overlap only with a third-party range in the param bundle
    "bp-ovl-mix",  // overlap with both the param's own and third-party ranges
    "bp-ovl-eb",   // input defined in the multi-succ pred of an edge stub
    "bp-ovl-in",   // input defined inside the jump-pred/stub itself
    "bp-ovl-ss",   // input defined in a single-succ pred of a stub
];

/// The `PLIRON_RA2_MOVESTATS` totals: per kind, count and weighted*1000.
/// Slots 0..32 as `k`/`16+k` in `tally_move`; slots 32..63 repeat the
/// same layout for moves whose merge refusal carried the remat-able-arg
/// flag (kind bit 0x20).
pub static MOVESTATS: [core::sync::atomic::AtomicU64; 128] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 128];

/// PLIRON (`PLIRON_RA2_EVICT`, default on since 2026-11-25, `=0` off):
/// when a blockparam merge is
/// refused only because the input's ranges overlap *third-party* vregs
/// already merged into the parameter's bundle (the `bp-ovl-3rd`
/// census kind — a merge-order artifact), evict those vregs out of the
/// to-bundle into fresh singleton bundles and retry the merge, when
/// this edge is at least `PLIRON_RA2_EVICT_RATIO` (default 2.0) times
/// hotter than the sum of the arg edges the evicted vregs' moves land
/// back on. At most `PLIRON_RA2_EVICT_CAP` (default 4) vregs per merge;
/// a block parameter or a reuse-tied vreg is never evicted. See
/// `ion/merge.rs`.
pub(crate) fn evict_on() -> bool {
    evict_mode() != 0
}

/// `PLIRON_RA2_EVICT` as a bitfield (default 1): bit 0 the third-party
/// eviction itself; bit 1 (`=2`) also evicts conflicting *block
/// parameters* (their in-edges' args stay behind and pay their restored
/// edge moves; cost via `in_cost`); bit 2 (`=4`) falls back to an exact
/// boundary-crossing move cost when the conservative per-vreg edge sum
/// fails the ratio test.
pub(crate) fn evict_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static M: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *M.get_or_init(|| {
            std::env::var("PLIRON_RA2_EVICT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1)
        })
    }
    #[cfg(not(feature = "std"))]
    1
}

/// `PLIRON_RA2_EVICT_RATIO` (default 2.0): how much hotter the merge
/// edge must be than the evicted vregs' arg edges, summed.
pub(crate) fn evict_ratio() -> f32 {
    #[cfg(feature = "std")]
    {
        static R: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        *R.get_or_init(|| {
            std::env::var("PLIRON_RA2_EVICT_RATIO")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2.0)
        })
    }
    #[cfg(not(feature = "std"))]
    2.0
}

/// `PLIRON_RA2_EVICT_SPAN` (default 4.0, `=0` off): a conflicting vreg
/// whose ranges in the merge's to-bundle cover a block more than this
/// factor hotter than the merge edge's move weight is never evicted.
/// Alone, it would have to hold a register through that block; one
/// spill there costs more than the edge move the merge removes.
pub(crate) fn evict_span() -> f32 {
    #[cfg(feature = "std")]
    {
        static R: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
        *R.get_or_init(|| {
            std::env::var("PLIRON_RA2_EVICT_SPAN")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(4.0)
        })
    }
    #[cfg(not(feature = "std"))]
    4.0
}

/// `PLIRON_RA2_EVICT_CAP` (default 4): most third-party vregs one merge
/// retry may evict.
pub(crate) fn evict_cap() -> usize {
    #[cfg(feature = "std")]
    {
        static C: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *C.get_or_init(|| {
            std::env::var("PLIRON_RA2_EVICT_CAP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(4)
        })
    }
    #[cfg(not(feature = "std"))]
    4
}

/// PLIRON (`PLIRON_RA2_EVICTDBG=1`, reporting only): `bp_merge_evict`
/// prints each eviction candidate's restored-move cost, the merge
/// edge's weight, and the hottest block its to-bundle ranges and its
/// uses cover.
pub(crate) fn evictdbg_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_EVICTDBG").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// `PLIRON_RA2_EVICT` counters: [0] merges that succeeded after
/// eviction, [1] vregs evicted, [2] retries that still failed.
pub static EVICTSTATS: [core::sync::atomic::AtomicU64; 4] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 4];

/// Snapshot of `EVICTSTATS`.
pub fn evictstats_snapshot() -> [u64; 4] {
    [
        EVICTSTATS[0].load(core::sync::atomic::Ordering::Relaxed),
        EVICTSTATS[1].load(core::sync::atomic::Ordering::Relaxed),
        EVICTSTATS[2].load(core::sync::atomic::Ordering::Relaxed),
        EVICTSTATS[3].load(core::sync::atomic::Ordering::Relaxed),
    ]
}

/// `PLIRON_RA2_EVICT` refusal census (`EVICTWHY_NAMES`), counted in
/// `bp_merge_evict` when `PLIRON_RA2_MOVESTATS=1`: why a merge that
/// failed on overlap was not rescued by eviction. `[2*i]` counts,
/// `[2*i+1]` sums the incoming edge's block weight (thousandths).
pub static EVICTWHY: [core::sync::atomic::AtomicU64; 22] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 22];

/// Names for `EVICTWHY` (index i counts at `2*i`, weight at `2*i+1`).
pub const EVICTWHY_NAMES: [&str; 11] = [
    "tried",   // overlap-failed merge reaching bp_merge_evict
    "steps",   // conflict scan exceeded 400 steps
    "cap",     // more distinct conflicting vregs than EVICT_CAP
    "self",    // the param itself conflicts (mix/self overlap)
    "param",   // a conflicting vreg is itself a block parameter
    "tied",    // a conflicting vreg is reuse-tied
    "nocost",  // a conflicting vreg has no arg-edge cost
    "cold",    // edge not EVICT_RATIO x hotter than restored moves
    "req",     // merged requirement still conflicts post-eviction
    "evicted", // eviction performed (== EVICTSTATS[0]+[2])
    "hotspan", // a conflicting vreg's span reaches a hotter block (EVICT_SPAN)
];

/// Record one `EVICTWHY` outcome: count plus the edge's weight.
pub(crate) fn evictwhy_add(reason: usize, weight: f32) {
    use core::sync::atomic::Ordering::Relaxed;
    EVICTWHY[2 * reason].fetch_add(1, Relaxed);
    EVICTWHY[2 * reason + 1].fetch_add((weight * 1000.0) as u64, Relaxed);
}

/// Snapshot of `EVICTWHY`: `[reason][0 count, 1 weighted*1000]`.
pub fn evictwhy_snapshot() -> [[u64; 2]; 11] {
    let mut o = [[0u64; 2]; 11];
    for (i, v) in o.iter_mut().enumerate() {
        v[0] = EVICTWHY[2 * i].load(core::sync::atomic::Ordering::Relaxed);
        v[1] = EVICTWHY[2 * i + 1].load(core::sync::atomic::Ordering::Relaxed);
    }
    o
}

#[cfg(feature = "std")]
std::thread_local! {
    /// This thread's weighted*1000 per kind since the last
    /// `movestats_take_local` (per-function attribution in a driver).
    pub(crate) static MOVESTATS_TL: core::cell::Cell<[u64; 64]> = const { core::cell::Cell::new([0; 64]) };
}

/// This thread's `PLIRON_RA2_MOVESTATS` weights (thousandths) per kind
/// since the last call, and reset them.
#[cfg(feature = "std")]
pub fn movestats_take_local() -> [u64; 64] {
    MOVESTATS_TL.with(|c| c.replace([0; 64]))
}

/// Snapshot of `MOVESTATS`: `[slot][0 count, 1 weighted*1000]`, slot
/// `k`/`16+k`/`32+k`/`48+k` for kind `k`, reg-reg / stack-side /
/// reg-reg remat-arg / stack-side remat-arg.
pub fn movestats_snapshot() -> [[u64; 2]; 64] {
    let mut out = [[0u64; 2]; 64];
    for (k, o) in out.iter_mut().enumerate() {
        o[0] = MOVESTATS[2 * k].load(core::sync::atomic::Ordering::Relaxed);
        o[1] = MOVESTATS[2 * k + 1].load(core::sync::atomic::Ordering::Relaxed);
    }
    out
}

/// PLIRON (`PLIRON_RA2_POSTOPT_STATS=1`): one `ra2post:` line on stderr
/// per function the post-pass changed.
pub(crate) fn postopt_stats() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_POSTOPT_STATS").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON (`PLIRON_RA2_REHOME`, default `2`; `0` off, `1` loop latches
/// only, `2` every join block): after allocation, a value live through a
/// block that only joins paths takes the register it has on the cheaper
/// side of the block's edges, when that register is free there. See
/// `ion/rehome.rs`.
pub(crate) fn rehome_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            std::env::var("PLIRON_RA2_REHOME").ok().and_then(|v| v.parse().ok()).unwrap_or(2)
        })
    }
    #[cfg(not(feature = "std"))]
    2
}

/// PLIRON (`PLIRON_RA2_POTTS`, default `1` since 2026-11-20, `0` off): after allocation, each
/// value's register is relabelled block by block by α-expansion (minimum
/// cuts) to remove edge moves. `1`: Pareto steps only (no edge gains a
/// move, safe under any profile); `2`: trust the block frequencies. See
/// `ion/potts.rs`.
pub(crate) fn potts_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            std::env::var("PLIRON_RA2_POTTS").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
        })
    }
    #[cfg(not(feature = "std"))]
    1
}

/// PLIRON: how many values `PLIRON_RA2_POTTS` relabelled, how many copy
/// ranges `PLIRON_RA2_POTTS_COPY` relabelled and how many block pieces
/// `PLIRON_RA2_POTTS_STACK` put in a spill slot, in this process (fuzz
/// coverage).
pub fn pliron_potts_counts() -> [usize; 3] {
    use core::sync::atomic::Ordering;
    [
        POTTS_VALUES.load(Ordering::Relaxed),
        POTTS_COPIES.load(Ordering::Relaxed),
        POTTS_STACK.load(Ordering::Relaxed),
    ]
}
pub(crate) static POTTS_VALUES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub(crate) static POTTS_COPIES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub(crate) static POTTS_STACK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// PLIRON (`PLIRON_RA2_POTTS_COPY`, default on since 2026-11-20, `=0` off): after allocation, a copy
/// whose source dies at it (or whose destination starts there) and whose
/// other side has one plain live range takes the other side's register
/// when it is free, so the copy becomes an identity and is dropped at
/// emission. See `ion/potts.rs`.
pub(crate) fn potts_copy_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_POTTS_COPY").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// PLIRON (`PLIRON_RA2_POTTS_PIECES`, default on since 2026-11-20, `=0` off): `PLIRON_RA2_POTTS` also
/// relabels a value's partial block pieces (live in and dying, or defined
/// and leaving or dying) and counts the register copies inside them as
/// pairs of its energy. See `ion/potts.rs`.
pub(crate) fn potts_pieces_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_POTTS_PIECES").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// PLIRON (`PLIRON_RA2_POTTS_STACK=1`, opt-in): `PLIRON_RA2_POTTS` also
/// tries a value's own spill slot as a label, for the blocks it lives
/// through without a use. See `ion/potts.rs`.
pub(crate) fn potts_stack_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_POTTS_STACK").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

/// PLIRON (`PLIRON_RA2_POTTS_MAXLIVE`, default 2,000,000): functions with
/// more live-in entries than this skip the relabelling (compile time).
pub(crate) fn potts_max_liveins() -> usize {
    #[cfg(feature = "std")]
    {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::env::var("PLIRON_RA2_POTTS_MAXLIVE").ok().and_then(|v| v.parse().ok()).unwrap_or(2_000_000)
        })
    }
    #[cfg(not(feature = "std"))]
    2_000_000
}

/// PLIRON (`PLIRON_RA2_POTTS_LIMIT=N`): only the first N relabelled values
/// in the process are applied (bisecting a miscompile; the count is
/// process-wide, so run the backend serially for a stable order).
pub(crate) fn potts_take() -> bool {
    #[cfg(feature = "std")]
    {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        static USED: AtomicUsize = AtomicUsize::new(0);
        let limit = *LIMIT.get_or_init(|| {
            std::env::var("PLIRON_RA2_POTTS_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX)
        });
        limit == usize::MAX || USED.fetch_add(1, Ordering::Relaxed) < limit
    }
    #[cfg(not(feature = "std"))]
    true
}

/// PLIRON (`PLIRON_RA2_MOVEHINT`, default 2 since 2026-12-22, `=0` off): program-move hints
/// (`ion/hints.rs`, `move_hint`). `1`: a bundle without a spillset hint
/// takes the register its value is copied to or from; `2`: also in place
/// of a spillset hint.
pub(crate) fn movehint_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            std::env::var("PLIRON_RA2_MOVEHINT").ok().and_then(|v| v.parse().ok()).unwrap_or(2)
        })
    }
    #[cfg(not(feature = "std"))]
    0
}

/// PLIRON (`PLIRON_RA2_COPYHINT`, default 0): copy hints (`ion/hints.rs`).
/// `1`: a bundle without a spillset hint takes the register of its
/// heaviest already-allocated move neighbour as its hint; `2`: the copy
/// hint also replaces a spillset hint.
pub(crate) fn copyhint_mode() -> u8 {
    #[cfg(feature = "std")]
    {
        static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *MODE.get_or_init(|| {
            std::env::var("PLIRON_RA2_COPYHINT").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
        })
    }
    #[cfg(not(feature = "std"))]
    0
}

/// PLIRON (`PLIRON_RA2_SLOTPAIR`, default on, `=0` off): repack
/// spill-slot word indices so same-direction spill/reload edits
/// emitted consecutively land on adjacent slots, letting ISA pair
/// fusion (`ldp`/`stp` on AArch64) fire in vcode emission. Slot
/// assignment otherwise follows allocation order, which almost never
/// matches emission order.
/// See `ion/spill.rs::slot_pair_layout`.
pub(crate) fn slotpair_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_SLOTPAIR").as_deref() != Ok("0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

macro_rules! explain {
    ($($tt:tt)*) => {
        if $crate::explain_on() {
            std::eprintln!("ra2x: {}", format_args!($($tt)*));
        }
    };
}

macro_rules! trace_enabled {
    () => {
        cfg!(feature = "trace-log") && ::log::log_enabled!(::log::Level::Trace)
    };
}

use alloc::rc::Rc;
use allocator_api2::vec::Vec as Vec2;
use core::ops::Deref as _;
use core::{hash::BuildHasherDefault, iter::FromIterator};
use rustc_hash::FxHasher;
type FxHashMap<K, V> = hashbrown::HashMap<K, V, BuildHasherDefault<FxHasher>>;
type FxHashSet<V> = hashbrown::HashSet<V, BuildHasherDefault<FxHasher>>;

pub(crate) mod cfg;
pub(crate) mod domtree;
pub(crate) mod fastalloc;
/// PLIRON: greedy + SplitKit-style allocator (`PLIRON_RA_ALGO=greedy`).
pub(crate) mod greedy;
/// PLIRON: exact clique / colouring certificates on interference graphs.
pub mod prove;
/// PLIRON: Gumbel-root / PUCT home search (`PLIRON_RA_ALGO=mcts`).
pub mod mcts_ra;
pub mod indexset;
pub(crate) mod ion;
pub(crate) mod moves;
pub(crate) mod postorder;
pub mod ssa;

#[macro_use]
mod index;

pub use self::ion::data_structures::Ctx;
use alloc::vec::Vec;
pub use index::{Block, Inst, InstRange};

pub mod checker;

// PLIRON: `pliron-fuzz` is `fuzzing` without arbtest (tools/rafuzz).
#[cfg(any(feature = "fuzzing", feature = "pliron-fuzz"))]
pub mod fuzzing;

#[cfg(feature = "enable-serde")]
pub mod serialize;

#[cfg(feature = "enable-serde")]
use serde::{Deserialize, Serialize};

/// Register classes.
///
/// Every value has a "register class", which is like a type at the
/// register-allocator level. Every register must belong to only one
/// class; i.e., they are disjoint.
///
/// For tight bit-packing throughout our data structures, we support
/// only three classes, "int", "float" and "vector". Usually two will
/// be enough on modern machines, as they have one class of general-purpose
/// integer registers of machine width (e.g. 64 bits), and another
/// class of float/vector registers used both for FP and for vector
/// operations. Additionally for machines with totally separate vector
/// registers a third class is provided.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum RegClass {
    Int = 0,
    Float = 1,
    Vector = 2,
}

/// A physical register. Contains a physical register number and a class.
///
/// The `hw_enc` field contains the physical register number and is in
/// a logically separate index space per class; in other words, Int
/// register 0 is different than Float register 0.
///
/// Because of bit-packed encodings throughout the implementation,
/// `hw_enc` must fit in 6 bits, i.e., at most 64 registers per class.
///
/// The value returned by `index()`, in contrast, is in a single index
/// space shared by all classes, in order to enable uniform reasoning
/// about physical registers. This is done by putting the class bit at
/// the MSB, or equivalently, declaring that indices 0..=63 are the 64
/// integer registers and indices 64..=127 are the 64 float registers.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct PReg {
    bits: u8,
}

impl PReg {
    pub const MAX_BITS: usize = 6;
    pub const MAX: usize = (1 << Self::MAX_BITS) - 1;
    pub const NUM_INDEX: usize = 1 << (Self::MAX_BITS + 2); // including RegClass bits
    pub const INVALID: u8 = ((RegClass::Int as u8) << Self::MAX_BITS) | (Self::MAX as u8);

    /// Create a new PReg. The `hw_enc` range is 6 bits.
    #[inline(always)]
    pub const fn new(hw_enc: usize, class: RegClass) -> Self {
        debug_assert!(hw_enc <= PReg::MAX);
        PReg {
            bits: ((class as u8) << Self::MAX_BITS) | (hw_enc as u8),
        }
    }

    /// The physical register number, as encoded by the ISA for the particular register class.
    #[inline(always)]
    pub const fn hw_enc(self) -> usize {
        self.bits as usize & Self::MAX
    }

    /// The register class.
    #[inline(always)]
    pub const fn class(self) -> RegClass {
        match (self.bits >> Self::MAX_BITS) & 0b11 {
            0 => RegClass::Int,
            1 => RegClass::Float,
            2 => RegClass::Vector,
            _ => unreachable!(),
        }
    }

    /// Get an index into the (not necessarily contiguous) index space of
    /// all physical registers. Allows one to maintain an array of data for
    /// all PRegs and index it efficiently.
    #[inline(always)]
    pub const fn index(self) -> usize {
        self.bits as usize
    }

    /// Construct a PReg from the value returned from `.index()`.
    #[inline(always)]
    pub const fn from_index(index: usize) -> Self {
        PReg {
            bits: (index & (Self::NUM_INDEX - 1)) as u8,
        }
    }

    /// Return the "invalid PReg", which can be used to initialize
    /// data structures.
    #[inline(always)]
    pub const fn invalid() -> Self {
        PReg {
            bits: Self::INVALID,
        }
    }

    /// Return a valid [`PReg`] or [`None`] if it is invalid.
    #[inline(always)]
    pub const fn as_valid(self) -> Option<Self> {
        if self.bits == Self::INVALID {
            None
        } else {
            Some(self)
        }
    }
}

impl Default for PReg {
    fn default() -> Self {
        Self::invalid()
    }
}

impl core::fmt::Debug for PReg {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            f,
            "PReg(hw = {}, class = {:?}, index = {})",
            self.hw_enc(),
            self.class(),
            self.index()
        )
    }
}

impl core::fmt::Display for PReg {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let class = match self.class() {
            RegClass::Int => "i",
            RegClass::Float => "f",
            RegClass::Vector => "v",
        };
        write!(f, "p{}{}", self.hw_enc(), class)
    }
}

/// A type for internal bit arrays.
type Bits = u64;

/// A physical register set. Used to represent clobbers
/// efficiently.
///
/// The set is `Copy` and is guaranteed to have constant, and small,
/// size, as it is based on a bitset internally.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct PRegSet {
    bits: [Bits; Self::LEN],
}

impl PRegSet {
    /// The number of bits per element in the internal bit array.
    const BITS: usize = core::mem::size_of::<Bits>() * 8;

    /// Length of the internal bit array.
    const LEN: usize = (PReg::NUM_INDEX + Self::BITS - 1) / Self::BITS;

    /// Create an empty set.
    pub const fn empty() -> Self {
        Self {
            bits: [0; Self::LEN],
        }
    }

    /// Splits the given register index into parts to access the internal bit array.
    const fn split_index(reg: PReg) -> (usize, usize) {
        let index = reg.index();
        (index >> Self::BITS.ilog2(), index & (Self::BITS - 1))
    }

    /// Returns whether the given register is part of the set.
    pub fn contains(&self, reg: PReg) -> bool {
        let (index, bit) = Self::split_index(reg);
        self.bits[index] & (1 << bit) != 0
    }

    /// Add a physical register (PReg) to the set, returning the new value.
    pub const fn with(self, reg: PReg) -> Self {
        let (index, bit) = Self::split_index(reg);
        let mut out = self;
        out.bits[index] |= 1 << bit;
        out
    }

    /// Add a physical register (PReg) to the set.
    pub const fn add(&mut self, reg: PReg) {
        let (index, bit) = Self::split_index(reg);
        self.bits[index] |= 1 << bit;
    }

    /// Remove a physical register (PReg) from the set.
    pub fn remove(&mut self, reg: PReg) {
        let (index, bit) = Self::split_index(reg);
        self.bits[index] &= !(1 << bit);
    }

    /// Add all of the registers in one set to this one, mutating in
    /// place.
    pub fn union_from(&mut self, other: PRegSet) {
        for i in 0..self.bits.len() {
            self.bits[i] |= other.bits[i];
        }
    }

    pub fn intersect_from(&mut self, other: PRegSet) {
        for i in 0..self.bits.len() {
            self.bits[i] &= other.bits[i];
        }
    }

    pub fn invert(&self) -> PRegSet {
        let mut set = self.bits;
        for i in 0..self.bits.len() {
            set[i] = !self.bits[i];
        }
        PRegSet { bits: set }
    }

    pub fn is_empty(&self, regclass: RegClass) -> bool {
        self.bits[regclass as usize] == 0
    }

    /// Returns the number of register in this set.
    pub fn len(&self) -> u32 {
        self.bits.iter().map(|s| s.count_ones()).sum()
    }

    /// Returns the maximum register in this set, with the highest hw_enc value.
    pub fn max_preg(&self) -> Option<PReg> {
        self.into_iter().last()
    }

    /// Add all registers from `0..reg` to this set, not including `reg` itself.
    pub fn add_up_to(&mut self, reg: PReg) {
        let (index, bit) = Self::split_index(reg);
        for i in 0..index {
            self.bits[i] = !0;
        }
        self.bits[index] = (1 << bit) - 1;
    }
}

impl core::ops::BitAnd<PRegSet> for PRegSet {
    type Output = PRegSet;

    fn bitand(self, rhs: PRegSet) -> Self::Output {
        let mut out = self;
        out.intersect_from(rhs);
        out
    }
}

impl core::ops::BitOr<PRegSet> for PRegSet {
    type Output = PRegSet;

    fn bitor(self, rhs: PRegSet) -> Self::Output {
        let mut out = self;
        out.union_from(rhs);
        out
    }
}

impl IntoIterator for &PRegSet {
    type Item = PReg;
    type IntoIter = PRegSetIter;
    fn into_iter(self) -> PRegSetIter {
        (*self).into_iter()
    }
}

impl IntoIterator for PRegSet {
    type Item = PReg;
    type IntoIter = PRegSetIter;
    fn into_iter(self) -> PRegSetIter {
        PRegSetIter {
            bits: self.bits,
            cur: 0,
        }
    }
}

pub struct PRegSetIter {
    bits: [Bits; PRegSet::LEN],
    cur: usize,
}

impl Iterator for PRegSetIter {
    type Item = PReg;
    fn next(&mut self) -> Option<PReg> {
        loop {
            let bits = self.bits.get_mut(self.cur)?;
            if *bits != 0 {
                let bit = bits.trailing_zeros();
                *bits &= !(1 << bit);
                let index = bit as usize + self.cur * PRegSet::BITS;
                return Some(PReg::from_index(index));
            }
            self.cur += 1;
        }
    }
}

impl From<&MachineEnv> for PRegSet {
    fn from(env: &MachineEnv) -> Self {
        let mut res = Self::default();

        for class in env.preferred_regs_by_class.iter() {
            res.union_from(*class)
        }

        for class in env.non_preferred_regs_by_class.iter() {
            res.union_from(*class)
        }

        res
    }
}

impl FromIterator<PReg> for PRegSet {
    fn from_iter<T: IntoIterator<Item = PReg>>(iter: T) -> Self {
        let mut set = Self::default();
        for preg in iter {
            set.add(preg);
        }
        set
    }
}

impl core::fmt::Display for PRegSet {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{{")?;
        for preg in self.into_iter() {
            write!(f, "{preg}, ")?;
        }
        write!(f, "}}")
    }
}

/// A virtual register. Contains a virtual register number and a
/// class.
///
/// A virtual register ("vreg") corresponds to an SSA value. All
/// dataflow in the input program is specified via flow through a
/// virtual register; even uses of specially-constrained locations,
/// such as fixed physical registers, are done by using vregs, because
/// we need the vreg's live range in order to track the use of that
/// location.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct VReg {
    bits: u32,
}

impl VReg {
    pub const MAX_BITS: usize = 30;
    pub const MAX: usize = (1 << Self::MAX_BITS) - 1;

    #[inline(always)]
    pub const fn new(virt_reg: usize, class: RegClass) -> Self {
        debug_assert!(virt_reg <= VReg::MAX);
        VReg {
            bits: ((virt_reg as u32) << 2) | (class as u8 as u32),
        }
    }

    #[inline(always)]
    pub const fn vreg(self) -> usize {
        let vreg = (self.bits >> 2) as usize;
        vreg
    }

    #[inline(always)]
    pub const fn class(self) -> RegClass {
        match self.bits & 0b11 {
            0 => RegClass::Int,
            1 => RegClass::Float,
            2 => RegClass::Vector,
            _ => unreachable!(),
        }
    }

    #[inline(always)]
    pub const fn invalid() -> Self {
        VReg::new(Self::MAX, RegClass::Int)
    }

    #[inline(always)]
    pub const fn bits(self) -> usize {
        self.bits as usize
    }

    #[inline(always)]
    pub const fn from_bits(bits: u32) -> VReg {
        Self { bits }
    }
}

impl From<u32> for VReg {
    fn from(value: u32) -> Self {
        Self { bits: value }
    }
}

impl core::fmt::Debug for VReg {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            f,
            "VReg(vreg = {}, class = {:?})",
            self.vreg(),
            self.class()
        )
    }
}

impl core::fmt::Display for VReg {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "v{}", self.vreg())
    }
}

/// A spillslot is a space in the stackframe used by the allocator to
/// temporarily store a value.
///
/// The allocator is responsible for allocating indices in this space,
/// and will specify how many spillslots have been used when the
/// allocation is completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct SpillSlot {
    bits: u32,
}

impl SpillSlot {
    /// The maximum spillslot index.
    pub const MAX: usize = (1 << 24) - 1;

    /// Create a new SpillSlot.
    #[inline(always)]
    pub fn new(slot: usize) -> Self {
        debug_assert!(slot <= Self::MAX);
        SpillSlot { bits: slot as u32 }
    }

    /// Get the spillslot index for this spillslot.
    #[inline(always)]
    pub fn index(self) -> usize {
        (self.bits & 0x00ffffff) as usize
    }

    /// Get the spillslot `offset` slots away.
    #[inline(always)]
    pub fn plus(self, offset: usize) -> Self {
        SpillSlot::new(self.index() + offset)
    }

    /// Get the invalid spillslot, used for initializing data structures.
    #[inline(always)]
    pub fn invalid() -> Self {
        SpillSlot { bits: 0xffff_ffff }
    }

    /// Is this the invalid spillslot?
    #[inline(always)]
    pub fn is_invalid(self) -> bool {
        self == Self::invalid()
    }

    /// Is this a valid spillslot (not `SpillSlot::invalid()`)?
    #[inline(always)]
    pub fn is_valid(self) -> bool {
        self != Self::invalid()
    }
}

impl core::fmt::Display for SpillSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "stack{}", self.index())
    }
}

/// An `OperandConstraint` specifies where a vreg's value must be
/// placed at a particular reference to that vreg via an
/// `Operand`. The constraint may be loose -- "any register of a given
/// class", for example -- or very specific, such as "this particular
/// physical register". The allocator's result will always satisfy all
/// given constraints; however, if the input has a combination of
/// constraints that are impossible to satisfy, then allocation may
/// fail or the allocator may panic (providing impossible constraints
/// is usually a programming error in the client, rather than a
/// function of bad input).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum OperandConstraint {
    /// Any location is fine (register or stack slot).
    Any,
    /// Operand must be in a register. Register is read-only for Uses.
    Reg,
    /// Operand must be on the stack.
    Stack,
    /// Operand must be in a fixed register.
    FixedReg(PReg),
    /// On defs only: reuse a use's register.
    Reuse(usize),
    /// Operand must be in a specific range of registers.
    ///
    /// The contained `usize` indicates the (exclusive) upper limit of a
    /// register range, `n`. An operand with this constraint may allocate a
    /// register between `0 ..= n-1`. Due to encoding constraints, `n` must be a
    /// power of two and below 2^16.
    Limit(usize),
}

impl core::fmt::Display for OperandConstraint {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            Self::Any => write!(f, "any"),
            Self::Reg => write!(f, "reg"),
            Self::Stack => write!(f, "stack"),
            Self::FixedReg(preg) => write!(f, "fixed({preg})"),
            Self::Reuse(idx) => write!(f, "reuse({idx})"),
            Self::Limit(max) => write!(f, "limit(0..={})", max - 1),
        }
    }
}

/// The "kind" of the operand: whether it reads a vreg (Use) or writes
/// a vreg (Def).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum OperandKind {
    Def = 0,
    Use = 1,
}

/// The "position" of the operand: where it has its read/write
/// effects. These are positions "in" the instruction, and "early" and
/// "late" are relative to the instruction's main effect or
/// computation. In other words, the allocator assumes that the
/// instruction (i) performs all reads and writes of "early" operands,
/// (ii) does its work, and (iii) performs all reads and writes of its
/// "late" operands.
///
/// A "write" (def) at "early" or a "read" (use) at "late" may be
/// slightly nonsensical, given the above, if the read is necessary
/// for the computation or the write is a result of it. A way to think
/// of it is that the value (even if a result of execution) *could*
/// have been read or written at the given location without causing
/// any register-usage conflicts. In other words, these write-early or
/// use-late operands ensure that the particular allocations are valid
/// for longer than usual and that a register is not reused between
/// the use (normally complete at "Early") and the def (normally
/// starting at "Late"). See `Operand` for more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum OperandPos {
    Early = 0,
    Late = 1,
}

/// An `Operand` encodes everything about a mention of a register in
/// an instruction: virtual register number, and any constraint that
/// applies to the register at this program point.
///
/// An Operand may be a use or def (this corresponds to `LUse` and
/// `LAllocation` in Ion).
///
/// Generally, regalloc2 considers operands to have their effects at
/// one of two points that exist in an instruction: "Early" or
/// "Late". All operands at a given program-point are assigned
/// non-conflicting locations based on their constraints. Each operand
/// has a "kind", one of use/def/mod, corresponding to
/// read/write/read-write, respectively.
///
/// Usually, an instruction's inputs will be "early uses" and outputs
/// will be "late defs", though there are valid use-cases for other
/// combinations too. For example, a single "instruction" seen by the
/// regalloc that lowers into multiple machine instructions and reads
/// some of its inputs after it starts to write outputs must either
/// make those input(s) "late uses" or those output(s) "early defs" so
/// that the conflict (overlap) is properly accounted for. See
/// comments on the constructors below for more.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct Operand {
    /// Bit-pack into 64 bits.
    ///
    /// unused:21 constraint:7 kind:1 pos:1 class:2 vreg:32
    ///
    /// where `constraint` is an `OperandConstraint`, `kind` is an
    /// `OperandKind`, `pos` is an `OperandPos`, `class` is a
    /// `RegClass`, and `vreg` is a vreg index.
    ///
    /// The constraints are encoded as follows:
    /// - 1xxxxxx => FixedReg(preg)
    /// - 01xxxxx => Reuse(index)
    /// - 001xxxx => Limit(max)
    /// - 0000000 => Any
    /// - 0000001 => Reg
    /// - 0000010 => Stack
    /// - _ => Unused for now
    bits: u64,
}

impl Operand {
    const VREG_BITS: usize = 32;
    const VREG_SHIFT: usize = 0;
    const VREG_MASK: u64 = (1 << Self::VREG_BITS) - 1;

    const CLASS_BITS: usize = 2;
    const CLASS_SHIFT: usize = Self::VREG_SHIFT + Self::VREG_BITS;
    const CLASS_MASK: u64 = (1 << Self::CLASS_BITS) - 1;

    const POS_BITS: usize = 1;
    const POS_SHIFT: usize = Self::CLASS_SHIFT + Self::CLASS_BITS;
    const POS_MASK: u64 = (1 << Self::POS_BITS) - 1;

    const KIND_BITS: usize = 1;
    const KIND_SHIFT: usize = Self::POS_SHIFT + Self::POS_BITS;
    const KIND_MASK: u64 = (1 << Self::KIND_BITS) - 1;

    const CONSTRAINT_BITS: usize = 7;
    const CONSTRAINT_SHIFT: usize = Self::KIND_SHIFT + Self::KIND_BITS;
    const CONSTRAINT_MASK: u64 = (1 << Self::CONSTRAINT_BITS) - 1;

    const TOTAL_BITS: usize = Self::CONSTRAINT_SHIFT + Self::CONSTRAINT_BITS;

    /// Construct a new operand.
    #[inline(always)]
    pub fn new(
        vreg: VReg,
        constraint: OperandConstraint,
        kind: OperandKind,
        pos: OperandPos,
    ) -> Self {
        let constraint_field = match constraint {
            OperandConstraint::Any => 0,
            OperandConstraint::Reg => 1,
            OperandConstraint::Stack => 2,
            OperandConstraint::FixedReg(preg) => {
                debug_assert_eq!(preg.class(), vreg.class());
                0b1000000 | preg.hw_enc() as u64
            }
            OperandConstraint::Reuse(which) => {
                debug_assert!(which <= 0b11111);
                0b0100000 | which as u64
            }
            OperandConstraint::Limit(max) => {
                assert!(max.is_power_of_two());
                assert!(
                    max <= PReg::MAX + 1,
                    "limit is larger than the allowed register encoding"
                );
                let log2 = max.ilog2();
                debug_assert!(log2 <= 0b1111);
                0b0010000 | log2 as u64
            }
        };
        let class_field = vreg.class() as u8 as u64;
        let pos_field = pos as u8 as u64;
        let kind_field = kind as u8 as u64;
        Operand {
            bits: ((vreg.vreg() as u64) << Self::VREG_SHIFT)
                | (class_field << Self::CLASS_SHIFT)
                | (pos_field << Self::POS_SHIFT)
                | (kind_field << Self::KIND_SHIFT)
                | (constraint_field << Self::CONSTRAINT_SHIFT),
        }
    }

    /// Create an `Operand` that designates a use of a VReg that must
    /// be in a register, and that is used at the "before" point,
    /// i.e., can be overwritten by a result.
    #[inline(always)]
    pub fn reg_use(vreg: VReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::Reg,
            OperandKind::Use,
            OperandPos::Early,
        )
    }

    /// Create an `Operand` that designates a use of a VReg that must
    /// be in a register, and that is used up until the "after" point,
    /// i.e., must not conflict with any results.
    #[inline(always)]
    pub fn reg_use_at_end(vreg: VReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::Reg,
            OperandKind::Use,
            OperandPos::Late,
        )
    }

    /// Create an `Operand` that designates a definition of a VReg
    /// that must be in a register, and that occurs at the "after"
    /// point, i.e. may reuse a register that carried a use into this
    /// instruction.
    #[inline(always)]
    pub fn reg_def(vreg: VReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::Reg,
            OperandKind::Def,
            OperandPos::Late,
        )
    }

    /// Create an `Operand` that designates a definition of a VReg
    /// that must be in a register, and that occurs early at the
    /// "before" point, i.e., must not conflict with any input to the
    /// instruction.
    ///
    /// Note that the register allocator will ensure that such an
    /// early-def operand is live throughout the instruction, i.e., also
    /// at the after-point. Hence it will also avoid conflicts with all
    /// outputs to the instruction. As such, early defs are appropriate
    /// for use as "temporary registers" that an instruction can use
    /// throughout its execution separately from the inputs and outputs.
    #[inline(always)]
    pub fn reg_def_at_start(vreg: VReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::Reg,
            OperandKind::Def,
            OperandPos::Early,
        )
    }

    /// Create an `Operand` that designates a def (and use) of a
    /// temporary *within* the instruction. This register is assumed
    /// to be written by the instruction, and will not conflict with
    /// any input or output, but should not be used after the
    /// instruction completes.
    ///
    /// Note that within a single instruction, the dedicated scratch
    /// register (as specified in the `MachineEnv`) is also always
    /// available for use. The register allocator may use the register
    /// *between* instructions in order to implement certain sequences
    /// of moves, but will never hold a value live in the scratch
    /// register across an instruction.
    #[inline(always)]
    pub fn reg_temp(vreg: VReg) -> Self {
        // For now a temp is equivalent to a def-at-start operand,
        // which gives the desired semantics but does not enforce the
        // "not reused later" constraint.
        Operand::new(
            vreg,
            OperandConstraint::Reg,
            OperandKind::Def,
            OperandPos::Early,
        )
    }

    /// Create an `Operand` that designates a def of a vreg that must
    /// reuse the register assigned to an input to the
    /// instruction. The input is identified by `idx` (is the `idx`th
    /// `Operand` for the instruction) and must be constraint to a
    /// register, i.e., be the result of `Operand::reg_use(vreg)`.
    #[inline(always)]
    pub fn reg_reuse_def(vreg: VReg, idx: usize) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::Reuse(idx),
            OperandKind::Def,
            OperandPos::Late,
        )
    }

    /// Create an `Operand` that designates a use of a vreg and
    /// ensures that it is placed in the given, fixed PReg at the
    /// use. It is guaranteed that the `Allocation` resulting for this
    /// operand will be `preg`.
    #[inline(always)]
    pub fn reg_fixed_use(vreg: VReg, preg: PReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::FixedReg(preg),
            OperandKind::Use,
            OperandPos::Early,
        )
    }

    /// Create an `Operand` that designates a def of a vreg and
    /// ensures that it is placed in the given, fixed PReg at the
    /// def. It is guaranteed that the `Allocation` resulting for this
    /// operand will be `preg`.
    #[inline(always)]
    pub fn reg_fixed_def(vreg: VReg, preg: PReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::FixedReg(preg),
            OperandKind::Def,
            OperandPos::Late,
        )
    }

    /// Same as `reg_fixed_use` but at `OperandPos::Late`.
    #[inline(always)]
    pub fn reg_fixed_use_at_end(vreg: VReg, preg: PReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::FixedReg(preg),
            OperandKind::Use,
            OperandPos::Late,
        )
    }

    /// Same as `reg_fixed_def` but at `OperandPos::Early`.
    #[inline(always)]
    pub fn reg_fixed_def_at_start(vreg: VReg, preg: PReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::FixedReg(preg),
            OperandKind::Def,
            OperandPos::Early,
        )
    }

    /// Create an `Operand` that designates a use of a vreg and places
    /// no constraints on its location (i.e., it can be allocated into
    /// either a register or on the stack).
    #[inline(always)]
    pub fn any_use(vreg: VReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::Any,
            OperandKind::Use,
            OperandPos::Early,
        )
    }

    /// Create an `Operand` that designates a def of a vreg and places
    /// no constraints on its location (i.e., it can be allocated into
    /// either a register or on the stack).
    #[inline(always)]
    pub fn any_def(vreg: VReg) -> Self {
        Operand::new(
            vreg,
            OperandConstraint::Any,
            OperandKind::Def,
            OperandPos::Late,
        )
    }

    /// Create an `Operand` that always results in an assignment to the
    /// given fixed `preg`, *without* tracking liveranges in that
    /// `preg`. Must only be used for non-allocatable registers.
    #[inline(always)]
    pub fn fixed_nonallocatable(preg: PReg) -> Self {
        Operand::new(
            VReg::new(VReg::MAX, preg.class()),
            OperandConstraint::FixedReg(preg),
            OperandKind::Use,
            OperandPos::Early,
        )
    }

    /// Get the virtual register designated by an operand. Every
    /// operand must name some virtual register, even if it constrains
    /// the operand to a fixed physical register as well; the vregs
    /// are used to track dataflow.
    #[inline(always)]
    pub fn vreg(self) -> VReg {
        let vreg_idx = ((self.bits >> Self::VREG_SHIFT) & Self::VREG_MASK) as usize;
        VReg::new(vreg_idx, self.class())
    }

    /// Get the register class used by this operand.
    #[inline(always)]
    pub fn class(self) -> RegClass {
        let class_field = (self.bits >> Self::CLASS_SHIFT) & Self::CLASS_MASK;
        match class_field {
            0 => RegClass::Int,
            1 => RegClass::Float,
            2 => RegClass::Vector,
            _ => unreachable!(),
        }
    }

    /// Get the "kind" of this operand: a definition (write) or a use
    /// (read).
    #[inline(always)]
    pub fn kind(self) -> OperandKind {
        let kind_field = (self.bits >> Self::KIND_SHIFT) & Self::KIND_MASK;
        match kind_field {
            0 => OperandKind::Def,
            1 => OperandKind::Use,
            _ => unreachable!(),
        }
    }

    /// Get the "position" of this operand, i.e., where its read
    /// and/or write occurs: either before the instruction executes,
    /// or after it does. Ordinarily, uses occur at "before" and defs
    /// at "after", though there are cases where this is not true.
    #[inline(always)]
    pub fn pos(self) -> OperandPos {
        let pos_field = (self.bits >> Self::POS_SHIFT) & Self::POS_MASK;
        match pos_field {
            0 => OperandPos::Early,
            1 => OperandPos::Late,
            _ => unreachable!(),
        }
    }

    /// Get the "constraint" of this operand, i.e., what requirements
    /// its allocation must fulfill.
    #[inline(always)]
    pub fn constraint(self) -> OperandConstraint {
        let constraint_field =
            ((self.bits >> Self::CONSTRAINT_SHIFT) & Self::CONSTRAINT_MASK) as usize;
        if constraint_field & 0b1000000 != 0 {
            OperandConstraint::FixedReg(PReg::new(constraint_field & 0b0111111, self.class()))
        } else if constraint_field & 0b0100000 != 0 {
            OperandConstraint::Reuse(constraint_field & 0b0011111)
        } else if constraint_field & 0b0010000 != 0 {
            OperandConstraint::Limit(1 << (constraint_field & 0b0001111))
        } else {
            match constraint_field {
                0 => OperandConstraint::Any,
                1 => OperandConstraint::Reg,
                2 => OperandConstraint::Stack,
                _ => unreachable!(),
            }
        }
    }

    /// If this operand is for a fixed non-allocatable register (see
    /// [`Operand::fixed_nonallocatable`]), then returns the physical register that it will
    /// be assigned to.
    #[inline(always)]
    pub fn as_fixed_nonallocatable(self) -> Option<PReg> {
        match self.constraint() {
            OperandConstraint::FixedReg(preg) if self.vreg().vreg() == VReg::MAX => Some(preg),
            _ => None,
        }
    }

    /// Get the raw 64-bit encoding of this operand's fields.
    #[inline(always)]
    pub fn bits(self) -> u64 {
        self.bits
    }

    /// Construct an `Operand` from the raw 64-bit encoding returned
    /// from `bits()`.
    #[inline(always)]
    pub fn from_bits(bits: u64) -> Self {
        debug_assert_eq!(bits >> Self::TOTAL_BITS, 0);
        Operand { bits }
    }
}

impl core::fmt::Debug for Operand {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        core::fmt::Display::fmt(self, f)
    }
}

impl core::fmt::Display for Operand {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        if let Some(preg) = self.as_fixed_nonallocatable() {
            return write!(f, "Fixed: {preg}");
        }
        match (self.kind(), self.pos()) {
            (OperandKind::Def, OperandPos::Late) | (OperandKind::Use, OperandPos::Early) => {
                write!(f, "{:?}", self.kind())?;
            }
            _ => {
                write!(f, "{:?}@{:?}", self.kind(), self.pos())?;
            }
        }
        write!(
            f,
            ": {}{} {}",
            self.vreg(),
            match self.class() {
                RegClass::Int => "i",
                RegClass::Float => "f",
                RegClass::Vector => "v",
            },
            self.constraint()
        )
    }
}

/// An Allocation represents the end result of regalloc for an
/// Operand.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct Allocation {
    /// Bit-pack in 32 bits.
    ///
    /// kind:3 unused:1 index:28
    bits: u32,
}

impl core::fmt::Debug for Allocation {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        core::fmt::Display::fmt(self, f)
    }
}

impl core::fmt::Display for Allocation {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self.kind() {
            AllocationKind::None => write!(f, "none"),
            AllocationKind::Reg => write!(f, "{}", self.as_reg().unwrap()),
            AllocationKind::Stack => write!(f, "{}", self.as_stack().unwrap()),
        }
    }
}

impl Allocation {
    /// Construct a new Allocation.
    #[inline(always)]
    pub(crate) fn new(kind: AllocationKind, index: usize) -> Self {
        debug_assert!(index < (1 << 28));
        Self {
            bits: ((kind as u8 as u32) << 29) | (index as u32),
        }
    }

    /// Get the "none" allocation, which is distinct from the other
    /// possibilities and is used to initialize data structures.
    #[inline(always)]
    pub fn none() -> Allocation {
        Allocation::new(AllocationKind::None, 0)
    }

    /// Create an allocation into a register.
    #[inline(always)]
    pub fn reg(preg: PReg) -> Allocation {
        Allocation::new(AllocationKind::Reg, preg.index())
    }

    /// Create an allocation into a spillslot.
    #[inline(always)]
    pub fn stack(slot: SpillSlot) -> Allocation {
        Allocation::new(AllocationKind::Stack, slot.bits as usize)
    }

    /// Get the allocation's "kind": none, register, or stack (spillslot).
    #[inline(always)]
    pub fn kind(self) -> AllocationKind {
        match (self.bits >> 29) & 7 {
            0 => AllocationKind::None,
            1 => AllocationKind::Reg,
            2 => AllocationKind::Stack,
            _ => unreachable!(),
        }
    }

    /// Is the allocation "none"?
    #[inline(always)]
    pub fn is_none(self) -> bool {
        self.kind() == AllocationKind::None
    }

    /// Is the allocation not "none"?
    #[inline(always)]
    pub fn is_some(self) -> bool {
        self.kind() != AllocationKind::None
    }

    /// Is the allocation a register?
    #[inline(always)]
    pub fn is_reg(self) -> bool {
        self.kind() == AllocationKind::Reg
    }

    /// Is the allocation on the stack (a spillslot)?
    #[inline(always)]
    pub fn is_stack(self) -> bool {
        self.kind() == AllocationKind::Stack
    }

    /// Get the index of the spillslot or register. If register, this
    /// is an index that can be used by `PReg::from_index()`.
    #[inline(always)]
    pub fn index(self) -> usize {
        (self.bits & ((1 << 28) - 1)) as usize
    }

    /// Get the allocation as a physical register, if any.
    #[inline(always)]
    pub fn as_reg(self) -> Option<PReg> {
        if self.kind() == AllocationKind::Reg {
            Some(PReg::from_index(self.index()))
        } else {
            None
        }
    }

    /// Get the allocation as a spillslot, if any.
    #[inline(always)]
    pub fn as_stack(self) -> Option<SpillSlot> {
        if self.kind() == AllocationKind::Stack {
            Some(SpillSlot {
                bits: self.index() as u32,
            })
        } else {
            None
        }
    }

    /// Get the raw bits for the packed encoding of this allocation.
    #[inline(always)]
    pub fn bits(self) -> u32 {
        self.bits
    }

    /// Construct an allocation from its packed encoding.
    #[inline(always)]
    pub fn from_bits(bits: u32) -> Self {
        debug_assert!(bits >> 29 >= 5);
        Self { bits }
    }
}

/// An allocation is one of two "kinds" (or "none"): register or
/// spillslot/stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum AllocationKind {
    None = 0,
    Reg = 1,
    Stack = 2,
}

/// A trait defined by the regalloc client to provide access to its
/// machine-instruction / CFG representation.
///
/// (This trait's design is inspired by, and derives heavily from, the
/// trait of the same name in regalloc.rs.)
///
/// The ids used in [`Block`] and [`VReg`] must start their numbering
/// at zero and be sequential.
pub trait Function {
    // -------------
    // CFG traversal
    // -------------

    /// How many instructions are there?
    fn num_insts(&self) -> usize;

    /// How many blocks are there?
    fn num_blocks(&self) -> usize;

    /// Get the index of the entry block.
    fn entry_block(&self) -> Block;

    /// Provide the range of instruction indices contained in each block.
    fn block_insns(&self, block: Block) -> InstRange;

    /// Get CFG successors for a given block.
    fn block_succs(&self, block: Block) -> &[Block];

    /// Get the CFG predecessors for a given block.
    fn block_preds(&self, block: Block) -> &[Block];

    /// Get the block parameters for a given block.
    fn block_params(&self, block: Block) -> &[VReg];

    /// Determine whether an instruction is a return instruction.
    fn is_ret(&self, insn: Inst) -> bool;

    /// Determine whether an instruction is the end-of-block
    /// branch.
    fn is_branch(&self, insn: Inst) -> bool;

    /// If `insn` is a branch at the end of `block`, returns the
    /// outgoing blockparam arguments for the given successor. The
    /// number of arguments must match the number incoming blockparams
    /// for each respective successor block.
    fn branch_blockparams(&self, block: Block, insn: Inst, succ_idx: usize) -> &[VReg];

    // --------------------------
    // Instruction register slots
    // --------------------------

    /// Get the Operands for an instruction.
    fn inst_operands(&self, insn: Inst) -> &[Operand];

    /// Get the clobbers for an instruction; these are the registers
    /// that, after the instruction has executed, hold values that are
    /// arbitrary, separately from the usual outputs to the
    /// instruction. It is invalid to read a register that has been
    /// clobbered; the register allocator is free to assume that
    /// clobbered registers are filled with garbage and available for
    /// reuse. It will avoid storing any value in a clobbered register
    /// that must be live across the instruction.
    ///
    /// Another way of seeing this is that a clobber is equivalent to
    /// a "late def" of a fresh vreg that is not used anywhere else
    /// in the program, with a fixed-register constraint that places
    /// it in a given PReg chosen by the client prior to regalloc.
    ///
    /// Every register written by an instruction must either
    /// correspond to (be assigned to) an Operand of kind `Def`, or
    /// else must be a "clobber".
    ///
    /// This can be used to, for example, describe ABI-specified
    /// registers that are not preserved by a call instruction, or
    /// fixed physical registers written by an instruction but not
    /// used as a vreg output, or fixed physical registers used as
    /// temps within an instruction out of necessity.
    ///
    /// Note that clobbers and defs and late-uses must not collide: it
    /// is illegal to name the same physical register both as a clobber
    /// and in a fixed-register constraint on a def or late use.
    /// Internally, clobbers are modeled as defs (of throwaway vregs) at
    /// the instruction's late-point constrained to the named register.
    fn inst_clobbers(&self, insn: Inst) -> PRegSet;

    /// Get the number of `VReg` in use in this function.
    fn num_vregs(&self) -> usize;

    /// Get the VRegs for which we should generate value-location
    /// metadata for debugging purposes. This can be used to generate
    /// e.g. DWARF with valid prgram-point ranges for each value
    /// expression in a way that is more efficient than a post-hoc
    /// analysis of the allocator's output.
    ///
    /// Each tuple is (vreg, inclusive_start, exclusive_end,
    /// label). In the `Output` there will be (label, inclusive_start,
    /// exclusive_end, alloc)` tuples. The ranges may not exactly
    /// match -- specifically, the returned metadata may cover only a
    /// subset of the requested ranges -- if the value is not live for
    /// the entire requested ranges.
    ///
    /// The instruction indices imply a program point just *before*
    /// the instruction.
    ///
    /// Precondition: we require this slice to be sorted by vreg.
    fn debug_value_labels(&self) -> &[(VReg, Inst, Inst, u32)] {
        &[]
    }

    /// PLIRON: whether `vreg`'s value can be recomputed at any reload for
    /// the price of one instruction (a constant or symbol address); its
    /// bundles get a lower spill weight, as LLVM's rematerializable
    /// intervals do.
    fn is_remat(&self, _vreg: usize) -> bool {
        false
    }

    /// PLIRON: blockparams of this block are not merged with their inputs
    /// (shrink-wrapping's live-range split at the save block).
    fn no_param_merge(&self, _block: Block) -> bool {
        false
    }

    /// PLIRON: this block's execution frequency relative to the entry
    /// block, from the frontend's static branch probabilities, for spill
    /// weights under `PLIRON_RA2_FREQ` (or its register-file-dependent
    /// default); `None` keeps the loop-depth estimate for the block.
    fn block_hotness(&self, _block: Block) -> Option<f32> {
        None
    }

    /// PLIRON: `insn` is a register-to-register copy `(source, destination)`
    /// (`MachInst::is_move` in Cranelift), for `PLIRON_RA2_POTTS_COPY`
    /// (`ion/potts.rs`). `None` when unknown or not a copy.
    fn pliron_move(&self, _insn: Inst) -> Option<(VReg, VReg)> {
        None
    }

    // --------------
    // Spills/reloads
    // --------------

    /// How many logical spill slots does the given regclass require?  E.g., on
    /// a 64-bit machine, spill slots may nominally be 64-bit words, but a
    /// 128-bit vector value will require two slots.  The regalloc will always
    /// align on this size.
    ///
    /// (This trait method's design and doc text derives from
    /// regalloc.rs' trait of the same name.)
    fn spillslot_size(&self, regclass: RegClass) -> usize;

    /// When providing a spillslot number for a multi-slot spillslot,
    /// do we provide the first or the last? This is usually related
    /// to which direction the stack grows and different clients may
    /// have different preferences.
    fn multi_spillslot_named_by_last_slot(&self) -> bool {
        false
    }

    /// PLIRON: whether low spill-slot word indices are the cheap end of the
    /// frame and should receive the hottest slots (rsp-relative x64: disp8).
    /// The default keeps the historical top-oriented layout used by fp-relative
    /// pair forms (AArch64 `ldp`/`stp`).
    fn spillslots_prefer_low(&self) -> bool {
        false
    }

    // -----------
    // Misc config
    // -----------

    /// Allow a single instruction to define a vreg multiple times. If
    /// allowed, the semantics are as if the definition occurs only
    /// once, and all defs will get the same alloc. This flexibility is
    /// meant to allow the embedder to more easily aggregate operands
    /// together in macro/pseudoinstructions, or e.g. add additional
    /// clobbered vregs without taking care to deduplicate. This may be
    /// particularly useful when referring to physical registers via
    /// pinned vregs. It is optional functionality because a strict mode
    /// (at most one def per vreg) is also useful for finding bugs in
    /// other applications.
    fn allow_multiple_vreg_defs(&self) -> bool {
        false
    }

    /// PLIRON: legacy name for upstream's `is_block_cold` hook. Our
    /// pre-0.15.3 COLDSPLIT experiment introduced this name and Cranelift
    /// implements it; keep it as the override point so that integration
    /// continues to feed upstream cold splitting without a cranelift edit.
    /// New users should override `is_block_cold` instead.
    fn block_is_cold(&self, _block: Block) -> bool {
        false
    }

    /// Is the given block cold, i.e. rarely executed?
    ///
    /// The allocator may use this as a hint to keep spills, reloads, and
    /// other moves out of hot code and in cold blocks instead. It does not
    /// affect correctness.
    ///
    /// PLIRON: the upstream default is `false`; here it delegates to the
    /// legacy `block_is_cold` hook for backward compatibility with our
    /// vendored Cranelift integration.
    fn is_block_cold(&self, block: Block) -> bool {
        self.block_is_cold(block)
    }
}

/// A position before or after an instruction at which we can make an
/// edit.
///
/// Note that this differs from `OperandPos` in that the former
/// describes specifically a constraint on an operand, while this
/// describes a program point. `OperandPos` could grow more options in
/// the future, for example if we decide that an "early write" or
/// "late read" phase makes sense, while `InstPosition` will always
/// describe these two insertion points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum InstPosition {
    Before = 0,
    After = 1,
}

/// A program point: a single point before or after a given instruction.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct ProgPoint {
    bits: u32,
}

impl core::fmt::Debug for ProgPoint {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            f,
            "progpoint{}{}",
            self.inst().index(),
            match self.pos() {
                InstPosition::Before => "-pre",
                InstPosition::After => "-post",
            }
        )
    }
}

impl ProgPoint {
    /// Create a new ProgPoint before or after the given instruction.
    #[inline(always)]
    pub fn new(inst: Inst, pos: InstPosition) -> Self {
        let bits = ((inst.0 as u32) << 1) | (pos as u8 as u32);
        Self { bits }
    }

    /// Create a new ProgPoint before the given instruction.
    #[inline(always)]
    pub fn before(inst: Inst) -> Self {
        Self::new(inst, InstPosition::Before)
    }

    /// Create a new ProgPoint after the given instruction.
    #[inline(always)]
    pub fn after(inst: Inst) -> Self {
        Self::new(inst, InstPosition::After)
    }

    /// Get the instruction that this ProgPoint is before or after.
    #[inline(always)]
    pub fn inst(self) -> Inst {
        // Cast to i32 to do an arithmetic right-shift, which will
        // preserve an `Inst::invalid()` (which is -1, or all-ones).
        Inst::new(((self.bits as i32) >> 1) as usize)
    }

    /// Get the "position" (Before or After) relative to the
    /// instruction.
    #[inline(always)]
    pub fn pos(self) -> InstPosition {
        match self.bits & 1 {
            0 => InstPosition::Before,
            1 => InstPosition::After,
            _ => unreachable!(),
        }
    }

    /// Get the "next" program point: for After, this is the Before of
    /// the next instruction, while for Before, this is After of the
    /// same instruction.
    #[inline(always)]
    pub fn next(self) -> ProgPoint {
        Self {
            bits: self.bits + 1,
        }
    }

    /// Get the "previous" program point, the inverse of `.next()`
    /// above.
    #[inline(always)]
    pub fn prev(self) -> ProgPoint {
        Self {
            bits: self.bits - 1,
        }
    }

    /// Convert to a raw encoding in 32 bits.
    #[inline(always)]
    pub fn to_index(self) -> u32 {
        self.bits
    }

    /// Construct from the raw 32-bit encoding.
    #[inline(always)]
    pub fn from_index(index: u32) -> Self {
        Self { bits: index }
    }

    #[inline(always)]
    pub fn invalid() -> Self {
        Self::before(Inst::new(usize::MAX))
    }
}

/// An instruction to insert into the program to perform some data movement.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum Edit {
    /// Move one allocation to another. Each allocation may be a
    /// register or a stack slot (spillslot). However, stack-to-stack
    /// moves will never be generated.
    ///
    /// `Move` edits will be generated even if src and dst allocation
    /// are the same if the vreg changes; this allows proper metadata
    /// tracking even when moves are elided.
    Move { from: Allocation, to: Allocation },
}

/// Wrapper around either an original instruction or an inserted edit.
#[derive(Clone, Debug)]
pub enum InstOrEdit<'a> {
    Inst(Inst),
    Edit(&'a Edit),
}

/// Iterator over the instructions and edits in a block.
pub struct OutputIter<'a> {
    /// List of edits starting at the first for the current block.
    edits: &'a [(ProgPoint, Edit)],

    /// Remaining instructions in the current block.
    inst_range: InstRange,
}

impl<'a> Iterator for OutputIter<'a> {
    type Item = InstOrEdit<'a>;

    fn next(&mut self) -> Option<InstOrEdit<'a>> {
        // There can't be any edits after the last instruction in a block, so
        // we don't need to worry about that case.
        if self.inst_range.len() == 0 {
            return None;
        }

        // Return any edits that happen before the next instruction first.
        let next_inst = self.inst_range.first();
        if let Some((edit, remaining_edits)) = self.edits.split_first() {
            if edit.0 <= ProgPoint::before(next_inst) {
                self.edits = remaining_edits;
                return Some(InstOrEdit::Edit(&edit.1));
            }
        }

        self.inst_range = self.inst_range.rest();
        Some(InstOrEdit::Inst(next_inst))
    }
}

/// A machine environment tells the register allocator which registers
/// are available to allocate and what register may be used as a
/// scratch register for each class, and some other miscellaneous info
/// as well.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct MachineEnv {
    /// Preferred physical registers for each class. These are the
    /// registers that will be allocated first, if free.
    ///
    /// If an explicit scratch register is provided in `scratch_by_class` then
    /// it must not appear in this list.
    pub preferred_regs_by_class: [PRegSet; 3],

    /// Non-preferred physical registers for each class. These are the
    /// registers that will be allocated if a preferred register is
    /// not available; using one of these is considered suboptimal,
    /// but still better than spilling.
    ///
    /// If an explicit scratch register is provided in `scratch_by_class` then
    /// it must not appear in this list.
    pub non_preferred_regs_by_class: [PRegSet; 3],

    /// Optional dedicated scratch register per class. This is needed to perform
    /// moves between registers when cyclic move patterns occur. The
    /// register should not be placed in either the preferred or
    /// non-preferred list (i.e., it is not otherwise allocatable).
    ///
    /// Note that the register allocator will freely use this register
    /// between instructions, but *within* the machine code generated
    /// by a single (regalloc-level) instruction, the client is free
    /// to use the scratch register. E.g., if one "instruction" causes
    /// the emission of two machine-code instructions, this lowering
    /// can use the scratch register between them.
    ///
    /// If a scratch register is not provided then the register allocator will
    /// automatically allocate one as needed, spilling a value to the stack if
    /// necessary.
    pub scratch_by_class: [Option<PReg>; 3],

    /// Some `PReg`s can be designated as locations on the stack rather than
    /// actual registers. These can be used to tell the register allocator about
    /// pre-defined stack slots used for function arguments and return values.
    ///
    /// `PReg`s in this list cannot be used as an allocatable or scratch
    /// register.
    pub fixed_stack_slots: Vec<PReg>,
}

/// The output of the register allocator.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub struct Output {
    /// How many spillslots are needed in the frame?
    pub num_spillslots: usize,

    /// Edits (insertions or removals). Guaranteed to be sorted by
    /// program point.
    pub edits: Vec<(ProgPoint, Edit)>,

    /// PLIRON: for each entry of `edits`, the vreg its destination holds,
    /// when the allocator knows it (moves the parallel-move resolver adds
    /// through a scratch location have none). Empty from the fast allocator.
    pub edit_vregs: Vec<Option<VReg>>,

    /// Allocations for each operand. Mapping from instruction to
    /// allocations provided by `inst_alloc_offsets` below.
    pub allocs: Vec<Allocation>,

    /// Allocation offset in `allocs` for each instruction.
    pub inst_alloc_offsets: Vec<u32>,

    /// Debug info: a labeled value (as applied to vregs by
    /// `Function::debug_value_labels()` on the input side) is located
    /// in the given allocation from the first program point
    /// (inclusive) to the second (exclusive). Guaranteed to be sorted
    /// by label and program point, and the ranges are guaranteed to
    /// be disjoint.
    pub debug_locations: Vec<(u32, ProgPoint, ProgPoint, Allocation)>,

    /// Internal stats from the allocator.
    pub stats: ion::Stats,
}

impl Output {
    /// Get the allocations assigned to a given instruction.
    pub fn inst_allocs(&self, inst: Inst) -> &[Allocation] {
        let start = self.inst_alloc_offsets[inst.index()] as usize;
        let end = if inst.index() + 1 == self.inst_alloc_offsets.len() {
            self.allocs.len()
        } else {
            self.inst_alloc_offsets[inst.index() + 1] as usize
        };
        &self.allocs[start..end]
    }

    /// Returns an iterator over the instructions and edits in a block, in
    /// order.
    pub fn block_insts_and_edits(&self, func: &impl Function, block: Block) -> OutputIter<'_> {
        let inst_range = func.block_insns(block);

        let edit_idx = self
            .edits
            .binary_search_by(|&(pos, _)| {
                // This predicate effectively searches for a point *just* before
                // the first ProgPoint. This never returns Ordering::Equal, but
                // binary_search_by returns the index of where it would have
                // been inserted in Err.
                if pos < ProgPoint::before(inst_range.first()) {
                    core::cmp::Ordering::Less
                } else {
                    core::cmp::Ordering::Greater
                }
            })
            .unwrap_err();

        let edits = &self.edits[edit_idx..];
        OutputIter { inst_range, edits }
    }
}

/// An error that prevents allocation.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "enable-serde", derive(Serialize, Deserialize))]
pub enum RegAllocError {
    /// Critical edge is not split between given blocks.
    CritEdge(Block, Block),
    /// Invalid SSA for given vreg at given inst: multiple defs or
    /// illegal use. `inst` may be `Inst::invalid()` if this concerns
    /// a block param.
    SSA(VReg, Inst),
    /// Invalid basic block: does not end in branch/ret, or contains a
    /// branch/ret in the middle, or the VReg ids do not start at zero
    /// or aren't numbered sequentially.
    BB(Block),
    /// Invalid branch: operand count does not match sum of block
    /// params of successor blocks, or the block ids do not start at
    /// zero or aren't numbered sequentially.
    Branch(Inst),
    /// A VReg is live-in on entry; this is not allowed.
    EntryLivein,
    /// A branch has non-blockparam arg(s) and at least one of the
    /// successor blocks has more than one predecessor, forcing
    /// edge-moves before this branch. This is disallowed because it
    /// places a use after the edge moves occur; insert an edge block
    /// to avoid the situation.
    DisallowedBranchArg(Inst),
    /// Too many pinned VRegs + Reg-constrained Operands are live at
    /// once, making allocation impossible.
    TooManyLiveRegs,
    /// Too many operands on a single instruction (beyond limit of
    /// 2^16 - 1).
    TooManyOperands,
}

impl core::fmt::Display for RegAllocError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl core::error::Error for RegAllocError {}

/// Run the allocator.
pub fn run<F: Function>(
    func: &F,
    env: &MachineEnv,
    options: &RegallocOptions,
) -> Result<Output, RegAllocError> {
    match options.algorithm {
        Algorithm::Ion => {
            let mut ctx = Ctx::default();
            run_with_ctx(func, env, options, &mut ctx)?;
            Ok(ctx.output)
        }
        Algorithm::Fastalloc => {
            fastalloc::run(func, env, options.verbose_log, options.validate_ssa)
        }
        Algorithm::Greedy => greedy::run(func, env, options.verbose_log, options.validate_ssa),
        Algorithm::Mcts => {
            match greedy::run_mcts(func, env, options.verbose_log, options.validate_ssa)? {
                Some(out) => Ok(out),
                None => {
                    let mut ctx = Ctx::default();
                    ion::run(func, env, &mut ctx, options.verbose_log, options.validate_ssa)?;
                    Ok(ctx.output)
                }
            }
        }
    }
}

/// PLIRON: `PLIRON_RA_ALGO_FNS=lo..hi` (per-mille of the function-content hash,
/// `color_fn_mille`) keeps `greedy`/`mcts` to the functions in that slice; the
/// rest go through ion. For bisecting a miscompile by function
/// (`harness/ra_colorbisect.py`).
fn algorithm_for<F: Function>(func: &F, algo: Algorithm) -> Algorithm {
    #[cfg(feature = "std")]
    if matches!(algo, Algorithm::Greedy | Algorithm::Mcts) {
        if let Ok(v) = std::env::var("PLIRON_RA_ALGO_FNS") {
            if let Some((lo, hi)) = v.split_once("..") {
                if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<u64>(), hi.trim().parse::<u64>()) {
                    let m = color_fn_mille(func);
                    if !(lo <= m && m < hi) {
                        return Algorithm::Ion;
                    }
                }
            }
        }
    }
    let _ = func;
    algo
}

/// Run the allocator with reusable context.
///
/// Return value points to `ctx.output` that can be alternatively `std::mem::take`n.
pub fn run_with_ctx<'a, F: Function>(
    func: &F,
    env: &MachineEnv,
    options: &RegallocOptions,
    ctx: &'a mut Ctx,
) -> Result<&'a Output, RegAllocError> {
    match algorithm_for(func, options.algorithm) {
        Algorithm::Ion => ion::run(func, env, ctx, options.verbose_log, options.validate_ssa)?,
        Algorithm::Fastalloc => {
            ctx.output = fastalloc::run(func, env, options.verbose_log, options.validate_ssa)?
        }
        Algorithm::Greedy => {
            ctx.output = greedy::run(func, env, options.verbose_log, options.validate_ssa)?
        }
        Algorithm::Mcts => {
            match greedy::run_mcts(func, env, options.verbose_log, options.validate_ssa)? {
                Some(out) => ctx.output = out,
                None => ion::run(func, env, ctx, options.verbose_log, options.validate_ssa)?,
            }
        }
    }
    Ok(&ctx.output)
}

#[derive(Clone, Copy, Debug, Default)]
pub enum Algorithm {
    #[default]
    Ion,
    Fastalloc,
    /// PLIRON: greedy + use-cluster / region split (LLVM SplitKit-shaped).
    Greedy,
    /// PLIRON: greedy emit + Gumbel/PUCT home search (`mcts_ra`; sims via
    /// `PLIRON_RA_MCTS_SIMS`, branching via `PLIRON_RA_MCTS_TOPM`).
    Mcts,
}

/// PLIRON: the per-mille slot (`0..1000`) of a function's content hash that
/// `PLIRON_RA_COLOR_FNS=lo..hi` tests (`harness/ra_colorbisect.py`).
#[cfg(feature = "std")]
pub fn color_fn_mille<F: Function>(func: &F) -> u64 {
    greedy::fn_hash(func) % 1000
}

/// PLIRON: `PLIRON_RA_ALGO=ion|greedy|fast|mcts` — which `Algorithm` Cranelift
/// selects (default ion).
pub fn ra_algo_from_env() -> Algorithm {
    #[cfg(feature = "std")]
    {
        match std::env::var("PLIRON_RA_ALGO").as_deref() {
            Ok("greedy") => Algorithm::Greedy,
            Ok("fast") | Ok("fastalloc") => Algorithm::Fastalloc,
            Ok("mcts") => Algorithm::Mcts,
            _ => Algorithm::Ion,
        }
    }
    #[cfg(not(feature = "std"))]
    Algorithm::Ion
}

/// Options for allocation.
#[derive(Clone, Copy, Debug, Default)]
pub struct RegallocOptions {
    /// Add extra verbosity to debug logs.
    pub verbose_log: bool,

    /// Run the SSA validator before allocating registers.
    pub validate_ssa: bool,

    /// The register allocation algorithm to be used.
    pub algorithm: Algorithm,
}

pub(crate) trait VecExt<T> {
    /// Fills `self` with `value` up to `len` and return the mutable slice to the values.
    fn repopulate(&mut self, len: usize, value: T) -> &mut [T]
    where
        T: Clone;
    /// Clears the `self` and returns a mutable reference to it.
    fn cleared(&mut self) -> &mut Self;
    /// Makes sure `self` is empty and has at least `cap` capacity.
    fn preallocate(&mut self, cap: usize) -> &mut Self;
}

impl<T> VecExt<T> for Vec<T> {
    fn repopulate(&mut self, len: usize, value: T) -> &mut [T]
    where
        T: Clone,
    {
        self.clear();
        self.resize(len, value);
        self
    }

    fn cleared(&mut self) -> &mut Self {
        self.clear();
        self
    }

    fn preallocate(&mut self, cap: usize) -> &mut Self {
        self.clear();
        self.reserve(cap);
        self
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Bump(Rc<bumpalo::Bump>);

impl Bump {
    pub(crate) fn get_mut(&mut self) -> Option<&mut bumpalo::Bump> {
        Rc::get_mut(&mut self.0)
    }
}

// Simply delegating because `Rc<bumpalo::Bump>` does not implement `Allocator`.
unsafe impl allocator_api2::alloc::Allocator for Bump {
    fn allocate(
        &self,
        layout: core::alloc::Layout,
    ) -> Result<core::ptr::NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        self.0.deref().allocate(layout)
    }

    unsafe fn deallocate(&self, ptr: core::ptr::NonNull<u8>, layout: core::alloc::Layout) {
        self.0.deref().deallocate(ptr, layout);
    }

    fn allocate_zeroed(
        &self,
        layout: core::alloc::Layout,
    ) -> Result<core::ptr::NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        self.0.deref().allocate_zeroed(layout)
    }

    unsafe fn grow(
        &self,
        ptr: core::ptr::NonNull<u8>,
        old_layout: core::alloc::Layout,
        new_layout: core::alloc::Layout,
    ) -> Result<core::ptr::NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        self.0.deref().grow(ptr, old_layout, new_layout)
    }

    unsafe fn grow_zeroed(
        &self,
        ptr: core::ptr::NonNull<u8>,
        old_layout: core::alloc::Layout,
        new_layout: core::alloc::Layout,
    ) -> Result<core::ptr::NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        self.0.deref().grow_zeroed(ptr, old_layout, new_layout)
    }

    unsafe fn shrink(
        &self,
        ptr: core::ptr::NonNull<u8>,
        old_layout: core::alloc::Layout,
        new_layout: core::alloc::Layout,
    ) -> Result<core::ptr::NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        self.0.deref().shrink(ptr, old_layout, new_layout)
    }
}

#[cfg(test)]
mod tests {
    use super::{PReg, PRegSet, RegClass::*};

    #[test]
    fn preg_set_len() {
        let mut set = PRegSet::empty();
        assert_eq!(set.len(), 0);

        set.add(PReg::new(3, Int));
        assert_eq!(set.len(), 1);
        set.add(PReg::new(3, Int));
        assert_eq!(set.len(), 1);

        set.add(PReg::new(4, Int));
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn preg_set_max_preg() {
        let mut set = PRegSet::empty();
        assert_eq!(set.max_preg(), None);

        set.add(PReg::new(3, Int));
        assert_eq!(set.max_preg(), Some(PReg::new(3, Int)));

        set.add(PReg::new(4, Int));
        assert_eq!(set.max_preg(), Some(PReg::new(4, Int)));

        set.add(PReg::new(2, Int));
        assert_eq!(set.max_preg(), Some(PReg::new(4, Int)));
    }

    #[test]
    fn preg_set_new_up_to() {
        for class in [Int, Float, Vector] {
            let p0 = PReg::new(0, class);
            let p1 = PReg::new(1, class);
            let p2 = PReg::new(2, class);
            let p3 = PReg::new(3, class);
            {
                let mut set = PRegSet::empty();
                set.add_up_to(p1);
                assert!(set.contains(p0));
                assert!(!set.contains(p1));
            }
            {
                let mut set = PRegSet::empty();
                set.add_up_to(p0);
                assert!(!set.contains(p0));
            }
            {
                let mut set = PRegSet::empty();
                set.add_up_to(p3);
                assert!(set.contains(p0));
                assert!(set.contains(p1));
                assert!(set.contains(p2));
                assert!(!set.contains(p3));
            }
            for i in 1..64 {
                let mut set = PRegSet::empty();
                set.add_up_to(PReg::new(i, class));
                assert!(set.contains(p0));
                assert!(set.contains(PReg::new(i - 1, class)));
                assert!(!set.contains(PReg::new(i, class)));
            }
        }
    }
}
