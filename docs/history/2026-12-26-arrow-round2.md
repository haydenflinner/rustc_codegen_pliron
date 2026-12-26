# 2026-12-26: `arrow` round 2 parity closure (`1.0903x -> 1.0325x`)

## Starting point

Re-measured `arrow` exact instructions on `c3093765` (after `httparse` and `ripgrep`
flips landed on `main`) via `bench/popular/irdiff.py arrow --iters 1 --sub`:

- **LLVM**: `139.27M` insns/iter
- **pliron (`c3093765`)**: `151.84M` insns/iter (**`1.0903x`**, gap **`+12.57M`**)
- Checksums: `x1 = 4770394956912093178`, `x2 = 12234053656302035817`

Pairing inlined `from_iter`/`spec_extend`/`apply_op` rows showed the earlier
apparent `+1.8M` gaps on `take_native` were actually `-0.30M` ahead of LLVM once
paired, and five concrete, general compiler genera accounted for **`+8.04M` (64%)**
of the remaining `+12.57M` gap.

## Five general compiler genera closed

Every genus followed the opt-in -> bidirectional must-fail-off regression test ->
exact callgrind + 9-crate popular flatness + `smoke`/`std` corpus (`8,581` fns
under `PLIRON_VERIFY=full`) -> separate default-on flip discipline.

| # | Knob | Commits (opt-in / flip) | Target kernel(s) | Exact delta | Arrow total | Ratio |
|---|---|---|---|---:|---:|---:|
| — | baseline (`c3093765`) | — | — | — | `151.84M` | `1.0903x` |
| 1 | `PLIRON_A64_ADDLSL1` | `30b12a7f` / `40a40f35` | `memchr::searcher_kind_neon` | `-1.05M` | `150.80M` | `1.0827x` |
| 2 | `PLIRON_A64_BITBIF` | `219c94f7` / `6401c9fe` | `Sum`/`Min`/`Max` nullable lanes | `-1.65M` | `149.14M` | `1.0709x` |
| 3 | `PLIRON_LATCH_EQ_INV` | `973afc15` / `20ca5b6c` | `Sum`/`Min`/`Max` nullable lanes | `-3.35M` | `145.80M` | `1.0469x` |
| 4 | `PLIRON_SLP_WIDEN2` | `fa85ffbd` / `aa31abeb` | `UnalignedBitChunk::count_ones` | `-1.67M` | `144.11M` | `1.0347x` |
| 5 | `PLIRON_BAND_NEGBOOL` | `ea59de81` / `185a9332` | `filter_bits_compress` | `-0.31M` | **`143.81M`** | **`1.0325x`** |

Total reduction: **`-8.04M` exact instructions/iter** (`151.84M -> 143.81M`,
**`1.0903x -> 1.0325x`**, gap cut from `+12.57M` to **`+4.53M`**). On macOS
(`bench/popular/run.py`, 3 rounds, `ITERS=8`): **`1.0583x`** instructions,
**`0.9051x`** cycles, **`0.9724x`** wall time (checksums equal).

### 1. `PLIRON_A64_ADDLSL1` (`vendor/cranelift-codegen/src/isa/aarch64/lower{,.isle}`)
- **Mechanism**: Cranelift's egraph canonicalizes `ishl(y, 1)` into `iadd(y, y)`,
  preventing `iadd_ishl_*` and `isub_ishl` from firing on `x +/- (y << 1)`
  (e.g. rolling-hash `h = (h << 1) + byte` in `memchr` Rabin-Karp). Added
  `iadd_double_right`, `iadd_double_left`, and `isub_double_right` to lower
  non-constant `x +/- (y + y)` to a single `add`/`sub rd, x, y, lsl #1` while
  keeping constant `x` on `iadd_imm12*`.
- **Impact**: `memchr::memmem::searcher::searcher_kind_neon` `30.23M -> 29.19M`
  (`-1.05M`); also improved `zstd` (`-0.61M`), `image` (`-0.80M`), `csv`
  (`-0.70M`), `ripgrep` (`-0.18M`), and `rayon` (`-0.09M`).
- **Test**: `pliron-clif-opt/tests/aarch64_addlsl1.rs` (fails with `=0`, passes default-on).

### 2. `PLIRON_A64_BITBIF` (`vendor/cranelift-codegen/src/isa/aarch64/`, `machinst/lower.rs`)
- **Mechanism**: Added `VecALUModOp::Bit` (`0x6ea01c00`) and `VecALUModOp::Bif`
  (`0x6ee01c00`) and dispatched vector `bitselect(c, x, y)` through
  `lower_bitselect_vec`: when an arm is a loop-carried block parameter updated in
  place (`Lower::is_loop_param_update`) or a single-use arm paired with a
  multi-use mask, lower to `bif(rd=x, rn=y, rm=c)` or `bit(rd=y, rn=x, rm=c)`
  instead of `bsl(rd=c, rn=x, rm=y)`, eliminating the back-edge vector `mov`.
- **Impact**: `SumAccumulator<f64, 2>` `7.50M -> 6.89M` (`-0.60M`, `bif`),
  `MinAccumulator<f64, 2>` and `MaxAccumulator<f64, 2>` `10.19M -> 9.67M` each
  (`-0.52M` each, `bit`); also improved `csv` (`-1.27M`), `zstd` (`-0.29M`),
  `image` (`-0.18M`), and `rayon` (`-0.11M`).
- **Test**: `pliron-clif-opt/tests/aarch64_bitbif.rs` (checks both `bif`/`bit`
  vcode, zero vector copies, and exact ARM64 instruction encodings).

### 3. `PLIRON_LATCH_EQ_INV` (`vendor/cranelift-codegen/src/context.rs`)
- **Mechanism**: `latch_eq_shift` only shifted `icmp eq/ne(x, C)` when `C` was an
  `iconst` and `x` had exactly 2 uses in the block. Added `Context::latch_eq_inv`
  (linear O(N), keyed in `stepcache.rs::VENDOR_KNOBS`) to shift header pre-bump
  equality compares `icmp eq/ne(x, end)` to `icmp eq/ne(x +/- K, end +/- K)` when
  all other uses of `x` precede the bump/compare, `x` is dead on exit, and `end`
  is loop-invariant (constant, dominating value outside the loop, or
  loop-invariant header parameter whose only other uses are self-passing
  back-edges). Modular `2^W` addition/subtraction is a bijection so `Equal`/`NotEqual`
  require no overflow assumptions, while `x` now dies at `x +/- K` — unlocking
  AArch64 post-index `ldr q, [x], #K` and eliminating the back-edge pointer `mov`.
  Preheader offsets `base + C` fold directly to `base + (C +/- K)`.
- **Impact**: `SumAccumulator<f64, 2>` `6.89M -> 5.67M` (`-1.22M`),
  `MinAccumulator<f64, 2>` and `MaxAccumulator<f64, 2>` `9.67M -> 8.60M` each
  (`-1.06M` each, now **`-2.57M` (`23%`) below LLVM**!).
- **Test**: `pliron-clif-opt/tests/latch_eq_inv.rs` (both dominating-bound and
  header-param-bound loops, verifying post-index `ldr [x], #16` and zero pointer
  `mov`s).

### 4. `PLIRON_SLP_WIDEN2` (`pliron-clif-opt/src/slp.rs`)
- **Mechanism**: Extended store-seeded SLP (`try_block`) to pack 32-byte
  (2-vector) contiguous store groups (`16x i16`, `8x i32`, `4x i64`) whose trees
  widen a 128-bit narrow vector (`uextend`/`sextend` of `i8x16`/`i16x8`/`i32x4`,
  plus `popcnt.i8x16`) into one narrow vector tree + `uwiden_low`/`uwiden_high`
  (or `swiden_*`) feeding two 128-bit vector stores (AArch64 `cnt.16b` +
  `uaddw`/`uaddw2`). Also added a lazy non-escaping local stack-slot reachability
  proof (`slot_disjoint_from_ptr`, capped at 512 steps) so stack arrays scanned
  by a post-loop pointer-parameter flush loop remain provably disjoint from
  unrelated slice pointers without touching `loadfwd.rs`.
- **Impact**: `UnalignedBitChunk::count_ones` `1,744,762 -> 74,002`
  (**`-1.67M`**, **23.6× faster**, within `5k` of LLVM's `69,032`); also improved
  `image` (`-0.48M` instr, `-1.25M` cycles).
- **Test**: `pliron-clif-opt/tests/slp_widen2.rs` (`16x popcnt.i8 -> 2x i16x8`
  with a post-loop pointer-param flush loop, plus `8x u16 -> 2x i32x4`).

### 5. `PLIRON_BAND_NEGBOOL` (`vendor/cranelift-codegen/src/opts/{pliron.isle,.rs}`)
- **Mechanism**: Reused `pliron_bool_mask_cond` (`ineg(uextend(icmp))`, `ineg(icmp)`
  for `i8`, `bmask(icmp)`) to add two non-subsuming egraph rules rewriting
  `band(x, m)` -> `select(cond, x, 0)` (keyed in `stepcache.rs::VENDOR_KNOBS`),
  turning `cmp; cset; neg; and` into `cmp/tst; csel` while keeping `band` in the
  eclass so `PLIRON_XORSEL` continues to fold `smin`/`smax`/`umin`/`umax`.
- **Impact**: `arrow_select::filter::filter_bits_compress` `3.39M -> 3.08M`
  (`-0.31M`); also improved `image` (`-0.59M`), `csv` (`-0.53M`), `zstd`
  (`-0.50M`), and `ripgrep` (`-0.45M`).
- **Test**: `pliron-clif-opt/tests/band_negbool.rs` (both operand orders +
  `PLIRON_XORSEL` preservation check).

## Popular-crate flatness & corpus verification

- **9-crate popular flatness** (`bench/popular/run.py`, 3 rounds each, every genus
  tested individually against default): 9/9 checksums equal across every run;
  zero hot regressions on any crate (`arrow`, `image`, `csv`, `zstd`, `ripgrep`,
  and `rayon` all improved; `httparse`, `sha2`, and `blake3` stayed flat).
  (`tokio` intentionally excluded as another lane's active target.)
- **CLIF corpora**: `smoke` (4,790 fns) + `std` (3,791 fns) = **8,581 fns, 0 bad,
  0 panic** under `PLIRON_VERIFY=full` for `PLIRON_LATCH_EQ_INV`, `PLIRON_SLP_WIDEN2`,
  and `PLIRON_BAND_NEGBOOL`.
- **`harness/gate.py`**: green on rebased `HEAD`.

## Remaining `+4.53M` gap (deliberately not built here)

1. **`memchr::memmem::searcher::searcher_kind_neon` (`+2.02M`)**: `+1.39M` is the
   unconditional `b 542b4c` back-edge in Rabin-Karp's main byte-scan loop. Its
   header (`cmp w23, w22; b.eq match_block`) has both successors inside the loop
   (`both_in = true`), which `looprot.rs` deliberately refuses to rotate so IR
   loops stay reducible for `licm`/`loopvec` (LLVM rotates it later in backend
   TailDuplication).
2. **`SumAccumulator<f64, 2>` (`+1.64M` remaining; `Min`/`Max` are `-2.57M` each
   below LLVM)**: LLVM fully unrolls the 32-iteration inner chunk loop into
   straight-line code without loop control overhead.
3. **`filter_bits_compress` (`+1.11M` remaining)**: a 5-register `mov` cycle on
   the inner back-edge (`+0.77M`, regalloc2 parallel-move lowering).
4. **Tail spread**: remaining deltas are sub-1M across `sort_impl`,
   `small_sort_general`, `sort8_stable`, and `filter_native`.
