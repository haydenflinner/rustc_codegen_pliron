# 2026-12-21 — Inliner Cost-Model Structural Reform Results

Follow-up to [`2026-12-21-inline-cost-model-design.md`](2026-12-21-inline-cost-model-design.md).
Every experiment ran default-off first under `PLIRON_INLINE_TWOPASS` and `PLIRON_INLINE_POSTSROA`, evaluated across macOS ARM64 (`ctime-v3` 14 crates, `heldout` 8/8, `appbench-ext` 5/5, `placement.py kernels all`) and Linux x86-64 (`big-vps`, `appbench-w11` 8/8).

## Build Provenance

- `10030da1` — `pliron-cfg`: flip `PLIRON_PUNROLL_MAX=2` default-on (pushed prior to design work; macOS gate `160 jobs in 215.7s`).
- `ed262188` — `docs/history/2026-12-21-inline-cost-model-design.md`.
- `fab32275` (orig. `a2edb159`, rebased onto `8a91db57`) — default-off `PLIRON_INLINE_TWOPASS` (`MODE`, `T`, `CALLW`, `WARMCALL`, `SPEC`, `NOSAVE`, `SLOTMEM`, `GROWTH`), `clean_cost_ref_with(..., skip_slotmem)`, and `PLIRON_INLINE_POSTSROA`.
- `f37ac5f3` (orig. `c953e79f`) — enable `specmem = true` on the memoized no-arg `TWOPASS` branch whenever `PLIRON_INLINE_TWOPASS_SPEC=1` (fixed `RandomState::hash_one` 753 → 143 ops, `hmget +50.2% → -0.004%`, `hashmap +18.1% → +0.015%`).
- `cc49c4ac` (orig. `2681e915`) — keep `eff_t` at the unscaled `t` budget for `fanin` in `TWOPASS` (fixed `tiny_skia_2d` `+24.981% → +1.575%`, eliminating 370 `reject (fanin)` on `u16x16::{add,mul}`).
- `d27583c2` — `pliron-cfg`: flip `PLIRON_INLINE_TWOPASS=4`, `MODE=2`, `T=170`, `WARMCALL=0`, `SPEC=1`, `NOSAVE=1`, `SLOTMEM=1` default-on (off switch: `PLIRON_INLINE_TWOPASS=0`).
- `ffcf19cd` — `inline`: update `eff_sn = with` in `PLIRON_INLINE_SPECREF_LEAN` so `fanin` checks the folded size under `TWOPASS`; add `with_twopass_for_test` and pin the 4 legacy raw-cost `carbon_toml_syn` tests (`SPECLEAF`, `SPECLEAF_MODE`, `LEAN_DISC`, `LEAN_FANIN`) off (`21/21` `carbon_toml_syn`, `145/145` `pliron-ir-opt` lib pass).
- `ede033df` — `test.sh`: pin `PLIRON_INLINE_TWOPASS=0` on 3 legacy raw-score stanzas (`closurehint`, `inlinerecself`, `inlinerecx`), matching `closurehint`'s existing `PLIRON_INLINE_LOOPENG_LEAF=0` precedent.

## Summary Verdict (Default-On `sm170_w0` at `cc49c4ac` / `d27583c2`)

| Suite | Metric | Base | `sm170_w0` | Delta |
|---|---|---:|---:|---:|
| macOS ARM64 `heldout` 8/8 (8r) | ins / wall / `__text` | `1.0000x` / `1.0000x` / `0 B` | **`0.9951x` / `0.9964x` / `-14,272 B`** | **`-0.49%` ins, `-0.36%` wall, `-14.3 KB`** |
| macOS ARM64 `appbench-ext` 5/5 | wall / ins / cyc | `1.080x` / `1.083x` / `1.032x` | **`1.018x` / `1.080x` / `1.020x`** | **`-6.2 pp` wall, `-0.3 pp` ins, `-1.2 pp` cyc** |
| macOS ARM64 `kernels` 19/19 | ins/op (`placement.py`) | `0.000%` | **19/19 clean** | `strwork -0.419%`, `chars_ascii -0.076%`, `hmget -0.082%`, `hashmap +0.010%` |
| Linux x86-64 `appbench-w11` 8/8 | `instructions:u` / `.text` | `1.00000x` / `4,686,622 B` | **`0.99786x` / `4,657,082 B`** | **`-0.214%` ins, `-29,540 B` `.text`** |
| `ctime-v3` 14 crates | `CMP` / `MEM` / `SIZ` / wasm | `1.0380` / `1.1016` / `1.1706` / `0 B` | `0.9938` / `1.1126` / `1.1844` / **`+0 B`** | `CMP -4.4 pp`, wasm untouched, `SIZ +1.38 pp` (`num-bigint +25.6 KB`) |

All `appbench-ext` (5/5) and `appbench-w11` (8/8) checksums matched.

### Per-workload `heldout` 8/8 (macOS ARM64, 8r, `cc49c4ac` `fi170`)

| Program | wall | ins | cyc | `__text` delta |
|---|---:|---:|---:|---:|
| `pulldown-cmark` | `1.007x` | `0.998x` | `1.009x` | `-3,072 B` |
| `regex` | `0.991x` | `0.997x` | `1.022x` | `+1,216 B` |
| `rust-json` | `1.006x` | `1.000x` | `1.009x` | `-3,648 B` |
| `rust-html-rewriter` | `0.993x` | `0.991x` | `1.015x` | `-3,264 B` |
| `rust-protobuf` | `1.004x` | `0.974x` | `1.004x` | `+448 B` |
| `rust-compression` | `0.970x` | `0.996x` | `0.999x` | `-10,752 B` |
| `blake3-scalar` | `1.003x` | `1.003x` | `0.987x` | `-384 B` |
| `blind-sig` | `0.998x` | `1.002x` | `1.000x` | `+5,184 B` |
| **geomean / total** | **`0.9964x`** | **`0.9951x`** | `1.0056x` | **`-14,272 B`** |

### Per-workload `appbench-ext` 5/5 (macOS ARM64, 5r, `cc49c4ac` `fi170`)

| Workload | wall vs LLVM | ins vs LLVM | cyc vs LLVM | chk |
|---|---:|---:|---:|---|
| `lz4_roundtrip` | `0.966x` | `1.146x` | `0.990x` | OK |
| `fft_f64` | `1.076x` | `1.060x` | `1.079x` | OK |
| `petgraph_alloc` | `1.075x` | `1.125x` | `1.046x` | OK |
| `bigint_modpow` | `0.990x` | `1.064x` | `1.003x` | OK |
| `chacha_arx` | `0.986x` | `1.012x` | `0.987x` | OK |
| **geomean (5)** | **`1.018x`** | **`1.080x`** | **`1.020x`** | 5/5 OK |

### Per-workload `appbench-w11` 8/8 (Linux x86-64, `big-vps`, `cc49c4ac`)

Base `.text = 4,686,622 B`.

| Workload | `base_ins` | `sm140_w0` | `sm150_w0` | `sm160_w0` | **`sm170_w0`** |
|---|---:|---:|---:|---:|---:|
| `syn_parse` | 2,258,759,010 | `+5.100%` | `+2.878%` | `+0.504%` | `+0.410%` |
| `serde_json` | 708,329,613 | `+3.735%` | `+3.529%` | `-0.146%` | `-0.145%` |
| `toml_roundtrip` | 1,228,519,569 | `+0.078%` | `-0.749%` | `-1.278%` | `-1.283%` |
| `regex_search` | 3,715,192,932 | `+0.008%` | `+0.008%` | `+0.008%` | `+0.008%` |
| `flate2_deflate` | 1,340,418,765 | `+0.024%` | `+0.006%` | `+0.005%` | `+0.104%` |
| `sha256` | 4,954,587,188 | `-2.626%` | `-2.626%` | `-2.626%` | `-2.626%` |
| `tiny_skia_2d` | 294,717,059 | `+1.716%` | `+1.695%` | `+1.695%` | `+1.575%` |
| `hashbrown_100k` | 98,347,715 | `+0.276%` | `+0.774%` | `+0.259%` | `+0.304%` |
| **geomean ins** | `1.00000` | `+1.014%` | `+0.672%` | `-0.204%` | **`-0.214%`** |
| **`.text` delta** | `0 B` | `-142,832 B` | `-104,304 B` | `-47,948 B` | **`-29,540 B`** |

### Native kernels (`placement.py kernels all --copies 2`, `cc49c4ac` `fi170`)

| Kernel | ins/op median | Verdict | cyc/op median |
|---|---:|---|---:|
| `arrayvec` | `+0.019%` | placement | `-0.85%` |
| `chars_alpha` | `-0.000%` | placement | `+0.01%` |
| `chars_ascii` | `-0.076%` | REAL win | `-4.27%` (REAL win) |
| `chars_mixed` | `-0.000%` | placement | `-0.32%` |
| `contains_rng` | `+0.001%` | placement | `-0.04%` |
| `eqbug` | `+0.003%` | placement | `-0.04%` |
| `fib` | `-0.002%` | placement | `-0.35%` |
| `hashmap` | `+0.010%` | placement | `+0.30%` (REAL loss) |
| `hmget` | `-0.082%` | placement | `-0.69%` (REAL win) |
| `iterw` | `-0.016%` | placement | `-0.10%` |
| `matmul` | `-0.002%` | placement | `-0.33%` (REAL win) |
| `nbody` | `-0.006%` | placement | `+0.44%` (REAL loss) |
| `parse_only` | `-0.000%` | placement | `+0.32%` |
| `sieve` | `-0.006%` | placement | `+1.02%` (REAL loss) |
| `sortw` | `+0.054%` | REAL loss | `+0.25%` |
| `strwork` | `-0.419%` | REAL win | `-1.11%` |
| `tokenize` | `-0.000%` | placement | `+0.92%` |
| `varint` | `+0.004%` | placement | `+2.97%` |
| `varint_postcard` | `+0.009%` | placement | `-0.84%` (REAL win) |

## Two Root-Cause Bugs Found and Fixed

### 1. Missing `specmem` on the memoized no-arg `TWOPASS` branch (`f37ac5f3`)

Under `fab32275` (`sm_170_w0`), 17/19 native kernels were flat or better, but `hashmap` regressed `+18.118%` ins and `hmget` regressed `+50.218%` ins.
`PLIRON_REMARKS` showed `RandomState::hash_one` (for `&u64`) rejected with `n=910, calls=0, cost=751, t=510`.
`PLIRON_INLINE_COSTTRACE=hash_one` exposed the exact discrepancy:

- `specmem=false`: `n=753, ncalls=0, memcpy=0/0, fwd=0, stored=0, live=76/76`
- `specmem=true`: **`n=143, ncalls=0, memcpy=5/4, fwd=6, stored=13, live=18/76`** (5.3x reduction from forwarding the fresh hasher's own `len=0` and 4×72 B state copies, with zero callsite constants needed).

`fab32275` only passed `specmem=true` when `args` contained a constant or direct `alloca`. In `k_hmget` / `HashMap::get`, the arguments are references (`&self.hash_builder`, `&key`), so `hash_one` fell into the memoized branch which passed `specmem_env` (`false`). Fixing that branch to use `sm = specmem_env || twopass_spec` eliminated all `hash_one` rejections and turned `hmget` from `+50.218%` to `-0.082%` and `hashmap` from `+18.118%` to `+0.010%`.

### 2. Scaled `eff_t` denominator in `fanin` rejected pure-SIMD leaves (`cc49c4ac`)

On `f37ac5f3` (`c953e79f`), `big-vps` x86-64 `appbench-w11` caught a `+24.981%` regression in `tiny_skia_2d` across all five `TWOPASS` variants (`+23.5%`..`+25.1%`).
`perf record` showed `tiny_skia::wide::u16x16::mul` (`4.28%` self), `u16x16::add` (`2.63%` self), and `load_dst_tail` (`5.19%` self) out of line.
`PLIRON_REMARKS` on `-p tiny-skia` showed **370 `reject (fanin)`, 0 `reject (score)`, 13 `reject (growth)`**:

- `u16x16::add`: `n=133, cost=114 << t=680`
- `u16x16::mul`: `n=149, cost=130 << t=680`

`twopass_threshold` scaled `eff_t` from `1280` down to `680` (`-47%`), while pure 16-lane SIMD leaves only shrank `-13..14%`, inflating `eff_sn / eff_t` by `+62%`. Keeping `eff_t` at the unscaled `t` budget dropped `tiny_skia_2d` from `+24.981%` to `+1.575%`, turning x86-64 `appbench-w11` geomean from `+2.391%` to **`-0.214%`** and `.text` from `-19,232 B` to **`-29,540 B`**.

## Ruled-Out Alternatives

- **`PLIRON_INLINE_POSTSROA=1` (post-SROA second inline pass)**: ruled out. At raw `limit=320`: `ctime-v3 +146,249 B` (`SIZ=1.2078`). Even re-anchored under `tp2_120`: `ctime-v3 +55,525 B` (`SIZ=1.2009`), 6-app heldout `+61,824 B`, `ins 1.0059x`, `cyc 1.0251x` (`rust-json +5.7%` ins / `+14.5%` cyc).
- **`PLIRON_INLINE_TWOPASS_SLOTMEM=0` (blindly skipping local-slot loads/stores)**: ruled out. Hid real un-promoted state-buffer traffic in compression/crypto (`tp2_140_snw0` regressed `rust-compression +4.9%` ins and `blind-sig +13.9 KB`); `SLOTMEM=1` fixed it (`0.994x`).
- **`PLIRON_INLINE_TWOPASS_WARMCALL=1` (charging `CALL_OP_W` on warm calls only)**: ruled out. Although `w1_160c30` (`T=160, CALLW=30`) shrank `ctime-v3 -50,804 B` (`SIZ=1.1720`, `num-bigint +6,884 B`), ignoring cold calls pulled large cold-call dispatchers into real programs on both architectures:
  - macOS ARM64 `heldout` 8/8: `w1_160c30` `+2,816 B` / `1.0024x` ins / `1.0164x` cyc vs `w0_170c20` `-24,640 B` / `0.9983x` ins / `1.0041x` cyc.
  - x86-64 `appbench-w11`: `sm160_w1` `+2.913%` (`hashbrown_100k +5.706%`, `flate2_deflate +1.557%`) and `sm170_w1` `+3.460%` (`syn_parse +4.229%`, `regex_search +3.107%`, `hashbrown_100k +3.054%`) vs `sm170_w0` `+2.391%` (pre-fanin-fix).
- **`PLIRON_INLINE_TWOPASS_CALLW=25/30` with `WARMCALL=0`**: trimmed `num-bigint` (`+16,856 → +12,280 / +13,260 B`) and `ctime-v3` (`-24.3 / -52.2 KB`), but pushed a `rust-compression` call-carrying helper over the threshold (`0.997x → 1.044x / 1.045x` ins).
- **`PLIRON_INLINE=<lower>` global threshold**: breaks wasm because it overrides `small_limit` (`kernels-wasm +6,459 B`, `regex-wasm +3,176 B`). `TWOPASS` only runs when `!small && model`, keeping `ctime-v3` wasm crates at `+0 B`.

## `ctime-v3` Comparison (Before vs After Fanin Fix)

Baseline on `f37ac5f3` (1r): `4,375,357 B`, `CMP=1.0380`, `MEM=1.1016`, `SIZ=1.1706`.
3-round interleaved `ctime-v3` on `f37ac5f3` `w0_170c20`: `CMP=0.981x`, `MEM=1.115x`, `SIZ=1.179x` (`v1 CMP 0.977x`, `v2 CMP 1.002x`).

| Variant | Commit | `total ΔB` | `wasm ΔB` | `syn` | `rx` | `ra` | `mz` | `nb` | `CMP` | `MEM` | `SIZ` |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `sm140_w0` | `f37ac5f3` | `-86,782` | `+0` | `-56,876` | `-15,330` | `-8,376` | `-3,268` | `+3,036` | `1.2256` | `1.1192` | `1.1557` |
| `sm150_w0` | `f37ac5f3` | `-51,318` | `+0` | `-43,836` | `-6,150` | `-5,524` | `-2,596` | `+3,636` | `1.0595` | `1.1280` | `1.1649` |
| `sm160_w0` | `f37ac5f3` | `-19,336` | `+0` | `-27,016` | `-2,924` | `-5,556` | `-3,108` | `+12,088` | `0.9876` | `1.1153` | `1.1729` |
| `sm170_w0` | `f37ac5f3` | `+15,828` | `+0` | `-13,768` | `+2,768` | `+4,380` | `-2,996` | `+16,856` | `0.9870` | `1.1148` | `1.1790` |
| `sm140_w0` | `cc49c4ac` | `-58,478` | `+0` | `-35,052` | `-14,242` | `-8,724` | `-3,268` | `+8,104` | `1.2014` | `1.1175` | `1.1620` |
| `sm150_w0` | `cc49c4ac` | `-17,474` | `+0` | `-20,652` | `-6,086` | `-836` | `-2,596` | `+9,704` | `0.9730` | `1.1134` | `1.1720` |
| `sm160_w0` | `cc49c4ac` | `+21,568` | `+0` | `-3,576` | `-2,876` | `+172` | `-3,108` | `+24,992` | `1.0072` | `1.1190` | `1.1820` |
| `sm170_w0` | `cc49c4ac` | `+37,756` | `+0` | `-5,224` | `+2,672` | `+10,108` | `-2,996` | `+25,632` | `0.9938` | `1.1126` | `1.1844` |

## Open Follow-Up

1. **Tighten `fanin` without regressing `tiny_skia`**: `cc49c4ac` compares `lc.n * n > orig_t * fanin`, which loosened `num-bigint` (`+16.9 → +25.6 KB`) and `regex-automata` (`+4.4 → +10.1 KB`). Comparing `sn * n > orig_t * fanin` (exact base `fanin` test) should keep `tiny_skia` clean while recovering that `+8.8 KB` on `num-bigint` and `+5.7 KB` on `regex-automata`.
2. **Residual `tiny_skia_2d` `+1.575%`** on x86-64 (down from `+24.981%`) — inspect remaining 13 `reject (growth)` remarks in `tiny-skia`.
3. **`blind-sig` `+5,184 B` `__text`** (only heldout binary that grew, flat ins `1.002x`) — check `hmac_sha256`/`hmac_sha512::State::blocks`.

### 3. Stale `eff_sn` in `PLIRON_INLINE_SPECREF_LEAN` under `TWOPASS` (`ffcf19cd`)

macOS `harness/gate.py` on `d27583c2` failed `inline_specref_lean_scores_a_leaf_by_its_lean_size_where_the_site_passes_constants_by_reference` (`carbon_toml_syn`): `PLIRON_INLINE_SPECREF_LEAN` updated `lean_n = with` and `grow = with` (`104`) without updating `eff_sn`, so `fanin` rejected `call_const` / `call_branch` / `call_twice` using the stale `TWOPASS` size (`705`). Setting `eff_sn = with;` inside `if with <= t` fixed `SPECREF_LEAN` + `TWOPASS` together without pinning the test off.

## Dual-Platform Gate

- **macOS ARM64 (`ede033df`)**: `gate: passed — 160 jobs in 79.1s` (`--skip debuginfo`).
- **Linux x86-64 (`big-vps`, `ede033df`)**: `157/158` passed in `270.4s` (`--skip debuginfo`; `unit 251.2s`, `fuzzreg 87.4s`, `optin:cmp3 62.7s`, `wasm_smoke 30.5s` green). Only failure was `rafuzz` (`tools/rafuzz` build failed because `git describe` in the nix wrapper leaked `fatal: cannot describe ...` to `rustc -`'s stdin; `rafuzz` passed on macOS in `29.7s`).
