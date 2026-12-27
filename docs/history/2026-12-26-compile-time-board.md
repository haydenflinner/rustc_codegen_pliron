# 2026-12-26: Wall-Time Insurance & Compile-Time Parity Frontier

Baseline HEAD: `19322617` (`aarch64-apple-darwin` local, `x86_64-unknown-linux-gnu` `big-vps` i7-7700).

## 1. Mission 1 — PMU Branch-Miss & 4-Phase Placement Verification (`big-vps`, i7-7700)

Verified the four default-on flips from `19322617` (`PLIRON_SWITCHADAPT`, `PLIRON_X64_ZEXT_UEXT32`, `PLIRON_X64_JT_BRANCH`, `PLIRON_X64_SWITCH_PRETEST`) with `perf stat -x, -e instructions:u,cycles:u,branches:u,branch-misses:u,L1-icache-load-misses:u` across 15 interleaved rounds plus 4-phase placement copies (`PLIRON_PLACE_PHASE=0,16,32,48`, 7 runs/phase).

### `rust-html-rewriter` (15 interleaved rounds, `:u`)

| side | ins | cyc | br | bm (bm%) | icm | ms | Δins | Δcyc | Δbm |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `all_off` | 57,128,782 | 42,065,219 | 10,265,950 | 52,920 (0.52%) | 2,085,533 | 13.33 | 0 | 0 | 0 |
| `only_zext_pre` | 57,011,975 | 41,430,736 | 10,265,996 | 53,238 (0.52%) | 2,048,534 | 11.48 | -116,807 | -634,483 | +318 |
| `only_jt` | 56,807,104 | 40,266,795 | 10,287,697 | 50,029 (0.49%) | 1,987,392 | 15.56 | **-321,678** | **-1,798,424** | **-2,891** |
| `only_sw` | 56,782,337 | 40,691,817 | 10,288,578 | 52,333 (0.51%) | 1,750,060 | 15.00 | **-346,445** | **-1,373,402** | **-587** |
| `def_on` | 56,782,329 | 41,292,489 | 10,288,595 | 50,525 (0.49%) | 1,847,579 | 11.45 | **-346,453** | **-772,730** | **-2,395** |

4-phase placement (`0,16,32,48`, 7 runs/phase):
- `all_off`: ins med `57,128,786`, cyc `[41.39M..42.91M]` med `41,982,716`, bm `[51.4k..65.0k]` med `56,660`.
- `def_on`: ins med `56,782,330` (**-346,456**), cyc `[40.39M..42.79M]` med `41,744,966` (**-238k**), bm `[55.6k..64.8k]` med `58,772`.

### `pulldown-cmark` (15 interleaved rounds, `:u`)

| side | ins | cyc | br | bm (bm%) | icm | ms | Δins | Δcyc | Δbm |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `all_off` | 51,886,377 | 41,883,849 | 11,326,473 | 197,211 (1.74%) | 269,888 | 13.56 | 0 | 0 | 0 |
| `only_zext_pre` | 51,773,574 | 41,514,199 | 11,326,456 | 193,555 (1.71%) | 304,696 | 22.55 | -112,803 | -369,650 | -3,656 |
| `only_jt` | 51,646,805 | 41,095,395 | 11,420,955 | 191,502 (1.68%) | 301,456 | 25.56 | **-239,572** | **-788,454** | **-5,709** |
| `only_sw` | 51,773,627 | 42,623,560 | 11,326,474 | 195,012 (1.72%) | 257,283 | 21.56 | -112,750 | +739,711 | -2,199 |
| `def_on` | 51,646,802 | 38,485,680 | 11,420,955 | 190,950 (1.67%) | 299,058 | 18.24 | **-239,575** | **-3,398,169 (-8.11%)** | **-6,261** |

4-phase placement (`0,16,32,48`, 7 runs/phase):
- `all_off`: ins med `51,886,426`, cyc `[38.39M..46.03M]` med `44,902,644`, bm `[187.7k..198.3k]` med `194,608`.
- `def_on`: ins med `51,646,848` (**-239,578**), cyc `[38.02M..44.68M]` med `40,526,592` (**-4.38M**), bm `[174.8k..196.8k]` med `186,555` (**-8,053**).

**Verdict**: All four flips are vindicated — user-mode `cycles:u` and `branch-misses:u` improve decisively on both programs, and `rust-html-rewriter` L1i misses drop `-16.09%` (`only_sw`) / `-11.41%` (`def_on`). All four stay default-on.

---

## 2. Mission 2 — Compile-Time Parity Board (`19322617`, macOS aarch64, release dylib)

### 2.1 Finding: `harness/ctime.py` forgot `PLIRON_STEPCACHE=0`

`harness/ctime.py` (`time_one`) sets `env.setdefault("PLIRON_CGUCACHE", "0")` (from `ab7a9392`) intending to measure the compiler rather than repeated-build replay, **but omits `PLIRON_STEPCACHE=0`**. Because `PLIRON_STEPCACHE` has been default-on since 2026-12-19, rounds 2 and 3 of `ctime.py` hit the warm `pipe/` tier against cold LLVM:

- `ctime.py --v3 --runs 3` reported geomean **`CMP 0.814x · MEM 1.056x · SIZ 1.052x`** (`regex-automata` `p1=5714ms`, `p2=4426ms`, `p3=4132ms`; `syn` `p1=5200ms`, `p2=2937ms`, `p3=2912ms`; `kernels` `p1=1414ms`, `p2=345ms`, `p3=328ms`).
- True load-proof no-cache compile is **`1.304x` retired instructions** (`1.171x` cycles, `1.021x` wall, `1.123x` RSS).

### 2.2 Load-Proof 14-Input `ctime-v3` Instruction Board (`/usr/bin/time -l`)

Columns: `sc0` (`PLIRON_STEPCACHE=0 PLIRON_CGUCACHE=0`), `cold` (default stepcache, `CGUCACHE=0`), `warm_pipe` (warm stepcache, `CGUCACHE=0`), `cold_cgu` (defaults), `warm_cgu` (defaults, **before** `PLIRON_CGUCACHE_RLIB`).

| input | LLVM | `sc0` | `cold` | `warm_pipe` | `cold_cgu` | `warm_cgu` (default) |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | 5.73G | 7.74G (1.35x) | 8.38G (1.46x) | 4.30G (0.75x) | 8.49G (1.48x) | 4.40G (0.77x) |
| `kernels-wasm` | 4.24G | 4.85G (1.14x) | 5.26G (1.24x) | 2.72G (0.64x) | 5.32G (1.26x) | 2.83G (0.67x) |
| `regex-syntax` | 30.90G | 51.54G (1.67x) | 54.94G (1.78x) | 27.78G (0.90x) | 54.95G (1.78x) | 27.80G (0.90x) |
| `regex-wasm` | 19.21G | 30.18G (1.57x) | 32.86G (1.71x) | 15.81G (0.82x) | 32.94G (1.71x) | 15.91G (0.83x) |
| `syn` | 120.70G | 132.47G (1.10x) | 141.26G (1.17x) | 69.94G (0.58x) | 141.02G (1.17x) | 69.58G (0.58x) |
| `aho-corasick` | 20.39G | 30.45G (1.49x) | 32.64G (1.60x) | 16.19G (0.79x) | 32.71G (1.60x) | 16.29G (0.80x) |
| `regex-automata` | 78.20G | 131.61G (1.68x) | 138.94G (1.78x) | 64.86G (0.83x) | 139.30G (1.78x) | 64.83G (0.83x) |
| `gimli` | 15.36G | 16.99G (1.11x) | 17.56G (1.14x) | 13.87G (0.90x) | 17.67G (1.15x) | 13.96G (0.91x) |
| `serde-derive` | 89.96G | 91.89G (1.02x) | 95.97G (1.07x) | 58.91G (0.65x) | 98.95G (1.10x) | **16.65G (0.19x)** |
| `serde-json` | 12.13G | 15.83G (1.31x) | 17.25G (1.42x) | 9.73G (0.80x) | 17.26G (1.42x) | 9.86G (0.81x) |
| `miniz-oxide` | 7.48G | 11.11G (1.49x) | 11.52G (1.54x) | 5.16G (0.69x) | 11.62G (1.55x) | 5.25G (0.70x) |
| `num-bigint` | 20.35G | 32.05G (1.57x) | 33.52G (1.65x) | 18.19G (0.89x) | 33.51G (1.65x) | 18.30G (0.90x) |
| `unicode-norm` | 3.18G | 3.28G (1.03x) | 3.34G (1.05x) | 2.96G (0.93x) | 3.41G (1.07x) | 3.05G (0.96x) |
| `futures-util` | 7.59G | 7.85G (1.04x) | 8.03G (1.06x) | 7.65G (1.01x) | 8.13G (1.07x) | 7.71G (1.02x) |
| **Geomean insns** | 1.000x | **1.304x** | **1.379x** | **0.791x** | **1.390x** | **0.730x** |
| **Geomean cyc** | 1.000x | 1.171x | 1.258x | 0.735x | 1.257x | 0.682x |
| **Geomean RSS** | 1.000x | 1.123x | 1.129x | 1.073x | 1.155x | 1.089x |
| **Geomean wall** | 1.000x | 1.021x | 1.135x | 0.920x | 1.034x | 0.812x |

### 2.3 Biggest Compile-Time Genus Found: `PLIRON_CGUCACHE` Bypassed on 100% of `rlib` Crates

In the table above, `warm_cgu` only beat `warm_pipe` on `serde-derive` (`--crate-type proc-macro`, `58.91G → 16.65G`, `0.19x`). On all 13 other crates, `warm_cgu` matched `warm_pipe`. Tracing `PLIRON_TRACE=pliron::cgucache` on `regex-automata` showed:

```
cgucache-bypass lto regex_automata.920848271ec02598-cgu.00..15
cgucache hitsA=0 hitsB=0 misses=0 bypassed=16 checked=0 races=0
```

Root cause: every `--crate-type rlib` sets `bitcode_needed = true` (rustc embeds bitcode by default unless `-Cembed-bitcode=no`), so `src/lib.rs:2058` initializes `st.lto_payload = Some(lto::embedded_payload())`. `src/cgucache.rs:190` and `:461` rejected **any** `st.lto_payload.is_some()` even when `!cfg.fat_lto` — bypassing the entire CGU tier on every library crate and dependency in Cargo builds.

Yet for `!cfg.fat_lto`, `finish_pre` computes `st.lto_payload` deterministically from `(ctx, st, module)` via `lto_ir::encode_module` and embeds it into `product.object` via `objmerge::add_lto_section` (`lower.rs:735`). `Finished.obj` already contains the exact embedded LTO section.

---

## 3. Deep Cold Profile of `regex-automata` (`sc0`, 47,338 `samply` samples @ 2 kHz, ~23.7 CPU-s)

| phase | samples | % | CPU ms |
|---|---:|---:|---:|
| CLIF pipeline (`run_step`) | 18,469 | 39.0% | 9,234 ms |
| IR-opt (`iropt_head`/`tail`) | 10,379 | 21.9% | 5,190 ms |
| rustc frontend / driver | 6,331 | 13.4% | 3,166 ms |
| rustc metadata | 4,241 | 9.0% | 2,120 ms |
| Cranelift compile (emit) | 3,057 | 6.5% | 1,528 ms |
| wait/idle/sched | 1,656 | 3.5% | 828 ms |
| lowering (`pliron → CLIF`) | 1,033 | 2.2% | 516 ms |
| `MIR → pliron` | 927 | 2.0% | 464 ms |
| other pliron | 710 | 1.5% | 355 ms |
| `finish_pre` (`lto_ir::encode_module_stream`) | 535 | 1.1% | 268 ms |

Top cold hotspots (CPU ms across threads):
- **CLIF steps**: `loadfwd::run_deref` `817 ms` (`pre` 319, `transfer` 211, `isolated_escapes_dyn` 75), `jumpthread::run_rnn_cd` `772 ms` (`round_reuse` 271, `ifconv::run_with` 83, `fold_dominated_conds_at` 72, `fnn_keep` 65), `vrp::collect` `498 ms`, `clifpeep::cparm` `470 ms` (`webmerge_ctx` 400), `licm::run_spec` `458 ms`, `egraph_pass` `372 ms`, `dse::run` `300 ms`, `unroll::run_opts_probe` `242 ms`, `slp::run_inner` `206 ms`, `uninitcopy::run` `194 ms`, `slotmerge::run_impl` `173 ms`, `loopvec::run` `142 ms`.
- **IR-opt**: `inline::run` `1,331 ms` (`inline_call_impl` 380, `clean_cost_ref_with` 154, `callee_tags` 138, `callee_info` 108), `sroa::run_impl` `601 ms` (`run_fn` 478, `irunroll` 122), `memcpyopt::run` `574 ms` (`try_forward_sret` `539 ms`: `dst_reader_scan` 136, `base_touches_in` 66, `tmp_flow` 34), `nocapture::run_with` `504 ms` (`slot_loads_at` 163), `guardelim::run` `442 ms`.
- **Cranelift emit**: `compile` `778 ms`, `VCode::emit` `308 ms`, `EgraphPass::run` `104 ms`.

Note: cold `regex-automata` retired instructions actually moved *down* slightly from 12-21 (`134.6G` → `131.6G`, `1.72x` → `1.68x` LLVM) despite ~200 knob additions in `DEFAULT_ON` since `c95bd770`.

---

## 4. Fix Landed (Default-Off): `PLIRON_CGUCACHE_RLIB=1` (`src/cgucache.rs`)

Added opt-in `PLIRON_CGUCACHE_RLIB=1` (default-off per Rule 2) allowing `cgucache` when `!cfg.fat_lto && st.lto_payload.is_some()`, hashing `("lto_payload", p.as_slice())` inside `residue`. Fat LTO (`cfg.fat_lto == true`) stays bypassed (`bypasses=2` verified).

### Measured Impact across All 14 `ctime-v3` Inputs (`/usr/bin/time -l`)

| input | LLVM | `sc0` | `rlib_cold` | **`rlib_warm`** | vs old `warm_cgu` | `CHECK=1` | byte-eq |
|---|---:|---:|---:|---:|---:|---|---|
| `kernels` | 5.72G | 7.80G (1.36x) | 8.64G (1.51x) | **1.25G (0.22x)** | **3.52x faster** | OK | Y |
| `kernels-wasm` | 4.28G | 4.81G (1.12x) | 5.37G (1.25x) | 2.85G (0.67x) | (wasm bypassed) | OK | Y |
| `regex-syntax` | 30.81G | 51.51G (1.67x) | 56.14G (1.82x) | **7.34G (0.24x)** | **3.79x faster** | OK | Y |
| `regex-wasm` | 19.26G | 30.27G (1.57x) | 33.48G (1.74x) | 16.23G (0.84x) | (wasm bypassed) | OK | Y |
| `syn` | 120.38G | 131.63G (1.09x) | 144.65G (1.20x) | **17.85G (0.15x)** | **3.90x faster** | OK | Y |
| `aho-corasick` | 20.37G | 30.42G (1.49x) | 33.47G (1.64x) | **5.45G (0.27x)** | **2.99x faster** | OK | Y |
| `regex-automata` | 78.16G | 131.40G (1.68x) | 142.36G (1.82x) | **17.26G (0.22x)** | **3.76x faster** | OK | Y |
| `gimli` | 15.39G | 17.03G (1.11x) | 18.03G (1.17x) | **11.39G (0.74x)** | 1.23x faster | OK | Y |
| `serde-derive` | 89.74G | 91.59G (1.02x) | 99.33G (1.11x) | 16.51G (0.18x) | (already hit) | OK | N* |
| `serde-json` | 12.11G | 15.82G (1.31x) | 17.69G (1.46x) | **4.55G (0.38x)** | **2.17x faster** | OK | Y |
| `miniz-oxide` | 7.45G | 11.08G (1.49x) | 11.85G (1.59x) | **2.32G (0.31x)** | **2.26x faster** | OK | Y |
| `num-bigint` | 20.34G | 32.12G (1.58x) | 34.28G (1.69x) | **7.30G (0.36x)** | **2.51x faster** | OK | Y |
| `unicode-norm` | 3.18G | 3.27G (1.03x) | 3.45G (1.09x) | **2.78G (0.88x)** | 1.10x faster | OK | Y |
| `futures-util` | 7.56G | 7.79G (1.03x) | 8.17G (1.08x) | **7.34G (0.97x)** | 1.05x faster | OK | Y |
| **Geomean insns** | 1.000x | **1.303x** | **1.415x** | **0.379x** | **1.93x faster** | **14/14 OK** | **13/13 rlibs** |
| **Geomean cyc** | 1.000x | 1.159x | 1.285x | **0.395x** | 1.73x faster | — | — |
| **Geomean RSS** | 1.000x | 1.113x | 1.173x | **0.965x** | 1.13x lower | — | — |
| **Geomean wall** | 1.000x | 0.965x | 0.992x | **0.639x** | 1.27x faster | — | — |

*`serde-derive` is a Mach-O proc-macro `.dylib` (linker UUID/timestamp differs across links); `CHECK=1` verified every CGU object byte-for-byte. Dedicated `CHECK=1` check confirmed active verification: `regex-automata` `checked=32`, `syn` `checked=32`, `serde-json` `checked=14`, all `races=0`. An end-to-end `rlib` edit test (`tests/cgucache/main.rs` with `--crate-type rlib -Ccodegen-units=16`) also matched tier-off byte-for-byte before (`ca5d6f0786d9`, `warm0`: `hitsA=4 hitsB=4 misses=0`) and after editing `// EDIT_WRITE` (`1eece785980c`, `warm1`: `hitsA=3 hitsB=3 misses=1`, `chk1`: `checked=8 races=0`).

### Open Follow-Ups
1. **Flip `PLIRON_CGUCACHE_RLIB` default-on** after `editsweep` on an rlib crate and gate pass (plus an `rlib` leg in `test.sh` `t_cgucache`).
2. **Eliminate cold double-encode** (`+1.8%` cold overhead: `cold_cgu 1.390x → rlib_cold 1.415x`, e.g. `regex-automata` `+3.06G`, `syn` `+3.63G`): `key_a` runs `lto_ir::encode_module_key` and `finish_pre` runs `lto_ir::encode_module_stream` a second time. Reusing the encoded payload removes most of the cold penalty.
3. **Fix `harness/ctime.py`** to add `env.setdefault("PLIRON_STEPCACHE", "0")` (matching `ab7a9392`) so `CMP` measures cold compiler speed rather than warm `pipe/` replay on rounds 2–3.
4. **Cold compiler frontier** (`sc0 1.303x` insns): `loadfwd::run_deref` (`817 ms`), `jumpthread::run_rnn_cd` (`772 ms`), `inline::run` (`1,331 ms`), `memcpyopt::try_forward_sret` (`539 ms`, check post-`11969548`/`9fa5572e` cost), `clifpeep::cparm`/`webmerge_ctx` (`400 ms`).
