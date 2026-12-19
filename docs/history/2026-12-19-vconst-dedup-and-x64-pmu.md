# 2026-12-19 — `PLIRON_VCONST_DEDUP=1` and `regex-automata` / x64 PMU findings

## 1. `PLIRON_VCONST_DEDUP=1` (`bc7b04a0`, `0f90a929`; `=0` off, all targets)

- **Cause**: `PikeVM::search_imp` and `PikeVM::which_overlapping` each
  contained `832 B` (`208` words) of `<unknown>` inline constant-pool bytes
  from 16 identical copies of the same 64-byte `ByteSet` literal
  (`2,640 B` across `regex-automata`). `VCodeConstants::insert`
  (`vendor/cranelift-codegen/src/machinst/vcode.rs`) deduplicated `Pool`,
  `WellKnown`, and `U64` entries, but pushed every
  `VCodeConstantData::Generated` unconditionally (`vconst_from_immediate`,
  `emit_u128_*_const`, x64 wide-vector masks).
- **Fix**: added `generated_uses: HashMap<ConstantData, VCodeConstant>` and
  `insert_generated(data, dedup)` (O(1) amortized; default on `=0` off).
- **Measurements** (AArch64, 5 non-stub `ctime-v2` crates, `-C codegen-units=1`,
  debug dylib): **`-5,216 B`**, 0 regressions:
  - `regex-automata`: `644,592 -> 641,744 B` (`-2,848 B`; `<unknown>`
    `2,640 -> 672 B`)
  - `syn`: `736,316 -> 734,460 B` (`-1,856 B`)
  - `regex-syntax`: `265,308 -> 264,796 B` (`-512 B`)
  - `kernels`, `gimli`: `+0 B`
- **Verification**:
  - `pliron-clif-opt/tests/vconst_dedup.rs`: passed (`off=148 B, on=100 B, default=100 B`).
  - `harness/gate.py` at `0f90a929`: **159/159 passed** in `780.7s`.

## 2. Rejected / Deferred Probes

- **`PLIRON_XCRATE_BODY=1`** (inherited WIP in
  `/root/pliron-wt-carb-x64/src/xcrate.rs`, tested on `big-vps` `appbench`):
  no-op — `.text` byte-identical (`3,277,751 B` both sides), geomean
  `ins_xc1/0 = 1.0000`. Note current `main` (`93d7ac5e`) is `-47,984 B` smaller
  than `c35ed1e6` and beats it on 6/8 apps.
- **`PLIRON_SMALLMEM=128`**: saved `-55,456 B` (`-3.22%`) on AArch64 native
  objects (`syn -43,840 B`, `regex-automata -7,200 B`, `regex-syntax -4,672 B`)
  and `-25,696 B` on x86-64 `appbench`, but regressed `toml_roundtrip`
  instructions by `+0.95%` (`1.0095x`) on x86-64 (`160` kept).
- **`PLIRON_INLINE_ONCE=3`**: saved `-6,056 B` on `btree` inside
  `regex-automata` (`-1,776 B` total), but regressed `regex-syntax`
  (`+1,344 B`), `gimli` (`+320 B`), and `kernels` (`+232 B`).

## 3. x86-64 `perf stat` Breakdown (`big-vps`, `93d7ac5e` vs fresh LLVM)

- **`flate2_deflate`** (`1,342.4M` vs `1,342.5M` insns, `1,327.1M` vs
  `1,277.2M` cycles = `+3.9%`): **`+14.2M` extra branches (`+5.6%`)**,
  `+182k` branch-misses (`+2.4%`), `+15.6%` L1i misses, `+2.2%` L1d misses.
- **`regex_search`** (`3,565.7M` vs `3,461.0M` insns = `+3.0%`, `2,182.3M` vs
  `2,235.9M` cycles = `-2.4%`): **`+70.1M` extra branches (`+10.6%`)**,
  `-7.5%` fewer branch-misses.

## 4. `regex-automata` Remaining Size Diff (AArch64 vs LLVM, before `VCONST_DEDUP`)

- `btree::remove` (`9,900` vs `1,108 B` and `7,496` vs `972 B`; whole
  `btree` is `64,648 B`), `PikeVM::search_imp` (`15,368` vs `8,400 B`:
  `ldr 661 vs 267`, `mov 357 vs 135`, `b 307 vs 139`, `bl 40 vs 77`,
  `st_q 118 vs 33`), `which_overlapping` (`+5,512 B`), `dfa::search::find_fwd`
  (`+4,648 B`), `Core::search_nofail` (`2,708` vs `668 B`).
- `PLIRON_INLINE=0` collapses `regex-automata` by `-77,428 B` (`-12.2%`);
  `ONCE=0` made it worse (`+19,600 B`), so the bloat comes from multi-caller
  inlining decisions.
