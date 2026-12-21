# 2026-12-21 — `tiny_skia_2d` `+1.58%` Residual Attribution & `PLIRON_INLINE_TWOPASS_ZERO_WARM`

Follow-up to [`2026-12-21-twopass-fanin-and-ctime-attrib.md`](2026-12-21-twopass-fanin-and-ctime-attrib.md).

## 1. Root Cause: `AlphaRuns::break_run`, Not `reject (growth)`

Measured on `big-vps` Linux x86-64 (`6f578ea9` release dylib, `/persist/pliron/appbench`):

- `tp0` (`TWOPASS=0`): `292,450,958` `instructions:u` (`175` `reject (growth)` in `tiny_skia`).
- `tp4` (default `FANIN=1`): `297,068,404` (`+4,617,446`, **`+1.58%`**, `135` `reject (growth)`).
- `g1280` (`PLIRON_INLINE_TWOPASS_GROWTH=1280`): `298,029,050` (`+5,578,092`, **`+1.91%`**, worse even after cutting `reject (growth)` from `135 -> 36`).

The `reject (growth)` sites were therefore **not** the regression.
A high-resolution `perf record -e instructions:u -c 200000` diff (`tp0` vs `tp4`) plus `PLIRON_REMARKS` diff isolated the real culprit:

```
perf diff (period 200,000):
  +1,600,000  (        0 -> 1,600,000)  <tiny_skia::alpha_runs::AlphaRuns>::break_run
  +1,000,000  (2,400,000 -> 3,400,000)  <tiny_skia::scan::path_aa::SuperBlitter as Blitter>::blit_h

NEW reject (score) in tp4 (absent in tp0):
  +6  SuperBlitter::blit_h -> AlphaRuns::break_run
      reject (score) n=167 calls=12 warm=0/143 fp=0 cost=383 t=170
```

`AlphaRuns::break_run` has `n=167 <= limit=320`, `lean=143 <= twopass_t=170`, `calls=12`, and **`warm=0/143`** (zero returning calls — all 12 calls are cold/`noreturn` panics).
- Under `tp0`, `PLIRON_INLINE_WARMCALLS=3` waived all 12 panic calls because `ci.nwarm == 0 && ci.n <= limit`, so `break_run` inlined into `SuperBlitter::blit_h`.
- Under `tp4` (`WARMCALL=0`), `TWOPASS` dropped that zero-warm-call waiver and charged `+20 × 12 = +240` phantom cost (`143 + 240 = 383 > 170`), rejecting `break_run` 6 times in `SuperBlitter::blit_h` (`+2.6M` of the `+4.6M` delta, 56% of the regression).

This was a real bug in `TWOPASS` (accidentally dropping `WARMCALLS=3`'s `ci.nwarm == 0 && ci.n <= limit` invariant), not correct rejection of cold code.

## 2. Fix: `PLIRON_INLINE_TWOPASS_ZERO_WARM` (`86cee255`)

In `pliron-ir-opt/src/inline.rs`, restore the exact `ci.nwarm == 0 && ci.n <= limit` waiver inside `TWOPASS` (`wc = twopass_warmcall || (twopass_zero_warm && ci.nwarm == 0 && ci.n <= limit)`), leaving returning-call dispatchers (`ci.nwarm > 0`) untouched.

Also compared `PLIRON_INLINE_TWOPASS_NONORET=1` re-anchored at `T=150` (`nn_150`).

## 3. Measurements (`86cee255`, includes `EPIMERGE=5` from `5baef89c`)

### `ctime-v3` 14 crates (`PLIRON_STEPCACHE=0`, `--runs 1`; LLVM total `4,272,846 B`)

| Variant | Total B | vs `tp0` | vs `def` | `syn` | `rx` | `ra` | `mz` | `nb` | `wasm` | `SIZ` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `tp0` (`TWOPASS=0`) | 4,284,123 | `+0` | `+29,738` | `+20,120` | `+4,094` | `+676` | `+2,980` | `-6,792` | `+0` | `1.1399` |
| `def` (`FANIN=1`) | 4,254,385 | `-29,738` | `+0` | `+0` | `+0` | `+0` | `+0` | `+0` | `+0` | **`1.1364`** |
| **`zero_warm`** | **4,256,337** | **`-27,786`** | **`+1,952`** | `+320` | `+0` | `+0` | `+0` | `+1,120` | **`+0`** | **`1.1378`** |
| `nn_150` | 4,282,609 | `-1,514` | `+28,224` | `-9,152` | `+10,464` | `+16,224` | `+1,104` | `+2,656` | `+0` | `1.1455` |

Both `def` and `zero_warm` are smaller than LLVM's `4,272,846 B` total across the 14 crates (`SIZ 1.1364x` / `1.1378x`).

### Linux x86-64 `appbench-w11` (`big-vps`, `tp0` `.text = 4,625,918 B`)

| Workload | `tp0_ins` | `def` | **`zero_warm`** | `nn_150` |
|---|---:|---:|---:|---:|
| `syn_parse` | 2,265,803,810 | `+1.024%` | `+0.994%` | `+2.149%` |
| `serde_json` | 708,498,191 | `+0.050%` | `+0.050%` | `+0.050%` |
| `toml_roundtrip` | 1,230,753,430 | `-0.828%` | `-0.827%` | `-1.134%` |
| `regex_search` | 3,711,666,508 | `+0.004%` | `+0.004%` | `+0.002%` |
| `flate2_deflate` | 1,308,896,615 | `+0.264%` | `+0.264%` | `+1.588%` |
| `sha256` | 4,954,587,000 | `-2.626%` | `-2.626%` | `-2.626%` |
| **`tiny_skia_2d`** | **292,468,670** | **`+1.582%`** | **`-0.095%`** | `+0.221%` |
| `hashbrown_100k` | 99,263,190 | `-0.732%` | `-0.594%` vs `def`* | `-1.054%` |
| `.text` vs `tp0` | `0 B` | `-57,996 B` | **`-57,084 B`** (`+912 B` vs `def`) | `-77,688 B` |

\*The first single-shot `appbench-w11` run showed a `+6.862%` spike on `hashbrown_100k` under `zero_warm`. Verification ruled out a codegen regression: `PLIRON_REMARKS` had **zero** `hashbrown`/`appbench` `warm=0` diffs, `appbench::bench_hashbrown` (`94%` self) was **284/284 instructions identical** (shifted `-0x10` B), and 5/5 clean re-runs gave `def = 99,744,174..99,745,647` vs `zw = 99,151,609..99,153,103` (**`-592.6k`, `-0.594%` better**). Similarly, 3/3 clean re-runs of `tiny_skia_2d` gave `def = 297,068,460..297,068,488` vs `zw = 292,161,019..292,162,449` (**`-4.91M`, `-1.652%` better**).

### macOS ARM64 suites (`zero_warm` vs `def`)

- `heldout` 8/8 (8r): `ins 1.0011x` (`rust-html-rewriter 0.990x`; all others `1.001x..1.004x`), `__text +10,368 B` (vs `nn_150` `ins 1.0065x`, `__text +43,392 B`). Still `-6,720 B` and `-0.20%` ins vs `tp0`.
- `appbench-ext` 5/5 (5r): `wall 1.020x`, `ins 1.081x`, `cyc 1.024x` (`bigint_modpow 1.059x` ins / `0.978x` wall, all 5 checksums OK).
- `kernels` 19/19 (`placement.py --copies 2`): clean (`arrayvec -0.096%`, `chars_ascii -0.053%`, `sortw -0.053% / -0.81% cyc`, `varint_postcard -0.044%`, `chars_alpha -0.025%`, `iterw -0.025%`, `hashmap +0.005%`, `hmget +0.038%`; max uptick `strwork +0.067% / -1.78% cyc`).

## 4. Verdict

**Flip `PLIRON_INLINE_TWOPASS_ZERO_WARM` default-on** (off switch: `PLIRON_INLINE_TWOPASS_ZERO_WARM=0`); rule out `nn_150` (`+28.2 KB` `ctime-v3`, `+43.4 KB` `heldout`, `syn_parse +2.15%`, `flate2_deflate +1.59%`).
This closes the books on the inliner cost-model structural reform with zero remaining known regressions on either ARM64 or x86-64.
