# x86-64: inline `pclmulqdq` (`4.69x` on `crc32fast`) and `PLIRON_DEADSLOT_REACH` (`paeth -3.78M` x2)

Date: 2026-12-26
Host: `big-vps` (`x86_64-unknown-linux-gnu`), exact callgrind (`--dump-instr=yes --dump-line=yes`)

## Summary

Two general, verified, default-on fixes landed on `main`, bringing `image` x86-64 from **`411.11M` (`1.1846x`)** down to **`407.47M` (`1.1741x` `x2 - x1`; `1.1655x` `x2`)** — **`-75.15M`/iter** from `482.62M` (`1.3907x`) at `d0752623`:

1. **`PLIRON_X64_PCLMULQDQ`** (`e1b81fb8`, flipped default-on in `pliron-cfg/src/lib.rs`):
   Follows `b8e14f2e`'s SHA-NI template to add `pclmulqdq` / AVX `vpclmulqdq` encodings (`vendor/cranelift-assembler-x64-meta/src/instructions/clmul.rs`), the `has_pclmulqdq` per-function ISA flag (`vendor/cranelift-codegen-meta/src/isa/x86.rs`, `pliron-ir-opt/src/state.rs`, `src/lib.rs`), the `x86_pclmulqdq` `TernaryImm8` CLIF op (`inst.isle`/`lower.isle`, `cranelift-interpreter/src/step.rs`), and routing from `llvm.x86.pclmulqdq` (`src/simd.rs`, `pliron-clif-lower/src/lower.rs`).
   - **Root cause**: `src/simd.rs` previously routed *every* `llvm.x86.pclmulqdq` through an out-of-line `asm.rs` stub (`__pliron_pliron_clmul64`) with a 16-byte stack `alloca`, two `select`s, a `call`, two `movq` GPR->XMM moves, `pclmulqdq`, `movdqu`, `ret`, and two `load.i64` reloads. Also `tf::PCLMULQDQ` existed in `pliron-ir-opt/src/state.rs` but was not wired into `isa_key` / `clif_flags` / `build_isa`.
   - **Scope**: helps every x86-64 caller of `crc32fast`, `png`, `zip`, `flate2`, `gzip`, and GHASH/AES-GCM. (In the popular-crate suite, `image` is the crate that pulls in `crc32fast`; `on` emitted 233 hardware `pclmulqdq` instructions across `calculate`, `calculate_avx2`, and `calculate_avx512`.)
   - **Impact (`image`, `x2`)**: `crc32fast + clmul64` **`4,451,089 -> 949,099` (`4.69x` faster, `-3.50M` x2)**, `__pliron_pliron_clmul64` stub **`1,159,859 -> 97` (`-99.99%`)**, `image` per-iter **`411,106,622 -> 409,358,546` (`-1,748,076`)**.
   - Note: `cranelift-assembler-x64-meta` asserts `.alt(avx, ...)` only on `Features::is_sse()` instructions, so `avx` dispatch (`vpclmulqdq_rvmi` vs `pclmulqdq_rmi`) lives cleanly in `inst.isle` with `xmm_to_xmm_mem_128` / `xmm_to_xmm_mem_aligned_128`.

2. **`PLIRON_DEADSLOT_REACH`** (`a574fbf7`, flipped default-on in `pliron-cfg/src/lib.rs`, `pliron-clif-opt/src/deadslot.rs`):
   Batched 64-slot backward-reachability pass (`O(V + E)` per chunk) deleting plain `notrap` stores to a non-escaping stack slot whenever no load from that slot follows in the same block or is reachable from any successor block.
   - **Root cause in `png::filter::paeth::unfilter` (`block77`, `944,000` iters)**: `loadfwd2` promoted all loads of the 3-bpp loop's `[i16; 3]` accumulator slots to block parameters, leaving 4 dead stores (`movw %bx, 0xc0(%rsp)`, `0xc2`, `0xb0`, `0xb2`). `deadslot::remove_write_only_stores` could not delete them because `slotmerge` merged those slots with still-loaded slots (`ss4`/`ss5`) in the disjoint 2-bpp and 6-bpp `match` arms. Since `block77` only self-loops and exits to `block736: return`, none of the 4 stores can reach any load of `ss4`/`ss5`.
   - **Impact (`image`, `x2`)**: `paeth::unfilter` **`58,600,002 -> 54,821,631` (`-3,778,371` x2, matching the predicted `4 × 944,000 = 3,776,000`!)**, `image` per-iter **`409,358,546 -> 407,469,366` (`-1,889,180`)**.

## Exact callgrind results (`big-vps`, checksums identical)

### `image`

| variant | `x1` | `x2` | `x2 - x1` | vs LLVM (`347.04M`) | `crc32fast+stub` (`x2`) | `paeth::unfilter` (`x2`) |
|---|---:|---:|---:|---:|---:|---:|
| `pcl_off` (`a3cef7ea`) | `430,143,462` | `841,250,084` | `411,106,622` | `1.1846x` | `4,451,089` (`stub 1,159,859`) | `58,600,002` |
| `pcl_on` (`PCLMULQDQ=1`) | `428,397,713` | `837,756,259` | `409,358,546` | `1.1796x` | **`949,099` (`stub 97`)** | `58,600,002` |
| `pcl_dr` (`+ DEADSLOT_REACH=1`) | **`426,506,288`** | **`833,975,654`** | **`407,469,366`** | **`1.1741x`** | **`949,099` (`stub 97`)** | **`54,821,631`** |

### Flatness sweep (`x1`)

| crate | `off` | `on` (`PCLMULQDQ=1 DEADSLOT_REACH=1`) | `delta` | `chk` |
|---|---:|---:|---:|---|
| `ripgrep` | `666,291,555` | `666,291,652` | `+97` | OK |
| `zstd` | `607,003,946` | `607,004,018` | `+72` | OK |
| `csv` | `849,629,791` | `849,629,754` | `-37` | OK |
| `httparse` | `126,809,929` | `126,810,072` | `+143` | OK |
| `rayon` | `95,721,542` | `95,721,608` | `+66` | OK |
| `blake3` | `106,089,811` | `106,089,590` | `-221` | OK |

Zero regressions across all 7 crates.

## Remaining `paeth::unfilter` and `horizontal_sample` shape analysis

### `png::filter::paeth::unfilter` (`54.82M` vs LLVM `48.18M`, `+6.64M` x2 remaining)
1. **3 redundant `uload8` reloads (`v3031`/`v3059`/`v2991`, `+2.83M` x2 / `+1.42M`/iter)**: in `block77`, `v4498 = isub v1, v3; v4349 = iadd v4498, v3644` computes `prev_ptr` from `(prev_base - row_base) + row_ptr`. After `store notrap ..., v3644`, `loadfwd` reloads `v4349+0/+1/+2` instead of forwarding `v3016`/`v3063`/`v3067` because the rebased `prev_ptr` expression lost `noalias(v1, v3)`.
2. **Bytes 1–2 vectorization (`+3.81M` x2)**: LLVM keeps byte 0 scalar (16 insns, tying ours) and vectorizes bytes 1–2 in `i16x8` (`pmullw`, `paddw`, `psubw`, `pminsw`, `pmaxsw`, `pcmpgtw`, `pand`/`pandn`/`por`, `packuswb`, `paddb`, 35 insns total including `movdqa` spill/reload).

### `horizontal_sample` IV/backedge coalescing (`~+10.2M` x2, documented)
In `5862a..5867f`, because check #2 (`left + i + 1 < width`) sits between the loop-count test (`cmpq %r10, %rdi; je exit`) and the backedge:
- `movq %r11, %rdi; shlq $2, %rdi` recomputes `i * 4` instead of `addq $4, %rdi` (`+3.40M` x2),
- `movdqa %xmm0, %xmm1` copies the accumulator on the backedge (`+3.40M` x2),
- `cmp; je` + `jmp` executes two branches per iteration instead of `cmp; jne` (`+3.40M` x2).

## Tests

- `pliron-clif-opt/tests/x64_pclmulqdq.rs`: checks SSE `pclmulqdq` (no `call`) and AVX `vpclmulqdq` VCode lowering plus x86-64 Linux JIT execution against a GF(2) reference across all four `imm8` selectors (`0x00`, `0x01`, `0x10`, `0x11`).
- `pliron-clif-opt/src/deadslot.rs::tests::reach_dead_removes_only_unobserved_stores`: bidirectional `false`/`true` test with the exact `paeth::unfilter` self-loop-to-return + sibling-arm-loads shape, confirming loop stores are deleted only when `reach_dead = true` and load-reaching stores stay.
