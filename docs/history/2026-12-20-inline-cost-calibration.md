# `inline.rs` cost-accounting inflation fixes (2026-12-20)

Follow-up to [`2026-12-20-pulldown-inline-cost-attribution.md`](2026-12-20-pulldown-inline-cost-attribution.md), which attributed `pulldown-cmark`'s `PLIRON_INLINE=6000` (`in6k_gr8k`) `-4.72M` ins (`0.940x` ins / `0.945x` wall) win to eight absorbed callees (`escape_html_scalar`, `Vec<u8>::reserve`, `append_text`, `scan_nextline`, `handle_emphasis`, `scan_paragraph_interrupt`, `scan_link_label_rest`, `append_code_text`) and three layers of inline cost inflation:

1. Zero-cost scaffolding ops (`llvm.br`, `llvm.alloca`, `llvm.lifetime.*`) counted in `callee_info`.
2. Pre-`srcfwd2` measurement timing (`inline`/`inline2` run at `src/cgupool.rs:1893-1934`; `srcfwd` runs at `:2115`, `srcfwd2` at `:2331`).
3. `CALL_OP_W=20` charged on panic/cold calls (`PLIRON_INLINE_WARMCALLW` already exists in `pliron-ir-opt/src/inline.rs:3321-3341`, default `"3"` in `pliron-cfg/src/lib.rs:1766`).

Each fix was implemented and evaluated **separately** (no bundling) as a default-off knob, checked against `heldout` (`ab.py --rounds 10`) and `ctime-v3` 14-crate exact text bytes.

## Summary verdict

**Keep `PLIRON_INLINE_WARMCALLW=3` and `PLIRON_INLINE_NOSCAFFOLD=0` (default-off). Do not start Step (2) (post-`srcfwd2` timing) in this round.**

Neither (1) nor (3) separates the `pulldown-cmark` win from code-size bloat cleanly, and neither reaches the main `pulldown-cmark` `in6k` winners under `t=320`:

- **`WARMCALLW=1`** (existing knob) wins `pulldown-cmark` `-0.46M` ins / `-3.1%` cyc and `rust-compression` `-0.46M` ins / `-3.7%` cyc, but bloats `ctime-v3` by **`+72,432 B` (`+1.65%`, geomean `SIZ 1.1895 -> 1.1955`)**, driven by `syn +35,520 B (+4.72%)` and `regex-automata +23,704 B (+3.44%)`.
- **`PLIRON_INLINE_NOSCAFFOLD=1`** (`br + alloca + lifetime`) gets `-0.52M` ins on `pulldown-cmark` (`68.28 -> 67.76M`), but bloats `pulldown-cmark` `__text` by `+11,200 B (+2.85%)` and `ctime-v3` by **`+114,993 B` (`+2.62%`, `SIZ 1.1895 -> 1.2170`, `CMP 1.110x`)**, driven by `syn +6.26%`, `regex-syntax +7.50%`, `serde-json +9.67%`, and `regex-automata +5.68%`.
- **`PLIRON_INLINE_NOSCAFFOLD=2`** (`alloca + lifetime`) bloats `ctime-v3` by **`+36,502 B` (`+0.83%`, `SIZ 1.1895 -> 1.1995`)** (`serde-json +9.06%`, `syn +2.17%`).
- **`PLIRON_INLINE_NOSCAFFOLD=4`** (`br` only) is the cleanest variant: across all 8 `heldout` programs it achieves **ins `0.9966x`, wall `0.9974x`, cyc `0.9933x`, exact `__text` `1.0020x` (`+0.20%`)**, and on `ctime-v3` **`+25,850 B` (`+0.59%`, `SIZ 1.1895 -> 1.1915`, `CMP 0.988x`)**. It still bloats `syn +19,592 B (+2.60%)` and `regex-automata +14,848 B (+2.16%)` and regresses `regex` instructions `+0.50M (+0.80%)`, so it stays default-off for now.

## Step (3): `PLIRON_INLINE_WARMCALLW=1` vs default (`=3`)

Prior note in `docs/history/2026-11-20-ivsr.md:355-384` recorded `WARMCALLW=1` regressing `rust-compression +1.543%` and `blake3 +0.161%`, leading to default `=3`. Re-measured at `a02b02f3`:

### `heldout` 8/8 (`ab.py --rounds 10`, macOS ARM64)

| Program | wall `×` | ins `×` | cyc `×` | `__TEXT` (page-rounded) |
|---|---:|---:|---:|---|
| `pulldown-cmark` | `1.057x` | **`0.993x` (`-0.46M`)** | **`0.969x`** | `+16,384 B` (`507,904 -> 524,288`) |
| `regex` | `0.984x` | `1.001x` | **`0.977x`** | `+16,384 B` (`1,114,112 -> 1,130,496`) |
| `rust-compression` | **`0.969x`** | **`0.992x` (`-0.46M`)** | **`0.963x`** | `+0 B` (`1,622,016`) |
| `rust-html-rewriter` | `1.003x` | `1.008x` | `1.000x` | `+0 B` (`999,424`) |
| `rust-json` | `1.066x` | `0.999x` | `1.020x` | `+16,384 B` (`458,752 -> 475,136`) |
| `rust-protobuf` | `1.000x` | **`0.996x` (`-0.46M`)** | `1.004x` | `+0 B` (`344,064`) |
| `blind-sig` | `0.886x` | `1.001x` | `1.001x` | `+0 B` (`573,440`) |
| `blake3-scalar` | `1.016x` | `1.003x` | `1.015x` | `+0 B` (`311,296`) |

## Step (1): `PLIRON_INLINE_NOSCAFFOLD` (`0..=4`)

Implemented in `pliron-ir-opt/src/inline.rs` via `is_scaffold` inside `callee_info` (default `0`, unit-tested by `callee_info_noscaffold_modes`):

- `1`: skip `BrOp`, `AllocaOp`, `llvm.lifetime.*`
- `2`: skip `AllocaOp`, `llvm.lifetime.*`
- `3`: skip `llvm.lifetime.*`
- `4`: skip `BrOp`

Legality, EH, recursion, and call checks remain untouched. `body_shape_facts` was left unchanged.

### `pulldown-cmark` sweep (`ab.py --rounds 10`, exact `__text` via `size -m`)

| Side | ms | `×` LLVM | instr M | `×` LLVM | cycles M | `×` LLVM | `__text` B | `Δ` vs pliron |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `llvm` | `3.812` | `1.000` | `67.71` | `1.000` | `22.24` | `1.000` | `333,040` | — |
| `pliron` | `3.795` | `0.996` | `68.28` | `1.008` | `22.19` | `0.998` | `393,648` | `0` |
| `ns1` (`br+alloca+lifetime`) | `3.881` | `1.018` | `67.76` | `1.001` | `21.91` | `0.985` | `404,848` | `+11,200 (+2.85%)` |
| `ns2` (`alloca+lifetime`) | `4.015` | `1.053` | `67.96` | `1.004` | `21.85` | `0.983` | `397,104` | `+3,456 (+0.88%)` |
| `ns3` (`lifetime`) | `4.003` | `1.050` | `68.14` | `1.006` | `22.30` | `1.003` | `393,072` | `-576 (-0.15%)` |
| `ns4` (`br`) | `3.889` | `1.020` | `67.58` | `0.998` | `22.12` | `0.995` | `397,104` | `+3,456 (+0.88%)` |

### `ctime-v3` 14-crate exact text bytes (`--runs 1`, release dylib)

| Crate | `base` B | `wcw1` Δ | `ns1` Δ | `ns2` Δ | `ns4` Δ | `wcw1%` | `ns1%` | `ns2%` | `ns4%` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | `37,672` | `+0` | `+448` | `+32` | `-64` | `+0.00%` | `+1.19%` | `+0.08%` | `-0.17%` |
| `kernels-wasm` | `32,411` | `+0` | `+284` | `+304` | `+261` | `+0.00%` | `+0.88%` | `+0.94%` | `+0.81%` |
| `regex-syntax` | `262,480` | `+1,360` | `+19,686` | `+1,618` | `+3,890` | `+0.52%` | `+7.50%` | `+0.62%` | `+1.48%` |
| `regex-wasm` | `242,875` | `+0` | `+3,223` | `-2,812` | `-1,861` | `+0.00%` | `+1.33%` | `-1.16%` | `-0.77%` |
| `syn` | `753,332` | `+35,520` | `+47,192` | `+16,384` | `+19,592` | `+4.72%` | `+6.26%` | `+2.17%` | `+2.60%` |
| `aho-corasick` | `160,860` | `+0` | `+2,000` | `-1,392` | `-816` | `+0.00%` | `+1.24%` | `-0.87%` | `-0.51%` |
| `regex-automata` | `688,110` | `+23,704` | `+39,100` | `+4,092` | `+14,848` | `+3.44%` | `+5.68%` | `+0.59%` | `+2.16%` |
| `gimli` | `52,672` | `+0` | `-48` | `+144` | `-48` | `+0.00%` | `-0.09%` | `+0.27%` | `-0.09%` |
| `serde-derive` | `1,827,504` | `+11,136` | `-7,488` | `+11,712` | `-7,872` | `+0.61%` | `-0.41%` | `+0.64%` | `-0.43%` |
| `serde-json` | `88,620` | `+2,016` | `+8,568` | `+8,032` | `+832` | `+2.27%` | `+9.67%` | `+9.06%` | `+0.94%` |
| `miniz-oxide` | `56,608` | `-2,880` | `-2,528` | `-2,912` | `-2,976` | `-5.09%` | `-4.47%` | `-5.14%` | `-5.26%` |
| `num-bigint` | `170,836` | `+1,576` | `+4,468` | `+1,092` | `-24` | `+0.92%` | `+2.62%` | `+0.64%` | `-0.01%` |
| `unicode-norm` | `4,596` | `+0` | `-32` | `+0` | `-32` | `+0.00%` | `-0.70%` | `+0.00%` | `-0.70%` |
| `futures-util` | `4,596` | `+0` | `+120` | `+208` | `+120` | `+0.00%` | `+2.61%` | `+4.53%` | `+2.61%` |
| **TOTAL** | **`4,383,172`** | **`+72,432`** | **`+114,993`** | **`+36,502`** | **`+25,850`** | **`+1.65%`** | **`+2.62%`** | **`+0.83%`** | **`+0.59%`** |

Geomeans (`ctime-v3`):
- `base`: `CMP=0.9701`, `MEM=1.0940`, `SIZ=1.1895`
- `wcw1`: `CMP=0.9577`, `MEM=1.0905`, `SIZ=1.1955`
- `ns1`: `CMP=1.1096`, `MEM=1.1384`, `SIZ=1.2170`
- `ns2`: `CMP=0.9745`, `MEM=1.1097`, `SIZ=1.1995`
- `ns4`: `CMP=0.9878`, `MEM=1.1128`, `SIZ=1.1915`

### `ns4` (`br` only) on `heldout` 8/8 (`ab.py --rounds 10`, macOS ARM64)

| Program | `pliron` ms / ins M / cyc M | `ns4` ms / ins M / cyc M | ins `ns4/pliron` | exact `__text` Δ |
|---|---|---|---:|---:|
| `pulldown-cmark` | `3.979` / `68.15` / `22.36` | `3.986` / `67.65` / `22.84` | `0.9927 (-0.50M)` | `+3,456 B (+0.88%)` |
| `regex` | `3.058` / `62.63` / `20.32` | `3.044` / `63.13` / `19.55` | `1.0080 (+0.50M)` | `+1,664 B (+0.25%)` |
| `rust-compression` | `2.419` / `56.22` / `15.33` | `2.386` / `56.24` / `15.53` | `1.0004 (+0.02M)` | `-2,048 B (-0.26%)` |
| `rust-html-rewriter` | `5.158` / `110.09` / `25.48` | `5.066` / `109.38` / `25.19` | `0.9936 (-0.71M)` | `+9,728 B (+1.44%)` |
| `rust-json` | `3.256` / `72.50` / `21.61` | `3.318` / `72.55` / `22.38` | `1.0007 (+0.05M)` | `+832 B (+0.24%)` |
| `rust-protobuf` | `5.497` / `103.59` / `35.29` | `5.544` / `101.31` / `34.76` | `0.9780 (-2.28M)` | `-2,752 B (-1.01%)` |
| `blind-sig` | `1.400` / `47.00` / `14.53` | `1.376` / `46.96` / `13.65` | `0.9991 (-0.04M)` | `+448 B (+0.10%)` |
| `blake3-scalar` | `3.163` / `64.60` / `20.33` | `3.175` / `64.65` / `20.43` | `1.0008 (+0.05M)` | `+64 B (+0.03%)` |

Geomeans (`ns4 / pliron`, 8/8): **ins `0.99661` (`-0.34%`), wall `0.99742` (`-0.26%`), cyc `0.99333` (`-0.67%`), exact `__text` `1.0020` (`+0.20%`)**.

## Why none of these reached the 8 `pulldown-cmark` `in6k` winners

`PLIRON_REMARKS` on `pulldown-cmark` (default vs `ns1` vs `ns4`):

| Callee | `def` (`n / calls / warm / cost vs t`) | `ns1` (`br+alloca+lifetime`) | `ns4` (`br` only) |
|---|---|---|---|
| `escape_html_scalar` | `577 / 15 / 3 / 877 vs 320` | `411 / 15 / 3 / 711 vs 320` | `474 / 15 / 3 / 774 vs 320` |
| `Vec<u8>::reserve` | `808 / 15 / 14 / 1108 vs 320` | `575 / 15 / 14 / 875 vs 320` | `703 / 15 / 14 / 1003 vs 320` |
| `append_text` | `467 / 7 / 1 / 607 vs 320` | `386 / 7 / 1 / 526 vs 320` | `413 / 7 / 1 / 553 vs 320` |
| `scan_nextline` | `923 / 5 / 1 / 1023 vs 320` | `530 / 5 / 1 / 630 vs 320` | `600 / 5 / 1 / 700 vs 320` |
| `handle_emphasis` | `2058 / 57 / 4 / 3198 vs 320` | **inlined** (`0 rejects`) | `1789 / 57 / 4 / 2929 vs 320` |
| `scan_paragraph_interrupt` | `440 / 15 / 7 / 740 vs 320` | grew to `822` (`cost=1142`) | grew to `953` (`cost=1273`) |
| `scan_link_label_rest` | `916 / 28 / 8 / 1476 vs 1380` | **inlined** into `scan_link_label` | `691 / 19 / 5 / 1071 vs 1380` (`reject (growth)`) |
| `append_code_text` | `289 / 14 / 6 / 569 vs 320` | `232 / 14 / 6 / 512 vs 320` | `274 / 14 / 6 / 554 vs 320` |

Two structural takeaways:
1. `limit=320` was tuned against raw op counts (including `br`/`alloca`/`lifetime` and `CALL_OP_W=20` on cold calls). Subtracting them uniformly acts like a flat threshold bump across every crate, producing the `syn` and `regex-automata` bloat.
2. Even with all scaffolding removed (`ns1`), five of the eight `in6k` winners still exceed `t=320` (and `escape_html_scalar`'s `15` calls alone add `300` at `CALL_OP_W=20`). Re-aiming `ns4` (`br`-free) with a lower base `limit` so `syn`/`regex-automata` stay flat — or targeting `escape_html_scalar`'s caller loop recognition — is a cleaner follow-up than lowering global cost weights.
