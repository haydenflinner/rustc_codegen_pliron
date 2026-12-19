# 2026-12-19: `rust-compression` Miscompile — `PLIRON_X64_RELOADFOLD` / `PLIRON_X64_TWOADDR` Mutate `PLIRON_TAILDUP`-Shared `self.insts` In Place

## Verdict

**Confirmed pliron-only miscompile** (not a benchmark or environment artifact).

- **Stock LLVM** (`rustc 1.101.0-nightly (1a2c4797e 2026-10-21)` on `big-vps` x86-64, `default.input` 60,000 B sha256 `2fd0accb2633950c2988d7ef3b550b1ef8ad35401626fd8ae3fd0564b102f876`): **PASS** (`STOCK_EXIT=0`, `gzip compressed: 220 bytes`, `gz_stock` sha256 `320970fc194d8605e3965b6a7f310b24672eeabb2dc70c5d8542d532da39fcfe`).
- **pliron `origin/main`** (`b4f048bd`, `cb`, `memsiz`, non-PGO): **FAIL** (`rc=101`, `UnexpectedEof` in `decompress_gzip` at `src/main.rs:53`), because `compress_gzip` emits a corrupted **205 B** deflate stream (`c94cdcf78288e448fdd10872b87f83c50aeb35cc4815a96c8b37f2d56c7530fb`) instead of **220 B** (`320970fc…`).
- **Older dylibs on `big-vps`**: `dec11` OK, `dec15` OK, `dec17` `rc=139` SIGSEGV (separate issue: `dec17` already emits the exact `320970fc…` 220 B gzip bytes and still SIGSEGVs under both `RELOADFOLD=0` and `TAILDUP=0`), `cb` (Dec 19 18:39) `rc=101`, `memsiz` (Dec 19 20:09) `rc=101`.

## Root Cause (100% Proven)

`PLIRON_TAILDUP` (`vendor/cranelift-codegen/src/machinst/vcode.rs:3427,5537`) clones `td_items[T]`, which stores **shared `InstIndex`es** (`InstOrEdit::Inst(ix)`) into `self.insts`, not cloned instructions. Immediately afterward, `PLIRON_X64_RELOADFOLD` (`vcode.rs:5714`) runs on the emitting block's `items` and calls **`self.insts[ix.index()].fold_reload_operand(Reg::from(rpreg), spill_offset)`** in place without checking whether `ix` is shared across `TAILDUP`.

In `miniz_oxide::deflate::core::compress_block`:
1. The `dist < 512` arm (`block A`) spills full `dist` to `0x18(%rsp)`, emits a reload `0x18(%rsp) -> %r15`, and splices `T`'s `movzwl %r15w, %r12d` (`Inst(ix)`).
2. `PLIRON_X64_RELOADFOLD` mutates `self.insts[ix.index()]` **in place** into `movzwl 0x18(%rsp), %r12d`.
3. The `dist >= 512` arm (`block B`) computes `%r15w = dist >> 8` (`= 3` for `dist = 1000`), stores full `dist` (`= 1000`) to `0x18(%rsp)`, and reaches `T`. Because `self.insts[ix]` was overwritten, `block B` executes `movzwl 0x18(%rsp), %r12d` instead of `movzwl %r15w, %r12d` — reading **out of bounds** at `SMALL_DIST_SYM_HI[1000]` / `SMALL_DIST_EXTRA_HI[1000]` (`c6510 + 1000`, `c6590 + 1000`), turning `M(258, 1001)` into `M(258, 9)` at byte 44 (same CRC32 `355dcd60` and ISIZE `60000` tail, truncated to 205 B).

`PLIRON_PLACE_MERGE=5` (`309b1cf7`) merely changed block ordering so `block A` stopped falling through to `T` and was emitted before `T` / `block B`, exposing the aliasing bug.

## Proof Matrix (`big-vps`, `lib_memsiz.so`)

| Config | Result | `gzip` length | `gzip` sha256 | `compress_block` `dist >= 512` |
|---|---|---:|---|---|
| Stock LLVM | **OK (`0`)** | 220 B | `320970fc…` | — |
| `PLIRON_PLACE_MERGE=0..4` | **OK (`0`)** | 220 B | `320970fc…` | `movzwl %r15w, %r12d` (`pm_4` at `0x18222b`) |
| `PLIRON_PLACE_MERGE=5` (default) | **FAIL (`101`)** | 205 B | `c94cdcf7…` | **`movzwl 0x18(%rsp), %r12d`** (`pm_5` at `0x1814f1`) |
| `PLIRON_PLACE_MERGE=5 PLIRON_PLACEFIX=0` | FAIL (`101`) | 205 B | — | — |
| `PLIRON_PLACE_MERGE=5 PLIRON_X64_RELOADFOLD=0` | **OK (`0`)** | 220 B | `320970fc…` | **`movzwl %r15w, %r12d`** (`0x181a74`) |
| `PLIRON_PLACE_MERGE=5 PLIRON_TAILDUP=0` | **OK (`0`)** | 220 B | `320970fc…` | — |

Also passing (by altering CFG/layout so `TAILDUP` + `RELOADFOLD` did not alias): `PLIRON_SROA=0`, `PLIRON_LOADFWD=0`, `PLIRON_LICM=0`, `PLIRON_JUMPTHREAD=0`, `PLIRON_CONSTLOAD=0`, `PLIRON_PIPELINE=`.

Ruled out (all still `rc=101`, `GZ_LEN=205`): `INLINE`, `MEMCPYOPT`, `INSTCOMBINE`, `PHISIMP`, `SPEC`, `LOOPVEC`, `SLP`, `DSE`, `SLOTMERGE`, `SLOTPROM`, `CLIFPEEP`, `EGRAPH`, `VRP`, `PUNROLL`, `IRUNROLL`, `IFCONV`, `SAMEARGS`, `CALLGVN`, `LUTCORR`, `GUARDELIM`, `WEBMERGE`, `PARTINLINE`, `LOOPIDIOM`, `IVSR`, `IVREFOLD`, `XPACK`, `REPART`, `EDGESPEC`, `SHRINKWRAP`, `BYVALHOME`, `TPDE`, `CONSTLOAD_UNIFORM`, `RA2_FIXDETACH`, `VCONST_DEDUP`, `EMITCSE`, `FNPOOL_CAP`, `MEMFAST`, `REPART_PRUNE_FREF`, `NOWRITE_FAST`, `SLOT_VECALIGN`, `EGRAPH_LATE`, `LOADFWD2`, `JUMPTHREAD2`, `TAILDUP2`, `LICM2`, `RELOADCSE`, `RELOADCSE_ANY`, `SPILLCSE`, `RELOADPRE`, `REMAT`, `XZRFOLD`, `DEADCONST`, `X64_SPILLFIRST`, `X64_ZEXTLOAD`, `X64_ADDRPARAM`, `EDGEMERGE`, `EPIMERGE`, `SPLIT_BLOCK`, `PLACE_EQPROB`, `PLACE_PIN`, `X64_TWOADDR`, `X64_ZERO_FLAGS`, `EDITPAIR`, `TAILDUP_BUDGET`, `EDGEHOIST`, `FLAGDUP`, `FLAGX`.

## Exact Defective Sites & Minimal Fix (`vendor/cranelift-codegen/src/machinst/vcode.rs`)

1. **`vcode.rs:5711-5721` (`PLIRON_X64_RELOADFOLD`)**: refuse in-place `fold_reload_operand` whenever `pos >= td_copy_start` or `td_items.get(block.index()).is_some_and(Option::is_some)` (both spliced copies and the original `TAILDUP` source block `T` share `InstIndex`es).
2. **`vcode.rs:5764` (`PLIRON_X64_RELOADFOLD` compaction)**: update `td_copy_start` when edits before `td_copy_start` are dropped (`if td_copy_start != usize::MAX { td_copy_start -= folded.iter().filter(|&&p| p < td_copy_start).count(); }`).
3. **`vcode.rs:5865` (`PLIRON_X64_TWOADDR` — sibling bug, same class)**: `self.insts[nix.index()] = fused;` has the exact same shared-`InstIndex` in-place mutation bug; apply the same `k + 1 >= td_copy_start || td_items.get(block.index()).is_some_and(Option::is_some)` unconditional guard.
4. Checked `elide_noreturn_continuation()` (`vcode.rs:6316`): safe because `td_items` excludes calls (`call_type() != CallType::None` at line 3468). `td_items` is the sole `InstIndex`-sharing mechanism in `VCode::emit`.

(A clean longer-term alternative is storing per-block replacement `I` overrides instead of mutating `self.insts`, so `RELOADFOLD` and `TWOADDR` keep firing on `TAILDUP` copies.)

**Note on `main` status**: No fix commit was pushed to `main` from this research task; the owner of `vendor/cranelift-codegen` should apply the unconditional guard above and add a unit/CLIF regression test where two predecessors reach a `TAILDUP`-eligible block `T` (one with a foldable reload into `r` before `T`, the other holding a different value in the same spill slot while passing the true value in `r`).

## Follow-up: `dec17` (`dc9f550f`) `rc=139` SIGSEGV Is Already Fixed by `d86627b3`

Characterized on `big-vps` x86-64 using the same stock-LLVM control protocol (stock LLVM passes `rc=0`, gzip 220 B, brotli 31 B):

- **Crash site (`dec17`, Dec 17 07:50 — 2 days before `d86627b3`)**: `valgrind --tool=memcheck` hits `Invalid read of size 8` at **`0x18`** (`mov 0x18(%rbx), %r14` at `0x147381` with `%rbx == 0`) inside `brotli::enc::backward_references::hq::UpdateNodes`.
- **Knob signature on `dec17`**:
  - Passing (`rc=0`, gzip 220 B, brotli 31 B): **`PLIRON_EMITCSE=0`**, **`PLIRON_DEADCONST=0`**, and `PLIRON_PIPELINE=`.
  - Still crashing (`rc=139`): `X64_TWOADDR=0`, `PLACE=0`, `PLACE_MERGE=0`, `X64_ZERO_FLAGS=0`, `XZRFOLD=0`, `RELOADCSE=0`, `RELOADPRE=0`, `TAILDUP=0`, and `X64_RELOADFOLD=0`.
- **Root cause & current `main` status**: This is the **same `mirror_dead` (`PLIRON_EMITCSE`) vs `dead_slots` / `PLIRON_DEADCONST` bug** already fixed on `origin/main` in **`d86627b3`** (Dec 19 13:12, originally diagnosed on AArch64 `serde_json-1.0.154`). On current `lib_memsiz.so` (which includes `d86627b3`) with `PLIRON_X64_RELOADFOLD=0`, `valgrind --tool=memcheck` reports **`ERROR SUMMARY: 0 errors from 0 contexts`** (gzip 220 B, brotli 31 B), and all of `PLIRON_PLACE=0`, `PLIRON_PLACE_MERGE=0`, `PLIRON_PLACE_MERGE=4`, and `PLIRON_PLACE_MERGE=5` pass with `rc=0`.
- **Minor coverage note**: `pliron-clif-opt/tests/repro_serde_json.rs` is `#![cfg(target_arch = "aarch64")]`, so the `d86627b3` fix had no x86-64 regression test even though it fixed this real x86-64 `brotli::UpdateNodes` crash too.

