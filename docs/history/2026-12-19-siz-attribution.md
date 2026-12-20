# 2026-12-19: SIZ axis attribution, `EDGEMERGE_INST`, `MEMSET_FWD`, and `bigint_modpow` / `CARRYCHAIN`

Task `task_2341f1b90d7c` attributed the cross-platform `SIZ` gap (`1.206×` macOS, `1.228×` x86-64 on `f0dee821`), landed two default-on code-size wins (`PLIRON_EDGEMERGE_INST=2`, `PLIRON_MEMSET_FWD`), and attributed + fixed the post-rebase `bigint_modpow` regression by flipping existing `PLIRON_CARRYCHAIN` default-on.

## 1. Landed & Flipped on `main`

### `PLIRON_EDGEMERGE_INST=2` (`c782ac8c`, `f8887824`)
Extends post-regalloc `PLIRON_EDGEMERGE` from `Edit::Move`-only blocks to blocks of up to 8 instructions whose non-branch ops are pure, side-effect-free ops keyed by `MachInst::pliron_edge_inst_key` (exact allocations, fields, and reloc target/offset/distance; no pretty-print hashing). Mode `2` skips any block that breaks a fallthrough or sits inside a loop (`!in_loop[oi] && no_fallthrough`).
- Regression test: `pliron-clif-opt/tests/edgemerge_inst.rs` (`off=146 B`, `m1=98 B (-48 B)`, `m2=114 B (-32 B)`, `em1/m2=114 B`, `em2/m2=114 B` — includes `PLIRON_EDGEMERGE=1|2` coverage after catching the empty `in_loop` OOB panic in `gate.py`).
- macOS `aarch64` 8 crates (`def 2,164,868 B`):
  - mode `1`: `-15,712 B` (`-0.73%`, 8/8 smaller; `appbench-ext` `__text 772,656 -> 770,736 B`, `ins 0.9999×`, `cyc 1.0001×`).
  - mode `2` (flipped): **`-9,536 B` (`-0.44%`, 8/8 `<= 0`)**: `regex-automata -5,008 (-0.78%)`, `miniz-oxide -176 (-0.30%)`, `num-bigint -64 (-0.04%)`, `serde-json -256 (-0.29%)`, `aho-corasick -2,240 (-1.46%)`, `regex-syntax -640 (-0.24%)`, `syn -1,152 (-0.16%)`, `gimli +0`.
- `big-vps` x86-64 8-app `appbench` (`base .text = 3,178,439 B`):
  - mode `1` (4-rd): `-15,360 B` (`-0.48%`), geomean `ins 1.0010×` (`hashbrown_100k 1.0054×`).
  - mode `2` (6-rd, flipped): **`-10,352 B` (`-0.33%`)**, geomean **`ins 1.0002×`** (`syn_parse 0.9987×`, `serde_json 1.0000×`, `toml_roundtrip 1.0000×`, `regex_search 1.0016×`, `flate2_deflate 1.0000×`, `sha256 1.0000×`, `tiny_skia_2d 0.9999×`, `hashbrown_100k 1.0012×`, 8/8 OK).

### `PLIRON_MEMSET_FWD` (`e7057e53`, `ff260d58`)
New linear, block-local pass `pliron_ir_opt::memcpyopt::run_memset_fwd` running right after `sroa`/`srcfwd2` in `src/cgupool.rs`: forwards constant-byte `llvm.memset` fills of non-escaping allocas through `llvm.memcpy`/`llvm.memmove`, coalesces adjacent/overlapping same-byte `llvm.memset`s, and erases `llvm.memset`s to non-escaping allocas with no remaining reads or other memory uses.
- Unit tests: `memcpyopt::memset_fwd_tests` (`4/4` pass: chained `HuffmanOxide::default()` collapse, store invalidation, different-byte/load merge barriers, self-overlapping `memmove`).
- Moving the call after `sroa`/`srcfwd2` was decisive: before `sroa`, `miniz-oxide` only hit `-320 B` (`9 forwarded, 12 merged, 3 dead`) because `sroa` unrolls the 3-element array copies inside `HuffmanOxide::default()`.
- `ctime-v3` 11 native inputs (`nightly-2026-12-19`, macOS `aarch64`):
  - **`miniz-oxide`**: `59,472 -> 57,824 B` (**`-1,648 B`, `-2.77%`, `1.58× -> 1.53×`**; `48 forwarded, 36 merged, 20 dead`).
  - `CompressorOxide::reset`: `992 -> 764 B` (`-23.0%`), stack frame **`6,928 B -> 48 B`** (eliminates the stack probe).
  - All 10 other native `ctime-v3` crates (`kernels`, `regex-syntax`, `syn`, `aho-corasick`, `regex-automata`, `gimli`, `serde-json`, `num-bigint`, `unicode-norm`, `futures-util`): **`+0 B`**.

### `PLIRON_CARRYCHAIN` (`f1bb8f1c`, `3e787347`) — fixes `bigint_modpow`
Post-rebase `bigint_modpow` regressed to `1.664×` wall on macOS (`1.612×` x86-64). Profiling on `big-vps` x86-64 found `94.86%` of cycles inside `num_bigint::biguint::monty::montgomery` (`add_mul_vvw` / `add_ww`), where both hot loops lowered `z0 = x + c; z1 = if z0 < x { 1 } else { 0 }; c = hi + z1` to `lea; cmp; mov %r15; cmova 0x5fc(%rip) [u64 1 at 0x16ca00]; add %rdx`.
- `PLIRON_X64_ANYMEM=0` did not change it.
- `PLIRON_X64_REGMEM_IMM32=1` hoisted `1` into `%r9` but regressed slightly (`55.4–56.9 ms` / `631.4–632.3M` insns vs default `54.6–55.5 ms` / `629.5–630.7M` insns) due to register pressure adding a `lea` in loop 1.
- Existing opt-in `PLIRON_CARRYCHAIN` (`pliron-clif-opt/src/clifpeep.rs:11086`, native only, wasm skipped) already folds `h + (a+b <u a ? 1 : 0)` to `iadd.i128`, producing the exact 10-instruction LLVM sequence (`add; adc $0, %rdx`) on x86-64 and `adds; adc xzr` on AArch64:
  - **macOS `aarch64` `bigint_modpow`** (5-round interleaved): LLVM `19.36 ms / 505.48M ins / 78.32M cyc`; default `32.27 ms / 613.69M ins / 126.87M cyc` (`1.667×` wall / `1.620×` cyc); **`PLIRON_CARRYCHAIN=1` `19.56 ms / 536.92M ins / 78.84M cyc` (`1.010×` wall / `1.007×` cyc, `-39.4%` wall / `-37.9%` cyc)**.
  - **`big-vps` x86-64 `bigint_modpow`**: `629.55M -> 574.17M` ins (`0.9120×`), `230.95M -> 209.20M` cyc (`0.9058×`), exact checksum. All 11 other `appbench`/`appbench-ext` workloads that ran stayed `0.9999×–1.0007×` ins with exact checksums (`a0 regex_search` failed to run independently of the knob).
- Tests & corpus: added `carrychain_signed_cmp_kept` and `carrychain_edge_cases_and_loop_equiv` (`2,048` `diffcheck` trials) in `pliron-clif-opt/src/clifpeep.rs` (`5/5` pass); `big-vps` `std` CLIF corpus replay under `PLIRON_CARRYCHAIN=1 PLIRON_VERIFY=full`: `5,427` fns in `26.96s` (`4,798 ok`, `629 inconclusive`, `0` failures).
- Note: pre-rebase `8c34f688` binary was not retained on `big-vps`, so pre-vs-post MIR diff was not performed.

Gate verification: `harness/gate.py` passed **159/159 jobs in 806.7s** on `ff260d58`.

## 2. Discarded / Negative Experiments

- `PLIRON_INLINE_MEMCOST` (`0/12/24/48` in `pliron-ir-opt/src/inline.rs`, reverted): mixed across crates (`regex-syntax -12,032 B` at `mc12`, `num-bigint -2,672 B` at `mc48`, `regex-automata -1,408 B` at `mc12` / `+3,248 B` at `mc48`, `aho-corasick +1,472 B`, `miniz-oxide +0 B`).
- `PLIRON_REMATGOT=0`: `+0 B` across all 8 `ctime-v2` crates (already off by default).
- `PLIRON_X64_REGMEM_IMM32=1`: regressed `bigint_modpow` due to register pressure.

## 3. Remaining SIZ Attribution (Queued)

1. **`miniz-oxide` `CompressorOxide::reset`** (`764 B` vs LLVM `204 B` after `MEMSET_FWD`): the remaining `~448 B` is two `slice::fill(0)` loops where `loopidiom` emits a wraparound guard (`add x15, x14, #0x10000; cmp x15, x14; b.lo`) alongside vectorized fallback loops.
2. **`num-bigint` `BigUint::pow<u8/u16/u32/usize/u128>`** (`3,584–3,872 B` vs LLVM `660–708 B`, `inline0` drops `num-bigint` `1.636× -> 0.999×`): pliron inlines `Mul::mul` (×2) and `MulAssign` (×1) up to `growth=1280` (`41` calls vs LLVM's `14`).
3. **`regex-automata` `btree::node::*`** (`23` fns / `56,000 B` vs LLVM `12` fns / `7,964 B`, `7.03×`): `Handle::remove_kv` is `9,984 B` (`32` `_memmove`/`_memcpy`) vs LLVM `1,192 B` (`8`).
4. **`regex-automata` `PikeVM::search_imp`** (`14,432 B` vs LLVM `8,400 B`): top-3 spill slots have `76 / 65 / 64` `[sp, #imm]` refs vs LLVM `28 / 28 / 28` (including spill-slot bounces such as `ldr x20, [sp, #0x1d0]; mov x0, x20; str x0, [sp, #0x1b0]`).
5. **`serde-json`** (`1.49×` on `nightly-2026-12-19`): `PLIRON_MEMFAST=0` dropped `1.844× -> 1.602×` (`-11.6 KB`) on pre-rebase baseline.

## 4. `petgraph` Residuals Inspected (`dijkstra::with_dynamic_goal`)

- `FixedBitSet` membership test emits `mov %r14, %rsi; shl %cl, %rsi; test %rsi, (%r11, %rbx, 8)` (3 ops; note `btq reg, mem` is microcoded on Intel/AMD, so only register `btq %rcx, %reg` is worth evaluating if it replaces `mov`/`shl`).
- `satsub(r12, 3)` at `157ca4..157cb2` emits `lea; xor; cmp; mov; cmovb`.
- Remaining backlog items from `docs/history/2026-12-19-petgraph-alloc-attribution.md` (`sift_down` `0x38(%rsp)` heap-len reload and double-`cmpl`, `with_dfs` spills) remain open.
