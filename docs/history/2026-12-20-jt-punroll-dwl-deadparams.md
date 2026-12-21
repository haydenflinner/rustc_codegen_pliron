# `jumpthread` × `punroll`, `PLIRON_PUNROLL_MAX=2`, and `decompress_with_limit` param-duplication fix (2026-12-20)

Build provenance:
- Baseline: `5e838d61` (`target/release/librustc_codegen_pliron.dylib`, warm release build identical in code to `6d8557cf`; `PLIRON_PROFILE=release`).
- Fix: `09a49f11` (`jumpthread: add default-off PLIRON_JT_REUSE_PARAM to stop repair param duplication`), flipped default-on in `f5c64f15` (`pliron-cfg: enable PLIRON_JT_REUSE_PARAM by default`).
- Note on `big-vps` x86-64 verification: ran in a clean detached worktree at `f5c64f15` (`target/release/librustc_codegen_pliron.so`), leaving `~/rustc_codegen_pliron` untouched.

---

## 1. `jumpthread × punroll` duplication audit (`miniz-oxide::HuffmanOxide::optimize_table`)

Earlier kill-switch runs showed `PLIRON_JUMPTHREAD=0` + `PLIRON_PUNROLL=0` = `51,388 B` (identical to `PLIRON_JUMPTHREAD=0` alone — 100% overlap of `punroll`'s `-3,824 B`).

**Verdict: NOT duplication — enablement.**
- `jumpthread` runs **first** and shrinks `optimize_table` by `-145` blocks / `-227` insts (`1,751 insts`, `196 blks`).
- Under `PLIRON_JUMPTHREAD=0`, `punroll` performs **0 transforms** on `optimize_table` (final: `161 blks / 823 insts`, `3,456 B`).
- Under default (`jumpthread` on), that CFG simplification exposes loop shapes that `punroll` expands from `971 → 1,786` insts (`+815 insts`, `+127 blks`), followed by `splink` (`+242 insts`), final `300 blks / 1,605 insts` (`5,632 B`).

---

## 2. `miniz-oxide::decompress_with_limit` `-4,912 B` `SROA=0` root cause & fix (`PLIRON_JT_REUSE_PARAM`)

### Root cause
`SROA=1` had **425 fewer CLIF instructions** (`2,671` vs `3,096`), yet emitted **1,228 more ARM64 instructions** (`15,184 B` vs `10,272 B`, `+4,912 B`), almost entirely `regalloc2` spills:
- Default (`SROA=1`): `frame = 0x250`, `sp_ld = 781`, `sp_st = 798`, `max = 60` params on `block1488` (the `br_table` FSM loop header).
- `SROA=0`: `frame = 0x140`, `sp_ld = 163`, `sp_st = 188`, `max = 9` params (`block0`).

Tracing `PLIRON_CLIF=decompress_with_limit PLIRON_CLIF_STEPS=1 PLIRON_STEPCACHE=0 PLIRON_TRACE=pliron::dump=info` caught the exact mechanism:
```
after jumpthread     blks=168 totp=1005 max=50(block1488)
after edgespec       blks=113 totp= 311 max=19(block1488)
after mergechain     blks=229 totp= 595 max=19(block1488)
after jtr0..jtr7     blks=229 totp= 600..635 max=24..59(block1488)  (+5 params/round!)
final                blks= 81 totp= 256 max=60(block1488)
```
In `pliron-clif-opt/src/jumpthread.rs`, `round`'s export `repair` path unconditionally called `func.dfg.append_block_param(e.s, ty)` for every value `w` in `needed` without checking whether `e.s` already carried `w`.
- `block10` (the dispatch merge block) carries 5 params `(v6623, v6799, v6975, v8427, v8647)` and feeds `block1488`.
- Every `jtr` round threaded another arm (`block45`, `block243`, `block242`, ...) through `block10 -> block1488` and blindly appended 5 more duplicate params, rewriting `reg`'s back-edges into a 22-stage live shift register of `(v8427, v8647)` and `(v6623, v6799, v6975)`.
- Because each stage fed the previous stage, all 45 extra params were technically live — so `deadp` (`remove_dead_params_bl`) correctly kept them.

### Fix (`09a49f11` default-off, `f5c64f15` default-on)
Before calling `append_block_param(e.s, ty)` for `w` (index `wi` in `needed`), check existing params `p = block_params(e.s)[j]` (not already reused, same type, not itself in `needed`) for exact match on:
1. `term -> e.s` (at `ti`): existing arg at `j` resolves to `w`.
2. Retargeted edge `e.args`: `arg_eq(e.args[j], e.args[orig_n + wi])`.
3. Every `extra` edge `(q, dj)`: existing arg at `j` matches `e.eargs[k][wi]` (exact `Value` match or matching `Iconst` immediate; also checks `domtree.block_dominates(e.s, qb)` when `qb` is in `reg`).

Reused values still populate `to.insert(w, p)` so `reg` rewrites uses of `w` to `p`, and are omitted from appended params and `term`/`extra`/`e.args` extensions.

Regression test: `jumpthread::tests::jt_repair_reuses_existing_param` (fails with `reuse=false`: `s` grows `> 2` params; passes with `reuse=true`: `s` stays at `2` params and verifies).

Off switch: `PLIRON_JT_REUSE_PARAM=0`.

### Measured results
| Metric | Before | After (`PLIRON_JT_REUSE_PARAM=1`) | Delta |
|---|---:|---:|---:|
| `miniz-oxide` `decompress_with_limit` | `15,184 B` | `9,808 B` | **`-5,376 B` (`-35.4%`)** *(464 B smaller than `SROA=0`)* |
| `decompress_with_limit` max params | `60` (`block1488`) | `10` (`block1594`) | `-50` |
| `decompress_with_limit` `sp_ld / sp_st` | `781 / 798` | `200 / 192` | **`-1,187` spills (`-75.2%`)** |
| `decompress_with_limit` stack frame | `0x250` | `0x120` | **`-304 B` (`-51.4%`)** |
| `ctime-v3` `miniz-oxide` `.text` | `56,592 B` | `51,216 B` | **`-5,376 B` (`-9.50%`)** |
| `ctime-v3` 14-crate `SIZ` geomean | `1.1896` | `1.1811` | **`-0.85` pts** *(13/14 crates `+0 B`)* |
| `ctime-v3` `MEM` geomean | `1.1205` | `1.1194` | `-0.11` pts |
| `aho-corasick` compile time (3 runs) | `0.829s` | `0.722s` | flat/faster |
| Heldout `rust-compression` `__text` | `780,080 B` | `775,280 B` | **`-4,800 B`** *(other 7 binaries `+0 B`)* |
| Heldout `rust-compression` (15 rounds) | `2.544 ms` / `56.53M` ins / `16.17M` cyc | `2.465 ms` / `56.55M` ins / `15.75M` cyc | **`0.969x` wall / `1.000x` ins / `0.974x` cyc** |
| `wasmbench.wasm` size | `111,239 B` | `111,239 B` | `+0 B` |
| `big-vps` x86-64 `appbench-w11` `.text` | `4,710,522 B` | `4,699,570 B` | **`-10,952 B`** *(all 8 checksums match)* |
| `big-vps` x86-64 `flate2_deflate` insns | `1,343,088,303` | `-0.138%` | win *(rest within `[-0.002%, +0.010%]`, `hashbrown_100k +0.351%`)* |

### Verification (`f5c64f15`)
- `cargo test -p pliron-clif-opt --lib jumpthread::tests`: `11 passed, 0 failed`.
- `target/release/clif-check report target/corpus/std --check` with `PLIRON_JT_REUSE_PARAM=1 PLIRON_VERIFY=full`: `4,075 fns — 3,632 ok, 443 inconclusive, 0 fail` (only `miniz_oxide::inflate::core::decompress_with_limit` changed: `blks 439 -> 442`, `insts 2206 -> 2206`).
- macOS ARM64 `harness/gate.py --skip debuginfo`: **`passed — 160 jobs in 76.7s`**. *(Note: macOS `lldb --batch` `debuginfo` leg wedged hitting `gtimeout 120` per breakpoint.)*
- Linux x86-64 `big-vps` `harness/gate.py --jobs 4`: **`passed — 159 jobs in 915.0s`** (all legs including `unit`, `fuzzreg`, `rafuzz`, `wasm_smoke`, `lto`, `poison:*`, `optin:*`).

---

## 3. `PLIRON_PUNROLL_MAX=2` flip evaluation

| Suite | Metric | Default (`8`) | `PLIRON_PUNROLL_MAX=2` | Delta |
|---|---|---:|---:|---:|
| `ctime-v3` (14 crates) | `SIZ` geomean | `1.1879` | `1.1829` | **`-4,686 B`**, 0 crates grew (`miniz-oxide -2,000 B`, `regex-automata -1,264 B`, `serde-json -624 B`) |
| Heldout (8/8) | total `__text` | — | — | **`-12,416 B`** (`rust-compression -10,432 B`, `regex -1,408 B`, `rust-json -576 B`, 5 ties); wall `0.9905x`, cyc `0.9945x`, ins `1.0011x` |
| Combined `+ JT_REUSE_PARAM=1` | `rust-compression` `__text` | `780,080 B` | `764,784 B` | **`-15,296 B`** *(exact sum of `-4,800` + `-10,496`)*, wall `0.972x`, cyc `0.980x`, ins `1.003x` |
| `bench/wasm` (`--perturb=8`) | `wasmbench.wasm` size | `111,239 B` (`1.129x`) | `109,088 B` (`1.107x`) | **`-2,151 B` (`-1.93%`)** |
| `bench/wasm` (`--perturb=8`) | 16-kernel geomean | `0.959x` (Dec 20 audit) | **`0.934x`** | `chars_ascii` `-1.1% [-2.6%..19.7%]` (vs `+59.0%` audit), zero regressions |
| `placement.py kernels all --copies 2` | 19 native kernels exact insns/op | baseline | all within **`[-0.035%, +0.013%]`** | `sortw +0.002%` ins / `-0.274%` cyc (earlier `COUNT=3` `Sortw` blip was noise) |
| `appbench-ext` symbol diff | symbols changed | — | `7` symbols | **0 `petgraph` symbols changed** (`hashbrown::RawTableInner::rehash_in_place -16 B`, `drift::sort -304 B`, `BigUint::sub -208 B`, `RadersAlgorithm -688 B`) |
| `big-vps` x86-64 `appbench-w11` | `.text` (on top of `reuse`) | `4,699,570 B` | `4,693,714 B` | **`-5,856 B`**, `flate2_deflate -0.115%` (vs `-0.138%`), `tiny_skia_2d +0.085%` (vs `+0.001%`) |

**Verdict: Verified clean win on both native and wasm — ready to flip as a standalone `DEFAULT_VALUES` commit (`("PLIRON_PUNROLL_MAX", "2")`) with its own dual-platform gate run.** Not flipped in this branch to keep `PLIRON_JT_REUSE_PARAM` isolated and obey Rule 1 (no un-gated flip to `main`).
