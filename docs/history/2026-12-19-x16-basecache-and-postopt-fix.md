# 2026-12-19 — AArch64 `PLIRON_X16_BASECACHE=1` (+ `ldp`/`stp q`) and `POSTOPT_STATS` fix

## 1. AArch64 `PLIRON_X16_BASECACHE=1` (`5c12231b`, `650084ba`; `=0` off)

- **Cause**: after `PLIRON_X16_MAXFRAME=256` and `PLIRON_SLOT_VECALIGN=1`
  eliminated all `str x16, [sp, #-0x10]!` scratch saves (`0` in `syn` and
  `regex-automata`), `1,464 / 1,464` `add x16, sp, #off; ldr/str q` pairs in
  `syn` (`351 / 355` in `regex-automata`) still had `off % 16 == 8` and
  `off <= 4095` (e.g. enum payloads after an 8-byte tag).
- **Fix**:
  - When `x16` is reserved in a function (`x16_reserved_for_frame`),
    `mem_finalize` (`vendor/cranelift-codegen/src/isa/aarch64/inst/emit.rs`)
    computes `x16 = sp + rem` (`rem = off % access_ty.bytes()`, i.e. `sp + 8`
    for `I8X16`), caches that base in `EmitState::x16_sp_base` across the
    basic block, and indexes aligned accesses via scaled `[x16, #(off - rem)]`.
  - Cleared via `MachInstEmitState::on_new_block` (block starts, constant
    islands, shared epilogue labels), non-basecache `x16` writes in
    `mem_finalize`, and `MachInstEmitState::on_inst_emitted` for any
    instruction outside the conservative `Inst::preserves_x16_sp()` allowlist
    (explicitly excluding `AMode::SPPreIndexed`/`SPPostIndexed`/`PostIndex`).
  - `pair_amode` + `FpuLoadP128`/`FpuStoreP128` also fuse adjacent
    `off % 16 == 8` `I8X16` stack pairs into `ldp`/`stp q, [x16, #(off - 8)]`
    (emitting `add x16, sp, #8` lazily if uncached).
- **Measurements**:
  - Native AArch64 objects (5 non-stub `ctime-v2` crates, `-C codegen-units=1`,
    debug dylib): **`-10,480 B` (`-0.60%`)**, 0 regressions:
    - `syn`: `744,316 -> 736,316 B` (**`-8,000 B`, `-1.07%`**; `add x16, sp`
      `1,579 -> 556`, `ldp/stp q,[x16]` `0 -> 981`)
    - `regex-automata`: `646,176 -> 644,592 B` (**`-1,584 B`, `-0.25%`**;
      `396 -> 136`, `6 -> 152` pairs)
    - `regex-syntax`: `266,204 -> 265,308 B` (**`-896 B`, `-0.34%`**)
    - `kernels`, `gimli`: `+0 B`
  - Example emitted copy loop in `syn`: `add x16, sp, #0x8; ldp q0, q1, [x16];
    ldp q2, q3, [x16, #0x20]; stp q0, q1, [x16, #0xe0]; stp q2, q3, [x16, #0x100]; ...`
- **Verification**:
  - `pliron-clif-opt/tests/x16_maxframe.rs`: passed
    (`(0,0,0): saves=2 adds=2; (256,0,0): saves=0 adds=2; (256,1,0): saves=0 adds=0; default: saves=0 adds=0; (256,0,1): saves=0 adds=0 pairs=1`).
  - `crates.py --profile debug --only aho-corasick,regex-syntax,regex-automata`
    under `PLIRON_X16_BASECACHE=1`: **`1,170/1,170` tests passed**
    (`252/0`, `195/0`, `723/0`), `0` pliron-only.
  - `harness/gate.py` at `650084ba`: **159/159 passed** in `779.9s`.

## 2. `PLIRON_RA2_POSTOPT_STATS=1` OOB panic fix (`75a82618`)

- **Cause**: `dead_stores` in `vendor/regalloc2/src/ion/postopt.rs` truncated
  `out.edits` without recomputing `first`, so `region_census` indexed past
  `out.edits` (`index out of bounds: len 208, index 208`).
- **Fix**: extracted `compute_first` and call it after `dead_stores` whenever
  `stats.dead > 0`.
- **Test**: `ion::postopt::tests::postopt_stats_after_dead_store_truncation`
  (verified failing at exact panic line before fix; all `31/31` standalone
  `regalloc2` lib tests pass).

## 3. Fresh x86-64 `appbench` baseline at `93d7ac5e` (`big-vps`)

Built fresh stock LLVM (`2,845,687 B` `.text`) vs `93d7ac5e` (`3,229,767 B`
`.text`, `1.135x`), 5 interleaved `perf stat` rounds, 8/8 checksums `OK`:

| app | insns_r | cyc_r | wall_r |
|---|---:|---:|---:|
| `syn_parse` | 0.9874 | 0.9780 | 0.9785 |
| `serde_json` | 0.9788 | 0.9633 | 0.9732 |
| `tiny_skia_2d` | 0.9013 | 0.8893 | 0.8902 |
| `toml_roundtrip` | 1.0519 | 1.0240 | 1.0226 |
| `hashbrown_100k` | 1.0106 | 1.1504 | 1.1486 |
| `flate2_deflate` | 0.9986 | 1.0446 | 1.0445 |
| `regex_search` | 1.0293 | 0.9434 | 0.9429 |
| `sha256` | 1.0056 | 0.9926 | 0.9912 |
| **GEOMEAN** | **0.9945** | **0.9956** | **0.9965** |

Open targets identified for next wave:
- `toml_roundtrip` (`1.0519x` insns) and `regex_search` (`1.0293x` insns) —
  including evaluating the inherited `PLIRON_XCRATE_BODY=1` WIP in
  `/root/pliron-wt-carb-x64/src/xcrate.rs`.
- `flate2_deflate` (`0.9986x` insns, `1.0446x` cycles).
