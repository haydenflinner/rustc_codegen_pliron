# x86-64 Exact Callgrind Board Refresh (`5bd030fb`, 2026-12-26)

Unified x86-64 exact-instruction refresh across all **18 workloads** (**Popular-10** and **Heldout-8**) on current `main` (`5bd030fb`, pure defaults — zero `PLIRON_*` overrides), capturing the combined effect of all recent x86-64 waves: `PLIRON_X64_ALU_ZF_FLAGS`, refined `PLIRON_X64_SUAMODE_LEA`, `PLIRON_X64_SELCARRY_MEM`, `PLIRON_X64_BOR_SHL_LEA`, `PLIRON_PUNROLL_COUNTED_CARRY`, `PLIRON_SELORD_BSWAP`, `PLIRON_ICMPK_KEEP_SHARED`, `PLIRON_X64_PCLMULQDQ`, `PLIRON_DEADSLOT_REACH`, `PLIRON_SROA_CALLREAD` / `PLIRON_SLOTPROM_CALLREAD`, the seven `sha2` passes (`PLIRON_SIMD_VHALVES`, `PLIRON_INLINE_LOOPENG_WARMLEAF`, `PLIRON_EXTRACTLANE_LOAD`, `PLIRON_PUNROLL_ROT`, `PLIRON_X64_LOADSINK_USE`, `PLIRON_SELKNOWN2`, `PLIRON_VRP_COUPLED_IV`), and `PLIRON_LOADPRE_DEPTH` / `PLIRON_LOADPRE_X64_NORMW`.

A paired pre-`LOADPRE` snapshot at `2c2ffe18` (all passes above except `5bd030fb`'s `LOADPRE_DEPTH` + `LOADPRE_X64_NORMW`) was measured in the same harness against the same LLVM baselines so the exact `2c2ffe18 -> 5bd030fb` delta is isolated across all 18 workloads.

## 1. Method

- **Host**: `big-vps` (`x86_64-unknown-linux-gnu`, Intel Core i7-7700: AVX2/BMI1/BMI2/PCLMULQDQ, no SHA-NI), isolated worktree `/root/pliron-neon-board` (removed after measurement).
- **Exact tool**: Valgrind `3.27.1` callgrind (`--tool=callgrind --dump-instr=yes --dump-line=yes --compress-strings=no --compress-pos=no`).
- **Build profile**: stock `cargo build --release` with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, `CARGO_PROFILE_RELEASE_STRIP=none`, `RUSTC_WRAPPER=""`, `CARGO_INCREMENTAL=0`, zero `PLIRON_*` overrides (`harness/backend_path.py` keyed backend).
  - **Popular-10**: per-iteration exact count `x2 - x1` (`POPULAR_THREADS=1`, `RAYON_NUM_THREADS=1`), verifying both `1x` and `2x` checksums equal LLVM (**10/10 exact**).
  - **Heldout-8**: full-process `total` Ir and binary-only `exe` Ir (with `sightglass-api` shim, matching `bench/heldout/irdiff.py`), verifying `stdout` against LLVM and `stdout`/`stderr` (excluding `heldout-ns` timer line) against `benchmark.{stdout,stderr}.expected` (**8/8 exact**).

## 2. Headline Summary (`5bd030fb` defaults vs LLVM)

| Suite | Workloads | Geomean (`5bd030fb`) | Pre-`LOADPRE` (`2c2ffe18`) | Unweighted sum (`5bd030fb` vs LLVM) | Net delta (`5bd030fb`) | Sub-parity count | Checksums |
|---|---:|---:|---:|---:|---:|---:|---|
| **Popular-10** (`2x - 1x`) | 10 | **`1.0512x`** | `1.0536x` | `2,683.40M / 2,524.66M` (**`1.0629x`**) | `+158.75M` (`-10.28M` vs `2c2ffe18`) | **2 / 10** (`rayon`, `sha2`) | **10/10** |
| **Heldout-8** (`total`) | 8 | **`1.0035x`** | `1.0063x` | `358.17M / 356.80M` (**`1.0039x`**) | **`+1.38M`** (`-1.07M` vs `2c2ffe18`) | **4 / 8** (`regex`, `rust-json`, `rust-compression`, `rust-protobuf`) | **8/8** |
| **Heldout-8** (`exe`-only) | 8 | **`1.0191x`** | `1.0221x` | `302.94M / 295.83M` (`1.0240x`) | `+7.11M` | **3 / 8** (`regex`, `rust-json`, `rust-compression`) | **8/8** |
| **Combined (18 workloads)** | 18 | **`1.0297x`** | `1.0323x` | — | — | **6 / 18** | **18/18** |

## 3. Popular-10 Exact Board (`2x - 1x` per-iteration Ir)

| Crate | LLVM (`2x - 1x`) | `2c2ffe18` | **`5bd030fb`** | **Ratio (`5bd030fb`)** | **Delta vs LLVM** | `5bd030fb - 2c2ffe18` | Pliron `.text` (B) | Chk |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **`rayon`** (`1T`) | `67,035,554` | `65,932,444` | **`65,932,276`** | **`0.9835x`** | **`-1,103,278`** | `-168` | `365,491` | OK |
| **`sha2`** | `91,137,768` | `90,729,772` | **`90,729,772`** | **`0.9955x`** | **`-407,996`** | `0` | `292,979` | OK |
| `httparse` | `125,000,014` | `126,420,019` | **`126,420,019`** | **`1.0114x`** | `+1,420,005` | `0` | `259,699` | OK |
| `zstd` | `330,356,264` | `343,929,560` | **`339,513,955`** | **`1.0277x`** | `+9,157,691` | **`-4,415,605`** | `395,123` | OK |
| `ripgrep` | `604,988,607` | `628,239,316` | **`622,762,717`** | **`1.0294x`** | `+17,774,110` | **`-5,476,599`** | `1,566,387` | OK |
| `csv` | `483,475,276` | `498,517,144` | **`498,240,878`** | **`1.0305x`** | `+14,765,602` | `-276,266` | `325,283` | OK |
| `blake3` | `29,077,596` | `30,109,917` | **`30,109,789`** | **`1.0355x`** | `+1,032,193` | `-128` | `318,563` | OK |
| `arrow` | `195,691,488` | `214,332,615` | **`214,332,617`** | **`1.0953x`** | `+18,641,129` | `+2` | `14,038,913` | OK |
| `tokio` | `250,857,856` | `287,066,712` | **`286,872,143`** | **`1.1436x`** | `+36,014,287` | `-194,569` | `381,523` | OK |
| `image` | `347,036,288` | `408,402,340` | **`408,488,371`** | **`1.1771x`** | `+61,452,083` | `+86,031` | `535,525` | OK |
| **Geomean (10)** | — | `1.0536x` | **`1.0512x`** | **`1.0512x`** | — | `-0.24%` | — | **10/10** |
| **Unweighted sum** | `2,524,656,711` | `2,693,679,839` | **`2,683,402,537`** | **`1.0629x`** | **`+158,745,826`** | **`-10,277,302`** | — | **10/10** |

*Note on `zstd` `x1` vs `2x - 1x`*: `5bd030fb`'s commit message noted `zstd -8.72M` on `x1` (`605,898,606 -> 597,175,829`, `-8,722,777`); on pure per-iteration `2x - 1x`, `-4,415,605` is inside the decompression iteration and `-4,307,172` is inside the one-time setup compression.

## 4. Heldout-8 Exact Board (`total` and `exe`-only Ir)

| Program | LLVM (`total`) | `2c2ffe18` | **`5bd030fb`** | **Total ratio** | **`exe`-only ratio** | **Delta vs LLVM** | `5bd030fb - 2c2ffe18` | Pliron `.text` (B) | Verify |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **`regex`** | `49,446,205` | `46,074,982` | **`45,025,972`** | **`0.9106x`** | **`0.9057x`** | **`-4,420,233`** | **`-1,049,010`** | `760,003` | OK |
| **`rust-json`** | `52,831,680` | `50,636,843` | **`50,635,031`** | **`0.9584x`** | **`0.9688x`** | **`-2,196,649`** | `-1,812` | `392,822` | OK |
| **`rust-compression`** | `41,584,654` | `40,242,766` | **`40,360,799`** | **`0.9706x`** | **`0.9701x`** | **`-1,223,855`** | `+118,033` | `924,758` | OK |
| **`rust-protobuf`** | `69,923,524` | `68,959,295` | **`68,951,638`** | **`0.9861x`** | `1.0107x` | **`-971,886`** | `-7,657` | `305,091` | OK |
| `blake3-scalar` | `8,160,042` | `8,208,987` | **`8,208,987`** | **`1.0060x`** | `1.0056x` | `+48,945` | `0` | `309,235` | OK |
| `blind-sig` | `31,140,583` | `32,232,344` | **`32,248,110`** | **`1.0356x`** | `1.0364x` | `+1,107,527` | `+15,766` | `493,792` | OK |
| `pulldown-cmark` | `49,231,034` | `53,570,534` | **`53,376,566`** | **`1.0842x`** | `1.1232x` | `+4,145,532` | **`-193,968`** | `424,275` | OK |
| `rust-html-rewriter` | `54,479,590` | `59,321,316` | **`59,366,674`** | **`1.0897x`** | `1.1557x` | `+4,887,084` | `+45,358` | `662,086` | OK |
| **Geomean (8)** | — | `1.0063x` | **`1.0035x`** | **`1.0035x`** | **`1.0191x`** | — | `-0.28%` | — | **8/8** |
| **Unweighted sum** | `356,797,312` | `359,247,067` | **`358,173,777`** | **`1.0039x`** | `1.0240x` | **`+1,376,465`** | **`-1,073,290`** | — | **8/8** |

Against the pre-campaign x86-64 heldout baseline (`c3a1b5f6`: `1.0320x`, `exe` `1.0517x`, `+11.93M`), **88.5% (`-10.55M`) of the entire x86-64 heldout deficit is now closed** — beating the `1.0060x` (`+2.41M`) intermediate measurement taken on `neon-burn`'s pre-`sha2`/pre-`rayon`/pre-`csv` branch by another `-1.03M`.

## 5. Collateral Movements Across Recent Waves

Comparing `5bd030fb` against each workload's last published x86-64 snapshot:

- **`zstd` (`1.140x` / `376.66M` at `tokio-wave2` -> `1.0277x` / `339.51M`, `-37.15M` / `-9.9%`)**: largest collateral winner of the entire x86-64 campaign despite zero `zstd`-targeted commits. Moved by `SUAMODE_LEA`, `SROA_CALLREAD`, the `sha2` passes (`-0.85M`), and `LOADPRE_DEPTH` (`-4.42M` per-iter / `-8.72M` `x1`), plus earlier `ripgrep`/`image` waves.
- **`ripgrep` (`1.0385x` / `628.28M` after `ripgrep-csv-x64` -> `1.0294x` / `622.76M`, `-5.51M`)**: `LOADPRE` alone cut `-5.48M` per iter, pushing `ripgrep` below `1.03x`.
- **`csv` (`1.0357x` / `500.75M` after `ripgrep-csv-x64` -> `1.0329x` after `SELORD_BSWAP`+`ICMPK` -> `1.0305x` / `498.24M`, `-2.51M` further)**: picked up `-0.60M` from `sha2` passes and `-0.28M` from `LOADPRE_X64_NORMW` on top of `-1.94M` from `SELORD_BSWAP` + `ICMPK_KEEP_SHARED`.
- **`httparse` (`1.0152x` / `126.90M` at `tokio-wave2` -> `1.0114x` / `126.42M`, `-480k`)**: moved silently below `1.012x` via subsequent waves.
- **`rayon` (`0.9883x` / `66.25M` at `x64-rayon-and-image-w4` -> `0.9835x` / `65.93M`, `-316k` further below LLVM)**: deepened its sub-parity lead to `-1.10M`.
- **`rust-json` (`0.9702x` / `51.26M` in `heldout-x64` Wave 3 -> `0.9584x` / `50.64M`, `-628k` collateral)** and **`rust-compression` (`0.9756x` / `40.57M` -> `0.9706x` / `40.36M`, `-210k` collateral)**: extra wins landed from the `rayon`/`csv`/`sha2` passes after `neon-burn`'s earlier `c3a1b5f6` branch point.
- **`sha2` (`0.9932x` / `90.52M` in `sha2-x64` -> `0.9955x` / `90.73M`, `+213k`)**: minor `+0.23%` difference (`line-tables-only` release vs bare `--release` build profile); remains strictly below LLVM (`-408k`).
- **`image` (`1.1741x` / `407.47M` in `pclmul-and-paeth-deadslot` -> `1.1771x` / `408.49M`, `+1.02M` / `+0.25%`)**: small `+86k` from `LOADPRE` plus `~+0.93M` drift between `a3cef7ea` and `2c2ffe18`.
- **`tokio` (`1.1445x` / `287.10M` at `tokio-wave2` -> `1.1436x` / `286.87M`, `-225k`)** and **`arrow` (`1.0953x` / `214.33M`, `-251k` vs `tokio-wave2`'s `214.79M`)**: essentially untouched by all intermediate waves — confirming their gaps are distinct from the load/addressing/unroll/SIMD passes that closed the rest of the board.

## 6. Remaining Gaps Ranked by Absolute Instructions (All 18 Workloads)

| Rank | Workload | Suite | Ratio (`5bd030fb`) | Excess Ir (`+M`) | Share of positive excess | Current Attribution & Actionability |
|---:|---|---|---:|---:|---:|---|
| 1 | **`image`** | Pop-10 | `1.1771x` | **`+61.45M`** | 36.1% | Heavily attributed (`2026-12-26-x64-image-bcheck-closure.md`, `pclmul-and-paeth-deadslot.md`): `horizontal_sample` IV/backedge `movdqa`+`shl` (`~+5.1M`/iter) & check #2 (`+2.3M`/iter), `png::filter_internal` (`+7.2M`/iter), `filter_symmetric_{row,col}` (`+4.6M`/iter), `CicpRgb::cast_pixels` scalar RGBA→RGB (`+4.5M`/iter), `paeth::unfilter` `noalias` + `i16x8` SLP (`+3.3M`/iter). |
| 2 | **`tokio`** | Pop-10 | `1.1436x` | **`+36.01M`** | 21.1% | **Top unclosed target (#2 by both mass and ratio).** Barely moved (`-0.22M`) across all recent waves. Open leads (`2026-12-26-tokio-x64-wave2.md`): mixed-width `Poll<RestoreOnPending>` stack round-trips (`+5.65M` `mov_rsp` in `Acquire::poll` / `PollFn::poll` / `chan::Rx::recv`), `context::defer`/`catch_unwind` (previously deferred as inliner-economics — needs fresh instruction-level attribution after `html-rewriter` showed that label can mask codegen overhead), `pxor` (`+1.25M`), `and_1` (`+0.80M`), `libtokio.rlib` TLS & `Acquire` `mfence`. |
| 3 | **`arrow`** | Pop-10 | `1.0953x` | **`+18.64M`** | 10.9% | **#1 completely unattributed x86-64 crate.** Never profiled on x86-64 (aarch64 closed to `1.0325x`; x86-64 sits `+6.3%` higher). High probability of AVX2/SSE2 vectorization, bit-pack, or `loopvec`/`SLP` lowering gaps. |
| 4 | **`ripgrep`** | Pop-10 | `1.0294x` | **`+17.77M`** | 10.4% | Now `<1.03x` after `LOADPRE` (`-5.48M`). Remaining: `PikeVM::search_imp` (`SparseSet::len` reload `+7.58M`, `block1206` jumpthread spill wall) and `memchr::count_raw::find_avx2` scalar prologue/epilogue (`+6.19M` in `loopvec.rs`). |
| 5 | **`csv`** | Pop-10 | `1.0305x` | **`+14.77M`** | 8.7% | Down `-8.55M` from Wave 1. Remaining: `csv_core::Reader::read_record` (`+5.9M`, `Dr +13.2M`), `Row::visit_map` dead `Option::None` payloads (`~+2.0M` + spills, `PLIRON_UNDEFPHI` investigated in `67eaa5d0`) & jump-table dispatch (`+1.4M`), `csv_core::writer::*` (`+4.0M`). |
| 6 | **`zstd`** | Pop-10 | `1.0277x` | **`+9.16M`** | 5.4% | Collapsed `-37.15M` collaterally; under `1.03x`. Lower priority until `tokio`/`arrow` close. |
| 7 | **`rust-html-rewriter`** | Heldout-8 | `1.0897x` | **`+4.89M`** | 2.9% | Largest heldout gap. Inliner-knob sweep proved negative (`2026-12-26-html-rewriter-x64-inliner.md`: only `+62.8k` dynamic calls; remaining gap is inlining-independent scalar loops / codegen in `stack.rs`, `state_body.rs:58`, `raw_vec`, `to_ascii_lowercase`, `encoding_rs`). |
| 8 | **`pulldown-cmark`** | Heldout-8 | `1.0842x` | **`+4.15M`** | 2.4% | #2 heldout gap (`-1.41M` closed via `SROA_CALLREAD` + `LOADPRE`). `PLIRON_REMARKS` inventory in `2026-12-26-heldout-x64.md`; worth verifying post-`html-rewriter` whether any slice is codegen rather than inlining. |
| 9 | **`httparse`** | Pop-10 | `1.0114x` | `+1.42M` | 0.8% | Effectively closed (`1.0114x`). |
| 10 | **`blind-sig`** | Heldout-8 | `1.0356x` | `+1.11M` | 0.6% | Single regalloc copy remainder (`+1.05M`); low absolute mass. |
| 11 | **`blake3`** | Pop-10 | `1.0355x` | `+1.03M` | 0.6% | Small absolute total (`30.11M`); effectively near parity. |
| 12 | **`blake3-scalar`** | Heldout-8 | `1.0060x` | `+0.05M` | 0.0% | Parity. |
| — | `sha2`, `rayon`, `rust-protobuf`, `rust-compression`, `rust-json`, `regex` | Both | `0.9106x–0.9955x` | **`-10.32M` surplus** | — | **Strictly below LLVM** (`regex -4.42M`, `rust-json -2.20M`, `rust-compression -1.22M`, `rayon -1.10M`, `rust-protobuf -0.97M`, `sha2 -0.41M`). |

### Recommended Next Dispatch Priority (from the board)

1. **`tokio` x86-64 (`1.1436x`, `+36.01M`)**: largest unclosed ratio+mass gap on the board besides `image`, untouched by the recent wave, with concrete non-inliner codegen leads (`Poll<RestoreOnPending>` mixed-width stack round-trips, `pxor`, `and_1`, TLS/fence) plus fresh instruction-level scrutiny of `context::defer` / `catch_unwind`.
2. **`arrow` x86-64 (`1.0953x`, `+18.64M`)**: the only remaining popular crate above `1.04x` that has never had an x86-64 attribution pass — directly matching vectorization (`loopvec`/SLP/AVX2) expertise.
3. **`image` x86-64 non-`bcheck` buckets (`1.1771x`, `+61.45M`)**: `png::filter_internal`, `filter_symmetric_{row,col}`, `CicpRgb::cast_pixels`, and `paeth::unfilter` `i16x8` SLP are concrete SIMD/vectorization buckets (`~+19.6M`/iter combined) independent of `horizontal_sample`'s `bcheck` closure.
