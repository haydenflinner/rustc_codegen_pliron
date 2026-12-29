//! One-shot parse of the `PLIRON_*` environment.
//!
//! `std::env::var` takes a global lock per call, and passes gate
//! per-function — reads here are HashMap lookups after a single parse.
//! Semantics match the old inline reads exactly: gate vars default on
//! unless `=0`, debug flags are presence-checked, opt-ins compare `=1`.

pub mod jearena;
pub mod target;

use rustc_hash::FxHashMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct PassConfig {
    /// Every `PLIRON_*` var present in the environment (raw values).
    values: FxHashMap<String, String>,
    /// `PLIRON_PIPELINE=a,b,c` — explicit CLIF-step order/selection.
    pub pipeline: Option<Vec<String>>,
}

/// Opt-in flags that are on by default: an unset variable reads as `1`.
/// `PLIRON_X=0` (any value but `1`) turns one off. Applied once, when the
/// config is parsed, so every `env_is(X, "1")` read site sees the same
/// value: the table is the single source of the default, and the kill
/// switch reaches every site by construction. Read with `env_is`/`get`,
/// never `env_set` (presence would count `=0` as on). The vendored
/// Cranelift reads `PLIRON_REMAT_SADDR`, `PLIRON_REMATCALL`,
/// `PLIRON_EDGEDEDUP`, `PLIRON_NARROWEXT`, `PLIRON_EDGEMERGE`,
/// `PLIRON_EPIMERGE`, `PLIRON_BJALIAS`, `PLIRON_TBNZ_IREDUCE`,
/// `PLIRON_EDITPAIR`, `PLIRON_MCP`, `PLIRON_MCPBB`, `PLIRON_CCMP` and
/// `PLIRON_JT_NARROW`, `PLIRON_SIBCALL`, `PLIRON_A64_HALFCLOB`,
/// `PLIRON_BUMPHOIST_INLOOP`, `PLIRON_X64_ANYMEM`, `PLIRON_X64_FMADDSUB`,
/// `PLIRON_EGSAFE_I128`, `PLIRON_MULHI_ONEUSE`, `PLIRON_CINC`, `PLIRON_NEGNOT`, `PLIRON_EXITPOST`, `PLIRON_TSTMASK`, `PLIRON_VNOT`, `PLIRON_VSELECT_MASK` (default on; wasm and x64 `<128`-bit keep the scalar fallback), `PLIRON_ELAB_CONST_HOIST`, `PLIRON_LDZEXT`, `PLIRON_ELABKEEP_FC`, `PLIRON_A64_UHADD`, `PLIRON_A64_FCVTAU`, `PLIRON_A64_UABD`, `PLIRON_A64_PMULL_LANE`, `PLIRON_A64_UABDL`, `PLIRON_A64_NARROWADD`, `PLIRON_EDITPAIR_SORT`, `PLIRON_A64_FLAGDUP`, `PLIRON_A64_NEGSHL`, `PLIRON_A64_ADDLSL1`, `PLIRON_A64_BITBIF`, `PLIRON_A64_SHIFTREG`, `PLIRON_A64_TLSOUT`, `PLIRON_A64_ATOMFREE`, `PLIRON_REMAT_SADDR_IDX`, `PLIRON_ELABKEEP_EXACT`, `PLIRON_ELABKEEP_ADDR`, `PLIRON_XORSEL`, `PLIRON_ROTVAR`, `PLIRON_SHIFT_NEG`, `PLIRON_UEXT32_ALU`, `PLIRON_A64_DIV_NONZERO`, `PLIRON_PREIDX`, `PLIRON_AMODESHARE_ISHL`, `PLIRON_A64_POPCNT_VEC`, `PLIRON_A64_LEAF_NOFP` and `PLIRON_SHRINKWRAP_FRAME` (aarch64; its unset value is mode `2`), `PLIRON_X64_SSE2SHUF` (x86-64 without SSSE3), `PLIRON_X64_ANDZF` (x86-64), and the vendored
/// waffle `PLIRON_WASM_MAXSSA_CUTALIAS`, `PLIRON_WCOAL_VAL`, `PLIRON_WBACKBRIF`, `PLIRON_WTHREAD`,
/// `PLIRON_WTREE_EFFECT`, `PLIRON_WDCE`, `PLIRON_WIVREBASE`
/// (and `PLIRON_WBRIF`, whose unset value is the `lean` mode), and
/// `pliron-wasm-ld` `PLIRON_WASM_ICF` and `PLIRON_WASM_DATAMERGE`, read them
/// itself and
/// defaults them the same way (on unless `=0`; EDGEMERGE/EPIMERGE take
/// their mode default when unset). Validation: docs/history/2026-10-27-defaults.md,
/// 2026-10-28-overnight.md.
// r[impl par.cfg.defaults]
pub const DEFAULT_ON: &[&str] = &[
    // 2026-12-28: fold contiguous chains of `insertlane(load.T)` into wide
    // vector loads (`pliron-clif-opt/src/ldmerge.rs::merge_insertlane_loads`).
    // Verified on Linux x86-64 AVX2/FMA/F16C `cubek` `gemm_cpu`:
    // `matmul_entry_lhs_f32` `77,392 -> 65,648 B` (`-11,744 B`, `-15.2%`;
    // `16,383 -> 14,206` insns, `4,645 -> 4,184` spills); combined with
    // `PLIRON_SLP_W256`: `77,392 -> 61,384 B` (`-20.7%`, `-3,098i`, `-877`
    // spills), `Simple Unit f32` `Square 1536³` `143.4 -> 103.7 ms` (`0.72x`),
    // `Square 1024³` `85.6 -> 61.9 ms` (`0.72x`). `image`/`rayon`/`ripgrep`:
    // 0 changed fns, exact checksums. Off switch: `PLIRON_INSLOAD=0`.
    "PLIRON_INSLOAD",
    // 2026-12-28: allow store-seeded SLP to emit native 256-bit `f32x8`
    // trees (`load`/`splat`/`vconst`/`fadd`/`fsub`/`fmul`/`fdiv`/`fma`/
    // `store`) on x86-64 AVX2 (`X64_WIDE_VECTOR_BITS >= 256`). Verified on
    // Linux x86-64 AVX2/FMA/F16C `cubek` `gemm_cpu`: `matmul_entry_lhs_f32`
    // `77,392 -> 73,288 B` (`16,383 -> 15,495` insns, `4,645 -> 4,219`
    // spills), `bf16` `46,480 -> 43,040 B` (`-761i`, `-395` spills), `f16`
    // `82,368 -> 79,440 B` (`-497i`, `-382` spills); `Simple Unit f32`:
    // `Rect 512³` `5.5 -> 4.1 ms` (`0.75x`), `Square 1536³` `143.4 -> 111.8 ms`
    // (`0.78x`), `Square 1024³` `85.6 -> 64.7 ms` (`0.76x`). `image`/`rayon`/
    // `ripgrep`: 0 changed fns, exact checksums. Off switch: `PLIRON_SLP_W256=0`.
    "PLIRON_SLP_W256",
    // 2026-12-28: fold a full-width `insertlane` chain of
    // `fma(shared_a, w_k, extractlane(prev, k))` into a single vector
    // `fma(splat(shared_a), wvec, acc)` (`pliron-clif-opt/src/ldmerge.rs`).
    // Verified on `tourn` `enclosure-net` `N=64` (`enclosure-champion.mpk`,
    // `max|d| = 0.00e+00` vs LLVM): `direct_conv2d_..._nin_1_nout_16`
    // (`conv27`) `297 -> 271` insns, `47 -> 46` spills, `0 -> 4` `fmla.4s`,
    // `16 -> 0` scalar `fmadd`, `1584 -> 1480 B`, runtime `30.85 -> 14.62 ms`
    // (`2.29x -> 1.08x`, 2.11x faster; med `46.49 -> 19.37 ms`). Only 1/28
    // kernels changed. Off switch: `PLIRON_INSFMA=0`.
    "PLIRON_INSFMA",
    // 2026-12-28: peel `icmp ne/eq (zext <N x i1> inner to <N x iK>), zero`
    // inside `vselect_fuse` (`pliron-clif-lower/src/scalarize.rs`), matching
    // LLVM InstCombine so `<16 x f32>` `relu` / `add+relu` lower to NEON
    // `fcmge.4s + bit.16b` instead of scalarizing all 16 lanes. Verified on
    // `tourn` `enclosure-net` `N=64` (exact `enclosure-champion.mpk` weights,
    // `max|d| = 0.00e+00` vs LLVM): `relu` `elemwise_fuse_39fd86e1` `1440 ->
    // 672 B` (`269 -> 78` insns, `48 -> 7` spills, `24 -> 0` `umov.b`, `0 ->
    // 4` `fcmge.4s`), `add+relu` `elemwise_fuse_a3c47959` `1592 -> 864 B`
    // (`308 -> 125` insns, beating LLVM's `128`; `54 -> 11` spills, `24 -> 0`
    // `umov.b`). Off switch: `PLIRON_VSELECT_ZEXT_PEEL=0`.
    "PLIRON_VSELECT_ZEXT_PEEL",
    // 2026-12-28 (`docs/history/2026-12-28-align16-spillvec-x64.md`):
    // Cap internal `spill_vec` and `shuffle256_memory` scratch slots at 16 B
    // on x86-64 (`with_notrap()` clearing `aligned`; `isa/x64/lower.isle`
    // emits unaligned `movdqu`/`vmovups` for all 128/256/512-bit vector
    // accesses). Verified on Linux x86-64 AVX2/FMA/F16C zero-LLVM `cubek`
    // `gemm_cpu`: `realign` (`and $-0x20`) `8 -> 0` across all four
    // `unit_composition_kernel_*` objects; `f32` `vo_8` insns `-22%` to
    // `-24%`, frames `1984/1952 -> 1088/1056 B` (`-45%`), `vmovups` stores
    // `85 -> 34` (`-60%`), loads `78 -> 30` (`-62%`), non-overlapping
    // speedups `2.35x` (`Square b=2 1024³`) and `1.44x` (`Square b=1 1536³`);
    // `f16` `vo_16` frames `768/848 -> 304/336 B` (`-60%`). Test:
    // `align16_spillvec_x64.rs` (bidirectional on x86-64). Off switch:
    // `PLIRON_ALIGN16_SPILLVEC_X64=0`.
    "PLIRON_ALIGN16_SPILLVEC_X64",
    // 2026-12-27 (`docs/history/2026-12-27-align16-spillvec-a64.md`):
    // Cap non-escaping over-aligned (>16 B) local `AllocaOp` and internal
    // `spill_vec` scratch slots at 16 B on AArch64 (`with_notrap()` clearing
    // `aligned`), eliminating `band(iadd(stack_addr, align-1), -align)` that
    // hid CubeCL tile-DSL `f16`/`bf16` dynamic `extractelement` scratch slots
    // from `slotprom`/`loadfwd`/`dse`. Latest-master `CpuGemm (tile-DSL CPU)`
    // beats LLVM on all 6 `f16`/`bf16` rows: `b=2 1024³` `f16` `40.85 ->
    // 19.68 ms` (`0.93x` LLVM), `bf16` `40.27 -> 19.44 ms` (`0.77x`/`0.93x`
    // quiet LLVM); `b=1 512³` `f16` `2.56 -> 1.21 ms` (`0.90x`), `bf16`
    // `2.62 -> 1.28 ms` (`0.95x`); `b=1 1536³` `f16` `73.83 -> 32.78 ms`
    // (`0.88x`), `bf16` `76.27 -> 32.76 ms` (`0.90x`); `str` `69-72 -> 4`,
    // `fcvtl`/`fcvtl2` `40 -> 12`. `popular-10`: 10/10 exact checksums,
    // `blake3 -0.01M`, 9/10 exact `0.00M`. Test: `align16_local_a64.rs`
    // (3/3, bidirectional). Off switch: `PLIRON_ALIGN16_LOCAL_A64=0`.
    "PLIRON_ALIGN16_LOCAL_A64",
    // 2026-12-27 (`docs/history/2026-12-27-vselect-fpromote-flip.md`):
    // Pack 4 adjacent `fpromote.f32(load.f16)` lanes into `load.f16x4` +
    // `fvpromote_f16.f32x4` (`fcvtl.4s, .4h` baseline ARMv8.0-A NEON).
    // Gated to `p.target.is_aarch64()` in `pipeline.rs` (false on x64/wasm).
    // Latest-master CubeCL `Simple Unit (max tile)` f16: `b=2 1024³`
    // `424.5 -> 36.7 ms` (11.6x faster, 0.66x LLVM `55.96 ms`), `b=1 1536³`
    // `309.5 -> 62.3 ms` (5.0x faster, 1.20x LLVM). Paired with vendored
    // default-on `PLIRON_VSELECT_MASK` (`opts.rs`, `scalarize.rs`, `lower.rs`;
    // wasm and `<128`-bit x64 keep the scalar fallback): CubeCL
    // `sum_whole_tensor` `1x16777216` f16 `6.54 -> 1.13 ms` (5.80x, 0.52x LLVM),
    // f32 `6.09 -> 2.00 ms` (3.05x, 1.33x LLVM), `CpuGemm` f32 `b=2 1024³`
    // `61.1 -> 50.6 ms` (0.94x LLVM); 2026-12-28 x86-64 `popular-10` exact
    // `+0.001M` (`-32 B` `.text`, 0 regressions, 10/10 exact). Off switches:
    // `PLIRON_SLP_FPROMOTE=0`, `PLIRON_VSELECT_MASK=0`.
    "PLIRON_SLP_FPROMOTE",
    // 2026-12-27 (`docs/history/2026-12-27-eh-gate-and-a64-leaf-nofp.md`):
    // Gate native `.eh_frame`/`__eh_frame`/`.pdata` emission and Cranelift's
    // `unwind_info` ISA flag on `unwind || sess.must_emit_unwind_tables()`
    // instead of emitting unconditionally (`cgupool.rs`, `lib.rs`,
    // `cgucache.rs`). Matches stock rustc: omits unwind tables on
    // `-Cpanic=abort` when `must_emit_unwind_tables()` is false (`-Cforce-
    // unwind-tables=no`, or targets without `default_uwtable`/`requires_uwtable`
    // such as macOS/Linux AArch64 and `no_std`), while preserving them for
    // `-Cpanic=unwind` (even under `-Cforce-unwind-tables=no`, since `emit_eh`
    // is per-CGU), `-Cforce-unwind-tables=yes`, `default_uwtable`, and
    // `requires_uwtable` (Windows x64). `ehomit` object: 1,592 -> 1,264 B
    // (-20.6%, 0 B __eh_frame vs stock 1,392 B). Paired with vendored
    // `PLIRON_A64_LEAF_NOFP` (default on in `aarch64/abi.rs`: -560 insns /
    // -2,240 B across 140/296 CubeCL leaves; CubeCL card 114, object size
    // 1.044x, `cubecl-cpu` 1,068/1,068 in 19 s). Tests: `test.sh` `ehomit`,
    // `a64_leaf_nofp.rs`. Off switches: `PLIRON_OMIT_EH=0`,
    // `PLIRON_A64_LEAF_NOFP=0`.
    "PLIRON_OMIT_EH",
    // 2026-12-26 (`docs/history/2026-12-26-inliner-precision-audit.md`):
    // Two Pass 1 vs Pass 2 cost-model precision fixes in `inline.rs`
    // (`twopass=2`):
    // 1. `PLIRON_INLINE_TWOPASS_WARMLEAF`: re-evaluate `warm_leaf` loop-bonus
    //    eligibility using the already-computed clean `lc.n` (zero extra IR
    //    walks), rescuing warm-call-sparse loop helpers whose raw MIR
    //    alloca/lifetime/br scaffolding exceeded Pass 1's raw `nwarm_ops` /
    //    `fanin` check (`scan_containers` 581->295, `scan_code_fence`
    //    991->182). Non-loop `fanin` and `freeframe` guards remain unchanged.
    // 2. `PLIRON_INLINE_TWOPASS_ZW_WARMOPS`: check `ci.nwarm_ops <= limit`
    //    instead of raw `ci.n <= limit` for `twopass_zero_warm` so dead
    //    `noreturn` panic-block ops do not disqualify zero-warm-call leaves
    //    (`FirstPass::pop`: `n=344`, `nwarm_ops=312`) from waiving `CALL_OP_W`
    //    on cold panic calls.
    // Paired x86-64 exact-callgrind 18/18 sweep (18/18 checksums/stdouts exact):
    // - Heldout-8: `-2,324,656` net Ir, geomean `0.9982x -> 0.9929x`, `.text`
    //   `+25.3 KB`, 0 regressions > `+0.08%` (`pulldown-cmark` `-1,430,555` /
    //   `-2.80%` to `1.0093x`, `rust-protobuf` `-903,952` / `-1.31%` to
    //   `0.9747x` with `.text -84 B`, `rust-json -13k`, `rust-html-rewriter
    //   -5.6k`, `blake3-scalar`/`rust-compression`/`regex` flat, `blind-sig
    //   +25.7k` / `+0.08%`).
    // - Popular-10: `-112` net Ir, 0 regressions (`ripgrep -1.3k`, `tokio -21`,
    //   `rayon -1`, `httparse`/`sha2`/`zstd`/`csv`/`image`/`arrow` exact `+0`,
    //   `blake3 +1.2k` / `+0.00%`; `.text +0 B` on 7/10 crates).
    // - `syn` SIZ unchanged (`0.71x -> 0.71x`).
    // Test: `twopass_warmleaf_and_zw_warmops_rescue_scaffolded_loop_leaf`.
    // Off switches: `PLIRON_INLINE_TWOPASS_WARMLEAF=0`,
    // `PLIRON_INLINE_TWOPASS_ZW_WARMOPS=0`.
    "PLIRON_INLINE_TWOPASS_WARMLEAF",
    "PLIRON_INLINE_TWOPASS_ZW_WARMOPS",
    // 2026-12-26 (`docs/history/2026-12-26-html-rewriter-x64-sweep.md`):
    // x86-64 heldout (6 det.) + popular (10/10) exact-callgrind sweep (119/119
    // OK, `csv` `visit_map` exact 0 across all 7 sides):
    // - `PLIRON_SWITCHADAPT`: -348,502 det. heldout (-348.7k html, -3,648 B
    //   .text), -1 pulldown, -164 ripgrep, 0 csv. (Wall-time candidate for
    //   `placement.py` on html.)
    // - `PLIRON_X64_ZEXT_UEXT32`: -163,030 det. heldout (-57.6k html, -87.5k
    //   pulldown, -17.9k json), -672 popular, -720 B .text.
    // - `PLIRON_X64_JT_BRANCH`: -335,162 det. heldout (-208.2k html, -126.8k
    //   pulldown), -2,624 B .text across both boards. (Wall-time candidate
    //   for `placement.py` on mixed switches.)
    // - `PLIRON_X64_SWITCH_PRETEST`: -166,253 det. heldout (-117.0k html,
    //   -48.7k pulldown), -74 / -80 B popular.
    // Off switches: `PLIRON_<NAME>=0`. `PLIRON_IVCMP_PEEL` stays default-off
    // (+249,090 regression on pulldown-cmark).
    "PLIRON_SWITCHADAPT",
    "PLIRON_X64_ZEXT_UEXT32",
    "PLIRON_X64_JT_BRANCH",
    "PLIRON_X64_SWITCH_PRETEST",
    // 2026-12-26 (`docs/history/2026-12-26-heldout-x64.md`):
    // Wave 4 (`pulldown-cmark` & x86-64 heldout-8 sub-parity closure):
    // 1. `PLIRON_LOADPRE_BACKEDGE_DOM` (`loadfwd.rs`): when inserting a
    //    compensating load on a back edge `p -> b` (`b` dominates `p`), require
    //    the load's own block `lb` to dominate `p` so upward PRE from a rare
    //    in-loop branch (e.g. `scan_containers` `tag == 27`) never inserts a
    //    per-iteration reload on the hot bypass back edge. Standalone heldout-8
    //    x86-64: `-508k` (6/8 better, 2/8 flat, 0 regressions: `pulldown-cmark`
    //    `-192k` with `scan_containers -288k`, `rust-compression -208k`,
    //    `regex -104k`, `rust-html-rewriter -9k`). Test: `loadpre_backedge_dom.rs`.
    // 2. `PLIRON_INLINE_COLDONCE_HOT` (`inline.rs`): a `#[cold]` single-caller
    //    callee without `#[inline]` does not free-inline into a non-`#[cold]`
    //    caller (keeping `Vec::reserve` small so it inlines into its hot
    //    callers), while preserving `#[cold] -> #[cold]` free inlining
    //    (`do_reserve_and_handle -> finish_grow`), which eliminates 99.93% of
    //    full `COLDONCE`'s `rust-protobuf` regression (`+1.41M -> +954`).
    //    Test: `inline_coldonce_hot.rs`.
    // 3. `PLIRON_MEMFAST_SMALLFN_WARM` (`lower.rs`): exclude `cold_blocks()`
    //    from `MEMFAST_SMALLFN`'s 1024-op budget (cold blocks already skip
    //    runtime-size copy expansion under `MEMFAST_NOCOLD`), eliminating the
    //    `Post::serialize` `MEMFAST_SMALLFN` cliff on `rust-json` (`+446k ->
    //    -49k`). Test: `memfast_smallfn_warm.rs`.
    // Combined exact callgrind: x86-64 heldout-8 **`1.0060x -> 0.9990x`**
    // (sum `0.9988x`, `-442k` below LLVM, `-2.86M` net: `pulldown-cmark`
    // `-2.23M` to `1.0386x`, `rust-html-rewriter -294k`, `rust-compression
    // -210k`, `regex -81k`, `rust-json -49k`, 0 regressions, 8/8 OK); x86-64
    // popular-8 **`-18.00M` net** (`zstd -10.90M`, `ripgrep -4.61M`,
    // `image -2.00M`, `csv -473k`, `sha2 -13k`, `tokio`/`blake3`/`httparse`
    // flat, 0 regressions, 8/8 OK); aarch64 `pulldown-cmark` `-2.14M` (-3.2%
    // instr, -3.7% wall) with `rust-json`/`rust-protobuf` flat and `zstd`
    // `0.9676x`. Off switches: `PLIRON_LOADPRE_BACKEDGE_DOM=0`,
    // `PLIRON_INLINE_COLDONCE_HOT=0`, `PLIRON_MEMFAST_SMALLFN_WARM=0`.
    "PLIRON_LOADPRE_BACKEDGE_DOM",
    "PLIRON_INLINE_COLDONCE_HOT",
    "PLIRON_MEMFAST_SMALLFN_WARM",
    // 2026-12-26 (`docs/history/2026-12-26-heldout-x64.md`):
    // `PLIRON_LOADPRE_DEPTH` (refuse `edge_pre` hoisting when any missing pred
    // or the merge block itself sits at a deeper natural loop nesting depth
    // than the load's block) + `PLIRON_LOADPRE_X64_NORMW` (on x86-64, skip
    // `edge_pre` for scalar integer loads feeding a same-block RMW
    // load+ALU+store to the exact same address, preserving `inc`/`add [mem]`).
    // Resolves the `PLIRON_LOADFWD3` x86-64 split while preserving both halves:
    // popular-8 x86-64 `zstd` -8.72M (-1.44%), `ripgrep` -5.48M (-0.82%),
    // `csv` -276k (-0.03%), `tokio` -195k (-0.07%), `blake3`/`sha2`/`httparse`
    // flat, `image` +84k (+0.02%) (-14.59M net across popular-8); heldout-8
    // x86-64 `1.0088x -> 1.0060x` (`sum` 1.0068x, -1.04M: `regex` -992k to
    // 0.9124x, `pulldown-cmark` -194k to 1.0839x, `blind-sig` -17k,
    // `rust-json` -6k, `rust-protobuf` -4k, `rust-html-rewriter` +46k,
    // `rust-compression` +118k); 16/16 checksums OK. Test: `loadpre_guards.rs`.
    // Off switches: `PLIRON_LOADPRE_DEPTH=0`, `PLIRON_LOADPRE_X64_NORMW=0`.
    "PLIRON_LOADPRE_DEPTH",
    "PLIRON_LOADPRE_X64_NORMW",
    // 2026-12-26 (`docs/history/2026-12-26-heldout-x64.md`):
    // `PLIRON_SROA_CALLREAD` (ir-opt `sroa.rs`) and `PLIRON_SLOTPROM_CALLREAD`
    // (clif-opt `slotprom.rs`) stop promoting store-only slices/fields (zero
    // direct reads in the function) pinned/reached by nonretaining (`nocap`)
    // calls — preventing entry init stores from sinking into per-call loop
    // writebacks + post-call reloads + long-lived loop-carried `stack_addr`s
    // (Rust `FnMut` closure environments like `FirstPass::parse_line`).
    // x86-64 exact callgrind: `pulldown-cmark` 54.58M -> 53.55M (-1,035,075,
    // 1.1087x -> 1.0877x; `FirstPass::parse_line` 7 insns/byte with 2 spills ->
    // 6 insns/byte with 0 spills, frame -56 B, 0 closure writebacks),
    // `rust-html-rewriter` -51k, `blind-sig` -18k, heldout-8 geomean
    // 1.0113x -> 1.0088x (`sum` 1.0097x, -1.09M, 8/8 checksums OK); popular-8
    // x86-64: `zstd` -2.27M (-0.37%), `blake3` -90k (-0.08%), `ripgrep` -25k,
    // `csv`/`httparse`/`tokio`/`image`/`sha2` flat (0 regressions, 8/8 OK).
    // Tests: `sroa_callread_skips_store_only_pin`, `slotprom_callread.rs`.
    // Off switches: `PLIRON_SROA_CALLREAD=0`, `PLIRON_SLOTPROM_CALLREAD=0`.
    "PLIRON_SROA_CALLREAD",
    "PLIRON_SLOTPROM_CALLREAD",
    // 2026-12-26 (`docs/history/2026-12-26-x64-image-wave2.md`):
    // `PLIRON_VEC_ILV_SSE2_GUARD` refuses narrow (`eb < 4`) or `s >= 3`
    // interleave groups on `sse2_only` x86-64 (avoiding the 60-insn software
    // `__cranelift_x86_pshufb` libcall that cost +75.6M on `image`), keeping
    // `s == 2, eb >= 4` (`fft_f64`'s `f64x2`) native SSE2 `punpck*` intact.
    // `PLIRON_SELKNOWN_VEC_PROBE` speculatively folds exit-edge `select`s on
    // a clone inside x86-64 `s_loopvec` and commits ONLY when `loopvec`
    // actually vectorizes a loop (zero perturbation to non-vectorizable
    // loops like `lz4` `compress_internal`, `regex_search`, `num-bigint-dig`).
    // x86-64 exact callgrind: `image` 454.73M -> 434.09M (1.3103x -> 1.2509x,
    // -20.64M: `cast_pixels_by_layout` -18.31M to 2.5% of LLVM,
    // `make_arena_row` -2.26M, 0 `__cranelift_x86_pshufb` calls); `rayon`
    // 79.39M -> 76.76M (-2.63M); `httparse` -0.36M, `arrow` -0.26M, `ripgrep`
    // -0.18M, `sha2`/`zstd`/`csv` 0.00M; 8/8 checksums OK.
    // Test `x64_selknown_ilv.rs`.
    // Off switches: `PLIRON_VEC_ILV_SSE2_GUARD=0`, `PLIRON_SELKNOWN_VEC_PROBE=0`.
    "PLIRON_VEC_ILV_SSE2_GUARD",
    "PLIRON_SELKNOWN_VEC_PROBE",
    // 2026-12-26 (x86-64 image wave 2): `PLIRON_X64_FCVT_INRANGE` lowers
    // dominating-guarded in-range `fcvt_to_uint_sat.{i8,i16,i32}` (and the
    // widened `umax 0` / `umin 255|65535` / `ireduce` form) directly to
    // `cvttss2si`/`cvttsd2si`, dropping the dead `maxss`/`minss` clamp or
    // branchy overflow repair when strictly ordered `brif` bounds prove
    // `val` in `(-1.0, min(max_k + 1, 2^31))` (NaN/+-inf excluded). x86-64
    // exact callgrind: `image` 460.17M -> 454.73M (1.3260x -> 1.3103x,
    // -5.43M: `horizontal_sample` -3.90M, `gaussian_blur_indirect_impl`
    // -1.54M; 100% of post-`roundf` `maxss`/`minss` removed); `arrow`
    // -0.26M, `zstd` 0.00M, `blake3` -4.25M (incl. VROTR_PSHUFB), `csv`
    // 0.00M; all checksums OK. Test `x64_fcvt_inrange.rs`.
    // Off switch: `PLIRON_X64_FCVT_INRANGE=0`.
    "PLIRON_X64_FCVT_INRANGE",
    // 2026-12-26 (`docs/history/2026-12-26-x64-image-blake3.md`): lower
    // byte-aligned 32-bit lane vector rotates `(x >>u r) | (x << l)` for
    // `(r,l)` in `(8,24), (16,16), (24,8)` (through up to two `bitcast`s) to
    // one `pshufb` (SSSE3) / `vpshufb` (AVX2) instead of
    // `movdqa + psrld + pslld + por`. x86-64 exact callgrind: `blake3`
    // 34.46M -> 30.22M (1.1849x -> 1.0391x, -4.24M; `sse41` `pshufb` 0->28,
    // `movdqa` 144->116; `avx2::hash8` `vpshufb` 48->160, `vpsrld/vpslld/vpor`
    // 224/224/248 -> 112/112/136 == LLVM); `sha2`/`ripgrep`/`httparse` flat,
    // checksums OK. Test `x64_vrotr_pshufb.rs`.
    // Off switch: `PLIRON_X64_VROTR_PSHUFB=0`.
    "PLIRON_X64_VROTR_PSHUFB",
    // 2026-12-26 (x86-64 image wave): `PLIRON_X64_FCVT_UWIDEN` lowers
    // `fcvt_from_uint.f32x4(uwiden_{low,high})` directly to `cvtdq2ps` (sign
    // bit guaranteed 0; 1 insn vs 9-insn SSE2 split).
    // `PLIRON_SATCLAMP_X64_NARROW` preserves `umax 0`/`umin 255|65535` on
    // `fcvt_to_uint_sat.i32` feeding `ireduce.{i8,i16}` on x86-64 so
    // `lower.isle` rules 4/5 emit branchless `maxss; minss; cvttss2si`
    // instead of the 9-insn `0x4f000000` scalar sequence. x86-64 exact
    // callgrind: `image` 482.62M -> 461.13M (1.3907x -> 1.3287x, -21.49M:
    // FCVT_UWIDEN -18.94M, SATCLAMP_X64_NARROW -2.55M); `zstd` -0.64M; 9/9
    // fast crates equal checksums and clean. Test `x64_image_fcvt.rs`.
    // Off switches: `PLIRON_X64_FCVT_UWIDEN=0`, `PLIRON_SATCLAMP_X64_NARROW=0`.
    "PLIRON_X64_FCVT_UWIDEN",
    "PLIRON_SATCLAMP_X64_NARROW",
    // 2026-12-26 (`docs/history/2026-12-26-x64-inline-always-tf.md`): allow
    // `#[inline]`/`#[inline(always)]` `#[target_feature]` leaf wrappers (the
    // real `core::core_arch` shape) and `#[inline(always)]` non-feature
    // wrappers blocked from inlining them in bottom-up `ALWAYS_ONLY` (e.g.
    // `blake3::avx2::round`) past the raw-op `PLIRON_INLINE_CALLER_MAX` cap
    // up to 16x, charging accepted leaf wrappers as 1 op instead of pre-SROA
    // scaffolding. Never weakens `tf::inline_ok`. x86-64 exact callgrind:
    // `blake3` 273.90M -> 35.22M (9.42x -> 1.21x, -238.68M; `_mm256_` syms
    // 20 -> 0, `hash8` 98 KB -> 10.3 KB, `callq` 1,154 -> 13, `reject (cap)`
    // 2,294 -> 8); `ripgrep` -0.72M; 10/10 popular crates equal checksums and
    // clean (`image`, `httparse`, `rayon`, `zstd`, `csv` exact 0 delta).
    // Off switch: `PLIRON_INLINE_ALWAYS_TF=0`.
    "PLIRON_INLINE_ALWAYS_TF",
    // 2026-12-26 (`docs/history/2026-12-26-tokio-x64-wave2.md`): tokio x86-64
    // exact callgrind 1.1485x -> 1.1445x (288.12M -> 287.10M, -1.02M, .text
    // -1,044 B), httparse 127.26M -> 126.90M (-360.0k, 1.0181x -> 1.0152x),
    // arrow -262.2k (-17.8 KB .text), ripgrep -235.3k (-3.1 KB .text), csv
    // -36.9k; 10/10 popular crates -1.91M total, -23.6 KB .text, 40/40
    // checksums OK (`image` +11.6k / +0.002%, -744 B .text). Off switches:
    // `=0`. (`PLIRON_X64_TLS_FS` flips default-on in `context.rs`.)
    "PLIRON_STOREMERGE",
    "PLIRON_TLS_IE_BIN",
    // 2026-12-26 (`docs/history/2026-12-26-rayon.md`): cancel offsetting
    // constant displacements in indexed memory addresses
    // (`load ((base - K) + idx) + K` -> `load (base + idx) + 0`) on targets
    // with `[base, idx]` but no `[base, idx, #disp]` (AArch64), when the
    // intermediate `iadd` has no non-memory uses and at most one offset-0 use.
    // rayon exact (2 iters): `sort::recurse` 95.67M -> 92.38M (-3.29M, -136k
    // below LLVM), total 138.02M (1.0050x) -> 134.73M (0.9811x, -2.60M below
    // LLVM; macOS 1.0048x -> 0.9807x instr, 1.0289x -> 1.0087x cycles); 10/10
    // popular crates flat or better (arrow exact 143.70M -> 143.70M),
    // checksums equal, smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`.
    // Test `offcancel.rs`. Off switch: `PLIRON_LOAD_OFFCANCEL=0`.
    "PLIRON_LOAD_OFFCANCEL",
    // 2026-12-26 (`docs/history/2026-12-26-rayon.md`): replace `ivptr`'s
    // back-edge address def in-place with `p + s` (folding `s` into memory
    // offsets and sinking latch-only defs to the latch block), run a late
    // `ivptr`+`ivdown` after `looprot2`/`egraph2`, and shift pre-increment
    // latch `ne` compares in `ivdown` onto the post-decrement counter
    // (`sub; cbnz` with zero live-range copy). rayon exact (2 iters):
    // `insertion_sort_shift_left` 19.93M -> 14.95M (-4.98M, -356k below LLVM),
    // total 143.00M (1.0413x) -> 138.02M (1.0050x, +0.69M vs LLVM; macOS
    // 1.0412x -> 1.0054x), image macOS 0.9400x -> 0.9364x (-0.86M); 10/10
    // popular crates flat or better, checksums equal, smoke+std 8,581 fns
    // 0 bad under `PLIRON_VERIFY=full`. Test `ivptr_def.rs`.
    // Off switch: `PLIRON_IVPTR_DEF=0`.
    "PLIRON_IVPTR_DEF",
    // 2026-12-26 (`docs/history/2026-12-26-rayon.md`): fold AArch64 `is_nonzero`
    // on `band(ushr(x, s), k)` and `band(ireduce(ushr(x, s)), k)` directly into
    // `tst x, #(k << s)` when the shifted mask fits `ImmLogic`, gating on
    // `value_single_direct_use` so single-use `band` conditions feeding
    // multi-use `select` chains still fuse into `tst`. rayon exact (2 iters):
    // `FilterConsumer` 15.34M -> 11.40M (-3.93M, -1.18M below LLVM), total
    // 147.01M (1.0705x) -> 143.00M (1.0413x, -4.01M; macOS 1.0728x -> 1.0405x
    // instr, 1.0581x -> 1.0382x cycles); 10/10 popular crates flat or better
    // (zstd exact -10k), checksums equal, smoke+std 8,581 fns 0 bad under
    // `PLIRON_VERIFY=full`. Test `a64_tst_shift.rs`.
    // Off switch: `PLIRON_A64_TST_SHIFT=0`.
    "PLIRON_A64_TST_SHIFT",
    // 2026-12-26 (`docs/history/2026-12-26-tokio-x64.md`): tokio x86-64 exact
    // callgrind 1.1834x -> 1.1751x (-2.07M; with `PLIRON_INLINE_DROPLIM=256`
    // 1.1485x, -8.75M; `mfence` 309 -> 216 static, -0.72M dynamic); 10/10
    // popular crates flat or better, 40/40 checksums OK (-15.24M total:
    // tokio -8.75M, image -4.23M, arrow -2.05M, csv -0.13M, ripgrep -0.06M,
    // zstd -0.02M). Off switches: `=0` (`PLIRON_INLINE_DROPLIM=64` prior cap).
    "PLIRON_X64_ATOMIC_ORDER",
    "PLIRON_MASK01_NICHE",
    // 2026-12-26 (`docs/history/2026-12-26-wasm-simd.md`): skip `punroll`
    // unrolling of `loopvec` scalar remainder/epilogue loops (runs `< VF*UNROLL`
    // iterations, 0 on aligned lengths; `-1,984 B` on wasm32 SIMD bench with
    // zero runtime loss) and cap `loopvec` unroll at 2 on wasm32 for heavy
    // multi-stage widening (`elem*4 <= acc` or `Widen::Mul`) and FOR loops
    // (`-1,622 B` more, `k_i16_dot` 0.972x, `k_count_eq`/`k_sum_u8`/`k_split_ws`
    // flat `1.000-1.006x` min-of-9; total wasm32 SIMD module `26,439 B ->
    // 23,280 B`, `2.533x -> 2.231x` stock even after vectorizing 3 more
    // kernels). smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`. Tests
    // `no_vecepi_skips_loopvec_scalar_tail` and
    // `for_param_vectorizes_word_count_and_delta`. Off switches: `=0`.
    "PLIRON_PUNROLL_NO_VECEPI",
    "PLIRON_VEC_WASM_BIGU2",
    // 2026-12-26 (`docs/history/2026-12-26-sha2-x64.md`): six general passes
    // closing `sha2` x86-64 from 102.73M (1.1269x LLVM) to 90.52M (0.9932x
    // LLVM, -0.62M below LLVM, -12.22M total) together with `PLIRON_SIMD_VHALVES`:
    // - `PLIRON_INLINE_LOOPENG_WARMLEAF`: allow single-caller non-EH looping
    //   callees with zero warm calls (cold panic/bounds checks only) past the
    //   `loopeng` guard (`sha512::rounds_0_63_avx2`, -2.46M; test `loopeng_warmleaf.rs`).
    // - `PLIRON_EXTRACTLANE_LOAD`: split 128-bit `notrap` non-volatile vector
    //   loads whose only uses (incl. through 128-bit `Bitcast`) are <=2 distinct
    //   32/64-bit `Extractlane`s into scalar loads at the load site (-0.34M +
    //   unlocks scalar unrolling; test `extractlane_load.rs`).
    // - `PLIRON_PUNROLL_ROT`: late post-`looprot2` 4x unroll of scalar loops
    //   carrying >=4 rotating header params in `(MAX_BODY, 96]` including
    //   same-base/same-slot constant pointer ranges (-1.52M; test `punroll_rot.rs`).
    // - `PLIRON_X64_LOADSINK_USE`: sink single-use scalar `notrap` simple-addr
    //   loads before foldable x86-64 ALU/cmp uses in >=4-load epochs (dist >=8)
    //   to restore `sinkable_load` folding after `egraph2` (-0.93M; test `x64_loadsink_use.rs`).
    // - `PLIRON_SELKNOWN2`: derive `x` truthiness from `brif (icmp ne/eq x, 0)`
    //   for `select x, a, b` and run late select folding after `looprot2`
    //   (-1.04M; test `selknown2.rs`).
    // - `PLIRON_VRP_COUPLED_IV`: inductive bounds for ascending IVs (and 1-step
    //   delayed copies) coupled to a guarded constant-init countdown param
    //   (`rem - 1`, `rem != 0`), folding `StepBy` bounds checks (-1.66M;
    //   test `vrp_coupled_iv.rs`).
    // Flatness (9 x86-64 popular crates, all checksums equal): `zstd` -0.85M
    // (-0.25%), `image` -1.05M (-0.23%), `csv` -0.60M (-0.12%), `httparse`
    // -0.04M, `blake3` -0.01M, `ripgrep` +0.001M (1.0000x), `rayon` +0.002M
    // (1.0000x), `tokio` +0.02M (+0.01%). Local `smoke`+`std` corpora (8,581
    // fns) 0 bad under `PLIRON_VERIFY=full`. Off switches: `=0`.
    "PLIRON_INLINE_LOOPENG_WARMLEAF",
    "PLIRON_EXTRACTLANE_LOAD",
    "PLIRON_PUNROLL_ROT",
    "PLIRON_X64_LOADSINK_USE",
    "PLIRON_SELKNOWN2",
    "PLIRON_VRP_COUPLED_IV",
    // 2026-12-26: lower 128+128->256 half-aligned shuffles (`_mm256_set_m128i`,
    // `_mm256_castsi128_si256`) and 256->128 half-aligned extractions
    // (`_mm256_extracti128_si256`, `_mm256_castsi256_si128`) directly to
    // `pliron.vconcat`/`pliron.vextract_{lo,hi}` -> `x86_vconcat128`
    // (`vinsertf128`) / `x86_vextract128` (0-op low half, `vextractf128` high
    // half) on native YMM and 0-op split halves on non-AVX targets. x86-64
    // `sha2` exact 102.70M -> 98.08M (-4.62M, 1.1269x -> 1.0762x), `blake3`
    // and `httparse` 0.00M delta, checksums equal under `PLIRON_VERIFY=full`.
    // Test `x64_vhalves.rs`. Off switch: `PLIRON_SIMD_VHALVES=0`.
    "PLIRON_SIMD_VHALVES",
    // 2026-12-26 (`docs/history/2026-12-26-wasm-simd.md`): flatten small pure
    // short-circuit cascades in `ifconv2` (gated on `p.simd && p.flags.loopvec`)
    // and vectorize first-order recurrences (`p_{i+1} = lane_expr(i)`) in
    // `loopvec` via 128-bit `shuffle`. wasm32 SIMD `k_split_ws` 2.09x -> 0.34x
    // (6.4x faster, geomean 0.606x -> 0.570x, 0 mismatches), smoke+std 8,581
    // fns 0 bad under `PLIRON_VERIFY=full`, native `zstd` 0.9937x clean,
    // scalar wasm32 untouched (`p.simd == false`). Tests
    // `cascade_flattens_nested_pure_loop` and
    // `for_param_vectorizes_word_count_and_delta`. Off switches: `=0`.
    "PLIRON_IFCONV_CASCADE",
    "PLIRON_VEC_FOR",
    // 2026-12-26 (`docs/history/2026-12-26-wasm-simd.md`): reject `loopvec`
    // candidates that combine strided lane-gather stream(s) (`splat` +
    // `insertlane`) with ordered scalar-fold reduction(s) (`extractlane` +
    // serial scalar fold) when lane-crossing overhead `>=` ops saved (e.g.
    // `i-j-k` matmul `s += a[i*N+k] * b[k*N+j]`: 8 crossing ops vs 6 saved
    // per 4 lanes). wasm32 SIMD `k_matmul64` interleaved 1.373x -> 1.320x
    // (-3.8%) and -1,169 B (2,203 B -> 1,034 B); smoke+std 8,581 fns 0 bad
    // under `PLIRON_VERIFY=full`. Test `gather_ordered_cost_rejects_matmul`.
    // Off switch: `PLIRON_VEC_GATHER_COST=0`.
    "PLIRON_VEC_GATHER_COST",
    // 2026-12-26 (`docs/history/2026-12-26-wasm-simd.md`): recognize `cparm`-
    // collapsed `base + iv` exit tests in `loopidiom::count` / `trips_ptr` /
    // `loopvec` so loops where `cparm` dropped a stepped pointer param in
    // favor of a 0-based byte-offset IV still vectorize. wasm32 SIMD
    // `k_sum_u32` 2.29x -> 0.27x, `k_dot_i32` 2.18x -> 0.26x (geomean
    // 0.734x -> 0.606x, 0 mismatches), smoke+std 8,581 fns 0 bad under
    // `PLIRON_VERIFY=full`, native `arrow` clean. Test `base_inv_count_vectorizes`.
    // Off switch: `PLIRON_COUNT_BASEINV=0`.
    "PLIRON_COUNT_BASEINV",
    // 2026-12-26 (`docs/history/2026-12-26-zstd.md`): extend AArch64 writeback
    // lowering (`try_postindex`) to pre-indexed `[base + wb]` loads/stores
    // paired with `base + wb` (`ldr`/`str [rn, #simm9]!`, rejecting self-store
    // `rt == rn`). rayon exact 75.50M -> 73.51M (-1.99M, 1.0996x -> 1.0706x;
    // `sort::recurse` -1.99M), zstd 285.16M -> 285.10M (0.9774x, -6.60M below
    // LLVM), image macOS 0.9236x -> 0.9202x (-0.82M, cycles 0.9430x), 9/9
    // popular crates flat or better, checksums equal, smoke+std 8,581 fns 0
    // bad under `PLIRON_VERIFY=full`. Test `a64_preidx.rs`.
    // Off switch: `PLIRON_PREIDX=0`.
    "PLIRON_PREIDX",
    // 2026-12-26 (`docs/history/2026-12-26-zstd.md`): skip Cranelift's
    // redundant `cbz; udf` div-by-zero trap in AArch64 `put_nonzero_in_reg`
    // when a dominating single-predecessor `brif` already proved the divisor
    // nonzero (e.g. Rust's own div-by-zero panic guard). zstd exact 287.45M
    // -> 285.16M (-2.29M, 0.9854x -> 0.9776x, -6.53M below LLVM; macOS
    // 0.9654x instr), 9/9 popular crates flat or better, checksums equal,
    // smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`. Test
    // `a64_div_nonzero.rs`. Off switch: `PLIRON_A64_DIV_NONZERO=0`.
    "PLIRON_A64_DIV_NONZERO",
    // 2026-12-27 (`docs/history/2026-12-27-cubecl-targets-4-to-6.md`):
    // `PLIRON_A64_FMLA16`: ARMv8.2-A FP16 indexed `fmla.8h`/`fmls.8h`/`fmla.4h`
    // (`has_fp16`-gated, `rm` constrained to `v0..v15` via `reg_limit_use`).
    // Replaced `add + ld1r.8h` with `ldr h + fmla.8h` and improved 6/8 f16
    // `CpuGemm` rows (`gemm_cpu` geomean `1.263x -> 1.259x`); zero impact on
    // non-f16 code. Tests: `aarch64_fmla16_elem.rs`, `vecsel_native.rs`.
    // Off switch: `PLIRON_A64_FMLA16=0`.
    "PLIRON_A64_FMLA16",
    // 2026-12-26 (`docs/history/2026-12-26-zstd.md`): extend `PLIRON_UEXT32_CLEAN`
    // on AArch64 to the 12 audited 32-bit W-writing ALU ops (`Iadd`/`Isub`/
    // `Ineg`/`Imul`/`Ishl`/`Ushr`/`Sshr`/`Bnot`/`Udiv`/`Sdiv`/`Urem`/`Srem`),
    // skipping redundant `mov w, w` on `uextend.i64`. zstd exact 290.33M ->
    // 287.45M (-2.88M, 0.9953x -> 0.9854x, -4.25M below LLVM; macOS 0.9733x
    // instr, 0.9209x cycles), image macOS 0.9506x -> 0.9227x (-6.75M!),
    // ripgrep -0.60M, rayon -0.24M, 9/9 popular crates flat or better,
    // checksums equal, smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`.
    // Test `uext32_alu.rs`. Off switch: `PLIRON_UEXT32_ALU=0`.
    "PLIRON_UEXT32_ALU",
    // 2026-12-26 (`docs/history/2026-12-26-zstd.md`): rewrite `x & ((1 << n) - 1)`
    // to `x & ~(-1 << n)` on AArch64 so `band_not` emits `lsl; bic` (dropping
    // `sub #1`), sharing one `iconst -1` per block. zstd exact 292.72M ->
    // 290.33M (-2.39M, 1.0035x -> 0.9953x, -1.37M below LLVM; macOS 0.9842x),
    // 9/9 popular crates flat or better, checksums equal, smoke+std 8,581 fns
    // 0 bad under `PLIRON_VERIFY=full`. Test `maskbic.rs`.
    // Off switch: `PLIRON_A64_MASKBIC=0`.
    "PLIRON_A64_MASKBIC",
    // 2026-12-26 (`docs/history/2026-12-26-zstd.md`): fold modulo-width
    // shift-count arithmetic on wrapping shifts/rotates (`(K - y) -> -y`,
    // `((K - a) - b) -> -(a + b)`, `(K + y) -> y` for non-zero `K` multiple
    // of `ty.bits()`). zstd exact 296.92M -> 292.72M (-4.20M, 1.0179x ->
    // 1.0035x; macOS 0.9944x instr, 0.9224x cycles, 0.9167x wall), image
    // -0.24M, ripgrep -0.12M, all 9 popular crates flat or better, smoke+std
    // 8,581 fns 0 bad under `PLIRON_VERIFY=full`. Test `shift_neg.rs`.
    // Off switch: `PLIRON_SHIFT_NEG=0`.
    "PLIRON_SHIFT_NEG",
    // 2026-12-26 (`docs/history/2026-12-26-zstd.md`): keep `#[cold]`
    // single-caller callees containing a loop out of non-`#[cold]` callers'
    // free single-site inline (`BitWriter::write_bits_64 -> write_bits_64_cold`),
    // leaving loop-free cold shims (`do_reserve_and_handle`) unchanged.
    // zstd exact 327.26M -> 296.92M (-30.34M, 1.1219x -> 1.0179x; macOS
    // cycles 1.1502x -> 0.9727x), held-out rust-html-rewriter -420k (-0.46%),
    // all 6 other held-out benchmarks and 9 other popular crates flat
    // (0 regressions), checksums equal. Test `inline_coldonce_loop.rs`.
    // Off switch: `PLIRON_INLINE_COLDONCE_LOOP=0`.
    "PLIRON_INLINE_COLDONCE_LOOP",
    // 2026-12-26 (`docs/history/2026-12-26-tokio-wave2.md`): tokio exact
    // callgrind 1.0334x -> 1.0286x (284.24M -> 282.91M, -1.33M), zstd
    // 1.1222x -> 1.1212x (-0.28M), sha2 -0.01M, image -0.01M, 5 flat,
    // ripgrep 0.9825x -> 0.9826x (+0.03M). Off switches: `=0`.
    "PLIRON_SHARE_UEXT",
    "PLIRON_LOADSINK_RET",
    // 2026-12-26 (`docs/history/2026-12-26-tokio-wave1.md`): tokio exact
    // callgrind 1.0747x -> 1.0334x (295.60M -> 284.25M, -11.35M), ripgrep
    // 0.9931x -> 0.9880x (-2.88M), csv 1.0980x -> 1.0960x (-1.00M), zstd
    // -0.10M, all 10 popular crates flat or better. Off switches: `=0`.
    "PLIRON_BAND_EQ_BIT",
    "PLIRON_A64_STZERO_Q",
    "PLIRON_A64_CAS_FLAGS",
    "PLIRON_DSE_PARTIAL",
    "PLIRON_UNINITCOPY",
    // 2026-12-26 (`docs/history/2026-12-26-ripgrep-sub-1x.md`): ripgrep
    // exact callgrind 1.0586x -> 0.9931x (594.16M -> 557.40M, -36.76M;
    // macOS run.py instr 1.0244x -> 0.9625x, cycles 1.0492x -> 0.9851x)
    // together with `PLIRON_ALIGNFT=1`. All 10 popular crates and all 5
    // appbench-ext workloads clean (0 regressions). Off switches: `=0`.
    "PLIRON_VRP_ULE",
    "PLIRON_AMODESHARE_ISHL",
    "PLIRON_A64_POPCNT_VEC",
    "PLIRON_COLDSTORE_EARLY",
    // 2026-12-26 (`docs/history/2026-12-26-cubecl-throughput.md`): native
    // aarch64 `fminnm`/`fmaxnm` (`a64_fminnm`/`a64_fmaxnm` CLIF ops) for
    // `llvm.minnum`/`llvm.maxnum` (bare single instruction, IEEE 754-2008) and
    // `llvm.minimumnum`/`llvm.maximumnum` (`fminnm v,v` sNaN quietening +
    // `fminnm`/`fmaxnm`, IEEE 754-2019, Rust `f32::min`/`f32::max`), plus
    // `PLIRON_VSPLAT` direct native-width vector splat + cast commutation
    // (`cast(vsplat(s)) -> vsplat(cast(s))`) and post-SROA lane folding.
    // CubeCL f16 GEMM 2.0x -> ~1.00x (fcvt 20-26 -> 0), max_pool2d_forward
    // 1.65x -> 1.08x (d1e6144e 643 -> 407 insns, 44bf94e7 569 -> 371 insns),
    // 348-kernel obj size 1.45x -> 1.35x; popular crates (image, csv,
    // httparse, zstd, sha2, blake3) flat (image -0.24%); smoke corpus 4,790
    // fns 0 bad; cubecl-cpu 1068/1068 both paths. Off switches: `=0` each.
    "PLIRON_A64_FMINMAXNM",
    "PLIRON_VSPLAT",
    // 2026-12-26 (`docs/history/2026-12-26-cubecl-x86-64.md`): CubeCL x86-64
    // vectorization tail:
    // - `PLIRON_VSELECT_WIDE`: 256/512-bit `<n x i32>` + `<n x f32>` wide leaf
    //   planning and `vselect_fuse`/`splattable_vec`/`wide_op`. Haswell
    //   `max_pool2d_with_indices_backward` 1,011 -> 401 insns (3.44x -> 1.36x
    //   LLVM, 8x YMM `vpcmpeqd`+`vaddps`), `pool2d_direct_n_16` 0 -> 113 YMM
    //   insns, `cpu_gemm_f32` 1.49x -> 1.19x.
    // - `PLIRON_F16SPLAT` + `PLIRON_F16_EXACT_DEEP`: fold exact `fpext(fptrunc(w))`
    //   on promoted f16 lane ops with O(N) memoized exactness (budget 256)
    //   while keeping IEEE 754 rounding between consecutive f16 arithmetic ops.
    //   Haswell `compute_direct_f16_n_32` 2,309 -> 1,279 insns (cvt 1,227 ->
    //   246), `cpu_gemm_f16` 1.15-1.47x -> 0.91-1.08x LLVM; AArch64
    //   `compute_direct_f16_n_4` 200 -> 155 insns (fcvt 69 -> 28).
    // - `PLIRON_FMULADD_SPLIT`: split `llvm.fmuladd` (never `llvm.fma`) to
    //   `fmul + fadd` on no-FMA targets (x86-64 SSE2, wasm). SSE2 across all
    //   44 CubeCL kernels: 1,908 -> 0 `fmaf` libcalls, `cpu_gemm_f32`
    //   3.20x -> 0.93-1.05x LLVM, `compute_direct_f32` 16.7-24.4x -> 2.1-2.7x,
    //   44-kernel total 124,066 -> 70,856 insns (-42.9%).
    // Smoke corpus 4,790 fns 0 bad (`PLIRON_VERIFY=full`); regression tests
    // `x64_cubecl_tail.rs` + `ir_peeps.rs`. Off switches: `=0` each.
    "PLIRON_VSELECT_WIDE",
    // 2026-12-28 (`docs/history/2026-12-28-x64-defaults-pool-bwd-and-insload.md`):
    // Allow same-length `<n x f32> <-> <n x i32>` `BitcastOp` in `wide_op`
    // (`pliron-clif-lower/src/scalarize.rs`). CubeCL x86-64 `max_pool2d_backward`:
    // `resnet_init` 341.287 -> 86.862 ms (3.93x, 0.71x LLVM), `deep` 41.666 ->
    // 16.656 ms (2.50x, 0.98x LLVM). `popular-10` x86-64 exact sweep:
    // `+0 B` `.text` on 10/10 crates, 10/10 exact checksums (`ripgrep -44`,
    // `rayon -156`, `blake3 +1`, `tokio +1`, 6 others exact `0`). Test:
    // `wide_bitcast_x64.rs` (bidirectional). Off switch:
    // `PLIRON_VSELECT_WIDE_BITCAST=0`.
    "PLIRON_VSELECT_WIDE_BITCAST",
    "PLIRON_F16SPLAT",
    "PLIRON_F16_EXACT_DEEP",
    "PLIRON_FMULADD_SPLIT",
    // 2026-12-25 (`docs/history/2026-12-25-xdedup.md`): survivor-aware
    // per-CGU inline copy dedup on ELF and Mach-O (scoped off Windows/COFF
    // and wasm). Freezes candidate ABI/spec in stage A, elects the lowest
    // live ordinal after stage A through `CguFacts`/`cgucache` (`plcgu2`),
    // uses hidden crate-disambiguated `__pliron_xd_` aliases for
    // upstream-primitive items, and runs an unconditional object-symbol
    // election verifier (`src/xdedup.rs::verify_crate`). x86-64 pure `.text`:
    // num-bigint 1.304x -> 1.209x (-13.2 KB), 11 ctime-v3 crates -291.4 KB
    // (-6.59%, serde-derive -247.7 KB), 8-app -64.5 KB, ext -28.1 KB.
    // Verified: macOS gate, 34/34 tier-2 crates (9,075/16 == stock) in both
    // normal and `CGUCACHE_CHECK=1` passes, syn editsweep 14/14 byte-identical.
    // Off switch: `PLIRON_XDEDUP=0`.
    "PLIRON_XDEDUP",
    // 2026-12-25 (HD §5-1): recognize Kernighan's population-count loop
    // `while x != 0 { x &= x - 1; c += 1 }` -> `c0 + cast(popcnt(x0))`,
    // keeping a zero-trip `select(x0 == 0, c0 + 1, ...)` guard on unguarded
    // rotated loops. Disjoint from `lowbit` (which requires `urem`/`srem`)
    // and runs before x64 isel's `PLIRON_X64_ANDZF`. hd_popcnt_kernighan:
    // aarch64 117.8 -> 5.0 (-112.8, parity), x86-64 baseline 145.7 -> 19.0
    // (-126.7, beats LLVM 143.7), x86-64-v3 89.8 -> 1.0 (-88.8, parity);
    // std corpus 5,427 fns 0 bad. Off switch: `PLIRON_POPCNT_LOOP=0`.
    "PLIRON_POPCNT_LOOP",
    // 2026-12-26 (HD §5-1 Fig. 5-2): recognize parallel SWAR population count
    // (32-bit and 64-bit) -> CLIF `popcnt(x)`, gated on `has_fast_popcnt`
    // (AArch64 NEON, x86-64 with `has_popcnt && has_sse42`). Baseline x86-64
    // without `+popcnt` is intentionally skipped because Cranelift's software
    // `popcnt` is 20 insns vs 16 for `PLIRON_X64_CONSTRO` SWAR.
    // hd_popcnt_swar: aarch64 13 -> 5 (-8, parity), x86-64-v3 16 -> 2 (-14,
    // parity), x86-64 baseline 16 -> 16 (-4 win preserved); std corpus
    // 5,427 fns 0 bad; appbench-ext lz4 1.063x, chacha 0.980x flat.
    // Off switch: `PLIRON_POPCNT_SWAR=0`.
    "PLIRON_POPCNT_SWAR",
    // 2026-12-26 (`docs/history/2026-12-26-arrow-vec.md`): `VEC_BITPACK`
    // loop-vectorizes lane-index bit-packing OR reductions
    // `acc |= (pred as T) << shift` (i8/i16/i32/i64/f32/f64 lanes into
    // i16/i32/i64 accumulators, LSB-first or MSB-first, aligned or unaligned
    // wrapping shifts; skips i64 on baseline SSE2 without `cmp64`);
    // `VEC_XLCSSA` LCSSA-closes dedicated arg-free exits of exact-multiple
    // constant-trip post-tested loops (and skips `TryCallRet`/`TryCallExn`
    // in `exit_bare`'s forward cone) so `XARGS` eliminates the scalar tail.
    // arrow exact: `collect_bool<i64>` 8.27M -> 2.38M (-5.90M),
    // `apply_op<i32>` 8.24M -> 1.34M (-6.90M, -1.02M below LLVM); 10/10
    // popular crates flat or better, checksums equal, smoke+std 8,581 fns
    // 0 bad under `PLIRON_VERIFY=full`. Test `vec_bitpack.rs`.
    // Off switches: `PLIRON_VEC_BITPACK=0`, `PLIRON_VEC_XLCSSA=0`.
    "PLIRON_VEC_BITPACK",
    "PLIRON_VEC_XLCSSA",
    // 2026-12-26 (`docs/history/2026-12-26-arrow-vec.md`): `SLP_ACC_SEL`
    // extends `PLIRON_SLP_ACC` to pack loop-carried `select`-based lane
    // accumulators (`f64x2`/`f32x4`/`i64x2`/`i32x4`, `bitcast` for
    // `total_cmp`, narrowed bitmap tests `(ireduce.i32(mask) & (1<<k)) != 0`,
    // DAG column memoization, cold exit-`brif` trampolines, and extra
    // back-edge shadow param slots; skips 64-bit vector `icmp` when
    // `!cmp64`). arrow exact: `Min`/`Max` 14.88M -> 10.21M (-4.67M each,
    // -0.97M below LLVM), `Sum` 9.27M -> 7.52M (-1.75M), total 163.62M ->
    // 152.53M (1.0952x LLVM, -11.09M); 9/9 other popular crates 0 size-diff
    // fns and 10/10 checksums equal; smoke+std 8,581 fns 0 bad under
    // `PLIRON_VERIFY=full`. Test `slp_acc_sel.rs`.
    // Off switch: `PLIRON_SLP_ACC_SEL=0`.
    "PLIRON_SLP_ACC_SEL",
    // 2026-12-26 (`docs/history/2026-12-26-x64-slp-acc-partial.md`):
    // `PLIRON_SLP_ACC_PARTIAL` packs partial-width `i16x8` Paeth-style
    // byte filter loops (2/3/4/6/8-bpp) with coupled `(a, c)` params,
    // strength-reduced `c * 3` shadow params, `unarrow`/`paddb`/`uwiden_low`,
    // and `noalias` `prev` reuse. x86-64 `popular-image`: `unfilter` x2
    // 58.00M -> 51.60M (-6.40M, -11.0%), total -2.83M/iter, 0 unintended
    // firings across 8 other x64pop crates; aarch64 popular-10: 10/10 exact
    // checksums, geomean 0.9975x on/off (`image` 227.01M -> 225.60M).
    // Test `slp_acc_partial.rs`. Off switch: `PLIRON_SLP_ACC_PARTIAL=0`.
    "PLIRON_SLP_ACC_PARTIAL",
    // 2026-12-26 (`docs/history/2026-12-26-x64-slp-acc-partial.md`):
    // `PLIRON_SLP_ACC_SEL_CMP64` lets `PLIRON_SLP_ACC_SEL` emit `icmp.i64x2`
    // on baseline SSE2 x86-64 (paired with 2-op `lower_i64x2_sshr_imm(..., 63)`
    // in `isa/x64/lower.isle`). x86-64 `popular-arrow` `x2-x1`: 202.23M ->
    // 196.38M (-5.85M/iter, -2.89%, 1.0334x -> 1.0035x LLVM); no-op on
    // aarch64 (`cmp64` already true). Test `slp_acc_sel_cmp64.rs`.
    // Off switch: `PLIRON_SLP_ACC_SEL_CMP64=0`.
    "PLIRON_SLP_ACC_SEL_CMP64",
    // 2026-12-26 (`docs/history/2026-12-26-csv-attrib.md`): on targets
    // without `[base + idx + disp]` addressing (`!target.amode_index_disp()`,
    // i.e. aarch64/wasm32), `lcse`'s `memoff_nest` does not peel a
    // loop-invariant `base + k` out of `(base + k) + idx` inside a loop,
    // preserving LICM's preheader hoist. csv exact 572.22M -> 561.35M
    // (-10.87M, 1.0982x -> 1.0774x), ripgrep 594.16M -> 591.11M (-3.05M),
    // rayon -0.09M, tokio -0.05M, arrow -0.01M, image/zstd/httparse flat;
    // x86-64 unchanged (`amode_index_disp()` is true). Test `memoff_hoist.rs`.
    // Off switch: `PLIRON_MEMOFF_HOIST=0`.
    "PLIRON_MEMOFF_HOIST",
    // 2026-12-26 (`docs/history/2026-12-26-csv-attrib.md`): `loadfwd` records
    // unforwarded `uloadN`/`sloadN` results under their memory width `mty` so
    // later `load.<mty>` / `uloadN` / `sloadN` at the same location reuse them
    // (`ireduce` / `sextend` / exact `Fwd::V`), never forwarding to wider loads.
    // csv exact 561.35M -> 548.78M (-12.57M, 1.0774x -> 1.0532x; scan_and_copy
    // at 10-for-10 LLVM parity), zstd -0.29M, image -0.14M, blake3 -0.01M;
    // 10/10 popular crates equal checksums and flat or better. Test
    // `loadfwd_extsrc.rs`. Off switch: `PLIRON_LOADFWD_EXTSRC=0`.
    "PLIRON_LOADFWD_EXTSRC",
    // 2026-12-26: `PLIRON_LOADFWD_STOPALT` compares an `ofrozen`/`sstops` stop
    // pointer and a plain (or sibling stop) location through their `na0` plain
    // base+offset (`n0`) inside `kill_inner_alt` and `kill_st` when both
    // resolve to the same base root, instead of wiping the availability map as
    // cross-root may-alias. Fixes `small_sort_network<u32>` (wasm 1,755 ops /
    // 103 loads / 99 stores -> 1,371 / 31 / 27 vs LLVM 1,261 / 30 / 28;
    // `wasmreal` -912 B, `real.mjs` 1.185x -> 1.170x; `wasmbench` 98,442 ->
    // 97,532 B = -1,029 B under LLVM, 16-kernel geomean 0.879x). Validated on
    // smoke (4,634) + std (3,755) + clcg (36,745) = 45,134 fns under
    // `PLIRON_VERIFY=full --check` (0 failures, 0 diffs) plus adversarial
    // unit tests and full gate. Off switch: `PLIRON_LOADFWD_STOPALT=0`.
    "PLIRON_LOADFWD_STOPALT",
    // 2026-12-26: `PLIRON_LOADFWD_TERMCALL` treats terminal calls (`return_call`,
    // `return_call_indirect`, or `call`/`call_indirect` reaching `return`/`trap`
    // directly or via 1 pure `jump` block) as bounded (`ncc`) in `loadfwd`, and
    // `PLIRON_LOADFWD3` runs `s_loadfwd2` after `egraph2` to forward duplicate
    // loads exposed once `egraph2` GVN-merges address expressions. Together with
    // `PLIRON_SHRINKWRAP_RETCALL`, `PLIRON_X30_NONPREF`, and `PLIRON_TAILARGCOPY=2`:
    // rust-html-rewriter exact 91.45M -> 91.18M (-273k, 1.0659x -> 1.0627x),
    // tokio -1.73M (1.0227x -> 1.0164x), csv -0.75M, ripgrep -0.54M (0.9832x),
    // httparse flat. Smoke corpus 4,790 fns 0 bad under `PLIRON_VERIFY=full`.
    // Off switches: `PLIRON_LOADFWD_TERMCALL=0`, `PLIRON_LOADFWD3=0`.
    "PLIRON_LOADFWD_TERMCALL",
    "PLIRON_LOADFWD3",
    // 2026-12-26 (`docs/history/2026-12-26-csv-x64-reattrib.md`):
    // `PLIRON_CMPPARAM_RECONST`: dual of `unreach::phicmp` — reconstruct
    // `icmp cc, lhs, p_m (+ off)` directly before `brif` uses when an `i8`
    // block param receives `icmp cc, lhs, arg_m + off` on every incoming edge
    // (`csv_core::writer::delimiter` loses `sete r9b` in predecessors).
    // 9-crate x86-64 sweep: csv -284,544 (-0.06%, -16 B), ripgrep -108,
    // rayon -16, tokio -10, blake3 +1, rest 0 (9/9 exact checksums).
    // Off switch: `PLIRON_CMPPARAM_RECONST=0`.
    "PLIRON_CMPPARAM_RECONST",
    // 2026-12-26 (`docs/history/2026-12-26-csv-x64-visit-map.md`):
    // `PLIRON_SELORD_BSWAP`: evaluate `iadd`/`isub` of `0/1` bools in
    // `clifpeep::eval_cmp` and unwrap `bswap` under `icmp eq/ne` (with
    // `CmpReuse::eq_k` reusing dominating compares by constant bits so
    // `edgeknown::retests` drops duplicate `memcmpk` checks).
    // `PLIRON_ICMPK_KEEP_SHARED`: in `post_sweep`, keep multi-use `isub`
    // under `icmp eq/ne (isub a, b), c` when `c != 0` instead of fanning
    // out into N `iadd(a, -c)` instructions.
    // 9-crate x86-64 sweep: csv -1,942,739 (-0.39%, -64 B, 1.0369x -> 1.0329x),
    // total -1,940,795 Ir, -608 B .text (9/9 exact checksums).
    // Off switches: `PLIRON_SELORD_BSWAP=0`, `PLIRON_ICMPK_KEEP_SHARED=0`.
    "PLIRON_SELORD_BSWAP",
    "PLIRON_ICMPK_KEEP_SHARED",
    // 2026-12-26 (HD §5-3 / §5-4): recognize guarded `ctz`/`clz` loops
    // (pre-tested, rotated, and pre-shifted rotated `clz`), placed before
    // `indvars`/`licm` so `x << 1` is not pipelined into chained `imul 2`
    // params. Requires entry nonzero (plus bit-0/MSB zero for rotated forms).
    // hd_ctz_loop: aarch64 29.4 -> 4.5 (vs LLVM 34.7), x86-64 53.8 -> 3.0
    // (vs LLVM 45.3); hd_clz_loop: aarch64 10.8 -> 2.8 (vs LLVM 8.9),
    // x86-64 baseline 13.4 -> 7.0, x86-64-v3 13.4 -> 3.0 (vs LLVM 8.3).
    // std corpus 5,427 fns 0 bad; appbench-ext flat. Off switch:
    // `PLIRON_CTZCLZ_LOOP=0`.
    "PLIRON_CTZCLZ_LOOP",
    // 2026-12-26 (`docs/history/2026-12-26-httparse.md`): `SELSET_NEG`
    // extends `selset` to the De Morgan dual — negated membership
    // conjunctions (`x != K1 && x != K2 && ...`) held in `select c, 0, rest`
    // / `select c, rest, 0` / `band` / `icmp ne` chains — folding them to
    // the same range-check + bitmask test with `brif` targets swapped.
    // httparse exact: `parse_headers_iter_uninit` 95.64M -> 92.56M (-3.08M),
    // total 119.62M -> 116.54M (1.1914x -> 1.1608x); 10/10 popular crates
    // flat or better, checksums equal, smoke+std 8,581 fns 0 bad under
    // `PLIRON_VERIFY=full`. Test `selset_neg.rs`.
    // Off switch: `PLIRON_SELSET_NEG=0`.
    "PLIRON_SELSET_NEG",
    // 2026-12-26 (`docs/history/2026-12-26-httparse.md`): `CLIF_CONSTLOAD_VEC`
    // extends `clif_constload` (`memcmpk::fold_const_loads`) to fold
    // non-volatile, non-trapping 128-bit vector loads (`load.i8x16`, etc.)
    // from immutable relocation-free globals in `Pipe::const_tables` into
    // `vconst`. Eliminates repeated `ldp` reloads of `[EMPTY_HEADER; 32]`
    // in `popular_httparse::main` (6.62M -> 5.34M, -1.28M) and turns
    // `BITMAPS`/`BITMASK_LOOKUP_DATA` in `parse_headers_iter_uninit` into
    // `vconst`s ready for loop hoisting. httparse exact: 116.54M -> 115.26M
    // (1.1608x -> 1.1480x); 10/10 popular crates flat or better (sha2 -0.9%),
    // checksums equal, smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`.
    // Test `clif_constload_vec.rs`. Off switch: `PLIRON_CLIF_CONSTLOAD_VEC=0`.
    "PLIRON_CLIF_CONSTLOAD_VEC",
    // 2026-12-26 (`docs/history/2026-12-26-httparse.md`): vendored
    // `PLIRON_ELABKEEP_VCONST` (`elaborate.rs` default on, `=0` off; listed
    // here for env-matrix visibility) keeps hoisted `vconst` out of
    // call-free loops during egraph elaboration while stopping at calling
    // loops (`call_loops`) so 128-bit vector constants never spill across
    // calls. httparse exact: `parse_headers_iter_uninit` 92.56M -> 86.90M
    // (-5.66M), total 115.26M -> 109.60M (1.1480x -> 1.0916x); 10/10
    // popular crates flat or better, checksums equal, smoke+std 8,581 fns
    // 0 bad under `PLIRON_VERIFY=full`. Test `elabkeep_vconst.rs`.
    // Off switch: `PLIRON_ELABKEEP_VCONST=0`.
    "PLIRON_ELABKEEP_VCONST",
    // 2026-12-26 (`docs/history/2026-12-26-httparse.md`): vendored
    // `PLIRON_BUMPHOIST_ADD` (`context.rs::bump_hoist` default on, `=0` off;
    // listed here for env-matrix visibility) folds constant-offset
    // `iadd(p, c)` / `isub(p, c)` uses directly onto the hoisted post-index
    // bump `q = p +/- k` (`q + (c -/+ k)`) before emitting `bump_remat`,
    // eliminating the materialized `sub p_loc, q, #k` when no other use
    // reads `p`. httparse exact: 109.60M -> 107.68M (1.0916x -> 1.0725x,
    // -1.92M across `parse_headers_iter_uninit`, `Response`, and `Request`);
    // 10/10 popular crates flat or better, checksums equal, smoke+std 8,581
    // fns 0 bad under `PLIRON_VERIFY=full`. Test `bumphoist_add.rs`.
    // Off switch: `PLIRON_BUMPHOIST_ADD=0`.
    "PLIRON_BUMPHOIST_ADD",
    // 2026-12-26 (`docs/history/2026-12-26-httparse.md`): `MERGETHREAD_BACKEDGE`
    // extends `mergethread` to partially specialize incoming loop back-edges
    // (`dt.block_dominates(succ[pick], pred)`) that pass constants deciding
    // a small storing merge's `brif` (<= 2 back-edges per merge, zero SSA
    // repair when external uses of merge defs are dominated by the other
    // successor), leaving non-back-edge exits on the shared merge block and
    // folding its `brif` to a `jump` when all remaining edges decide the exit.
    // httparse exact: `parse_headers_iter_uninit` 85.14M -> 80.70M (-4.44M),
    // total 107.68M -> 103.24M (1.0725x -> 1.0283x, macOS 1.0163x instr /
    // 0.768x cycles); 10/10 popular crates flat or better, checksums equal,
    // smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`. Test
    // `mergethread_backedge.rs`. Off switch: `PLIRON_MERGETHREAD_BACKEDGE=0`.
    "PLIRON_MERGETHREAD_BACKEDGE",
    // 2026-12-26 (`docs/history/2026-12-26-arrow-round2.md`): vendored
    // `PLIRON_LATCH_EQ_INV` (`context.rs::latch_eq_inv` default on, `=0` off;
    // listed here for env-matrix visibility) shifts loop-header pre-bump
    // equality compares `icmp eq/ne(x, end)` to `icmp eq/ne(x +/- K, end +/- K)`
    // against loop-invariant bounds (dominating values, constants, or
    // loop-invariant header params) when all other uses of `x` precede the
    // bump and `x` is dead on exit, unlocking AArch64 post-index `ldr [x], #K`
    // and dropping back-edge pointer copies. arrow exact: 149.14M -> 145.80M
    // (1.0709x -> 1.0469x, -3.35M across `Sum`/`Min`/`Max` nullable lanes;
    // `Min`/`Max` now -2.57M below LLVM); 9/9 popular crates flat or better,
    // checksums equal, smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`.
    // Test `latch_eq_inv.rs`. Off switch: `PLIRON_LATCH_EQ_INV=0`.
    "PLIRON_LATCH_EQ_INV",
    // 2026-12-26 (`docs/history/2026-12-26-arrow-round2.md`): `SLP_WIDEN2`
    // extends store-seeded SLP (`slp.rs`) to pack 32-byte (2-vector)
    // contiguous store groups (`16x i16`, `8x i32`, `4x i64`) whose trees
    // widen a 128-bit narrow vector (`uextend`/`sextend` from `i8x16`/`i16x8`/
    // `i32x4`, including `popcnt.i8x16`) into one narrow vector tree +
    // `uwiden_low`/`uwiden_high` (or `swiden_*`) feeding two 128-bit vector
    // stores (AArch64 `uaddw`/`uaddw2` + `cnt.16b`), and adds a lazy
    // non-escaping stack-slot reachability proof (`slot_disjoint_from_ptr`)
    // covering local slots scanned by loop-carried pointer params. arrow
    // exact: `UnalignedBitChunk::count_ones` 1.74M -> 74k (-1.67M, 23.6x),
    // total 145.80M -> 144.11M (1.0469x -> 1.0347x); 9/9 popular crates flat
    // or better (`image` -0.48M), checksums equal, smoke+std 8,581 fns 0 bad
    // under `PLIRON_VERIFY=full`. Test `slp_widen2.rs`.
    // Off switch: `PLIRON_SLP_WIDEN2=0`.
    "PLIRON_SLP_WIDEN2",
    // 2026-12-26 (`docs/history/2026-12-26-arrow-round2.md`): vendored
    // `PLIRON_BAND_NEGBOOL` (`opts/pliron.isle` default on, `=0` off; listed
    // here for env-matrix visibility) rewrites `x & -cond` (`ineg(uextend(icmp))`,
    // `ineg(icmp)` for `i8`, or `bmask(icmp)`) non-subsumingly to
    // `select(cond, x, 0)` while preserving `PLIRON_XORSEL`'s `band` match in
    // the eclass. arrow exact: `filter_bits_compress` 3.39M -> 3.08M (-0.31M),
    // total 144.11M -> 143.81M (1.0347x -> 1.0325x); 9/9 popular crates flat
    // or better, checksums equal, smoke+std 8,581 fns 0 bad under
    // `PLIRON_VERIFY=full`. Test `band_negbool.rs`.
    // Off switch: `PLIRON_BAND_NEGBOOL=0`.
    "PLIRON_BAND_NEGBOOL",
    // 2026-12-26 (`docs/history/2026-12-26-crypto-sha2-blake3.md`): vendored
    // `PLIRON_SUBSUME_USES` (`egraph/mod.rs` default on, `=0` off; listed here
    // for env-matrix visibility) propagates `orig_use_count` across egraph
    // `(subsume ...)` and bumps GVN-merged newly synthesized e-nodes so
    // `PLIRON_ADD_REASSOC_DOM` does not duplicate multi-use addition sub-DAGs.
    // sha2 exact: 1.2601x -> 1.0777x (-39.65M); 9/9 popular crates flat or
    // better; smoke+std 8,581 fns 0 bad. Test `subsume_uses.rs`.
    // Off switch: `PLIRON_SUBSUME_USES=0`.
    "PLIRON_SUBSUME_USES",
    // 2026-12-26 (`docs/history/2026-12-26-crypto-sha2-blake3.md`): vendored
    // `PLIRON_BITMUX` (`opts/pliron.isle` default on, `=0` off; listed here
    // for env-matrix visibility) folds scalar bitwise muxes and distributive
    // `(c & y) ^ ((c & x) ^ y)` trees to 3-op `((x ^ y) & c) ^ y` and 128-bit
    // vector `bxor` muxes to `bitselect`. sha2 exact: 1.0777x -> 1.0528x
    // (-5.41M, 80/80 SHA-512 rounds at exact arithmetic parity with LLVM);
    // 8/8 popular crates flat or better; smoke+std 8,581 fns 0 bad. Test
    // `bitmux.rs`. Off switch: `PLIRON_BITMUX=0`.
    "PLIRON_BITMUX",
    // 2026-12-26 (`docs/history/2026-12-26-crypto-sha2-blake3.md`): vendored
    // `PLIRON_LOAD_INTERLEAVE` (`context.rs::load_interleave` default on,
    // `=0` off; listed here for env-matrix visibility) interleaves pure
    // consumers across `>= 16` bunched single-use loads (`load_hop <= 3`) in
    // O(N) time while keeping pinned ops in original order. sha2 exact:
    // 1.0528x -> 0.9951x (-12.54M; `sha512::soft::unroll::compress` -3.44M
    // below LLVM); 8/8 popular crates flat or better; smoke+std 8,581 fns 0
    // bad. Test `load_interleave.rs`. Off switch: `PLIRON_LOAD_INTERLEAVE=0`.
    "PLIRON_LOAD_INTERLEAVE",
    // 2026-12-26 (`docs/history/2026-12-26-crypto-sha2-blake3.md`):
    // `PLIRON_UNROLL_LATE_FOLD` excludes zero-cost vector-to-vector `bitcast`s
    // from `unroll.rs`'s instruction budget and lets `unroll3` (`run_late`)
    // unroll tiny (`<= 4`-trip) pure loops up to `MAX_INSTS` when unrolling
    // folds away `>= 2` interior `brif`s (such as constant-index slice bounds
    // checks) per trip. macOS sha2 `sha512::aarch64_sha3::compress` 1.494x ->
    // 1.210x alone (1.014x with `PLIRON_BURR_SCHED`); 9/9 popular crates flat
    // or better; smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`. Test
    // `unroll_late_fold.rs`. Off switch: `PLIRON_UNROLL_LATE_FOLD=0`.
    "PLIRON_UNROLL_LATE_FOLD",
    // 2026-12-26 (`docs/history/2026-12-26-crypto-sha2-blake3.md`): vendored
    // `PLIRON_BURR_SCHED` (`context.rs::burr_schedule` default on, `=0` off;
    // listed here for env-matrix visibility) reschedules call-free blocks with
    // `>= 24` peak in-block live FP/vector values in strictly linear O(N)
    // bottom-up LIFO order (keeping pinned ops in original order and
    // committing only when peak live vector pressure strictly drops), and
    // stops `lastuse_schedule` from pulling destructive AArch64 SHA crypto ops
    // ahead of three-address `Iadd`/`Bxor` consumers of their tied `arg0`.
    // macOS sha2 `sha512::aarch64_sha3::compress` 1.210x -> 1.014x (overall
    // 1.494x -> 1.014x, -32% insns; 54 -> 0 `mov.16b`s in `compress512`);
    // 9/9 popular crates flat or better; smoke+std 8,581 fns 0 bad under
    // `PLIRON_VERIFY=full`. Test `burr_sched.rs`.
    // Off switch: `PLIRON_BURR_SCHED=0`.
    "PLIRON_BURR_SCHED",
    // 2026-12-26 (`docs/history/2026-12-26-cubecl-throughput.md`): in
    // `edgesink::push_to_use_blocks`, sink plain `notrap` non-volatile loads
    // from high-load blocks (`>= 6` plain loads, e.g. CubeCL kernel metadata
    // prologues) to the dominator-tree LCA of their use blocks (same loop
    // depth, all intermediate paths store/call/side-effect free, 1 load -> 1
    // load). Cuts 7-23 spills across all 8 cubek pool kernels (pool geomean
    // 1.043x -> 0.990x, max_pool2d_forward_resnet_init 0.995x -> 0.841x,
    // avg_pool2d_backward 1.292x -> 0.866x); cubecl-cpu 1068/1068; 6 popular
    // crates flat/better; smoke 4,790 fns 0 bad under `PLIRON_VERIFY=full`.
    // Test `edgesink_pushload.rs`. Off switch: `PLIRON_EDGESINK_PUSHLOAD=0`.
    "PLIRON_EDGESINK_PUSHLOAD",
    // 2026-12-25 (HD §2-1 / §5-2): on x86-64, when a 32/64-bit `band`
    // (including BMI1 `blsr`) is both tested against zero and used again
    // in the same block (`while (x &= x - 1) != 0`), emit `blsr`/`and`
    // directly as the ZF flag producer via `produces_flags_opportunistic_def`
    // so no redundant `test` (or dead `lea -1`) is emitted. Narrow `i8`/`i16`
    // excluded. hd_parity_loop/hd_popcnt_kernighan: baseline 201.56 ->
    // 145.69 (-55.87), x86-64-v3 173.63 -> 89.81 (-83.82); appbench-ext
    // lz4 1.062588x -> 1.062560x, chacha 0.980048x -> 0.979965x; std corpus
    // 5,427 fns 0 bad. Test `pliron-clif-opt/tests/x64_andzf.rs`. Off
    // switch: `PLIRON_X64_ANDZF=0`.
    "PLIRON_X64_ANDZF",
    // 2026-12-25 (`docs/history/2026-12-25-x64-num-bigint.md` §10): on an
    // x86-64 ELF target (`src/lib.rs` checks it) a function's constants
    // go to one `.rodata` pool per object, reached by `R_X86_64_PC32`,
    // not an island in `.text`; MERGEFN's key reads the pool. No
    // instruction changes. 8-app .text -36.6 KB, ctime x86-64 SIZ 1.110x
    // -> 1.094x, checksums equal. Test
    // `lower::tests::merge_key_reads_rodata_constants` (x86-64 host). Off
    // switch: `PLIRON_X64_CONSTRO=0`.
    "PLIRON_X64_CONSTRO",
    // 2026-12-25 (`docs/history/2026-12-25-x64-num-bigint.md` §3, §5): the
    // inliner's specialized cost walk carries its slot memory along the
    // edges (a join starts from the meet of its incoming states), not in
    // layout order, where a join read whatever the arm laid out last had
    // stored (num-bigint's `Mul::mul` scored 21 and went into every
    // `pow`). 50 workloads, exact instructions: geomean -0.075% (x64
    // 8-app -0.629%, aarch64 held-out +0.171%); x64 8-app .text -3.6%,
    // num-bigint -10.6%. Test `pliron-ir-opt/tests/inline_slotflow.rs`.
    // Off switch: `PLIRON_INLINE_SLOTFLOW=0` (`=2`: meet of the edges
    // visited so far).
    "PLIRON_INLINE_SLOTFLOW",
    // 2026-12-25 (`docs/history/2026-12-25-x64-num-bigint.md`): on x86-64
    // without SSSE3 (the baseline), a byte or word lane reverse is LLVM's
    // SSE2 unpack/shuffle/pack sequence instead of two calls of
    // Cranelift's software `pshufb`, and loopvec does not unroll such a
    // loop (read here by loopvec; the vendored x64 lowering reads it
    // itself). num-bigint .text 220,563 -> 208,636 B; 8-app exact
    // instructions syn -0.05%, flate2 -0.02%, the rest equal. Test
    // `pliron-clif-opt/tests/x64_sse2shuf.rs`. Off switch:
    // `PLIRON_X64_SSE2SHUF=0`.
    "PLIRON_X64_SSE2SHUF",
    // 2026-12-22 (`docs/history/2026-12-22-a64-crypto.md`): the aarch64
    // crypto intrinsics (AES, SHA-1, SHA-256, SHA-512, PMULL) as `a64_*`
    // CLIF ops, one instruction each, and stdarch's `sha2`/`sha3` wrappers
    // inline into callers with the feature. sha2 driver 5.83x -> 1.51x LLVM
    // instructions, 2.45x -> 1.017x cycles. Stanza `a64crypto`. Off switch:
    // `PLIRON_A64_CRYPTO=0` (the `.word` stub calls).
    "PLIRON_A64_CRYPTO",
    // 2026-12-22 (`docs/history/2026-12-22-a64-crypto.md`): aarch64
    // `tbl1..4`/`tbx1..4` byte-table lookups as CLIF `swizzle`s, not stub
    // calls (16-byte forms) or `brk #1` (8-byte forms). httparse 1.603x ->
    // 1.480x LLVM instructions (cycles 1.245x -> 1.155x), ripgrep 1.069x ->
    // 1.040x. Stanza `a64tbl`. Off switch: `PLIRON_A64_TBL=0`.
    "PLIRON_A64_TBL",
    // 2026-12-22 (`docs/history/2026-12-22-png-filter-vec.md`): png's
    // zipped `chunks_exact(32)` filters. `SELKNOWN_IMPL` folds the chunk
    // length out of zip's if-converted `Option` selects (and the bounds
    // checks it decided, also as step `selknown0` ahead of `mintrip`);
    // `VEC_SHORTUNROLL` vectorizes a constant trip below one 64-byte group
    // at a smaller unroll; `VEC_XARGS` splits a post-tested constant-trip
    // loop's arg-carrying exit so the vector count takes the last group.
    // image exact 2.428x -> 2.298x; held-out exact blind-sig +0.049%,
    // regex -0.068%, the rest flat; wasm bench module the same size; x86-64
    // not measured. Stanza `pngfilt`. Off switches: `=0` each.
    "PLIRON_SELKNOWN_IMPL",
    "PLIRON_VEC_SHORTUNROLL",
    "PLIRON_VEC_XARGS",
    // 2026-12-23 (`docs/history/2026-12-23-image-httparse.md`): png 0.18's
    // Paeth and `sum_buffer` (pure `u8` work). `VEC_MASKCMP`: `icmp eq|ne`
    // of two masks is a mask in loopvec; `IFCONV_TRI`: ifconv merges a
    // triangle at a pure-forwarder join, under the `flat_loop` gate;
    // `VEC_IABS`: `iabs` is a loopvec lane op; `VEC_TRIPLIN`: the
    // constant-trip rules read `(p + 32) - p`. image exact 2.298x ->
    // 1.961x (macOS run.py 2.418x -> 1.965x, cycles 2.433x -> 1.632x);
    // held-out exact regex -0.071%, html +0.020%, the rest within noise;
    // the other nine popular crates unchanged. Stanza `pngfilt`. Off
    // switches: `=0` each.
    "PLIRON_VEC_MASKCMP",
    "PLIRON_IFCONV_TRI",
    "PLIRON_VEC_IABS",
    "PLIRON_VEC_TRIPLIN",
    // 2026-12-26 (`docs/history/2026-12-26-wasm-triplin-flip-and-turbofan.md`):
    // forward single-predecessor block params via `fwd_param` when evaluating
    // constant trip counts in `SHORTUNROLL` (recovers `png::filter::filter_internal`'s
    // `Paeth` loop behind `bcheck`'s guard preheader). On wasm32 `+simd128`,
    // `image` `filter_internal`: `simd 36 -> 91`, `v128.load 16 -> 24`,
    // `v128.store 8 -> 10`, `bitselect 0 -> 10`, V8 ticks `87 -> 18` (-79%),
    // total ticks `716 -> 598` (-16.5%), `--perturb=4` `1.610x -> 1.431x`
    // (`tc1/tc0 = 0.889x`, +429 B, checksum OK); `zstd simd` `0.964x -> 0.957x`
    // (+8 SIMD ops, +168 B); `sha2 scalar`, `blake3 simd`, `csv simd`,
    // `httparse simd` SHA256 bit-identical. Test `vec_triplin_cfg.rs`. Off
    // switch: `PLIRON_VEC_TRIPLIN_CFG=0`.
    "PLIRON_VEC_TRIPLIN_CFG",
    // 2026-12-27 (`docs/history/2026-12-27-lf-dedupphi-x64-and-mov-taxonomy.md`):
    // drop newly inserted `loadfwd::pre()` block params that are coinductively
    // identical to an existing same-type param of the same block on every
    // incoming edge (resolving `PLIRON_LF_TRIVPHI` and pending `fwd` aliases).
    // Native x86-64 Popular-9 (`big-vps`, callgrind `2x - 1x`, 0 regressions):
    // `ripgrep -225,720` (-0.0093%, -196 B, -0.5s CPU), `image -115,704`
    // (-0.0037%, -128 B, +1.0s CPU), `zstd -73,284` (-0.0056%, +144 B,
    // +0.6s CPU), remaining 6 crates 0 ΔIr (+1 on tokio). Wasm32 `ripgrep`:
    // `PikeVM::search_imp` `dup-src 88 -> 1`, body -799 B (-1,727 B module),
    // warm TurboFan ARM64 `total 6,316 -> 6,074` (-242), `mov 939 -> 726`
    // (-213, 40.1% of mov gap). Test `lf_dedupphi.rs`. Off switch:
    // `PLIRON_LF_DEDUPPHI=0`.
    "PLIRON_LF_DEDUPPHI",
    // 2026-12-23 (same note): `PLIRON_UNROLL_SYM`'s symbolic cursors on
    // native too, which slice-iterator trips need; with
    // `PLIRON_UNROLL_EXITS` (`DEFAULT_VALUES`) httparse's `offsetnz` is
    // fully unrolled. Off switch: `PLIRON_UNROLL_SYM_NATIVE=0`.
    "PLIRON_UNROLL_SYM_NATIVE",
    // 2026-12-23 (`docs/history/2026-12-23-httparse-exitmerge.md`): a
    // loop value read where a kept exit reaches but none dominates goes
    // through a merge parameter, so `offsetnz`'s `clz(high)` copy unrolls
    // too. httparse exact 1.4187x -> 1.2510x; no other popular crate,
    // held-out program or corpus function changes. Test
    // `unroll_exitmerge.rs`, stanza `unrollexit`. Off switch:
    // `PLIRON_UNROLL_EXITMERGE=0`.
    "PLIRON_UNROLL_EXITMERGE",
    // 2026-12-23 (`docs/history/2026-12-23-image-resize.md`): `SLP_ACC`
    // packs loop-carried lane accumulators (image's `horizontal_sample`,
    // `filter_symmetric_row/column`) into one vector header param;
    // `A64_FRINTA` makes `f32/f64::round` one aarch64 `frinta` instead of a
    // libm call. image exact 1.842x -> 1.623x; held-out exact, the other
    // nine popular crates and the wasm bench module unchanged. Stanzas
    // `slpacc`, `frinta`. Off switches: `=0` each.
    "PLIRON_SLP_ACC",
    "PLIRON_A64_FRINTA",
    // 2026-12-23 (`docs/history/2026-12-23-interleave-vec.md`): interleaved
    // vectorization. `SELKNOWN_VEC` folds selects on a lane loop's exit
    // condition and counts a `take(n)` loop's second exit; `VEC_NARROWLD`
    // mixes element widths in one loopvec loop (u8 -> f32 lanes, narrow
    // stores); `VEC_ILV` takes strided groups of stride 2..=4 as wide loads
    // plus shuffles; `UNROLL_NULLFOLD` folds the constant selects and null
    // tests `unroll2` leaves (and an access-dominated top-page `p == K`);
    // `LDFWD_PUN` forwards a scalar load from a same-size store of the other
    // kind. With `PLIRON_LOOPVEC_CONV=8` (`DEFAULT_VALUES`): image exact
    // 1.5218x -> 1.3944x; held-out blind-sig -0.27%, pulldown -0.26%, but
    // rust-compression +0.31% (accepted: one callee-saved register in
    // `BrotliCreateHqZopfliBackwardReferences` goes to another value and
    // `max_backward + gap` is reloaded per `ComputeDistanceShortcut`; an
    // unrelated `stack_addr` remat change gives the same reload). Off
    // switches: `=0` each. `SELKNOWN_VEC` is not used on x86-64 (the
    // pipeline asks `PLIRON_SELKNOWN_VEC_X64=1` there): appbench-ext lz4
    // +8.4%, regex_search +1.0% exact instructions, nothing better
    // (`docs/history/2026-12-25-x64-num-bigint.md` §13).
    "PLIRON_SELKNOWN_VEC",
    "PLIRON_VEC_NARROWLD",
    "PLIRON_VEC_ILV",
    "PLIRON_UNROLL_NULLFOLD",
    "PLIRON_LDFWD_PUN",
    // 2026-12-23, night (`docs/history/2026-12-23-interleave-vec.md`,
    // "Items 1-3"): image's luma loop reaches loopvec (the zip re-test and
    // the `Option` null test fold, the closure's coefficient slot is
    // forwarded), and memcall takes a constant block-param length (the
    // threading left serde_json's one-byte copies as calls). image exact
    // 1.3944x -> 1.3741x; held-out regex -0.46%, json -0.51%, pulldown
    // -0.24%, html +0.041% (accepted). Off switches: `=0` each.
    "PLIRON_VEC_NNTHREAD",
    "PLIRON_MEMCALL_PARAM",
    // 2026-12-23, late (`docs/history/2026-12-23-image-resample.md`): slp
    // packs the four bytes of one `i32` pixel word converted to `f32`, so
    // image's `vertical_sample` channel sums are one `f32x4` accumulator
    // (image exact 1.3741x -> 1.2177x; held-out unchanged). `=0` off.
    "PLIRON_SLP_BYTES",
    // 2026-12-23, late (same note): image's per-pixel `as u8` tail and its
    // `get_pixel`/`put_pixel` slice checks. `satclamp` drops the clamp an
    // `f < 256.0` edge already decides; `rangechk` folds `&v[s..s + K]`'s two
    // checks into `(s | K-1) >= len` for `s` a multiple of `K`. With the
    // vendored `PLIRON_ELABKEEP_FC`: image exact 1.2177x -> 1.1077x;
    // held-out within noise. `=0` off each.
    "PLIRON_SATCLAMP",
    "PLIRON_RANGECHK",
    // 2026-12-23 (`docs/history/2026-12-23-png-chunk-vec.md`): png's
    // `chunks_exact(32)` unfilter loops vectorize. `param_known` reads zip's
    // `phi(0, 32)` chunk length as 32, loopvec proves the row pointers
    // disjoint through outer header params and runs a one-group loop
    // straight; with the vendored `PLIRON_A64_UHADD`: image exact 1.1077x
    // -> 1.0941x; held-out flat. `=0` off each.
    "PLIRON_SELKNOWN_PARAM",
    "PLIRON_VEC_PHIROOT",
    "PLIRON_VEC_ONETRIP",
    // 2026-12-23 (`docs/history/2026-12-23-image-ldn.md`): image's RGB(A)
    // f32 -> u8 conversions: interleave groups as aarch64 `ld3`/`ld4`/`st3`/
    // `st4` (steps `ldn`, `nstmerge`, aarch64 only), a vector `umax v, 0`
    // dropped; with the vendored `PLIRON_A64_FCVTAU`: image exact 1.0941x
    // -> 1.0726x; held-out flat. `=0` off each.
    "PLIRON_A64_LDN",
    "PLIRON_A64_NSTMERGE",
    "PLIRON_SATCLAMP_VEC",
    // 2026-12-24 (same note): `vpaddlq`/`vpadalq` inline as one `uaddlp`
    // (simd-adler32; image exact 1.0726x -> 1.0679x), and loopvec takes a
    // loop whose header carries a value read only past the loop (held-out
    // blind-sig -0.067%). `=0` off each.
    "PLIRON_NEON_ADDLP",
    "PLIRON_VEC_LAST",
    // 2026-12-24 (same note): SLP_ACC's lanes stored back as one vector
    // store, and its initial vector built as a vector tree (image exact
    // 1.0648x -> 1.0453x, held-out flat). `=0` off each.
    "PLIRON_A64_STMERGE",
    "PLIRON_SLP_ACC_INIT",
    // 2026-12-25 (`docs/history/2026-12-25-image-nfold.md`): image's
    // `horizontal_sample` tap loop. `nfold0` (pointer niches only) reads
    // the `Enumerate<slice::Iter>` `Option` test as `p == end`, so the loop
    // is counted; `ivptr` follows a single-predecessor block parameter to
    // its base (jtr0 left blind-sig `mac::long`'s inner base behind one);
    // bcheck does not version a nested loop for one check (core bignum
    // `mul_digits`: +12% cycles versioned). image exact 1.0453x -> 1.0259x
    // (macOS cycles 1.178x -> 1.071x); held-out html -0.157%, regex
    // -0.035%, compression +0.042% (accepted: `BrotliPopulationCost`), the
    // rest flat. Read on aarch64 (`_A64`); `PLIRON_NFOLD_EARLY=1` /
    // `PLIRON_IVPTR_PARAM=1` any target, `=0` off each.
    "PLIRON_NFOLD_EARLY_A64",
    "PLIRON_IVPTR_PARAM_A64",
    "PLIRON_BCHECK_NESTONE",
    // 2026-12-25 (`docs/history/2026-12-25-png-filter-zip.md`): png's
    // `chunks_exact(32)` zips in `filter_internal`. `REJOIN_MULTI` splits a
    // join with a negated re-test and a shared remainder exit (inside
    // `nfold0`), `TZCMP` makes `len >= 32` on a multiple of 32 a zero test,
    // `EDGESINK_NOBACK` keeps the cursor steps in the latch, `TOPPAGE_LATE`
    // folds the out cursor's `p + 32 == 0`. image exact 0.9918x -> 0.9801x,
    // held-out within 0.002%, std corpus weighted -1.2%. The last three are
    // read on aarch64 (`_A64`), `=1` any target, `=0` off each.
    "PLIRON_REJOIN_MULTI",
    "PLIRON_TZCMP_A64",
    "PLIRON_EDGESINK_NOBACK_A64",
    "PLIRON_TOPPAGE_LATE_A64",
    // 2026-12-25 (`docs/history/2026-12-25-tokio-undefmemset.md` §17):
    // with `PLIRON_INLINE_LEAN_A64=16` in `DEFAULT_VALUES`. `PASSTHRU` lets
    // the first `loopidiom` take a fill whose invariant params ride the
    // body's own params (zstd's `v[len..].fill(0)` once inlined), `WARM`
    // keeps the lean waiver off sites that cannot return. tokio exact
    // 1.1113x -> 1.0989x, csv -1.13M, arrow -0.26M, zstd +0.54M (LLVM's
    // memset); held-out protobuf -0.81%, html -0.33%, regex -0.25%, json
    // -0.22%. `PLIRON_IDIOM_PASSTHRU=0` / `PLIRON_INLINE_LEAN_WARM=0` off.
    "PLIRON_IDIOM_PASSTHRU_A64",
    "PLIRON_INLINE_LEAN_WARM_A64",
    // 2026-12-26 (`docs/history/2026-12-26-image-drift.md`): exempt
    // `drop_glue`/`drop_in_place` unwind edges from `lean_warm`. On `image`'s
    // `horizontal_sample`, blocking the lean waiver on unwind pads left outer
    // `drop_glue::<ImageBuffer<...>>` out-of-line (while `RawVec<f32>` still
    // inlined on normal exit), expanding the frame 0x1a0 -> 0x1b0 and spilling
    // 5 values inside the 556,800-iter pixel loop. image exact 0.9626x ->
    // 0.9504x (-2.95M; beats LEAN=0 0.9511x), tokio 1.0824x -> 1.0766x
    // (-1.61M), arrow 1.2667x -> 1.2621x (-0.64M), zstd compress_block
    // 109.50M -> 109.52M (+0.02M, flat), csv +0.87M (+0.15%), ripgrep +0.05M,
    // httparse/blake3/sha2/rayon flat; appbench-ext geomean ins 1.064x flat.
    // Off switch: `PLIRON_INLINE_LEAN_WARM_DROP=0`.
    "PLIRON_INLINE_LEAN_WARM_DROP",
    // 2026-12-25 (`docs/history/2026-12-25-crc32-pmull.md`): crc32fast's
    // `calculate_pmull`. `BITCAST_CHAIN` folds the `p128` bitcast chain
    // around `vmull_p64` (no corpus function changes), `UNROLL_SYMSEL` and
    // `UNROLL_GUARD` (aarch64, with `PLIRON_UNROLL_LOOPS_A64` in
    // `DEFAULT_VALUES`) unroll the 16-stream fold loop; with the vendored
    // `PLIRON_A64_PMULL_LANE`: `calculate_pmull` 1,286k -> 299k exact (LLVM
    // 298k), image 0.9801x -> 0.9760x, held-out within 0.004%. `GUARD` also
    // unrolls core's integer `Display` digit loops: std static +0.4%,
    // weighted -0.04% (a size purchase). `=0` off each.
    "PLIRON_BITCAST_CHAIN",
    "PLIRON_UNROLL_SYMSEL_A64",
    "PLIRON_UNROLL_GUARD_A64",
    // 2026-12-25 (`docs/history/2026-12-25-paeth-chain.md`): in a loop that
    // carries a vector, add/sub trees take the carried value last; with the
    // vendored `PLIRON_A64_UABDL` png's Paeth unfilter's carried chain is 6
    // vector ops, was 8 (LLVM 7): image macOS cycles 1.0330x -> 0.9764x,
    // exact 0.9735x -> 0.9716x; held-out, popular crates and the std/clcg
    // corpora unchanged. Read on aarch64, where `uabdl` absorbs the inner
    // op it keeps (alone it adds one); `PLIRON_RECASSOC=1` on any target,
    // `=0` off.
    "PLIRON_RECASSOC_A64",
    // 2026-12-25 (`docs/history/2026-12-25-symrow-rotation.md`): image's
    // tap loops. `looprot` rotates a two-test header chain whose exit the
    // second test also enters (`XPRED`), sinking header work used only under
    // that test first (`SUCCSINK`); `joincmp2` after `cmpcancel` decides the
    // rotated guard `i == n` from `i <u n` on each edge (`JOINCMP_LATE`); a
    // cold block rebuilds a hot `x << K` whose hot uses take a shifted
    // operand (`COLDREMAT`). image exact 0.9684x -> 0.9420x, macOS cycles
    // 0.9850x -> 0.9736x; held-out compression -0.37%, pulldown -0.12%,
    // html +0.10% and httparse +0.37% non-placement (accepted). Read on
    // aarch64, `PLIRON_X=1` any target, `=0` off each.
    "PLIRON_LOOPROT_XPRED_A64",
    "PLIRON_LOOPROT_SUCCSINK_A64",
    "PLIRON_JOINCMP_LATE_A64",
    "PLIRON_COLDREMAT_A64",
    // 2026-12-23 (`docs/history/2026-12-23-paeth-ehcatch.md`): `slprec`
    // packs png's serial Paeth unfilter across channels, as LLVM's SLP does
    // (image exact 1.6232x -> 1.5218x; nothing else fires). Read only on
    // aarch64, where it was measured; `PLIRON_SLP_REC=1` on any target,
    // `=0` off. Test `slprec.rs`, stanza `slprec`.
    "PLIRON_SLP_REC_A64",
    // 2026-12-23 (same note): a callee with landing pads goes into an
    // invoke whose pad catches, the clone's invokes taking the catch action
    // (LLVM's clause merging). tokio 1.2418x -> 1.2236x, its 2310 tests
    // pass; held-out and the other popular crates unchanged. Read on
    // aarch64; `PLIRON_INLINE_EHCATCH=1` any target but wasm, `=0` off.
    // Stanza `ehcatch`.
    "PLIRON_INLINE_EHCATCH_A64",
    // 2026-12-23: memcmpk again after loadfwd2 (ruzstd 1.265x -> 1.160x).
    "PLIRON_MEMCMPK_LATE",
    // 2026-12-23 (`docs/history/2026-12-23-arrow-tokio-sort.md`): core's
    // sort partition. A const fn-pointer call is a direct call for the
    // repartitioner's cut-edge copies (`partition_lomuto_branchless_cyclic`
    // inlines, as under LLVM), and licm trusts the inlined `&T` freeze over
    // the loop's stores when the whole loop runs inside its region (the
    // pivot key). arrow 1.3212x -> 1.3107x, held-out regex +0.05%. Test
    // `licm_frozen_loop`, stanza `sortfnptr`. Off switches: `=0` each.
    "PLIRON_REPART_FNPTR",
    "PLIRON_LICM_FROZEN_LOOP",
    // 2026-12-22 (`docs/history/2026-12-22-native-siz-attack.md`): LLVM's
    // `MergeFunctions` with aliases at emission (`lower.rs` `merge_plan`),
    // only where rustc runs the LLVM pass (`State::merge_fns`). `__text`
    // -53.3 KB on the eight sizgenus inputs (serde-json -8.2%,
    // regex-automata -3.3%, syn -2.8%), held-out exact counts unchanged,
    // gate and crates tier 2 green. Off switch: `PLIRON_MERGEFN=0`.
    "PLIRON_MERGEFN",
    // 2026-12-21 (`docs/history/2026-12-21-wasm-strwork-div64.md`): on a
    // target with no one-instruction i64 multiply-high (wasm32), an i64
    // division by a constant that `divconst` cannot narrow stays
    // `i64.div_u`/`rem_u`/`div_s`/`rem_s` instead of a ~60-op magic
    // multiply built from four 32-bit products (`divconst` and the
    // egraph's `arithmetic.isle` rules), as LLVM's wasm backend keeps it.
    // dragon's `format_exact` divides by 10^9 113 times a call
    // (`div_2pow10`): wasm strwork +8.2% -> +2.3% against LLVM, the other
    // 15 kernels within noise, module -366 B. Native never sets it. Off
    // switch: `PLIRON_WASM_DIV64=0`.
    "PLIRON_WASM_DIV64",
    // 2026-12-22 (`docs/history/2026-12-22-wasm-waste.md`): the same for
    // i32 and narrower divisions by a constant that is not a power of two
    // (the egraph's `apply_div_const_magic_u32/s32` rules fired on every
    // target): `i32.div_u` is one op, the expansion about ten. wasm only;
    // `divconst` also deletes a dead kept division (`divchk` leaves one).
    // Bench -341 B, real.sh -795 B, kernel times within noise. Off switch:
    // `PLIRON_WASM_DIV32=0`.
    "PLIRON_WASM_DIV32",
    // 2026-12-22 (same note): wpeep's `ifarm_round` drops `i32.const 0;
    // i32.ne` and `eqz; eqz` ahead of `if`/`br_if`/`select`, an empty
    // `else`, and an empty then arm (condition inverted). Bench -327 B,
    // real.sh -425 B, times within noise. Off switch: `PLIRON_WASM_IFARM=0`.
    "PLIRON_WASM_IFARM",
    // 2026-12-21 (`docs/history/2026-12-21-sortw-reverse-vec.md`): native
    // `sortw` ran 1.305x LLVM's instructions, almost all in
    // `slice::reverse` (ipnsort reverses a descending run). The reverse
    // loop tests `n > i`, iv on the right: `loopidiom::count` kept the
    // predicate unswapped and `loopvec` bailed (`COUNT_SWAP`); bcheck saw
    // `(n-1)-(i+k) u< n` was a tautology but only skipped versioning, so
    // punroll's copies each kept the check (`BCHECK_FOLD_REVSUB` folds
    // it); loadfwd's load PRE put reloads of the Vec's ptr/len on the
    // back edge for a load after the loop (`LOADPRE_LOOPGUARD`: an edge
    // into a header carries a load only from inside that loop). sortw
    // 1.305x -> 0.908x instructions, 1.094x -> 0.941x cycles; sieve
    // 0.793x -> 0.747x; 19-kernel geomean -1.0%, none worse. Held-out
    // exact counts (callgrind): blind-sig -0.25%, regex +0.016%, the rest
    // within +-0.005%. Off switches: `PLIRON_COUNT_SWAP=0`,
    // `PLIRON_BCHECK_FOLD_REVSUB=0`, `PLIRON_LOADPRE_LOOPGUARD=0`.
    "PLIRON_COUNT_SWAP",
    "PLIRON_BCHECK_FOLD_REVSUB",
    "PLIRON_LOADPRE_LOOPGUARD",
    // 2026-12-21 (`docs/history/2026-12-21-memstride.md`): a runtime-size
    // copy whose size is a known multiple of a stride (`len *
    // size_of::<T>()`, read from its CLIF) keeps only the inline tiers
    // that hold a multiple of it; over 32 bytes it is the plain libc
    // call. Sizes a dropped tier covered still reach libc (a wrong stride
    // costs speed only; stanza `memstride` forces wrong ones). ctime
    // -20.3 KB, SIZ 1.142x -> 1.136x (regex-automata -11.6 KB). Held-out
    // exact counts: html -0.022%, blind-sig -0.16% (its RNG noise), the
    // other six within 0.001%. Off switch: `PLIRON_MEMFAST_STRIDE=0`.
    "PLIRON_MEMFAST_STRIDE",
    // 2026-12-22 (`docs/history/2026-12-22-memcpy-frontier.md`):
    // `PLIRON_MEMFAST_BARE`: a runtime-size copy site without the small
    // tiers (outside loops, in functions over `MEMFAST_SMALLFN` ops) is the
    // plain libc call, as LLVM emits, not `[16, 32]` inline ahead of it.
    // ctime 14 inputs -9.2 KB; held-out exact non-nop rust-json -0.07%,
    // the other seven within noise; kernels within noise. The only point
    // of the copy-expansion frontier that costs no speed: dropping any
    // small tier outside loops costs 0.1-0.8% on json/protobuf/pulldown.
    // Off switch: `PLIRON_MEMFAST_BARE=0`. Not on x86-64 (lowering asks
    // `PLIRON_MEMFAST_BARE_X64=1` there): appbench exact instructions
    // toml +0.34%, syn +0.15%, petgraph +0.11%, hashbrown -0.63% for
    // `.text` -7.6 KB (at `0f22cf1a` also bigint_modpow +6.9%).
    "PLIRON_MEMFAST_BARE",
    // 2026-12-21 (`docs/history/2026-12-21-memstride.md`): `COUNT_SWAP`
    // also let loopvec convert the early-exit equality loops of
    // `[ClassUnicodeRange]` (two fields, an exit each; ~270 instructions a
    // loop, LLVM keeps them scalar): regex-syntax +2.3% bytes. The swap now
    // applies only to loops with no other live exit. regex-syntax 256,958
    // -> 250,494 bytes (SIZ 1.142x -> 1.140x); native kernel object
    // byte-identical (sortw keeps its reverse); held-out exact counts:
    // html -0.009%, regex -0.0003%, the rest unchanged code. Off switch:
    // `PLIRON_COUNT_SWAP_ONEEXIT=0`.
    "PLIRON_COUNT_SWAP_ONEEXIT",
    // 2026-12-21 (`docs/history/2026-12-21-chars-alpha-attrib.md`): native
    // `chars_alpha` ran 0.89x LLVM's instructions at 1.10x its cycles: the
    // loop is bound by conditional-branch throughput (an M3 retires two a
    // cycle) and `'a'..='z' | 'A'..='Z'` stayed four compares. Step
    // `rangefold0` runs `rangefold` ahead of `ifconv2` and keeps the
    // result only when two intervals merged (`(c | 32) - 97 u< 26`).
    // chars_alpha 5.99M -> 4.84M cycles per op (LLVM 5.43M), chars_mixed
    // within placement; no other kernel's code changes. Held-out exact
    // counts: html +0.011% (lol_html's tag scanner: -71.8k conditional
    // branches, +81.8k other), blind-sig +0.064% in allocator/RNG
    // functions with no letter test (its known noise), the rest within
    // 0.002%. Off switch: `PLIRON_RANGEFOLD_EARLY=0`.
    "PLIRON_RANGEFOLD_EARLY",
    // 2026-12-21 (`docs/history/2026-12-21-parse-only-attrib.md`): native
    // `parse_only` was 1.12x LLVM. `cmpcancel` rewrites `(p - a) == b`
    // (a, b loop-invariant, the sub used only by the test) as
    // `p == a + b`: `cparm` merged `from_str_radix`'s lockstep len/ptr
    // params, so the digit loop paid a `sub` per digit. `bunroll` fully
    // unrolls a loop whose counter a dominating fact bounds (`len <= 8`
    // ahead of the unchecked digit loop), the last copy's exit a jump:
    // LLVM's `-unroll-max-upperbound` (without it LLVM's own repro runs
    // 1.20x the cycles). parse_only 5841M -> 4940M instructions per 100M
    // (LLVM 5340M), cycles ~1.13x -> ~0.89x LLVM; strwork -3.2%
    // instructions; the other kernels within 0.1%. Held-out exact counts
    // (callgrind) within +-0.01% on all eight. wasm: the module is
    // byte-identical (later steps reach the same code). Off switches:
    // `PLIRON_CMPCANCEL_SUB=0`, `PLIRON_BUNROLL_UB=0`.
    "PLIRON_CMPCANCEL_SUB",
    "PLIRON_BUNROLL_UB",
    // 2026-12-26: bounded unroll of relative pointer/value IVs (`base + off`
    // under `eq`/`ne`, exact in modular arithmetic), late round after
    // `looprot2`. httparse x86-64 -10.34M alone (8-byte TOKEN_MAP loop
    // unrolls into straight-line shrq+testb); 10/10 popular crates flat or
    // better. Off switch: `PLIRON_BUNROLL_REL=0`.
    "PLIRON_BUNROLL_REL",
    // 2026-12-21: on wasm `-O` (`small && hot > 1`), raise the cold inline
    // threshold from `limit.min(160)` to `limit.min(320)` and exempt from
    // `loopy` when a callee has `ci.nwarm == 0` (only cold/panic callees),
    // `ci.n <= 320`, and at most 3 distinct callers (`PLIRON_INLINE_WASM_LEAF_MAX`,
    // `PLIRON_INLINE_WASM_LEAF_CALLERS`). Lets `dragon::div_2pow10` (n=188,
    // 1 caller), `Big32x40::add` (n=299, 2 callers), and `Big32x40::mul_pow2`
    // (n=159, 3 callers) inline while leaving `dlmalloc::{insert,unlink}_large_chunk`
    // (5-6 callers) out of line. `bench/wasm`: `strwork` +11.8% -> +6.5%
    // (`--layouts=3`), +16.3% -> +9.9% (`--perturb=4`, 13.773ms -> 12.880ms),
    // `sieve` flat (-6.0% -> -6.1% `--perturb=4`), 16-kernel geomean 0.913 ->
    // 0.911 (+2,836 B). `regex-wasm`: code -660 B, obj -5,803 B. `dsa-bench`
    // (`literate-wasm`, 19 workloads, all equal results): swapped-order mean
    // 1.1035 -> 1.1000 (18 clean 1.110 -> 1.1055), raw +53.8 KiB (+0.18%),
    // pkg +21.7 KiB (+0.07%). `tests/wasm/run.sh`: all 4 legs pass.
    // Off switch: `PLIRON_INLINE_WASM_LEAF=0`.
    "PLIRON_INLINE_WASM_LEAF",
    // 2026-12-21: sub-knobs for the two-pass refined inline cost model
    // (`PLIRON_INLINE_TWOPASS=4`, `MODE=2`, `T=170`, `WARMCALL=0` in
    // `DEFAULT_VALUES`; off switch: `PLIRON_INLINE_TWOPASS=0`).
    // See `docs/history/2026-12-21-inline-cost-model-results.md`.
    "PLIRON_INLINE_TWOPASS_SPEC",
    "PLIRON_INLINE_TWOPASS_NOSAVE",
    "PLIRON_INLINE_TWOPASS_SLOTMEM",
    // 2026-12-21: keep `fanin` unit-consistent (`sn * n > orig_t * fanin`)
    // under `TWOPASS` instead of mixing clean `lc.n` with raw `orig_t`.
    // Eliminates the +31.0 KB `ctime-v3` growth over `TWOPASS=0` (and cuts
    // `num-bigint` +25.1 KB -> +7.1 KB, `regex-automata` +8.6 -> -2.5 KB,
    // `syn` -5.3 -> -21.9 KB): `ctime-v3` drops -66,214 B vs `FANIN=0`
    // (`-35,170 B` below `TWOPASS=0`, SIZ `1.1704 -> 1.1529x`, wasm +0 B).
    // Strictly beats `TWOPASS=0` on both architectures: ARM64 heldout 8/8
    // `ins 0.9969x`, `__text -17,088 B`; appbench-ext 5/5 `wall 0.998x` /
    // `cyc 1.011x` / `ins 1.083x`; kernels 19/19 clean; x86-64 appbench-w11
    // `instructions:u -0.049%`, `.text -59,584 B` (`-26,220 B` vs `FANIN=0`).
    // Off switch: `PLIRON_INLINE_TWOPASS_FANIN=0`.
    "PLIRON_INLINE_TWOPASS_FANIN",
    // 2026-12-21: preserve `WARMCALLS=3`'s zero-warm-call waiver inside
    // `TWOPASS` (`ci.nwarm == 0 && ci.n <= limit`) so panic-only leaves like
    // `tiny_skia::alpha_runs::AlphaRuns::break_run` (`n=167, lean=143,
    // calls=12, warm=0`) do not pay +240 phantom panic-call cost.
    // Closes the final speed regression from the inliner cost-model reform:
    // Linux x86-64 `tiny_skia_2d` drops `297,068k -> 292,161k` (-4.91M,
    // -1.652%, 3/3 runs identical; `-0.095%` vs `TWOPASS=0`), `hashbrown_100k`
    // `-0.594%` vs `def` (5/5 runs identical); `ctime-v3` +1,952 B (`SIZ
    // 1.1364 -> 1.1378x`, still -27,786 B below `TWOPASS=0`, `wasm +0 B`);
    // ARM64 heldout 8/8 `ins 1.0011x` vs `def` (`rust-html-rewriter 0.990x`),
    // appbench-ext 5/5 `1.020/1.081/1.024`, kernels 19/19 clean.
    // Off switch: `PLIRON_INLINE_TWOPASS_ZERO_WARM=0`.
    "PLIRON_INLINE_TWOPASS_ZERO_WARM",
    // 2026-12-21: invalidate `twopass_memo`, `twopass_spec_cache`, `lean_memo`,
    // `specref_cache`, and `specref_lean_cache` when `inline::run` mutates a
    // caller (matching `refsetups.remove` right above it), fixing stale cost
    // cache hits on SCC cycles. `ctime-v3` -5,040 B (`syn -5,376 B`, `SIZ
    // 1.1374 -> 1.1369x`, `CMP 1.151 -> 1.114x`, `wasm +0 B`); ARM64 heldout
    // 8/8 `__text -640 B` (6/8 exact `+0 B`, `regex -256 B`, `rust-html-rewriter
    // -384 B` on `cssparser::parse_until_before`); `appbench-ext` 5/5 `ins
    // 1.082 -> 1.081x`, `wall 1.039 -> 1.024x`.
    // Off switch: `PLIRON_INLINE_TWOPASS_INVAL=0`.
    "PLIRON_INLINE_TWOPASS_INVAL",
    // 2026-12-21: refuse `sroa::split` when a `Kind::Copy` alloca has an
    // untyped gap slice overlapping a `Kind::Pin` range (splitting it into
    // `i64` chunks cannot promote a single byte and severs `<2 x f64>` vectors
    // through GPR bounces in `NeonF64Butterfly16::perform_fft_contiguous`,
    // +64 insns / +6.2 pp `fft_f64` under early `sroa`). Alone: `ctime-v3`
    // -14,661 B (`syn -11,124 B`, `serde-derive -2,240 B`, `regex-syntax
    // -1,088 B`, `SIZ 1.1369 -> 1.1348x`, `CMP 1.131 -> 1.092x`), ARM64
    // heldout 8/8 `__text -5,184 B` (6/8 shrank), `STK` flat (`46,480 ->
    // 46,496 B`), `kernels` 19/19 clean, `appbench-ext` flat (`1.083x`).
    // Off switch: `PLIRON_SROA_NO_PINCOPY_GAP=0`.
    "PLIRON_SROA_NO_PINCOPY_GAP",
    // 2026-12-20: `PLIRON_EDGESEL_CMP`: walk up to 4 single-predecessor `brif`
    // hops in `edgesel::run` collecting canonicalized scalar `IntCC` facts and
    // fold implied `select` / `brif` ops (removes redundant `cmp x22, x21; csel`
    // in `toposort`'s `visited` scan loop). `appbench-ext`: 16 functions
    // changed, net `-50` non-nop static insns (`-512 B` padded; `BigInt::sub`
    // -10/-6, `GoodThomasAlgorithm::reindex_output` -8, `biguint_shl2` -8,
    // `bench_lz4` -6, `BigInt::add` -5, `div_three_halves_by_two` -4,
    // `BigUint::cmp` -3). Direct 20r interleaved A/B on macOS ARM64:
    // `petgraph_alloc` `0.9850x` wall / `0.9995x` ins (-39k) / `0.9961x` cyc
    // (-143k); other 4 workloads flat (`0.9999x..1.0003x` ins,
    // `1.0012x..1.0019x` cyc). `big-vps` `std` corpus (`PLIRON_VERIFY=full`):
    // 5,427 fns, `4,798 ok, 629 inconclusive, 0 bad, 0 panic`.
    // Off switch: `PLIRON_EDGESEL_CMP=0`.
    "PLIRON_EDGESEL_CMP",
    // 2026-12-20: `PLIRON_LOCAL_STORE_DSE`: linear per-block redundant-store
    // cleanup (`dse::local_redundant_stores`, right after `stmerge`). Rule A
    // drops plain `notrap` stores covered by a later plain `notrap` store on
    // the same commutative-`iadd` base (collapsing `fastcpy`'s duplicate tail
    // copies); Rule B drops little-endian 1-byte re-stores matching a live
    // wide store (including modular `iadd`/`isub` low bytes, collapsing
    // `lz4_flex::push_u16`'s 4 stores / 17 insns to 1 `strh`).
    // `appbench-ext` `lz4_roundtrip` (10r interleaved, macOS aarch64):
    // `0.985x / 1.178x / 0.996x` -> `0.977x / 1.146x / 0.979x` (-3.2 pp ins,
    // -1.7% cyc; `HashTable4K` `673 -> 643` insns, -96 B, zero extra spills);
    // 10 fns changed across `appbench-ext` (-384 B net, 9 shrank across
    // `lz4_flex`, `rustfft`, `core::ptr::drop_glue`, and `fmt::Debug`).
    // `heldout` 8/8: -118 static insns net (`blind-sig` `0.941x` wall /
    // `0.945x` cyc, `regex` `0.997x`, `rust-html-rewriter` `0.994x`,
    // `rust-compression` `1.015x` / `compress_block` -4 insns). `big-vps`
    // `std` corpus (`PLIRON_VERIFY=full`): 5,427 fns, `4,798 ok, 629
    // inconclusive, 0 bad, 0 panic`. Off switch: `PLIRON_LOCAL_STORE_DSE=0`.
    "PLIRON_LOCAL_STORE_DSE",
    // 2026-12-20: `PLIRON_IVSCALE`: scale a unit-step loop counter `i` directly
    // to `i << k` (`k in 1..=3`) when every non-compare use is `ishl i, k` and
    // every latch edge proves `i <_u lim` with `lim <=_u u_max >> k` (including
    // single-predecessor block params such as `umin(ushr(_, 3), ushr(_, 3))`).
    // Unblocked by defaulting `PLIRON_EH_FREQ=1` on ARM64 (`0082d849`).
    // Eliminates `lsl x19, x10, #3` (`88/746` samples) in `lz4_flex`'s
    // `count_same_bytes`. `appbench-ext` 5/5: `lz4_roundtrip` `1.016x / 1.180x /
    // 1.018x` -> `0.996x / 1.178x / 0.995x` (wall / ins / cyc, inverting LLVM
    // on wall and cycles), geomean `1.027x / 1.089x / 1.030x`. `heldout` 8/8:
    // 7/8 exact disasm `SAME`; `rust-compression` (`brotli::enc`) 6 fns
    // (`FindAllMatchesH10` `591 -> 589`), `56.22 -> 56.26M` ins, `15.99 ->
    // 15.91M` (`0.995x`) cyc in 10r. `big-vps` `std` corpus
    // (`PLIRON_VERIFY=full`): 5,427 fns, `4,798 ok, 0 bad, 0 panic`.
    // Off switch: `PLIRON_IVSCALE=0`.
    "PLIRON_IVSCALE",
    // 2026-12-20: `PLIRON_PLACE_OPT`: local search on the finished machine-block
    // placement order (`vendor/cranelift-codegen/src/machinst/placement.rs`,
    // `MAX_OPT = 320`, up to 3 passes): moves a block's hottest successor
    // fallthrough run directly behind it whenever expected taken-transfer mass
    // drops. Repairs all three ins-wall paradox held-out programs (macOS ARM64,
    // 15 interleaved rounds): `pulldown-cmark` `1.044 -> 1.013x` wall (`-3.0%`),
    // `1.033 -> 1.011x` cyc; `regex` `1.008 -> 0.986x` wall (`-2.2%`),
    // `1.008 -> 0.999x` cyc; `rust-compression` `1.044 -> 1.031x` wall
    // (`-1.2%`), `1.025 -> 1.011x` cyc; `rust-protobuf` `0.908 -> 0.901x` wall.
    // Flat on `blind-sig`, `blake3-scalar`, `rust-json`. Caveat:
    // `rust-html-rewriter` shows a small paired cycle regression on 8-copy
    // `placement.py` (`+0.80%` `[+0.43..+1.77]`, `p=0.0156`; paired ins
    // `-0.066%`, `p=0.29`; apparent `+1.27M` ins in single-binary A/B was
    // runtime `RandomState` variance of `4.08M` / `3.77%`). `ctime-v3` 14/14:
    // zero compile-time penalty on clean 5-crate re-check (`0.997x-1.003x`
    // low-spread inputs), RSS flat, code size smaller on 5/5 big crates
    // (`-0.11%..-0.30%`, 14-crate geomean `1.189x -> 1.188x`; wasm untouched).
    // Off switch: `PLIRON_PLACE_OPT=0`.
    "PLIRON_PLACE_OPT",
    // 2026-12-20: `PLIRON_MUL_SHL_FOLD` / `PLIRON_SUB_BOUND_FOLD`: fold
    // `(x << k) * C` to `x * (C << k)` (exact mod `2^W`, `arithmetic.isle:733`
    // only handles `k == 1`) and eliminate redundant `v + K` wraparound and
    // `v + K <= base` bounds checks when `v <= base - M` (`0 <= K <= M`) and
    // `base >= M` (including non-underflowing `isub` guards `sub <= base` &&
    // `base - sub >= k`). `lz4_flex::compress_internal<HashTable4K>`: `489`
    // static insns (smaller than LLVM `496`), isolated 4k roundtrip `1.201x ->
    // 1.144x` ins (`-276.5M`) and `1.032x -> 1.010x` cyc (decompress `0.945x`
    // cyc). `appbench-ext` 5/5: `lz4_roundtrip` `1.082x -> 1.044x` wall,
    // `1.252x -> 1.191x` ins (`-6.1 pp`), `1.070x -> 1.044x` cyc; geomean
    // `1.051x -> 1.048x` wall, `1.112x -> 1.102x` ins, `1.046x -> 1.042x` cyc.
    // `heldout` 8/8: 7/8 exact disasm `SAME`; `rust-compression` (`brotli::enc`)
    // 9 fns `-128 B` (`3.554 -> 3.509 ms`, `0.987x`). `big-vps` `std` corpus
    // (`PLIRON_VERIFY=full`): 5,427 fns, `4,798 ok, 0 bad, 0 panic`.
    // Off switches: `PLIRON_MUL_SHL_FOLD=0`, `PLIRON_SUB_BOUND_FOLD=0`.
    "PLIRON_MUL_SHL_FOLD",
    "PLIRON_SUB_BOUND_FOLD",
    // 2026-12-20: `PLIRON_SLP_PAIR_INV`: pack repeated adjacent `notrap`
    // 8-byte scalar store pairs (`f64`/`i64`, values defined outside the
    // block, `>= 2` pairs or `>= 3` when lanes differ) into unaligned 128-bit
    // vector stores sharing one `splat` (+ `insertlane`). Turns
    // `SpecFromElem::from_elem` (`Complex<f64>`) from `movsd=20` to `4`
    // (`movupd=6 -> 14`). `fft_f64` 299.55M -> 291.23M (-8.33M, 1.290x LLVM),
    // `lz4_roundtrip` -1.84M, `petgraph_alloc` -7.5k, `GEOMEAN (5) ins 1.192x`.
    // Verified on `std` corpus (4,350 fns, 0 panics, `PLIRON_VERIFY=full`).
    // Off switch: `PLIRON_SLP_PAIR_INV=0`.
    "PLIRON_SLP_PAIR_INV",
    // 2026-12-20: `PLIRON_UNROLL_KEEP_VEC`: query `loopvec::wants_loop`
    // (exact read-only `plan_with_band1`) in `s_unroll2`/`s_unroll3` and
    // tightened `loopvec::may_vectorize` (pre-`egraph` deferral in `s_unroll`)
    // before flattening fixed-trip loops. `eq_ci` `2,308 -> 480 B` (44 NEON).
    // `rust-html-rewriter` `OnTagNameExpr` `12,368 -> 5,408 B` (`-16 KB`
    // `__TEXT`), wall `0.977x`, ins `0.973x`, cyc `0.984x`. `nbody` `0.973x`
    // (86 NEON, exact checksum), `sortw` `0.994x`, `sieve` `1.007x`.
    // `appbench-ext` 5/5: wall `1.066x -> 1.066x`, ins `1.111x -> 1.111x`,
    // cyc `1.060x -> 1.055x`. `heldout` 8/8 non-PGO: wall geomean `0.994x`
    // (3/8 IDENT); PGO spot-check: `rust-html-rewriter` `0.997x` ins /
    // `0.999x` cyc, `pulldown-cmark` `1.001x` ins / `1.003x` wall. `ctime-v3`
    // 14/14: `-320 B` (12/14 `+0 B`). `smoke` `defer_miss.py`: `vec 73->73`,
    // 8 changed fns (all shrank; 15 residual `cmp3`/`mcrdwrap` misses from
    // `jumpthread` merging). `PLIRON_VERIFY=full`: smoke 3,949 ok / 0 fail,
    // std 265 ok / 0 fail. Off switch: `PLIRON_UNROLL_KEEP_VEC=0`.
    "PLIRON_UNROLL_KEEP_VEC",
    // 2026-12-20: `PLIRON_LOOPVEC_BAND1`: let `loopvec` see through
    // non-escaping `band(acc, K)` masking on `Opcode::Band` reductions
    // (`acc &= cond` on Rust `bool`), accept `icmp` mask deltas when
    // `post_mask == Some(1)`, retry `unroll=1` at full 128-bit `i8x16` width,
    // and allow `db == xb` local defs in `exit_bare` so exact-16 post-tested
    // loops skip the scalar remainder. `ctime-v3` 14/14: `+956 B` (mostly
    // `exit_bare` fast-exit clones in `aho-corasick` `SlimNeon<1..4>` +576 B).
    // `appbench-ext` 5/5: `1.052x` wall / `1.111x` ins / `1.050x` cyc (vs
    // `1.071x / 1.111x / 1.054x`). `heldout` 8/8: `0.992x-1.013x` wall,
    // `1.000x-1.002x` ins (2/8 IDENT). `nbody` `1.005x`, `sieve` `1.006x`.
    // `PLIRON_VERIFY=full` corpus replay (x64): smoke 3,949 ok / 0 fail,
    // std 265 ok / 0 fail. Off switch: `PLIRON_LOOPVEC_BAND1=0`.
    "PLIRON_LOOPVEC_BAND1",
    // 2026-12-20: `PLIRON_COLMAP_HASH`: back sparse `State` `ColMap`/`ColSet`
    // tables with a power-of-2 open-addressed Fibonacci-hash `Vec<u64>` index
    // (`hslots`, packing `(ord << 32) | (1 + pos)` so misses never chase
    // `ents`), keeping `calls`/`intrinsics`/`invokes` dense and scanning
    // `reps.keys()` in `stepcache.rs` instead of the CGU's `region_parent`.
    // Eliminates 96.7-112.3 MB of sparse `idx` waste per `cgu-4` crate.
    // `big-vps` x86-64 A/B (16/16 byte-identical rlibs `EQ`): `DECAY-0`
    // `-10.3` to `-54.1 MiB` (`syn cgu-4` `451.4 -> 403.7M`, `ra cgu-16`
    // `663.8 -> 609.7M`); `DEFAULT-ALLOC` `-20.4` to `-71.9 MiB` (`syn cgu-8`
    // `754.5 -> 682.6M`, `ra cgu-8` `828.6 -> 765.2M`), `dCPU` avg `-1.4%`.
    // macOS ARM64: `-16.2` to `-50.7 MiB`, `+0.05%` to `+0.24%` retired insns.
    // Off switch: `PLIRON_COLMAP_HASH=0`.
    "PLIRON_COLMAP_HASH",
    // 2026-12-20: `PLIRON_VREBUILD_ID` / `PLIRON_VWIDEN_ID`: fold
    // `insertlane` chains that rebuild a vector from matching `extractlane`s
    // of the same source back to the source (`ops_i32` 147 -> 92 lines,
    // `ops_i64` 79 -> 63), and fold lane-by-lane `uextend`/`sextend` widen
    // chains (including two-stage `i8x16 -> i8x8 -> i16x8` / `i16x8 -> i16x4
    // -> i32x4` from `core::arch::wasm32`) to `uwiden_{low,high}` /
    // `swiden_{low,high}` (`arch_u8x16_sum` 253 -> 55 lines, `ext=52 -> 4`).
    // Together with `tf::SIMD128` (`777747d6`) and wasm `fcmp` (`f8c000ae`),
    // `wasmsimd.wasm` drops `16,703 -> 14,140 B` (`13,900 B` with
    // `PLIRON_VSIMD_FMINMAX=1`). Verified on `std` corpus (4,350 fns,
    // `3,912 ok, 438 inconclusive, 0 panics`, `PLIRON_VERIFY=full`) and
    // `tests/wasm/simd.sh`. Off switches: `PLIRON_VREBUILD_ID=0`,
    // `PLIRON_VWIDEN_ID=0`.
    "PLIRON_VREBUILD_ID",
    "PLIRON_VWIDEN_ID",
    // 2026-12-20: `PLIRON_ADDRDIST_INV` (under `PLIRON_ADDRDIST`, x86-64 only):
    // distribute loop-invariant terms out of shifted load/store addresses
    // `base + ((inv + x) << K)` into a unique preheader (splitting a single
    // non-loop `brif` edge on demand), folding `iadd(a, a)` as `sh + 1` and
    // sharing one `i << (J + K)` per block. Cuts `MixedRadix8xnAvx::transpose`
    // (`n=146 -> 130`, `rsp=7 -> 0`), `perform_column_butterflies` (`404 -> 380`),
    // and `Butterfly512Avx64::row_butterflies` (`565 -> 513`, `rsp=105 -> 86`).
    // Combined with `slotprov`: `fft_f64` 337.45M -> 299.38M (-38.07M, 1.326x
    // LLVM, 1.041x wall), `GEOMEAN (5)` `wall 0.996x / ins 1.197x`. Verified on
    // `std` corpus (4,350 fns, 0 panics, `PLIRON_VERIFY=full`) and 5/5
    // `appbench-ext`. Off switch: `PLIRON_ADDRDIST_INV=0`.
    "PLIRON_ADDRDIST_INV",
    // 2026-12-20: `PLIRON_LOADFWD_SLOTPROV`, `PLIRON_DSE_SLOTPROV`,
    // `PLIRON_VECSLOTFWD_DSE`: consult `slotprov` in `loadfwd` and `dse` for
    // stack slots whose only non-benign uses are pure-counter dynamic-offset
    // accesses, decode `icmp ult/ule idx, bound` (`bound <= 16`) dynamic slot
    // loads into exact element demands in DSE, and run `s_dse3` after
    // `s_vecslotfwd` when it fires. Eliminates all 7 `ss32` reloads and all 8
    // `ss32` stores in `MixedRadix8xnAvx::perform_column_butterflies`
    // (`fft_f64` 339.34M -> 326.61M, -12.73M; `petgraph_alloc` 1.270x ->
    // 1.265x). Verified on `std` corpus (4,350 fns, 0 panics,
    // `PLIRON_VERIFY=full`) and 5/5 `appbench-ext`. Off switches: `=0`.
    "PLIRON_LOADFWD_SLOTPROV",
    "PLIRON_DSE_SLOTPROV",
    "PLIRON_VECSLOTFWD_DSE",
    // 2026-12-20: `PLIRON_VRP_LATCH_RANGE`: compute inductive `[0, hi]` upper
    // bounds for multi-predecessor block params whose every incoming edge
    // passes either an `iconst <= hi` or a `brif` arm proving `arg <= hi`
    // (`ult`/`ule`, or `ne`/`slt`/`sle` on `pv + 1`), propagate `Ishl` in
    // `Ranges::at_d`, and run `vrp_post_iv` right after `ivmerge`. Eliminates
    // 10/10 bounds checks in `Butterfly512Avx64::column_butterflies_and_transpose`
    // (`cmp=10 -> cmp=2`, 435 -> 379 static insns, `fft_f64` 409.12M -> 386.71M,
    // -22.41M). Verified identical across `corpus-x64def` (10,825 fns) and
    // `appcorpus` (11,196 fns). Off switch: `PLIRON_VRP_LATCH_RANGE=0`.
    "PLIRON_VRP_LATCH_RANGE",
    // 2026-12-20: `PLIRON_ALIGN16_LOCAL` (x86-64 only): keep non-escaping
    // over-aligned local allocas (allowing `llvm.lifetime.{start,end}`,
    // `llvm.memcpy`/`memmove`, and `llvm.memset`) at 16-byte `stack_addr`
    // alignment instead of `band(iadd(stack_addr, align-1), -align)`, since
    // every x86-64 vector load/store emits unaligned `vmovups`/`movdqu` and
    // `plain_mf` never sets `aligned`. Removes dynamic 32-byte alignment
    // across all 4 `rustfft` AVX kernels (`align32=0`) so `slotprom`/
    // `loadfwd`/`dse` see them. Measured on `big-vps` x86-64 `fft_f64`:
    // 427.49M -> 411.19M (-16.29M) initially and -7.24M further after
    // `lifetime`/`mem` intrinsic allowance. Off switch:
    // `PLIRON_ALIGN16_LOCAL=0`.
    "PLIRON_ALIGN16_LOCAL",
    // 2026-12-20: `PLIRON_LOOPIDIOM_NUW`: record `GepNoWrapFlags::NUW` pointer
    // `iadd` results into isolated `VFacts::gep_nuw` (surviving `egraph`
    // `iconst K` GVN and `idx * 2 -> idx + idx` strength reduction, with
    // `retarget_aliases` ahead of `egraph`) so `loopidiom::trips_ptr` drops
    // redundant `uge` wraparound guards and constant/scaled alignment checks.
    // `reset_u16` `184 -> 28 B`, `fill_dyn` `196 -> 32 B`, `miniz-oxide`
    // `CompressorOxide::reset` `608 -> 256 B` (`miniz-oxide -672 B`).
    // `ctime-v3` 14/14: `-672 B`, 0 regressions. `appbench-ext` 5/5: exact
    // same `ins` on every workload (`1.111x`). `heldout` 8/8: 5/8
    // byte-identical, `rust-compression` `0.987x` wall / `0.989x` cyc.
    // `PLIRON_VERIFY=full` corpus replay (x64): smoke 3,949 ok / 0 fail,
    // std 265 ok / 0 fail. Off switch: `PLIRON_LOOPIDIOM_NUW=0`.
    "PLIRON_LOOPIDIOM_NUW",
    // 2026-12-20: `PLIRON_INLINE_SINGLE_LIVE`: require live
    // `adj.callers(cs) == Some(1)` (not only the run-start `single` snapshot)
    // before granting the `free` single-caller inline exemption. Earlier
    // inlines clone calls into new callers, so stale `single` callees survive
    // with `callers >= 2` (e.g. serde-json `ValueVisitor::deserialize_any`
    // under `PLIRON_INLINE_GROWTH=640`: `single=true` with `callers=4`,
    // exploding `3map::visit_map` `848 -> 6,880 B`; `SINGLE_LIVE` removes
    // 94.7% of that jump). `ctime-v3` 14/14: `-5,824 B` (`syn -4,960 B`,
    // `regex-wasm -648 B`, `serde-json -216 B`, 0 regressions). `appbench-ext`
    // 5/5: `ins 1.112x` / `cyc 1.049x` (vs `1.111x` / `1.056x`). `heldout`
    // 8/8: 5/8 byte-identical, `rust-html-rewriter` `-6,016 B` `.text`
    // (`servo_arc` `7,040 -> 976 B`). Off switch: `PLIRON_INLINE_SINGLE_LIVE=0`.
    "PLIRON_INLINE_SINGLE_LIVE",
    // 2026-12-20: `PLIRON_INLINE_LOOPCOMB`: shape dense warm-call `#[inline]`
    // dispatchers (`nwarm >= 12` and `nwarm_ops < nwarm * 160`) down to the
    // combinator hint band (`hint.min(2)`) even when called inside a loop
    // (e.g. `num-bigint` `Mul::mul`: 21/965, `MulAssign`: 14/582 inside
    // `BigUint::pow`). `ctime-v3` 14/14: geomean `0.99726x` (`-24,044 B`
    // total; `num-bigint -7,116 B` `0.9697x`, `serde-derive -16,384 B`,
    // `regex-syntax -912 B`, `serde-json +0 B`, wasm `+0 B`). `appbench-ext`:
    // `ins 1.111x` (vs `1.111x`), `bigint_modpow 1.065x` ins / `1.009x` cyc.
    // `heldout` 8-app non-PGO: `ins 1.0002x`, `wall 0.9700x`, `cyc 1.0044x`.
    // Off switch: `PLIRON_INLINE_LOOPCOMB=0`.
    "PLIRON_INLINE_LOOPCOMB",
    // 2026-12-24: `PLIRON_INLINE_MOVE`: the body of a callee whose last site
    // is being inlined (the deadfree sweep erases it next) moves into the
    // caller instead of being cloned. Compile time only, objects identical
    // (regex-syntax native and wasm32, regex-automata, syn, polars_core).
    // polars_core insn:u -2.0%, regex-syntax -1.3%, syn -1.0%.
    // Off switch: `PLIRON_INLINE_MOVE=0`.
    "PLIRON_INLINE_MOVE",
    // 2026-12-24: `PLIRON_INLINE_CARRY`: the full inliner run's cost-model
    // memos carried into the touched run (`inline2`), each under its own
    // in-run invalidation rule. Compile time only, objects identical
    // (regex-syntax native and wasm32, syn, syn -g, regex-automata,
    // polars_core). polars_core insn:u -0.97%, syn -1.2%.
    // Off switch: `PLIRON_INLINE_CARRY=0`.
    "PLIRON_INLINE_CARRY",
    // 2026-12-24: `PLIRON_MEMCPYOPT_WALKMEMO`: memcpyopt's per-candidate
    // walks share what is per function between two forwards (a
    // destination's `base_walk`, the nonlocal writer list, one
    // `reached_after` per writer range). Compile time only, objects
    // identical (regex-syntax, regex-automata, syn, polars_core).
    // polars_core insn:u -0.23%. Off switch: `PLIRON_MEMCPYOPT_WALKMEMO=0`.
    "PLIRON_MEMCPYOPT_WALKMEMO",
    // 2026-12-24: `PLIRON_INLINE_MOVEKIND`: the inliner's move path skips
    // side-table removes on entities of a kind the table never keys.
    // `PLIRON_INLINE_FROZENLA`: `frozen_of`'s caller leaf args once per
    // `frozen_args` call. Compile time only, objects identical
    // (regex-syntax, regex-automata, syn, polars_core). polars_core insn:u
    // -0.70% and -0.08%. Off switches: `=0`.
    "PLIRON_INLINE_MOVEKIND",
    "PLIRON_INLINE_FROZENLA",
    // 2026-12-25: `PLIRON_INLINE_FROZENSKIP`: `frozen_args` skips its
    // per-load base walks when no frozen record's region is on the clone's
    // chain and the function has no frozen param (no tag is then
    // possible). Compile time only, objects identical (regex-syntax native
    // and wasm32, syn, syn -g, regex-automata, polars_core). polars_core
    // insn:u -0.48%, syn -1.4%. Off switch: `PLIRON_INLINE_FROZENSKIP=0`.
    "PLIRON_INLINE_FROZENSKIP",
    // 2026-12-20: `PLIRON_INLINE_SWITCHSHAPE`: prevent bottom-up self-blinding
    // on large-enum `derive(Clone)` bodies (`Token::clone` <- `CowRcStr::clone`).
    // (1) `param_uses` takes `max` instead of `sum` across mutually-exclusive
    // `SwitchOp` arms (handling internal `if/else` diamonds; zero overhead when
    // no `SwitchOp` exists); (2) `State::comb_shape` keeps `combinator_shape`
    // sticky across all `inline::run` rounds in a CGU (separate non-loop/in-loop
    // bits, captured before a caller absorbs its first callee).
    // `rust-html-rewriter`: `bl Token::clone` `2 -> 27` (LLVM `24`), arm64
    // `__text` `-16,832 B` (`-2.35%`; `cssparser -14.8%`, `selectors -33.6%`),
    // x64 `.text` `1,153,693 -> 1,131,737 B` (`-21,956 B`, `-1.90%`), exact
    // `callgrind` `60,867,271 -> 60,867,131` (`-140` ins, `-0.00023%`).
    // `heldout` 8/8 net `__text` `-20,736 B`. `appbench-ext` 5/5 flat (`ins
    // 1.114x` exact). `ctime-v3` 7 crates: `SIZ 1.209x -> 1.208x`, zero
    // regressions. Off switch: `PLIRON_INLINE_SWITCHSHAPE=0`.
    "PLIRON_INLINE_SWITCHSHAPE",
    // 2026-12-20: `PLIRON_INLINE_TRAMPOLINE`: cap the callsite threshold at
    // `limit` when duplicating a large (`n > limit`) address-taken (`taken=true`)
    // callee into a `FnOnce::call_once` / `vtable::call_once` shim or thin
    // forwarding/negation wrapper (`size <= 16` ops, e.g. `move |s, a| !f(s, a)`).
    // `rust-html-rewriter`: `OnAttributesExpr` `32,896 -> 13,824 B` (`-58.0%`),
    // `compiles1_0s_0` `6,512 -> 1,904 B` (`-70.8%`), `selectors_vm`
    // `142,512 -> 120,368 B` (`-15.6%`), `__text -22,720 B` (`-3.25%`).
    // Combined with `PLIRON_LOOPVEC_BAND1_ALLTRUE`: `heldout` 8/8 net `__text`
    // `-24,448 B` (`6/8` exact `+0 B`, `pulldown-cmark -1,728 B`,
    // `rust-html-rewriter -22,720 B`, `0.994x` wall / `0.970x` cycles);
    // `appbench-ext` 5/5 flat (`ins 1.114x`); `ctime-v3` 7 crates `SIZ 1.208x`
    // exact. Off switch: `PLIRON_INLINE_TRAMPOLINE=0`.
    "PLIRON_INLINE_TRAMPOLINE",
    // 2026-12-20: `PLIRON_LOOPVEC_BAND1_ALLTRUE`: lower 128-bit `Band`
    // reductions with `post_mask == Some(1)` via `vall_true(band(v, splat(1)))`
    // (`uminv.16b` on aarch64, `pcmpeq`+`pmovmskb`/`ptest` on x86-64,
    // `i8x16.all_true` on wasm) instead of a 4-step `shuffle`+`band`
    // (`ext.16b`+`and.16b`) tree. Exact-equal for all lane values.
    // Standalone `eq_ci`: `123 -> 115` instructions (`-8` insns / `-32 B`);
    // `rust-html-rewriter` `selectors_vm -48 B`. Off switch:
    // `PLIRON_LOOPVEC_BAND1_ALLTRUE=0`.
    "PLIRON_LOOPVEC_BAND1_ALLTRUE",
    // 2026-12-20: `PLIRON_SWITCH_BITTEST`: native non-dead-default switches
    // that collapse into a single profitable `BitTest` cluster (`span < 64`,
    // `<= 3` distinct targets; `switch_gcc::single_bit_test`) emit a 64-bit
    // bitmask test + compares ahead of `dense_switch` instead of a sparse
    // indirect jump table (e.g. `lol_html`'s `tag_name_state`). Reuses
    // `switch_gcc` without enabling full `PLIRON_SWITCH_GCC=1`. 8-app
    // held-out (macOS): 5/8 apps byte-identical, `rust-html-rewriter`
    // `-1,728 B` `.text` (PGO) / `-1,216 B` (non-PGO), PGO cycles `-1.0%` to
    // `-3.8%` (IPC `4.49->4.69` / `4.69->4.80`, reversed 15 rounds `4.748` vs
    // `4.791 ms`, `23.03M` vs `23.25M` cyc). Off switch:
    // `PLIRON_SWITCH_BITTEST=0`.
    "PLIRON_SWITCH_BITTEST",
    // 2026-12-20: Two-phase PGO inlining (`inline`/`inline2` with PGO
    // thresholds suppressed, then `inline-pgo`/`inline2-pgo` with profile
    // thresholds enabled) and runtime-size `memcpy`/`memmove`/`memset`
    // profiling (`PLMEM01`, native only; guarded exact-width fast path in
    // `lower.rs`). Affects PGO builds only (0% non-PGO byte change).
    // Held-out 8-app macOS (15 rounds): `pliron-pgo/pliron` 0.999 -> 0.981*
    // (-1.9%), `pliron-pgo/llvm` 1.010 -> 0.992, `pliron-pgo/llvm-pgo`
    // 1.082* -> 1.061* (`regex` 1.090* -> 0.958). Build-loop tradeoff:
    // ~+7 s across the 8-app suite (70 s vs 54 s for `llvm-pgo`;
    // `docs/history/2026-12-20-pgo-endgame.md`). Off switches:
    // `PLIRON_PGO_INLINE_TWOPHASE=0`, `PLIRON_PGO_MEMOP=0`.
    "PLIRON_PGO_INLINE_TWOPHASE",
    "PLIRON_PGO_MEMOP",
    // 2026-12-19: `PLIRON_RETEST_TRICHOTOMY`: track a signedness-safe 3-bit
    // `< / == / >` trichotomy mask in `edgeknown::retests`, resolve `BlockArg`
    // aliases across single-`jump` trampolines, collapse 2-block `Ord::cmp`
    // cascades into one strict relational compare, and emit branchless
    // `select` when both arms converge on one block (diffing ≤ 2 scalar args).
    // Eliminates the triple/double `cmp` in `BinaryHeap::sift_down` and 3 more
    // sites in `petgraph::algo::dijkstra::with_dynamic_goal`:
    // x86-64 `petgraph_alloc` 12.675 -> 10.896 ms, 79.11M -> 77.23M insns
    // (-1.88M, -2.37%, 1.267x LLVM), 52.72M -> 45.71M cycles (-7.01M, -13.29%,
    // 1.160x LLVM); ARM64 9.592 -> 8.551 ms, 90.25M -> 88.47M insns (-1.78M,
    // -1.97%, 1.172x LLVM), 41.00M -> 37.85M cycles (-3.15M, -7.69%, 1.120x
    // LLVM). All 4 other `appbench-ext` workloads 0.9995x-1.0005x insns on
    // both architectures (all checksums exact). `std` corpus 4,075/4,075 clean
    // under `PLIRON_VERIFY=full --check`. Off switch: `PLIRON_RETEST_TRICHOTOMY=0`.
    "PLIRON_RETEST_TRICHOTOMY",
    // 2026-12-19: `PLIRON_MEMSET_FWD_XBLK`: propagate constant-byte
    // `memset` fill facts in `memcpyopt::memset_fwd_fn` across unique-pred
    // edges and full multi-pred RPO intersections (for tracked non-escaping
    // allocas that are both filled and copied-from in different blocks;
    // `last_ms` stays per-block). Cuts `miniz-oxide` stack frames 546,768 ->
    // 202,544 B (-344,224 B, 2.787x -> 1.032x LLVM; `ParamsOxide::new`
    // 89,360 -> 48 B, `CompressorOxide::{default,new,with_params}` 89,456 ->
    // 4,480 B) and 12-crate native `ctime-v3` sum 1.415x -> 0.928x
    // (geomean 1.194x -> 1.099x; +0 B on the other 11 crates).
    // Off switch: `PLIRON_MEMSET_FWD_XBLK=0`.
    "PLIRON_MEMSET_FWD_XBLK",
    // 2026-12-19: `PLIRON_MTHELP`: when `cgupool::submit` hits
    // `PLIRON_CGU_INFLIGHT`, run one runnable pool unit on the main thread
    // instead of sleeping in `cv_wait` (`src/cgupool.rs`). Evaluated after
    // zig-zag ordinal alignment (`662fece0`): macOS `ctime-v2` (8 inputs)
    // MEM 1.194x -> 1.155x (-3.3%, +2.4 pts; v1 1.176x -> 1.143x), CMP
    // 0.927x (every raw pliron input faster, syn 0.96x RSS / 0.90x wall),
    // SIZ 1.128x identical; big-vps x86-64 `sc1` warm mean wall -2.3% at
    // flat RSS (+0.33%; regex-automata -14.3 MiB / -410 ms), 16/16 syn
    // `.rcgu.o` byte-identical. Off switch: `PLIRON_MTHELP=0`.
    "PLIRON_MTHELP",
    // 2026-12-19: `PLIRON_MEMSET_FWD`: after `sroa`/`srcfwd2`, forward
    // constant-byte `llvm.memset` fills of non-escaping allocas through
    // `llvm.memcpy`/`llvm.memmove`, coalesce adjacent/overlapping same-byte
    // `llvm.memset`s, and drop `llvm.memset`s to dead allocas. Collapses
    // `HuffmanOxide::default()` chains: `miniz-oxide` 59,472 -> 57,824 B
    // (-1,648 B, -2.77%, 1.58x -> 1.53x), `CompressorOxide::reset` 992 -> 764 B
    // with stack frame 6,928 -> 48 B; +0 B on all 10 other ctime-v3 crates.
    // Off switch: `PLIRON_MEMSET_FWD=0`.
    "PLIRON_MEMSET_FWD",
    // 2026-12-19: `PLIRON_CARRYCHAIN`: fold `h + (a+b <u a ? 1 : 0)` carry
    // chains into one `iadd.i128` (native only; wasm skipped) so x64 emits
    // `add; adc $0` instead of `cmp; mov; cmova [rip]; add` and aarch64 emits
    // `adds; adc xzr`. Eliminates the post-rebase `bigint_modpow` regression:
    // macOS aarch64 32.27 -> 19.56 ms (-39.4% wall, 1.667x -> 1.010x LLVM,
    // 1.620x -> 1.007x cyc, 613.7M -> 536.9M ins); big-vps x86-64 629.6M ->
    // 574.2M ins (0.9120x), 230.9M -> 209.2M cyc (0.9058x), 11/11 other
    // appbench/appbench-ext workloads 0.9999x-1.0007x ins.
    // Off switch: `PLIRON_CARRYCHAIN=0`.
    "PLIRON_CARRYCHAIN",
    // 2026-12-19: `PLIRON_STEPCACHE`: content-addressed on-disk per-step /
    // whole-pipeline cache (`~/.cache/pliron-steps`, soft-cap LRU
    // `PLIRON_STEPCACHE_MB` default 2048). Soundness fixes landed in `bd2c4bec`
    // and `da4ba39d` (`ns1` data-only verbatim remap ICE fix + full transitive
    // dep-graph `PLIRON_BUILD_ID` hash without `git HEAD`). Verified:
    // eviction pressure (`PLIRON_STEPCACHE_MB=1`, 6/6 byte-identical across
    // `pulldown-cmark`/`rust-json`/`regex`, 39M -> 16M LRU drop), 5-crate
    // cold/warm eval (45/45 byte-identical, cold -0.4%..+2.3%, warm -38.6%
    // CPU / -29.9% wall), and `crates.py --tier 1` (`d5cc2e3f`: 23/23 ok
    // both cold 926.9s and real warm 435.4s = -53.0%, 1.45x faster than
    // stock 632.7s, 0 pliron-only; `rustfft` SIGILL reproduces identically
    // with `PLIRON_STEPCACHE=0`).
    // Gated off by default on Windows (`#[cfg(not(windows))]`): 33k tiny pipe
    // files hit bimodal ~1.2 s NTFS stalls (`unicode-norm` 1913 -> 493 ms and
    // `kernels` 1944 -> 1155 ms with `PLIRON_STEPCACHE=0`, `e7b85589`).
    // Automatically disabled under `PLIRON_OPT_BISECT`. Off switch:
    // `PLIRON_STEPCACHE=0` (opt-in on Windows: `PLIRON_STEPCACHE=1`).
    #[cfg(not(windows))]
    "PLIRON_STEPCACHE",
    // 2026-12-19: `PLIRON_LUTCORR`: fold dense constant-sink `llvm.switch`
    // statements into linear/correction/raw lookup tables (LLVM
    // SwitchToLookupTable), after fixing cond_br range-check dominance,
    // allowing dead pure ops in `None` default arms, and gating tables at
    // >=4 distinct cases (so 2-3 case `sort_by` switches stay cmp+csel).
    // 8/8 ctime-v2 strictly smaller: gimli -13,078 B (-15.58%, all 7
    // register_name -> 64 B), syn -1,584 B, regex-syntax -592 B,
    // regex-automata -448 B, kernels -288 B, kernels-wasm -116 B,
    // aho-corasick -112 B, regex-wasm -1 B. Runtime: native strwork
    // -2.177% insns/op (REAL win, placement.py), wasm strwork -1.3%
    // (`--perturb=8 --best`, range [-2.5%..-0.5%]).
    // Off switch: `PLIRON_LUTCORR=0`.
    "PLIRON_LUTCORR",
    // 2026-12-19: `PLIRON_LUTCORR_SPLIT`: when a constant-sink `llvm.switch`
    // spans > MAX_N (4096) due to sparse vendor discriminants (e.g. DWARF
    // `i16` enums with `0x1f20..`/`0x2001..`), peel off dense clusters
    // (`len >= 8`, `span <= MAX_N`, `density >= 25%`) behind an unsigned
    // range guard so `lutcorr` folds the core table. Requires the unique
    // `st.counter` LUT global naming fix in the preceding commit (two folds
    // in one function previously collided on `__pliron_lut.<fn>.1`).
    // `gimli` 65,836 -> 54,348 B (-11,488 B, -17.45%, 1.090x -> 0.900x LLVM;
    // -29,574 B / -35.24% total from R12), 7/8 other ctime-v2 byte-identical,
    // SIZ v2 geomean 1.177 -> 1.149. Exhaustive 8-enum gimli check (all
    // 65,536 u16 inputs for DwAt/DwTag/DwForm/DwLang static_string+Display
    // and 256 u8 for DwOp/DwAte/DwEhPe/DwCfa) matches LLVM bit-for-bit.
    // Off switch: `PLIRON_LUTCORR_SPLIT=0`.
    "PLIRON_LUTCORR_SPLIT",
    // 2026-12-19: `PLIRON_CONSTLOAD_UNIFORM`: fold a non-volatile `i8` load
    // from an `inbounds` (possibly dynamic) GEP into an immutable global
    // whose bytes are all identical (no relocs), e.g. `core::fmt`'s 64-byte
    // `ZEROES`. Lets `ZEROES.is_char_boundary(n)` fold constant true so the
    // linker dead-strips `slice_error_fail` -> `slice_error_fail_rt` ->
    // `Range<u32>::Debug::fmt` + `char::escape_debug_ext` + panic strings.
    // Cuts `wasmbench.wasm` 121,421 -> 111,342 B (-10,079 B, -8.3%; 110,686 B
    // / 1.136x with std path remap); `--perturb=8 --best` geomean 0.944 ->
    // 0.942 across all 16 wasm kernels; native ctime inputs unchanged.
    // Off switch: `PLIRON_CONSTLOAD_UNIFORM=0`.
    "PLIRON_CONSTLOAD_UNIFORM",
    // 2026-12-19: `PLIRON_LTO_STREAM`: stream `SerFunc` records straight into
    // `miniz_oxide::deflate::core::compress_to_output` without allocating
    // `Vec<SerFunc>`, the full uncompressed `ir: Vec<u8>`, or `compress_to_vec`'s
    // `ir.len()/2` pre-allocation. Cuts `regex-syntax` RSS 397.9 -> 391.7 MiB
    // (fp 294.7 -> 286.9 MiB, 54% of remaining LTO_IR gap) and `syn` RSS
    // 673.2 -> 668.8 MiB (fp 600.9 -> 596.4 MiB) with flat wall time and
    // identical rlib size. Off switch: `PLIRON_LTO_STREAM=0`.
    "PLIRON_LTO_STREAM",
    // 2026-12-18: `PLIRON_MEMFAST_NODROP`: skip `small_fn` expansion for
    // runtime-size `memcpy`/`memmove` inside `drop_glue` / `Drop::drop`
    // bodies while keeping cycle-block expansion on. Shaves 3,248 B on
    // `regex-syntax` (54% of the remaining 6,016 B `MEMFAST_SMALLFN`
    // delta, from monomorphized `Drain<T>` drops); `kernels`, `syn`,
    // `kernels-wasm`, and `regex-wasm` are unchanged (+0 B). Off switch:
    // `PLIRON_MEMFAST_NODROP=0`.
    "PLIRON_MEMFAST_NODROP",
    // 2026-12-18: `PLIRON_MEMFAST_NOCOLD`: skip the 6-block runtime-size
    // memcpy/memmove fast path (`small_copy_or_call`) in blocks already
    // marked cold by `cold_blocks()` (`is_cold(cb)`). Size: regex-syntax
    // -1,824 B (370,940 -> 369,116), kernels -328 B (53,189 -> 52,861),
    // syn -96 B (1,068,667 -> 1,068,571); wasm inputs byte-identical.
    // `harness/placement.py --copies 8 --stat min`: hashmap (-0.029% insns,
    // +0.16% cyc) and sortw (-0.007% insns, +0.03% cyc) flat within noise.
    // Off switch: `PLIRON_MEMFAST_NOCOLD=0`.
    "PLIRON_MEMFAST_NOCOLD",
    // 2026-12-20: `PLIRON_MEMFAST_COMPACT`: compact `small=true` inline
    // `small_copy_or_call` expansion (`n < k` before `n > 2k`, shared
    // `src_end`/`dst_end` negative displacements). `ctime-v3` 14-crate exact
    // text bytes -6,552 B (1.1896 -> 1.1874, zero crates grew); macOS
    // `appbench-ext` 5/5 flat-or-faster (lz4 1.146 -> 1.143x ins); Linux
    // x86-64 `appbench` 8/8 .text -1,876 B and 6/8 faster (geomean -0.103%
    // ins; syn -0.345%, serde_json -0.338%, regex_search +0.393%).
    // Off switch: `PLIRON_MEMFAST_COMPACT=0`.
    "PLIRON_MEMFAST_COMPACT",
    // 2026-12-18: `PLIRON_NOCAP_FAST`: replace the `Capture` and depth-0
    // `CapNode::wf` `ascent!` Datalog tables with a flat CSR `u64` bitmask
    // worklist solver (`nocapture::solve_mask_fixpoint`, exact match).
    // Drops `regex-wasm` `nocap` transient peak footprint by 23 MiB
    // (269 -> 246 MiB); 5/5 SHA-256 byte-identical across ctime inputs.
    // `=0` restores the `ascent!` runs.
    "PLIRON_NOCAP_FAST",
    // 2026-12-19: `PLIRON_NOWRITE_FAST`: replace `nowrite`'s `WriteFx`
    // `ascent!` Datalog table with a flat `Vec<bool>` reverse-BFS solver
    // (exact match verified by `nowrite::tests::fast_matches_ascent_writefx`).
    // 8/8 `ctime-v2` SHA-256 byte-identical; `regex-wasm` RSS 300.2 -> 292.4 MiB.
    // `=0` restores the `ascent!` run.
    "PLIRON_NOWRITE_FAST",
    // 2026-12-20: `PLIRON_JT_REUSE_PARAM`: `jumpthread::round`'s export
    // `repair` path checks whether `s` already has a block param carrying the
    // exact same value across `term`, every `extra` edge, and the retargeted
    // edge before appending a new param. Eliminates shift-register duplicate
    // params (miniz_oxide `decompress_with_limit` had 60 params on `block1488`,
    // mostly copies of `(v8427, v8647)` and `(v6623, v6799, v6975)` added on
    // every `jtr` round): dwl `15,184 -> 9,808 B` (`-5,376 B` / `-35.4%`),
    // max params `60 -> 10`, spills `781/798 -> 200/192`, frame `0x250 -> 0x120`;
    // `ctime-v3` `SIZ 1.1896 -> 1.1811` (13/14 crates byte-identical);
    // `rust-compression` `-4,800 B`, wall `0.969x`, cyc `0.974x`, ins `1.000x`
    // (other 7 heldout binaries byte-identical). `=0` disables.
    "PLIRON_JT_REUSE_PARAM",
    // 2026-12-19: `PLIRON_REPART_PRUNE_FREF`: after `cut_copies` and
    // `add_copy_closure` finish, demote single-foreign-copy (`<= 1`)
    // `repart`-promoted `Internal -> External/Hidden` roots back to
    // `Internal` if every foreign caller now holds a local copy and no
    // static ref / opaque slot / export requires `Hidden`. Zero MEM cost;
    // shrinks 5/6 native `ctime-v2` inputs (0 regressions, -5,232 B total):
    // kernels -288 B, regex-syntax -400 B, syn -64 B, aho-corasick -768 B,
    // regex-automata -3,712 B, gimli +0 B. `=0` disables.
    "PLIRON_REPART_PRUNE_FREF",
    // 2026-12-14: Wave 6, `PLIRON_UNREACH_PHI_X64` (x86-64 only: where it
    // was measured). `unreach` threads an edge whose constants decide a
    // test toward the `unreachable` trap into the trap, so the branch that
    // chose the edge goes with it; wasm has done this since 2026-11-16
    // (`PLIRON_UNREACH_PHI`, whose `=0` turns it off here too).
    // `str::chars()` is the case: a continuation byte is
    // `*iter.next().unwrap_unchecked()`, and native kept
    // `p == end ? null : p` as a `cmov` in front of each load.
    // Linux x86-64, 8-app bench, exact instructions: syn_parse -1.79%
    // (1.051x -> 1.032x LLVM), the other seven within 0.002%; `.text`
    // -8.8 KB. Windows, 31 interleaved trials: syn 0.968x -> 0.961x, median
    // geomean 1.011x -> 1.005x. docs/history/2026-12-14-wave4-specref.md,
    // "Wave 6".
    "PLIRON_UNREACH_PHI_X64",
    // 2026-12-14: Wave 5, `PLIRON_INLINE_LEAN_DISC`: the lean-wrapper test
    // of `PLIRON_INLINE_LEAN` takes a callee's lean size less what the lean
    // wrappers inlined into it added, and applies to a callee that passes
    // the plain score too. Inert without a lean threshold (the x86-64
    // default is `PLIRON_INLINE_LEAN_X64` in `DEFAULT_VALUES`, with the
    // numbers of the pair).
    "PLIRON_INLINE_LEAN_DISC",
    // 2026-12-14: Wave 4, `PLIRON_INLINE_SPECREF`: the inliner sizes a callee
    // with the constant bytes a call site passes *by reference* (stores,
    // constant-length copies and immutable-global loads into the stack slot
    // an argument points at, followed through the straight-line blocks ahead
    // of the call: `inline_cost::ref_consts`). winnow's `ws` is
    // `take_while(0.., (b' ', b'\t'))`: the range and the byte pair reach a
    // 2,043-op closure through a slot, its `match (start, end)` then picks
    // one of four scan loops, and the raw size kept it a call into an
    // 832-byte body (LLVM's `ws` is a 26-instruction loop). Taken only when
    // the specialized size is at most 15% of the raw one
    // (`PLIRON_INLINE_SPECREF_PCT`). Linux x86-64 PMU, 8-app bench, 8/8
    // checksums equal to LLVM's: `toml_roundtrip` -30.14M retired
    // instructions (1298.30M -> 1268.16M, 1.123x -> 1.097x LLVM), the other
    // seven within 0.01% (33 symbols change, all in toml_edit and winnow);
    // `.text` -8,256 B (3,255,287 -> 3,247,031). Windows wall time, three
    // interleaved runs: `toml_roundtrip` 0.7..1.0% faster in every median,
    // 8/8 checksums; hashbrown_100k reads 2.4..4.2% slower in this binary
    // and 3% faster in a control with the same decisions and another layout
    // (the history file has the table).
    // `=0` off, and that build is byte-identical to the one before the code
    // existed. Measured and left opt-in the same day
    // (docs/history/2026-12-14-wave4-specref.md): `PLIRON_PARTINLINE_PEEK`
    // (syn_parse +0.27% instructions), `PLIRON_DEADBACK` (no change alone),
    // `PLIRON_LICM_EXTCAP` (no change), `PLIRON_INLINE_SPECLEAF=3` (toml
    // -0.45% instructions, but hashbrown +1.5..6% and regex +1% cycles in
    // three runs).
    "PLIRON_INLINE_SPECREF",
    // 2026-12-14: Wave 8, `PLIRON_INLINE_SPECREF_LEAN` (`=0` off). A
    // callee with no warm call, at a site that passes it constants by
    // reference, is scored by its lean size there and the caller's growth
    // budget charged that size: what `PLIRON_INLINE_SPECREF` leaves a call
    // once the dispatch above it is inlined (winnow's `take_till1` under
    // `take_while(1.., BASIC_UNESCAPED)`, 878 raw ops and 124 lean, in
    // toml_edit's `basic_chars`). Linux x86-64, 8-app bench, exact
    // instructions, 15 reps: toml_roundtrip 1258.42M -> 1233.69M (-1.97%,
    // 1.089x -> 1.067x LLVM), the other seven within 0.01%; geomean 1.0186
    // -> 1.0161; `.text` +6,272 B. Windows wall time, 31 interleaved
    // trials: toml 1.020x -> 1.007x (median), geomean 1.018x -> 1.014x;
    // 8/8 checksums on both. `=0` is byte-identical to the build before.
    // docs/history/2026-12-14-wave4-specref.md, "Wave 8".
    "PLIRON_INLINE_SPECREF_LEAN",
    // 2026-12-14: the single-caller rule's looping-engine guard leaves a
    // callee with no call alone (x86-64; `PLIRON_INLINE_LOOPENG_LEAF=0`
    // off, `=1` on every target). tiny-skia's lowp blend stages kept the
    // fourth channel's closure a call on Windows. Windows, 31 trials:
    // tiny_skia_2d 1.084x -> 0.969x LLVM, geomean 1.015x -> 1.002x; Linux
    // instructions identical on the 8 apps, `.text` -11.3 KB.
    // docs/history/2026-12-14-wave4-specref.md, "Wave 10".
    "PLIRON_INLINE_LOOPENG_LEAF_X64",
    // 2026-12-14: Wave 3 middle-end parser/serializer collapse:
    // - `PLIRON_PHISIMP_EARLY`: simplify inlined parameter block-args ahead of
    //   instcombine, memcpyopt, constcopy and sroa-fwd;
    // - `PLIRON_SROA_PINE` + `PLIRON_SROA_DCEPAD`: writeback-only extent
    //   pinning on consuming drops and unreachable pad-region pruning ahead of
    //   SROA;
    // - `PLIRON_SRCFWD_PHITOUCH` + `PLIRON_SRCFWD_BPSRC`: linear block-arg /
    //   select pointer-join tracking (`nowrite`-aware) and sound capture-checked
    //   block-param fill-copy forwarding in `memcpyopt::run_srcfwd`, paired
    //   with single-block `[lifetime.start(s) .. lifetime.end(s)]` splicing;
    // - `PLIRON_FMTFAST_EXT`: multi-piece `invoke` sequences (0-arg landing
    //   pads), dynamic-vtable single-piece `write_str` dispatch (`Display::fmt`
    //   / `&mut dyn fmt::Write`), and `<&&str as Display>::fmt` in `fmtfast`.
    // Linux x86-64 PMU (8/8 bit-exact, zero regression on any app): `.text`
    // -17.2 KB (4,892,685 -> 4,875,505 B; Windows exe -62 KB), `toml_roundtrip`
    // -16.20M retired instructions (1.145x -> 1.131x insns, L1i misses 4.628x
    // -> 3.758x; Windows 0.993x-0.998x), `serde_json` -3.35M insns (1.003x ->
    // 0.998x vs LLVM), `syn_parse` -2.99M insns (Windows 0.982x-0.992x),
    // `hashbrown_100k` -0.80M insns (0.829x cycles), `tiny_skia_2d` -0.65M
    // insns (0.915x insns), 8-app geomean 0.999x cycles / 1.037x insns.
    // `=0` disables each knob independently.
    "PLIRON_PHISIMP_EARLY",
    "PLIRON_SROA_PINE",
    "PLIRON_SROA_DCEPAD",
    "PLIRON_SRCFWD_PHITOUCH",
    "PLIRON_SRCFWD_BPSRC",
    "PLIRON_FMTFAST_EXT",
    // 2026-12-14: pre-SROA/post-nocap `memcpyopt::run_srcfwd` forwarding of
    // temporary fill-copies from local allocas (`PLIRON_SRCFWD_ALLOCA`,
    // including write-side stores into the temp `PLIRON_SRCFWD_WSTORE`,
    // `writefx` isolated-alloca readonly call touches `PLIRON_SRCFWD_WFX`,
    // byte-range conflict precision `PLIRON_SRCFWD_RANGES`, and bounded
    // aligned `nocap` readonly call-argument readers `PLIRON_SRCFWD_CALLARG`,
    // paired with backward consumer->fill-copy stale `llvm.lifetime` marker
    // cleanup) plus compact call-free leaf-loop (`<= 64` insts) invariant
    // extending-load hoisting in CLIF LICM (`PLIRON_LICM_EXTLOAD`).
    // Collapses `winnow`/`toml_edit`/`syn` combinator move chains before SROA:
    // `.text` -77.9 KB (4,972,809 -> 4,894,945 B), `toml_roundtrip` -33.15M
    // retired instructions (`CALLARG` alone -7.92M; 1.175x -> 1.146x insns),
    // `syn_parse` -20.23M retired instructions (1.083x -> 1.074x insns),
    // `hashbrown_100k` -6.78M insns (0.858x cycles), `flate2_deflate` -3.53M
    // insns, `regex_search` -1.99M insns (0.983x cycles), 8-app Linux x86-64
    // PMU geomean 0.997x cycles / 1.000x wall (5/8 apps faster than LLVM,
    // 8/8 bit-exact). `=0` disables each knob independently.
    "PLIRON_LICM_EXTLOAD",
    "PLIRON_SRCFWD_ALLOCA",
    "PLIRON_SRCFWD_WSTORE",
    "PLIRON_SRCFWD_WFX",
    "PLIRON_SRCFWD_RANGES",
    "PLIRON_SRCFWD_CALLARG",
    // 2026-12-14: post-taildup/webmerge late VRP sweeps (`vrp_late`,
    // `vrp_late2`, folding newly constant `icmp`s and their same-block `brif`s
    // in one pass) plus range-inequality (`URange`) and multi-hop block-param
    // / ancestor-target (`dt.block_dominates(tgt, bj)`) branch threading in
    // `brthread` (2-round convergence in `s_brthread`). Threads quote-counting
    // and ASCII range checks in `toml_write::string::write_toml_value` and
    // parser combinator match loops: `.text` -10.0 KB (4,982,829 -> 4,972,809 B),
    // `syn_parse` -9.25M retired instructions (-5.80M branches, Windows 0.992x),
    // `toml_roundtrip` -9.05M retired instructions (-0.88M branches, Windows
    // 1.113x, Linux 1.135x), `serde_json` -0.45M insns (1.000x exact), 8-app
    // Linux PMU geomean 0.995x-1.004x wall / 1.001x-1.002x cycles and Windows
    // Alder Lake geomean 1.030x (8/8 bit-exact). `PLIRON_VRP_LATE=0` and
    // `PLIRON_BRTHREAD_PARAM=0` disable each independently.
    "PLIRON_VRP_LATE",
    "PLIRON_BRTHREAD_PARAM",
    // 2026-12-14: multi-stage conjunctive drop-glue entry guards (`1..=4`
    // stages, e.g. `toml_edit::repr::Decor` `*p == -1 && *(p + 24) == -1`),
    // `ptrtoint` pointer-niche `Option<Box<T>>` guards, dead `assume` backward
    // slicing, bottom-up wrapper propagation, and doomed cleanup-block skipping
    // in `partinline`. Isolated A/B on Linux x86-64 PMU (8/8 bit-exact):
    // `toml_roundtrip` -11.92M retired instructions (1,381.65M -> 1,369.73M,
    // 163.44 -> 153.98 ms, 1.195x -> 1.185x insns), `syn_parse` -0.90M retired
    // instructions, `.text` +1.9 KB (+0.04%). `PLIRON_PARTINLINE_MULTI=0` off.
    "PLIRON_PARTINLINE_MULTI",
    // 2026-12-14: thread correlated constant-equality/comparison facts across
    // multi-instruction pure test blocks in `brthread` (un-sharing GVN-merged
    // `icmp` conditions and peeling single-pred block-param constants) and
    // lower dense 6..=64-span `eqtree` chains (>=40% density) into a single
    // `br_table`. Collapses 38-arm `match &str` daisy chains such as
    // `syn::ident::parsing::accept_as_ident` into one 8-entry jump table
    // (-672 B in `accept_as_ident`, -20.7M retired instructions in `syn_parse`:
    // 1.098x -> 1.089x insns, 1.089x -> 1.076x wall, 8-app Linux cycles geomean
    // 1.019x -> 1.016x, 8/8 bit-exact). `PLIRON_BRTHREAD_EQ=0` and
    // `PLIRON_EQTREE_TABLE=0` disable each independently.
    "PLIRON_BRTHREAD_EQ",
    "PLIRON_EQTREE_TABLE",
    // 2026-12-14: fold multi-variant affine niche-range select compares and
    // 1-to-1 switches (`select(cond, add(zext?(sub(raw, lo)), off), untagged)`)
    // plus two-constant select compares directly to single tests on `raw` /
    // `cond` in `instcombine::fold_niche_discr` and `clif::niche`. Collapses
    // 7-op `cmovaeq` chains on `syn::buffer::Entry` (`peek_punct` /
    // `TokenBuffer`) and `Option<RawInner>` drop guards to single `cmpl`
    // instructions. Linux x86-64 PMU isolated over `bce41338` (8/8 bit-exact):
    // syn_parse 1.134x -> 1.071x wall (1.085x cycles, insns 1.176x -> 1.141x),
    // toml_roundtrip 1.272x -> 1.158x wall (1.184x cycles, L1i misses 4.704x ->
    // 3.004x), hashbrown_100k -3.4% insns. `PLIRON_NICHE_DISCR=0` off.
    "PLIRON_NICHE_DISCR",
    // 2026-12-13: bounded constant-trip natural-loop unrolling on pliron IR
    // (after sroa, before constload) plus CLIF const_tables integer load
    // folding before egraph/egraph2. Unrolls fixed-table slice::Iter loops
    // carrying pointer relocations (e.g. proc_macro2::parse::ident's 10-entry
    // raw/byte/c-string prefix table, dropping syn_parse libc memcmp calls
    // from 2,767,089 to 406,809) and folds inline constant-length memcmp
    // .rodata loads into immediates. Linux x86-64 PMU (8/8 bit-exact):
    // syn_parse 1.134x -> 1.107x wall (insns 1.176x -> 1.135x), regex_search
    // 1.078x -> 1.013x wall, toml_roundtrip 1.272x -> 1.258x wall, 8-app
    // geomean 1.049x -> 1.033x wall (1.051x -> 1.032x cycles); Windows
    // Alder Lake syn_parse 1.031x -> 0.990x. `PLIRON_IRUNROLL=0` and
    // `PLIRON_CLIF_CONSTLOAD=0` disable each independently.
    "PLIRON_IRUNROLL",
    "PLIRON_CLIF_CONSTLOAD",
    // 2026-12-20: include 1-byte immutable globals in `const_tables`
    // (`pliron-clif-lower/src/lower.rs`) and fold `n == 1` constant operands
    // in `memcmpk` (`pliron-clif-opt/src/memcmpk.rs`). Removes `.rodata`
    // byte loads for `== "i"` / `== "s"` / `== "n"` and peeled
    // `eq_ignore_ascii_case("i")` loops (`parse_attribute_flags` 576 -> 544 B
    // matching LLVM, `eq_i_s` 108 -> 52 B, `eq_ci_i_s` 124 -> 68 B,
    // `ctime-v3` -320 B across 4.39 MB). `PLIRON_CONST_BYTE=0` off.
    "PLIRON_CONST_BYTE",
    // 2026-12-14: rewrite constant-core-template core::fmt::write calls
    // into their concrete write_str sequence. Linux appbench isolated the
    // pass against the same backend with PLIRON_FMTFAST=0: toml_roundtrip
    // retired instructions 1,475,443,795 -> 1,409,684,793 (-4.46%), all
    // checksums bit-exact, with no measured movement in the other seven
    // workloads beyond allocator-seed noise. The proof rejects mutable or
    // custom templates, escaping argument memory, fallible multi-piece
    // writers, and invokes. `PLIRON_FMTFAST=0` off.
    "PLIRON_FMTFAST",
    // 2026-12-13: widen adjacent scalar qword copies and swaps into one
    // unaligned 16-byte vector access per side on x64/aarch64. This is the
    // PikeVM `mem::swap` shape; Windows Alder Lake appbench medians (7
    // interleaved trials, 8/8 checksums bit-exact) were regex_search
    // 205.99 -> 201.13 ms (-2.4%) with the 8-app candidate/base geomean
    // 0.990x. `PLIRON_MEMWIDE=0` off.
    "PLIRON_MEMWIDE",
    // 2026-12-12: native 256-bit AVX2 vector lowering. memchr 166/166,
    // aho-corasick 265/265 and tiny-skia +avx2 218/218 pass; AVX2 kernels
    // shrink substantially (memchr about -40%) and the SlimAVX2 constructor
    // regression is fixed by low-half extraction elision plus copy joining.
    // `PLIRON_AVX2_YMM=0` keeps the legacy 128-bit legalization.
    "PLIRON_AVX2_YMM",
    // 2026-12-19: keep native f32/f64 simd_fma/relaxed_fma as vector llvm.fma
    // (wasm stays scalar: pliron-wasm P::Fma is scalar-only). Closes aarch64
    // fft_f64 1.829x -> 1.368x (0.996x with VecFmulElem + IVSR_INV) and
    // x86-64 fft_f64 vfmadd*sd -> vfmadd*pd (3.30x -> 2.64x with
    // PLIRON_VSHUF256_SPLIT). `PLIRON_VEC_FMA=0` opts out.
    "PLIRON_VEC_FMA",
    // 2026-12-19: lower 256-bit pliron.vshuffle.* directly on 128-bit halves
    // (and coalesce memory fallback loads/stores to I8X16/I64/I32/I16) instead
    // of 32 single-byte stack copies. x86-64 fft_f64: 1234.01 -> 141.75 ms
    // (28.74x -> 3.30x LLVM; movzbl/movb 7680/7680 -> 0/0 across the 3 hot
    // rustfft routines). `PLIRON_VSHUF256_SPLIT=0` opts out.
    "PLIRON_VSHUF256_SPLIT",
    // 2026-12-19: AVX1-only 256-bit ymm lowering for f64x4/f32x8 (plus
    // ABI-local per_fn_wide_avx with st.leaf_memo invalidation so baseline
    // functions like Iterator::collect::<Box<[__m256d]>> don't poison
    // #[target_feature(enable = "avx", "fma")] routines). x86-64 fft_f64:
    // 113.23 -> 75.56 ms median / 50.69 ms min (2.64x -> 1.76x / 1.30x quiet);
    // Butterfly512Avx64 row_butterflies 17661 -> 580 insns (LLVM 984),
    // column_butterflies_and_transpose 5152 -> 499 insns (LLVM 364), zero
    // AVX2-only encodings. `PLIRON_AVX1_YMM=0` opts out.
    "PLIRON_AVX1_YMM",
    // 2026-12-12: rotate each natural loop once. After the exit-test header
    // rotates, its first body block becomes the new header; rotating that
    // block too cascaded down the body and copied the whole first iteration
    // ahead of the residual loop. Direct members of a loop already rotated
    // in the pipeline are skipped; nested loops keep their own innermost loop.
    // appbench x64 .text: winnow 14,775 -> 11,913 B, serde_json parse_line_col
    // 7,104 -> 5,824 B, winnow try_from_dec_int<i64> shape 808 -> 464 B,
    // total 2,772,360 -> 2,730,968 B; executed instructions were neutral
    // (all eight workloads within ±0.2%). `PLIRON_LOOPROT_ONCE=0` off.
    "PLIRON_LOOPROT_ONCE",
    // 2026-12-12: x64 allocation-time memory operands for read-only integer
    // ALU/cmp/test/cmov/imul r/m inputs. The vendored x64 backend reads this
    // knob directly and defaults it the same way; see
    // vendor/cranelift-codegen/PLIRON_PATCH.md for measurements. `=0` off.
    "PLIRON_X64_ANYMEM",
    // 2026-12-07: compact orphaned append-only IR pool entries at the
    // post-inline CGU boundary. Native kernel output is identical (0 of
    // 1513 functions differ), wasm output is byte-identical, and syn peak
    // RSS drops 26.7 MiB by construction; the compaction runs once per
    // CGU rather than adding an optimization tradeoff. `=0` off.
    "PLIRON_IRCOMPACT",
    // 2026-12-21: also run `compact_ir_pools()` immediately after `inline`
    // (`src/cgupool.rs:iropt_head`), before `iropt_tail` peaks. On `dsa`
    // `cgu-1` (`DECAY-0`, `big-vps`): `literate-seal` 967.8 -> 878.6 MB
    // (-89.2 MB / -9.2%, .text +0 B), `literate-mls` 778.2 -> 700.8 MB
    // (-77.4 MB / -9.9%, .text +0 B), `literate-eval-gen` 3901.2 -> 3712.2 MB
    // (-189.0 MB / -4.8%, 427.1 -> 410.5s, .text +216 B); also saves another
    // -23.8 to -31.9 MB on top of `PLIRON_CHUNK=1`. Pure live-span
    // compaction; `PLIRON_IRCOMPACT_POSTINLINE=0` off.
    "PLIRON_IRCOMPACT_POSTINLINE",
    // 2026-12-21: backend-internal MIR-level sub-CGU chunking for oversized
    // single-CGU crates (`cgu-1`, `>=4096` mono items, `optimize != No`,
    // non-incremental, non-wasm, `debuginfo == None`, `bitcode_needed == false`,
    // non-LTO, default `cutcopy=80`), merged via `ld -r --unique` with promoted
    // bridge symbols localized via `llvm-objcopy --localize-symbols`.
    // Eliminates the `cgu-1` live-IR spike (`literate-eval-gen` `DECAY-0`:
    // 3901.2 -> 2106.3 MB, 0.972x stock 2166.7 MB, .text +0.63%;
    // `literate-seal` 967.8 -> 613.7 MB, 81/81 tests; `literate-mls` 778.2 ->
    // 503.4 MB warm, 5/5 tests). On `ctime-v3` `cgu-1` (`-C embed-bitcode=no`),
    // `regex-automata` (4,395 roots) drops 5.2s/590MB -> 4.4s/533MB (-15.4%
    // wall, -9.7% RSS); all smaller crates stay below threshold (0 delta).
    // `appbench-w11` (x86-64, `syn` k=3): 8/8 checksums match, flat runtime.
    // `crates.py --tier 1` forced `min=1`: 24/24 crates, 0 pliron-only failures.
    // Full x64 `std` corpus (`PLIRON_VERIFY=full`): 5428 fns, 4798 ok, 630
    // inconclusive, 0 bad, 0 panic. Off switch: `PLIRON_CHUNK=0`.
    "PLIRON_CHUNK",
    // 2026-12-18: intern identical live constant undef shells in
    // `sroa::mk_const` (keyed by `(type, ConstVal)`). Eliminates ~36% of
    // arena ops on syn and cuts peak RSS across `harness/ctime.py`:
    // syn 784.0 -> 726.7 MiB (-57.3), regex-syntax 437.9 -> 413.9 (-24.0),
    // regex-wasm 372.6 -> 349.4 (-23.3); geomean 1.386x -> 1.326x LLVM
    // (MEM 76 -> 80) and CMP 0.957x -> 0.923x (103 -> 106). The wasm
    // `matmul` blocker (+13.3%) was an `indvars::run_loop` self-increment /
    // HashMap-order bug (fixed in `27961102`); after that fix all 16 wasm
    // kernels are flat (`matmul` -0.2% [-0.2%..0.1%], 176/180 bodies
    // instruction-identical, module -278 B) and native kernels were already
    // no-loss (`hmget` -2.85%, `matmul` -0.31% instructions).
    // `PLIRON_CONSTINTER=0` off.
    "PLIRON_CONSTINTER",
    // 2026-12-03: edgefwd declines to clone a pure forwarder body into an
    // edge whose jump target dominates the predecessor — a loop-closing edge.
    // The clone deletes the dedicated latch edge block that mergechain/loop
    // rotation use; in regex's varint reader it directly caused the
    // post-rebase residual. A constant-only-body narrowing was measured too:
    // deterministic aarch64-linux callgrind put it within +473/-399
    // instructions of the uniform guard per program, so the simpler CFG rule
    // stays uniform. Totals versus the old behavior: regex x0.992171
    // (-352,063), pulldown-cmark x0.996051 (-181,425), rust-json x0.999848
    // (-7,072), rust-protobuf x0.999612 (-24,126), rust-html-rewriter
    // x0.999476 (-48,297). `PLIRON_EDGEFWD_BACKEDGE_GUARD=0` off.
    "PLIRON_EDGEFWD_BACKEDGE_GUARD",
    // 2026-12-03: per-slice passthrough discrimination — slices of a
    // scalarized aggregate that only round-trip memory->SSA-phi->memory
    // (never computed on) stay in memory instead of threading block params.
    // Evidence (commit e27943df): syn .text -3,072 B, regex-syntax -48,
    // mov-xzr -13%/-9%, parser-stress exact instructions neutral; gate
    // 151/151 swept with the knob on; fuzz 49/49 knob-on. Zeroing-in on
    // LLVM's xzr-direct shape one slice at a time. `=0` off.
    "PLIRON_SROA_PERSLICE",
    // 2026-12-03: vector copies join copypair shapes + a second copypair
    // round after stepsink. The egraph2 elaborator re-places readonly
    // can_move loads next to their uses, interleaving ldr q/str q so
    // pair fusion never fires on memcpy pieces; the late run regroups
    // exactly that shape (regrouped loads drop can_move). Width-preserving
    // reorder only — no lane reinterpretation. Evidence (commit 8340c202):
    // regex-syntax -240 B, syn -1,552 B, kernels unchanged; isolated 128B
    // copy 17 -> 9 instructions, LLVM's grouped ldp q/stp q shape; heldout
    // protobuf/regex runtime neutral (fires in cold copy code). Gate
    // 148/148 green swept with both on. `PLIRON_COPYPAIR_VEC=0` /
    // `PLIRON_COPYPAIR2=0` off.
    "PLIRON_COPYPAIR_VEC",
    "PLIRON_COPYPAIR2",
    // 2026-12-02: zero profile count is coldness evidence only where the
    // profile saw the function run (the never-ran-callsite reject, the
    // count-0 cold marking and the CLIF prof feed are all gated on a
    // nonzero entry count). Kernels exact x64 callgrind under a
    // hashmap+hmget-only profile: tokenize 503.6m -> 76.1m I/op (= plain
    // baseline), sortw 285.3m -> 96.2m (= baseline), hot kernels identical
    // to stock PGO. Held-out pulldown-cmark on its own representative
    // profile: +0.6% instructions (noise-level time) — the price of
    // treating never-run functions as no-information; asymmetric against
    // the 6.6x unprofiled-code catastrophe it removes.
    // target/pginline-report.md. `PLIRON_PGO_COLDFN=0` off.
    "PLIRON_PGO_COLDFN",
    // 2026-12-01: exact small counted loops peel their whole bound rather
    // than stopping at the ordinary four-copy body cap. arrayvec exact x64
    // I/op 26,961,343 -> 22,409,370 (LLVM 24,127,501; x1.117 -> x0.929),
    // entirely in push_iter; sum_all/find_all exact counts unchanged. The
    // same-build exactfull-off control is 23,143,791 (x0.959), so the full
    // peel itself contributes the last 734,421 I/op. Quick with the knob
    // explicitly enabled and the full 145-job gate were green; collateral
    // kernel exact movement is within ±0.2% except a host-counter strwork
    // reading refuted by deterministic x64 callgrind (+0.001%).
    // `PLIRON_PEEL_EXACTFULL=0` off.
    "PLIRON_PEEL_EXACTFULL",
    // 2026-11-30: selective additive x64 latch isolation. Exact x64
    // callgrind slopes: chars_ascii x1.125 -> x1.000 (24,000,134 vs LLVM
    // 24,000,774); fib, chars_alpha, tokenize, hashmap, arrayvec, sortw,
    // strwork and sieve unchanged within exact-count noise. The ordinary
    // taildup round still runs first, preserving fib's tailrec shape; the
    // clone requires a shared latch, a constant-step recurrence, and a
    // non-loop-carriage use of the stepped value. `PLIRON_TAILDUP_LATCH=0`
    // off.
    "PLIRON_TAILDUP_LATCH",
    // 2026-11-30: cmpcancel divides power-of-two-scaled zero-extended
    // equality cascades back to the narrow element count when the zext
    // width proves no wrap (arrayvec byte-span scans). With exact stepped
    // trips, arrayvec x1.198 -> x1.169 exact I/op; fib/hashmap/tokenize/
    // sieve/chars_alpha collateral unchanged and sortw x1.149 -> x0.997
    // in the combined sweep. std corpus replays clean under the knob;
    // gate 145 green. `PLIRON_CMPCANCEL_DESCALE=0` off.
    "PLIRON_CMPCANCEL_DESCALE",
    // 2026-11-30: multi-latch looprot admits header live-outs consumed
    // inside the successor blocks and not forwarded onward (arrayvec's
    // per-object len load). Mutually exclusive latch copies keep dynamic
    // work unchanged while avoiding long merged live ranges. arrayvec
    // x1.169 -> x1.117 exact I/op; edge-off control isolates the win.
    // std corpus replays clean under the knob; gate 145 green.
    // `PLIRON_LOOPROT_EDGELOCAL=0` off.
    "PLIRON_LOOPROT_EDGELOCAL",
    // 2026-11-29: vstpair widens repeated invariant adjacent scalar
    // store pairs (stride-20 unrolled fills, 4-mod-8 alignment gaps
    // `stp` cannot encode) to one vector store. compression -40,017
    // exact (stores -60,002, x1.002 -> x1.001); collateral measured
    // across the portfolio (flip-report): html +17, regex binary
    // bit-identical, json noise. `PLIRON_VSTPAIR=0` off.
    "PLIRON_VSTPAIR",
    // 2026-11-29: stepsink hoists post-step uses of a pre-update
    // recurrence param above the step def within one block (noalias
    // deref-extent disjointness for store-store crossings), letting
    // RA write the step in place — follow_epsilons compile-shape is
    // strictly better than LLVM's (zero extra insts vs their extra
    // writeback add). regex -218,341 exact (x0.979 -> x0.974, the
    // entire delta in follow_epsilons); collateral zero across the
    // portfolio (flip-report): compression +4 / html +48 with the
    // pass firing (binaries differ), json bit-identical, all inside
    // noise. Corpus: 3564 files zero mismatch under the knob.
    // `PLIRON_STEPSINK=0` off.
    "PLIRON_STEPSINK",
    // 2026-11-29: sweep constant-decided branches after the inliner
    // (they were poisoning the bottom-up nounwind scan with dead panic
    // blocks — blake3's 343 MSG_SCHEDULE[round] checks) and re-run
    // nounwind conversion. blake3 -317,841 exact (x1.009), blind-sig
    // -171,139, html -27,518; compression residual +13,917 noise-grade
    // after the ivsr costnoise fix (89ff5772) eliminated the zopfli
    // regression. Gate 144 green on the default-on config.
    // `PLIRON_NOUNWIND2=0` off.
    "PLIRON_NOUNWIND2",
    // 2026-11-30: ldrot rotates adjacent `v[i]`/`v[i-1]` i64 load
    // pairs into a carried pair on native too (wasm already did via
    // `PLIRON_LDROT_PAIR`). sortw's descending-run scan drops ~10%
    // wall on x86-64 Windows (LLVM carries the pair already); the rest
    // of the bench suite is flat and the syn corpus replays clean
    // under the knob. The older ~17% loopvec-hides-the-pair note does
    // not reproduce — the scan is scalar either way now.
    // `PLIRON_LDROT_PAIRN=0` off; `PLIRON_LDROT_PAIR=0` kills pairs on
    // both targets.
    "PLIRON_LDROT_PAIRN",
    // 2026-11-29 (flipped as a pair, the joint chars_alpha fix):
    // INVPARAM_PROFIT refuses frequency-blind mixed loop splits when
    // invariant_count*invariant_edges <= rerouted outer edges (edge
    // count is the only frequency proxy there); BBNN seeds nonnull on
    // black_box pointer leaves whose type layout excludes zero, so the
    // redundant Option<&u8> niche test in Chars::next dies. Together
    // chars_alpha 1.342 -> 0.998 cycles vs LLVM (both regressions
    // independent, both fixes needed, ca-report). Held-out collateral
    // is a WIN everywhere, not neutral (flip-report, exact counts):
    // regex -216,911 (x0.975), html -38,942, json -6,102,
    // compression -3,484 — invparam's blind splits hurt scan loops
    // portfolio-wide. `PLIRON_INVPARAM_PROFIT=0`/`PLIRON_BBNN=0` off.
    "PLIRON_INVPARAM_PROFIT",
    "PLIRON_BBNN",
    // 2026-11-28: aarch64 lowering folds `(isub base, K)+off` memory
    // addresses to `[base+(off-K)]` when encodable (vendored Cranelift
    // reads the env directly; this entry documents the default). Exact
    // counts at this HEAD: compression -234 total (the diagnosed
    // BrotliHistogramCombine path is cold), regex -12.2k, html -26.4k,
    // rust-json -0.1k; the machine-level POSTIDXNEG residue adds no
    // measurable compression/html win beyond it. `PLIRON_AMODEISUB=0` off.
    "PLIRON_AMODEISUB",
    // 2026-11-29: punroll relaxes its cost gate for pure splat-fill
    // loops (vec![elem; n] shapes): compression -880k exact, the gap
    // x1.031 -> x1.008. Branch elimination 35% of the win, mov chains
    // -240k. hq.rs store increase +58k fully explained (stp scaled
    // offsets need multiple-of-8, stride-20 alternates alignment —
    // same bytes written, already inside the net). memset difference
    // was a misread attribution. wasm neutral by default (counted
    // fills already unrolled via PUNROLL_COUNTED_WASM), positive for
    // explicit-simd128 long fills. Collateral neutral: regex -66,
    // html +6, json -785, blind-sig noise. `PLIRON_PUNROLL_FILL=0` off.
    "PLIRON_PUNROLL_FILL",
    // 2026-12-26: branchless carry-stepping counted loops (`p' = p +
    // uextend(icmp ...)` or `select(icmp ..., p + 1, p)`) unroll even
    // when their trip count is unknown (e.g. `rayon::slice::sort`'s
    // `branchless_partition`). Paired with `PLIRON_X64_SELCARRY_MEM`
    // and `PLIRON_X64_BOR_SHL_LEA` on x86-64 exact callgrind: rayon
    // 76.76M -> 66.25M (1.1451x -> 0.9883x LLVM), ripgrep -1.68M,
    // zstd -22.6k, blake3 -3.4k, csv -104, httparse -7, image 0
    // (avoids fdeflate::read_compressed +661k from PUNROLL_COUNTED=1).
    // `PLIRON_PUNROLL_COUNTED_CARRY=0` off.
    "PLIRON_PUNROLL_COUNTED_CARRY",
    // 2026-12-26: inline x86 `pclmulqdq` / AVX `vpclmulqdq` for
    // `llvm.x86.pclmulqdq` (`has_pclmulqdq` per-function ISA flag),
    // replacing the out-of-line `__pliron_pliron_clmul64` stack-alloca
    // stub. Exact callgrind on x86-64: crc32fast+clmul64 4.45M -> 0.95M
    // (4.69x, stub 1.16M -> 97), image -1.75M/iter (-3.49M x2); all 7
    // popular crates flat/equal checksums. `PLIRON_X64_PCLMULQDQ=0` off.
    "PLIRON_X64_PCLMULQDQ",
    // 2026-12-26: delete plain `notrap` stores to a non-escaping stack
    // slot when no load from that slot follows in the same block or is
    // reachable from any successor (e.g. `slotmerge`-merged slots in
    // disjoint match arms such as `png::filter::paeth::unfilter`).
    // Exact callgrind on x86-64: paeth::unfilter 58.60M -> 54.82M x2
    // (-3.78M x2 / -1.89M/iter); image 409.36M -> 407.47M (1.1741x);
    // 6 other popular crates within +/-221 insns.
    // `PLIRON_DEADSLOT_REACH=0` off.
    "PLIRON_DEADSLOT_REACH",
    // 2026-12-26: strength-reduce loop parameters derived from a
    // constant-step counter (`j = (i + c) << k -> j + (c << k)` and
    // `j = ireduce(i) + B + c -> j + c`), then drop dead root counter
    // cycles. Exact callgrind on x86-64: image -14.27M x2 / -7.13M/iter
    // (horizontal_sample -10.21M, resize -4.05M).
    // `PLIRON_IVSTEP_DERIVED=0` off.
    "PLIRON_IVSTEP_DERIVED",
    // 2026-12-26: under non-AVX 2-address SSE, keep loop-header
    // accumulator params in the tied destination register of `fadd`/`fmul`
    // (rule 5 swap / rule 4 keep-lhs) when the result feeds the param
    // slot on a short backedge and no later/reachable use reads the param
    // before `hdr` redefines it. Exact callgrind on x86-64: image -8.38M
    // x2 / -4.19M/iter (resize -4.04M, horizontal_sample -3.42M,
    // filter_symmetric_row -0.47M, filter_symmetric_column -0.46M);
    // combined with PLIRON_IVSTEP_DERIVED: image 407.47M -> 396.15M
    // (1.1415x vs LLVM, -22.65M x2); 6 other popular crates flat (csv
    // +67k in one-time main, +0.008%). `PLIRON_X64_TWOADDR_ACCUM=0` off.
    "PLIRON_X64_TWOADDR_ACCUM",
    // 2026-11-29: zero-operand symbol materializations keep their
    // out-of-loop hoist, discriminated by loop size (SYMLIM=256) and
    // use-block count (SYMU=2). Compression -60,727 exact; estbc beats
    // LLVM by 40,521. json/html collateral noise after discrimination
    // (vacuous keeping was +77k/+30k poison). `PLIRON_ELABKEEP_SYM=0`
    // off, `=2` vacuous control.
    "PLIRON_ELABKEEP_SYM",
    // 2026-11-29: clear misleading in-loop scalar-zero brhint unlikely-arm
    // metadata (the zero test is usually the continue-condition). Wall-clock
    // compression 1.049 -> 1.027, IPC 4.10 -> 4.18; exact -126k, jumps -120k.
    // html exact +0.7% but wall-neutral — html exact inflation provably does
    // not cost wall time (x1.064 exact was wall parity). regex exact-neutral;
    // its residuals are boundary copies, not layout. `PLIRON_LOOPPLACE=0` off.
    "PLIRON_LOOPPLACE",
    // 2026-11-29: memrebase re-bases post-update memory uses onto the
    // stepped pointer (IR-level elimination of the forced recurrence
    // copy) + amodemat stops folding base constants when a non-amode
    // use materializes the sum anyway. compression -59,814 exact
    // (compress_inner -59,498 = exactly the census copy), html -540k
    // (x0.995), regex +2k noise. cmp rewrite stays sub-gated
    // (MEMREBASE_CMP=1, net-negative). `PLIRON_MEMREBASE=0`/
    // `PLIRON_AMODEMAT=0` off.
    "PLIRON_MEMREBASE",
    "PLIRON_AMODEMAT",
    // 2026-11-27: isub M,t -> bxor for all-ones M covering t (ranges
    // proof) — NonZero::ilog2's `63 - clz` -> `clz ^ 63` (eor
    // immediate, no movz+sub). With the ctlz_nz range seed and the
    // clz/ctz + bor range tightenings. protobuf -187k executed; gate
    // 138/139 under the knob (debuginfo env-fails at clean HEAD —
    // lldb attach). `PLIRON_SUBXOR=0` off.
    "PLIRON_SUBXOR",
    // 2026-11-27: aarch64 emit_icmp spells the unsigned checked_add
    // carry check `icmp ult (a+b), a` as `cmn a,b` (hs/lo remaps), so
    // post-RA flag_twin merges it with the sum's add -> adds; the madd
    // twin covers mul+madd+cmn. Worst case count-neutral. protobuf
    // -63.6k executed; gate 138/139 under the knob (debuginfo fails at
    // clean HEAD too — lldb env). `PLIRON_CARRYCMP=0` off.
    "PLIRON_CARRYCMP",
    // 2026-11-26: the inliner's free-bonus may land in self-recursive
    // callers (MaybeInst::fill -> Compiler::fill: 10,644 out-of-line
    // calls folded; merged frame 208B is smaller than LLVM's own 288B
    // merged frame, so we keep more headroom than stock at equal
    // depth). Sweep: only regex differs across all 8 binaries
    // (-0.50%); crates 20/20 under the knob. `PLIRON_INLINE_RECSELF=0`
    // off.
    "PLIRON_INLINE_RECSELF",
    // 2026-11-26: vrp folds `rem < divisor` when the divisor is proven
    // nonzero or the rem is multi-use (int_divz trap preserved).
    // std corpus -2.7k static insts over 28 fns; diffcheck-clean 7,320
    // fns; held-out effect noise. `PLIRON_UREMCMP=0` off.
    "PLIRON_UREMCMP",
    // 2026-11-26: frozen_loads peels nested `iadd` chains to the frozen
    // base (`x.data.heap.cap`, smallvec's `capacity()`, montgomery's
    // per-iteration min decode lowers as `iadd(iadd(x, 8), 8)`), so the
    // load goes `readonly can_move` and the egraph hoists it. Exact
    // counts (aarch64-musl callgrind, all eight held-out): blind-sig
    // -0.74% alone (-1.01% with LCSLIVE); the other seven within
    // +-0.01%. `PLIRON_FPEEL=0` off.
    "PLIRON_FPEEL",
    // 2026-11-26: lcse's in-loop ident-alias guard relaxes when the fold
    // target is already live into the loop (the `isub (iadd i, n), i ->
    // n` fold: `n`'s own uses already pay the live-through). Exact
    // counts: blind-sig -0.33% alone; pulldown-cmark +0.071%, all of it
    // `FirstPass::parse_block`'s byte loop (+32.8k, a live range the
    // fold stretches — accepted, net strongly positive); the rest within
    // +-0.01%. `PLIRON_LCSLIVE=0` off.
    "PLIRON_LCSLIVE",
    // 2026-11-25: loopvec's mask-fold covers `mask * C` as well as
    // `mask<<k`: `band(m, splat 1) * C` -> `band(m, splat C)` and
    // `m * C` -> `band(m, splat -C)` (m an icmp/fcmp lane mask).
    // `u8::to_ascii_lowercase`'s `is_ascii_uppercase() as u8 * 32`
    // vectorizes to LLVM's `cmhi; and #0x20` instead of
    // `cmhi; and #1; shl #5`. Test mask_shift_and_mul_fold_to_band.
    // `PLIRON_VEC_MASKSHL=0` off.
    "PLIRON_VEC_MASKSHL",
    // 2026-11-24: an inlined callee's `&mut` param keeps its `noalias`
    // fact for the inlined body (step `scopedfwd`, phisimp's clone-entry
    // args). macOS instructions on 2026-11-23: html -0.7%, regex -0.9%,
    // compression -0.6%, json -0.9%, protobuf -0.7%, the rest noise.
    // Fuzz: 4,000 rustlantis seeds with it on (about half usable; stock
    // fails the rest), no failure; std corpus with its candidates replays
    // clean. `PLIRON_SCOPED_NOALIAS=0` off.
    "PLIRON_SCOPED_NOALIAS",
    // 2026-11-24: aarch64 `ldrb`/`ldrh`/`ldr w` (`uload*`) and narrow
    // `umov` lane extracts count as zero-extended, so an `ireduce` of
    // them needs no `uxtb`/`uxth`. Statically: compression -146, html
    // -57, regex -62 `uxtb`/`uxth`; held-out executed instructions all
    // within +-0.3% on a quiet machine (docs/history/2026-11-23-night.md).
    // Test aarch64_extclean. `PLIRON_EXTCLEAN=0` off.
    "PLIRON_EXTCLEAN",
    // 2026-12-20: combined petgraph_alloc flip round (d0d3223e):
    // - PLIRON_TBZ_SHL1: aarch64 `brif ((x & (1 << b)) ==/!= 0)` -> `lsr; tbz/tbnz #0`.
    // - PLIRON_INDUCT_SELF_EDGE: indvars carries `np` unchanged on unchanged-`iv`
    //   backedges instead of recomputing `imul` (kills `v4029`/`v4069` cascade).
    // - PLIRON_UEXT32_CLEAN: coinductive clean `i32` blockparams skip `mov w, w`
    //   for `uextend.i64`.
    // `PLIRON_TBZ_SHL1=0`, `PLIRON_INDUCT_SELF_EDGE=0`, `PLIRON_UEXT32_CLEAN=0` off.
    "PLIRON_TBZ_SHL1",
    "PLIRON_INDUCT_SELF_EDGE",
    // 2026-12-26 (`docs/history/2026-12-26-csv-attrib.md`): `INDUCT_AMODE_STEP`
    // skips `indvars`'s `evicts_base` override on `amode_scale` targets when a
    // back-edge passes a non-`step_form` conditional IV (where `edge_value`
    // falls back to `emit_lin(base + arg*mul)` inside the loop, keeping `base`
    // live and hoisting the address add onto every trip). csv 542.86M ->
    // 539.84M (-3.02M, read_record 202.86M -> 199.84M); 10/10 popular crates
    // flat or better. Off switch: `PLIRON_INDUCT_AMODE_STEP=0`.
    "PLIRON_INDUCT_AMODE_STEP",
    "PLIRON_UEXT32_CLEAN",
    // 2026-11-24: on an edge-weight tie the chain walk prefers a
    // successor that jumps to the chain's head (the loop's latch) over
    // an if-arm — pulldown-cmark's byte loop goes from two taken
    // branches per byte to LLVM's one. Vendored aarch64 placement.
    // Held-out instructions within +-0.3%, ms/cycles lean down; std
    // corpus 11 fns, net -136 weighted insts. `PLIRON_CLOSELATCH=0` off.
    "PLIRON_CLOSELATCH",
    // 2026-11-24: sroa splits an aggregate pinned only by drop glue —
    // html's 144-byte StackItem temps, whole-copied into arg temps then
    // dropped on bail paths through drop_glue invokes. The drop operand
    // is non-retaining by semantics (the call consumes the object), so
    // its pin is writeback-only: no reloads, no invoke pad trampoline —
    // which sidesteps the unfound SYNC_INVOKE miscompile rather than
    // relying on it. asmvs html: 1.07x -> 1.042x cycles vs LLVM.
    // `PLIRON_SROA_PINFULL=0` off.
    "PLIRON_SROA_PINFULL",
    // 2026-11-23: loadfwd keeps `a[i]` across a store to `a[i + 1]`
    // (addresses as `base + scale * idx + k`, disjoint constant offsets).
    // brotli's literal-cost prefix sums: rust-compression -0.5..-0.7%
    // macOS instructions, cycles -2.5..-6%; the other seven held-out
    // binaries byte-identical; std corpus 4 functions smaller. Test
    // loadfwd_lindis. `PLIRON_LINDIS=0` off.
    "PLIRON_LINDIS",
    // 2026-11-23: rustc's `exact` division by a constant as a shift plus a
    // multiply by the odd part's inverse (LLVM's lowering; `offset_from`,
    // slice `len()`). macOS instructions: regex -1.0% (pikevm::exec -128
    // bytes), html -0.3%, protobuf -0.1%, compression +0.4% (accepted: its
    // code changes by +2 instructions in miniz's init_tree; placement
    // suspected, no callgrind to split it). Stanza rustfacts.
    // `PLIRON_EXACT_DIV=0` off.
    "PLIRON_EXACT_DIV",
    // 2026-11-23: mintrip reads a header param's step through latch block
    // params (`clin`). blind-sig's `SmallVec::extend(repeat(x).take(n))`
    // gets its umin pre-loop and LLVM's `stp q0, q0` fill: -0.95% macOS
    // retired instructions; the other seven programs' __text is
    // byte-identical. `PLIRON_MINTRIP_CANON=0` off.
    "PLIRON_MINTRIP_CANON",
    // 2026-11-19: `call; return` as `return_call` on aarch64 (step
    // `sibcall`; the vendored Cranelift reads the same knob, on unless
    // `=0`). Exact counts: html-rewriter -0.60%, protobuf -0.40%, json
    // -0.25%, pulldown-cmark -0.20%, regex -0.15%, the rest equal
    // (`docs/history/2026-11-19-sibcall.md`). Stanza sibcall.
    // `PLIRON_SIBCALL=0` off.
    "PLIRON_SIBCALL",
    // 2026-11-24: `call_indirect; return` as `return_call_indirect` on the
    // platform CCs too (the vendored emitter pins the target to `x17`
    // there — `x1` stays the `tail`-CC pin). lol_html's `call_mut` vtable
    // shim and `next(state)` transitions go frameless. A/B: html
    // instructions -0.8%, cycles -0.9%; the other seven within noise
    // (no conversion sites). `PLIRON_SIBCALL_IND=0` off.
    "PLIRON_SIBCALL_IND",
    // 2026-11-20: latchspec keeps a latch whose header parameter is still
    // live into the folded branch's other successor (the fold would cost
    // moves plus the split edge's jump on the back edge). Exact counts
    // with PLIRON_RA2_POTTS_COPY: pulldown -0.78%, compression -0.57%,
    // protobuf -0.22%, html -0.13%, none worse
    // (`docs/history/2026-11-19-ra-flow.md`). `=0` off.
    "PLIRON_LATCHSPEC_LIVE",
    // 2026-11-20: slotconst forwards an integer load of a single-read slot
    // wholly covered by at most two narrower stores (brotli's
    // `Union1::shortcut` built in a stack temp and reloaded as one word).
    // Exact counts: compression -0.56%, no program worse
    // (`docs/history/2026-11-20-ivsr.md`). `PLIRON_SLOTCOMB=0` off.
    "PLIRON_SLOTCOMB",
    // 2026-11-20: brthread retargets edges into a bare `brif c` that the
    // edge decides (lol_html's `tag_is_one_of!` variant re-tests). Exact
    // counts: html -0.32%, protobuf -0.13%, json -0.06%, pulldown -0.03%,
    // none worse (`docs/history/2026-11-20-ivsr.md`). `PLIRON_BRTHREAD=0`.
    "PLIRON_BRTHREAD",
    // 2026-11-20: partial inlining of a kept callee's entry guard (enum drop
    // glue). Exact counts: regex -0.10%, html -0.045%, blind-sig -0.03%,
    // none worse (`docs/history/2026-11-20-ivsr.md`). `PLIRON_PARTINLINE=0`.
    "PLIRON_PARTINLINE",
    // 2026-11-21: mergethread copies a storing merge decided by constants
    // into each edge (lol_html's `consume_ch`). Exact counts: json -0.21%,
    // html -0.047%, none worse (`docs/history/2026-11-20-ivsr.md`).
    // `PLIRON_MERGETHREAD=0` off.
    "PLIRON_MERGETHREAD",
    // 2026-11-21: a temp only a copy of a noalias param writes reads the
    // param (memcpyopt::run_srcfwd). Exact counts: html -0.354%,
    // compression -0.174%, the rest within noise
    // (`docs/history/2026-11-20-ivsr.md`). `PLIRON_MEMCPYOPT_SRCFWD=0` off.
    "PLIRON_MEMCPYOPT_SRCFWD",
    // 2026-11-21: partinline takes niche-decoding and jump-chained drop
    // glue guards. Exact counts: pulldown -0.089%, html -0.079%, protobuf
    // -0.032%, the rest within noise (`docs/history/2026-11-20-ivsr.md`).
    // `PLIRON_PARTINLINE_WIDE=0` off.
    "PLIRON_PARTINLINE_WIDE",
    // 2026-11-22: tailmergep shares one param per distinct operand tuple
    // (a merged tail storing through one `sret` pointer seven times).
    // Exact counts: html -0.160%, pulldown -0.077%, regex -0.064%,
    // protobuf -0.018% (`docs/history/2026-11-20-ivsr.md`).
    // `PLIRON_TMPARAM_DEDUP=0` off.
    "PLIRON_TMPARAM_DEDUP",
    // 2026-11-22: wide128 splits foldable i128 block params (foldhash's
    // sponge across joins). Exact counts: html -0.060%, blind-sig +0.089%
    // (`montgomery` +8.4k, the rest noise). Gate/crates not run.
    // `PLIRON_WIDE128_PHI=0` off.
    "PLIRON_WIDE128_PHI",
    // 2026-11-22: equality chains against six or more sparse constants as
    // a balanced search tree. Exact counts: html -0.384%, the rest within
    // noise. `PLIRON_EQTREE=0` off.
    "PLIRON_EQTREE",
    // 2026-12-21: `PLIRON_EQTREE_SWITCHMAP`: run `switchmap::run` immediately
    // after `eqtree` when `eqtree` fired so linear `br_table`s emitted by
    // `eqtree` collapse instead of lowering as jump tables. Collapses
    // `serde_json::error::Error::io_error_kind` `624 -> 224 B` (`-400 B`),
    // `serde-json` `-384 B` (`1.3903 -> 1.3839x`), `13/14` other `ctime-v3`
    // crates and `7/7` `heldout` binaries `+0 B`. Off: `PLIRON_EQTREE_SWITCHMAP=0`.
    "PLIRON_EQTREE_SWITCHMAP",
    // 2026-11-22: selargs looks through `uextend` of a compare and then
    // threads edges whose arguments decide the destination's compare
    // (`Vec::with_capacity(len)` + extend: the reserve test). Exact
    // non-nop: json -0.165%, html -0.056%, blind-sig -0.041%, the rest flat.
    "PLIRON_SELARGS_EXT",
    // 2026-11-22: `bitcast.T (bitcast.U x: T)` folds, so aarch64's `shrn`
    // rule sees memchr's NEON match mask (with the vendored
    // `PLIRON_PAIRWISE_ISLE` and `PLIRON_MINMAXIMM`, flipped together):
    // html -0.312%, pulldown -0.338%, json +0.079% non-nop (`parse_str`
    // swaps an alignment nop for a callee save; same total), the rest flat.
    "PLIRON_BITCAST2",
    // 2026-11-19: deadslot deletes the stores into a slot nothing reads
    // (every address use is a plain notrap store's address), then the
    // slot. Exact counts: pulldown-cmark -0.37%, html-rewriter -0.09%, the
    // rest equal. `PLIRON_DEADSLOT_WRITEONLY=0` off.
    "PLIRON_DEADSLOT_WRITEONLY",
    // 2026-11-17, STK: memcpyopt's "tmp could promote" guard skips temps
    // larger than sroa's MAX_SIZE (512 B), which never promote:
    // driftsort_main's 4 KiB scratch is one slot again (regex-syntax both
    // monomorphs 8272 -> 4160 B, LLVM 4176; STK 1.264 -> 1.097). Held-out
    // exact counts: regex -8.9k, compression -1.8k, the rest unchanged
    // (blind-sig and rust-json vary run to run: random keys). Native
    // kernels and the wasm kernel module byte-identical. Stanza bigtmp.
    // `PLIRON_MEMCPYOPT_BIGTMP=0` off.
    "PLIRON_MEMCPYOPT_BIGTMP",
    // 2026-11-17, STK: slotmerge slides an end kill past the reads of its
    // slot a pass sank behind it in the same block (slp's paired vector
    // load), instead of dropping all the slot's markers: the seven
    // 128-byte Result slots of Parser::parse_with_comments share again
    // (1712 -> 816 B, LLVM 992; STK 1.097 -> 1.076 with BIGTMP; stale
    // slots 20 -> 8). Exact counts with BIGTMP: regex -9.2k, protobuf
    // -1.7k, compression -1.8k, none worse. Native kernels: k_hmget loses
    // a 48-byte copy, retired instructions and cycles within noise; wasm
    // module byte-identical. Poison stanzas pass. Test
    // slotmerge_killslide. `PLIRON_SM_KILLSLIDE=0` off.
    "PLIRON_SM_KILLSLIDE",
    // 2026-11-17, N7: repeated leaves of an xor tree cancel (SipHash's last
    // round: `v0` drops out of `v0 ^ v1 ^ v2 ^ (rotl(v3,21) ^ v0)`, and its
    // last `rotl`/`iadd` die). Quiet wasm kernels with --perturb=4 against
    // LLVM: hmget +1.9% -> -3.8%, hashmap +0.4% -> -2.1%, geomean 0.897 ->
    // 0.891, every other kernel inside its range. An algebraic identity;
    // native exact counts not yet taken. `PLIRON_XORCANCEL=0` off.
    "PLIRON_XORCANCEL",
    // 2026-11-17: wpeep also runs on bodies with SIMD instructions (it
    // decodes the 0xfd opcodes and treats SIMD values as opaque). Quiet
    // kernels with --perturb=4 (load 5.6): geomean 0.934 -> 0.934, no
    // kernel outside the default's range; dsa -483 KB with all 19 workloads
    // equal (fad51e94). `PLIRON_WASM_PEEP_SIMD=0` off.
    "PLIRON_WASM_PEEP_SIMD",
    // 2026-11-17, PARITY item 8: an integer load whose every use reads only
    // its low bytes loads that width (`i32.load8_u` instead of `i32.load` +
    // mask on wasm, `ldrb` on native). Native held-out exact counts:
    // pulldown-cmark -149.0k (-0.28%), rust-html-rewriter -144.8k, rust-
    // protobuf -61.2k, regex -13.0k, none worse; wasm kernels 4 functions,
    // nbody unchanged under --perturb=4. `PLIRON_LDNARROW=0` off.
    "PLIRON_LDNARROW",
    // 2026-11-17: memcpyopt redirects writers spread over branch arms that
    // together write every byte on every route into the copy. Quiet-machine
    // wasm kernels geomean 0.929 -> 0.917 against LLVM, no kernel worse than
    // the default's range; dsa +27k forwards, -184 KB, all 19 workloads
    // equal (fad51e94); xcorpus: 0 mismatches on kernels+std, the 14 dsa
    // ones explained as checker limits (docs/history/2026-11-16-xcorpus.md).
    // Native not timed.
    "PLIRON_MEMCPYOPT_SIBARMS",
    // 2026-11-17, wasm only, with `PLIRON_INLINE_ONCE_WASM=3` below
    // (docs/history/2026-11-16-licm-gte.md, -wasm-night.md): licm
    // hoists a load that runs on every iteration without a
    // dereferenceability proof, and a stack slot indexed by a loop
    // counter stays an object of its own. Alone they leave the wasm
    // kernel module byte-identical; they are what lets single-caller
    // inlining stop costing hmget. `PLIRON_LICM_GTE=0` /
    // `PLIRON_LICM_SLOTPROV=0` turn them off everywhere.
    "PLIRON_LICM_GTE_WASM",
    "PLIRON_LICM_SLOTPROV_WASM",
    // 2026-11-16 afternoon, wasm only (read in the inliner's small mode;
    // `PLIRON_INLINE_RECX=0` turns it off, `=1` turns it on for native
    // too): a site cloned out of an inlined body does not inline a member
    // of a call-graph cycle its clone chain already entered. The derived
    // `Clone` of a recursive AST is such a cycle, and callers outside it
    // unrolled it to the 20,000-op caller cap. dsa: module 49.81 -> 45.15
    // MB, code 40.1 -> 35.5 MB (`Matrix::defaulted` 193 KB -> 1.6 KB),
    // all 19 workloads equal, the 14 like-for-like rows 1.063 -> 1.061
    // against LLVM; the wasm kernel module is byte-identical.
    "PLIRON_INLINE_RECX_WASM",
    // 2026-12-22, read only in the single-caller modes 3-5 (wasm's
    // default `PLIRON_INLINE_ONCE_WASM=3`; native's mode 1 has no loop
    // rule): a looping single-caller callee goes into a looping caller when
    // the site, outside the caller's loops, hands it a constant vtable for
    // its indirect call. hashbrown's `rehash_in_place(&dyn Fn)`: wasm
    // hashmap +2.1% -> 0.0% vs LLVM (perturb=8), module -1,279 B, only the
    // rehash bodies change; real.sh -436 B
    // (docs/history/2026-12-22-wasm-hashmap-attrib.md).
    "PLIRON_INLINE_ONCE_DEVIRT",
    // 2026-11-16, the dsa wasm module (docs/history/2026-11-16-wasm-night.md,
    // "dsa, performance"). Gate and `harness/crates.py --tier 1` clean
    // with both on; the wasm kernels are unchanged (geomean 0.931 ->
    // 0.919 with a build running beside them).
    // memcpyopt: a sibling block is not between a writer and its copy,
    // so each `return` site's `store tmp; memcpy(sret, tmp)` forwards
    // (the interpreter's `step_one`: vm_* 1.17..1.56x LLVM -> 0.96..1.06x).
    "PLIRON_MEMCPYOPT_PATHWIN",
    // 2026-12-21: keep PATHWIN enabled for sret, full-coverage writers, and
    // loop-depth-0 sites while refusing partial non-sret forwards inside loops
    // (lz4_flex decompress grew 2 -> 15 loop-header params under PATHWIN).
    // `lz4_roundtrip` 1.155x -> 1.127x LLVM ins (-256 B); keeps 80.3% of
    // PATHWIN's ctime-v3 text-size win. `docs/history/2026-12-21-lz4-pathwin-loop-and-demanded-bor.md`.
    "PLIRON_MEMCPYOPT_PW_LOOP",
    // 2026-12-14: memcpyopt's remaining copy-forwarding proofs, measured
    // together as retired instructions on Linux appbench over the fmtfast
    // baseline: toml_roundtrip -1.59% (1.40914B -> 1.38676B, LLVM gap
    // 1.219x -> 1.200x), regex_search -0.58%, sha256 -1.15% (1.011x ->
    // 0.999x LLVM), hashbrown_100k -0.57%, flate2_deflate -0.09%,
    // syn_parse -0.07%; serde_json +0.07% and tiny_skia_2d +0.01%.
    // Eight-workload instruction geomean -0.50%, checksums bit-exact.
    // Attribution: NOESCAPE is regex/syn and part of toml, SOLECOPY the
    // rest of toml, NOALIASDST sha256, NOPCOPY small toml/syn pieces, and
    // MOVEMARK hashbrown/flate2. `=0` turns each off individually.
    "PLIRON_MEMCPYOPT_NOESCAPE",
    "PLIRON_MEMCPYOPT_SOLECOPY",
    "PLIRON_MEMCPYOPT_NOALIASDST",
    "PLIRON_MEMCPYOPT_NOPCOPY",
    "PLIRON_MEMCPYOPT_MOVEMARK",
    // `forward_copies` again after phisimp: a constant table row
    // selected by an inlined callee's constant argument (blake3's
    // `MSG_SCHEDULE[round]` on wasm32: 4990 -> 2342 instructions).
    "PLIRON_CONSTCOPY2",
    // wasm emitter: constant copies of at most 16 bytes as loads and
    // stores instead of `memory.copy` (a C++ call in V8). On from f13cb0d,
    // off the same morning for a corrupted 2-byte copy in the
    // `PLIRON_OPT_BISECT=0` build that turned out to be waffle
    // rematerializing a load (5d703d0), on again in the afternoon: the
    // unoptimized and the optimized dsa modules return LLVM's results on
    // all 19 workloads with it, vm_mandelbrot and vm_physics are two
    // points better and the rest equal, the kernel module is identical.
    "PLIRON_WASM_SMALLCOPY",
    // 2026-12-18: wasm-only `strip_realign` (N9 #9, dsa -51 KB, regex-wasm
    // -648 B, wasmbench -201 B, kernels-wasm -75 B). The 2026-11-16
    // `--layouts=3` parse_only delta was 4-byte loop-alignment noise: under
    // `--perturb=8`, all 16 wasm kernels are flat (geomean 0.945 vs 0.945;
    // parse_only +9.1% [-4.8%..9.6%] vs +9.2% [-4.5%..9.8%], tokenize -31.4%
    // vs -32.0%). Off switch: `PLIRON_WASM_NOREALIGN=0`.
    "PLIRON_WASM_NOREALIGN",
    // 2026-12-18: wasm-only operand-stack ordering (`stkorder.rs`, last
    // before `brhint`): moves values used twice next to their first use so
    // the emitter can `local.tee` them. wasmbench -174 B, kernels-wasm
    // -214 B, regex-wasm -5 B; `--perturb=8` across all 16 wasm kernels:
    // geomean 0.943 vs 0.945 (flat-to-better on hashmap/hmget/iterw/sieve/
    // tokenize). Off switch: `PLIRON_WASM_STKORDER=0`.
    "PLIRON_WASM_STKORDER",
    // wpeep (N9 #5): unreachable code goes ahead of block elision, so a
    // block only dead code branched to is elided too
    // (`wpeep_elide::dead_exact`). dsa: untargeted blocks 78k -> 14k in
    // non-SIMD bodies; kernels -2.8 KB, parse_only unchanged.
    "PLIRON_WASM_DEADTAIL",
    // wpeep (N9 #7): the branch-tail fold again after block elision.
    // dsa: fallthrough `br`s 37k -> 7.8k in non-SIMD bodies.
    "PLIRON_WASM_BTR2",
    // wpeep (N9 #2): `block; S; br_if 0; br K; end` -> inverted test and
    // `br_if K-1`. dsa: all 99,871 non-SIMD sites; kernels -3.7 KB.
    "PLIRON_WASM_BOB",
    // wasm emitter (N2/N9 row 1): drop sets of loop-carried block params
    // that only ever hold one outer value (`waffle::passes::maxssa::
    // remove_redundant_param_sets`). dsa -329 KB (loro's MovableListState
    // apply_diff 109 -> 67 KB), all 19 workloads equal; the kernel
    // module is byte-identical.
    "PLIRON_WASM_PARAMSCC",
    // wasm only (each is read behind an `is_like_wasm` / `Pipe::wasm`
    // test; native was not timed). 2026-11-16, `--layouts=3` against
    // the same llvm.wasm: chars_mixed +19.9% -> -1.4%, nbody +5.4% ->
    // +1.3%, module 183229 -> 180241 B
    // (docs/history/2026-11-16-wasm-night.md).
    // `assume(i < CONST)` as an `llvm.assume` marker that `lower.rs`
    // turns into a branch to the unreachable trap.
    "PLIRON_ASSUME_RANGE",
    // `vrp0` + `unreach0` ahead of jumpthread fold what such an edge
    // implies and drop it.
    "PLIRON_UNREACH_EARLY",
    // Edges that decide a test toward the unreachable trap are dropped
    // with their guard (`unwrap_unchecked` on a branchy `Option<&T>`).
    "PLIRON_UNREACH_PHI",
    // Before `unreach` drops assume edges, thread edge-decided unsigned/eq/ne
    // compares over block params (e.g. `is_ascii` across UTF-8 decode joins).
    // Wasm `chars_ascii` +59.2% -> -0.6%, geomean 0.960x -> 0.932x, -844 B
    // (docs/history/2026-12-20-unreach-phicmp.md).
    "PLIRON_UNREACH_PHICMP",
    // Forward scalar/narrow loads from 128-bit vector stores via `extractlane`
    // and 128-bit vector loads from contiguous scalar/sub-vector stores via
    // `splat`+`insertlane` (little-endian only, big-endian guard).
    // Wasm `wasmsimd.wasm` -454 B (-3.2%), 11/15 functions sp=0
    // (docs/history/2026-12-20-wasm-simd-loadfwd.md). Off: `PLIRON_VEC_LOADFWD=0`.
    "PLIRON_VEC_LOADFWD",
    // Lower native 128-bit float vector `simd_fmin`/`simd_fmax` via
    // `llvm.minnum`/`llvm.maxnum` (`vecsel::fminmax_num`). Matches stock LLVM
    // bit-for-bit on +-0.0 ties and NaN propagation/payloads; wasmsimd -240 B.
    // Off: `PLIRON_VSIMD_FMINMAX=0`.
    "PLIRON_VSIMD_FMINMAX",
    // Constant-fold scalar `bitcast` of `f32const`/`f64const` to exact integer
    // bits in `jumpthread::eval` (eliminates dead `RawVec` zero-fill loops in
    // `vec![0.0; N]`: `k_matmul_prep` 1,255 -> 357 B, wasmbench -898 B).
    // Off: `PLIRON_BITCAST_FOLD=0`.
    "PLIRON_BITCAST_FOLD",
    // Allow `tailmerge` (plus a late pass before `tailmergep`) to merge small
    // identical `store; jump exit` blocks whose successor returns (e.g. `sret`
    // `return None` blocks in `grisu`). wasmbench -327 B (`grisu -171 B`,
    // `dragon -45 B`, `tokenize -41 B`), geomean flat 0.933x under `--perturb=8`.
    // Off: `PLIRON_TAILMERGE_STORE=0`.
    "PLIRON_TAILMERGE_STORE",
    // 2026-12-21: `PLIRON_BCHECK_SKIP_REVSUB`: skip versioning bounds checks
    // proven unconditionally true by a single-predecessor header `0 <= iv < bound`
    // test (`(bound - 1) - iv < bound`, `(bound - iv) - 1 < bound`,
    // `bound - iv <= bound`). `ctime-v3` 14-crate exact text bytes -8,918 B
    // (`1.1636 -> 1.1569x`, zero crates grew: `num-bigint -3,968 B`,
    // `regex-automata -1,424 B`, `regex-syntax -976 B`, `kernels-wasm -937 B`,
    // `regex-wasm -829 B`, `kernels -576 B`, `aho-corasick -208 B`);
    // `appbench-ext` 5/5 flat (`petgraph_alloc 1.139 -> 1.137x` ins);
    // `heldout` 7/7 flat (`0.993x` wall / `1.000x` ins); `wasmbench` -937 B
    // (`0.999 -> 1.001x` `--perturb=4`). Off: `PLIRON_BCHECK_SKIP_REVSUB=0`.
    "PLIRON_BCHECK_SKIP_REVSUB",
    // Skip cold panic/trap exits in `bcheck`'s primary `bound_test` matcher so
    // header bounds checks do not mask the loop's real trip-count exit.
    // Captures 100% of `tiny_skia_2d`'s -2.23M (-0.758%) win with flat
    // `flate2_deflate` (0.000%) and +224 B `.text`. Off: `PLIRON_BCHECK_COLDEXIT=0`.
    "PLIRON_BCHECK_COLDEXIT",
    // Full unroll of fixed-array pointer loops (`p == arr + N*size`).
    "PLIRON_UNROLL_SYM",
    // `binary_search` over a constant-length table as a select chain.
    "PLIRON_HALFUNROLL",
    // Equal-length reverse compares lose the second end test, and a
    // second range pass ahead of egraph2 folds what the late steps
    // built (both wasm only). strwork +10.6% -> +7.1%, parse_only
    // unchanged (`--layouts=3 --best`).
    "PLIRON_REVCMP",
    "PLIRON_VRP2",
    // Fold branches a dominating check decides before LICM looks for
    // escapes (regex's `follow_epsilons`: `assert!(len < cap)` then
    // `Vec::push`'s dead grow call, which took the set). Exact counts:
    // regex 55.09M -> 53.17M (x1.199 -> x1.157; `follow_epsilons` below
    // LLVM's), rust-protobuf, json, html-rewriter unchanged, pulldown
    // +0.03M (`scan_setext_heading` no longer unrolls).
    "PLIRON_LICM_DOMCOND",
    // Stack-slot merging (docs/history/2026-10-25-slot-coloring.md,
    // 2026-10-26-slot-interference.md).
    "PLIRON_SLOTMERGE_MARK",
    "PLIRON_SM_MARKFLOW",
    "PLIRON_SM_COALESCE",
    "PLIRON_SM_PRECISE",
    "PLIRON_SM_DROPNC",
    "PLIRON_SM_BYSIZE",
    "PLIRON_SM_FLOWIV",
    "PLIRON_SM_AFTERKILL",
    "PLIRON_SM_STARTS",
    "PLIRON_SM_STARTONLY",
    "PLIRON_SM_ESCFLOW",
    "PLIRON_SM_COALCALL",
    "PLIRON_NOCAP_FIELDS",
    "PLIRON_NOCAP_CALLEE",
    // copypair regroup + adjacent scalar-pair -> i64x2 merge
    // (docs/history/2026-11-09-copypair-scalar-merge.md); held-out A/B
    // 0.982 [0.971, 0.998] with the already-default-on AMODESHARE.
    "PLIRON_COPYPAIR",
    // sextload: uload8 -> sload8 when all uses are byte-transparent +
    // top-contiguous byte-mask compare -> signed interval compare
    // (commit d41c3ba; ~7% on the is_mostly_utf8 region, held-out A/B
    // neutral 1.004 [0.984, 1.039]).
    "PLIRON_SEXTLOAD",
    // Post-rotation dead-loop deletion: `st(f(iv))` countdown loops fold
    // to one closed-form store (montgomery's `*p = --i`; held-out A/B
    // 0.994 [0.977,1.015], html-rewriter 0.978*).
    "PLIRON_LOOPDEL",
    // Inliner (2026-10-26-inline-recursion.md).
    "PLIRON_INLINE_RESUME_DOM",
    "PLIRON_INLINE_RESUME_HOIST",
    "PLIRON_INLINE_ONCE1",
    "PLIRON_INLINE_RECSTACK",
    "PLIRON_INLINE_SCCLIMIT",
    // Price drop glue by its warm body (commit e4830a7): the EH scaffold
    // never runs on a normal drop, and charging it priced leaf glue out
    // of doomed cleanup sites LLVM inlines it into (regex-syntax
    // −1.8 KB .text; gate + corpus clean at e4830a7).
    "PLIRON_INLINE_GLUEWARM",
    // Shape-aware `#[inline]` threshold and use credit: dense warm-call
    // combinators at non-loop sites use at most a 2x hint and bounded
    // fold/memory credit, while sparse-call memory loops and loop sites keep
    // the full hint. 8-crate appbench A/B: total .text 5,318,169 ->
    // 5,311,769 (-6,400), toml_edit -5,805, regex_automata -172,
    // regex_syntax -393; tiny-skia, hashbrown and miniz_oxide byte-identical.
    // `PLIRON_INLINE_SHAPE=0` off.
    "PLIRON_INLINE_SHAPE",
    // Memory (2026-10-26-memory.md, 2026-10-27-memory2.md, memory3.md).
    "PLIRON_DEADFREE",
    "PLIRON_LOWERFREE",
    // 2026-12-23: LOWERFREE in -g native builds too (the late DWARF readers
    // take what they need first). ripgrep's rg crate, debug = 1: peak RSS
    // 868 -> 781 MiB, objects byte-identical. `PLIRON_LOWERFREE_DBG=0` off.
    "PLIRON_LOWERFREE_DBG",
    // 2026-12-23: in a -g build the source locations nothing names after
    // the IR passes go. ripgrep's rg crate, debug = 1: 1.29M -> 440k
    // locations, peak RSS 696 -> 687 MiB (the peak is in the IR passes),
    // objects byte-identical; stanza `dbgcompact`. `=0` off.
    "PLIRON_DBGCOMPACT",
    "PLIRON_JEARENA",
    // 2026-12-21: every jemalloc arena's decay 0 once codegen starts
    // (`jearena::codegen_start`): the Contexts built on rustc's main thread
    // free into its arena, which held the pages 10 s. ctime-v3 MEM 1.089x
    // -> 1.008x, CPU unchanged, byte-identical
    // (docs/history/2026-12-21-compile-mem-fix.md). `=0` off.
    "PLIRON_JEDECAY",
    // 2026-12-23: a backend thread purges its own jemalloc arena after
    // each function job and CGU stage (`jearena::purge_epoch`), with the
    // worker arenas' decay at 100 ms (`PLIRON_JEARENA_DECAY` in
    // `DEFAULT_VALUES`) instead of 0. Decay 0 gave every table over 32 KiB
    // back to the kernel on drop and the next table faulted it in again.
    // Measured cost and gain: docs/history/2026-12-23-decay-flip.md.
    // `=0` off (with `PLIRON_JEARENA_DECAY=0`: the old setting).
    "PLIRON_JEARENA_EPOCH",
    // 2026-12-25: the CGU tier of the step cache (`src/cgucache.rs`): a
    // codegen unit whose key matches is replayed, IR passes, lowering,
    // CLIF pipeline and compile. Compile time only, objects identical.
    // Flipped on correctness evidence: the tier-2 crate matrix
    // (`crates.py --deps pliron`) with the tier on and under
    // `PLIRON_CGUCACHE_CHECK=1`, and edit sweeps (body, `#[inline]`,
    // `#[inline(never)]`, `#[track_caller]`, a new function, a deleted
    // statement, a string literal) on rg and syn, macOS and Linux, every
    // object equal to a tier-off build. Cold +1..2%, warm rg 0.115x stock
    // (docs/history/2026-12-25-cgu-tier.md §7). Off by itself under PGO,
    // LTO, wasm, Windows, bisecting and the reporting knobs (`-g` is keyed
    // since the same day). `=0` off; harnesses that time repeated builds
    // set `=0`.
    "PLIRON_CGUCACHE",
    // 2026-12-26: allow the CGU tier on non-fat-LTO units carrying an
    // embedded LTO IR payload (default `rlib` builds with
    // `-Cembed-bitcode=yes`). Without it, `cgucache` bypassed 100% of
    // rlib crates (13/14 `ctime-v3` inputs). Warm `ctime-v3` geomean
    // 0.730x -> 0.379x insns (0.395x cycles, 0.639x wall), `CHECK=1`
    // 14/14 OK, 13/13 rlibs byte-identical, fat LTO stays bypassed
    // (`docs/history/2026-12-26-compile-time-board.md`). `=0` off.
    "PLIRON_CGUCACHE_RLIB",
    // 2026-12-26: exact fixed-point gate skipping `loadfwd3` when `loadfwd2`
    // returned 0 with unchanged `(num_insts, num_values, num_blocks)` and no
    // mutating step fired in between (mirrors `PLIRON_LICM3_GATE`). Verified
    // 14/14 `ctime-v3` inputs byte-identical with `PLIRON_LOADFWD3=1` (net
    // -0.51G; `kernels -0.19G`, `kernels-wasm -0.06G`, `syn -0.11G`,
    // `regex-syntax -0.08G`). `=0` off.
    "PLIRON_LOADFWD3_GATE",
    // 2026-12-28: exact fixed-point gate skipping `licm2` (preserving
    // `licm2_idle` for `licm3`), `webmerge2`, and `memcmpk2` when their
    // preceding round returned 0 with unchanged `(num_insts, num_values,
    // num_blocks)` and no mutating step fired in between. Qualified on
    // `ctime-v3` `sc0`: 14/14 byte-identical, 12/14 crates improved,
    // -0.873G (-0.16%; `docs/history/2026-12-27-residual-idle-audit.md`).
    // `gate.py --jobs 4 --record` 208/208 green on 293c6353. `=0` off.
    "PLIRON_REPEAT_GATE",
    // 2026-12-25: the whole-pipeline cache keys a `-g` function's source
    // locations by rank in its own sorted list, not by CGU location id
    // (an edit early in a CGU renumbered every later function's). Cache
    // configuration, objects identical. Flipped on: `clif-check slrank`
    // (the pipeline commutes with relabelling: std 4,129 and clcg 12,337
    // functions; a gate job), stanza `cgucache` leg `slrank`, rg
    // `-Cdebuginfo=1` editsweep (14 edits, `--check --revert`) every object
    // equal, 1,079G -> 762G (docs/history/2026-12-25-cgu-tier-g.md §4).
    // `=0` off.
    "PLIRON_PIPECACHE_SLRANK",
    // The pipe key reads a `-Cdebuginfo=2` function's value labels and
    // variable slot keys by rank (CGU-numbered piece ids and decl groups);
    // without it such functions skip the pipe tier. Cache configuration,
    // objects identical. Flipped on: `clif-check slrank` with synthetic
    // labels and keys (std 4,129, clcg 12,337 functions), stanza `cgucache`
    // leg `labrank`, rg `-Cdebuginfo=2` editsweep (14 edits, CGU tier on,
    // `--check --revert`) every object equal, edit median 82.67G -> 61.66G,
    // cold +5.1% (docs/history/2026-12-25-cgu-tier-g.md §10). `=0` off.
    "PLIRON_PIPECACHE_LABRANK",
    // Lifetime-undef on SROA-promoted locals (2026-10-27-spills.md;
    // side-table form in 922d8f7 keeps RSS flat).
    "PLIRON_LTUNDEF",
    // Cold-call args as plain copies (2026-10-27-exact-div.md).
    "PLIRON_COLDCOPY",
    // parse_only / eqbug digit-loop shape (2026-10-27-slow-kernels.md):
    // madd form, pointer step compare, select-chain peels.
    "PLIRON_SELCHAIN",
    "PLIRON_MULCARRY",
    "PLIRON_STEPCMP",
    // The same folds ahead of the mid-pipeline egraph, which hid them
    // from eqbug (2026-12-21-eqbug-selchain.md).
    "PLIRON_SELCHAIN_EARLY",
    "PLIRON_SELEQ_EXT",
    // Wasm size (2026-10-27-wasm-size.md): refuse irreducible/recursive
    // loop-rule splices, GC dead locals, keep CLIF CFGs reducible, and
    // stop IR inlining along call-graph cycles in small/wasm mode.
    "PLIRON_WASM_NOIRRED",
    "PLIRON_WASM_NOREC",
    "PLIRON_WASM_GC",
    "PLIRON_REDUCIBLE",
    "PLIRON_INLINE_SMALLSCC",
    // Parity card B leftovers (2026-10-27-parity-card.md): jump-table
    // shape, Ordering folds through joins, drop trap after noreturn.
    "PLIRON_JT_SHAPE",
    "PLIRON_CMP3",
    "PLIRON_NORETTRAP",
    // Vector select(fcmp/icmp) fusion and inline llvm.minnum/maxnum
    // (docs/history/2026-10-29-cubecl-speed.md; semantics pinned by
    // pliron-clif-opt/tests/vecsel_native.rs). `=0` restores the scalar
    // per-lane select and the fminf/fmaxf libcalls.
    "PLIRON_VSELECT",
    "PLIRON_FMINMAX",
    // Height reassociation of straight-line chains (blake3's G:
    // 1.158 -> 1.057; docs/history/2026-10-31-tune-heldout.md).
    "PLIRON_HREASSOC",
    // Late null-test fold for cursors whose inbounds marks were lost
    // (regex's varint loop; docs/history/2026-10-31-tune-heldout.md).
    "PLIRON_NFOLD2",
    // Constant branches nfold2 decided fold; compares a join's edges all
    // decide fold (2026-11-22, docs/history/2026-11-20-ivsr.md).
    "PLIRON_NFOLD2_BR",
    "PLIRON_JOINCMP",
    // Late merge threading through conditions computed from constant edges
    // (foldhash's sponge; 2026-11-22, html -0.075%).
    "PLIRON_MERGETHREAD2",
    // Variable i128 shifts on halves: functions hashing with foldhash keep
    // no i128 and get the egraph (2026-11-22, with vendored `LOWBITS`:
    // html -0.119%).
    "PLIRON_WIDE128_VARSHIFT",
    "PLIRON_WIDE128_MULUNLOCK",
    // Split sub-64-bit `uextend.i128` (i8/i16/i32) into `iconcat (uextend.i64 x), 0`:
    // foldhash's `write_u32` on `NodeIndex(u32)` collapsed from 23 -> 4 x64 insns
    // (petgraph_alloc -4.45% insns, -4.32% cycles; 13,536-fn corpus clean).
    "PLIRON_WIDE128_NARROW",
    // Dead-default switches dispatch on the raw tag; tables keep the
    // `unreachable` default and drop their bounds clamp (vendored
    // Cranelift reads PLIRON_SWITCH_KEEPDEAD itself, `!= "0"`).
    "PLIRON_SWITCH_RAW",
    "PLIRON_SWITCH_KEEPDEAD",
    // Switches of at most four cases as compare chains on the value
    // (regex-syntax's `from_encoded_range` bounds checks; bittab reads
    // the chain's offset range tests).
    "PLIRON_SWITCH_CHAIN",
    // Loop-invariant header params moved onto a preheader: regex -1.8% in
    // two layout-averaged runs (8 layouts), the rest flat
    // (docs/codegen-plan.md, inline policy search).
    "PLIRON_INVPARAM",
    // Decided Option-tag re-tests at loop exits threaded: regex -3.5%,
    // json -1.2%, geomean 0.991 (6 layouts).
    "PLIRON_JOINTHREAD",
    // bittab leaf args through single-pred params: with join threading,
    // json 1.142 -> 1.133 (serde_json's whitespace skip is one bit test).
    "PLIRON_BITTAB_CANON",
    // loadfwd ignores slot escapes in dead-end trap blocks (panic message
    // args): blind-sig 1.092 -> 1.069 (6 layouts).
    "PLIRON_ESC_TRAP",
    // (sym + n) - sym folds, so static-string copies get a constant size
    // and expand inline: json 1.118 -> 1.058, pulldown -0.9% (6 layouts).
    "PLIRON_SYMSUB",
    // (`PLIRON_LICM_INNERPRESS` is a valued default now: `DEFAULT_VALUES`.)
    // Loop-only unswitching when the loop's closed region is too big to
    // clone (docs/loop-unswitch-pressure.md section 3): regex's
    // `next_state` tests `b == EOF` once instead of per `Bytes` state.
    // Exact counts 2026-11-13: regex -0.29M, the other seven unchanged.
    "PLIRON_UNSWITCH_LOOP",
    // Static branch hints for emission-time placement (Cranelift patch 98
    // reads PLIRON_PLACE itself, on by default; docs/codegen-plan.md
    // 2026-11-02/03): held-out 1.111 -> 1.104 with the check set.
    "PLIRON_BRHINT",
    // The zip/enumerate loop chain (docs/codegen-plan.md 2026-11-03
    // afternoon): the late null fold, its brif-aware single-source
    // lookthrough, and looprot's latch sink; with `PLIRON_IVREFOLD2` and
    // `PLIRON_LOOPROT2` (pipeline gates) held-out 1.117 -> 1.099,
    // rust-compression -9%. `=0` restores each.
    "PLIRON_NULLSRC",
    "PLIRON_NULLFOLD2",
    "PLIRON_LOOPROT_SINK",
    // Bounded full unroll of `0..K` loops with LCSSA exit-cone repair:
    // postcard's varint decoders get the unrolled ldrb + const-shift orr
    // + tbz shape (varint_postcard -16%); `=0` keeps the runtime loop.
    "PLIRON_BUNROLL",
    // licm noalias provenance shelter: a writable rustc-`noalias` entry
    // param with no loop-observable escape has no in-loop value carrying
    // its provenance under another root, so stores rooted elsewhere
    // can't clobber its locs — &mut self field loads hoist past stores
    // through pointers loaded from it (compress_inner). `=0` off.
    "PLIRON_LICM_NASHEL",
    // Direct `bl`/`call` to mem*/memcmp libcalls instead of the GOT
    // indirection (lower.rs; ~2 insns per site, -1.7 KB crate-wide in
    // docs/history/2026-10-29-code-size.md). Held-out A/B with layouts
    // is noise-level (lib/pliron 1.005 vs aa 1.001; the earlier
    // html-rewriter/blind-sig regressions did not reproduce under
    // --layouts, 2026-11-09).
    "PLIRON_LIBCALL_DIRECT",
    // Edge-specialise small pure merge blocks: chars_ascii 2.473ms ->
    // 1.651ms (-33%, LLVM 1.567ms); corpus +214 insts over 12 fns, 0
    // verifier failures (docs/history/2026-11-09-esplit.md).
    "PLIRON_ESPLIT",
    // Cursor-bump hoist back into the memory block after the compile-path
    // egraph's elaboration sinks it into use blocks — exposes the
    // ldr-post-index fusion (vendored Cranelift reads it itself,
    // `!= "0"`; PLIRON_PATCH.md #116; chars_alpha 3.26ms -> ~2.1ms with
    // the AArch64 post-index path).
    "PLIRON_BUMPHOIST",
    // rustc's `nonnull` return attribute seeds nonnull call results
    // (lower.rs, extends the unconditional `st.nnret` inference to
    // `&[T]` data pointers et al) and `black_box` keeps the nonnull
    // proof — the op returns the argument's exact bits (jumpthread,
    // test black_box_keeps_nonnull). Together they fold the
    // `Option<NonNull>` niche `cbz` LLVM elides: chars_alpha 2.46 ->
    // ~2.10ms (LLVM 2.12ms); corpus replay clean with both on.
    "PLIRON_RETNN",
    "PLIRON_NNBB",
    // Affine address rebase through proven param-difference invariants:
    // `iadd X, b` with X ≡ root+K under a dominating `iadd root, b`
    // funnels onto the shared pointer (UTF-8 scan's paired index IVs,
    // unicode lookup_slow's table base). Wrapping-add reassociation
    // only; corpus -311 insts over 20 functions, one +2 outlier.
    "PLIRON_LSR",
    // Parameterized cold-tail merge: blocks identical modulo iconst
    // immediates share one parameterized body; members shrink to
    // iconsts + jump (UTF-8 Utf8Error exits, gimli match arms). Corpus
    // -194 functions touched, all shrinks (top -244/-164/-146), diff
    // clean, gate clean under the flag.
    "PLIRON_TMPARAM",
    // `bor`-tree byte assemblies of consecutive uload8s -> one wide
    // load (LLVM's CombineConsecutiveLoads). Brotli corpus -4,423
    // across 77 fns, all shrinks, diff+gate clean under the flag
    // (FindMatchLengthWithLimitMin4 872->696 emitted).
    "PLIRON_LDMERGE",
    // ldmerge walks through constant `band`s that clear no bit the tree
    // under them can set (slotprom's byte inserts into a promoted word:
    // `u32::from_le_bytes([c[4i], ..])`). real.sh sha256 30 load8 -> 0,
    // module -270 B; wasm bench module and the eight held-out native
    // binaries byte-identical; gate --full clean under the flag
    // (2026-12-21).
    "PLIRON_LDMERGE_MASK",
    // Adjacent `store.i8` pairs fed by adjacent `load.i8`s (scalarized
    // 2-byte aggregate copies, sort-element swaps) -> `load.i16`/
    // `store.i16` (LLVM's MergeConsecutiveStores). regex-syntax
    // drift::sort<ClassBytesRange> 963->867 insns, rlib -200, wasm
    // -573B; corpus diff clean, kernels flat-to-better (Sortw -11%).
    "PLIRON_STMERGE",
    // A load covered by `store (load s)` re-reads `s` (LLVM's
    // memcpy-forwarding): brotli sub_match buffers collapse to direct
    // slice reads after bunroll exposes the copy. Held-out geomean
    // 1.001 neutral, rust-compression 0.984; regex-syntax .text +64B.
    // `=0` off.
    "PLIRON_LOADFWD_SRCCOPY",
    // Per-callee clobber sets (aarch64, not Windows): a direct call to a
    // function compiled in the same object destroys only the registers
    // that function's code writes on a path that returns
    // (`pliron-clif-lower` `fastcc_compile`). Exact counts 2026-11-13:
    // pulldown-cmark 52.82M -> 52.53M (-0.55%), the other five held-out
    // programs within 0.01% (their hot calls leave the CGU or are
    // `try_call`s); compile CPU +0..1.5%, peak RSS +0..3% (regex,
    // rust-html-rewriter). Validation:
    // docs/history/2026-11-13-six-features.md. `=0` off.
    "PLIRON_FASTCC",
    // Cold `call f(..); trap` tails of one callee share one block per
    // function (`panicstub`). A size change only: .text -0.1..-0.2% on
    // regex and html-rewriter, less elsewhere, executed instructions
    // within +-0.05%. `=0` off.
    "PLIRON_PANICSTUB",
    // Const-only CondBr→join `Err`/`None` tails marked cold before
    // `coldedges` (`errcold`): native layout sinks them; wasm COLDBR
    // can keep the hot edge bare. `=0` off.
    "PLIRON_ERRCOLD",
    // 2026-11-17 (PARITY item 9): sroa does not write a split temporary
    // back before a call whose only pin on it is its whole `sret` argument.
    // Exact callgrind counts, aarch64-linux-musl, against the default:
    // pulldown-cmark -18.8k, rust-json -22.4k, regex -1.0k, html-rewriter
    // and blind-sig within noise, blake3/compression/protobuf unchanged;
    // native kernel `varint_postcard` -4.8% retired instructions; wasm
    // kernels: `k_sieve` loses two dead stores, timings unchanged
    // (PARITY item 7). Stanza `sretnosync`. `=0` off.
    "PLIRON_SROA_SRETNOSYNC",
    // 2026-11-17 (PARITY item 9): `unroll2`, `unroll` again after the
    // first `loadfwd`/`egraph`. Exact counts: html-rewriter -179k
    // (-0.18%), pulldown-cmark -11.9k, regex and compression within noise,
    // the others unchanged; native kernel `varint_postcard` -0.25%; the
    // wasm kernel module is byte-identical. `=0` off.
    "PLIRON_UNROLL2",
    // 2026-11-30: stock LLVM performs both folds at the Rust surface: a
    // constant `fcmp` is constant-folded and `x * 1.0` is `x` (the NaN
    // result keeps a NaN; Rust does not guarantee its payload). The
    // omission experiment on the dsa wasm program (2026-11-30) has the FP
    // rules saving both time and size: without them
    // game_asteroids was 1.129x LLVM vs 1.109x with the full set, and the
    // package was 34 KiB larger. `=0` off.
    "PLIRON_FCMPFOLD",
    "PLIRON_FMUL1",
    // 2026-11-17 (PARITY item 9): `PLIRON_LICM_GTE` on native too (it was
    // on for wasm as `PLIRON_LICM_GTE_WASM`, which still works). Exact
    // counts: regex -57.2k (-0.11%), rust-json and blind-sig within noise,
    // the other five and the native kernels unchanged. `=0` off everywhere.
    "PLIRON_LICM_GTE",
    // 2026-11-17 (PARITY item 9): `punroll` does not keep a do-while's
    // counting latch test in every copy. Exact counts: regex -1.2k,
    // compression -1.7k, the others and the native kernels unchanged; the
    // wasm kernel module is byte-identical (PARITY item 5). `=0` off.
    "PLIRON_PUNROLL_DWLATCH",
    // 2026-12-21: let `punroll` match `eq` latches of the form
    // `(p + base) + d == bound` with loop-invariant `base`, recovering
    // `PLIRON_PUNROLL_COUNTED_WASM=4` after `cparm` drops the stepped
    // pointer param. Wasm `contains_rng` +13.7% -> +0.6% (geomean 0.920 ->
    // 0.914, +850 B); smoke/std corpora and heldout 8/8 clean.
    // `docs/history/2026-12-21-wasm-contains-rng-and-strwork.md`.
    "PLIRON_PUNROLL_BASEINV",
    // 2026-11-17 (PARITY item 10): `slotconst`, a stack-slot load of bytes
    // that constant stores in the same block just wrote becomes the
    // constant (stdarch's NEON constants built through memory). Exact
    // counts: html-rewriter -25.9k, compression -2.0k, protobuf -1.7k,
    // rust-json -0.9k, the rest equal; native kernels unchanged; the wasm
    // kernel module changes only `k_nbody_prep` (nbody within its
    // `--perturb=4` range). Corpus replays: identical verdicts. `=0` off.
    "PLIRON_SLOTCONST",
    // 2026-11-17 (PARITY item 10): `ranges::decide` folds an equality
    // whose operands' signed intervals are disjoint (dragon's `Ordering`
    // against the -2 niche). Exact counts: blind-sig -44.2k (-0.13%), the
    // other seven unchanged (their differences, at most 0.002%, are all in
    // `RandomState` hashing and libc malloc). `=0` off.
    "PLIRON_VRP_SIGNEDEQ",
    // 2026-11-17 (PARITY item 10): `ivmerge`, lockstep loop params share
    // one register and the dropped one's end test folds. Native exact
    // counts: pulldown-cmark -0.68%, compression -0.25%, regex -4.2k,
    // blind-sig -3.7k, the other four unchanged; wasm kernel module -1.2%,
    // geomean 0.889 -> 0.884 with no kernel outside its `--perturb=4`
    // range. Corpus replays clean. `=0` off.
    "PLIRON_IVMERGE",
    // 2026-11-17: demanded bits, and the last-use scheduling refusal it
    // needs (`PLIRON_LUCARRY`, also default on in cranelift's
    // `lastuse_schedule`: that read is `std::env`, not this list).
    // Exact counts, both together: better on all eight held-out programs
    // (regex -0.34%, pulldown-cmark -0.22%, html-rewriter -0.12%,
    // compression -0.08%; `DEMANDED` alone made regex worse). html
    // `uxtb`/`uxth` 637 -> 542, wasm kernel module -444 B. Corpus
    // `--check` with `PLIRON_VERIFY=full` after the merge: smoke 2,979,
    // std every 8th, wasm-bench every 8th, no mismatch. `=0` off.
    // `docs/history/2026-11-17-demanded-bits.md`.
    "PLIRON_DEMANDED",
    // 2026-12-21: drop bor/bxor arms whose unknown bits are outside the
    // result's demanded mask, and fold ushr(ishl(y, k), k) (through one bor)
    // when y's top k bits are provably zero. `varint_postcard` -5.25% ins /
    // -2.28% cyc (reverses PW_LOOP's +2.76% shift); smoke/std corpora clean.
    // `docs/history/2026-12-21-lz4-pathwin-loop-and-demanded-bor.md`.
    "PLIRON_DEMANDED_BOR",
    "PLIRON_LUCARRY",
    // 2026-11-18: 128-bit ops on word halves (`wide128`/`wide128b`). Use
    // gate + FNMAX=512 keep montgomery out (was +2.9% blind-sig). Callgrind
    // non-nop: html −0.043%, blind-sig −0.12%, no program worse. `=0` off.
    "PLIRON_WIDE128",
    // 2026-11-28: demshift rotates the mask of `band(bxor(h<<k, byte),
    // (1<<bits)-1)` shift-xor recurrences into the shift inputs (ubfiz
    // folds it on aarch64), dropping the recurrence's explicit mask.
    // miniz compress_inner 8 -> 7 insts/hash-trip: rust-compression
    // -60k exact (x1.039 -> x1.038); regex +289 / rust-json +397, inside
    // the noise floor. `PLIRON_DEMSHIFT=0` off.
    "PLIRON_DEMSHIFT",
    // 2026-11-28: edgesel equality-edge inverse evaluation folds the
    // select-hidden copy-count cancellation ((x+c)-x) that miniz's
    // slice::range validation leaves behind — rust-compression -189k
    // exact (x1.038 -> x1.033); regex +21 / json +15 / html -40, corpus
    // 7322 functions 0 mismatch. `PLIRON_EDGESEL_REL=0` off.
    "PLIRON_EDGESEL_REL",
    // 2026-11-28: guard+version specialization of smallvec-spill-test
    // dispatch loops, with the exact_ub relational affine proof kernel
    // for diagonal digit stores. blind-sig montgomery -715k exact,
    // program x1.018 -> x0.993 vs LLVM (ahead); collateral flat
    // everywhere else (fires only on the shape). Corpus std+regex
    // zero-mismatch with the knob on; five negative pins reject
    // near-miss shapes. `PLIRON_LOOPVERSION=0` off.
    "PLIRON_LOOPVERSION",
    // 2026-12-22: x86-64 only (the step checks `is_x64`): zipped pointer
    // IVs of one index become `base + (i << log2 s)`, one scaled index as
    // LLVM's. Linux appbench-ext exact instructions bigint_modpow -7.32%,
    // the 8 apps byte-identical, x64 corpus report unchanged.
    // `PLIRON_IVPTR_X64IDX=0` off.
    "PLIRON_IVPTR_X64IDX",
    // 2026-12-22: `unroll` keeps a branch whose other side only traps
    // (`PLIRON_UNROLL_GUARD`, x86-64 here, where it was measured; `=0`
    // off): rustfft's `for chunk in 0..4` under `chunks_exact(15)` checks
    // the chunk's length, which the trip walk does not know. appbench-ext
    // fft_f64 -1.62% exact instructions; no other function a workload
    // runs changes (hashbrown_100k +0.33% is placement: two app functions
    // change, aho-corasick's `sort8_stable` and miniz's `flush_block`).
    "PLIRON_UNROLL_GUARD_X64",
    // 2026-12-22 (`docs/history/2026-12-22-x64-appbench-ext-attrib.md` §9,
    // §10): `indvars` keeps `base + i*K` indexed when another array of the
    // same `i` keeps its form (x86-64 only; `PLIRON_INDUCT2_SHARED=1|0`
    // overrides it on every target with scaled addressing). appbench-ext
    // exact instructions bigint_modpow -3.82%, hashbrown_100k -1.32%, the
    // other eleven unchanged; aarch64 clcg weighted -0.05% (not flipped
    // there: no held-out run). `PLIRON_INDUCT2_SHARED_X64=0` off.
    "PLIRON_INDUCT2_SHARED_X64",
    // 2026-12-22 (`docs/history/2026-12-22-x64-appbench-ext-attrib.md`
    // §12): the egraph takes functions with a live `i128` (vendored
    // `PLIRON_EGSAFE_I128`, default on with these), and three passes read
    // the forms it leaves. `POSTINC_NEZ`: `postinc_ne` reads the entry
    // guard `n != 0` as `0 <u n` (num-bigint `montgomery`).
    // `LOOPVERSION_UB`: `loopversion`'s trip bound reads `select (a <u b),
    // a, b` and `band x, K` (num-bigint-dig `montgomery` versioned again).
    // `RETEST_SEL`: `retest` folds a `select` the dominating `eq`/`ult`
    // chain decides (petgraph's `BinaryHeap` sift-down). All five on,
    // against the defaults before: x86-64 exact instructions bigint_modpow
    // -3.13%, petgraph_alloc -2.24%, lz4 -0.25%, regex -0.15%, the other
    // nine unchanged (hashbrown within its foldhash noise); aarch64
    // held-out exact non-nop blind-sig -0.92%, rust-compression +0.016%
    // (accepted: `BrotliCompareAndPushToQueue` spills one more value),
    // html +0.004%, the other five within 0.002%; wasm bench module -128 B,
    // executed ops unchanged or better on the kernels. Each `=0` off.
    "PLIRON_POSTINC_NEZ",
    "PLIRON_LOOPVERSION_UB",
    "PLIRON_RETEST_SEL",
    // 2026-12-25 (`docs/history/2026-12-25-tokio-undefmemset.md`): a
    // non-volatile memset of an `undef` byte (rustc's `[MaybeUninit::
    // uninit(); N]`) emits nothing, as LLVM deletes it. tokio's
    // `WakeList::new()` zeroed 512 bytes per `add_permits_locked`: tokio
    // exact 1.2179x -> 1.1962x; the other popular crates and the held-out
    // programs within 5k. Stanza `undefmemset`. Off switch:
    // `PLIRON_UNDEFMEMSET=0`.
    "PLIRON_UNDEFMEMSET",
    // 2026-12-25 (same note, §5): partinline's drop glue guard may keep
    // values in the callee's own allocas (a slice's drop glue loop counter
    // before sroa), so an empty slice skips the call. tokio exact 1.1962x
    // -> 1.1847x; the other popular crates equal to the instruction;
    // held-out regex -17.9k, blind-sig +0.22% (placement). Stanza
    // `partslot`. Off switch: `PLIRON_PARTINLINE_SLOT=0`.
    "PLIRON_PARTINLINE_SLOT",
    // 2026-12-25 (same note, §18): the slot rule also keys constant-offset
    // geps of the glue's own allocas (tokio's `RestoreOnPending` reads its
    // `Budget` tag back from a two-byte temp). tokio exact 1.0989x ->
    // 1.0896x; the other popular crates equal, held-out within 20k. Stanza
    // `partslotgep`. Off switch: `PLIRON_PARTINLINE_SLOTGEP=0`.
    "PLIRON_PARTINLINE_SLOTGEP",
    // 2026-12-25 (same note, §14): `core::hint::spin_loop` on aarch64 is
    // one inline `isb` (CLIF `a64_isb`), not a call to the asm stub that
    // made every spinning function a non-leaf. tokio exact 1.1741x ->
    // 1.1737x; the other popular crates equal, held-out `.text`
    // byte-identical. Stanza `a64isb`. Off switch: `PLIRON_A64_ISB=0`.
    "PLIRON_A64_ISB",
    // 2026-12-26 (`docs/history/2026-12-26-tokio-x64-wave3.md`): tokio x86-64
    // Wave 3 CLIF passes (paired with vendored `PLIRON_X64_CAS_FLAGS`,
    // `PLIRON_X64_ATOMIC_SUB_IMM`, `PLIRON_X64_ATOMFREE`,
    // `PLIRON_X64_ATOMIC_AMODE`, `PLIRON_SHRINKWRAP_PREHEAD`, all default-on
    // with `=0` off-switches). Together: popular-tokio x86-64 exact
    // 286,401,168 -> 267,021,169 (-19,379,999, -6.77%, 1.1436x -> 1.0644x
    // LLVM), collateral wins on rayon (-0.30%), image (-0.07%), sha2/blake3/
    // httparse, and flat across the remaining popular-10 (max +0.04% on csv,
    // 10/10 checksums exact; 8,581-fn smoke+std corpora 0 bad / 0 panics
    // under PLIRON_VERIFY=full). Tests: `x64_tokio_wave3`. Each `=0` off.
    "PLIRON_UNINITCOPY_EARLY",
    "PLIRON_SLOT_SPLITBYTE",
    "PLIRON_EDGEARG_EQ",
    "PLIRON_DSE_COV_MERGE",
];

/// Valued defaults: an unset variable reads as the given string.
/// `PLIRON_X=0` (or any other explicit value) overrides. Used for caps
/// that are not boolean `=1` gates — `env_get` sites see the default
/// the same way `env_is` sees `DEFAULT_ON`. Kill switch for a cap is
/// usually `=0` (off).
pub const DEFAULT_VALUES: &[(&str, &str)] = &[
    // 2026-12-28 (`docs/history/2026-12-28-loadpre-maxmiss-flip-and-wasm-optins.md`):
    // Cap `loadfwd::edge_pre` compensating loads at 2 (`=0` disables cap).
    // Wasm32 `ripgrep` (`PikeVM::search_imp`): `i32.load 319 -> 263`
    // (`84: 48 -> 7`, `36: 19 -> 4`), `TF ins 6,074 -> 5,708 (-366)`,
    // `TF mov 726 -> 610 (-116)`, `x16 36 -> 18`, `k_run(4) 0.978x -> 0.878x`,
    // 5/5 wasm sizes shrank (`image -2,533 B`, `ripgrep -1,409 B`,
    // `zstd -319 B`, `csv -290 B`, `httparse -77 B`). Native x86-64 Popular-9
    // exact callgrind (`293c6353`, 9/9 checksums exact): `ripgrep -13.31M Ir
    // (-2.1839%, -1,904 B .text)`, `csv -190k`, `blake3 -39k`, `tokio -80k`,
    // `image -27k (-1,648 B)`, `rayon -12k`, `httparse +0`, `sha2 +60`,
    // `zstd +1.11M (+0.34%, -720 B)`; total `.text -4,976 B` (0 regressions).
    // Test: `loadpre_maxmiss.rs`.
    ("PLIRON_LOADPRE_MAXMISS", "2"),
    // 2026-12-18: raw-deflate compress the embedded LTO IR payload
    // (`src/lto.rs`, `miniz_oxide` level 2, `MAGIC_Z` tag; backward
    // compatible with uncompressed `MAGIC`). Shrinks `libsyn.rlib`
    // 35.20 -> 7.56 MB (-78.5%, smaller than LLVM's 10 MB) and
    // `libregex_syntax.rlib` 11.65 -> 3.37 MB (-71.1%), cutting `syn`
    // RSS/fp by ~16 MiB and wall 2.96 -> 2.85s (`regex-syntax` matches
    // `PLIRON_LTO_IR=0` memory). Output machine code is byte-identical.
    // Off switch: `PLIRON_LTO_Z=0`.
    // 2026-12-19: cap `licm.rs::promote_loc` exit/return store-backs at 4.
    // Giant state-machine loops (e.g. `PikeVM::search_imp`, 37 exits) blew
    // register pressure and flushed 8 promoted slots onto every cold/panic
    // exit. `ctime-v2` (native+wasm, macOS): -18,019 B (`regex-automata`
    // -16,192 B / -1.71%, `regex-wasm` -1,075 B, `aho-corasick` -624 B,
    // `regex-syntax` -128 B, 0 regressions). x86-64 `appbench` (5 PMU rounds
    // vs LLVM, 8/8 checksums OK): `.text` -18,256 B, geomean cycles
    // 0.9767x -> 0.9680x (-0.89%, 7/8 improved), insns 0.9894x -> 0.9896x.
    // `=0` disables the cap.
    ("PLIRON_LICM_PROMOTE_MAXEXITS", "4"),
    ("PLIRON_LTO_Z", "2"),
    // 2026-12-20: cap early-exit scan loops (`!p.early.is_empty()`) whose
    // replicated body-local ALU/compare predicate has >= 4 non-load,
    // non-iconst ops at `unroll = 1` (keeping full `vb = 128` width).
    // Stops `UNROLL=4` from duplicating fat multi-compare predicates such
    // as `is_attr_whitespace` (9 ops -> 45 vector insns per iteration) and
    // drops the SIMD entry threshold from 64 B to 16 B, while leaving
    // tiny 1-compare scans (`num-bigint::sub2`, 1 op) at `UNROLL=4`.
    // `ctime-v3` (14 crates): -800 B (`regex-automata -432`,
    // `aho-corasick -304`, `serde-json -64`, `num-bigint +0`);
    // `rust-html-rewriter`: -512 B. `PLIRON_VEC_EARLY_UNROLL=0` disables.
    ("PLIRON_VEC_EARLY_UNROLL", "1"),
    ("PLIRON_VEC_EARLY_MIN_OPS", "4"),
    // 2026-12-18: bound the wasm phase-(A) CLIF `FnJob` queue depth while
    // the pliron `Context` is still live, streaming finished jobs in
    // declaration order into waffle (`lower_clif_wasm`). 32 Pareto-dominates
    // 16 on `harness/ctime.py --runs 3` (release, macOS): MEM 1.306x (81) ->
    // 1.288x (82) (`regex-wasm` 349.4 -> 332.5 MiB), CMP 0.929x (105) ->
    // 0.920x (106); SHA-256 byte-identical on `regex-wasm` and `kernels-wasm`.
    // `=0` restores unbounded buffering; `=16` trims another ~4 MiB RSS.
    ("PLIRON_WASM_LOWCAP", "32"),
    // Outside loops, dense EH/call-heavy free single-site merges may join
    // frames up to 1600 IR ops. The old 3500-op ceiling pasted serde/toml
    // sub-parsers into one large frame where downstream loop and error-path
    // expansion multiplied; 1600 keeps sparse leaf/scanner inlines while
    // blocking that parser-combinator shape. Native appbench: -17,495 B
    // rlib .text across the measured crates, runtime/checksums neutral.
    // `=0` restores the previous 3500-op ceiling.
    ("PLIRON_INLINE_FREEFRAME", "1600"),
    // 2026-12-03: copy-side amplification of the movewhole access cap —
    // the other half of the per-entry ratio (copies x pieces vs accesses).
    // The strict loop-depth rule was conservative in one direction: it
    // split same-depth shapes where the whole-copies sit in the SAME loops
    // as the accesses, though scalarizing pays its copy expansion every
    // iteration too. syn's ENTIRE strict-rule split population was such
    // cases (17/17). Monotonic by construction: cw >= 1 always, so it can
    // only expand stay-whole, never split what the strict rule kept.
    // Evidence (commit 708001ea, target/movewhole3-report.md): syn
    // recovers the FULL -31,664 B original byte win (strict kept -30,112);
    // 17/24 parser-stress rounds below strict baseline, mean -0.14%, no
    // regression beyond noise; gate green on default AND on a full
    // PLIRON_SROA_MWCW=1 sweep. `=0` off (strict rule), `=2` per-copy sum.
    ("PLIRON_SROA_MWCW", "1"),
    // 2026-11-30: after `PLIRON_UNROLL2` (already default), a late bunroll
    // round that admits loops containing loops (body cap 256, block cap 32,
    // up to 3 outermost-first rounds), so nests whose inner bounds become
    // constant in each outer copy flatten. wasm evidence (dsa omission
    // study): game_asteroids +5.4%, vm_mandelbrot +2.5%, live_page +1.8%
    // slower when omitted; marginal module cost +113 KB of 39 MB (+0.29%)
    // at HEAD defaults, concentrated in rapier2d/literate-wasm — 201 of 236
    // crates byte-identical. Native held-out: runtime neutral on all seven
    // programs (idle-controlled interleaved), byte-identical outputs, text
    // size worst +0.73% (pulldown-cmark, one function), compile time/RSS
    // unchanged on syn/regex/kernels; biggest-crate peak RSS on the dsa
    // build bounded (+1.4 GB of an 8.1 GB baseline worst case, no nonlinear
    // blowup). Study: target/bunroll-study-report.md. `=0` off.
    ("PLIRON_UNROLL2_BUNROLL", "256"),
    // 2026-11-27: a pad of 2+ instructions ahead of a block starts with a
    // jump over it (vendored vcode.rs): the nops keep the head's alignment
    // but stop executing on the fallthrough entry. Count-safe by
    // construction — an executed pad loses at least one instruction, a
    // dead one is unchanged. Exact counts: html -164k insts executed
    // (nops 297k -> 99k, x1.072 -> x1.070), rust-json -126k, regex flat
    // to better, blind-sig flat. `=0` off.
    ("PLIRON_PADJUMP", "2"),
    // 2026-11-29: the in-process whole-pipeline memcache does not pay
    // for itself — ct-report hit rates 2.89% syn / 3.96% regex-syntax
    // (instruction-weighted lower; xcgu-home dedups before lowering),
    // and the interleaved compile A/B (target/memcache-eval.txt) is
    // wall-neutral at consistently LOWER RSS without it (syn -23MB,
    // regex -27MB, regexwasm -8MB). Off by default; `=1` re-enables.
    ("PLIRON_MEMCACHE", "0"),
    // 2026-11-27: br_table indexed by the raw value with `s` copies of the
    // default target padding the table front (vendored aarch64 lower.isle)
    // — no subtraction, bytes above the highest case escape in `cmp; b.hs`.
    // Exact counts: html -166k (x1.070 -> x1.068), regex flat, blind-sig
    // +13k (net suite win). The vendored crate reads the env directly;
    // this entry documents the default. `=0` off.
    ("PLIRON_SWITCH_PRETEST", "1"),
    // 2026-11-27: narrow late loadfwd round admission-gated to vector
    // stack-slot round-trips (serde_json NEON memchr splats). Exact counts:
    // rust-json -39k (x1.012 -> x1.011). `=0` off.
    ("PLIRON_VECSLOTFWD", "1"),
    // 2026-11-22: one `symbol_value` per global within a block (foldhash's
    // seed address loaded five times in `reserve_rehash`). Exact counts:
    // html -0.149%, the rest flat. `=1` also across dominator scopes,
    // `=0` off. Gate/crates not run.
    ("PLIRON_CSE_SYM", "2"),
    // 2026-12-06: the lean-cost waiver only for a callee with at least
    // four floating-point arithmetic ops. The unqualified waiver reached
    // nalgebra's constant-size products but also integer/memory scaffolding
    // (mixed dsa rows, +107K package); the FP shape keeps the rapier2d
    // soft-FEM win (driver 1.248 -> 1.179 against LLVM, placement-perturbed)
    // while the wasm kernel module stays byte-identical. `=0` off either
    // half; the FP gate alone does not waive anything.
    ("PLIRON_INLINE_LEANCOST", "2"),
    // 2026-12-14: Wave 5, x86-64 only (`PLIRON_INLINE_LEAN` set to anything,
    // `0` included, overrides it on every target). A callee of at most 32
    // lean ops and one call (`inline_cost::lean_cost`: constant branches,
    // slot traffic and dead compares taken out) passes the inline score
    // whatever its raw count, and its caller is scored as if the call were
    // still there: std's drop glue for `RawVec`, `Vec`, `String` and the
    // enums around them. On with `PLIRON_INLINE_LEAN_DISC` (`DEFAULT_ON`),
    // which keeps a wrapper as lean as it was once it has absorbed one;
    // without it 24 and up lose toml_roundtrip what 20 wins. Linux x86-64
    // PMU, 8-app bench, 8/8 checksums, against `PLIRON_INLINE_LEAN=0`:
    // syn_parse 2458.56M -> 2412.65M instructions (-1.87%, 1.070x -> 1.051x
    // LLVM), toml_roundtrip 1267.37M -> 1258.41M (-0.71%), serde_json
    // 698.33M -> 694.48M (-0.55%), the other five within 0.02%, none up;
    // `.text` +23,088 B (+0.7%). Windows wall time, main -> this with
    // `PLIRON_INLINE_SPECREF` (31 interleaved trials, medians, 8/8
    // checksums): syn_parse -1.4%, serde_json -1.7%, toml_roundtrip -1.8%,
    // geomean against LLVM 1.026 -> 1.012.
    // docs/history/2026-12-14-wave4-specref.md, "Wave 5".
    ("PLIRON_INLINE_LEAN_X64", "32"),
    // 2026-12-25: the aarch64 counterpart, with `PLIRON_IDIOM_PASSTHRU_A64`
    // and `PLIRON_INLINE_LEAN_WARM_A64` (`DEFAULT_ON`; history
    // 2026-12-25-tokio-undefmemset §17). `PLIRON_INLINE_LEAN=0` off.
    ("PLIRON_INLINE_LEAN_A64", "16"),
    // 2026-12-25 (same note, §19): on aarch64 the lean wrapper test also
    // runs after a two-pass refusal where the site's first argument is a
    // caller slot of at most 16 bytes (tokio's coop `Poll<RestoreOnPending>`
    // default drop). tokio exact 1.0896x -> 1.0809x, the other popular
    // crates equal, held-out within noise. Stanza `leantp`. Off:
    // `PLIRON_INLINE_LEAN_TP=0`.
    ("PLIRON_INLINE_LEAN_TP_A64", "3"),
    // 2026-12-22: `punroll` unrolls a counted loop of unknown length whose
    // body works on float vectors (`PLIRON_PUNROLL_COUNTED_VEC`, read on
    // x86-64 when that is unset; `=0` off, `=2` any vector: petgraph
    // +2.68%). appbench-ext's scaling loop over `Complex<f64>`: fft_f64
    // -3.23% exact instructions, the 8 apps byte-identical.
    ("PLIRON_PUNROLL_COUNTED_VEC_X64", "1"),
    // 2026-12-14: Wave 9, `PLIRON_NN_KOFF=1` (`=0` off, `=2` a measured
    // probe): a null test of `b + k`, `b` the base `derived` records and
    // `k` a non-zero constant, folds whatever is known of `b` (the test of
    // the `Option<&V>` a found `HashMap::get` returns). Linux x86-64, 8-app
    // bench, exact instructions: hashbrown_100k 105.34M -> 103.66M (-1.59%),
    // syn_parse -0.05%, the other six identical; `.text` -176 B. Measured
    // on x86-64 only; the fold removes a compare and has no cost model, so
    // it is not scoped to a target.
    // docs/history/2026-12-14-wave4-specref.md, "Wave 9".
    ("PLIRON_NN_KOFF", "1"),
    // 2026-12-15: `PLIRON_FASTPATH_X64` (x86-64, where measured;
    // `PLIRON_FASTPATH` set to anything overrides it on every target).
    // Alternation-shaped fast-path partial inlining: two sites of one
    // caller that take the same argument, the first dominating the
    // second, get the callee's effect-free prefix cloned in front of
    // each call (proc-macro2's `literal_nocapture` trying `string`,
    // `byte_string`, `float`, `int` on every token). Linux x86-64,
    // 8-app bench, exact instructions, min of 8, 8/8 checksums:
    // syn_parse 2359.25M -> 2315.29M (-1.86%), six apps identical,
    // hashbrown_100k 98.14M -> 98.53M (+0.4%); `.text` +13,272 B
    // (+0.28%). Windows wall time, six interleaved
    // trials: geomean 1.009x -> 0.989x LLVM, toml 1.084x -> 1.027x,
    // regex_search 1.001x -> 0.986x (the placement regression that kept
    // it opt-in is gone), syn 0.969x -> 0.961x, nothing worse.
    ("PLIRON_FASTPATH_X64", "1"),
    // 2026-12-22 (`docs/history/2026-12-22-memcpy-frontier.md`, "B5"):
    // copy sites outside loops whose inline size tiers survived the
    // pipeline call the CGU's leaf helper (aarch64 with FASTCC; a CGU needs
    // `PLIRON_MEMFAST_LEAF_MIN` (2) checked sites). 12 native ctime inputs
    // -3,532 B; held-out exact non-nop html +0.012% (the helper's floor,
    // about two instructions a call at lol_html's attribute copies: logged
    // as accepted), json +0.001%, blind-sig -0.054%, the rest within
    // 0.002%. Crates tier 2 34/34 at `=2`. `=2` also takes sites in loops
    // (-5,084 B, regex +0.010%); `=0` off.
    ("PLIRON_MEMFAST_LEAF", "1"),
    ("PLIRON_INLINE_LEANCOST_FP", "4"),
    // 2026-12-06: warm-leaf numeric constructors in wasm loops may use
    // the hot inline bonus while distinct-caller fan-in stays within 2x.
    // rapier2d fixed matrices: driver 56.129 -> 54.906 ms, module -11.4K;
    // wasm kernels byte-identical. `=0` off.
    ("PLIRON_INLINE_HOTWARM", "2"),
    // 2026-11-21: the inliner charges no `call_w` for the cold calls of a
    // callee with no warm call whose ops fit the base limit
    // (`Vec::extend_trusted`). Exact counts: html -0.179%, pulldown
    // -0.030%, the rest within 0.002% (`docs/history/2026-11-20-ivsr.md`).
    // `=0` off.
    ("PLIRON_INLINE_WARMCALLW", "3"),
    // 2026-11-20: `ivsr` decided per function after allocation (aarch64):
    // the backend compiles the function with and without the pointer IV
    // and keeps the rewrite when its frequency-weighted code is smaller and
    // the once-per-call part is not larger. With `PLIRON_BUMPHOIST_INLOOP`
    // (vendored, default on): compression -1.165%, blind-sig -0.102%,
    // pulldown -0.043%, none worse (`docs/history/2026-11-20-ivsr.md`).
    // `=1` the plain pipeline step, `=0` off.
    ("PLIRON_IVSR", "2"),
    // 2026-11-20: `looprot` rotates loops with up to 4 latches (a copy of
    // the exit test in each; lol_html's `LocalNameHash::update`). With
    // regalloc2's `PLIRON_RA2_MAXSPLITS=4` (vendored default): html
    // -0.62%, compression -0.39%, json -0.11%, blake3 -0.11%, protobuf
    // -0.06%, pulldown -0.05%, regex -0.003%, blind-sig noise
    // (`docs/history/2026-11-20-ivsr.md`). `=1` one latch only.
    ("PLIRON_LOOPROT_MULTI", "4"),
    // 2026-11-17, STK: sroa's FRAGCOPY rule does not keep whole an
    // aggregate of at least 64 bytes that direct stores build (all but
    // less than a word of padding) and one copy moves out: the copy
    // becomes the stores into its destination (Box::new(PropertiesI {..}),
    // Parser::new). regex-syntax STK 1.076 -> 1.043 with BIGTMP and
    // KILLSLIDE. Exact counts: html -6.6k, the rest unchanged; at 32 or
    // with unwritten pieces allowed, regex (+0.19..0.36%) and pulldown
    // (+0.09%) lost. Native kernels within noise (iterw, tokenize
    // change), wasm module byte-identical. Stanza fragcopyout.
    // `PLIRON_SROA_FRAGCOPY_OUT=0` off.
    ("PLIRON_SROA_FRAGCOPY_OUT", "64"),
    // 2026-11-17, codegen queue (contains_rng): on wasm, counted loops of
    // unknown length unroll 4 wide (one counting test per group, with
    // `PLIRON_PUNROLL_DWLATCH`), but only in functions of at most 800
    // instructions: in dragon's format_exact (1,270-6,146) the few-limb
    // bignum loops cost strwork when unrolled. Quiet kernels with
    // --perturb=4 against LLVM: contains_rng +10.2% -> -0.6%, matmul -26.0%
    // -> -53.9%, sieve -3.9% -> -9.6%, parse_only -4.8% -> -6.1%, strwork
    // +4.2% -> +4.5% (ranges overlap), geomean 0.942 -> 0.897; every other
    // kernel inside its range. `PLIRON_PUNROLL_COUNTED_WASM=0` off.
    ("PLIRON_PUNROLL_COUNTED_WASM", "4"),
    ("PLIRON_PUNROLL_COUNTED_WASM_FNMAX", "800"),
    // 2026-12-22: on wasm, `punroll` leaves functions of more than 800
    // instructions alone (`PLIRON_PUNROLL_FNMAX` read as the wasm value):
    // dragon's `format_shortest`/`format_exact` copies were 1.5 KB of the
    // wasm bench module that no timed kernel runs. Bench 104,543 ->
    // 103,048 B, timed kernels unchanged (geomean 0.895 -> 0.896); real.sh
    // every workload kept. Native target-wide `FNMAX=800` cost
    // rust-compression +0.567% exact instructions, hence wasm only.
    // `PLIRON_PUNROLL_FNMAX_WASM=0` off.
    ("PLIRON_PUNROLL_FNMAX_WASM", "800"),
    // 2026-12-23 (`docs/history/2026-12-23-image-httparse.md`): `unroll`
    // fully unrolls a constant-trip loop with data exits, keeping up to 8
    // of them (`keep_exit`, `close_exits`), as LLVM does. httparse's
    // `offsetnz` (`clz` over `to_ne_bytes().iter().enumerate()`) becomes
    // register byte tests: exact 1.495x -> 1.409x (macOS run.py 1.479x ->
    // 1.394x, cycles 1.142x -> 1.105x); held-out exact within 700
    // instructions each; corpora replay as before. Stanza `unrollexit`.
    // `PLIRON_UNROLL_EXITS=0` off.
    ("PLIRON_UNROLL_EXITS", "8"),
    // 2026-12-23 (`docs/history/2026-12-23-interleave-vec.md`): loopvec
    // converts up to 8 loops a function (was 4: image's
    // `cast_pixels_by_layout` has one loop per layout arm). Alone it
    // changes no popular crate or held-out program; with the interleave
    // knobs image's RGBA -> RGB copy vectorizes. `=4` the old cap.
    ("PLIRON_LOOPVEC_CONV", "8"),
    // 2026-12-20: cap successful unroll/jam/peel transforms per function at 2
    // (down from 8). Evaluated across all suites (docs/history/2026-12-20-jt-
    // punroll-dwl-deadparams.md): ctime-v3 -4,686 B (SIZ 1.1879 -> 1.1829, 0
    // crates grew); heldout 8/8 -12,416 B (rust-compression -10,432 B, wall
    // 0.9905x, cyc 0.9945x, ins 1.0011x); wasm --perturb=8 111,239 -> 109,088 B
    // (-2,151 B, 1.107x, geomean 0.934x vs 0.959x audit); all 19 native kernels
    // within [-0.035%, +0.013%] exact insns/op (sortw +0.002%, -0.274% cyc);
    // appbench-ext 0 petgraph symbols changed; x86-64 appbench-w11 -5,856 B
    // .text. Off switch: `PLIRON_PUNROLL_MAX=8` (or `=0` for none).
    ("PLIRON_PUNROLL_MAX", "2"),
    // 2026-12-21: two-pass refined inline cost model (`!small && model` only;
    // wasm stays untouched). Pass 1 filters `ci.n <= limit * 4`; Pass 2 scores
    // with `clean_cost_ref_with` (internal `specmem`, retaining un-forwarded
    // local-slot loads/stores, counting all calls at `CALL_OP_W`) against
    // `twopass_threshold` with `T=170` and unscaled `fanin` budget (`eff_t`).
    // Dual-platform wins (docs/history/2026-12-21-inline-cost-model-results.md):
    // macOS ARM64 heldout 8/8: ins 0.9951x (-0.49%), wall 0.9964x (-0.36%),
    // __text -14,272 B; appbench-ext 5/5: wall 1.018x (vs 1.080x), ins 1.080x
    // (vs 1.083x), cyc 1.020x (vs 1.032x); native kernels 19/19 clean (hashmap
    // +0.010%, hmget -0.082%, strwork -0.419%, chars_ascii -0.076%); x86-64
    // appbench-w11 8/8: instructions:u 0.99786x (-0.214%), .text -29,540 B
    // (sha256 -2.626%, toml_roundtrip -1.283%, serde_json -0.145%, tiny_skia
    // +1.575% after keeping unscaled fanin budget); ctime-v3 14/14: CMP 0.994x,
    // MEM 1.113x, SIZ 1.184x (wasm +0 B). Off switch: `PLIRON_INLINE_TWOPASS=0`.
    ("PLIRON_INLINE_TWOPASS", "4"),
    ("PLIRON_INLINE_TWOPASS_MODE", "2"),
    ("PLIRON_INLINE_TWOPASS_T", "170"),
    ("PLIRON_INLINE_TWOPASS_WARMCALL", "0"),
    // 2026-12-19: cap copied branch sites for loops with retained mid/latch
    // exits on wasm only. Native `sortw` regressed +18.6% insns under
    // `placement.py --copies 4 --stat min`, so native stays uncapped.
    // On wasm (`--perturb=8 --best`), all 16 kernels are flat (geomean
    // 1.001, hmget -0.8%, sortw +0.1%), `wasmbench.wasm` drops 123,842 ->
    // 121,421 B (-2,421 B, 1.271x -> 1.247x), `kernels-wasm` -927 B (-2.8%),
    // `regex-wasm` -1,398 B (-0.6%). Off switch: `PLIRON_PUNROLL_KEXIT_WASM=0`.
    ("PLIRON_PUNROLL_KEXIT_WASM", "2"),
    // 2026-11-30: small wasm functions whose loops all have two or more
    // exits (search loops) skip loop rotation/peeling, keeping the body
    // below V8's 500-byte inline cutoff. In the dsa module this is what
    // keeps `memchr_aligned`/`memcmp` at 308/85 bytes instead of
    // 1,199/548; the wasm kernel module is byte-count neutral (+2 B) and
    // the chars/contains_rng rows are unchanged under `--perturb=4`.
    // Counted loops are still unrolled (`wasm_smallfn` stanza). `=0` off.
    ("PLIRON_WASM_SMALLFN", "120"),
    // 2026-11-17: wasm functions restore the shadow stack pointer once, in
    // a single exit block, instead of before every `return` (2.45
    // restores per function against LLVM's ~1). Quiet-machine kernels
    // geomean 0.927 -> 0.927 against LLVM, no kernel worse than the
    // default's own range; dsa restores 54.7k -> 32.0k, ~36 KB.
    // `PLIRON_WASM_ONEEXIT=0` off.
    ("PLIRON_WASM_ONEEXIT", "1"),
    // 2026-11-17: wasm's single-caller inlining mode `3`, one loop nest
    // per function (a callee with a loop only into a loop-free caller
    // that has taken no such callee). With the two licm rules above, on
    // a quiet machine: wasm kernels geomean 0.931 -> 0.929 against LLVM,
    // hmget +5.7% -> +1.9%, hashmap +1.2% -> -0.1%, strwork +4.4% ->
    // +2.9%, tokenize and parse_only unchanged over two 5-layout reruns
    // (-14.4/-15.6 vs -14.5/-15.9, -10.6/-11.0 vs -10.7/-10.8), every
    // other kernel within its range; dsa module 44.09 -> 42.36 MB, all
    // 19 workloads return LLVM's results, the 14 like-for-like rows
    // 1.030 -> 0.999 against LLVM. `PLIRON_INLINE_ONCE_WASM=0` restores
    // the old wasm behaviour (no single-caller bonus); native keeps `1`.
    ("PLIRON_INLINE_ONCE_WASM", "3"),
    // Outer-only loads stay out of nested-loop preheaders (`1`: geomean
    // 0.997 / 0.998 in two layout-averaged runs) unless every inner loop
    // has register room for them (`2`, docs/loop-unswitch-pressure.md
    // section 2). `2` lost 1.07M instructions on regex until `loadfwd`
    // stopped threading the hoisted loads through the nest as block
    // params (`PLIRON_LF_TRIVPHI`); with that, exact counts 2026-11-13:
    // regex -1.21M (`next_state`'s decode loop keeps the `SparseSet`
    // fields in registers), pulldown-cmark -0.18M, rust-protobuf and
    // blind-sig -0.04M, the rest within 0.03M. `=1` restores, `=0` off.
    ("PLIRON_LICM_INNERPRESS", "2"),
    // At most 8 CGUs past the start of stage A (2026-10-27-memory2.md).
    // Tuned on a 14-core Mac; `=0` disables the cap.
    // 2026-12-20: `PLIRON_COLMAP_HASH_HOT=1`: compact the sparse
    // `State::invokes` table (41-274 entries/CGU, 2.0-5.9 MB dense across
    // cgu-16 crates) under `PLIRON_COLMAP_HASH`, keeping `calls` and
    // `intrinsics` dense (`=2`/`=3` cost +2.2% to +5.6% CPU on macOS).
    // macOS ARM64 (5/5 byte-identical rlibs `EQ`): `syn-cgu1` -28.8 M
    // (+0.29% ins, +0.7% CPU), `syn-cgu4` -10.2 M (+0.20% ins), `syn-cgu16`
    // -5.6 M (+0.23% ins), `num-bigint` -1.2 M (+0.15% ins, -1.5% CPU).
    // Off switch: `PLIRON_COLMAP_HASH_HOT=0`.
    ("PLIRON_COLMAP_HASH_HOT", "1"),
    ("PLIRON_CGU_ACAP", "8"),
    // Cap default `fn_pool` worker threads to 6 (`min(available_parallelism(), 6)`
    // when `PLIRON_PAR` is unset). Each `fn_worker` holds a persistent
    // `cranelift_codegen::Context` + regalloc2 scratch buffer for the whole
    // compile, so spawning 14-64 workers on top of the CGU threads wastes
    // ~1.3-3.3 MiB/worker even on single-CGU crates. `harness/ctime.py`:
    // MEM 1.205 -> 1.169 (kernels -6.1M, kernels-wasm -9.9M, regex-syntax
    // -17.3M, regex-wasm -11.0M, syn -21.7M to 1.000x LLVM), CMP 0.959 ->
    // 0.976 (still faster than LLVM). `=0` disables the cap; `PLIRON_PAR=N`
    // overrides.
    ("PLIRON_FNPOOL_CAP", "6"),
    // At most 8 CGUs submitted and unfinished: the main thread parks in
    // `submit` instead of queueing more unoptimized Contexts. Introduced
    // at 4 on 2026-11-06 (syn peak RSS 1.07->0.75 GB); raised to 8 on
    // 2026-11-29 after the memory work in between changed the tradeoff:
    // the cap throttles the serial front half itself, and interleaved
    // syn/regex-syntax A/Bs showed 4 starves the pool (backend avg 2.88
    // of 14 cores) while 8 captures ~all of the uncapped wall win (syn
    // -0.4s, regex -0.2s) at ~90MB below the uncapped peak (syn 864 vs
    // 952MB). 8 == CGU_ACAP makes the two coincident: deeper inventory
    // would be raw Contexts that cannot even start growing. `=0`
    // disables.
    ("PLIRON_CGU_INFLIGHT", "8"),
    // Waffle loop-rule leaf filter (`1` ⇒ ≤2 calls in the callee).
    // 5.73x → 2.17x on regex-wasm CODE; hash_one-style leaves still inline.
    ("PLIRON_WASM_HOTLEAF", "1"),
    // Edge/epilogue merge modes (vendored Cranelift `pliron_mode` also
    // defaults unset the same way; `=0` off, `=1` placement-aware merge,
    // `=2` merge-everything, EDGEMERGE `=3` merge-everything-outside-loops).
    ("PLIRON_EDGEMERGE", "3"),
    // 2026-12-19: Extend EDGEMERGE to pure, side-effect-free inst blocks
    // (<=8 insts, exact MachInst key); mode `2` avoids breaking fallthrough.
    // macOS 8 crates: -9,536 B (-0.44%, 8/8 <= 0); x86-64 8-app appbench:
    // -10,352 B (-0.33%), ins=1.0002x (6-rd, 8/8 OK). `=0` off.
    ("PLIRON_EDGEMERGE_INST", "2"),
    // 2026-12-21: synced with `vcode.rs::pliron_mode("PLIRON_EPIMERGE", 5)`
    // (previously stale `"2"` while `vcode.rs` ran `4`). Mode `5` merges
    // cold exits (>= 2 insts) or any epilogue of >= 5 insts: `ctime-v3`
    // -60,600 B (`1.1569 -> 1.1399x`, zero crates grew), `heldout` 7/7
    // -37,568 B (`0.998x` wall / `1.001x` ins / `0.997x` cyc),
    // `appbench-ext` 5/5 `1.028x` wall / `1.084x` ins (vs def `1.030x`).
    // `PLIRON_EPIMERGE=4` restores cold-only; `=0` off.
    ("PLIRON_EPIMERGE", "5"),
    // Post-RA tail dup at emit (`=1` ⇒ 3 insts per tail): pulldown
    // -88k, protobuf -8k executed insts at `=3`/`=6` for bounded .text
    // growth; BUDGET caps duplicated insts per fn at 96 (worst observed
    // ~38 sites ≈ 150 insts; `=0` unlimited). `PLIRON_TAILDUP=0` off.
    ("PLIRON_TAILDUP", "1"),
    ("PLIRON_TAILDUP_BUDGET", "96"),
    // Cap inlining of high-fan-in callees (2026-10-27-ir-size.md). lockf
    // ctime: FANIN=8 cut syn text 1.94→1.46x / RSS 1.81→1.52x. `=0` off.
    ("PLIRON_INLINE_FANIN", "8"),
    // Drop-glue call-site threshold cap (bfc18cc): raised from 64 to 256
    // on 2026-12-26 (`docs/history/2026-12-26-tokio-x64.md`): across all 10
    // popular crates on x86-64, tokio -6.67M (294.79M -> 288.12M, .text
    // +4.2 KB), image -4.23M, arrow -2.05M, csv -0.13M, zstd -0.02M, 0
    // regressions. `=64` restores prior cap; `=0` off.
    ("PLIRON_INLINE_DROPLIM", "256"),
    // wasm-only drop-glue cap: keeping the recursive glue mesh out of
    // line leaves its pieces under V8's 500-byte inline cutoff. wasm
    // kernels byte-identical; dsa package -1.58 MB, focus-row best
    // geomean 1.104 -> 1.078 with results equal (2026-12-06).
    // `PLIRON_INLINE_DROPLIM_WASM=0` off.
    ("PLIRON_INLINE_DROPLIM_WASM", "16"),
    // Waffle single-callsite inline cap (src/wasm.rs). 15: slight win
    // over 25 on regex-wasm post-WTREEREMAT; 10 is a wash. Prior 100.
    ("PLIRON_WASM_SOLO", "15"),
    // Always-inline waffle bodies (src/wasm.rs). 6: −~0.4 KiB regex-wasm
    // vs default 12 with no observed runtime hit on hash kernels.
    ("PLIRON_WASM_TINY", "6"),
    // 2026-12-08: backend-owned call-graph-affinity CGU repartitioning,
    // replacing legacy `xcgu` on non-incremental optimized native multi-CGU
    // builds. Clusters coupled callers/callees (prioritizing single-caller
    // private functions), internalizes non-exported roots reunited with all
    // callers in one slot, drops orphaned upstream `inlined` copies while
    // restoring direct-call `inlined` helpers and bounded cut-edge leaf/hint
    // micro-copies, and erases surviving non-owner copies to home imports.
    // Measured on aarch64-apple-darwin (kernels/regex-syntax/syn): SIZ
    // 1.492x -> 1.156x LLVM (-22.5%; syn 0.891x), CMP 1.320x -> 1.116x
    // (-15.5%; syn 0.842x), MEM 1.425x -> 1.319x (-7.4%); 19-kernel native
    // runtime 0.971-0.978x vs legacy xcgu; 8-program heldout runtime neutral
    // (1.015 [0.994, 1.045]) with 7/8 binaries smaller; 20/20 tier-1 crates
    // clean. `PLIRON_REPART=0` restores legacy `xcgu`.
    ("PLIRON_REPART", "affinity"),
    // Duplicate-less copies: every shared `inlined` mono item keeps one
    // owner definition; the other partitions' copies convert to imports
    // after inlining, as does every `extra` copy whose home is linkable
    // (2026-11-06-xcgu-dedup.md: syn SIZ 1.75->1.20, CMP 1.31->1.13,
    // MEM 1.84->1.69, runtime neutral). `=1` degraded copies only, `=all`
    // copies only (no inlined-item election), `=0` off.
    ("PLIRON_XCGU_HOME", "mono"),
    // Promote single-home Internal items some CGU copies (and `inlined`
    // items' owners under HOME=mono) hidden-external so the duplicates
    // can bind them. `=cold` copies only, `=1` every uncopyable dep,
    // `=0` none.
    ("PLIRON_XCGU_PROMOTE", "copyable"),
    // Descend into external deps when closing over copy candidates, so a
    // consumer CGU's copy inlines as deeply as the home CGU's (2026-11-04:
    // bench/sieve -21%, varint_postcard -5%, rest within noise; ~+30%
    // emitted copies, ~7% codegen on the bench crate). `=0` off.
    ("PLIRON_XCGU_XDEPS", "1"),
    // `inlined=true` deps may exceed the size cap: the partitioner already
    // expects them duplicated per CGU (SipHash `d_rounds`, size 127, in the
    // hashmap probe loop). Only items that actually fail the normal limit
    // are exempted from cap accounting (2026-11-05: hashmap -5%, iterw and
    // the rest within noise, no codegen-time delta; needed the loopidiom
    // forwarder-param escape fix for the wasm leg). `=0` off.
    ("PLIRON_XCGU_INLINED", "1"),
    // 2026-11-27: admit whole copy closures four items past the CGU cap.
    // The cap's admission order otherwise filled blind-sig's hottest CGU
    // exactly before one-item `mac_digit`, leaving copied multiply loops
    // with an import. Exact callgrind: blind-sig x1.017 -> x1.016
    // (+0.54M -> +0.49M); rust-json x1.012, regex x0.990 and html x1.072
    // unchanged. `=0` restores the hard cap.
    ("PLIRON_XCGU_SLACK", "4"),
    // 2026-11-18: leaf callees (calls only cold / intrinsics / other small
    // leaves) copyable up to 100 MIR stmts, with LASTCALL=20 so a single-
    // user dep over that size stays Internal and is not promoted (the
    // finish_grow / grow_amortized trap). Retimed on top of RA2_REGION:
    // callgrind non-nop vs default — pulldown -0.40%, json -1.23%, html
    // -0.42%, regex -0.08%, protobuf -0.07%, blind-sig -0.02%, blake3 flat;
    // rust-compression +0.03% (HistogramSelfAddHistogram RA residual, was
    // +0.23% before REGION). Plain SIZE=100 still costs protobuf +1.18%.
    // 2026-11-27: 100 -> 128 admits num-bigint-dig's `sub2` (108 stmts,
    // leaf-closeable through split_at/zip/all), which sat as a cross-CGU
    // call into karatsuba/monty_modpow/extended_gcd and the BigUint
    // Sub/SubAssign impls. Exact callgrind alone: rust-json x1.015 ->
    // x1.012; with the WARMCALLS warm-body bound fix in inline.rs,
    // blind-sig x1.019 -> x1.015. `PLIRON_XCGU_LEAF=100` restores it,
    // `=0` / `PLIRON_XCGU_LASTCALL=0` off.
    // 2026-12-20: 128 -> 256 admits petgraph's `Edges::next` (265 B x64).
    // x86-64 8-app appbench: .text 3,178,439 -> 3,177,015 B (-1,424 B),
    // insns 1.0000x geomean (8-rd cyc_med: tiny_skia_2d 0.9829, hashbrown_100k
    // 0.9792, flate2_deflate 1.0041). appbench-ext: x64 petgraph_alloc 0.9096x
    // ins / 0.9743x cyc (ext .text +80 B, geomean 0.9812x ins); aarch64
    // petgraph_alloc 0.9155x ins / 0.9379x cyc (__text +192 B, geomean 0.9825x
    // ins / 0.9882x cyc). `PLIRON_XCGU_LEAF=128` restores it.
    ("PLIRON_XCGU_LEAF", "256"),
    ("PLIRON_XCGU_LASTCALL", "20"),
    // 2026-11-22: the leaf walk goes 12 levels deep (was 8): a by-value
    // `Vec::push` reaches the allocator through ten levels of unwind
    // drop glue, so lol_html's `LimitedVec::push` (10.4k calls from
    // another CGU) stayed a call. Exact non-nop: html -0.094%, pulldown
    // -0.057%, blind-sig -0.06% (noise), protobuf +0.037% (prost's
    // `merge_repeated` inlining reshuffle), the rest flat. `=8` the old walk.
    ("PLIRON_XCGU_LEAF_DEPTH", "12"),
    // Native enum matches of 5+ cases as clustered trees (2026-11-22:
    // regex -4.97%; `=2` the old wasm-only clustering).
    ("PLIRON_SWITCH_GCC", "3"),
    // 2026-11-22: runtime-size copies in functions of at most 1024 IR ops
    // handle sizes below 16 inline, as loops already do (`MEMFAST_SMALL`'s
    // `loop` mode). Exact non-nop: protobuf -0.83%, json -0.41%, html
    // -0.29%, pulldown -0.18%, the rest flat; .text +0.04% (protobuf) to
    // +1.44% (regex). `MEMFAST_SMALL=1` (every copy): json -1.99% but
    // .text up to +2.17%. `=0` off.
    ("PLIRON_MEMFAST_SMALLFN", "1024"),
    // 2026-11-18: wide128 skips functions over this many CLIF instructions
    // (montgomery ~1.7k). `=0` no size cap. Foldhash `build_state` is a
    // few hundred.
    ("PLIRON_WIDE128_FNMAX", "512"),
    // 2026-12-06, wasm small mode: keep a shared callee out of a caller
    // the inline would push past V8's ~500-byte dynamic-inlining cutoff.
    // The refined rule skips free inlines (tokenize otherwise loses 34%)
    // and callees already over the cap. kernels --perturb=8: geomean
    // 0.998, hmget -4.5%, no loser; dsa package -160 KB, focus best
    // geomean 1.090 -> 1.078 with all results equal.
    ("PLIRON_INLINE_V8CAP", "90"),
    ("PLIRON_INLINE_V8CAP_SITES", "1"),
    // Single-site free inline threshold, x the inline limit (2026-11-02:
    // pulldown's `parse_line` closure, 4,594 ops, inlines; pulldown -2%).
    ("PLIRON_INLINE_FREEMUL", "12"),
    // 2026-12-23: the backend's worker arenas keep freed pages 100 ms
    // (was 0), with `PLIRON_JEARENA_EPOCH` purging each thread's arena
    // between jobs (docs/history/2026-12-23-decay-flip.md). `=0` the old
    // immediate purge.
    ("PLIRON_JEARENA_DECAY", "100"),
    // 2026-12-25: the compile tier (`PLIRON_CODECACHE=1`) takes only
    // functions of at least 16 CLIF instructions: for smaller ones a
    // lookup and a store cost more than the compile. rg crate (macOS,
    // instructions): cold +5.25G -> +1.64G over the tier off, warm
    // 61.36G -> 60.77G; `=64` cold +1.03G, warm 61.17G. Objects identical;
    // `=0` takes every function
    // (docs/history/2026-12-25-rebuild-front.md §2a).
    ("PLIRON_CODECACHE_MIN", "16"),
    // 2026-12-25: the whole-pipeline cache only in optimized builds. At
    // `-O0` keying, storing and replaying a function cost more than its
    // few steps: ripgrep's dev build cold 263.3G -> 191.1G (stock 143.2G),
    // warm 117.4G -> 117.9G (the CGU tier does the warm work), cache
    // 215 -> 60 MB (docs/history/2026-12-25-cgu-tier-g.md §6). Objects
    // identical. `=1` every build, `=0` off.
    ("PLIRON_PIPECACHE", "opt"),
    // 2026-12-25 (`docs/history/2026-12-25-image-nfold.md`): the inliner's
    // lean walks count no load or store of a non-escaping slot of at most
    // 16 bytes (an `io::Result<usize>`, an `Option<ptr>`: CLIF promotes
    // them), nor the geps that only address them. image exact 1.0259x ->
    // 0.9918x, held-out html -0.80%, json -0.87%, blind-sig -0.42%,
    // protobuf +0.27%, ripgrep Linux exact -1.9% (macOS +0.65% is
    // placement: -0.045% at phases 36/24/12). A size purchase: ctime SIZ
    // 1.063x -> 1.095x. `=0` off; `PLIRON_INLINE_SMALLSLOT_LEAF=1` the
    // narrower form (SIZ 1.078x).
    ("PLIRON_INLINE_SMALLSLOT", "16"),
    // 2026-12-25 (`docs/history/2026-12-25-crc32-pmull.md`): the early
    // `unroll` round takes up to 32 loops a function on aarch64 (was 8):
    // crc32fast's 16-stream fold loops are the 17th to 24th of
    // `calculate_pmull`. Alone it changes no std corpus function.
    // `PLIRON_UNROLL_LOOPS_A64=8` (or `PLIRON_UNROLL_LOOPS=8`) restores it.
    ("PLIRON_UNROLL_LOOPS_A64", "32"),
    // 2026-12-25 (`docs/history/2026-12-25-fdeflate-nbits.md`): load PRE
    // answers an extending load from the narrow value it tracks (fdeflate's
    // `write_bits` reloaded `self.nbits` every trip for the shift). image
    // exact 0.9760x -> 0.9735x, macOS cycles 1.0226x -> 1.0201x; held-out
    // blake3 -0.068%, the rest within 0.03%; std 9 functions, none worse.
    // `=2` (edge PRE too) is measured mixed; `=0` off.
    ("PLIRON_LOADPRE_EXT", "1"),
    // 2026-12-26 (`docs/history/2026-12-26-x64-place-opt-jmp.md`): charge
    // `freq[b] * COND_INST_COST` in `PLIRON_PLACE_OPT`'s cost closure when a
    // 1- or 2-distinct-successor block misses all successors (matching
    // `layout_cost`). Fixes `PLIRON_PLACE_OPT` undoing loop rotation and
    // keeping backward `jmp`-after-`jcc`. Apples-to-apples x86-64 `oj2` vs
    // `oj0`: `app-8` `ins 1.00014x` (`-6.90M`, 7/8 win, `0.99940x` w/o
    // `hashbrown_100k +0.53%`), `bm 0.94663x` (`-5.34%`); `ext-5` `ins
    // 0.99950x` (`-1.54M`), `br 0.88267x`, `bm 0.82288x`; `all-13` `ins
    // 0.99989x` (`-8.44M`), `br 0.95367x`, `bm 0.89697x` (`-10.30%`); pop 4/4
    // `x2-x1` win (`0.99694x`, `-2.43M`: `zstd -1.30M`, `rayon -590k`,
    // `image -432k`, `arrow -108k`). Off switch: `PLIRON_PLACE_OPT_JMP=0`.
    ("PLIRON_PLACE_OPT_JMP", "2"),
];

// r[impl par.cfg.once]
pub fn config() -> &'static PassConfig {
    static CONFIG: LazyLock<PassConfig> = LazyLock::new(PassConfig::parse);
    &CONFIG
}

impl PassConfig {
    fn parse() -> Self {
        let mut values = FxHashMap::default();
        for (k, v) in std::env::vars_os() {
            if let Some(k) = k.to_str()
                && k.starts_with("PLIRON_")
            {
                values.insert(k.to_string(), v.to_string_lossy().into_owned());
            }
        }
        for k in DEFAULT_ON {
            values.entry(k.to_string()).or_insert_with(|| "1".to_string());
        }
        for &(k, v) in DEFAULT_VALUES {
            values.entry(k.to_string()).or_insert_with(|| v.to_string());
        }
        let pipeline = values.get("PLIRON_PIPELINE").map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        });
        Self { values, pipeline }
    }

    /// `PLIRON_X` unset or `!= "0"` — the default-on pass gate.
    pub fn enabled(&'static self, var: &str) -> bool {
        self.lookup(var).map_or(true, |v| v != "0")
    }

    /// `PLIRON_X` present at all — presence-flag debug knobs.
    pub fn set(&'static self, var: &str) -> bool {
        self.lookup(var).is_some()
    }

    /// `PLIRON_X == v` — opt-in gates (`=1` and model selects).
    pub fn is(&'static self, var: &str, v: &str) -> bool {
        self.lookup(var) == Some(v)
    }

    pub fn get(&'static self, var: &str) -> Option<&'static str> {
        self.lookup(var)
    }

    /// `var`'s value, recorded in the open read windows. Knobs are read
    /// inside per-instruction loops (2026-12-23 census: 18.5G of
    /// polars_core's compile went to these lookups, three string hashes
    /// each), so a per-thread table remembers the last lookups by the
    /// address and length of `var`, checked against its text, with the
    /// interned read id. The answer and the recorded pair are the same as
    /// the map's: only the cost changes.
    #[inline]
    fn lookup(&'static self, var: &str) -> Option<&'static str> {
        let p = var.as_ptr() as usize;
        let l = var.len();
        let h = ((p >> 3) ^ (p >> 12) ^ l) & (HOT_N - 1);
        let hit = HOT.with(|c| {
            let mut c = c.borrow_mut();
            match &mut c[h] {
                Some(e) if e.ptr == p && e.len == l && same_bytes(e.key.as_bytes(), var.as_bytes()) => {
                    record_hot(e);
                    Some(e.val)
                }
                _ => None,
            }
        });
        if let Some(v) = hit {
            return v;
        }
        let (key, val) = match self.values.get_key_value(var) {
            Some((k, v)) => (k.as_str(), Some(v.as_str())),
            None => (absent_name(var), None),
        };
        let mut e = Hot { ptr: p, len: l, key, val, skip: unrecorded(key), id: u32::MAX, win: 0 };
        record_hot(&mut e);
        HOT.with(|c| c.borrow_mut()[h] = Some(e));
        val
    }

    /// One-line summary for `PLIRON_STATS` headers: explicit pipeline or
    /// the default, plus every gate forced off.
    pub fn describe(&self) -> String {
        let mut off: Vec<&str> = self
            .values
            .iter()
            .filter(|(_, v)| v.as_str() == "0")
            .map(|(k, _)| k.as_str())
            .collect();
        off.sort();
        match &self.pipeline {
            Some(p) => format!("custom [{}], off: {}", p.join(","), off.join(",")),
            None => format!("default, off: {}", off.join(",")),
        }
    }
}

/// `a == b` for two slices of one length, compared a word at a time
/// inline: knob names are 10 to 40 bytes, and the `memcmp` call the slice
/// compare makes was a sixth of every remembered lookup.
#[inline]
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    let n = a.len();
    if n != b.len() {
        return false;
    }
    if n < 8 {
        return a == b;
    }
    let w = |s: &[u8], i: usize| u64::from_ne_bytes(s[i..i + 8].try_into().unwrap());
    let mut i = 0;
    while i + 8 <= n {
        if w(a, i) != w(b, i) {
            return false;
        }
        i += 8;
    }
    // The last, partial word: the final eight bytes, overlapping the
    // previous word.
    i == n || w(a, n - 8) == w(b, n - 8)
}

/// One remembered `config()` lookup (`PassConfig::lookup`).
#[derive(Clone, Copy)]
struct Hot {
    /// Address and length of the `var` the caller passed.
    ptr: usize,
    len: usize,
    /// The knob's name, to check a hit against.
    key: &'static str,
    val: Option<&'static str>,
    /// A cache-machinery knob `record` never records.
    skip: bool,
    /// `read_id(key, val)`, `u32::MAX` until the first armed read.
    id: u32,
    /// The read window (`window_id`) this entry last set its bit in, 0
    /// for none. Window ids are unique in the process and a frame's bits
    /// are only ever added to while it is open, so while that window is
    /// still the innermost one the bit is already there.
    win: u64,
}

const HOT_N: usize = 256;

thread_local! {
    static HOT: std::cell::RefCell<[Option<Hot>; HOT_N]> =
        const { std::cell::RefCell::new([None; HOT_N]) };
}

/// A `'static` copy of an unset knob's name, one per name for the process.
fn absent_name(var: &str) -> &'static str {
    static NAMES: std::sync::LazyLock<std::sync::Mutex<rustc_hash::FxHashSet<&'static str>>> =
        std::sync::LazyLock::new(Default::default);
    let mut g = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    match g.get(var) {
        Some(&k) => k,
        None => {
            let k = leak(var);
            g.insert(k);
            k
        }
    }
}

/// `record` for a remembered lookup: the same pair lands in the same
/// windows, without hashing the name.
#[inline]
fn record_hot(e: &mut Hot) {
    if e.skip {
        return;
    }
    // A window is open exactly when `window_id()` is non-zero (the same
    // test `EnvMemo` makes; `ARMED` and `WIN_IDS` move together).
    let w = window_id();
    if w == 0 {
        return;
    }
    if mcprof() {
        record(e.key, e.val);
        return;
    }
    if e.win == w {
        return;
    }
    e.win = w;
    if e.id == u32::MAX {
        e.id = read_id(e.key, e.val);
    }
    let id = e.id as usize;
    READS.with(|r| {
        if let Some(m) = r.borrow_mut().last_mut() {
            let w = id / 64;
            if m.len() <= w {
                m.resize(w + 1, 0);
            }
            m[w] |= 1 << (id % 64);
        }
    });
}

/// Cache-machinery knobs (inputs to the cache itself) and reporting knobs
/// that only write a trace: never recorded. `PLIRON_TRACE_FILE` was
/// recorded until 2026-12-25, so two builds with different trace paths (or
/// one with a trace and one without) never shared a pipe entry, and a
/// traced rebuild measured a cold pipeline
/// (`docs/history/2026-12-25-rg-smallfn-attrib.md`). Its readers only
/// write the trace and decide whether to read the step clock.
fn unrecorded(k: &str) -> bool {
    matches!(
        k,
        "PLIRON_STEPCACHE"
            | "PLIRON_STEPCACHE_MB"
            | "PLIRON_PIPECACHE"
            | "PLIRON_PIPECACHE_SLRANK"
            | "PLIRON_PIPECACHE_LABRANK"
            | "PLIRON_CACHE_KEYDBG"
            | "PLIRON_CACHE_DBGFN"
            | "PLIRON_CACHE_DIR"
            | "PLIRON_CACHE_LOG"
            | "PLIRON_CODECACHE"
            | "PLIRON_CODECACHE_CHECK"
            | "PLIRON_CODECACHE_MIN"
            | "PLIRON_MCPROF"
            | "PLIRON_MCLOGFN"
            | "PLIRON_TRACE_FILE"
    )
}

// Cache read tracking: a cached entry's validity depends only on the
// `PLIRON_*` vars the producing run actually consulted, so flipping a
// var invalidates only entries that read it. `READS` is a stack of
// windows: a read lands in every open frame, so an outer (pipeline-
// level) window accumulates the union of its inner (per-step) windows.
// A read sets one bit in the innermost frame (the id of its interned
// `(var, value)` pair, `read_id`); closing a frame ORs it into the one
// outside it, which is the same union. Reads outside a tracking window
// cost a TLS borrow-check.
thread_local! {
    static READS: std::cell::RefCell<Vec<Vec<u64>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// This thread's view of `READ_IDS`: `var` -> `(value, id)` of the
    /// last pair it interned for `var`.
    static READ_IDS_TL: std::cell::RefCell<rustc_hash::FxHashMap<&'static str, (Option<&'static str>, u32)>> =
        std::cell::RefCell::new(rustc_hash::FxHashMap::default());
    /// Read windows open on THIS thread. A global flag would gate on
    /// other threads' windows: while any worker is inside a pipeline
    /// frame, every `config()` read on every other thread (lowering,
    /// emission) falls out of the no-window fast path and pays a TLS
    /// borrow + frame walk — measured at ~1 s per million reads.
    static ARMED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// True while a read-recording window is open on this thread. Callers
/// memoizing an env-derived value must take the real `config()` path
/// under this so the reads still land in the open windows.
#[inline]
pub fn reads_open() -> bool {
    ARMED.with(|a| a.get() != 0)
}

/// A process-wide memo of a value computed from `PLIRON_*` reads, for
/// `static`s: `static ON: pliron_cfg::EnvMemo<bool> =
/// pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_X", "1"));`
/// then `*ON`. A plain `LazyLock` records its reads only in the window
/// open when it first runs, so a step cache entry made later in the
/// process did not name the knob and a build with it changed hit the
/// entry (`PLIRON_PUNROLL_COUNTED_WASM=0` gave a byte-identical module,
/// 2026-12-21). While a window is open on this thread, `deref` runs the
/// initializer again for its reads alone: the environment is fixed for
/// the process, so it yields the value the memo holds.
/// It does that once per window (`window_id`), so a memo read per
/// instruction stays as cheap as the `LazyLock` it replaces.
pub struct EnvMemo<T> {
    lazy: std::sync::LazyLock<T, fn() -> T>,
    init: fn() -> T,
    /// The read ids the initializer makes, captured on the first window.
    ids: std::sync::OnceLock<Vec<u32>>,
    /// The last window the reads went into (any thread's: a stale value
    /// only marks the ids again).
    seen: AtomicU64,
}

impl<T> EnvMemo<T> {
    pub const fn new(init: fn() -> T) -> Self {
        Self {
            lazy: std::sync::LazyLock::new(init),
            init,
            ids: std::sync::OnceLock::new(),
            seen: AtomicU64::new(0),
        }
    }
}

impl<T> std::ops::Deref for EnvMemo<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // One thread-local read: a window is open exactly when `ARMED`
        // is non-zero (they are pushed and popped together, ids start at
        // 1), so `window_id() != 0` is `reads_open()`.
        let w = window_id();
        if w != 0 && self.seen.load(Ordering::Relaxed) != w {
            // The initializer's reads, once, in a frame of their own;
            // then each window gets their ids. A read lands in every
            // open frame, so the frames around `w` have it too.
            let ids = self.ids.get_or_init(|| {
                reads_begin();
                let _ = (self.init)();
                reads_take_ids()
            });
            mark_ids(ids);
            self.seen.store(w, Ordering::Relaxed);
        }
        &self.lazy
    }
}

/// The innermost read window open on this thread: unique in the process,
/// 0 when none is open.
#[inline]
pub fn window_id() -> u64 {
    CUR_WIN.with(|c| c.get())
}

static NEXT_WIN: AtomicU64 = AtomicU64::new(1);

fn win_pop() {
    let top = WIN_IDS.with(|w| {
        let mut w = w.borrow_mut();
        w.pop();
        w.last().copied().unwrap_or(0)
    });
    CUR_WIN.with(|c| c.set(top));
}
thread_local! {
    static WIN_IDS: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    /// `WIN_IDS`' top (0 when empty), kept beside it: `EnvMemo` reads it
    /// on every deref, and a `RefCell<Vec>` borrow there cost 2.6G of
    /// polars_core's compile.
    static CUR_WIN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Every `(var, value)` pair recorded in this process, by id. The
/// strings are leaked: there are a few hundred knobs.
struct ReadIds {
    /// `var` -> its values seen so far, with their ids.
    by_key: rustc_hash::FxHashMap<&'static str, Vec<(Option<&'static str>, u32)>>,
    pairs: Vec<(&'static str, Option<&'static str>)>,
}

static READ_IDS: std::sync::LazyLock<std::sync::RwLock<ReadIds>> = std::sync::LazyLock::new(|| {
    std::sync::RwLock::new(ReadIds { by_key: Default::default(), pairs: Vec::new() })
});

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

/// The id of `(k, v)`, interned on first sight.
fn read_id(k: &str, v: Option<&str>) -> u32 {
    let hit = READ_IDS_TL.with(|m| match m.borrow().get(k) {
        Some(&(cv, id)) if cv == v => Some(id),
        _ => None,
    });
    if let Some(id) = hit {
        return id;
    }
    let (kk, id, vv) = {
        let mut g = READ_IDS.write().unwrap_or_else(|e| e.into_inner());
        let g = &mut *g;
        let (kk, vals) = match g.by_key.get_key_value(k) {
            Some((&kk, vals)) => (kk, vals.clone()),
            None => (leak(k), Vec::new()),
        };
        match vals.iter().find(|(b, _)| *b == v) {
            Some(&(vv, id)) => (kk, id, vv),
            None => {
                let vv = v.map(leak);
                let id = g.pairs.len() as u32;
                g.pairs.push((kk, vv));
                g.by_key.entry(kk).or_default().push((vv, id));
                (kk, id, vv)
            }
        }
    };
    READ_IDS_TL.with(|m| m.borrow_mut().insert(kk, (vv, id)));
    id
}

/// The pairs of a frame's bits, sorted by var.
fn frame_pairs(bits: &[u64]) -> Vec<(&'static str, Option<&'static str>)> {
    let g = READ_IDS.read().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (w, &word) in bits.iter().enumerate() {
        let mut x = word;
        while x != 0 {
            let b = x.trailing_zeros() as usize;
            x &= x - 1;
            out.push(g.pairs[w * 64 + b]);
        }
    }
    out.sort_unstable();
    out
}

/// A closed frame's reads: the sorted `(var, value)` pairs and a number
/// that is equal for equal pair lists within this process (`ReadSet::id`).
/// Equal frames share one `Arc`, so a cache that stores many functions
/// with the same reads keys its per-set work (digest, file) on `id`.
#[derive(Clone)]
pub struct ReadSet {
    pub id: u64,
    pub pairs: std::sync::Arc<[(&'static str, Option<&'static str>)]>,
}

static READ_SETS: std::sync::LazyLock<std::sync::Mutex<rustc_hash::FxHashMap<Vec<u64>, ReadSet>>> =
    std::sync::LazyLock::new(Default::default);

fn read_set_of(mut bits: Vec<u64>) -> ReadSet {
    while bits.last() == Some(&0) {
        bits.pop();
    }
    let mut g = READ_SETS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = g.get(&bits) {
        return r.clone();
    }
    let r = ReadSet { id: g.len() as u64, pairs: frame_pairs(&bits).into() };
    g.insert(bits, r.clone());
    r
}

/// Open a read-recording frame. Always succeeds — frames nest, and each
/// frame sees only the reads that happen inside it.
pub fn reads_begin() -> bool {
    ARMED.with(|a| a.set(a.get() + 1));
    let id = NEXT_WIN.fetch_add(1, Ordering::Relaxed);
    WIN_IDS.with(|w| w.borrow_mut().push(id));
    CUR_WIN.with(|c| c.set(id));
    READS.with(|r| {
        r.borrow_mut().push(Vec::new());
        true
    })
}

/// Close the innermost frame and return its `(var, value)` pairs,
/// sorted so equal read-sets compare equal.
pub fn reads_take() -> std::collections::BTreeMap<String, Option<String>> {
    reads_take_set()
        .pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
        .collect()
}

/// Close the innermost frame and return the ids of its reads, without
/// adding them to the frame outside it (`EnvMemo` marks them itself).
fn reads_take_ids() -> Vec<u32> {
    let m = READS.with(|r| r.borrow_mut().pop());
    if m.is_some() {
        ARMED.with(|a| a.set(a.get() - 1));
        win_pop();
    }
    let mut out = Vec::new();
    for (w, &word) in m.unwrap_or_default().iter().enumerate() {
        let mut x = word;
        while x != 0 {
            out.push((w * 64) as u32 + x.trailing_zeros());
            x &= x - 1;
        }
    }
    out
}

/// Record the reads `ids` in the innermost open frame.
fn mark_ids(ids: &[u32]) {
    READS.with(|r| {
        if let Some(m) = r.borrow_mut().last_mut() {
            for &id in ids {
                let w = id as usize / 64;
                if m.len() <= w {
                    m.resize(w + 1, 0);
                }
                m[w] |= 1 << (id % 64);
            }
        }
    });
}

/// [`reads_take`] as an interned [`ReadSet`]: no strings are built.
pub fn reads_take_set() -> ReadSet {
    if mcprof() {
        // Merge this thread's per-key counts — a window close is the
        // natural batch point, so the global map sees one lock per
        // window instead of one per recorded read.
        KEY_COUNTS.with(|m| {
            let mut m = m.borrow_mut();
            if !m.is_empty() {
                let mut g = RECORD_KEYS.lock().unwrap_or_else(|e| e.into_inner());
                for (k, n) in m.drain() {
                    *g.entry(k).or_default() += n;
                }
            }
        });
    }
    let m = READS.with(|r| {
        let mut r = r.borrow_mut();
        let m = r.pop();
        // The frame outside sees every read of this one.
        if let (Some(m), Some(outer)) = (&m, r.last_mut()) {
            if outer.len() < m.len() {
                outer.resize(m.len(), 0);
            }
            for (o, w) in outer.iter_mut().zip(m) {
                *o |= *w;
            }
        }
        m
    });
    if m.is_some() {
        ARMED.with(|a| a.set(a.get() - 1));
        win_pop();
    }
    read_set_of(m.unwrap_or_default())
}

pub static RECORD_COUNT: AtomicU64 = AtomicU64::new(0);
static RECORD_KEYS: std::sync::LazyLock<
    std::sync::Mutex<rustc_hash::FxHashMap<String, u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(rustc_hash::FxHashMap::default()));
thread_local! {
    static KEY_COUNTS: std::cell::RefCell<rustc_hash::FxHashMap<String, u64>> =
        Default::default();
}
// std::env, not `config()` — the recorder must not re-enter `config()`.
fn mcprof() -> bool {
    static PROF: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("PLIRON_MCPROF").is_some());
    *PROF
}

fn record(k: &str, v: Option<&str>) {
    // Cache-machinery knobs are inputs to the cache itself, not to the
    // computation — recording them would tie variants to the cache dir
    // or profiling flags rather than to the work performed.
    if unrecorded(k) {
        return;
    }
    if ARMED.with(|a| a.get() == 0) {
        return;
    }
    if mcprof() {
        RECORD_COUNT.fetch_add(1, Ordering::Relaxed);
        KEY_COUNTS.with(|m| *m.borrow_mut().entry(k.to_string()).or_default() += 1);
    }
    let id = read_id(k, v) as usize;
    READS.with(|r| {
        if let Some(m) = r.borrow_mut().last_mut() {
            let w = id / 64;
            if m.len() <= w {
                m.resize(w + 1, 0);
            }
            m[w] |= 1 << (id % 64);
        }
    });
}

/// Record `k = v` in the open read windows for a value that is not an
/// environment variable of its own (the step cache's fingerprint of the
/// knobs vendored Cranelift reads). Whoever checks the recorded reads
/// must know `k`.
pub fn record_value(k: &str, v: Option<&str>) {
    record(k, v);
}

/// `var == v` in the live environment, not the process snapshot
/// `config()` holds, recorded in the open read windows: for a knob a test
/// sets and clears with `std::env::set_var` between runs.
pub fn env_live_is(var: &str, v: &str) -> bool {
    let cur = std::env::var(var).ok();
    record(var, cur.as_deref());
    cur.as_deref() == Some(v)
}

/// PLIRON_MCPROF: top recorded keys (debug only).
pub fn record_keys_top() -> Vec<(String, u64)> {
    let mut v: Vec<_> = RECORD_KEYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(k, n)| (k.clone(), *n))
        .collect();
    v.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    v
}

/// `PLIRON_<PASS>=0` disables a pass at runtime (default on).
// r[impl par.cfg.accessors]
pub fn pass_enabled(var: &str) -> bool {
    config().enabled(var)
}

/// Whether any tracing subscriber is live. The `tracing` macros pay a
/// `get_default` TLS access + callsite-registry interest check per
/// invocation even with no dispatcher installed — measured at ~4% of
/// codegen samples under `finish_module`. Guarding per-fn/per-step span
/// construction with this is one relaxed atomic load. `tracing_on()` is
/// true once the backend's `tracing_init` installs its subscriber, or
/// when any caller (e.g. a test harness) installed a dispatcher itself.
static TRACING_ON: AtomicBool = AtomicBool::new(false);

/// Mark that a subscriber was installed. Called from the backend's
/// `tracing_init`; test harnesses that call `fmt::init()`/`set_default`
/// are caught by the `has_been_set` arm below.
pub fn mark_tracing_on() {
    TRACING_ON.store(true, Ordering::Relaxed);
}

#[inline]
pub fn tracing_on() -> bool {
    TRACING_ON.load(Ordering::Relaxed) || tracing::dispatcher::has_been_set()
}

/// `run_step`'s per-step `Instant::now()`s are only observable through
/// `pliron::timing` logs or `PLIRON_TRACE_FILE` lines — harnesses that
/// consume `Stats::timing` directly (clif-check bench) mark this.
static STEP_TIMING: AtomicBool = AtomicBool::new(false);

pub fn mark_step_timing() {
    STEP_TIMING.store(true, Ordering::Relaxed);
}

/// Measurement-only: CPU time consumed by the calling thread itself.
/// Unlike wall-clock `Instant`, descheduling under machine load does not
/// count, so per-pass numbers stay meaningful on a busy host. Returns
/// `None` where a thread CPU clock is unavailable.
pub fn thread_cpu_time() -> Option<std::time::Duration> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        unsafe extern "C" {
            fn clock_gettime(clk: i32, ts: *mut [i64; 2]) -> i32;
        }
        #[cfg(target_os = "macos")]
        const CLOCK_THREAD_CPUTIME_ID: i32 = 16;
        #[cfg(target_os = "linux")]
        const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
        let mut ts = [0i64; 2];
        if unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0
            && ts[0] >= 0
            && ts[1] >= 0
            && ts[1] < 1_000_000_000
        {
            return Some(std::time::Duration::new(ts[0] as u64, ts[1] as u32));
        }
    }
    None
}

/// Whether per-step thread-CPU reads are requested (`PLIRON_TIMING_CPU`).
/// This is reporting-only and independent from `PLIRON_TIMING`'s wall
/// clock; when both are set the CPU value is the one accumulated.
#[inline]
pub fn step_cpu_timing_on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| env_set("PLIRON_TIMING_CPU"));
    *ON
}

/// Whether per-step wall-clock reads are worth paying. Off in a plain
/// rustc compile (no subscriber path can print `pliron::timing` and no
/// trace file is open): ~2 clock reads per step per function saved.
#[inline]
pub fn step_timing_on() -> bool {
    static DERIVED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        env_get("PLIRON_TRACE_FILE").is_some()
            || (tracing_on()
                && tracing::enabled!(target: "pliron::timing", tracing::Level::INFO))
    });
    STEP_TIMING.load(Ordering::Relaxed) || *DERIVED
}

/// `PLIRON_<X>` present — presence-flag debug knobs.
pub fn env_set(var: &str) -> bool {
    config().set(var)
}

/// `PLIRON_<X> == v` — opt-in gates.
pub fn env_is(var: &str, v: &str) -> bool {
    config().is(var, v)
}

/// `PLIRON_UNSAFE_<X> == "1"` — opt in to a deliberately unsound or
/// unguarded behavior for bisection/measurement. Correctness guards are
/// unconditional in pass code; this is the only sanctioned bypass. These
/// names are never in `DEFAULT_ON`, and tools that build `PLIRON_*=0`
/// matrices must exclude the prefix by construction.
// r[impl par.cfg.unsafe]
pub fn unsafe_enabled(var: &str) -> bool {
    debug_assert!(var.starts_with("PLIRON_UNSAFE_"));
    env_is(var, "1")
}

/// `PLIRON_<X>` raw value.
pub fn env_get(var: &str) -> Option<&'static str> {
    config().get(var)
}

/// A profile-use knob's value: what the environment says, else `bundle`
/// when a profile is in use (`PLIRON_PGO_USE`) and the bundle is not
/// switched off (`PLIRON_PGO_BUNDLE=0`). The bundle is the set of
/// consumers that measurably pay on the held-out programs
/// (docs/pgo.md): hot-call-site inlining, hot callees copied across
/// codegen units, small inline copies at hot sites, measured block
/// placement.
pub fn pgo_knob(var: &str, bundle: &'static str) -> Option<&'static str> {
    env_get(var).or_else(|| {
        (env_get("PLIRON_PGO_USE").is_some() && !env_is("PLIRON_PGO_BUNDLE", "0")).then_some(bundle)
    })
}

/// `PLIRON_TRACE_FILE=<path>`: append one timing line per pipeline step (and per
/// `*pipeline*`/`*compile*` CGU summary) the moment it is measured, so a
/// watcher can read live progress instead of waiting for the process to
/// exit. Line: `trace <pid> <step> <ms> <name>`.
pub fn trace(step: &str, ms: f64, name: &str) {
    let Some(path) = env_get("PLIRON_TRACE_FILE") else {
        return;
    };
    use std::io::Write;
    let line = format!("trace {} {step} {ms:.3} {name}\n", std::process::id());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// `PLIRON_TRACE_FILE=<path>`: append `mark <pid> <t_ms> <label>` — a
/// wall-clock point event (ms since process start), for reconstructing
/// pipeline timelines that `trace`'s durations can't express.
/// The process's current physical footprint in MiB (macOS; 0 elsewhere).
pub fn footprint_mib() -> u64 {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
        }
        // rusage_info_v0: 16-byte uuid, then u64s; phys_footprint is the
        // eighth (user, system, pkg_idle, interrupt, pageins, wired,
        // resident, phys_footprint, ...).
        let mut buf = [0u64; 2 + 11];
        // SAFETY: a buffer as large as rusage_info_v0, flavor 0 (V0).
        if unsafe { proc_pid_rusage(std::process::id() as i32, 0, buf.as_mut_ptr()) } == 0 {
            return buf[2 + 7] >> 20;
        }
    }
    0
}

/// The process's lifetime peak physical footprint in MiB (macOS; 0 elsewhere).
pub fn peak_footprint_mib() -> u64 {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
        }
        // rusage_info_v4: 16-byte uuid, then 35 u64s;
        // ri_lifetime_max_phys_footprint is the 29th u64 (index 2 + 28).
        let mut buf = [0u64; 2 + 35];
        // SAFETY: buffer matches rusage_info_v4, flavor 4 (RUSAGE_INFO_V4).
        if unsafe { proc_pid_rusage(std::process::id() as i32, 4, buf.as_mut_ptr()) } == 0 {
            return buf[2 + 28] >> 20;
        }
    }
    0
}

pub fn mark(label: &str) {
    let Some(path) = env_get("PLIRON_TRACE_FILE") else {
        return;
    };
    use std::io::Write;
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let t = T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1e3;
    // `PLIRON_MEM_MARK=1`: the process's current and peak memory footprint too.
    let line = if env_set("PLIRON_MEM_MARK") {
        format!(
            "mark {} {t:.3} {label} mem={}MiB peak={}MiB\n",
            std::process::id(),
            footprint_mib(),
            peak_footprint_mib()
        )
    } else {
        format!("mark {} {t:.3} {label}\n", std::process::id())
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// `PLIRON_REMARKS=<path>`: optimization remarks, one tab-separated line
/// per decision *not* to optimize (`<pass>\t<function>\t<what>\t<why>`),
/// appended to `<path>.<pid>`. Unlike the `PLIRON_TRACE` debug lines these
/// have one fixed shape, cost nothing when the knob is unset, and are
/// meant to be joined with a profile: `harness/remarks.py` answers "why
/// is this call still a call" / "why did this loop not vectorize" for the
/// functions a profile names (after relax's `remarks <fn>`).
pub fn remarks_on() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| env_get("PLIRON_REMARKS").is_some());
    *ON
}

/// Record one remark (see [`remarks_on`]; callers check it first so the
/// arguments are not formatted when off). `what` names the subject (a
/// callee, a loop header), `why` the reason with its numbers.
pub fn remark(pass: &str, func: &str, what: &dyn std::fmt::Display, why: &dyn std::fmt::Display) {
    use std::io::Write;
    static SINK: std::sync::LazyLock<Option<std::sync::Mutex<std::io::LineWriter<std::fs::File>>>> =
        std::sync::LazyLock::new(|| {
            let path = format!("{}.{}", env_get("PLIRON_REMARKS")?, std::process::id());
            let f = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
            Some(std::sync::Mutex::new(std::io::LineWriter::new(f)))
        });
    if let Some(m) = SINK.as_ref()
        && let Ok(mut w) = m.lock()
    {
        let _ = writeln!(w, "{pass}\t{func}\t{what}\t{why}");
    }
}

/// `remark!(pass, func, what; "why {}", args)`: a remark when
/// `PLIRON_REMARKS` is set, nothing otherwise.
#[macro_export]
macro_rules! remark {
    ($pass:expr, $func:expr, $what:expr; $($t:tt)*) => {
        if $crate::remarks_on() {
            $crate::remark($pass, &*$func, &$what, &format_args!($($t)*));
        }
    };
}

/// `PLIRON_OPT_BISECT=N`: allow only the first N optimization-pass
/// applications (across all passes and functions), like LLVM's
/// `-opt-bisect-limit`. Each gate call consumes one unit; with no env var
/// the budget is unlimited. `PLIRON_OPT_BISECT_DEBUG=1` logs each gate.
static BISECT_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn bisect(name: &str) -> bool {
    bisect_in(name, "")
}

// r[impl verify.bisect.unit]
/// [`bisect`] for a unit inside function `func`, which the debug log names
/// (`bisect <n> <pass> run|skip <func>`) so `harness/bisect.py` can say
/// which function the first bad unit touched.
// r[impl par.cfg.bisect]
pub fn bisect_in(name: &str, func: &str) -> bool {
    let Some(limit) = bisect_limit() else {
        return true;
    };
    let n = BISECT_COUNT.fetch_add(1, Ordering::Relaxed);
    let ok = n < limit;
    if env_is("PLIRON_OPT_BISECT_DEBUG", "1")
        && tracing::enabled!(target: "pliron::cfg", tracing::Level::DEBUG)
    {
        let rss = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1).map(|x| x.to_string()))
            .unwrap_or_default();
        tracing::debug!(target: "pliron::cfg", "bisect {} {name} {} {func} rss={}",
            n + 1,
            if ok { "run" } else { "skip" },
            rss
        );
    }
    ok
}

/// The `PLIRON_OPT_BISECT` budget, parsed once. When `Some`, pass
/// applications must run in a deterministic order — the counter numbers
/// each `bisect` call, which is what makes bisection reproducible.
// r[impl par.det.numbering]
pub fn bisect_limit() -> Option<u64> {
    static LIMIT: LazyLock<Option<u64>> =
        LazyLock::new(|| env_get("PLIRON_OPT_BISECT").and_then(|v| v.parse().ok()));
    *LIMIT
}

/// Current bisect position and a way to replay skipped draws. A
/// whole-pipeline cache hit bypasses the per-step `bisect` calls, so it
/// advances the counter by the recorded amount to keep downstream
/// numbering identical to an uncached run.
pub fn bisect_count() -> u64 {
    BISECT_COUNT.load(Ordering::Relaxed)
}

pub fn bisect_skip(n: u64) {
    BISECT_COUNT.fetch_add(n, Ordering::Relaxed);
}

/// Stable 32-bit id of a symbol for `PLIRON_OPT_FNS` ranges: the high
/// half of its 64-bit FNV-1a hash. Unlike the `PLIRON_OPT_BISECT`
/// counter it depends on nothing but the name, so it agrees across
/// threads, CGUs, rustc processes and rebuilds — a whole bootstrap can
/// be bisected by function.
pub fn fn_hash(name: &str) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h >> 32) as u32
}

enum FnSel {
    /// `lo..hi` over `fn_hash` (`hi` exclusive, `u32::MAX + 1` allowed).
    Range(u64, u64),
    /// `~substr`: names containing it.
    Sub(String),
    /// `@file`: exact names, one per line (`#` comments; a leading
    /// `<hash>\t` column, as `PLIRON_OPT_FNS_LOG` writes, is skipped).
    Names(rustc_hash::FxHashSet<String>),
}

fn parse_num(s: &str) -> Option<u64> {
    match s.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16).ok(),
        None => s.parse().ok(),
    }
}

fn parse_fn_sel(spec: &str) -> Option<(bool, FnSel)> {
    let (neg, s) = match spec.strip_prefix('!') {
        Some(r) => (true, r),
        None => (false, spec),
    };
    let sel = if let Some(sub) = s.strip_prefix('~') {
        FnSel::Sub(sub.to_string())
    } else if let Some(path) = s.strip_prefix('@') {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("PLIRON_OPT_FNS=@{path}: {e}"));
        FnSel::Names(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| l.rsplit('\t').next().unwrap_or(l).to_string())
                .collect(),
        )
    } else {
        let (lo, hi) = s.split_once("..")?;
        FnSel::Range(parse_num(lo)?, parse_num(hi)?)
    };
    Some((neg, sel))
}

// r[impl verify.bisect.fn]
/// `PLIRON_OPT_FNS=<sel>`: optimize only the selected functions — the
/// rest keep their unoptimized body through the per-function pliron-IR
/// transforms and skip the CLIF pipeline. Interprocedural rewrites
/// (signature changes, dead-fn sweeps) still see every function, so a
/// mixed build stays consistent. `<sel>` is `lo..hi` over [`fn_hash`]
/// (decimal or 0x hex, `hi` exclusive; `0..0x100000000` is everything),
/// `~substr`, or `@file`; a leading `!` inverts. Unset selects all.
///
/// `PLIRON_OPT_FNS_LOG=<path>` appends `<hash>\t<name>` for every
/// selected function — `harness/fnbisect.py` reads it to name the
/// culprits once the range is narrow.
// r[impl par.cfg.opt-fns]
pub fn fn_opt_selected(name: &str) -> bool {
    static SEL: LazyLock<Option<(bool, FnSel)>> = LazyLock::new(|| {
        // An instrumented build (`PLIRON_PGO`) only has to count: its
        // counters sit on the pre-optimization CFG, so optimizing it buys
        // nothing but a faster profiling run, and costs a third of its
        // build time. `PLIRON_PGO_OPT=1` optimizes it anyway (a long
        // profiling workload).
        let spec = env_get("PLIRON_OPT_FNS").or_else(|| {
            (env_get("PLIRON_PGO").is_some() && !env_is("PLIRON_PGO_OPT", "1")).then_some("0..0")
        })?;
        Some(
            parse_fn_sel(spec)
                .unwrap_or_else(|| panic!("PLIRON_OPT_FNS: bad selector `{spec}`")),
        )
    });
    // Record the read so step-cache variants key on the selector.
    if reads_open() {
        let _ = env_get("PLIRON_OPT_FNS");
    }
    let Some((neg, sel)) = &*SEL else {
        return true;
    };
    let h = fn_hash(name);
    let hit = match sel {
        FnSel::Range(lo, hi) => (*lo..*hi).contains(&(h as u64)),
        FnSel::Sub(s) => name.contains(s.as_str()),
        FnSel::Names(set) => set.contains(name),
    };
    let on = hit != *neg;
    if on && let Some(path) = env_get("PLIRON_OPT_FNS_LOG") {
        use std::io::Write;
        // Every gated pass asks again; log each name once per process.
        static LOGGED: std::sync::Mutex<Option<rustc_hash::FxHashSet<String>>> =
            std::sync::Mutex::new(None);
        if !LOGGED
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .insert(name.to_string())
        {
            return on;
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(format!("{h:08x}\t{name}\n").as_bytes());
        }
    }
    on
}

/// Allocation-site attribution: a thread-local slot naming the work
/// unit currently on the stack (a pipeline step index). A counting
/// global allocator in the embedding binary (clif-check's
/// `PLIRON_ALLOCSTATS`) reads `alloc_site()` on every `alloc` and
/// buckets bytes under it. Site 0 is "outside any marked region".
///
/// The slot is a `const`-initialized `thread_local!`, which on ELF
/// targets lowers to a plain `#[thread_local]` read — no lazy init, no
/// allocation — so it is safe to touch inside `GlobalAlloc::alloc`.
/// `alloc_site()` uses `try_with` and reports 0 rather than panic during
/// thread teardown or TLS init.
use std::cell::Cell;

thread_local! {
    static ALLOC_SITE: Cell<u32> = const { Cell::new(0) };
}

#[inline(always)]
pub fn alloc_site() -> u32 {
    ALLOC_SITE.try_with(|c| c.get()).unwrap_or(0)
}

/// Set the current site, returning the previous one for restore.
#[inline(always)]
pub fn alloc_site_set(v: u32) -> u32 {
    ALLOC_SITE.with(|c| c.replace(v))
}

static ALLOC_SITE_NAMES: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

/// Register a site name, returning its (1-based) site index. Callers
/// memoize the result in a `OnceCell`; the lock is taken once per name
/// per process. Site indices are stable within a process only.
pub fn alloc_site_register(name: &'static str) -> u32 {
    let mut g = ALLOC_SITE_NAMES.lock().unwrap();
    let idx = g.len() as u32 + 1;
    g.push(name);
    idx
}

/// Snapshot of registered site names for the stats dump (index i-1 is
/// site i's name).
pub fn alloc_site_names() -> Vec<&'static str> {
    ALLOC_SITE_NAMES.lock().unwrap().clone()
}

/// Run `f` with `name`'s site index marked, restoring the previous site
/// after. `cell` is the call site's own `static OnceLock<u32>` so the
/// registry lock happens once per site per process.
#[inline(always)]
pub fn alloc_site_wrap<R>(
    cell: &std::sync::OnceLock<u32>,
    name: &'static str,
    f: impl FnOnce() -> R,
) -> R {
    let id = *cell.get_or_init(|| alloc_site_register(name));
    let prev = alloc_site_set(id);
    let r = f();
    alloc_site_set(prev);
    r
}

/// Terse `alloc_site_wrap` call-site form: `pliron_cfg::asite!("name",
/// || work())`. Each expansion gets its own `static OnceLock`, so the
/// registry mutex is taken once per call site per process.
#[macro_export]
macro_rules! asite {
    ($name:literal, $f:expr) => {{
        static S: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        $crate::alloc_site_wrap(&S, $name, $f)
    }};
}

/// RAII form for marking a region that isn't one expression — restores
/// the previous site on drop, so early returns can't leak the marker.
/// `let _g = pliron_cfg::asite_guard!("name");` … `drop(_g)` or scope end.
pub struct AllocSiteGuard(u32);

impl Drop for AllocSiteGuard {
    fn drop(&mut self) {
        alloc_site_set(self.0);
    }
}

pub fn alloc_site_guard(cell: &std::sync::OnceLock<u32>, name: &'static str) -> AllocSiteGuard {
    let id = *cell.get_or_init(|| alloc_site_register(name));
    AllocSiteGuard(alloc_site_set(id))
}

#[macro_export]
macro_rules! asite_guard {
    ($name:literal) => {{
        static S: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        $crate::alloc_site_guard(&S, $name)
    }};
}

#[cfg(test)]
mod fn_sel_tests {
    use super::*;

    #[test]
    fn hash_is_stable() {
        // Pinned: bisect logs from older builds must stay comparable.
        assert_eq!(fn_hash(""), 0xcbf29ce4);
        assert_eq!(fn_hash("main"), fn_hash("main"));
        assert_ne!(fn_hash("main"), fn_hash("mains"));
    }

    #[test]
    fn unsafe_knobs_are_never_defaulted() {
        assert!(!DEFAULT_ON.iter().any(|v| v.starts_with("PLIRON_UNSAFE_")));
        assert!(!DEFAULT_VALUES.iter().any(|(v, _)| v.starts_with("PLIRON_UNSAFE_")));
    }

    // r[verify par.cfg.opt-fns]
    #[test]
    fn selectors_parse() {
        assert!(matches!(parse_fn_sel("0..0x100000000"), Some((false, FnSel::Range(0, 0x1_0000_0000)))));
        assert!(matches!(parse_fn_sel("!~drop"), Some((true, FnSel::Sub(s))) if s == "drop"));
        assert!(parse_fn_sel("12").is_none());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn thread_cpu_time_is_monotonic_and_advances() {
        let t0 = thread_cpu_time().expect("CLOCK_THREAD_CPUTIME_ID available");
        let mut acc = 0u64;
        for i in 0..200_000u64 {
            acc = acc.wrapping_add(std::hint::black_box(i));
        }
        std::hint::black_box(acc);
        let t1 = thread_cpu_time().expect("CLOCK_THREAD_CPUTIME_ID available");
        assert!(t1 >= t0, "thread CPU time went backwards: {t0:?} -> {t1:?}");
        assert!(t1 > t0, "thread CPU time did not advance across busy loop: {t0:?}");
    }
}

#[cfg(test)]
mod same_bytes_tests {
    use super::same_bytes;

    #[test]
    fn same_bytes_is_slice_equality() {
        let names = [
            "", "P", "PLIRON_", "PLIRON_X", "PLIRON_XY", "PLIRON_SROA_FWD", "PLIRON_SROA_FWE",
            "QLIRON_SROA_FWD", "PLIRON_SROA_FRAGCOPY_OUT", "PLIRON_SROA_FRAGCOPY_OUU",
            "PLIRON_SROA_FRAGCOPY_OVT", "PLIRON_INLINE_SPECREF_LEAN",
        ];
        for a in names {
            for b in names {
                assert_eq!(same_bytes(a.as_bytes(), b.as_bytes()), a == b, "{a:?} {b:?}");
            }
            // Every single-byte change at every position.
            let mut m = a.as_bytes().to_vec();
            for i in 0..m.len() {
                m[i] ^= 1;
                assert!(!same_bytes(a.as_bytes(), &m), "{a:?} at {i}");
                m[i] ^= 1;
            }
            assert!(same_bytes(a.as_bytes(), &m));
        }
    }
}
