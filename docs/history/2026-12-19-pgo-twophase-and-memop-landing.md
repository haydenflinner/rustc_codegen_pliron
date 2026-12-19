# 2026-12-19: Landing `PLIRON_PGO_INLINE_TWOPHASE=1` and `PLIRON_PGO_MEMOP=1` (Default-Off)

Both knobs are split into independent commits on top of `origin/main` (`2ce88f8f`), both **default-off** per `AGENTS.md` Rule 2 (no flip commit yet):

1. **`fef50fed`** (`f0904434` pre-rebase): `pgo: add opt-in PLIRON_PGO_INLINE_TWOPHASE=1 (default-off)` — `pliron-ir-opt/src/state.rs`, `pliron-ir-opt/src/inline.rs`, `src/cgupool.rs` (3 files, +39/−1). Runs plain `inline`/`inline2` with `st.pgo_inline_suppress = true`, then runs `inline-pgo`/`inline2-pgo` with PGO thresholds enabled when `PLIRON_PGO_USE` is set, `PLIRON_PGO_INLINE != 0`, and `PLIRON_PGO_INLINE_TWOPHASE=1`.
2. **`fd101edd`** (`d17762a9` pre-rebase): `pgo: add opt-in PLIRON_PGO_MEMOP=1 behind two-phase inline (default-off)` — 8 files, +1,066/−23 vs `b4f048bd`. Collects exact 4-slot runtime-size counts for `llvm.memcpy`/`memmove`/`memset` via `PLMHDR01` raw headers and optional `PLMEM01` trailer (leaving `PLRAW01` and `PLPROF01/02/PLICALL2` untouched), runs `instrument_memop`/`load_memop` after plain `inline`/`inline2` and before phase-2 PGO inlining (`MIN_PCT=80` default), emits one guarded exact-width fast path in `lower.rs`, adds `memop-only` display to `pliron-prof dump`, and removes the dead `adj = adj_pgo;` assignment warning in `src/cgupool.rs`.

Prior investigation and full 7-app exact-`Ir` tables live in `docs/history/2026-12-19-memop-layout-arena-stepcache.md` (`haydenflinner/big-ideas-investigation`).

## Verification (`big-vps`, x86-64, verified at `b4f048bd`/`f0904434`/`d17762a9`; zero file overlap with `b4f048bd..2ce88f8f`)

### 1. Build & warnings
- All three release dylibs (`b4f048bd` base, `f0904434` twophase-only, `d17762a9` memop), `tools/pliron-prof`, and `tools/pliron-prof-rt` (`RUSTFLAGS="-Cpanic=abort"`) built cleanly with exit code 0.
- Zero new warnings across every touched file; the dead `adj` warning in `src/cgupool.rs` is gone (`grep -n adj build_memop.log` returns empty). Pre-existing `parse_icalls` dead-code warning in `tools/pliron-prof/src/lib.rs` remains.

### 2. Unit tests & `gate.py`
- `cargo test --manifest-path tools/pliron-prof/Cargo.toml`: **3/3 passed**.
- `cargo test -p pliron-cfg -p pliron-ir-opt -p pliron-clif-lower`: **all passed** (`pliron-cfg`: 5+8+6+5; `pliron-ir-opt` lib: 124; all remaining test binaries green).
- `test.sh --only=pgo` (including wasm PGO, 4,841 functions) on `d17762a9`: **4/4 passed** under default, `PLIRON_PGO_INLINE_TWOPHASE=1`, `PLIRON_PGO_MEMOP=1`, and both enabled.
- Targeted `harness/gate.py` (`PLIRON_PROFILE=release`, `corpus:std` symlinked from `/root/pliron-wt-carb-x64/target/corpus/std`, 4,350 fns): **`gate: passed — 11 jobs in 67.7s`** (`build`, `nostd`, `std`, `inlinecm`, `optin:inlinecm`, `optin:std`, `pgo`, `wasm_smoke`, `optin:wasm_smoke`, `corpus:std`, `poison:pgo`).
  - Note: `pliron-clif-opt` and `vendor/` were untouched, so `unit:waffle` and `rafuzz` were not re-run.

### 3. Non-PGO byte identity (`PLIRON_PGO*` unset)
Identical SHA-256 across `b4f048bd` (`base`), `f0904434` (`twophase`), and `d17762a9` (`memop`):
- Standalone `--emit=obj` (`probe.rs`): `ea3defec9e29e86747d58acd07b22e59501192815a2a1b4046ca9a7fbff1e5fe`
- Linked `pulldown-cmark` ELF: `924594307be653a5c4621084a39f6db82a549448f59c1aa2a57dce9185e8b5af`
- Linked `pulldown-cmark` `.text`: `a7c410a39700f09c5c96354020fbb3e0ba006a964dd6885332f460e70f281cac`

### 4. Exact-`Ir` & `.text` sanity (`callgrind`, `big-vps`, x86-64)
All 8 runs `ok=True`:

| App | Config | `Ir` | vs `pgo` | vs `twophase` | `.text` (B) |
|---|---|---:|---:|---:|---:|
| `pulldown-cmark` | `pgo` | 52,173,672 | `1.0000` | — | 752,454 |
| `pulldown-cmark` | `twophase_split` (`f0904434`) | 50,674,120 | **`0.9713` (−2.87%)** | — | 724,370 (−3.73%) |
| `pulldown-cmark` | `twophase` (`d17762a9`, memop off) | 50,674,081 | **`0.9713` (−2.87%)** | `1.0000` | 724,370 (−3.73%) |
| `pulldown-cmark` | `memop` (`d17762a9`, `MEMOP=1`) | 50,317,434 | **`0.9644` (−3.56%)** | **`0.9930` (−356.6k)** | 724,386 (+16 B) |
| `regex` | `pgo` | 50,066,336 | `1.0000` | — | 1,572,022 |
| `regex` | `twophase_split` (`f0904434`) | 47,750,323 | **`0.9537` (−4.63%)** | — | 1,550,138 (−1.39%) |
| `regex` | `twophase` (`d17762a9`, memop off) | 47,750,337 | **`0.9537` (−4.63%)** | `1.0000` | 1,550,138 (−1.39%) |
| `regex` | `memop` (`d17762a9`, `MEMOP=1`) | 47,749,986 | **`0.9537` (−4.63%)** | `1.0000` (−351) | 1,550,138 (+0 B) |

Previously measured 7-app geomean (`a44431f4`, identical pass logic): `twophase/pgo = 0.9779` (**−2.21%**), `memop/twophase = 0.9987` (**−0.13%**), `memop/pgo = 0.9766` (**−2.34%**).

### 5. Pre-existing `origin/main` observation: `rust-compression`
During CMP verification, `rust-compression` panicked with `UnexpectedEof` at `src/main.rs:53` (`decompress_gzip`) on `b4f048bd` (`origin/main`) under **both** `base_nopgo` (no PGO) and `base_pgo` (default PGO). Both `twophase_split` (`f0904434` + `PLIRON_PGO_INLINE_TWOPHASE=1`) and `twophase_memop` (`d17762a9` + `PLIRON_PGO_MEMOP=1`) passed (`OK`) on the same input. Non-PGO byte identity confirms this regression is unrelated to these commits and should be triaged separately on `main`.

## Compile-time (CMP) cost of `PLIRON_PGO_INLINE_TWOPHASE=1`

Non-PGO builds are **0.00% affected** (the knob only activates when `PLIRON_PGO_USE` is set).

Because `big-vps` was under heavy shared load (load average 37–48) during evaluation, wall-clock timings varied wildly (e.g. `rust-json` `pgo` ranged `7.93–20.33s`). We therefore report **3-round interleaved `user+sys` CPU time** (no tracing, `cargo build --release --jobs 4`) plus a separate **`PLIRON_TRACE_FILE`** pass breakdown summed across all crates and CGUs.

### `user+sys` CPU seconds (median of 3 interleaved rounds, `d17762a9` dylib)

| App | `pgo` (range) | `twophase` (range) | `tp/pgo` | `memop` (range) | `mm/tp` | `mm/pgo` |
|---|---:|---:|---:|---:|---:|---:|
| `pulldown-cmark` | 18.09s (17.97–18.12) | 20.06s (19.90–20.17) | **+10.9%** | 19.96s (19.72–19.96) | −0.5% | +10.3% |
| `rust-html-rewriter` | 50.00s (49.92–52.15) | 52.48s (52.02–53.81) | **+5.0%** | 52.65s (51.99–53.52) | +0.3% | +5.3% |
| `rust-compression` | 39.42s (39.37–40.07) | 40.74s (40.55–41.26) | **+3.4%** | 41.09s (40.78–41.82) | +0.9% | +4.2% |
| `regex` (noisy) | 37.87s (36.18–38.65) | 41.07s (37.08–46.19) | +8.4% | 38.62s (38.36–39.80) | −6.0% | +2.0% |
| `rust-json` (noisy) | 29.05s (24.68–29.85) | 32.80s (29.15–33.66) | +12.9% | 28.06s (27.78–30.76) | −14.5% | −3.4% |
| **Geomean (5 apps)** | — | — | **+8.05%** | — | −4.13% | **+3.59%** |

The 3 tight low-variance apps (`pulldown-cmark`, `rust-html-rewriter`, `rust-compression`) show the cleanest signal: `TWOPHASE=1` costs **`+3.4%` to `+10.9%`** CPU compile time on `PLIRON_PGO_USE` builds, and `MEMOP=1` adds **~0%** on top (`−0.5%` to `+0.9%`). Note `twophase` and `memop` run the exact same two-phase inline pass; the `memop` vs `twophase` drops on `regex`/`rust-json` reflect shared-machine load spikes during `twophase` rounds (`regex` rd2 `46.19s`).

### `PLIRON_TRACE_FILE` pass-level breakdown (summed ms across all crates/CGUs, single run)

| App | Config | `inline` | `inline2` | `inline-pgo` | `inline2-pgo` | Phase 2 / backend* | `sroa` | `ic` | `clif_pipe` | `compile` |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `pulldown-cmark` | `pgo` | 1,609 | 277 | 0 | 0 | — | 388 | 97 | 16,916 | 2,572 |
| `pulldown-cmark` | `twophase` | 1,487 | 290 | **351** | **126** | **2.0%** | 366 | 87 | 19,631 | 2,756 |
| `pulldown-cmark` | `memop` | 1,156 | 246 | **343** | **94** | — | 378 | 68 | 13,700 | 1,874 |
| `rust-html-rewriter` | `pgo` | 1,843 | 357 | 0 | 0 | — | 643 | 154 | 35,574 | 5,029 |
| `rust-html-rewriter` | `twophase` | 2,220 | 415 | **456** | **99** | **1.2%** | 762 | 185 | 38,427 | 5,747 |
| `rust-html-rewriter` | `memop` | 2,036 | 391 | **475** | **73** | — | 666 | 187 | 36,417 | 5,387 |
| `regex` | `pgo` | 2,082 | 521 | 0 | 0 | — | 598 | 160 | 32,763 | 5,122 |
| `regex` | `twophase` | 2,175 | 625 | **638** | **178** | **1.9%** | 739 | 208 | 34,155 | 5,064 |
| `regex` | `memop` | 3,365 | 708 | **771** | **207** | — | 1,037 | 236 | 53,768 | 8,055 |
| `rust-json` | `pgo` | 1,695 | 358 | 0 | 0 | — | 470 | 112 | 22,503 | 4,003 |
| `rust-json` | `twophase` | 1,396 | 215 | **374** | **136** | **1.7%** | 504 | 87 | 24,099 | 3,280 |
| `rust-json` | `memop` | 1,319 | 241 | **384** | **125** | — | 604 | 87 | 23,000 | 3,205 |
| `rust-compression` | `pgo` | 1,851 | 508 | 0 | 0 | — | 946 | 177 | 47,802 | 7,683 |
| `rust-compression` | `twophase` | 2,127 | 521 | **487** | **53** | **0.9%** | 1,023 | 174 | 46,879 | 8,299 |
| `rust-compression` | `memop` | 2,298 | 566 | **573** | **73** | — | 1,023 | 182 | 47,932 | 7,965 |

\*`Phase 2 / backend` = `(inline-pgo + inline2-pgo) / (clif_pipe + compile + inl_tot)`.

### Interpretation & flip recommendation
- **It is NOT free, and the cost is mostly NOT the extra inline pass itself**: `inline-pgo` + `inline2-pgo` directly cost only **0.9%–2.0%** of backend time (440–980 ms summed across all crates/CGUs, ~20–30% of phase-1 inline time). The remaining **~2%–9%** CPU compile-time delta comes from **downstream CLIF churn** on the newly inlined callers — even though final linked `.text` *shrinks* (`pulldown-cmark −3.73%`, `regex −1.39%`).
- **Recommendation**:
  - **`PLIRON_PGO_INLINE_TWOPHASE=1`**: Strong candidate for a follow-up flip commit (`DEFAULT_ON`) — **−2.21% exact `Ir` geomean** and **−1.4% to −3.7% `.text`** on `PLIRON_PGO_USE` builds (0% effect on non-PGO builds) at a **~+3.4% to +10.9%** PGO-use CPU compile-time trade (worth re-measuring on an idle host first to pin the exact geomean without loadavg-48 noise). Before or alongside flipping, consider filtering phase 2 to callers that contain profiled hot/warm sites, though most of the cost is downstream CLIF.
  - **`PLIRON_PGO_MEMOP=1`**: Adds **~0%** compile time and **+16 B / +0 B** `.text` over `TWOPHASE=1`, while saving another **−0.13%** geomean (`−356.6k` on `pulldown-cmark`). Safe to leave opt-in until `TWOPHASE` flips, or bundle into `PLIRON_PGO_BUNDLE` once measured across `pgofuzz` + idle-host timing.
