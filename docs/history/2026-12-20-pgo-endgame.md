# 2026-12-20: PGO Endgame Assessment (`pliron+PGO` vs `LLVM+PGO` on macOS, `53ec140e`)

End-to-end verification and interleaved held-out comparison of `pliron+PGO` vs `LLVM+PGO` on macOS (`aarch64-apple-darwin`, `nightly-2026-12-19`, `bench/heldout/run.py --pgo --rounds 15`, `fast` dylib; `SIGHTGLASS_BENCHMARKS=/Users/wow/code/purerust/are-we-fast-yet/sightglass/benchmarks`).

## 1. End-to-End Loop Status & `lutcorr.rs` Overflow Fix

- The PGO generate/run/use loop (`PLIRON_PGO=1` → `pliron-prof merge` → `PLIRON_PGO_USE`) works end-to-end on `nightly-2026-12-19` on macOS. `tools/pliron-prof` and `tools/pliron-prof-rt` build cleanly out of the box.
- **Minimal fix needed for `rust-compression` under `fast`/`dev`:** `brotli-decompressor-4.0.3` panicked in `pliron-ir-opt/src/lutcorr.rs:605` (`max - min + 1` overflows `u64` when `min == 0` and `max == u64::MAX`). Replaced with `let span = max - min; if span == 0 || span >= MAX_N { return None; } let n = span + 1;` plus regression test `full_u64_switch_span_does_not_overflow`. (In `release`, `max - min + 1` wrapped to `0 < 2` and returned `None`, so this was a debug-assertions panic rather than a release miscompile.) With the fix, **8/8** heldout programs build and pass stdout verification on all 4 sides.

## 2. Held-Out PGO-vs-PGO Comparison (macOS, 15 Interleaved Rounds)

### Geomeans

| Config | `pliron / llvm` | `llvm-pgo / llvm` | `pliron-pgo / pliron` | `pliron-pgo / llvm` | **`pliron-pgo / llvm-pgo`** | Build loop (`pliron-pgo` / `llvm-pgo`) |
|---|---:|---:|---:|---:|---:|---:|
| **Default PGO** (7/8*) | `1.011 [1.003,1.021]*` | `0.933 [0.922,0.951]*` | `0.999 [0.981,1.004]` | `1.010 [0.995,1.015]` | **`1.082 [1.058,1.089]*`** | `63 s / 47 s` (`2.91×` plain LLVM) |
| **`TWOPHASE=1 MEMOP=1`** (8/8) | `1.012 [1.002,1.023]*` | `0.935 [0.927,0.954]*` | **`0.981 [0.974,0.994]*`** | **`0.992 [0.986,1.008]`** | **`1.061 [1.044,1.073]*`** | `70 s / 54 s` (`2.84×` plain LLVM) |

\*In the first 8-app default run, `rust-compression` hit the `lutcorr.rs:605` panic; after fixing it, `rust-compression` ran individually at `pliron/llvm = 1.018`, `pliron-pgo/pliron = 1.005`, `pliron-pgo/llvm-pgo = 1.005` (`llvm-pgo/llvm = 1.018`).

### Per-Program Ratios

| Program | Default `pliron/llvm` | Default `pgo/pliron` | Default `llvm-pgo/pliron` | `TP+MEM` `pgo/pliron` | `TP+MEM` `llvm-pgo/pliron` |
|---|---:|---:|---:|---:|---:|
| `blake3-scalar` | `1.044*` | `0.996` | `0.929*` | `0.993` | `0.933*` |
| `blind-sig` | `0.980*` | `1.066*` | `1.121*` | `1.053*` | `1.124*` |
| `pulldown-cmark` | `1.052*` | `0.909*` | `0.798*` | `0.920*` | `0.804*` |
| `regex` | `1.030` | **`1.090*`** | `0.926*` | **`0.958`** | `0.876*` |
| `rust-compression` | `1.018*` | `1.005` | `1.000` | `1.008` | `0.975` |
| `rust-html-rewriter` | `1.068*` | `0.976*` | `0.801*` | `0.971*` | `0.818*` |
| `rust-json` | `0.992` | `0.969*` | `0.975*` | `0.970*` | `0.932*` |
| `rust-protobuf` | `0.919*` | `0.999` | `0.952*` | `0.978*` | `0.971*` |

Key takeaways:
- Without PGO, `pliron` is essentially at parity with plain LLVM on macOS (`1.011–1.012×`).
- With **default** PGO, `llvm-pgo` gains **`−6.7%`** while `pliron-pgo` is **flat (`−0.1%`)**, opening a **`1.082×` (`+8.2%`)** gap against `llvm-pgo`.
- Enabling the already-landed opt-ins **`PLIRON_PGO_INLINE_TWOPHASE=1` + `PLIRON_PGO_MEMOP=1`** turns `pliron-pgo` from flat (`0.999×`) into **`0.981×` (`−1.9%` vs plain `pliron`, `0.992×` vs plain LLVM)** and cuts the `llvm-pgo` gap by **`2.1` points** (`1.082× → 1.061×`). The largest single flip is **`regex`** (`1.090× → 0.958×`, a **`13.2-point` swing**).
- Both compilers regress on `blind-sig` with PGO (`pliron-pgo` `+5.3%`, `llvm-pgo` `+12.4%`).

## 3. Block-Layout / Profile-Quality Gaps (`harness/layout_score.py`, Default PGO)

| Program | Fns | Block execs | Transfers/block | Floor | Taken jumps (backward = unrotated) | Taken branches (backward) | Top hotspot (`excess` transfers) |
|---|---:|---:|---:|---:|---:|---:|---|
| `pulldown-cmark` | 124 | `285.50M` | **`0.499`** | **`0.005`** | `65.44M` (`65.16M`) | `76.97M` (`10.25M`) | `scan_containers` (`129.0M` excess: `64.5M` backjumps) |
| `rust-json` | 76 | `15.38M` | **`0.468`** | **`0.034`** | `5.96M` (`5.83M`) | `1.24M` (`0.68M`) | `Post::serialize` (`5.44M`, `5.42M` backjumps); `parse_whitespace` (`598k`) |
| `blake3-scalar` | 16 | `0.24M` | `0.467` | `0.091` | `0.08M` (`0.08M`) | `0.03M` (`0.00M`) | `compress_subtree_wide` (`60k`, `57k` backjumps) |
| `rust-protobuf` | 46 | `14.34M` | **`0.508`** | `0.253` | `2.03M` (`1.55M`) | `5.26M` (`1.88M`) | `message::encode` (`1.34M`), `string::encode_repeated` (`970k`) |
| `rust-html-rewriter` | 363 | `9.02M` | `0.418` | `0.218` | `0.89M` (`0.47M`) | `2.88M` (`0.84M`) | `utf8_valid_up_to` (`311k`), `SpecFromIterNested` (`170k`) |
| `rust-compression` | 231 | `0.28M` | `0.443` | `0.137` | `0.02M` (`0.01M`) | `0.10M` (`0.06M`) | `FindMatchLengthWithLimit` (`58k`) |
| `regex` | 426 | `5.06M` | `0.376` | `0.268` | `0.32M` (`0.27M`) | `1.58M` (`0.30M`) | `dfa::push_inst_ptr` (`217k`), `_add_char_class` (`116k` backjumps) |
| `blind-sig` | 222 | `1.93M` | `0.321` | `0.256` | `0.05M` (`0.03M`) | `0.57M` (`0.10M`) | `SmallVec::extend` (`33k`), `SmallVec::resize` (`25k`) |

## 4. Highest-Leverage Remaining PGO Gaps

1. **Unrotated hot loops dominate layout excess:** `pulldown-cmark` (`scan_containers`: **`64.5M` unrotated backward unconditional jumps**, `0.499` vs `0.005` floor) and `rust-json` (`Post::serialize`: `5.42M` unrotated backjumps, `0.468` vs `0.034` floor) together account for the vast majority of layout waste across the suite.
2. **Flip `PLIRON_PGO_INLINE_TWOPHASE=1` + `PLIRON_PGO_MEMOP=1` (DONE — flipped into `DEFAULT_ON` on 2026-12-20):** Already measured on x64 (`−2.34%` exact `Ir` geomean) and confirmed on macOS (`pliron-pgo/pliron 0.999 → 0.981*`, `pliron-pgo/llvm 1.010 → 0.992`, `pliron-pgo/llvm-pgo 1.082* → 1.061*`, fixing `regex`'s `+9.0%` regression to `−4.2%`). Documented build-loop tradeoff: ~`+7 s` across the 8-app held-out loop (`70 s` vs `54 s` for `llvm-pgo`, `2.84×` plain LLVM; non-PGO builds are byte-identical). Off switches: `PLIRON_PGO_INLINE_TWOPHASE=0`, `PLIRON_PGO_MEMOP=0`.
3. **Largest remaining `pliron-pgo` vs `llvm-pgo` gaps after `TP+MEM`:**
   - **`rust-html-rewriter`:** `0.971×` vs `0.818×` (**`18.7%` gap** vs `llvm-pgo`) — `utf8_valid_up_to` and `SpecFromIterNested`.
   - **`pulldown-cmark`:** `0.920×` vs `0.804×` (**`14.4%` gap** vs `llvm-pgo`) — `scan_containers` unrotated loop.
   - **`regex`:** `0.958×` vs `0.876×` (**`9.4%` gap** vs `llvm-pgo`).
   - **`blake3-scalar`:** `0.993×` vs `0.933×` (**`6.4%` gap** vs `llvm-pgo`).

## 5. Follow-Up: PGO Block Placement & Loop Rotation Attribution (`placement.rs`)

### Key findings
1. **Unpinned `layout_score` illusion:** The `285.5M`-block / `64.5M`-backjump `scan_containers` score above came from `placement::analyze`'s unpinned `1e-4` exit-probability floor (already noted in `2026-11-12-pgo-baseline.md`). With `PLIRON_PLACE_PIN=1`, `pulldown-cmark` drops to **`26.37M` blocks (`0.537` vs `0.219` floor, `1.83M` backjumps)**, and the real top excess functions are `Parser::next` (`1.59M`), `FirstPass::parse_line::{closure#0}` (`1.21M`), and `FirstPass::parse_block` (`1.14M`).
2. **2×2×2 ablation (`ROT`, `PIN`, `IMPUTE`) on macOS (11 interleaved rounds + retired insns):**
   - `pulldown-cmark`: `none` `3.39 ms` (`62.58M` ins, `19.30M` cyc) → **`rot+pin` `3.23 ms` (`0.9542×`, `61.62M` ins `-1.53%`, `18.33M` cyc `-5.02%`)**.
   - `rust-html-rewriter`: `none` `4.79 ms` (`110.85M` ins, `23.42M` cyc) → **`rot+pin` `4.73 ms` (`0.9869×`, `108.02M` ins `-2.55%`, `22.87M` cyc `-2.32%`)**.
   - `PLIRON_PLACE_IMPUTE=1` **regressed** `rust-html-rewriter` (`+2.50M` ins / `+517k` cyc on top of `rot+pin`) — left opt-in.
3. **Cold-head rotation bug in `PLIRON_PLACE_ROT`:** `PLIRON_PLACE_ROT=1` was rotating dead interior arms (`b4` `count=0`, then `b12` `freq~1e-9`) ahead of loop header `b2` (`count=56,698`) in `scan_containers`. Guarding `if empty[rot[0]] || (has_counts && freq[rot[0]] < 0.5 * freq[h]) { continue; }` restored `[0, 1, 2, 3, 35, 4, ...]`.
4. **Shipped on `haydenflinner/cold-pass-cpu` (NOT pushed to `main`):** `PLIRON_PLACE_PIN` default-on (PGO-only) + `PLIRON_PLACE_ROT` default-on when PGO counts are present (`=1` forces on non-PGO, `=0` disables) + the `0.5 * freq[h]` rotated-head guard. Non-PGO byte-identity verified: **`0/16`** diffs on both `regex-automata` and `syn`.

### 8-app exact retired instructions (`off` = `PLIRON_PLACE_ROT=0 PLIRON_PLACE_PIN=0`, median of 3 runs)

| Program | `off` ins | `on` ins | `on/off` | `llvm-pgo` ins | **`on / llvm-pgo`** |
|---|---:|---:|---:|---:|---:|
| `blake3-scalar` | `64,221,088` | `64,479,066` | `+0.40%` | `64,028,722` | `1.0070` |
| `blind-sig` | `47,810,177` | `47,999,667` | `+0.40%` | `47,382,964` | `1.0130` |
| **`pulldown-cmark`** | `62,268,057` | `61,757,605` | **`−0.82%`** | `61,005,731` | **`1.0123`** |
| `regex` | `62,618,889` | `62,614,601` | `−0.01%` | `59,967,244` | `1.0441` |
| `rust-compression` | `57,286,189` | `57,434,910` | `+0.26%` | `55,370,853` | `1.0373` |
| **`rust-html-rewriter`** | `110,500,428` | `109,196,162` | **`−1.18%`** | `98,728,719` | **`1.1060`** |
| `rust-json` | `69,486,792` | `69,629,972` | `+0.21%` | `66,821,385` | `1.0420` |
| `rust-protobuf` | `97,403,779` | `97,521,420` | `+0.12%` | `92,075,420` | `1.0591` |
| **Geomean** | — | — | **`0.9992`** | — | **`1.0397`** (`off`: `1.0405`) |

- Interleaved wall time (15 rounds, `pulldown-cmark` moved `0.920* → 0.854*` vs `pliron`; `rust-html-rewriter` `0.971* → 0.961*`; `rust-protobuf` `0.978* → 0.974*`; `rust-json` `0.970* → 0.961*`). With the unguarded `ROT=1 PIN=1`, `pliron-pgo/llvm` hit **`0.985*`** (`pliron-pgo/llvm-pgo 1.058*`); the guarded run showed `pliron-pgo/llvm = 1.001` (`pliron-pgo/llvm-pgo = 1.072*`), driven by `regex` wall-time noise (`[0.959, 1.106]`, exact ins delta `−0.01%`).
- **True remaining PGO-vs-PGO gap is NOT loop rotation:** `rust-html-rewriter` executes **`+10.47M` (`+10.60%`)** more instructions than `llvm-pgo` (`109.20M` vs `98.73M`), `rust-protobuf` `+5.45M` (`+5.91%`), `regex` `+2.65M` (`+4.41%`), `rust-json` `+2.81M` (`+4.20%`), and `rust-compression` `+2.06M` (`+3.73%`). Meanwhile `pulldown-cmark` is now within **`+1.23%`** of `llvm-pgo` in retired instructions.

## 6. `rust-html-rewriter` PGO Instruction-Gap Attribution (`c6034e1f`)

Both full gates passed on `c6034e1f` before pushing to `origin/main`:
- **macOS (`aarch64-apple-darwin`):** `gate: passed — 160 jobs in 770.7s` (including `pardet`, `cacheident`, `pgo`, `poison:pgo`, `wasm`, `rafuzz`, `unit`, `debuginfo`).
- **`big-vps` (`x86_64-unknown-linux-gnu`):** `gate: passed — 162 jobs in 937.9s` (including `corpus:smoke`, `corpus:std`, `pardet`, `cacheident`, `pgo`, `poison:pgo`, `wasm`, `rafuzz`, `unit`, `debuginfo`).

### Static audit: cold-code inlining, outlining, and match arms

- **(a) Cold callees/callsites in `pliron-ir-opt/src/inline.rs`:** Only `site_count == Some(0)` is rejected (`pgo_coldsite`, line 2628). Nonzero rare callsites have **no caller-relative coldness check** (`site_count >= 4` adds the `2×` `pgo_warm` bonus regardless of caller count). `heavy` (line 2845) only strips the PGO bonus when average blocks/call `> 256`; `inline_cost.rs` does not read PGO counts at all.
- **(b) Cold-block outlining / fission:** None exists in `pliron-ir-opt` or `pliron-clif-opt`. `coldedges`/`coldargs`/`errcold`/`coldrets` in `clifpeep.rs` and `lower.rs:cold_blocks` are intra-procedural only.
- **(c) Match arms:** `PLIRON_COLD_SWITCH` (`lower.rs:541`) is still opt-in (not in `DEFAULT_ON`). `lower.rs:cold_blocks` (line 11722) only marks `count == 0` blocks cold, so rare nonzero arms (`count >= 1`) remain inside the loop region during placement.

### Empirical attribution (`rust-html-rewriter`, macOS, `ab.py`)

| Side | Wall (ms) | Ratio | Retired ins (M) | Ratio | Cycles (M) | IPC |
|---|---:|---:|---:|---:|---:|---:|
| `llvm` | `4.730` | `1.000` | `103.65` | `1.000` | `23.05` | `4.50` |
| `llvm-pgo` | `4.044` | `0.855` | `98.65` | `0.952` | `20.70` | `4.76` |
| `pliron` | `4.966` | `1.050` | `110.42` | `1.065` | `24.08` | `4.58` |
| `pliron-pgo` | `4.803` | `1.015` | `109.24` | `1.054` | `23.42` | `4.66` |

- **~60% of the `+10.6M` instruction gap is non-PGO baseline** (`pliron 110.42M` vs `llvm 103.65M` = `+6.77M`); PGO gains `−5.00M` (`−14.5%` wall) on LLVM vs `−1.18M` (`−3.3%` wall) on pliron.
- **LLVM flag ablations rule out cold outlining / cold-callsite rejection as the `−5.0M` source:**
  - `-hot-cold-split=false`: `98.98M` vs `99.21M` (`−0.2%` ins, `4.175` vs `4.274 ms`).
  - `-inline-cold-callsite-threshold=45`: `98.96M` vs `99.21M` (`−0.3%` ins, `4.127 ms`).
  - `-disable-block-placement=true`: `98.29M` vs `99.21M` (`−0.9%` ins, `+3.7%` wall `4.431 ms`).
  - `-inline-threshold=225`: `97.65M` vs `98.84M` (`−1.2%` ins, `+4.3%` wall `4.205 ms`).
  - `-simplifycfg-sink-common=false`: `98.87M` vs `98.84M` (`+2.7%` wall `4.142 ms`, `+3.2%` cyc).
  - `ab.py --prof` (`llvm` → `llvm-pgo`) shows LLVM inlining `encoding_rs::utf_8::utf8_valid_up_to` (`−197 → 0`), `TagScanner` sub-methods (`−189, −172, −128, −124 → 0`), `SelectorMatchingVm` (`−178 → 0`), and `DispatcherDelegate` (`−165 → 0`).
- **Our PGO & codegen ablations (`pliron-pgo`):**
  - `PLIRON_PGO_HOT=0`: `+2.87M` ins (`112.11M`), `4.961 ms` — `HOT` is strongly positive.
  - `PLIRON_PGO_HOT=25`: **`−0.86M` ins** (`109.17M` vs `110.03M`), **`−0.38M` cyc** (`23.00M` vs `23.38M`), `4.830 → 4.774 ms`, IPC `4.71 → 4.75`.
  - `PLIRON_PGO_INLINE_TWOPHASE=0`: `+0.62M` ins (`109.86M`), `4.848 ms`.
  - `PLIRON_PGO_WARM=0`: `+0.34M` ins (`109.58M`), flat wall.
  - `PLIRON_PGO_HEAVY=0`: `−0.64M` ins (`109.40M`), `−0.24M` cyc.
  - `PLIRON_COLD_SWITCH=1`: `−0.45M` ins (`109.58M`), flat cyc.
  - `PLIRON_PGO_MEMOP=0`: **`−1.27M` ins** (`107.97M` vs `109.24M`), flat cyc (`23.47M` vs `23.42M`), `4.780` vs `4.803 ms`.
  - `PLIRON_MEMFAST_SMALL=0`: `+0.86M` ins (`109.94M`), `−0.24M` cyc; `PLIRON_MEMFAST=0`: `+1.79M` ins (`110.87M`), `+1.9%` wall (`4.856 ms`).
- **Codegen / `.text` bloat (`llvm-pgo` vs `pliron-pgo`):**
  - Total `.text`: `593,016 B` (1,473 fns) vs **`746,444 B` (1,522 fns) = `1.26×`** (`selectors_vm` **`1.81×`**: `161.6` vs `89.4 KB`; `lexer` `1.55×`: `64.9` vs `41.9 KB`; `raw_vec` `1.41×`; `encoding_rs` `1.28×`; `dispatcher` `1.19×`; `tag_scanner` `1.07×`).
  - `ab.py --prof` (`llvm-pgo` vs `pliron-pgo`, `4.143` vs `4.834 ms`, `1.167×`): top inclusive gaps are `Dispatcher` (`+978`), `Lexer` (`+890`), and `TagScanner` (`+804`); top self gaps include `_platform_memmove` (`+128`), `Encoding::decode_without_bom_handling` (`+108`), and `Attributes::set_attribute` (`+86`).
  - `asmvs.py` (`pliron` vs `llvm` non-PGO, class gap dominated by `load +77`, `store +45`, `slot-load +36`, `slot-store +29`, `cmp +34`, `spill-store +14`, `spill-load +13`):
    - `library/alloc/src/raw_vec/mod.rs:635` (`29` vs `2`): 6 loads + 5 spill-stores in a row (register pressure in a giant frame).
    - `library/core/src/ptr/mod.rs:579` (`26` vs `2`, `57` insts vs `9`): inline memcpy size ladder in `DispatcherDelegate::token_produced::{closure#0}` vs a call to `_platform_memmove`.
    - `lol_html/src/parser/state_machine/syntax_dsl/state_body.rs:58` (`46` vs `28`): indirect jump table (`cmp #0x3f; csel; adr; ldrb; adr; add; br x3`) vs LLVM's 3-way `cmp`/`b.eq` chain.
  - `Encoding::decode_without_bom_handling` in `pliron-pgo` still calls `__rust_no_alloc_shim_is_unstable_v2`, two `panic_bounds_check`s, and `decode_to_utf8_without_replacement` (vs `try_allocate_in` and `decode_to_string` in `llvm-pgo`). In Phase 1 remarks, `utf8_valid_up_to` (`warm=0/437`, `calls=10`) was rejected at `cost=663 > t=320` before Phase 2 inlined it into `decode_without_bom_handling`.

**Conclusion:** Cold-code outlining and cold-callsite rejection are **not** the primary lever behind `rust-html-rewriter`'s `+10.6%` gap (`llvm-pgo` gains `<0.3%` from either). The gap is **~60% non-PGO codegen/register-pressure/branch-shape quality** (`.text 1.26×`, `selectors_vm 1.81×`, `raw_vec` spilling, `state_body.rs:58` jump-table vs 3-way compare chain, `decode_without_bom_handling` bounds checks) and **~40% PGO inlining aggressiveness/targeting** (`PGO_HOT=25` and `PGO_HEAVY=0` already recover `0.6–0.9M` ins, and `PLIRON_PGO_MEMOP=0` saves `1.27M` ins with flat cycles on this app).

## 7. 8-App Validation of Flip Candidates, `memfast`, and `switch_gcc` (`32602646`)

All measurements run on macOS (`aarch64-apple-darwin`, `fast` dylib, `bench/heldout/ab.py`, 5 interleaved rounds per sweep unless noted; `pgo-` prefix verified to pass `PLIRON_PGO_USE`). Fresh 8-app baseline from `run.py --pgo --rounds 5`: `pliron/llvm = 0.994`, `pliron-pgo/llvm = 0.943`, `llvm-pgo/llvm = 0.870`, `pliron-pgo/llvm-pgo = 1.084*` (`69 s` vs `52 s`).

### Flip candidates vs default `pgo` (8-app geomean)

| Knob | Wall | Retired ins | Cycles | Verdict |
|---|---:|---:|---:|---|
| `PLIRON_PGO_HOT=25` | `0.9960×` | `1.0025×` | `0.9957×` | **Do not flip** (keep `13`; `pulldown-cmark +1.1%` ins, `rust-json +0.9%` ins) |
| `PLIRON_PGO_HEAVY=0` | `1.0111×` | `1.0123×` | `1.0172×` | **Do not flip** (keep `256`; `regex +8.6%` ins / `+11.0%` wall / `+7.5%` cyc) |
| `PLIRON_COLD_SWITCH=1` | `0.9988×` | `1.0010×` | `1.0038×` | **Do not flip** (flat/noise; `blake3 +1.9%`, `blind-sig +2.4%`, `pulldown-cmark +2.1%` cyc) |

`PLIRON_PGO_MEMOP=0` (`−1.27M` ins / flat cycles on `rust-html-rewriter`) is noted as a call-vs-instruction tradeoff with no action taken.

### Memcpy ladder (`small_copy_or_call`, `lower.rs:10455`) vs default `pgo` (8-app geomean)

| Knob | Wall | Retired ins | Cycles | `.text` ratio | Verdict |
|---|---:|---:|---:|---:|---|
| `PLIRON_MEMFAST_SMALL=0` | `1.0195×` | `1.0056×` | `1.0137×` | `0.9964×` (`−0.36%`) | **Keep on** (`rust-protobuf +7.0%` wall, `pulldown-cmark +3.0%` wall) |
| `PLIRON_MEMFAST_SMALLFN=0` | `1.0129×` | `1.0014×` | `0.9909×` | `0.9984×` (`−0.16%`) | **Keep on** (`regex +9.8%` wall, `rust-compression +3.4%` wall) |
| `PLIRON_MEMFAST=0` | `1.0263×` | `1.0060×` | `1.0056×` | `0.9929×` (`−0.71%`) | **Keep on** (`rust-protobuf +8.1%` wall, `pulldown-cmark +7.5%` wall) |

> **Do not revert `PLIRON_MEMFAST` / `PLIRON_MEMFAST_SMALL` chasing LLVM's `memmove` call:** LLVM's 9-instruction `memmove` call at `ptr/mod.rs:579` is a **size tradeoff, not a speed trick** — our 5-tier inline ladder is already speed-optimal across all 8 held-out apps.

The 5-tier ladder (`[16,32]`, `[8,16)`, `[4,8)`, `[1,3]`, `>32` call) costs only `0.36%–0.71%` `.text` across the 8 apps (`2.88 KB` on `rust-html-rewriter`) and buys `2.0%–2.6%` wall time. One small untouched micro-cleanup remains in `small_copy_or_call`: test `n < 16` before `m = n - 16 <= 16` so `< 16` skips the redundant `sub` + branch.

### Switch lowering (`gcc_switch` / `dense_switch`, `lower.rs:5720,5846`)

- 8-app geomeans vs default `pgo` (`PLIRON_SWITCH_GCC=3`):
  - `PLIRON_SWITCH_JT_MIN=13` (LLVM's aarch64 min): `wall 1.0027×`, `instr 1.0011×`, `cycles 0.9968×`, `.text 1.0009×` (wash).
  - `PLIRON_SWITCH_GCC=0`: `wall 1.0062×`, `instr 1.0057×`, `cycles 1.0082×` (`regex +3.6%` ins / `+4.8%` wall, `rust-compression +6.0%` wall / `+6.5%` cyc) — `GCC=3` is earning its keep.
  - `PLIRON_SWITCH_DENSE=0`: `rust-html-rewriter +2.45M` ins (`+2.3%`).
- **Correction on `state_body.rs:58`:** `asmvs` paired macro line `state_body.rs:58` from `tag_name_state` (`pliron`) against `tag_open_state` (`LLVM`). Disassembling `tag_name_state` directly in both binaries exposes the **real** switch-lowering miss: it is a sparse 7-value byte switch (`\t, \n, \f, \r, ' ', '/', '>'`, `span=54`, 4 distinct targets, non-dead default). LLVM lowers it to a 64-bit bitmask test (`0x1_0000_3600`) + 2 compares (`'/'`, `'>'`). Our `PLIRON_SWITCH_GCC=3` skips it (only fires on `dead_default && vals.len() > 4`), so `dense_switch` (`span <= 10 * vals.len()`) emits a 54-entry indirect jump table (`br x2`).
- With `PLIRON_SWITCH_GCC=1, PLIRON_SWITCH_GCC_MAX=0, PLIRON_SWITCH_JT_MIN=8`, `tag_name_state` matches LLVM's bitmask + 2-compare sequence verbatim (15-round clean A/B on `rust-html-rewriter`: `5.042 → 4.995 ms`, `min 4.953 → 4.849 ms`, cycles `25.37M → 25.00M` `−1.5%`, IPC `4.32 → 4.42`, ins `109.70M → 110.46M`). Globally, turning on full `GCC=1` also touches non-bit-test switches (e.g., `regex +0.7%` ins; default `JT_MIN=5` under `GCC=1` regresses `regex +4.5%` ins), so the clean follow-up is a **narrow, default-off `BitTest`-only path ahead of `dense_switch`** rather than flipping `GCC=1` globally.
- **Noise calibration:** `pgo` and `pgo-jt3` (`PLIRON_SWITCH_GCC=3`, explicit default) produced **byte-identical binaries on 8/8 apps**, yet `rust-html-rewriter` still varied by `0.75M` ins (`0.6%`) across runs.
- **Codegen-quality kill list (for `fft-residual` queue):** `raw_vec/mod.rs:635` giant-frame spill (6 loads + 5 spill-stores) and `Encoding::decode_without_bom_handling` residue (`__rust_no_alloc_shim_is_unstable_v2`, two `panic_bounds_check`s, `decode_to_utf8_without_replacement`).

## 8. `PLIRON_SWITCH_BITTEST` (Default-Off `1e69ffa9`, Flipped On)

Implemented a narrow BitTest-only switch lowering path ahead of `dense_switch` (`pliron-clif-lower/src/switch_gcc.rs::single_bit_test` + `lower.rs::bittest_switch`): native only, non-dead-default only, `vals.len() >= 4`, `ty.bits() <= 64`, firing only when the **entire** switch collapses into a single profitable `Cluster::BitTest` (`span < 64`, `<= 3` distinct targets, LLVM/GCC profitability rule). Reuses `emit_gcc_cluster` without enabling full `PLIRON_SWITCH_GCC=1`.

### 8-app held-out evaluation (macOS, `fast` dylib, 9 interleaved rounds)

| Suite | `blake3` | `blind-sig` | `pulldown` | `regex` | `compress` | **`html-rewr`** | `json` | `protobuf` | Geomean |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Non-PGO `.text` | SAME | `+0 B` | SAME | `−64 B` | SAME | **`−1,216 B`** | SAME | SAME | `0.9998×` |
| Non-PGO wall | `1.004×` | `1.006×` | `1.000×` | `1.002×` | `1.006×` | `0.999×` | `1.002×` | `0.998×` | `1.0021×` |
| Non-PGO cycles | `1.007×` | `0.990×` | `1.002×` | `1.006×` | `0.982×` | `1.000×` | `1.001×` | `1.016×` | `1.0005×` |
| PGO `.text` | SAME | `+0 B` | SAME | `+0 B` | SAME | **`−1,728 B`** | SAME | SAME | `0.9997×` |
| PGO wall | `1.011×` | `1.005×` | `1.005×` | `1.001×` | `1.019×` | **`0.958×`** | `1.015×` | `0.999×` | `1.0015×` |
| PGO cycles | `0.996×` | `1.002×` | `1.014×` | `0.998×` | `1.015×` | **`0.962×`** | `1.009×` | `0.995×` | `0.9987×` |

- Reversed 15-round check on `rust-html-rewriter` (`pgo-bt` first, `pgo` second): **`4.748` vs `4.791 ms`** (`pgo/pgo-bt = 1.009×`), **`23.03M` vs `23.25M` cycles** (`1.010×`), **IPC `4.80` vs `4.69`**, retired ins `110.52M` vs `109.13M` (direct predictable bitmask + 2 compares trade `+1.3%` ins for fewer branch misses and `−1,728 B` `.text`).
- `tag_name_state` matches LLVM's `0x1_0000_3600` bitmask + `cmp '/'` + `cmp '>'` sequence verbatim.
- **5/8 apps are byte-identical** (the remaining 2 non-`html-rewriter` apps are `+0 B` / `−64 B`), confirming the narrow path leaves unrelated switches untouched.

