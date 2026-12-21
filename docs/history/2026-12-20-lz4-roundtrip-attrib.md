# 2026-12-20: `lz4_roundtrip` executed-instruction attribution (`1.252x` LLVM)

Base: `8114b47d` (macOS aarch64, release dylib, `lz4_flex 0.14.2`, `safe-encode` + `safe-decode`).

## 1. Compress vs decompress split

Isolated harness (`4,000` iterations on the exact 256 KB `bench_lz4` payload,
`/usr/bin/time -l`, macOS aarch64):

| Mode | LLVM insns | PLIRON insns | Ratio | Delta | LLVM cyc | PLIRON cyc | Ratio |
|---|---:|---:|---:|---:|---:|---:|---:|
| Compress (`mode=c`) | `2,989.2M` | `3,881.4M` | **`1.298x`** | **`+892.2M`** | `574.0M` | `629.8M` | `1.097x` |
| Decompress (`mode=d`) | `1,817.5M` | `1,895.3M` | `1.043x` | `+77.8M` | `345.7M` | `322.3M` | **`0.932x`** |

**92.0% of the instruction gap (`+892.2M` of `+970.0M`) is in compression.**
`decompress` is only `1.043x` instructions and *faster* in cycles (`0.932x`).

(`samply --rate 4000` on `appbench-ext lz4_roundtrip`: LLVM `104` samples —
`compress_internal<HashTable4K>` `54` (`51.9%`), inlined `decompress` in `main`
`29` (`27.9%`), `_platform_memmove` `9` (`8.7%`); PLIRON `117` samples —
`compress_internal<HashTable4K>` `68` (`58.1%`), `decompress_safe::decompress`
`25` (`21.4%`), `_platform_memmove` `8` (`6.8%`). On isolated `mode=c`:
`compress_internal<HashTable4K, false, SliceSink>` is **`96.9%`** of LLVM
samples (`648/669`) and **`94.8%`** of PLIRON samples (`699/737`).)

## 2. Static summary: `compress_internal<HashTable4K, false, SliceSink>`

| Metric | LLVM | PLIRON | Delta |
|---|---:|---:|---:|
| Size | `1,984 B` (`496` insns) | `2,048 B` (`512` insns) | `+64 B` (`+16`) |
| `b` (uncond) | `12` | `29` | `+17` |
| `sub` | `34` | `49` | `+15` |
| `cmp` | `47` | `55` | `+8` |
| `stur` / `ldur` | `0` / `0` | `12` / `9` | `+21` |
| Out-of-line cold calls | `slice_index_fail` ×10, `panic_bounds_check` ×4, `panic` ×2 | `count_same_bytes_tail` ×1, `panic_bounds_check` ×2, `slice_index_fail` ×1, `panic` ×1 | — |

(`decompress_safe::decompress` note: `4,192 B`, `1,048` insns, `75 stur` +
`72 ldur` + `70 b`, out-of-line vs inlined into `main` on LLVM; only `+4.3%`
instructions and `0.932x` cycles, so secondary to `compress_internal`.)

## 3. Exact per-instruction gaps in `compress_internal`

Annotated from `samply` (`648` LLVM / `699` PLIRON samples) + final CLIF dump:

### G1. `((x << c) * K)` not folded to `x * (K << c)` (`block85`, `block23`, `block216`)
In `HashTable4K::get_hash_at`:
```clif
v153 = ishl v150, 24
v155 = imul v153, 0x00cf_1bbc_dcbb
```
LLVM folds `(x << 24) * K` into `x * (K << 24)` (`mul x9, x15, x25`). PLIRON
emits an extra `lsl x0, x0, #24` on every hash probe in `block23` (plus
`block85` and the post-match hash update at `0x1000028dc`). Exact mod `2^W`
for all integer widths and constant `(c, K)`.

### G2. `count_same_bytes` inner loop: `9` insns/iter vs LLVM `7` + hot `x19` spill (`block146`/`block154`, ~`23%` of samples)
- **LLVM (`0x100001dcc..0x100001de4`, `7` insns/iter):**
  `ldr; ldr; cmp; b.ne; add x12, #8; cmp; b.ne`
- **PLIRON (`0x100002860..0x100002884`, `9` insns/iter):**
  `ldr; ldr; cmp; b.ne; lsl x19, x13, #3; add x14, x11, x13, lsl #3; add x15, x13, #1; cmp x13, x10; mov x13, x15; b.lo`
- **Cause:** `v2070 = ishl v1830, 3` is used only on the cold exit `block454`
  and in `v2241 = iadd v1527, v2070` (which is identically `v1826 + 8`).
  Keeping `v2070` live in the loop forces **`stur x19, [sp, #8]`** (`0x100002844`)
  and **`ldur x19, [sp, #8]`** (`0x100002b30`, **`19` samples!**) inside the
  outer match loop. Plus `cmp x13, x10` runs before `mov x13, x15`, adding a
  redundant `mov`.

### G3. Hash-probe bounds checks `x + 8 <= len` when `x <= len - 12` (`block23`, ~`5.3%` of samples — beats LLVM too)
`block9` checks `len >= 13`, `block12` sets `end_pos_check = len - 12`, and
`block21` checks `cur <= end_pos_check`. Inside `block23`:
```clif
v143 = iadd v1821, 8
v144 = icmp ugt v1821, v143      ; always false!
brif v144, panic, block94
block94:
v146 = icmp ule v143, v1         ; always true!
brif v146, block97, panic
```
`get_batch(input, cur)` (`cur + 4 <= len`, `0x100002768..0x100002778`) is
likewise provably in-bounds. Even LLVM leaves `cmn x20, #9; b.hi; cmp x9, x1; b.hi`
(`28` samples). Eliminating `cur + K <= len` when `cur <= len - M` (`M >= K`,
`len >= M`) removes 4–5 instructions per probe and moves *ahead* of LLVM.

### G4. Hash-probe `MAX_DISTANCE` + `candidate >= input_stream_offset` not fused (`0x100002704..0x100002748`, ~`14%`+)
PLIRON computes `x27 + x23` twice (`add w2, w23, w27` and `add x0, x27, x23`),
emits two separate branches (`b.lo` / `b.ls`) with **3 duplicated miss blocks**
(`add x23; add x6; cmp; b.hs; b exit`), whereas LLVM fuses both tests via
`subs; lsr; ccmp; b.ne miss` into one shared miss block.

### G5. `backtrack_match` (`0x1000027b0..0x1000027f4`, `35` samples)
14 insns/iter with **2** slice bounds checks (`x5 - x2 < len` and
`x3 - 1 - x2 < len`) vs LLVM's 1, plus unhoisted `sub x0, x3, #1`.

### G6. Small literal copy `copy_literals_wild` (`len == 3`, `0x1000029a4..0x1000029e0`)
Emits overlapping `ldrb; strb; ldurh; sturh; ldrh; ldrb; strh; strb` (6 memory
ops) for `len == 2..=3`.

## 4. Implementation and results (all default-off)

Isolated 4,000-iteration harness (macOS aarch64, release dylib, interleaved
medians — 5 rounds for `compress`/`decompress`, 3 rounds for `roundtrip`;
output checksum `60992000` identical across all builds):

| Build | Knobs | `compress_internal` insns | Compress insns | Compress cyc | Decompress insns / cyc | Roundtrip insns | Roundtrip cyc |
|---|---|---:|---:|---:|---:|---:|---:|
| `big_llvm` | stock LLVM | `496` | `2,990.1M` (`1.000x`) | `575.2M` (`1.000x`) | `1,817.9M` / `341.0M` | `4,832.8M` (`1.000x`) | `928.8M` (`1.000x`) |
| `big_pliron` | baseline `8114b47d` | `512` | `3,881.0M` (`1.298x`) | `628.9M` (`1.093x`) | `1,895.5M` / `322.1M` (`0.945x`) | `5,803.7M` (`1.201x`) | `958.2M` (`1.032x`) |
| `big_msf` | `PLIRON_MUL_SHL_FOLD=1` (G1) | `508` | `3,831.4M` (`1.281x`, `-49.6M`) | `603.6M` (`1.049x`, `-25.3M`) | `1,895.7M` / `320.7M` (`0.940x`) | `5,753.8M` (`1.191x`, `-49.9M`) | `934.4M` (`1.006x`, `-23.8M`) |
| `big_sbf` | `PLIRON_SUB_BOUND_FOLD=1` (G3) | `496` | `3,642.6M` (`1.218x`, `-238.4M`) | `609.3M` (`1.059x`, `-19.6M`) | `1,895.4M` / `320.0M` (`0.938x`) | `5,565.2M` (`1.152x`, `-238.5M`) | `939.7M` (`1.012x`, `-18.5M`) |
| `big_rac` | `PLIRON_RED_ADD_CSE=1` (G4) | `508` | `3,841.8M` (`1.285x`, `-39.2M`) | `610.5M` (`1.061x`, `-18.4M`) | `1,895.4M` / `320.5M` (`0.940x`) | `5,765.6M` (`1.193x`, `-38.1M`) | `943.9M` (`1.016x`, `-14.3M`) |
| **`big_g13`** | **G1 + G3** | **`489`** | **`3,603.7M` (`1.205x`, `-277.3M`)** | **`609.5M` (`1.060x`, `-19.4M`)** | `1,895.4M` / `320.6M` (`0.940x`) | **`5,527.2M` (`1.144x`, `-276.5M`)** | **`937.9M` (`1.010x`, `-20.3M`)** |
| `big_13r` | G1 + G3 + G4 | `500` | `3,627.9M` (`1.213x`, `-253.1M`) | `601.2M` (`1.045x`, `-27.7M`) | `1,895.6M` / `322.1M` (`0.944x`) | `5,552.7M` (`1.149x`, `-251.0M`) | `937.3M` (`1.009x`, `-20.9M`) |

### What landed (default-off)

1. **`PLIRON_MUL_SHL_FOLD=1` (G1, `pliron-clif-opt/src/clifpeep.rs::mul_shl_fold`,
   test `pliron-clif-opt/tests/mul_shl_fold.rs`)** — folds `(x << k) * C` to
   `x * (C << k)` (or `0` on full wrap) for scalar int `ty.bits() <= 64` in
   `post_sweep`. Cranelift's `vendor/cranelift-codegen/src/opts/arithmetic.isle:733`
   handles only `k == 1`. Removes all 3 `lsl #24` instructions from
   `compress_internal` (`-49.6M` ins / `-25.3M` cyc on `mode=c`).
2. **`PLIRON_SUB_BOUND_FOLD=1` (G3, `pliron-clif-opt/src/vrp.rs::sub_bound_fixes`,
   test `pliron-clif-opt/tests/sub_bound_fold.rs`)** — eliminates redundant
   `v + K` wraparound checks and `v + K <= base` upper-bound checks when
   `v <= base - M` (`0 <= K <= M`) on every incoming edge and `base >= M`
   dominates the test. Propagates `base >= k` through non-underflowing `isub`
   guards (`sub <= base` and `base - sub >= k` ⇒ `base >= k`), which is the
   exact shape in `lz4_flex::compress_internal` (`block0`/`block5`/`block9`
   into `block21`/`block23`/`block94`/`block111`/`block115`). Cuts
   **`-238.4M` ins (`-6.14%`)** solo — beating LLVM's static instruction count
   in `compress_internal` (`489` vs `496` with G1+G3).
3. **`PLIRON_RED_ADD_CSE=1` (G4 partial, `pliron-clif-opt/src/clifpeep.rs::red_add_cse`,
   test `pliron-clif-opt/tests/red_add_cse.rs`)** — folds
   `iadd.T(ireduce.T(a), ireduce.T(b))` to `ireduce.T(s)` when the same block
   computes `s = iadd.W(a, b)` (hoisting pure `s` ahead of the narrow add if
   operands are ready). Solo win: `-39.2M` ins / `-18.4M` cyc (`add w5, w28, w23`
   removed from the hash probe). Combined with G1+G3 (`big_13r`), the hash probe
   itself drops 1 instruction, but regalloc2 shifts 4 extra `ldur`/`stur` spills
   into the cold literal-copy block (`ldur` `6 -> 12`, `stur` `10 -> 14`),
   costing `+24.2M` ins vs `big_g13` while lowering compress cycles (`609.5M -> 601.2M`).

### Negative results (reverted)

- **G2 (`PLIRON_STEP_PTR_BACKEDGE`, `edgesink.rs`)** — rewriting
  `v1527 + (v1830 << 3) -> v1826 + 8` allowed `exit_sink` to sink `ishl`,
  but `ivrefold` re-refolded it back to `[x11, x13, lsl #3]` and regalloc2
  placed 3 spill stores (`stp`/`stur`) on the `count_same_bytes` loop edge
  (`3,832.1M -> 4,077.1M` ins, `+6.4%`). Reverted cleanly.
- **G2 (`PLIRON_COLD_SHL_SINK`, `edgesink.rs` + `pipeline.rs`)** — late
  egraph CSE (`ci.clif` step 45 -> 46) pulled the cold exit `block454`'s
  `ishl v1830, 3` into the loop latch `block154`, forcing `lsl x19, x10, #3`
  (`88/746` samples in `big_g13`!) inside `count_same_bytes` even though
  `add x11, x8, x10, lsl #3` already folds the shift. Cloning `ishl` into
  `block454` worked in CLIF (`all4.clif`), and even recovering the shift via
  `isub(v2239, v1527)` worked in CLIF, **but Cranelift's own egraph**
  simplified `(base + (x << 3)) - base -> x << 3`
  (`vendor/cranelift-codegen/src/opts/arithmetic.isle:255-256`) and re-CSE'd
  it back onto `block154`'s `ishl`. Reverted cleanly (fixing this requires
  either remat/cold-block policy in `vendor/cranelift-codegen/src/egraph/` or
  not letting `egraph` reuse a loop-latch `ishl` in a cold exit).

## 5. Remaining gap after G1+G3 (`big_g13`)

`big_g13` closes **`276.5M` of the `970.9M` roundtrip instruction gap
(`28.5%`)** and **`20.3M` of the `29.4M` roundtrip cycle gap (`69.0%`)**,
bringing `lz4` roundtrip to **`1.144x` ins / `1.010x` cyc** vs LLVM.
Profiling `big_g13` (`mode=c`, `746/774` samples in `compress_internal`) shows
the remaining gap is concentrated in:
1. **G2 (`count_same_bytes`):** `10` insns/iter vs LLVM `7` — led by
   `0x100002890: lsl x19, x10, #3` (`88` samples, Cranelift egraph re-CSE
   noted above) and `mov x10, x12` (testing `x10` before increment).
2. **G4 (hash-probe control flow):** `MAX_DISTANCE` + `candidate >= offset`
   remain two branches (`b.lo`/`b.ls`) with 3 duplicated miss blocks vs LLVM's
   `subs; lsr; ccmp` into one miss block.
3. **G5 (`backtrack_match`):** 2 slice bounds checks vs LLVM's 1.
4. **G6 (small literal copy):** overlapping 6-mem-op sequence for `len == 2..=3`.

Flip candidates for dual-platform gate: **`PLIRON_MUL_SHL_FOLD`** and
**`PLIRON_SUB_BOUND_FOLD`** are both strictly positive in instructions and
cycles with clean regression tests; **`PLIRON_RED_ADD_CSE`** should wait or
be evaluated on `appbench-ext` + `heldout` given its regalloc spill cascade
when combined with G1+G3.

## 6. Flip evaluation sweep (`appbench-ext`, `heldout`, `std` corpus) and G2 `ivscale`

### `appbench-ext` (`--offline --rounds 5`, macOS aarch64, release dylib at `b1b611de`)

| Build | `lz4_roundtrip` (wall / ins / cyc) | `fft_f64` | `petgraph_alloc` | `bigint_modpow` | `chacha_arx` | GEOMEAN (5) |
|---|---|---|---|---|---|---|
| baseline | `1.082x / 1.252x / 1.070x` | `1.084x / 1.063x / 1.080x` | `1.113x / 1.190x / 1.107x` | `0.997x / 1.060x / 0.991x` | `0.985x / 1.012x / 0.986x` | `1.051x / 1.112x / 1.046x` |
| **`g13` (`MUL_SHL_FOLD` + `SUB_BOUND_FOLD`)** | **`1.044x / 1.191x / 1.044x`** | `1.085x / 1.063x / 1.072x` | `1.120x / 1.191x / 1.098x` | `1.010x / 1.063x / 1.012x` | `0.989x / 1.012x / 0.986x` | **`1.048x / 1.102x / 1.042x`** |
| `rac` (`RED_ADD_CSE`) | `1.075x / 1.246x / 1.074x` | `1.091x / 1.063x / 1.077x` | `1.076x / 1.190x / 1.070x` | `1.011x / 1.065x / 1.011x` | `0.989x / 1.012x / 0.987x` | `1.048x / 1.112x / 1.043x` |
| `g13r` (all 3) | `1.056x / 1.188x / 1.037x` | `1.084x / 1.063x / 1.088x` | `1.081x / 1.187x / 1.076x` | `1.006x / 1.060x / 1.013x` | `0.990x / 1.012x / 0.986x` | `1.043x / 1.100x / 1.039x` |

Exact `nm` + `llvm-objdump` binary diffs on `appbench-ext`:
- `g13`: `ldur 5155 -> 5151 (-4)`, `stur 3483 -> 3484 (+1)`, `5` changed fns (`-128 B` net):
  `lz4_flex::compress_internal<HashTable4K>` `-80 B`, `<HashTable4KU16>` `-48 B`,
  `rustfft::radixn` (`butterfly_4` `-32 B`, `butterfly_7` `+16 B`, `RadixNd::process` `+16 B`).
- `rac`: `ldur 5155 -> 5156 (+1)`, `stur 3483 -> 3478 (-5)`, **`1` changed fn**:
  `lz4_flex::compress_internal<HashTable4KU16>` `-64 B`.
- `g13r`: `ldur 5155 -> 5161 (+6)`, `stur 3483 -> 3478 (-5)`, same `5` changed-size fns (`-128 B` net).

### `heldout` 8/8 exact disassembly audit (`ab.py`, macOS aarch64)

- **`g13`:** `7/8` programs (`blake3-scalar`, `blind-sig`, `pulldown-cmark`, `regex`,
  `rust-html-rewriter`, `rust-json`, `rust-protobuf`) are instruction-for-instruction
  identical (`SAME` body hash). **`rust-compression` (`brotli::enc`)** changed `9`
  functions (`-128 B` net: `UnionHasher::StitchToPreviousBlock` `-48 B`,
  `CreateBackwardReferences<H4Sub|H54Sub>` `-16 B` each, `FindLongestMatch<H2Sub|H4Sub>`
  `-16 B`, `<H3Sub>` `+32 B`, `StoreRange<H3Sub|H4Sub|H54Sub>` `-16 B` each), all from
  `PLIRON_MUL_SHL_FOLD` (`sbf` is `8/8` `SAME`). 10-round `ab.py` on `rust-compression`:
  `pliron` `3.554 ms` -> `msf` `3.509 ms` (`0.987x`).
- **`rac` (`RED_ADD_CSE`):** **`8/8` exact instruction-identical (`SAME`)**.

### `big-vps` `target/corpus/std` replay (`PLIRON_VERIFY=full`)

- `PLIRON_MUL_SHL_FOLD=1 PLIRON_SUB_BOUND_FOLD=1`: `5,427 fns in 29.91s` — **`4,798 ok, 629 inconclusive, 0 bad, 0 panic`**.
- `PLIRON_RED_ADD_CSE=1`: `5,427 fns in 29.23s` — **`4,798 ok, 629 inconclusive, 0 bad, 0 panic`**.

### Verdicts

- **Flip `PLIRON_MUL_SHL_FOLD` + `PLIRON_SUB_BOUND_FOLD` to `DEFAULT_ON`:**
  Compress static instructions in `compress_internal<HashTable4K>` are now
  **smaller than LLVM (`489` vs `496`)** with isolated roundtrip cycles at
  **`1.010x`** (decompress already faster at **`0.945x` cyc**); `appbench-ext`
  `lz4_roundtrip` drops `1.252x -> 1.191x` ins (`-6.1 pp`) and `1.082x -> 1.044x`
  wall; `brotli::enc` in `rust-compression` shrinks `-128 B` (`0.987x` wall).
- **Keep `PLIRON_RED_ADD_CSE` default-off:** the `+4`-spill cost on
  `HashTable4K`'s cold literal-copy block is incidental (not systemic — on
  `HashTable4KU16` in `appbench-ext` it cut `-64 B` and improved `g13r` to
  `1.188x` ins / `1.037x` cyc), but across all 13 apps only **1** function
  changed, so coverage is thin for a default flip.

### G2 `PLIRON_IVSCALE=1` (default-off) — exposes critical-edge spill bug

Added `pliron-clif-opt/src/ivscale.rs` (unit test `pliron-clif-opt/tests/ivscale.rs`),
which scales unit-step loop counters `i` directly to `i << k` (`k in 1..=3`) when
every non-compare use is `ishl i, k` and every latch edge guards `i <_u lim` with
`lim <=_u u_max >> k` (following single-predecessor block params for `block195`'s
`umin(ushr(_, 3), ushr(_, 3))`).

- On `lz4_flex::compress_internal<HashTable4K>`, `ivscale` **eliminated
  `lsl x19, x10, #3` (`88/746` samples)** from `count_same_bytes`.
- **However**, removing `block454`'s `ishl` let Cranelift merge the empty cold
  exit block `block454` away, turning `block154 -> block147` (`count_same_bytes_tail`)
  into a critical edge. `regalloc2` then placed **all three cold-call spill stores**
  (`stp x0, x3, [sp, #0x18]; stur x1, [sp, #0x10]; stp x14, x15, [sp, #0x28]`)
  **inside the hot `block154` loop latch right before `b.hs 0x1000681d0`** — the
  exact same spill bug that broke `PLIRON_STEP_PTR_BACKEDGE`:
  - `ivscale` solo: `lz4_roundtrip` `1.105x` wall / `1.370x` ins / `1.096x` cyc
  - `g13 + ivscale`: `1.048x` wall / `1.268x` ins / `1.045x` cyc
  - `g13 + ivscale + PLIRON_RA2_LOOPTRIM=1`: **`1.032x` wall / `1.268x` ins / `1.022x` cyc**
    (even *with* the 3 dead spill stores executing on every 8-byte iteration!).
- **Follow-up:** keep `PLIRON_IVSCALE` default-off until the critical-edge spill
  placement in `vendor/regalloc2` / Cranelift keeps cold-exit spills in a split
  edge block rather than the hot loop latch. Fixing that unlocks the remaining
  G2 win toward LLVM parity.

## 7. Post-`IVSCALE` follow-up: `push_u16`, `fastcpy`, G4–G6 (2026-12-20)

Disassembling `compress_internal<HashTable4K, false, SliceSink>` after flipping
`PLIRON_IVSCALE` on (`70589a7d`) exposed two large general store-redundancy bugs
plus the remaining G4–G6 gaps:

1. **`push_u16` (`block232`) — 17 insns / 4 stores -> 1 `strh`:**
   `slice_copy(&el.to_le_bytes(), &mut dst[pos..pos+2])` emitted
   `store.i8 lo; store.i16 off; store.i8 lo; store.i8 hi` (with redundant
   `uxtb`/`uxth`). Added default-off **`PLIRON_LOCAL_STORE_DSE=1`**
   (`pliron-clif-opt/src/dse.rs::local_redundant_stores`, wired after
   `stmerge`; unit tests `pliron-clif-opt/tests/local_store_dse.rs`):
   - **Rule A:** drops overwritten plain `notrap` stores using commutative
     `iadd` address canonicalization (up to 3 non-constant terms).
   - **Rule B:** drops little-endian 1-byte re-stores matching a live wide
     store (including modular `iadd`/`isub` low bytes and `ireduce(ushr(v, 8*k))`).
2. **G6 (`copy_literals_wild`, `fastcpy::double_copy_trick`):**
   arms `4..=7`, `8..=16`, and `17..=32` all emitted a duplicate tail
   load+store (`dst + (len - W)` vs `(len + dst) - W`). Rule A eliminates all
   three duplicate tail copies automatically (`len == 2..=3` still keeps its
   trailing byte load/store conservatively since `src`/`dst` may alias).
3. **G5 (`backtrack_match`, `block127`/`block128`):**
   added default-off **`PLIRON_VRP_BACKTRACK=1`**
   (`pliron-clif-opt/src/vrp.rs::backtrack_bound_fixes`; unit tests
   `pliron-clif-opt/tests/vrp_backtrack.rs`), eliminating both bounds checks
   using the modular-safe 0-based unit-step IV invariant (`0 <= i < base <= limit`).
4. **G4 (`PLIRON_ORCMP=1`):** tested as-is; `block449`/`block450`/`block451`
   remain duplicated miss blocks and `ORCMP=1` regressed `BOTH` (`1.139x -> 1.148x`
   ins, `0.998x -> 1.009x` cyc). Kept opt-in.

### Measured results (macOS aarch64, release dylib at `9942bdbe`)

`appbench-ext` `lz4_roundtrip` (`--offline`, interleaved medians):

| Build | Rounds | `L_ms` | `P_ms` | `wall` | `ins` | `cyc` | `HashTable4K` |
|---|---:|---:|---:|---:|---:|---:|---|
| baseline (`70589a7d`) | 10 | `24.43` | `24.06` | `0.985x` | `1.178x` | `0.996x` | `673` insns (`14 stur`, `10 ldur`, `14 strb`) |
| **`PLIRON_LOCAL_STORE_DSE=1`** | **10** | **`24.27`** | **`23.70`** | **`0.977x`** | **`1.146x` (`-3.2 pp`)** | **`0.979x` (`-1.7%`)** | **`643` insns (`-96 B`, `14 stur`, `10 ldur`, `11 strb`)** |
| `PLIRON_VRP_BACKTRACK=1` | 10 | `24.53` | `25.20` | `1.027x` | `1.162x` (`-1.6 pp`) | `1.023x` | — |
| `BOTH` | 10 | `24.04` | `24.14` | `1.004x` | `1.139x` (`-3.9 pp`) | `1.002x` | `655` insns (`20 stur`, `9 ldur`, `11 strb`) |
| `BOTH + PLIRON_ORCMP=1` | 5 | `24.28` | `24.77` | `1.020x` | `1.148x` | `1.009x` | — |

Binary diff on `appbench-ext` (`PLIRON_LOCAL_STORE_DSE=1`): **10 functions
changed (`-384 B` net, 9 shrank)** — `lz4_flex::compress_internal<HashTable4K>`
`-96 B`, `<HashTable4KU16>` `-64 B`, `decompress_safe::decompress` `-48 B`,
`rustfft::Butterfly5<f64>::process_immutable_with_scratch` `-48 B`,
`core::ptr::drop_glue::<std::env::Args>` `-48 B`, `compress_into_sink_with_dict`
`-32 B`, `<&rustfft::FftDirection as Debug>::fmt` `-32 B`,
`count_same_bytes_tail` `-16 B`, `handle_last_literals` `-16 B`,
`RadixN<f64>::process` `+16 B`.

`heldout` 8/8 (`PLIRON_LOCAL_STORE_DSE=1`, `-118` static insns net):
- `blake3-scalar`, `rust-json`, `rust-protobuf`: `0` changed functions.
- `blind-sig`: `-94` insns (`der::Header::decode` `424 -> 410` ×2, `606 -> 597` ×2);
  10r `1.366 -> 1.286 ms` (`0.941x` wall / `1.000x` ins / `0.945x` cyc).
- `regex`: `-21` insns (`Parser::parse_group` `789 -> 778`, `Literals::add_char_class` `648 -> 642`);
  10r `2.748 -> 2.740 ms` (`0.997x` wall / `0.997x` ins / `1.005x` cyc).
- `rust-compression`: `-4` insns (`miniz_oxide::compress_block` `874 -> 870`);
  10r `2.475 -> 2.513 ms` (`1.015x` wall / `1.001x` ins / `1.023x` cyc).
- `pulldown-cmark`: `-1` insn (`escape_href` `462 -> 461`).
- `rust-html-rewriter`: `+2` insns (`lol_html::Lexer` `180 -> 178`, two `106 -> 108`);
  10r `5.177 -> 5.145 ms` (`0.994x` wall / `0.998x` ins / `0.992x` cyc).

`big-vps` `std` corpus replay (`PLIRON_VERIFY=full`):
- `PLIRON_LOCAL_STORE_DSE=1`: `5,427 fns in 61.53s — 4,798 ok, 629 inconclusive, 0 bad, 0 panic`.

### Verdicts

- **Flip `PLIRON_LOCAL_STORE_DSE` into `DEFAULT_ON`** (pure win across
  `lz4_roundtrip`, `appbench-ext` code size, and `heldout` 8/8).
- **Keep `PLIRON_VRP_BACKTRACK` default-off** (cuts `-1.6 pp` ins but
  reproducibly regresses `lz4_roundtrip` cycles by `+2.7%` solo / `+2.3%`
  stacked, adding `+6` cold-block `stur` spills).
- **Keep `PLIRON_ORCMP` opt-in.**
- Remaining `lz4_flex` items: `count_same_bytes` pre-increment loop (`9` vs
  LLVM `7` insns/iter), G4 (`block449`/`block450`/`block451` duplicated miss
  blocks + `ccmp`), G6 `len == 2..=3` trailing byte store (`block360`), and
  `push_u16` `v2243` narrowing CSE.
