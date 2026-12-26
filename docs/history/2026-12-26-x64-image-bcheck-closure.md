# x86-64 `image`: `bcheck` region-too-big structural closure (`1.1861x` understood)

Date: 2026-12-26
Host: `big-vps` (`x86_64-unknown-linux-gnu`), exact callgrind (`--dump-instr=yes --dump-line=yes`) at `cae5b406`

## Verdict

**No clean, general `bcheck` transform closes `image`'s remaining gap.** `image` x86-64 is closed as understood at **`1.1861x`** (`x2 - x1`: `411.62M` vs LLVM `347.04M`; `x2`: `841.25M` vs `715.57M`, **`1.1756x`** — down **`-71M` per iter** from `482.62M` / `1.3907x` at `d0752623`).

The remaining `resize + horizontal_sample` gap is **not** primarily a `bcheck` failure: **LLVM keeps both bounds checks inside `horizontal_sample`'s inner loop too.**

## 1. What `bcheck.rs::closed_region_opt` actually does

`closed_region_opt` (`pliron-clif-opt/src/bcheck.rs:1708-1765`) is a **dominance-preservation closure** for loop cloning, not a bounds-check profitability heuristic:

- Under the default (`tight = false`), it eagerly absorbs *every* block whose CFG predecessors are all inside the region (transitively). When a loop exit has no other predecessor, that pulls in the entire post-loop tail (`put_pixel`, all 4 RGBA clamp/`roundf` blocks, and cold panic stubs), hitting `MAX_REGION_EXTRA = 32` and bailing with `"region too big"`.
- Under `tight = true` (`PLIRON_BCHECK_TIGHT_REGION=1`), eager seeding is skipped, but any boundary target that reads a region value (or re-enters an absorbed non-body block) must still be absorbed because `closed_region` does not insert exit-phi join blocks.
- Both earlier attempts confirmed leaving the exit shared is counterproductive on real code:
  - `lz4_flex::decompress` (`2026-12-21-eqtree-switchmap-and-tight-region-scoped.md`): leaving an exit shared extended live ranges across the loop body and caused `+496 B` of extra spilling.
  - `image::horizontal_sample` (`2026-12-26-x64-image-wave3.md`): `TIGHT_REGION=1` turned `put_pixel` into a 2-pred join, breaking `FCVT_INRANGE` on all 4 channels (`4f=4`, `+8.60M`).

## 2. Instruction-for-instruction: `horizontal_sample` inner loop (`4,517,760` iterations)

Comparing LLVM `resize` (`0x37af0..0x37b36`) against Pliron `cae5b406` `horizontal_sample` (`0x5862a..0x5867f`):

| role | LLVM (`37af0..37b36`, 18 insns/iter) | Pliron (`5862a..5867f`, 14 + 9×0.753 insns/iter) | Δ insns |
|---|---|---|---:|
| Check #1 (`idx*4+3 < len`) | `movl %esi,%edi; addq %rdx,%rdi; leaq 3(,%rdi,4),%r9; shlq $2,%rdi; cmpq %r14,%r9; jae` (6) | `movl %ecx,%ecx; leaq (%r8,%rcx),%r15; shlq $2,%r15; leaq 3(%r15),%rax; cmpq %r13,%rax; jae` (6) | **0** |
| Pixel + weight math | `movq 0x60(%rsp),%r9; movups (%r9,%rdi,4),%xmm0; movss (%rcx,%r8),%xmm1; shufps $0; mulps; addps` (6) | `shlq $4,%rcx; movss (%rsi,%rdi),%xmm0; shufps $0; movdqu (%r9,%rcx),%xmm2; mulps; addps` (6) | **0** |
| Check #2 | `cmpq %r8,%rbp; je` (2, weights len, `4.52M` hits = `9.04M`) | `leal (%r11,%r14),%eax; leal 1(%rax),%ecx; cmpl 0x60(%rsp),%ecx; jae` (4, `left+i+1 < width`, `3.40M` hits = `13.62M`) | **`+4.58M` x2** |
| Backedge / IV / acc | `addq $4,%r8; incl %esi; cmpq %r8,%rax; jne` (4) | `cmpq %r10,%rdi; je` (2) + `addq $1,%r11; movq %r11,%rdi; shlq $2,%rdi; movdqa %xmm0,%xmm1; jmp` (5) | **`+10.2M` x2** |

Key observations:
- **Check #1 is an exact 6-instruction tie** (`PLIRON_X64_BOR_SHL_LEA` matched LLVM's `leaq 3(,%rdi,4)` cost).
- **LLVM also keeps a second bounds check** inside the loop (weights len, 2 insns/iter). Ours checks `left + i + 1 < width` (4 insns/iter, reloading `0x60(%rsp)` due to register pressure) for **`+4.58M` x2 (`+2.29M`/iter)** net.
- The larger single-loop tax is **non-`bcheck` loop-shape economics**: `movq %r11,%rdi; shlq $2,%rdi` (instead of `addq $4,%rdi`), backedge `movdqa %xmm0,%xmm1` copy, and split `cmp; je` + `jmp` (`+3` insns × `3.40M` ≈ **`+10.2M` x2 / `+5.1M`/iter**).
- In the `put_pixel` tail (`587f6..58876`, `1,113,600` iters): `x < width` / `y < height` checks cost `6.68M` x2 (`+3.34M`/iter), while `roundf` is exact parity (`120.58M` vs LLVM `120.53M`) and `cvttss2si` packing matches LLVM.

## 3. Full `image` `x2` gap accounting (`cae5b406` vs LLVM)

`llvm 715,565,547`, `pliron 841,250,464`, diff **`+125,684,917`** (`+62.84M`/iter, `1.1756x` x2 / `1.1861x` x2-x1):

| diff (`x2`) | LLVM (`x2`) | Pliron (`x2`) | function / bucket |
|---:|---:|---:|---|
| `+74,169,028` | `306,703,884` | `380,872,912` | `resize + horizontal_sample` (IV/backedge/spills + check #2 + `put_pixel`) |
| `+14,469,000` | `22,867,911` | `37,336,910` | `png::filter::filter_internal` + `png::filter::filter` |
| `+10,415,882` | `48,184,120` | `58,600,002` | `png::filter::paeth::unfilter` (`[i16; 3]` GPR exhaustion / SLP) |
| `+9,153,139` | `19,276,115` | `28,429,254` | `filter_symmetric_row` + `filter_symmetric_column` |
| `+8,955,350` | `0` | `8,955,350` | `CicpRgb::cast_pixels_from_subpixels::<u8, u8>` (scalar RGBA->RGB) |
| `+3,536,005` | `853,092` | `4,389,097` | `crc32fast::specialized::pclmulqdq::calculate` + **`__pliron_pliron_clmul64`** (new find: software clmul fallback!) |
| `+1,391,253` | `52,593,721` | `53,984,974` | `fdeflate::Decompressor::read(_compressed)` |
| `+3,840,231` | `13,977,974` | `17,818,205` | `gaussian_blur_inner` vs `blur` + `try_map` |
| `-2,457,635` | `22,425,664` | `19,968,029` | `popular_image::picture` vs `ImageBuffer::closure#0` (we beat LLVM) |

## Non-`bcheck` follow-up leads identified

1. **`__pliron_pliron_clmul64` in `crc32fast`** (`+3.54M` x2 / `+1.77M`/iter): x86-64 `crc32fast` is calling a software carryless-multiply helper instead of hardware `pclmulqdq`.
2. **`horizontal_sample` backedge `movdqa` + `movq; shlq $2`** (`~+10M` x2 / `+5M`/iter): structural IV/coalescing/block-layout gap when a bounds check splits the latch from the backedge.
3. **`png::filter::paeth::unfilter`** (`+10.42M` x2 / `+5.21M`/iter): SLP / `[i16; 3]` GPR spill territory.
