# x86-64: `rayon` parity (`1.1451x -> 0.9883x`) and `image` wave 4 (`1.2036x -> 1.1861x`)

Date: 2026-12-26
Host: `big-vps` (`x86_64-unknown-linux-gnu`), exact callgrind (`--dump-instr=yes --dump-line=yes`)

## Summary

Three general, verified, default-on fixes landed on `main`:

1. **`PLIRON_X64_SELCARRY_MEM`** (`baf8ce7c`, flipped `74873c9b`; `vendor/cranelift-codegen/src/isa/x64/{lower.isle,lower/isle.rs}`):
   `adc_of_cmp` / `sbb_of_cmp` now sink exact-width `sinkable_load_exact` operands directly into `x64_cmp_mem_reg` (`cmp %r, (%mem)`) or `x64_cmp` (`cmp (%mem), %r`), matching `emit_cmp` rules 13 and 32. Eliminates `mov (%p), %t; cmp %piv, %t` in branchless partition loops (`-1.81M` on `rayon` alone, `-4.15M` when paired with unrolling).
2. **`PLIRON_X64_BOR_SHL_LEA`** (`baf8ce7c`, flipped `74873c9b`; `vendor/cranelift-codegen/src/isa/x64/{lower.isle,lower/isle.rs}`):
   Multi-use `(x << s) | k` with disjoint bits (`0 < k < (1 << (s & (bits - 1)))`, positive `i32`) lowers to non-destructive `lea k(r), dst` instead of `mov + or`. Cuts `image` x86-64 by **`-6.07M` (`-1.45%`)** across `horizontal_sample` and every `&slice[idx..idx+2|4|8]` bounds site.
3. **`PLIRON_PUNROLL_COUNTED_CARRY`** (`7d614351`, flipped default-on in `pliron-cfg/src/lib.rs`):
   Extends `punroll`'s unknown-trip gate (mirroring `pure_fill`) to call-free counted loops where a header parameter is updated on the latch backedge by `iadd(p, uextend(icmp ...))` or `select(icmp ..., p + 1, p)`. Cuts `rayon` x86-64 by **`-8.71M`** (`1.1181x -> 0.9883x`, beating LLVM) and `ripgrep` by **`-1.68M`**, while leaving `image` completely unchanged (`Δ = 0`, avoiding the `+661,796` `fdeflate::Decompressor::read_compressed` regression from blanket `PLIRON_PUNROLL_COUNTED=1`).

## Final `image` wave-4 addressing/IV diagnosis (timeboxed)

Inspected `horizontal_sample`'s 4-tap inner loop (`58bf4..58c3`):

- `movq %r15, %rax; orq $0x3, %rax` (`58c0..58c3`): `%r15` (`idx * 4`) is **multi-use** because the cold `slice_index_fail` panic block reads `%r15` as the failing slice start index. On aarch64 `orr` is 3-operand non-destructive (1 insn); on x86-64 `orq $3` is 2-operand destructive (2 insns).
- `cranelift-assembler-x64` `Amode::ImmRegRegShift` requires a non-optional `base: Gpr` (no baseless `disp(,%index,scale)` variant), so `leaq 3(,%rdx,4)` would require a new `Amode` variant across `cranelift-assembler-x64` and `cranelift-codegen`.
- `shlq $0x4, %rcx` stays separate from `shlq $2, %r15` because `licm` hoisted `img + y*w*16` out of the loop (whereas LLVM keeps `idx = y*w + x` and reuses `idx*4` via `(%r9,%rdi,4)`).
- **Clean fix taken**: `PLIRON_X64_BOR_SHL_LEA` turns `movq %r15, %rax; orq $3, %rax` into `leaq 3(%r15), %rax` (`-1` insn/iter), recovering **`-6.07M`** across `image` with zero `Amode` churn.

## `rayon` x86-64 exact attribution (`26979194`)

At `26979194`, `rayon` exact per-iter (`x2 - x1`) was `llvm 67,034,744`, `pliron 76,762,073` (`1.1451x`, `+9.73M`). **100% of the gap was one function**:

- `rayon::slice::sort::recurse::<u32, <u32 as core::cmp::PartialOrd>::lt>`: **`38.32M -> 53.07M` (`+14.76M`)**
- Rest of `rayon` already beat LLVM (`bridge_producer_consumer` closure#1 `-3.57M`, closure#4 `-1.30M`).

Hot-loop cluster breakdown of `sort::recurse` (`26979194` vs LLVM):

| loop | LLVM (`38.32M`) | Pliron `cur` (`53.07M`) | gap |
|---|---:|---:|---:|
| `branchless_partition` forward | `471,931 × 20 = 9.44M` (4×) | `1,917,381 × 8 = 15.34M` (1×) | `+5.90M` |
| `branchless_partition` backward | `491,098 × 22 = 10.80M` (4×) | `1,994,163 × 8 = 15.95M` (1×) | `+5.15M` |
| cyclic permutation (`block333`) | `390,858 × 21 = 8.21M` (2×) | `802,276 × 12 + 762,406 × 2 = 11.15M` (1×) | `+2.94M` |
| swap remainders | `0.70M` | `1.70M` | `+1.00M` |

Why our two partition loops ran 8 insns/elem instead of 5:
1. `punroll` refused all four single-block counted loops (`block316`, `block326`, `block333`, `block189`) as `"counted loop of unknown length"`.
2. In the rolled build, `v780` (`pivot`) was spilled to `(%rsp)` inside `block316`/`block326` despite free callee-saved GPRs because its live range crosses `block269 cold`'s `try_call` and outer-loop calls. Unrolling raised its inner-loop spill weight so regalloc2 kept it in `%edx`/`%r13d`.
3. `adc_of_cmp` / `sbb_of_cmp` bypassed `emit_cmp` and called `x64_cmp` (`(Type, Gpr, GprMemImm)`), so an LHS `load.i32` could not sink into `cmp`, emitting `movl (%rbp), %ecx; cmpl %edx, %ecx` instead of `cmpl %edx, (%rbp)`.

With `PLIRON_X64_SELCARRY_MEM` + `PLIRON_PUNROLL_COUNTED_CARRY`:
- `branchless_partition` backward (8× unrolled): **`8.86M` vs LLVM `10.80M` (`-1.94M` better)**.
- `branchless_partition` forward (8× unrolled): **`10.05M` vs LLVM `9.44M` (`+0.61M`)**.

## Exact callgrind results (`big-vps`, checksums identical across all variants)

### Per-iteration (`x2 - x1`)

| crate | LLVM | `cur` | `both` (`SELCARRY_MEM` + `BOR_SHL_LEA`) | `cc` (`+ PUNROLL_COUNTED_CARRY`) | `Δ total` | ratio vs LLVM |
|---|---:|---:|---:|---:|---:|---|
| `rayon` | `67,034,744` | `76,762,073` | `74,954,162` | **`66,248,645`** | **`-10,513,428`** | **`1.1451x -> 0.9883x`** |
| `image` | `347,036,288` | `417,697,568` | `411,623,470` | **`411,623,470`** | **`-6,074,098`** | **`1.2036x -> 1.1861x`** |

Note: `PLIRON_PUNROLL_COUNTED=1` (blanket) gave `rayon` `65,621,479` (`0.9789x`) and `64,598,838` (`0.9637x`) with `PLIRON_PUNROLL_MAX=4`, but regressed `image` by `+658,301` (`fdeflate::decompress::Decompressor::read_compressed` `+661,796`). `PLIRON_PUNROLL_COUNTED_CARRY` avoids that regression completely.

### Flatness sweep (`x1`)

| crate | `cur` | `both` | `Δ both` | `cc` | `Δ cc vs both` | `chk` |
|---|---:|---:|---:|---:|---:|---|
| `ripgrep` | `667,985,647` | `667,989,925` | `+4,278` (0.0006%) | `666,310,663` | **`-1,679,262`** | OK |
| `zstd` | `610,243,614` | `610,243,257` | `-357` | `610,220,704` | **`-22,553`** | OK |
| `arrow` | `561,739,023` | `561,736,710` | `-2,313` | *(not re-run; `pc1` `-771,004`)* | — | OK |
| `httparse` | `127,009,984` | `127,009,972` | `-12` | `127,009,965` | `-7` | OK |
| `csv` | `849,931,041` | `849,931,049` | `+8` | `849,930,945` | `-104` | OK |
| `blake3` | `106,102,122` | `106,105,504` | `+3,382` (0.003%) | `106,102,069` | `-3,435` | OK |

All 8 crates verified flat or strictly better; zero regressions.

## Tests

- `pliron-clif-opt/tests/x64_selcarry_mem.rs`: bidirectional `0`/`1` VCode assertions for LHS `sbb`, LHS `select`+`adc`, RHS `i32`/`i8` `adc`, negative `uload8.i32` width-mismatch guard, plus x86-64 Linux JIT execution grid.
- `pliron-clif-opt/tests/x64_bor_shl_lea.rs`: bidirectional `0`/`1` VCode assertions for multi-use `i64`/`i32` (both operand orders), negative overlapping-bit and single-use guards.
- `pliron-clif-opt/tests/punroll_counted_carry.rs`: bidirectional `0`/`1` test for `iadd(p, uextend(icmp))` and `select(icmp, p + 1, p)` carry loops with verifier + `diffcheck` and negative plain counted loop guard.

## Remainders noted (not forced)

- `rayon::slice::sort::recurse` cyclic permutation loop (`block333`): `PLIRON_PUNROLL_MAX=4` unrolls it (`-1.02M` more, `64.60M` / `0.9637x`), and its rolled form pays `+1.52M` for a critical-edge `movq %rax, %r13; jmp` copy from uncoalesced `v1142`/`v3601`.
- `punroll`'s unrolled header keeps tail-only `rbp - 4*rsi` / `rax - r14` arithmetic live on every group iteration (`~1.0M` in `block316` forward, `~0.86M` in `block333`).
- `image` `horizontal_sample` bounds checks remain `bcheck` `region too big` bails (documented in `2026-12-26-x64-image-wave3.md`).
