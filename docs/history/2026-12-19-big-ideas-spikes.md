# 2026-12-19: Big-Ideas Spike Verdicts (`placement.py`, `ctime.py`, `PLIRON_SLP_NOALIAS`, PGO `memcpy`, Linux `MEM`)

Follow-on to [`2026-12-19-big-ideas-opportunity-map.md`](2026-12-19-big-ideas-opportunity-map.md).
Base commit: `01574690`.

## Verdict 1 — Measurement Infra (SHIPPED, low-collision `harness/`)

- **`harness/placement.py`**: added pure-Python phase-paired statistics
  (`paired_stats()`, `fmt_paired()`) comparing `cand[i]` vs `base[i]` at
  identical `PLIRON_PLACE_PHASE=P_i` layouts — paired median `%`,
  deterministic bootstrap 95% CI (2,000 resamples, fixed seed 0), exact
  two-sided sign-flip permutation p-value (`n <= 12`), and approximate
  80%-power MDE (`%`). Existing `verdict()` strings remain unchanged.
  - Synthetic proof: a real `+0.498%` shift inside `±5%` phase noise
    reads **`placement`** under the old `min..max` range check, and
    **`paired +0.498% [+0.481..+0.510] p=0.0078 (n=8, MDE~0.016%)`**
    under the paired test.
  - Mixed noise reads `p=0.9375`; identical data reads `p=1.0000`.
- **`harness/ctime.py`**: added opt-in `--llvm-cache PATH` and
  `--refresh-llvm` keyed by `(schema, name, rustc -vV, args)`.
  - Stores deterministic `llvm_bytes` plus session `s`/`rss`. Reusing
    cached LLVM baselines cuts `ctime.py` wall time by **~45–50%** on
    code-size iteration loops while printing an explicit notice that
    reused wall/RSS came from the saved session. Default (no flag) is
    unchanged.

## Verdict 2 — SLP Vectorizer (`PLIRON_SLP_NOALIAS=1` spike, default-off)

- **Broader SLP thesis (narrowed/killed for general Rust)**:
  - `slp.rs` (5,279 LOC) already handles store-seeded SLP, `xpack`, and
    integer ops.
  - Across **4,350 `std` CLIF functions** (`big-vps`): `shape::SLP`
    already fires on `680 (15.6%)`. Missed integer reduction chains
    (`depth >= 4` in one block) are only **3/4,350 (0.1%)**; heavy
    missed integer dups (`>= 4` mul/bit/minmax) are **55/4,350 (1.3%)**,
    mostly index-scaling multiplies (`median3_rec`).
  - Across **3,047 `corpus-rx`** functions: only **3 (0.1%)** have
    interleaved `>= 4`-store runs; across **1,971 `corpus-ex`**
    functions: **0 (0.0%)**.
- **Concrete real gap found & prototyped (`PLIRON_SLP_NOALIAS=1`)**:
  - `slp::may_overlap` (`pliron-clif-opt/src/slp.rs:3253`) always
    returned `true` for `(Root::V(va), Root::V(vb))` even when `va` and
    `vb` are distinct **function-level `noalias` entry parameters**
    (`na \ scoped_na`).
  - On `core::net::Ipv6Addr::bitand_assign` / `bitor_assign` (`&mut self,
    &rhs`), `clif-check vcode` on `big-vps` confirmed **64 scalar x86-64
    instructions** (`movzbl; movzbl; andl; movb` × 16) instead of 4 SIMD
    instructions (`movdqu; movdqu; pand; movdqu`).
  - Also spotted (not fixed here): `xpack` runs quadratic `iadd`/`iadd`
    cost-bound probes on address-calculation blocks like `Ipv6Addr`.
  - **Spike landed default-off**: added `PLIRON_SLP_NOALIAS=1`
    (`slp::run_with_scoped` / `run_stores_with_scoped`,
    `entry_noalias_disjoint`), excluding `scoped_na`.
  - **Verified**: `cargo test -j 2 -p pliron-clif-opt --lib slp` —
    **10/10 passed** (including `ipv6_bitand_assign_packs_with_entry_noalias`,
    which proves off=`0` packs, on=`16` lanes → `1` `i8x16` store, and
    `scoped_na`=`0` packs).
  - **Recommendation**: flip candidate **only** after full `gate.py` +
    corpus diffcheck + `bench/heldout` / `appbench` check; expected
    upside is targeted (`Ipv6Addr`, `&mut [T; N]` / `&[T; N]` unrolled
    loops), not a broad held-out card mover.

## Verdict 3 — PGO Quality: `memcpy` Size Specialization (HIGH REAL POTENTIAL)

- `docs/history/2026-11-12-pgo-baseline.md:124-136` measured LLVM's
  profile gains on `pulldown-cmark` as:
  1. Profile-guided block placement (`-disable-block-placement`: **+12% cycles**).
  2. `memop-opt` (`-disable-memop-opt`: **+2.2% instructions**).
- Reading `pliron-clif-lower/src/lower.rs:9880-9960` (`small_copy_or_call`):
  - Today's lowering always tests `[16..32]` FIRST, then `<16`, `>=8`,
    `>=4`, `!=0`, regardless of profile — and never specializes hot
    sizes `> 32` bytes.
- **Measured prevalence across 9,368 real pre-pipeline CLIF functions (`big-vps`)**:
  - `std` (`4,350` fns): **308 (7.1%)** with a `small_copy_or_call`
    diamond (`128 / 2.9%` with the full `[0..32]` cascade).
  - `corpus-rx` (`3,047` fns): **396 (13.0%)** (`228 / 7.5%` full cascade).
  - `corpus-ex` (`1,971` fns): **255 (12.9%)** (`119 / 6.0%` full cascade).
- **Recommendation**: **Top compiler-feature build item** for PGO
  parity (`pliron-pgo/pliron 0.974` vs `llvm-pgo/llvm 0.938`): add
  optional value profiling for runtime-size `memcpy`/`memmove`/`memset`
  lengths (parallel to `PLICALL2`) to reorder `[0..32]` tests and peel
  hot `> 32`-byte sizes, plus audit why `PLIRON_PGO_FREQ=1` captures so
  little of LLVM's `+12%` block-placement win on `pulldown-cmark`.

## Verdict 4 — Linux x64 `MEM 1.477x (68)` (STRUCTURAL — closed for dylib-only fixes)

- Cross-checking Round 13 (`2026-12-19-round13-lutcorr-linux-mmap-smallfn.md`)
  numbers across OSes:
  - `syn` peak RSS: macOS `618.9 / 599.3 MiB (1.033x)`; Linux default
    `525.3 / 309.9 MiB (1.695x)`; Linux `dirty_decay_ms:0` `436.8 /
    307.6 MiB (1.420x)`. Our Linux `syn` RSS is **lower** than on macOS;
    stock LLVM is simply **292 MiB smaller** on Linux than macOS.
  - On `regex-syntax` and `regex-automata`, `dirty_decay_ms:0` recovers
    **~75%** of the gap (`1.66x -> 1.19x`, `1.63x -> 1.20x`), and beats
    `dirty_decay_ms:100` on both RSS and wall (`6.13s` vs `6.45s`,
    `16.00s` vs `17.04s`), still at `+9..41%` wall over default `10s` decay.
  - Because `rustc` statically links unprefixed `tikv_jemalloc_sys`
    without exporting `mallctl`, a dylib cannot trigger per-CGU decay.
- **Recommendation**: document `MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0`
  for memory-constrained Linux builds (`earlyoom` containers); do **not**
  chase another `mmap_slab` patch on `Context` (already proven only
  10–15% of retained dirty pages).

## Verdict 5 — Remaining Items

- **`jumpthread.rs` algorithmic**: Round 17 already cut constant factors
  `-4.6..-30.3%` (`CMP v2` macOS `1.012x / 99`). Remaining candidates
  are `users()` (`FxHashMap<Block, FxHashSet<Block>>`), `reach_avoid()`,
  and `region()` (`FxHashSet<Block>` per query instead of generation-stamped
  `SecondaryMap<Block, u32>`). Realistic upside: `~1–2%` total `CMP`.
- **`PLIRON_MEMCACHE`**: already default-off (`dfed24b9`, 2.9–4.0% hit
  rate, higher RSS); `stepcache.rs` is only useful for repeated/CI builds.
- **Wasm `REPART` / `game_asteroids` / Windows card**: unchanged from
  the opportunity map.
