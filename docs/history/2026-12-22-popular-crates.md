# 2026-12-22: runtime on ten popular crates

New harness `bench/popular/` (README there): one pinned driver crate per
library, a deterministic in-memory workload, `run.py` for
instructions/cycles/wall per iteration against stock rustc (interleaved,
ITERS and 2·ITERS, keyed backend path), and `irdiff.py` for exact counts
per function and source line (callgrind, aarch64-linux-musl in docker,
`counts(2K) - counts(K)`). The roster is the one the user approved, in
rank order; two slots are substitutes (zstd -> ruzstd, polars/arrow2 ->
arrow-rs, see the README).

## Numbers

macOS (M-series), 5 interleaved rounds at `de1b2aa0`, per iteration,
pliron/LLVM. Instructions are `(min X(2N) - min X(N))/N`: on this loaded
machine (load 16-34, other agents) the kernel adds 0.1-0.3% to a
process's count, so the minimum is the estimate; the median of
per-round differences agreed within 0.5% everywhere. "exact" is the
callgrind count on aarch64-linux-musl (one or two iterations).

| crate (pin) | instr | cycles | exact | where the gap is |
|---|---:|---:|---:|---|
| ripgrep (grep-searcher 0.1.18) | 1.069x | 1.070x | 1.114x | PikeVM `search_imp` +66M (−25M LLVM `memcpy` calls we inline: ~+41M net), Teddy NEON +13.6M with `vqtbl1q_u8` an out-of-line stub call |
| rayon 1.12.0 (1 worker) | 1.199x | 1.261x | 1.196x | pdqsort: `recurse` +22M, insertion sort +5M |
| blake3 1.8.9 `pure` | 1.010x | 1.034x | — | near parity (heldout's blake3-scalar is the same compressor) |
| zstd slot: ruzstd 0.9.1 | 1.223x | 1.089x | 1.265x | encoder only; the decoder is at parity (−4.5M) |
| image 0.25.10 (png) | 2.551x | 2.515x | 2.433x | scalar loops LLVM vectorizes |
| polars/arrow2 slot: arrow 60.2.0 | 1.395x | 1.001x | 1.350x | sort, f64 lane aggregates, compare kernels; memory-bound: cycles at parity |
| csv 1.4.0 | 1.093x | 0.977x | 1.102x | `csv_core::Reader::read_record` +41.8M |
| sha2 0.11.3 | 5.826x | 2.450x | 1.745x | crypto-extension intrinsics as stub calls |
| httparse 1.10.1 | 1.603x | 1.259x | 1.621x | `parse_headers_iter_uninit` (93%) |
| tokio 1.55.0 (current_thread) | 1.245x | 1.302x | 1.242x | diffuse: drop glue, `catch_unwind` closures, a 512-byte `memset` |

Geomean of the ten: instructions **1.533x**, cycles **1.311x**; without
sha2 1.321x / 1.223x. Wall time (`ms` column of `run.py`) follows cycles
with more noise.

Determinism: every crate's checksum equals LLVM's at both ITERS. rayon's
count was not deterministic with a pool fed from outside (idle workers
spin, 0.9% between identical runs); the loop runs inside
`pool.install` with one worker. tokio's current-thread runtime with a
task always ready never parks: ±0.15%, as the single-threaded crates.

## Bugs found on the way

- **image trapped** (SIGTRAP): `llvm.aarch64.neon.pmull64` (`vmull_p64`)
  and `pmull.v8i16` had no stub body and fell back to `brk #1`; crc32fast
  1.5.6's PMULL path runs behind `has_pmull()`. Fixed in `de1b2aa0`
  (stanza `pmull`, traps without the fix). Every other unknown aarch64
  intrinsic still falls back to `brk #1` at run time
  (`src/asm.rs` `llvm_intrinsic_stub`), not a compile error.
- **chrono 0.4.46 ICE** (arrow's dependency): `clifpeep::cparm` inside
  `ifconv2` corrupted a branch argument list (`BlockCall::block` unwrap in
  `ControlFlowGraph::compute`) in `tz_info::rule::TransitionRule::…`. It
  was `rangefold0` sharing the list, fixed the same day upstream in
  `f0189c46`; the 307-function chrono corpus replays clean after it.

## Genus per crate

**sha2** (exact 1.745x; macOS 5.8x because there SHA-512 also takes the
crypto path, which valgrind does not offer). `sha256h/h2/su0/su1` (and
`sha512h*` on macOS) are one-instruction asm stubs reached by `bl`:
`aarch64_sha2::compress` 3.9M -> 21.1M plus 4.1M in the stubs, the
q registers spilled around every call. SHA-512's soft path is +28%.
Fix direction: lower `llvm.aarch64.crypto.*` inline (vendored Cranelift
instructions, as `neon_pairwise` does for the pairwise ops with CLIF).

**httparse** (exact 1.621x). 93% in `parse_headers_iter_uninit`.
- `offsetnz`'s `clz`, `for (i, b) in x.to_ne_bytes().iter().copied().enumerate()`,
  stays a byte loop through a stack slot. LLVM unrolls it to a
  `tst #0xff/#0xff00/..` chain on the register.
- `vqtbl1q_u8` is a stub call (two per 16 bytes) with the vectors spilled
  around it.
- `BITMAPS` and the `movi` constants are reloaded on every trip because
  of the calls.
- Fix direction: `tbl1_v16i8` is CLIF `swizzle` (same out-of-range-is-0
  semantics, `tbl` on aarch64), which ripgrep's Teddy also wants. Also
  full unrolling of constant 8-trip byte loops over `to_ne_bytes()`.

**image** (exact 2.433x). Missing auto-vectorization of byte-wise loops:
- png `filter`/`filter_internal` and paeth `unfilter`: 11.3M -> 131.4M.
  LLVM's are 32-byte `ldp q; uhadd; sub; stp q` loops (Sub/Up/Avg/Paeth
  over zipped row slices); ours are scalar.
- `CicpRgb::cast_pixels_by_layout` (`to_rgb8`/`to_luma8`): +61M.
- Lanczos `horizontal_sample`: ~+105M net of inlining. It is f32
  multiply-add plus an f32->u8 `NumCast` with a range check, and `roundf`
  is a libm call (+6M; LLVM `frinta`).

**rayon** (exact 1.196x). 82% in `rayon::slice::sort::recurse`:
- Right tracing loop: 9 instructions vs 8 (no post-indexed
  `ldr [x], #-4`).
- `partition_in_blocks`' cyclic swap: 18-20 vs 10 per trip over 1.6M
  trips:
  - `-(x+1)` is `add; neg` where LLVM has `mvn`; the egraph has no
    `ineg(iadd x, 1) -> bnot x` rule;
  - a shared index replaces pre-indexed `ldrb [x, #1]!`;
  - the incremented IV does not coalesce (`mov; b` on the latch);
  - we count up with `add; cmp` where LLVM counts down with `subs`.
- Insertion sort's `for j in (0..i-1).rev()` with a break: 11 vs 6 per
  trip. It is not rotated (test on top, `b` back), and it indexes with
  `sub; ldr [x, x, lsl #2]` where LLVM uses a `str [x], #-4` pointer and
  a `cbnz` down-counter.

**zstd/ruzstd** (exact 1.265x). The decoder is at parity. The encoder:
- `#[cold] write_bits_64_cold` is inlined into `write_bits_64`, which then
  stays a call from `encode_sequences`/`compress_block` (+39M). LLVM
  inlines the hot wrapper and keeps the cold half out.
- `common_prefix_len`'s `chunks_exact(8)` slice equality becomes `memcmp`
  calls (+18M in musl's byte loop).
- The match generator's `next_sequence` loop.

**tokio** (exact 1.242x). No single hot spot.
- tokio's `WakeList::new()` is `[MaybeUninit::uninit(); 32]`: we zero the
  512 bytes with a `memset` on every semaphore release, `notify_waiters`
  and `close` (+5.75M). LLVM emits nothing for an undef fill.
- Drop glue is left out of line (`drop_glue` +10.7M).
- The scheduler's `catch_unwind` closures and `poll_acquire` split
  differently by inlining.

**ripgrep** (exact 1.114x):
- PikeVM `search_imp` +66M. `mem::swap(curr, next)` of `ActiveStates` is
  24 q-register loads/stores per byte on our side; LLVM spends 25M in
  `memcpy` calls instead, so ~+41M net.
- Teddy `SlimNeon::find` +13.6M, and the `tbl1` stub +3.9M.
- grep-searcher's line handling is split differently by inlining (net
  ~+3M).

**csv** (exact 1.102x). `csv_core::Reader::read_record` +41.8M (79%). In
the per-byte DFA loop and in `scan_and_copy`:
- `input[nin]` is reloaded 2-3 times;
- the invariant `self + 0x10/0x118/0x162` table bases are recomputed
  (`add; ldrb` per lookup);
- `self.line` is reloaded every byte (no noalias between `&mut self` and
  the output slice).
The serde row path is +8.7M net after inlining splits.

**arrow** (exact 1.350x, cycles at parity: memory-bound).
- `sort_to_indices` over `(u32, i64)`: +8.7M net of inlining, plus
  `Ord::cmp` (`cmp.rs:2316`) +15.6M.
- f64 `min`/`max`/`sum` lane aggregates: +12.6M; LLVM pairs the two lanes.
- `cmp::lt` + `collect_bool` and the `LIKE` `BooleanArray` builder: +20M.
- memchr's Rabin-Karp: +7.5M.

## Fix candidates, by reach

1. Inline lowering of the aarch64 stub intrinsics. `tbl1_v16i8` ->
   `swizzle` is a few lines in `lower.rs` next to `neon_pairwise`
   (httparse, ripgrep). The crypto ops need vendored instructions
   (sha2, aes).
2. Byte-loop vectorization of zipped slices (png filters, pixel casts):
   image's 2.4x.
3. Inliner: a `#[cold]` callee should not be inlined into a small hot
   wrapper (ruzstd).
4. An undef array fill should not be zeroed (tokio `WakeList`).
5. Loop shape in multi-exit loops: rotation, pointer IVs, count-down,
   and `ineg(iadd x, 1) -> bnot` (rayon, csv).
6. `roundf` -> `frinta` inline (image).

## Correctness and compile cost (the correctness lane)

The sections above are the runtime lane's (`bench/popular/`). This one
covers each crate's own test suite under pliron against stock LLVM, and
the cost of compiling the crate's whole dependency tree.

### Method

**Correctness.** `harness/crates.py --deps pliron` runs a crate's own
suite with `cargo test --release`, once under stock rustc and once with
the keyed backend copy. Every dependency, build script, proc macro and
doc test goes through the backend. It reports:
- tests that pass under stock and fail under pliron;
- test binaries that crash;
- builds that panic.

The six roster crates not in tiers 1-2 are tier 4 (`8ee149a6`). The
published package lacks test data in most of them, so the repo at the
release tag is used:

| crate | version | source | `cargo test` args |
|---|---|---|---|
| ripgrep | 16.0.0 | git `16.0.0` | `--workspace` |
| rayon | 1.12.0 | crates.io (tier 2) | |
| blake3 | 1.8.7 | git `1.8.7` (tier 1) | |
| zstd | 0.14.6 | git `v0.14.6`, with submodules | |
| image | 0.25.10 | git `v0.25.10` | |
| polars | 0.55.2 | git `rs-0.55.2` | `-p polars-core --lib --features object` |
| csv | 1.4.0 | git `1.4.0` | |
| sha2 | 0.11.1 | crates.io (tier 1) | |
| httparse | 1.10.1 | git `v1.10.1` | |
| tokio | 1.54.1 | git (tier 2) | `--features full,test-util` |

Two harness fixes were needed:
- zstd's package has neither its test assets nor the
  `zstd-sys/src/bindings_zstd.rs` its tests include. zstd now comes from
  the repo, and `fetch_git` clones submodules (zstd's C sources).
- polars-core's lib tests do not build without `object`
  (`datatypes/proptest.rs` imports `PolarsObjectSafe` unconditionally).

**Compile cost.** `harness/popctime.py` (`ae2a5000`, `f2b32133`) measures
`cargo build --release` of the whole tree: every dependency, build script
and proc macro through the backend under test. Each build starts from a
clean target dir, with `CARGO_INCREMENTAL=0` and no rustc wrapper; the
pliron side also gets a fresh `PLIRON_CACHE_DIR` (a cold step cache).
`harness/ctime.py` instead times one rustc with its dependencies
prebuilt by stock. popctime reports:

- **wall**: cargo's wall time;
- **cpu**: user + system time of cargo and every rustc (`wait4`);
- **rss**: the largest peak RSS of any one process;
- **text**: `__text` bytes of every rlib, dylib and binary cargo built.

The first version set `PLIRON_STEPCACHE_DIR`, which no code reads, so its
pliron builds hit the shared warm `~/.cache/pliron-steps`. ripgrep's
pliron CPU read 51 s there and 92 s cold: numbers from before `f2b32133`
are not valid.

### Correctness, macOS aarch64

| crate | stock pass/fail | pliron pass/fail | verdict |
|---|---|---|---|
| ripgrep 16.0.0 | 1377/0 | 1377/0 | ok (`9618e961`) |
| rayon 1.12.0 | 578/0 | 578/0 | ok (`8ee149a6`) |
| blake3 1.8.7 | 50/0 | 50/0 | ok (`8ee149a6`) |
| zstd 0.14.6 | 104/0 | 104/0 | ok (`8ee149a6`) |
| image 0.25.10 | 361/1 | 361/1 | ok (`6801e3d1`), after three fixes below |
| polars-core 0.55.2 | 106/2 | 106/2 | ok after the sroa fix below; the 2 (proptest `scalar_cast`) fail under stock too |
| csv 1.4.0 | 280/41 | 280/41 | ok (`9618e961`); the 41 fail under stock too |
| sha2 0.11.1 | 16/0 | 16/0 | ok (`8ee149a6`) |
| httparse 1.10.1 | 368/0 | 368/0 | ok (`9618e961`) |
| tokio 1.54.1 | 2310/0 | 2310/0 | ok (`8ee149a6`) |

**No pliron-only test failure left.** image found three pliron-only bugs,
two compiler panics and a trap at run time. polars-core found one
miscompile. Each is fixed with a test that fails without the fix.

#### image 1: aarch64 `CMN_NARROW` sinks a load that min/max reads again (`08e21c21`)

zune-jpeg 0.5.17's `headers::validate_progression` panicked in the
Cranelift lowering:

```
vendor/cranelift-codegen/src/machinst/lower.rs:2519
assertion failed: !self.inst_sunk.contains(&inst)
  put_value_in_regs <- put_in_reg <- constructor_lower_select_cond <- constructor_lower
```

The final CLIF has `smax (load.i8 notrap ..), 0`. aarch64 lowers scalar
`smax x, y` as `lower_select (emit_icmp sgt x y) x y`. `emit_icmp`'s
`CMN_NARROW` rule 12 (8/16-bit signed compare against a constant) puts
its operand in a register through `put_in_reg_sext32_sink`, which sinks a
single-use narrow load into `ldrsb`. The load has one CLIF use, but the
`smax` lowering reads it twice: the `csel` then read the sunk load.

Fix: the sink happens only when the root instruction being lowered does
not read the value itself (`sext_sink_ok`, `Lower::root_rereads`). An
`icmp`, or a `brif`/`select` that merges it, does not read it again; a
`smax` does. Test `minmax_of_a_narrow_load_keeps_the_load`
(`pliron-clif-opt/tests/aarch64_cmn_narrow.rs`) compiles and runs
`smax`/`smin` of an `i8` load against four constants for all 256 values,
and panics without the check. `PLIRON_CMN_NARROW=0` avoided the bug.
First failing: `CMN_NARROW` default on (2026-11-23).

#### image 2: `irunroll` carried a promoted slot out of a loop (`8dcf94b0`)

image-webp 0.2.5's `lossy::prediction::predict_4x4` panicked in pliron's
lowering:

```
pliron-clif-lower/src/lower.rs:6253
value used before its definition was lowered in ..predict_4x4: defined by
`llvm.alloca` in block .. (known block: true)
  FnLower::get <- block_args <- lower_op_inner
```

These avoided it: `PLIRON_SROA=0`, `PLIRON_INLINE=0`. These did not:
`PLIRON_LUTCORR=0`, `PLIRON_DEADFN=0`, eight sroa sub-knobs. A dominance
check over the `PLIRON_DUMPFN` dumps of every IR-opt phase found no use
before a def. What the `sroa` phase changed: a panic block shared by a
loop's exits (`slice_index_fail`, reading an inlined callee's two `usize`
slots) gained two pointer parameters, and each copy of the unrolled loop
passed its own slots.

`irunroll` (inside `sroa::run`) unrolled the loop. Its LCSSA repair
carries values defined in the body to uses outside it through new block
parameters. The slots were promoted (`st.promoted`), and lowering keeps a
promoted alloca as SSA variables with no address, so the branch argument
had no value.

Fix: `plan_lcssa_repair` refuses a loop when a value it would carry out
is a promoted slot. Test `irunroll_keeps_promoted_slots_out_of_exit_block_args`
(`pliron-ir-opt/tests/carbon_toml_syn.rs`) builds a 3-trip counted loop
whose body holds a promoted slot that a cold exit reads. It checks that
every use of a promoted slot left is a load or store address, and fails
without the fix (`promoted slot used by llvm.cond_br`).

#### image 3: `llvm.aarch64.neon.rshrn` was a `brk #1` stub (`6801e3d1`)

With both panics fixed, image's unit tests, `tests/limits.rs` and
`tests/truncate_images.rs` died with SIGTRAP in
`__pliron_llvm_aarch64_neon_rshrn_v4i16`. That is `vrshrn_n_s32` in
zune-jpeg's NEON IDCT, the same fallback as the `pmull` stubs above.
`rshrn` joins the shift-narrow table as `urshl` by the negated count,
then `xtn`: the rounded shift in full precision, then the low half of
each lane, as in Arm's `RShrN`. Stanza `rshrn` checks
`vrshrn_n_u16/u32/u64` at three shift counts each against a scalar model
and stock's output, and traps without the stub. A scan of every test
binary in image's pliron build (every `__pliron_llvm_*` symbol whose
first instruction is `brk`) found no other.

#### polars: sroa split an alloca whose address left as an integer

polars-core's unit-test binary died with SIGSEGV under pliron, every run,
in `frame::row::transpose::test::test_transpose`. It fails alone too. The
fault is on a rayon worker, in the fold of `numeric_transpose::<Int32Type>`'s
no-null branch:

```rust
let values_buf_ptr = &mut values_buf as *mut Vec<Vec<T::Native>> as usize;
RAYON.install(|| { .. *(values_buf_ptr as *mut Vec<Vec<T>>) .. });
```

```
ldr x1, [x23]      ; values_buf_ptr, from the closure's capture
ldr x1, [x1, #8]   ; values_buf.ptr: 0
ldr x1, [x1, #8]   ; fault at 0x8
```

The `Vec` header at `&values_buf` had never been written. In the
`PLIRON_DUMPFN` dumps the `sroa` phase split `values_buf` into three
scalars. The `ptrtoint` moved to a fresh 24-byte copy, written back only
ahead of the drop glue on the unwind path. sroa takes a `ptrtoint` as
harmless when the integer never becomes a pointer again, but it checked
only for a direct `inttoptr` user. Here the integer is stored into the
slot the closure captures, and the closure turns it back into a pointer
in another function. The drop glue's full pin is what gave the split a
pin span to move the `ptrtoint` into.

Fix (`int_may_repoint`): the integer of a `ptrtoint`, and an integer load
of pointer bytes, may only reach compares and integer arithmetic and
casts (a budget of 64 values). A store, call, block argument or return
counts as a way back to a pointer. Test
`sroa::tests::ptrtoint_through_memory_keeps_the_alloca` splits a buffer
whose `ptrtoint` is stored into a slot that a call reads, with a drop
glue call after it. It checks that both words of the buffer the
`ptrtoint` names are stored before the call, and fails without the fix.
With it, `test_transpose` passes and polars-core is 106/2, as under
stock. This is a correctness guard, with no knob. It does not cost code: the
pliron side's `__text` over the whole tree (popctime) is ripgrep -0.033%,
image -0.006% and tokio unchanged against `6801e3d1`'s table. First failing: the
`ptrtoint` rule is older than the pin spans, so likely `c58871f3`
(2026-11-24, `PLIRON_SROA_PINFULL` default on: drop glue pins).

### Correctness, x86-64 Linux

big-vps (i7-7700), `harness/crates.py --tier 4 --only-tier 4 --deps
pliron --jobs 1`, one crate at a time with `CARGO_BUILD_JOBS=4`. rayon,
blake3, sha2 and tokio are in tiers 1-2 of the x86-64 crash sweep
(`2026-12-22-x64-crates-sweep.md`), all equal to stock there.

| crate | stock pass/fail | pliron pass/fail | verdict |
|---|---|---|---|
| ripgrep 16.0.0 | 1388/0 | 1388/0 | ok (`f22db40d`) |
| zstd 0.14.6 | 104/0 | 104/0 | ok (`f22db40d`) |
| image 0.25.10 | 361/1 | 361/1 | ok (`8e3569a4`), after the fix below |
| polars-core 0.55.2 | 106/2 | 106/2 | ok (`f22db40d`) |
| csv 1.4.0 | 280/41 | 280/41 | ok (`f22db40d`) |
| httparse 1.10.1 | 369/0 | 369/0 | ok (`f22db40d`) |

Test-suite wall time (build included, `--deps pliron`), stock -> pliron:
ripgrep 233 -> 361 s, zstd 132 -> 147 s, image 1072 -> 1230 s, polars
841 -> 1077 s, csv 37 -> 46 s, httparse 73 -> 70 s. These are crates.py
timings on a shared host, not ctime measurements.

image's one failure on both sides is `check_references`
(`tests/reference_images.rs:310`, an `anim.webp` frame hash), with the
same message under stock: not a backend bug.

#### image on x86-64: `pmulhrsw` was a `ud2` stub (`8e3569a4`)

At `f22db40d` image's unit tests, `tests/limits.rs` and
`tests/truncate_images.rs` died with SIGILL (pliron 66/1, pliron-only 3).
The build warned once: `no lowering for the intrinsic
llvm.x86.avx2.pmul.hr.sw`. zune-jpeg's AVX2 IDCT uses `_mm256_mulhrs_epi16`,
the x86 counterpart of the `rshrn` stub above. Both forms
(`llvm.x86.ssse3.pmul.hr.sw.128`, `llvm.x86.avx2.pmul.hr.sw`) are now
`((sext a * sext b >> 14) + 1) >> 1` per lane, truncated to `i16`.
Stanza `pmulhrsw` (x86-64 hosts) checks both against a scalar model over
edge values and 500 random pairs and against stock's output. With the
`f22db40d` dylib the binary dies with SIGILL. No other `trapwarn` warning
appears in any x86-64 crate log of the sweep or of this tier.

### Compile cost, macOS aarch64 (`6801e3d1`)

Median of 3 interleaved runs, `-j 8`, on a shared machine (load average
15-40: wall time is noisy, CPU less so, RSS and text not at all).

| crate | wall stock | wall x | cpu stock | cpu x | rss stock MiB | rss x | text stock | text x |
|---|---|---|---|---|---|---|---|---|
| ripgrep 16.0.0 (`rg`) | 15.4 s | 1.117 | 59.1 s | 1.558 | 592 | 1.472 | 7.84 MB | 1.121 |
| rayon 1.12.0 | 3.0 s | 1.092 | 4.3 s | 1.212 | 320 | 0.956 | 0.99 MB | 1.056 |
| blake3 1.8.7 | 2.1 s | 1.168 | 2.6 s | 2.150 | 220 | 1.265 | 1.25 MB | 1.421 |
| zstd 0.14.6 | 5.9 s | 1.029 | 15.2 s | 1.321 | 240 | 1.254 | 2.92 MB | 1.268 |
| image 0.25.10 | 15.1 s | 1.308 | 102.9 s | 1.681 | 717 | 1.353 | 19.33 MB | 1.378 |
| csv 1.4.0 | 1.3 s | 1.008 | 2.6 s | 1.146 | 290 | 0.980 | 0.31 MB | 1.087 |
| sha2 0.11.1 | 1.3 s | 0.908 | 3.0 s | 1.373 | 199 | 0.947 | 0.59 MB | 1.117 |
| httparse 1.10.1 | 0.6 s | 1.076 | 0.5 s | 1.714 | 130 | 1.003 | 0.28 MB | 1.049 |
| tokio 1.54.1 (`full`) | 4.8 s | 1.284 | 13.4 s | 1.819 | 556 | 1.145 | 3.87 MB | 1.426 |
| polars 0.55.2 | 78.0 s | 1.482 | 467.9 s | 1.629 | 3256 | 1.167 | 47.26 MB | 1.225 |
| **geomean (10)** | | **1.137** | | **1.534** | | **1.142** | | **1.206** |

Notes:
- CPU is 1.53x stock while wall time is 1.14x: the backend's CGU pool
  runs IR-opt and lowering on more threads than LLVM keeps busy, which
  hides part of the work in a `-j 8` build. On a loaded or small machine
  the CPU ratio is the one that shows.
- Peak RSS is the largest single process. ripgrep (1.47x) and image
  (1.35x) are the outliers. On big crates the known cost is in-flight CGU
  IR (`2026-12-21-compile-mem-attrib.md`).
- ripgrep, attributed (2026-12-23, `65ed52ee`, a `RUSTC_WRAPPER` logging
  `/usr/bin/time -l` per rustc). The peak is the `rg` binary crate on
  both sides: 581 -> 868 MiB (1.49x). Its release profile has `debug = 1`
  (line tables). With `CARGO_PROFILE_RELEASE_DEBUG=0` it is 506 -> 679 MiB
  (1.34x), so line tables cost stock 75 MiB and pliron 189 MiB.
  `PLIRON_CGU_INFLIGHT=2` gives 589 MiB at 1.8x the crate's wall time:
  the rest of the gap is CGUs in flight, the known trade.
  `libhprof` on the `rg` rustc, `debug = 1` against 0: the one
  debuginfo-only site that is large is `DbgInfo::inline_at`, 52 MiB at the
  peak. Each inline site interns a `Loc` (24 bytes plus its `loc_ids`
  entry) for every location of the clone with a longer `inlined_at` chain,
  as LLVM's `DILocation`s do. Neither the per-CGU table nor its map ever
  shrinks, so the locations of clones that later passes delete stay. A
  compaction to the locations still referenced, after the IR passes, is
  the open lead. The peak also moves from the IR passes (2.0 s) to the
  CLIF pipeline (4.2 s), so the per-subsystem split of the remainder is
  not like for like.
- The bigger `-g` cost was not the locations: `PLIRON_LOWERFREE` skipped
  every `-g` build, so each CGU kept its pliron `Context` and every
  compiled function's CLIF body to the end of lowering, for two late DWARF
  readers. `PLIRON_LOWERFREE_DBG` (default on, `ae36c78f`) takes what they
  read first. The `rg` crate: 868 -> 781 MiB (1.49x -> 1.34x stock's 581),
  with `debug = 2` 952 -> 877 MiB, objects byte-identical. The rest of the
  `-g` gap is `inline_at` and the CGUs in flight.
- image's CPU, per rustc (2026-12-23, a `RUSTC_WRAPPER` summing user +
  sys by crate name; one run each side under load average 40-80, so
  rough): total 118 -> 209 s (1.77x). Three crates carry two thirds of the
  difference: `image` 29.5 -> 53.3 s (1.81x), `ravif` 20.4 -> 39.8 s
  (1.95x), `moxcms` 10.1 -> 24.9 s (2.48x), all at opt-level 3. The
  highest ratios are proc-macro crates built at opt-level 0 (cargo's
  `build-override` default): `syn` 3.1x, `zerocopy_derive` 2.9x,
  `thiserror_impl` 2.6x. Alone, syn 2's compile is 0.93 -> 1.6 s of CPU
  (1.7x); the rest is contention in a `-j 8` build. The phase-(B) function
  pool takes no jobserver token (`default_par`), but `PLIRON_PAR=1` saves
  syn only 0.1-0.2 s.
- moxcms alone (its rustc rerun outside cargo): 8.5 -> 21.7 s of CPU,
  2.6 -> 4.4 s wall. `PLIRON_TIMING` over its 16 CGUs: the CLIF pipeline
  is 11.4 s, Cranelift's own compile 1.6 s. No step dominates: jumpthread
  1.0 s, slp 0.8 s, loadfwd 0.8 s, `scopedfwd` 0.6 s, ifconv2 0.5 s, the
  egraph steps 0.5 + 0.3 s, then a long tail. It is the known
  per-instruction structure, not a pass gone quadratic. A
  `harness/corpus.sh` recording of moxcms, timed with `clif-check bench`,
  is the loop for pass-time work on it.
- Text is every unit cargo built, build scripts and proc macros
  included. blake3 (1.42x) and tokio (1.43x) are the largest ratios.
- These numbers are a tree build from cold, which ctime-v3 does not
  measure. They are not comparable to ctime-v3's per-rustc ratios.

### Compile cost, x86-64 Linux (2026-12-23)

`harness/popctime.py --runs 3 --jobs 4 --perf PERF` on big-vps (i7-7700,
4 cores / 8 threads, NixOS; `CARGO_BUILD_JOBS=4` tenant cap). The eight
small trees are at `80b65de2`; image and polars at `8e1373cd` (image did
not build before `98ce96bc`, below), polars with 2 runs. Medians of
interleaved runs; whole dependency trees from cold, build scripts and
proc macros included. New column: `insn` is `perf stat -e instructions:u`
over cargo and every process under it. It repeats to 1.5% (httparse's
0.6 s stock build to 7%), while wall time moved up to 40% between runs on
the shared host (a dsa sweep ran alongside), so it is the number to
compare. It counts everything the build runs, so zstd (mostly zstd-sys's
C build, the same on both sides) reads near 1.0.

| crate | wall stock | wall x | cpu stock | cpu x | rss stock MiB | rss x | text stock | text x | insn stock | insn x |
|---|---|---|---|---|---|---|---|---|---|---|
| ripgrep 16.0.0 (`rg`) | 25.5 s | 1.948 | 94.5 s | 2.214 | 415 | 1.497 | 8.87 MB | 1.166 | 285.7 G | 2.355 |
| rayon 1.12.0 | 2.3 s | 1.091 | 5.5 s | 1.353 | 317 | 0.989 | 1.07 MB | 1.078 | 14.6 G | 1.481 |
| blake3 1.8.7 | 1.7 s | 1.122 | 3.4 s | 1.214 | 237 | 1.113 | 1.81 MB | 1.488 | 10.1 G | 1.250 |
| zstd 0.14.6 | 19.5 s | 0.994 | 64.6 s | 1.042 | 258 | 1.094 | 3.59 MB | 1.359 | 278.5 G | 1.010 |
| image 0.25.10 | 67.9 s | 1.551 | 243.8 s | 1.746 | 594 | 1.428 | 25.17 MB | 1.398 | 626.9 G | 2.111 |
| csv 1.4.0 | 1.8 s | 1.032 | 4.5 s | 1.233 | 285 | 1.009 | 0.36 MB | 1.118 | 14.4 G | 1.288 |
| sha2 0.11.1 | 2.3 s | 1.004 | 4.5 s | 1.351 | 209 | 0.930 | 0.35 MB | 1.179 | 18.6 G | 1.299 |
| httparse 1.10.1 | 0.5 s | 1.041 | 0.6 s | 1.418 | 143 | 1.079 | 0.32 MB | 1.100 | 1.7 G | 1.695 |
| tokio 1.54.1 (`full`) | 7.7 s | 1.251 | 21.2 s | 1.580 | 511 | 1.138 | 4.48 MB | 1.391 | 61.6 G | 1.784 |
| polars 0.55.2 | 227.4 s | 1.467 | 852.4 s | 2.031 | 2135 | 1.588 | 54.49 MB | 1.334 | 2478.4 G | 2.315 |
| **geomean (10)** | | **1.219** | | **1.479** | | **1.168** | | **1.253** | | **1.598** |

Notes:
- Against macOS (`6801e3d1`, `-j 8`): wall 1.137 -> 1.219, CPU 1.534 ->
  1.479, RSS 1.142 -> 1.168, text 1.206 -> 1.253. At `-j 4` the backend's
  extra threads have fewer idle cores to hide in. The big trees carry the
  gap: ripgrep wall 1.12x on macOS and 1.95x here, polars 1.48x and 1.47x.
- The first run found a crash: image's tree did not build on x86-64.
  `ravif` panicked in `unroll.rs` (`trip(..).unwrap()` on `None`) on
  rav1e's `cdef_analyze_superblock`. `PLIRON_UNROLL_GUARD` (default on
  x86-64) and `PLIRON_UNROLL_EXITS` (default 8 since this morning) met:
  the probe walk spent its 64 guards and kept later branches into the same
  trapping block as exits, `close_exits` gave that block a parameter, and
  the emitting walk then refused the block as a guard from its first
  branch on and decided differently. Fixed in `98ce96bc` (a block the
  guard rule takes is never a kept exit; test `unroll_guard_exits` fails
  without it). The x86-64 correctness pass above ran with dependencies
  built by stock and before the flip, so it did not see this. After the
  fix, a ravif corpus (6,915 functions) replays under `--check` with no
  panic and no mismatch.
- ripgrep per rustc (`RUSTC_WRAPPER` around GNU `time`, one build each
  side, `-j 4`, at `8e1373cd`): CPU 111 -> 204 s (1.83x). The `rg` binary
  crate is +40 of the +93 s, 26.4 -> 66.5 s (2.52x). It is also the last
  crate, so its wall time is the tree's tail. Then come regex_automata
  21.9 -> 37.7 s (1.72x), ignore 7.6 -> 14.8 s, regex_syntax 9.6 -> 15.5 s,
  aho_corasick 7.5 -> 12.2 s, globset 4.5 -> 8.9 s, encoding_rs 6.3 ->
  10.7 s. Line tables are not the reason: with
  `CARGO_PROFILE_RELEASE_DEBUG=0` the `rg` crate is 19.0 -> 54.7 s (2.88x)
  and the tree 81.5 -> 183.0 s. `PLIRON_TIMING` on `rg` alone has the CLIF
  pipeline at 101.5 s summed over its CGUs and Cranelift's compile at
  14.7 s. jumpthread is the largest step (10.4 s, 10%), then ifconv2 4.9,
  loadfwd 3.9, scopedfwd 3.1 and egraph 2.8, then a long tail, as on
  moxcms: per-instruction cost spread across steps. Pliron's `rg` also
  spends 6.3 s in the kernel (2.3M minor faults; stock 0.3-0.6 s).
  `PLIRON_JEDECAY=0` changes neither, so it is not the decay setting.
  Open: what faults, and why the `rg` crate is 2.5-2.9x here. Without a
  per-crate macOS figure for `rg`, I can't say whether that is x86-only.
- `DbgInfo::inline_at` (the macOS RSS lead): `PLIRON_DBGCOMPACT` (default
  on, `ecc529f3`) keeps after the IR passes only the locations still
  named. The `rg` crate goes from 1,287,136 to 440,347 locations, about
  100 -> 10 MiB of tables over its 17 CGUs. Peak RSS falls only 696 ->
  687 MiB (macOS, debug dylib, median of four alternated pairs), because
  the peak is in the IR passes, before the compaction. Objects are
  byte-identical (stanza `dbgcompact`).
- Found on the way: `-g` lost a line row wherever an op's location id was
  one less than the first id its function had. Cranelift stores srclocs as
  offsets from the first one, and `0x7fff_ffff` means none. That is 4 rows
  on `tests/std`, for example the call in `<Utf8Error as Debug>::fmt`.
  `31a523c4` puts every `-g` function on base 0; code is unchanged.
