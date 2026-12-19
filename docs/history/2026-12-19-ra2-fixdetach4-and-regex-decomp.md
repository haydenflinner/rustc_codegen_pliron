# 2026-12-19: `regex-automata` gap decomposition and `PLIRON_RA2_FIXDETACH=4` default-on

Lane: `vendor/regalloc2` spill/move quality (`task_51456a7e7e37`).

## 1. Three-layer decomposition of the `regex-automata` gap

Measured on matched functions (`llvm-objdump -d -C`, `-O -C embed-bitcode=no`):

| Layer | Architecture | Effect | Location |
|---|---|---|---|
| 1. `licm.rs::promote_loc` flushing 8 promoted slots on 35–37 cold/panic exits | aarch64 / x64 | `PLIRON_LICM_PROMOTE=0`: matched **`-3,777` arm64 / `-3,389` x64** insns; `PikeVM::search_imp` `4,610 -> 3,520` (arm64) / `4,185 -> 3,734` (`st_sp 516 -> 114`, x64); `which_overlapping_imp` `4,569 -> 3,308` (arm64) / `4,106 -> 3,121` (`st_sp 490 -> 107`, x64); `ld_sp` delta on x64 falls `+2,032 -> +743` (`-63%`) | `pliron-clif-opt/src/licm.rs:2175-2200` (not edited in this lane; follow-up: skip exit store-back on noreturn/cold exits or gate promotion on exit count/pressure) |
| 2. `PLIRON_X16=1` scratch save/restore (`str x16, [sp, #-0x10]!` / `ldr x16, [sp], #0x10`) | aarch64 only (`0` on x64) | `1,636` insns whole-crate (`1,194` matched, `3.9%` of matched delta; `dense_from 128`, `sparse_from 124`); `695/818` (`85%`) fire on `add_off % 16 == 8` `ldr q` / `str q`. `PLIRON_X16=0` saves net **`-1,601` insns (`-6,404 B`)** for only `+121 ld_sp, +46 st_sp` | `vendor/cranelift-codegen/src/isa/aarch64/inst/emit.rs:132-160` (not edited per lane constraint; flagged for coordinator) |
| 3. `vendor/regalloc2` fixed-def detachment (`PLIRON_RA2_FIXDETACH=4`) | aarch64 + x64 | Cuts **`mov_reg -1,945 (-11.5%)`**, `tot -2,347` on arm64 `regex-automata`; shrinks **6/6** native `ctime-v2` crates monotonically on both arches | `vendor/regalloc2/src/ion/fixdetach.rs`, landed default-on in `278335ed` |

Also noted (unmodified): in `PikeVM::search_imp` with `PLIRON_LICM_PROMOTE=0`, `160` of the remaining `254` `st_sp` on aarch64 are `16` copies of a 256-byte `ByteSet` vector initialization (`[sp, #0x50..0x110]`), not regalloc2 spills. In `util::determinize::next`, `pliron` has `36` `bl` calls vs LLVM's `15`.

Also noted (unmodified): diagnostic knob `PLIRON_RA2_POSTOPT_STATS=1` panics with index out of bounds at `vendor/regalloc2/src/ion/postopt.rs:509:60` (`len 208, index 208`).

## 2. `PLIRON_RA2_FIXDETACH=4` (`b33773a6`, flipped default-on in `278335ed`)

Splitting `PLIRON_RA2_FIXDETACH=1` into `=2` (use-only) vs `=4` (def-only: entry args + call results), `=5` (entry-inst defs only), and `=6` (non-entry defs only) showed the win came entirely from detaching fixed *definitions*, while the use-only half (`=2`) caused both the `regex-automata` regression (`+364` insns) and the `miniz_oxide::compress_inner` regression (`1,270 -> 1,284`).

### `regex-automata` (aarch64) & `miniz_oxide::compress_inner`

| Mode | `ra_tot` | `delta` | `mov` | `ld_sp` | `st_sp` | `compress_inner` |
|---|---:|---:|---:|---:|---:|---|
| `0` (old def) | 182,444 | +0 | 16,976 | 17,826 | 14,466 | 1,270 (m76/l60/s19) |
| `1` (all) | 180,589 | -1,855 | 15,363 (-1,613) | 17,753 | 14,576 | 1,289 (m81/l61/s20) |
| `2` (use-only) | 182,808 | +364 | 17,270 (+294) | 17,859 | 14,478 | 1,284 (m83/l60/s19) |
| **`4` (def-only)** | **180,097** | **-2,347** | **15,031 (-1,945)** | **17,753** | 14,508 | **1,270 (m70/l60/s19)** |
| `5` (entry-only) | 180,552 | -1,892 | 15,265 (-1,711) | 17,780 | 14,562 | 1,270 (m70/l60/s19) |
| `6` (non-entry def) | 182,020 | -424 | 16,718 (-258) | 17,790 | 14,447 | 1,270 (m76/l60/s19) |

### Native `ctime-v2` size deltas (`PLIRON_RA_CHECK=1` clean on all 12 builds)

- **aarch64**: **`-25,804 B` (`-0.93%`)**, 6/6 monotonic — `kernels -216`, `regex-syntax -2,660`, `syn -10,172`, `aho-corasick -1,820`, `regex-automata -9,528`, `gimli -1,408`.
- **x86-64**: **`-11,216 B` (`-0.36%`)**, 6/6 monotonic — `kernels -275`, `regex-syntax -551`, `syn -5,400`, `aho-corasick -296`, `regex-automata -4,409`, `gimli -285`.
- **wasm**: `kernels-wasm` and `regex-wasm` byte-identical.

### Runtime & verification

- **x86-64 `appbench` PMU** (5 interleaved rounds vs LLVM, 8/8 checksums OK, measured on `pliron-wt-memsiz` base `7eda90ef`): `.text` `3,254,039 -> 3,242,999 B` (`-11,040 B`), geomean instructions `1.0070x -> 1.0055x` (`-0.15%`: `syn_parse -0.11%`, `serde_json -0.24%`, `toml_roundtrip -0.29%`, `regex_search -0.20%`, `flate2_deflate +0.34%`, `sha256 0.00%`, `tiny_skia_2d -0.21%`, `hashbrown_100k -0.50%`), geomean cycles `0.9882x -> 0.9800x` (`-0.83%`: `regex_search -3.73%`, `hashbrown_100k -2.05%`, `flate2_deflate -1.55%`, `syn_parse -0.71%`, `tiny_skia_2d -0.58%`, `serde_json -0.46%`).
- **aarch64 `placement.py kernels --copies 8 --stat min`**: 19/19 clean (`sortw -0.077%` and `strwork -0.169%` real insn wins; `chars_mixed +0.004%` noise floor; remaining 16 placement).
- **`rafuzz`**: seeds `3100000..3140000` (10k each for `=4`, `=5`, `=6`, `=4 MAX=100`): 0 failures, 0 unallocatable.
- **Regression test**: `pliron-clif-opt/tests/fixdetach_def.rs` (mode `0`: `mov=29 sp=8 tot=70`; mode `4`: `mov=25 sp=8 tot=66`).
- **Gate**: 158/159 on full `harness/gate.py`, plus `slotpromlt` green (`3.6s`) after adding `PLIRON_RA2_FIXDETACH=0` to `_ra_off` in `test.sh:572` (matching `REGION`/`SPILLHOIST`/`POSTOPT`/`SLOTPAIR`).

## 3. Recommended next levers (separate tasks)

1. **`pliron-clif-opt/src/licm.rs::promote_loc`**: skip store-back on noreturn/cold exits and/or gate scalar promotion on `(exit count, register pressure)` — largest single remaining `st_sp`/`ld_sp` win (`-3.4k` to `-3.8k` insns on `regex-automata` on both arches).
2. **`vendor/cranelift-codegen` `PLIRON_X16`**: either flip `PLIRON_X16=0` on aarch64 or ensure 16-byte stack alignment for vector-copied slots (`85%` of scratch push/pops are `off % 16 == 8` `ldr q`/`str q`). Net `-1,601` insns (`-6,404 B`) on `regex-automata`.
3. **Copy-chain forwarding in `vendor/regalloc2`**: `684` intrablock `mov d, s` copy chains (`4.3%` of all `mov_reg` in `regex-automata` noprom).
4. **Diagnostic fix**: `vendor/regalloc2/src/ion/postopt.rs:509:60` OOB panic under `PLIRON_RA2_POSTOPT_STATS=1`.
