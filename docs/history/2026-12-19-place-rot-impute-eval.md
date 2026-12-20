# 2026-12-19: `PLIRON_PLACE_ROT=1` and `PLIRON_PLACE_IMPUTE=1` Evaluation (Verdict: Keep Both Default-Off)

Evaluated at **`8c34f688`** (code tip of `origin/main`, which already includes `166eafa7` — empty-header `layout_cost` fix + opt-in `PLIRON_PLACE_IMPUTE=1` — and default-on `PLIRON_PLACE_MERGE=5` from `309b1cf7`) using prebuilt clean release dylibs on both `big-vps` x86-64 (`/root/pliron-cb-x64`) and macOS `aarch64` (`auk`).

## Summary Verdict

| Knob | Verdict | Why |
|---|---|---|
| `PLIRON_PLACE_ROT=1` | **Keep default-off** | Bigger on every suite (`+0.11%` to `+0.43%` `.text`), flat instructions (`0.9996x`–`1.0018x`), **loses `+1.59%` cycles on `aarch64` `heldout` (8/8 worse)**, loses `+6.35%` cycles on x86-64 PGO `heldout`, and the single-phase `-5.73%` x86-64 `appbench` win **evaporates under 4-phase `PLIRON_PLACE_PHASE`** (`1.0032x`, 0 wins / 7 overlap / 1 real loss `hashbrown_100k +4.97%`). |
| `PLIRON_PLACE_IMPUTE=1` | **Keep default-off (reject)** | Non-PGO byte-identical (`16/16`), but when `PLIRON_PGO_FREQ` is active it **blows up `rust-html-rewriter`'s frequency model 4× on both architectures** (`11.24M → 45.24M` x86-64, `8.85M → 45.48M` aarch64; `transfers/block 0.43 → 0.91`), regressing cycles `+9.9%` (x86-64) and `+11.7%` (aarch64). |
| `scan_containers` `SCALE_CAP` | **Explained (no rotation fix)** | Still unrotated with `166eafa7`. `b72` (`count=146`, **cold**, emitted out-of-line at `oi=72`) loops back to empty header `b36` (`count=56,844`); `package()` clamps `scale = SCALE_CAP = 4096.0`, creating `64.5M` phantom backward jumps from a `146`-exec cold block. |
| **Bonus: `PLIRON_PLACE_MERGE=5`** | **Live `aarch64` PGO bug on `main`** | On `aarch64` `pulldown-cmark` PGO (`PLIRON_PGO_FREQ=1`), **`MERGE=0..4` all pass (`rc=0`) and only `MERGE=5` (default) panics** (`parse.rs:2938:50: byte range starts at 7823 but ends at 0`). Also reproducible with `PLIRON_STEPCACHE=0` and `PLIRON_ALIGN=0 PLIRON_ALIGNFT=0`. `regex` also fails under `aarch64` `pgo`/`pgo-rot`. |

## 1. Non-PGO Byte-Identity (`PLIRON_PLACE_IMPUTE=1` vs default)

**PASS (16/16 byte-identical)**:
- `big-vps` x86-64 `appbench`: `sha256` match (`1672410a4fb3`).
- `big-vps` x86-64 `heldout` (7/7 buildable; `rust-protobuf` lacks `protoc`): **7/7 match**.
- macOS `aarch64` `heldout` (8/8): **8/8 match**.

## 2. x86-64 `appbench` (8 apps, non-PGO, `big-vps`)

`.text` (`size -A`): `llvm 2,845,687 B`, `base 3,177,015 B`, `rot 3,187,127 B` (`+10,112 B`, `+0.32%`).

Single-phase (`PLIRON_PLACE_PHASE=0`, 7 interleaved rounds, 8/8 matching LLVM checksums) showed an apparent huge win (`cyc 0.9427x`, `l1i 0.8712x`, `ins 1.0013x`). Re-running under **4-phase `PLIRON_PLACE_PHASE=0,16,32,48`** (3 interleaved rounds each) proved it was **pure alignment luck**:

| Workload | Single-phase `cyc` | 4-phase `cyc` | `base` range (M) | `rot` range (M) | Verdict | 4-phase `ins` | 4-phase `l1i` |
|---|---:|---:|---|---|---|---:|---:|
| `syn_parse` | 0.9226 | 0.9964 | 2165.0–2193.8 | 2137.7–2191.4 | overlap | 0.9995 | 0.9966 |
| `serde_json` | 0.9773 | 0.9960 | 610.5–640.5 | 618.3–632.1 | overlap | 0.9995 | 1.0784 |
| `toml_roundtrip` | 0.9872 | 1.0051 | 1024.8–1060.3 | 1033.8–1071.2 | overlap | 1.0003 | 1.0515 |
| `regex_search` | 0.9564 | 0.9990 | 2135.5–2249.1 | 2148.3–2310.3 | overlap | 0.9995 | 0.9858 |
| `flate2_deflate` | 0.8960 | 1.0006 | 1316.3–1375.7 | 1321.2–1346.3 | overlap | 1.0009 | 1.0166 |
| `sha256` | 0.8369 | 0.9842 | 2327.5–2382.1 | 2303.7–2404.4 | overlap | 1.0000 | 0.9320 |
| `tiny_skia_2d` | 0.9088 | 0.9961 | 154.8–174.1 | 157.8–158.7 | overlap | 0.9988 | 0.9889 |
| `hashbrown_100k` | 1.0747 | **1.0497** | 113.0–114.7 | 115.1–123.5 | **LOSS** | 0.9988 | 0.6163 |
| **Geomean (8)** | **0.9427** | **1.0032** | — | — | — | **0.9997** | **0.9463** |

4-phase `branches`: `1.0026x`; `branch-misses`: `0.9922x`.

## 3. x86-64 `heldout` (7 apps, `big-vps`, `callgrind` exact `Ir` + 5-round `perf stat`)

All 42 runs `ok: True`. (`rust-protobuf` failed build due to missing `protoc`.)

| App | `rot/base` `Ir` / `sz` / `cyc` | `pgo-rot/pgo` `Ir` / `cyc` | `pgo-imp/pgo` `Ir` / `cyc` | `pgo-ri/pgo` `Ir` / `cyc` |
|---|---|---|---|---|
| `pulldown-cmark` | `0.9975` / `-240` / `1.0020` | `1.0007` / `0.9923` | `1.0002` / `1.0046` | `0.9992` / `0.9164` |
| `rust-html-rewriter` | `0.9990` / `+2496` / `0.7385` | `1.0001` / `1.0461` | `1.0001` / `1.0989` | `1.0002` / `1.0476` |
| `rust-json` | `0.9992` / `+1072` / `0.6351` | `0.9994` / `1.4083` | `1.0000` / `1.0739` | `1.0000` / `1.0967` |
| `regex` | `1.0066` / `+992` / `1.0821` | `1.0000` / `1.0646` | `0.9999` / `0.9918` | `0.9999` / `0.9369` |
| `rust-compression` | `0.9963` / `+3856` / `0.9665` | `0.9999` / `0.9440` | `1.0000` / `0.9878` | `0.9999` / `0.9325` |
| `blake3-scalar` | `1.0000` / `+0` / `0.9779` | `1.0000` / `0.9902` | `1.0000` / `0.9810` | `1.0000` / `0.9965` |
| `blind-sig` | `0.9984` / `+576` / `0.9718` | `1.0003` / `1.0580` | `0.9994` / `1.0477` | `1.0007` / `1.0403` |
| **Geomean (7)** | `Ir 0.9996` / `sz 1.0016` / `cyc 0.8969` (`bm 0.9649`, `l1i 1.0193`) | `Ir 1.0001` / `sz 1.0011` / **`cyc 1.0635`** (`bm 1.0350`, `l1i 0.9262`) | `Ir 1.0000` / `sz 1.0001` / **`cyc 1.0256`** (`bm 1.0026`, `l1i 0.9096`) | `Ir 1.0000` / `sz 1.0012` / `cyc 0.9932` (`bm 1.0418`, `l1i 0.9072`) |

Note the huge single-phase `rust-json` swing (`0.6351x` non-PGO vs `1.4083x` PGO for `< 0.1%` `Ir`) — confirms `i7-7700` single-phase cycles are heavily alignment-sensitive.

### `layout_score.py` highlights (x86-64)
- `pulldown-cmark`: `pgo` `266.76M` (`0.496`, jumps `65.89M` / `65.50M` bwd) → `pgo-rot` `266.76M` (`0.496`, jumps `65.87M` / `65.44M` bwd) → `pgo-imp` `277.16M` (`0.518`, br `66.36M → 78.00M`).
- `rust-html-rewriter`: `pgo` `11.24M` (`0.430`, jumps `1.11M`, br `3.72M`) → `pgo-rot` `11.27M` (`0.422`, jumps `0.93M`, br `3.83M`) → **`pgo-imp` `45.24M` (`0.907`, jumps `0.71M`, br `40.33M` / `38.45M` bwd; `Lexer` alone `26.57M` vs floor `2,657`)**.
- `rust-json`: `pgo` `9.62M` (`0.448`, jumps `3.12M`) → `pgo-rot` identical → `pgo-imp` `7.42M` (`0.364`, jumps `0.21M`, br `2.49M` — still slower: `cyc 1.0739x`).
- `regex`: `pgo` `4.87M` (`0.379`, jumps `0.32M`) → `pgo-rot` `4.87M` (`0.378`) → `pgo-imp` `4.53M` (`0.383`, jumps `0.15M`).

## 4. `aarch64` `heldout` (8 apps, macOS, 5-round `/usr/bin/time -l`)

`rot/base` (8/8 `ok: True`): **`ins 1.0018x`, `cyc 1.0159x`, `ns 1.0161x`, `sz 1.0043x`** (every single app larger and slower in cycles).

| App | `rot/base` `ins` / `cyc` / `sz` | `pgo-rot/pgo` `ins` / `cyc` | `pgo-imp/pgo` `ins` / `cyc` | `pgo-ri/pgo` `ins` / `cyc` | `pgo` ok? |
|---|---|---|---|---|---|
| `pulldown-cmark` | `0.9989` / `1.0087` / `+704` | *(invalid: `pgo` panicked)* | *(invalid: `pgo` panicked)* | *(invalid: `pgo` panicked)* | **`False`** (`imp` `True`) |
| `rust-html-rewriter` | `1.0095` / `1.0117` / `+2496` | `0.9869` / `1.0344` | `1.0033` / **`1.1167`** | `0.9958` / `1.0917` | `True` |
| `rust-json` | `0.9979` / `1.0107` / `+1984` | `0.9987` / `1.0093` | `1.0014` / `1.0100` | `0.9975` / `0.9923` | `True` |
| `regex` | `1.0104` / `1.0146` / `+4672` | *(invalid: `pgo` failed)* | *(invalid: `pgo` failed)* | *(invalid: `pgo` failed)* | **`False`** (`imp` `True`) |
| `rust-compression` | `0.9964` / `1.0402` / `+8000` | `0.9985` / `1.0166` | `0.9996` / `1.0054` | `0.9997` / `1.0088` | `True` |
| `blake3-scalar` | `1.0033` / `1.0001` / `+192` | `1.0030` / `0.9972` | `1.0003` / `0.9877` | `1.0010` / `0.9651` | `True` |
| `blind-sig` | `0.9991` / `1.0114` / `+2240` | `1.0002` / `0.9925` | `0.9993` / `0.9834` | `1.0008` / `0.9798` | `True` |
| `rust-protobuf` | `0.9992` / `1.0302` / `+192` | `1.0003` / `1.0287` | `1.0002` / `1.0301` | `1.0006` / `1.0443` | `True` |

`aarch64` `rust-html-rewriter` `layout_score` reproduced the exact same `PLIRON_PLACE_IMPUTE=1` blowup: `8.85M` (`0.419`) → **`45.48M` (`0.903`, `40.30M` taken branches vs `2.84M`)**.

## 5. `scan_containers` Root Cause (`PLIRON_PLACE_DEBUG=scan_containers`, x86-64 `pgo-rot`)

```
place: b35 count=56698 freq=0.278    loop=Some(0)       -> 36@1.00
place: b36 count=56844 freq=1136.701 loop=Some(6) empty -> 37@1.00
place: b37 count=146   freq=1136.811 loop=Some(5)       -> 38@1.00 42@0.00
place: b38 count=146   freq=1136.698 loop=Some(5)       -> 39@1.00 53@0.00
place: b39 count=146   freq=1136.584 loop=Some(5)       -> 72@1.00 40@0.00
place: b40 count=0     freq=0.114    loop=Some(5)       -> 41@0.97 55@0.03
place: b41 count=146   freq=0.110    loop=Some(5)       -> 37@1.00
place: b72 count=146   freq=1136.470 loop=Some(6) cold  -> 36@1.00
```

`b36..b41` stays `[36, 37, 38, 39, 40, 41]` even with `166eafa7`. The `64.5M` backward jumps reported by `layout_score.py` are **100% synthetic**: `b72` is a `cold` block executed `146` times (emitted out-of-line at `oi=72`) with `b39 -> b72@1.00` (since `b40` ran `0` times) and `b72 -> b36@1.00`, causing `package()` to hit `SCALE_CAP = 4096.0` and inflate `146` executions into `freq = 1136.470` (`258.2M` phantom block executions). The same `SCALE_CAP` amplification is what `PLIRON_PLACE_IMPUTE=1` triggers on `rust-html-rewriter`.

## 6. Bonus Finding: `PLIRON_PLACE_MERGE=5` `aarch64` PGO Miscompile

On macOS `aarch64` (`8c34f688`), `pulldown-cmark` under `PLIRON_PGO_USE` panics:
`pulldown-cmark-0.8.0/src/parse.rs:2938:50: byte range starts at 7823 but ends at 0`

Bisect matrix (`pulldown-cmark` `aarch64`, same `pliron.prof`):
- `PLIRON_STEPCACHE=0`: **FAIL (`rc=101`)**
- `PLIRON_PGO_FREQ=0`: **OK (`rc=0`)**
- `PLIRON_PGO_FREQ=1`: **FAIL (`rc=101`)**
- `PLIRON_PGO_FREQ=2`: **OK (`rc=0`)**
- `PLIRON_PGO_FREQ=1 PLIRON_PLACE=0`: **OK (`rc=0`)**
- `PLIRON_PGO_FREQ=1 PLIRON_PLACE_MERGE=0..4`: **ALL OK (`rc=0`)**
- `PLIRON_PGO_FREQ=1 PLIRON_PLACE_MERGE=5` (default): **FAIL (`rc=101`)**
- `PLIRON_PGO_FREQ=1 PLIRON_PLACE_MERGE=5 PLIRON_ALIGN=0 PLIRON_ALIGNFT=0`: **FAIL (`rc=101`)**
- `PLIRON_PGO_FREQ=1 PLIRON_CLOSELATCH=0` / `LOOPFT=0` / `EQPROB=0`: **ALL FAIL (`rc=101`)**
- `PLIRON_PGO_FREQ=1 PLIRON_PGO_INLINE=0` / `PLIRON_PGO_COLDSITE=0` / `PLIRON_PLACE_IMPUTE=1`: **OK (`rc=0`)** (masks via different inlining/block order)

`regex` also returned `ok: False` under `aarch64` `pgo` / `pgo-rot` (`ins 62.3M → 42.7M`) and `ok: True` under `pgo-imp` / `pgo-rot-imp`. Needs dedicated triage (route to `mem-siz` or lower default `PLIRON_PLACE_MERGE` until root-caused).

## Recommendation

- Leave both `PLIRON_PLACE_ROT` and `PLIRON_PLACE_IMPUTE` default-off; do not flip either.
- Do **not** spend effort on `scan_containers` rotation — the `64.5M` figure is a `SCALE_CAP` cold-block artifact (same root cause as `IMPUTE`'s `45M` blowup).
- Triage the default-on `PLIRON_PLACE_MERGE=5` `aarch64` PGO miscompile on `pulldown-cmark` and `regex`.
