# 2026-12-19: `RELOADFOLD`/`TWOADDR`/`TAILDUP`, `stmxcsr`/`ldmxcsr`, `vconst_dedup`, and `PLIRON_ADDRDIST`

## Correctness Batch (pushed to `origin/main`)

1. **`03d5be10` — `RELOADFOLD`/`TWOADDR` vs `TAILDUP` aliasing (`vendor/cranelift-codegen/src/machinst/vcode.rs`)**
   - `PLIRON_TAILDUP` replays `td_items[T]`, which stores shared `InstIndex`es into `self.insts`.
   - Full audit of all `self.insts[...]` assignments, mutable borrows, and mutating method calls after `td_items` is constructed (`vcode.rs:3427`) found `PLIRON_X64_RELOADFOLD` (`vcode.rs:5714`) and `PLIRON_X64_TWOADDR` (`vcode.rs:5865`) as the only two post-`TAILDUP` passes mutating `self.insts[ix]` in place using the emitting block's edits and liveness; `RELOADFOLD` compaction (`vcode.rs:5764`) was the only place between `TAILDUP` and `k < td_copy_start` that shifted `items`.
   - Earlier mutations (`FLAGTWIN`, `CSETBR`, `PAIRFUSE`, `POSTIDX`, `POSTIDXNEG`) run before `TAILDUP` on the block's own `items` with global `squashed`/`preg_ops`; `EDGEHOIST` splices only `Edit::Move`s; `apply_allocs` is idempotent; `elide_noreturn_continuation` excludes `td_items` (no calls); `zero_flags` emits a local `alt_zero` without mutating `self.insts`.
   - Added unconditional guards (`pos < td_copy_start && !block_is_td_source` in `RELOADFOLD`, `k + 1 >= td_copy_start || block_is_td_source` in `TWOADDR`) and updated `td_copy_start` on `RELOADFOLD` compaction.
   - Regression test `pliron-clif-opt/tests/x64_reloadfold_taildup.rs`: failed without the guard (`RC=101`) and passed with it (`RC=0`) on `big-vps` x86-64.

2. **`f7bbf822` — `llvm.x86.sse.stmxcsr` / `ldmxcsr` (`src/asm.rs`)**
   - Implemented SysV (`dword ptr [rdi]`) and Win64 (`dword ptr [rcx]`) stubs in `src/asm.rs`, plus an x86-64 round-trip assertion in `tests/simd_tf/main.rs`.
   - Verified on `big-vps` x86-64: `tests/repro/x86_stmxcsr_ldmxcsr.rs` exited `0` (was `132`), and a read-modify-restore check printed `MXCSR_OK orig=0x1f80 modv=0x9fc0`.

3. **`cca42808` — `vconst_dedup` x86-64 test (`pliron-clif-opt/tests/vconst_dedup.rs`)**
   - On x86-64, `vconst.i8x16` lowers via `VCodeConstantData::Pool` (already deduplicated by Cranelift), so the test reported `off=128 B, on=128 B`.
   - Switched the x86-64 branch to 4 identical `shuffle` masks (`shuffle_0_15_mask` → `VCodeConstantData::Generated`): passes on both x86-64 (`off=528 B, on=432 B, default=432 B`) and aarch64 (`off=148 B, on=100 B, default=100 B`).

4. **`mirror_dead` / `dead_slots` x86-64 coverage note**
   - `d86627b3`'s guards at `vcode.rs:5936,5947` are already target-independent. `pliron-clif-opt/tests/repro_serde_json.rs` remains aarch64-only because `tests/clif/serde_json_deadconst_xzrfold.clif` uses `apple_aarch64` and aarch64 `PLIRON_XZRFOLD`; no minimized x86-64 `brotli UpdateNodes` CLIF repro is in the repo yet.

All three commits passed `harness/gate.py` (`159 jobs in 777.5s`).

## `PLIRON_ADDRDIST` (`c9a50e39` default-off → flipped default-on for x86-64)

- Default-on on x86-64 only (`PLIRON_ADDRDIST=1` forces other targets, `PLIRON_ADDRDIST=0` disables everywhere): on aarch64, `slotpromlt` regressed `1471 -> 1472 B` under `PLIRON_SPILLCSE` (`harness/gate.py` caught it: `158/159` passed).

- `clifpeep::addrdist` (wired after `ivsr` in `pipeline.rs`) reverses Cranelift `shifts.isle:321` factoring for both 1-term `((x + C) << K)` and nested 2-term `(((a + C) << J) + (b << L)) << K` load/store groups sharing `(base, terms)` in the same block, reusing earlier `ishl(x, K)` definitions (`pliron-clif-opt/tests/addrdist.rs`, `3/3` pass; `no_hardcoded_pointer_type`, `2/2` pass).
- `big-vps` x86-64 `appbench-ext` (`perf stat -e instructions,cycles`, all 5 checksums match LLVM):
  - `fft_f64` (3 interleaved runs): `llvm` `225.66M` insns / `124.2M` cyc; default `484.64M` / `196.8M`; 1-term `addrdist` `450.29M` (−7.19%); 2-term `addrdist` **`437.18M` / `187.1M` (−47.46M insns, −9.79%; −4.9% cycles)**.
  - `Butterfly512Avx64::row_butterflies`: `583 → 530 → 496` insns (LLVM `488`; `leaq 58 → 27 → 12`, `shlq 49 → 18 → 3`).
  - `Butterfly512Avx64::column_butterflies_and_transpose`: `499 → 449` insns (`ymm=288`, LLVM `364`).
  - Other 4 workloads (single run vs default): `lz4_roundtrip` `598.99M → 599.33M` (+0.06%), `petgraph_alloc` `91.22M → 91.44M` (+0.24%), `bigint_modpow` `628.69M → 628.46M` (−0.04%), `chacha_arx` `490.03M → 490.04M` (0.00%).
- `big-vps` `clif-check --check` with `PLIRON_VERIFY=full`:
  - `/root/corpus-x64def`: `10,825` fns — `9,681 ok`, `0 panic`, `1,118 inconclusive`, `26 parse`.
  - `/root/appcorpus`: `11,196` fns — `10,105 ok`, `10 panic` (identical to `PLIRON_ADDRDIST=0`), `1,055 inconclusive`, `26 parse`.
- `column_butterflies_and_transpose` 4-trip loop check: `PLIRON_UNROLL_INSTS=4096 PLIRON_UNROLL2_INSTS=4096` left `column_butterflies_and_transpose` unchanged at `tot=449 cmpq=12 ymm=288` (though shaving `−4.0M` insns elsewhere in `fft_f64`: `437.2M → 433.2M`). Logged rather than building affine range-proving.
