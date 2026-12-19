# 2026-12-19: PGO `memcpy` Size Specialization & `PLIRON_SLP_NOALIAS` Verdicts

Dispatch: `task_4b9a9e009c66` (branch `haydenflinner/big-ideas-investigation`).

## 1. Harness Upgrades Landed on `main` (`f11102f2`)

Cherry-picked `harness/placement.py` (phase-paired median `%`, bootstrap
95% CI, exact sign-flip permutation p-value, rough 80%-power MDE `%`) and
`harness/ctime.py` (opt-in `--llvm-cache PATH` / `--refresh-llvm`) onto
`origin/main` as **`f11102f2`**.
- Harness sanity check: `paired +0.498% [+0.481..+0.510] p=0.0078 (n=8, MDE~0.016%)`.
- `python3 -I harness/quick.py --base 01574690 --tier 0`: **4/4 passed in 53.6 s**.
- Compiler-affecting spikes stay on this branch only.

## 2. `PLIRON_SLP_NOALIAS=1` — VERDICT: DO NOT FLIP (keep on branch)

Exact prevalence census across **9,368 real pre-pipeline CLIF functions**
(`big-vps`), counting blocks with `>= 2` same-root stores on one
function-level `noalias` entry parameter (`na \ scoped_na`) interleaved
with a load/store on a *different* `na \ scoped_na` entry parameter:

| corpus | total fns | `>= 2` entry-`noalias` | interleaved across 2 entry-`noalias` |
|---|---:|---:|---:|
| `std` | `4,350` | `1,418 (32.6%)` | **`2 (0.05%)`** (`Ipv6Addr::bitor_assign`, `bitand_assign`) |
| `corpus-rx` | `3,047` | `1,069 (35.1%)` | **`0 (0.00%)`** |
| `corpus-ex` | `1,971` | `535 (27.1%)` | **`0 (0.00%)`** |
| **total** | **`9,368`** | `3,022 (32.3%)` | **`2 (0.02%)`** |

Because only `0.02%` of real functions match this shape (literally the
`Ipv6Addr` bit-assign trait impls), it is **not worth** pipeline cost or
flip risk on `main`. Leaving `PLIRON_SLP_NOALIAS=1` default-off on
`haydenflinner/big-ideas-investigation` (`1b941313`) as reference.

## 3. PGO `memcpy` Size Specialization — VERDICT: BUILD (top PGO prize)

### A. What LLVM Actually Specializes (`probe2`, `nightly-2026-10-22` AArch64)

Measured with `-Cprofile-generate` / `llvm-profdata` / `-Cprofile-use`
(95% dominant size, 5% size 200):

| function | hot size | LLVM `MemOPSize` bucket | specialized? | emitted hot path |
|---|---:|---:|---|---|
| `cpy_7` | `7` | `7` (exact `0..=8`) | **YES** | `cmp x2, #7; b.ne slow; ldr/str w + ldur/stur w, #3` |
| `cpy_12` | `12` | `9` (range `[9..=15]`) | **NO** | `bl _memcpy` (missed by LLVM bucketing!) |
| `cpy_24` | `24` | `17` (range `[17..=31]`) | **NO** | `bl _memcpy` (missed by LLVM bucketing!) |
| `cpy_64` | `64` | `64` (exact boundary) | **YES** | `cmp x2, #64; b.ne slow; 2× ldp/stp q` |
| `cpy_128` | `128` | `128` (exact boundary) | **YES** | `cmp x2, #128; b.ne slow; 4× ldp/stp q` |
| `set_16` | `16` | `16` (exact boundary) | **YES** | `cmp x1, #16; b.ne slow; movi.16b; str q` |
| `set_64` | `64` | `64` (exact boundary) | **YES** | `cmp x1, #64; b.ne slow; movi.16b; 2× stp q` |
| `cmp_7` | `7` | `7` | **NO** | `memcmp` opt is off by default |

**Key edge over LLVM**: tracking **exact** top-4 `(size, count)` pairs
(empty slot checked by `count == 0`, so `size == 0` works too) catches
`12`, `24`, `40`, `48`, and every other exact hot size that LLVM's
`MemOPSize` interval bucketing drops.

### B. Real-World `pulldown-cmark` `MemOPSize` Profile (`llvm.profdata`)

Total profiled memop executions: **179,938** across 11 functions:
- `escape_html_scalar` (`108,621` calls):
  - site 3 (`42,391`): **`sz=4`: `36,842` (`86.9%`)**, `sz=6`: `10.1%`, `sz=5`: `3.0%`
  - site 2 (`35,610`): `sz=1`: `21.7%`, `sz=2`: `18.5%`, `sz=3`: `17.4%` (`1..=3` = `57.6%`)
  - site 1 (`30,620`): `sz=1`: `27.3%`, `[33..63]`: `15.5%`, `sz=7`: `12.6%`, `[17..31]`: `11.6%`
- `slice::ends_with` (`54,651` calls, `memcmp`): **`sz=1`: `100.0%`**
- `slice::starts_with` (`14,741` calls, `memcmp`): `sz=2`: `54.9%`, `sz=1`: `45.1%`
- `String::push_str` (`1,050` calls): `sz=1`: `75.2%`, `sz=2`: `24.8%`
- `escape_href` (`634` calls): `sz=1`: `74.3%`

Why this hits our `small_copy_or_call` (`lower.rs:9880-9960`): today we
always test `[16..32]` first, then `<16`, `>=8`, `>=4`, `!=0`, paying
**4 branches** to reach `sz=4` and **5 branches + 3 loads/stores + 3 ALU
ops** for `sz=1`, whereas a single `if n == hot_sz` guard takes **1 branch**.

### C. Measured 6-Program Held-Out LLVM `memop-opt` Upside (`nightly-2026-10-22`, 5 interleaved rounds)

| program | plain insns | LLVM `pgo/plain` (insns / cycles) | LLVM `memop-opt` delta (insns) | LLVM `memop-opt` delta (cycles) | memop sites |
|---|---:|---:|---:|---:|---:|
| `pulldown-cmark` | `66.8M` | `0.9052i / 0.9122c` | **`-1.30M (-2.10%)`** | **`-1.01%`** | 56 |
| `rust-html-rewriter` | `104.0M` | `0.9320i / 0.9038c` | **`-1.92M (-1.95%)`** | **`-1.81%`** | 191 |
| `rust-compression` | `56.7M` | `0.9678i / 1.0094c` | **`-0.26M (-0.46%)`** | `-8.01%` | 26 |
| `rust-json` | `72.7M` | `0.9200i / 0.9246c` | **`-0.22M (-0.33%)`** | `-2.87%` | 86 |
| `regex` | `62.5M` | `0.9559i / 1.0137c` | `-0.10M (-0.16%)` | `+3.58%` (noise) | 206 |
| `blake3-scalar` | `63.8M` | `0.9962i / 1.0192c` | `+0.05M (+0.08%)` | `+4.83%` (noise) | 26 |

(`rust-protobuf` and `blind-sig` failed plain build under the scratch
manifest.) **Geomean exact-instruction win: `-0.82%`**, representing
**14–28% of LLVM's entire PGO instruction gain** on the programs where
PGO pays most (`pulldown-cmark`: `-1.30M` of `-6.3M`;
`rust-html-rewriter`: `-1.92M` of `-7.1M`; `rust-compression`: `-0.26M`
of `-1.8M`). Text/parser workloads in the 8-app suite (`toml_roundtrip`,
`serde_json`, `syn_parse`, `regex_search`) match the same `12.9–13.0%`
`small_copy_or_call` prevalence measured in `corpus-rx` / `corpus-ex`.

### D. Minimal Default-Off Collection Spike (`PLIRON_PGO_MEMOP=1`)

Implemented on branch `haydenflinner/big-ideas-investigation` (leaving
`PLPROF01` / `PLPROF02` / `Ext` / wasm extractor completely unchanged):
- `tools/pliron-prof-rt/src/lib.rs`: `__pliron_prof_memop(site, size)`
  (4 exact `(size, count)` slots + overflow, empty slot = `count == 0`).
- `tools/pliron-prof/src/lib.rs`: `MemopSite`, `MemopMap`, `MEMOP_MAGIC`
  (`PLMEM01\0`), `serialize_memop_trailer()`, `parse_memop_trailer()`,
  mirror hook `__pliron_prof_memop`, and unit tests (**2/2 passed**).
- `pliron-ir-opt/src/pgo.rs`: `memop_on()`, `MemopSite` (with
  `dominant(min_count, min_pct)`), `memop_sites()`, `record_memop()`,
  `parse_memops()`, and unit test (`pliron-prof-rt` `cargo check
  --release` with `-Cpanic=abort` passed in 0.11 s; `pliron-ir-opt
  --lib pgo` passed 1/1).

### E. Next Step to Land End-to-End

1. Add a separate `MemopHdr` (`PLMEMHDR`) + `__pliron_prof_memop_register`
   in `pliron-prof-rt` / `pliron-prof` and wire `pgo::memop_on()` in
   `src/cgupool.rs` (only emitting when `PLIRON_PGO_MEMOP=1`).
2. Tag `st.memop_hints` on the intrinsic call op during `pgo::load` so
   hints survive inlining/SROA, and emit one guarded exact-width fast path
   (`if n == hot_sz`) at the top of `lower.rs::small_copy_or_call` for
   `dominant(min_count=32, min_pct=50)` and `hot_sz <= 128`.
3. Measure on `pulldown-cmark`, `rust-html-rewriter`, and `appbench`
   (`PLIRON_PGO_USE`) before flipping default-on inside the PGO bundle.
4. Separate bonus investigation: `slice::ends_with` (`54,651` calls,
   100% `sz=1`) and `slice::starts_with` (`14,741` calls, `sz=1/2`) are
   `memcmp` — specializing `memcmp` for `sz == 1`/`2` under PGO is an
   additional opportunity LLVM leaves off by default.
