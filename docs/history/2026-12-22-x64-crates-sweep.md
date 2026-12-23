# 2026-12-22: x86-64 crates.py crash sweep (tier 3, `--deps pliron`)

Question: how many x86-64-only lowering or pipeline crashes do real crates
hit, now that the SINKCHAIN ICE (`b9839d61`, latent for nine days) showed
that the macOS gates do not exercise x86-64 codegen broadly?

## Method

- big-vps (NixOS, i7-7700, 8 threads), x86_64-unknown-linux-gnu, pinned
  toolchain `nightly-2026-12-19`, release dylib.
- Pass 1 at `3c83dd8d` (= `b9839d61` + docs):
  `harness/crates.py --tier 3 --deps pliron --jobs 6`. Tier 3 is the
  largest set. `--deps pliron` sends everything through the backend:
  dependencies, dev-dependencies, build scripts, proc macros and
  doctests (RUSTFLAGS and RUSTDOCFLAGS both carry
  `-Zcodegen-backend`). Wall time 67 min (17:28 to 18:36 UTC), load 11 to
  14 on 8 threads.
- Each crash was reduced through a scratch cargo project, then
  `PLIRON_PROFILE=release OUT=<dir> harness/corpus.sh cargo <dir>`, then
  `clif-check report <corpus> out.json` to find the `panic` row, then
  `CLIF_CHECK_TRIPLE=x86_64-unknown-linux-gnu clif-check pipeline
  <fn.clif>`. The macOS clif-check build includes the x86 ISA, so the
  replay runs on macOS.
- Pass 2: the crates that crashed, rerun with the fixed backend
  `2f8bb41b`
  (`--only lz4_flex,rapier,nushell,prql,rune --dylib ...`), with
  OpenSSL in the environment (`OPENSSL_LIB_DIR`, `OPENSSL_INCLUDE_DIR`,
  `PKG_CONFIG_PATH` from the nix store), because nushell's and rune's
  *stock* builds failed in pass 1 on `openssl-sys`.
- Pass 3: nushell and rapier again, with `01190002` (D and E fixed).
- Not run: `uiua` and `makepad`. There is no checkout of either on big-vps
  or on the macOS host (`fetch failed`).

## Census

37 crates in tier 3, 35 run (uiua and makepad could not be fetched).

| crate | stock pass/fail | pass 1 `3c83dd8d` | pass 2 `2f8bb41b` | pass 4 `9618e961` | pass 4b `f22db40d` | pass 4d `1641d045` |
|---|---|---|---|---|---|---|
| 29 crates: ryu, itoa, lexical-core, memchr, aho-corasick, regex-syntax, regex-automata, regex, hashbrown, indexmap, smallvec, bytes, num-traits, num-bigint, sha2, blake3, crc32fast, miniz_oxide, unicode-normalization, rustfft, serde_json, crossbeam-{utils,epoch,deque,queue,channel}, parking_lot, rayon-core, rayon, toml | as pliron | ok, counts equal | | | |
| libm 0.2.16 | 116/1 | ok 116/1 | | | |
| png 0.18.1 | 77/14 | ok 77/14 | | | |
| tokio 1.54.1 | 2330/1 | ok 2330/1 | | | |
| lz4_flex 0.14.2 | 29/0 | ICE (A) | ok 29/0 | | |
| prql | 543/15 | ICE (A) | ok 543/15 | | |
| nushell | 3504/5 | ICE (A) | ICE (D) | env (OpenSSL) | OOM in `nu_plugin_polars` (H) | ok 3504/5 |
| rapier | 155/0 | ICE (B) | ICE (E) | ICE (G) | TIMEOUT, built past G | ok 155/0 |
| rune | 608/2 | ICE (A) | ICE (E) | env (OpenSSL) | ok 608/2 |

Pass 1 ran the whole tier. Passes 2 and 4 rerun only the crates that
crashed. Stock's nushell and rune counts are from pass 2, which had
OpenSSL in the environment. Pass 3 (`01190002`, nushell/rapier/rune)
was lost when big-vps rebooted. Pass 4 is the same set at `9618e961`
(all six fixes), one crate at a time with `CARGO_BUILD_JOBS=4` after the
big-vps freezes. Its script lacked the OpenSSL exports, so nushell's and
rune's pliron builds stopped in `openssl-sys`'s build script (stock's
counts are cached from pass 2). rapier hit G. Pass 4b reran the three at
`f22db40d` (G fixed, plus the sroa fix from the popular-crates lane) with
OpenSSL.

- rune: ok, 608/2 as stock.
- rapier: TIMEOUT at crates.py's 1800 s while it compiled the examples
  and benchmarks at 4 jobs. parry3d and rapier2d/3d compiled, with no
  panic and no ICE file. The run with a longer timeout is in "What is
  left".
- nushell: one rustc was OOM-killed (H).

Pass 4c (`8e3569a4`, H fixed) built all of nushell and hung in its
`nu_command` tests (I). Pass 4d reran nushell and rapier at `1641d045`
(I fixed, `--timeout 5400`, nushell's own 14400): both ok, counts equal
to stock. Every crate of the tier that could be fetched now builds and
passes as stock does.

Root causes: A rangefold shared edge list, B vector `llvm.fma`, C
non-power-of-two `Simd` (frontend, found on macOS), D x64 wide `select`,
E lutcorr trampoline, F jumpthread repair (miscompile), G irunroll
carrying a promoted slot out of a loop (found and fixed in the
popular-crates lane, `8dcf94b0`), H whole-program IR merge under `-Clto=thin` (memory), I tailrec
missing a value alias of an entry param (a hang, `1641d045`). A and E are
crashes in optimization passes, B in the CLIF lowering, D in the
vendored x64 backend, C in the rustc glue. F and I are the pliron-only
test failures, both hangs. Only D is x86-64-specific; A showed only with the x86-64
triple in the crates where it hit.

**Pliron-only test failures in the crates.py roster: one, fixed (I).**
nushell's `str replace` hung in regex-automata at opt-level s. With it
fixed, in every crate the pliron pass/fail counts equal stock's. Stock's own
failures are environmental and appear on both sides: libm 1, png 14,
tokio 1, prql 15.

**One pliron-only failure outside the roster, a miscompile (F).**
matrixmultiply 0.3.10 is a dependency of nushell (through polars), not a
roster crate, so crates.py does not run its tests. Running them by hand
while checking D: at `opt-level = "s"` its `test_a_kernel` tests
(sgemm/dgemm fallback, `test_kernel_x86::{sse2,avx,fma}`) never finish
under pliron, on x86-64 and aarch64. Stock at s and pliron at 3 pass
(27/0 on x86-64). Fixed in `9618e961`.

## Crashes

Five crates crashed in pass 1, from two root causes (A, B). With those
fixed, pass 2 got further into nushell and rapier and hit two more (D,
E): a crate's build stops at its first ICE, so each fix can expose the
next crash. One more frontend crash, outside the x64 sweep, turned up
while making B's regression test (C), and checking D's crate turned up
a miscompile (F). Passes 4-4c added G (rapier, an ICE), H (nushell, a
rustc over 32 GiB) and I (nushell, a hang). All nine root causes are
fixed, each with a test that fails without its fix.

### A. rangefold0 left two branches sharing one argument list (4 crates)

| crate | where it hit | panic |
|---|---|---|
| lz4_flex 0.14.2 | dev-dep binggan 0.16.1, `binggan::report::plain_reporter` `LenWithoutControlChars` (1,426 insts) | `index out of bounds: the len is 0 but the index is 4` in `BlockCall::remove` <- `clifpeep::webmerge_ctx` <- `cparm` <- `s_ifconv2` |
| nushell | dep humantime 2.4.0 `duration::Parser::parse`, at nushell's `opt-level = "s"` | `Option::unwrap() on None` at `ir/instructions.rs:89` <- `visit_block_succs` <- `ControlFlowGraph::compute` <- `WmCtx::refresh` <- `cparm` |
| rune | dep `url` 2.5.9 (opt-level 3) | `cranelift-entity list.rs:577` <- `BlockCall::remove` <- `webmerge_ctx` <- `cparm` <- `s_ifconv2` |
| prql | dep `semver` (prql builds with `opt-level = "s"` and fat LTO) | `instructions.rs:89` <- `ControlFlowGraph::compute` <- `WmCtx::refresh` <- `cparm` |

Cause: `rangefold` (`bound_pairs`, `range_unions`) builds its rewritten
branch from the miss edge of another branch, copied as a `BlockCall`.
`BlockCall` is `Copy`, and its argument list is an `EntityList` handle,
so the copy shares the list with the original. When the original branch
survives, two branches own one value list. The first pass to edit one
of them (`cparm`'s `webmerge` removes a block argument) edits both, and
the other branch is left with an argument count that does not match its
destination, or a successor that no longer exists.

First failing: `75e59c12` (2026-12-21, `PLIRON_RANGEFOLD_EARLY` default
on). That change moved a `rangefold` run (`rangefold0`) ahead of
`ifconv2`/`cparm`. The late `rangefold` step had the same sharing, but
nothing after it edited block arguments. Why only x86-64: lz4_flex/binggan
reproduces only with the x86-64 triple (target-dependent earlier steps
decide whether the shape exists). humantime reproduces only at
`opt-level = "s"`.

Direct check of the four sites (scratch crate, `cargo build --release`,
pass-1 backend against `2f8bb41b`):

| dep | profile | pass-1 backend `3c83dd8d` | fixed |
|---|---|---|---|
| binggan 0.16.1 (lz4_flex) | opt 3 | ICE | builds (crates.py 29/0) |
| humantime 2.4.0 (nushell) | opt s | ICE | builds |
| semver 1.0.26 (prql) | opt s | ICE `instructions.rs:89` | builds |
| url 2.5.9 (rune) | opt 3 | ICE `list.rs:577` | builds |

Fix: `f0189c46`. Both sites take
`fbc.deep_clone(&mut func.dfg.value_lists)`. Test:
`pliron-clif-opt/tests/rangefold_shared_edge.rs`, which fails without
the fix. `PLIRON_VERIFY=full` now also panics when any step leaves two
instructions sharing one branch argument list
(`pipeline::shared_block_call`, checked in `run_step` and `run_named`).
The Cranelift verifier does not catch this state.
With the check on, these corpora replay clean: aarch64 std 4,129 and
clcg 37,011; x86-64 std 4,340, smoke 4,436, clcg 14,325 (partial) and
binggan 2,281. The f0189c46 clif-check replays all 38 humantime
functions at opt-level s, where the pre-fix one panics.

### B. Vector `llvm.fma` on scalar-lane leaves (rapier)

| crate | where it hit | panic |
|---|---|---|
| rapier | dep matrixmultiply 0.3.11 with feature `avx512` (opt-level 3) | `pliron-clif-lower/src/lower.rs:6773` `assertion left == right failed: expected a scalar` (`left: 16`) in `FnLower::get1` <- `lower_intrinsic` |

Reduced:

```rust
use std::arch::x86_64::*;
#[target_feature(enable = "avx512f")]
pub unsafe fn t(p: *mut f32, a: f32, b: f32) {
    let x = _mm512_set1_ps(a);
    let y = _mm512_set1_ps(b);
    _mm512_storeu_ps(p, _mm512_fmadd_ps(x, y, x))
}
```

Cause: `PLIRON_VEC_FMA` (`src/simd.rs`, default on since `b2cd531e`,
2026-12-19) keeps an f32/f64 `simd_fma` as one vector `llvm.fma` at any
width. The lowering handled a vector `llvm.fma` piece by piece only when
every leaf was a SIMD vector of 128 bits or more. On x86-64 without wide
leaves, a `<16 x f32>` flattens to 16 scalar leaves, so the call fell
through to the scalar path and its `get1`. Not x86-64-specific: on any
target, `PLIRON_SIMD=0` (every vector flattened) hit it with a plain
`Simd<f32, 4>::mul_add`. Single-intrinsic probes (`fmadd_ps` on
parameters, `mul_ps`, `set1`+`storeu`, `loadu`, `setzero`) did not
crash, so the crash needed this combination.

First failing: `b2cd531e` (2026-12-19).

Fix: `2f8bb41b`. The piece-by-piece branch also takes a multi-piece
vector of scalar `f32`/`f64` leaves. Stanza `vecfma`: `PLIRON_SIMD=1`
and `=0`, fused results pinned from stock. Its `=0` leg panics without
the fix (checked). The reduced x86-64 case was checked locally with a
`--features cross-x86` dylib against an x86_64-unknown-linux-gnu `core`
built from rust-src.

### C. Float `simd_*` on non-power-of-two `Simd` (outside the sweep)

Found while writing B's test, on the macOS host and independent of
`PLIRON_VEC_FMA`:

```rust
#![feature(portable_simd)]
use std::simd::{Simd, StdFloat};
#[inline(never)] fn f(a: Simd<f32, 3>) -> Simd<f32, 3> { a.sqrt() }
```

This panicked at `src/type_of.rs:240` (`element_type of Struct([..])`),
inside `codegen_intrinsic_call`. The same happened for `abs`, `floor`
and `round`. `mul_add` and `sin`/`exp` then panicked in
`rustc_codegen_ssa` `operand.rs:284` (`immediate()` of a `Ref` operand).
`simd_max`, `*` and `+` were already fine. A `Simd` with a
non-power-of-two lane count is laid out in memory. Its backend type is a
one-field struct around the lanes, and its operands are references, not
vector immediates.

Fix: `91cb5a7c`.
- `element_type` unwraps a one-field struct.
- The `VEC_FMA` vector form requires immediate operands.
- The libm arm (`fsin`/`fexp`/...) reads lanes through `arg_lanes`.

Check: f32 and f64, 3/4/5 lanes, `mul_add`/`sin`/`exp`/`sqrt`/`ln`.
All 30 results equal stock. Stanza `vecfma` gained `odd3`/`odd5`, which
fail without the fix (checked).

### D. x64 wide `select` on a scalar condition (nushell; rapier's matrixmultiply too)

| crate | where it hit | panic |
|---|---|---|
| nushell | dep matrixmultiply 0.3.10 (`cgemm`, `threading`; via polars), opt-level s | `vendor/cranelift-codegen/src/isa/x64/inst/args.rs:369` `cannot construct Xmm from register v213 with register class Int` in `Xmm::unwrap_new` <- ISLE `constructor_lower` <- `Lower::lower` <- `compile_job` |

Reduced: a corpus of the build (`corpus.sh cargo` with
`CARGO_PROFILE_RELEASE_OPT_LEVEL=s`), then `clif-check codegen` with
`CLIF_CHECK_ISA_FLAGS=has_avx,has_avx2,has_fma`. Without the ISA flags,
the AVX bodies fail to compile and the panic does not show. That points
at `sgemm_kernel::kernel_target_avx` and `kernel_target_fma`. Bisecting
the pipeline by prefix gives `jumpthread` then `clifpeep`: clifpeep
turns `load (select c, p, q)` into `select c, (load p), (load q)` of
`f32x8`. Five lines reproduce it:

```
function u0:0(i64, i64, i64, i8) system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i8):
    v4 = load.f32x8 notrap v0
    v5 = load.f32x8 notrap v1
    v6 = select v3, v4, v5
    v7 = fadd v6, v4
    store notrap v7, v2
    return
}
```

Cause: the vendored 256-bit (AVX, AVX2) and 512-bit `select` rules in
`lower.isle` are lane-mask blends, `(c Xmm c)`. They matched any `select`
of that width, including one on a scalar `i8` condition held in a GPR.
x86-64 only: aarch64 has no 256-bit types.

First failing: since the wide `select` rules (the `PLIRON_AVX1_YMM` /
wide-vector work). The clifpeep form needs AVX code with a scalar choice
between two vector loads.

Fix: `2949d617`. The three rules require a condition as wide as the
result. A scalar condition falls through to `lower_select`'s
`XmmCmove`, whose `gen_move` already moves 256/512-bit registers whole.
Checks:
- Test `pliron-clif-opt/tests/x64_wide_select.rs`, x86-64 Linux host
  only: it runs the AVX1 and AVX2 code for all three condition values
  and compiles the 512-bit form. It panics without the fix (checked on
  big-vps).
- `clif-check codegen` of the matrixmultiply corpus: 2,199 ok. The two
  `compile` rows are `core_simd` mask helpers that need ISA flags the
  replay does not set; they were not panics before the fix either.
- matrixmultiply's own test suite at nushell's `opt-level = "s"` then
  builds, but its kernel tests never finish: that is F, a miscompile.

### E. `lutcorr` bypassed a trampoline whose store address it computes (rapier, rune)

| crate | where it hit | panic |
|---|---|---|
| rapier | dep naga 23.1.0 (`wgsl-in`, `spv-out`, ...), opt-level 3, `back::spv::LocalType::from_inner` | `vendor/pliron/src/basic_block.rs:443` `Attempting to erase block .. which contains v28590 = llvm.gep .. with use outside the block` <- `helpers::erase_unreachable` <- `lutcorr::run` <- `cgupool::iropt_tail` |
| rune (pass 2, once A was fixed) | dep `http` (opt-level 3) | the same panic, the same `lutcorr::run` <- `erase_unreachable` |

Not x86-64-specific: it reproduces on aarch64 macOS with
`cargo build --release` of naga 23.1.0 with those features. To find the
function, build with `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
PLIRON_TRACE=pliron::lutcorr=debug`: the last `switch folded` line before
the panic names it. `PLIRON_DUMPFN=<fn>` now has a `pre-lutcorr` phase,
and it showed the shape. Each arm of a switch stores a constant into a
local `tmp` and jumps to a trampoline `j`. `j` loads `tmp`, computes
`p = gep out, 4` itself, stores the value through `p`, ends `tmp`'s
lifetime and jumps on.

Cause: `copy_trampoline` lets the fold skip `j` and store straight into
the outer slot. It accepted an outer store whose address is defined in
`j` (`addr_op_local_to(.., j, ..)` allows a `gep` used only by `j`'s own
stores). The moved store read `p` from a block it no longer passes
through, and `j` became unreachable with `p` still in use.

First failing: `0039f380` (2026-12-19, `PLIRON_LUTCORR` default on).

Fix: `01190002`. `copy_trampoline` refuses the bypass when an outer
store's address is defined in `j`. The switch may still fold into `j`.
Test `lutcorr::tests::keeps_a_trampoline_whose_store_address_is_its_own`
panics without the fix (checked). naga 23.1.0 then builds.

### F. `jumpthread::round` repair fed a stale value around an inner loop (matrixmultiply, a hang)

| crate | where it hit | symptom |
|---|---|---|
| matrixmultiply 0.3.10 (nushell's dep) | `kernel::test::test_a_kernel`, `cargo test --release --features cgemm,threading,std` at `opt-level = "s"` | the test never returns (x86-64 and aarch64) |

Source (`kernel.rs:276`), the second half of `test_a_kernel`:

```rust
let mut count = 1;
for i in 0..K {
    for j in 0..nr {
        for _ in 0..count { b[i * nr + j].add_assign(T::test_value()); }
        count += 1;
    }
}
```

How it was found:
- `sample` on the hung test showed it spinning in `test_a_kernel` at
  lines 279 and 280.
- In the aarch64 code, the `j` loop's latch set the `i` loop's state back
  to its first-trip values (`mov x7, #1; mov x8, xzr`), so `i` never
  reached its bound.
- `PLIRON_OPT_FNS='~test_a_kernel'` alone hangs. `PLIRON_CORPUS` of that
  build plus `PLIRON_CLIF=<symbol> clif-check pipeline <fn.clif>` gives
  the CLIF after each step.
- The latch first goes wrong after `jtround`'s second round (`jtr1`).

(A pipeline-prefix bisect by test runs pointed at `vrp_late` first. It
only folds `0 < 8` in the merge block, which makes the merge's branch
decidable on every edge. `PLIRON_VRP_LATE=0` still hung, because a later
step folds the same compare.)

Cause: `jtr1` threads the outer loop's latch `block96 -> block99` past
`block99` straight into the inner header `block154`. `block99` is the
merge: its `brif` on `0 < 8` is decided on every edge. Code under
`block154` reads `block99`'s `i << 3` and its `i` state, so the repair
makes them new params of `block154` and feeds each other edge into
`block154`. The inner latch `block566 -> block154` was given
`block99`'s values verbatim, because they still dominate it. But after
the threaded edge enters `block154` without running `block99`, those
values belong to the outer loop's first trip. Dominance only shows that
a value is defined on the edge, not that it is the current one.

Fix: `9618e961`. In `round`'s post-edit validation, an extra edge `q -> s`
keeps `b`'s value only when every path from `s` to `q` runs `b` again.
When some path skips `b`, `s` dominates `q`, and `b` cannot reach `q`
without passing `s`, the edge hands on the new param. Otherwise the edit
is dropped. Reachability is two memoized walks per `(s, b)`. The
param-reuse path accepts such an edge when it already passes `p`, or
when it passes `w` and the region rewrite will turn that into `p`
(`jt_repair_reuses_existing_param` keeps reusing).

Test: `jumpthread::tests::repair_back_edge_hands_on_the_new_param`, the
same CFG in 30 lines, checked with the interpreter. It fails without the
fix (checked). matrixmultiply's whole suite at opt s then passes on
aarch64 and on x86-64 (big-vps: lib 17/0 with the SSE2/AVX/FMA kernels, integration 10/0). Gate passed (167 jobs).

First failing: the repair has fed other edges verbatim since it was
written (`480d790e`, 2026-10-13). Hitting it needs a merge whose branch
is decided on every edge, on the path from an outer latch into an inner
loop header. `opt-level = "s"` keeps the inner `Range::next` loop shape
that makes this happen here.

### G. irunroll carried a promoted slot out of a loop (rapier, pass 4)

```
thread 'opt cgu.02' panicked at pliron-clif-lower/src/lower.rs:6253:13:
value used before its definition was lowered in
  spade::cdt::ConstrainedDelaunayTriangulation<Point2<f32>>::resolve_splitting_constraint_request
  (crate parry3d 0.25.3): defined by `llvm.alloca`
  FnLower::get <- FnLower::block_args <- lower_op_inner
```

This is the signature of image-webp's `predict_4x4` crash on macOS
(`2026-12-22-popular-crates.md`, "image 2"). `irunroll`'s LCSSA repair
passed a promoted slot as a block argument. The fix (`8dcf94b0`)
postdates pass 4's dylib (`9618e961`). At `f22db40d`, parry3d and
rapier compile. Not x86-64-specific: it showed on aarch64 first.

### H. One rustc over 32 GiB in nushell's `nu_plugin_polars`

Pass 4b got nushell further than any earlier pass. After 95 minutes the
kernel killed the rustc building `nu_plugin_polars`'s test binary
(`--test`, `-C opt-level=s -C lto=thin`):

```
Memory cgroup out of memory: Killed process 323161 (rustc)
  total-vm:44689520kB, anon-rss:32518520kB
```

The purerust slice's cap is about 32 GiB, and stock's whole nushell
build passes on the same box. pliron has no ThinLTO, so rustc falls back
to fat LTO under `-Clto=thin`. `src/lto.rs`'s header said that fat LTO
links native objects, but since `b0ae2d29` it does more: with
`PLIRON_LTO_IR` (default on when there is no debuginfo), every crate's
serialized pliron IR is decoded and merged into one module, and the
whole pipeline runs on it in one rustc. For nushell with polars, that is
the whole program.

Reproduced on macOS aarch64, building nushell `--workspace --all-targets
--no-run` the way crates.py does. That host has 36 GiB and a full swap,
so a memory guard stopped the rustc with SIGTERM at 5.5 GB. `sample` at
2.7 GB shows the time in `lto_ir`'s postcard decoding of `SerOp` and
`SerBlock` records and `miniz_oxide` inflate: the merge. With
`PLIRON_LTO_IR=0`, the same unit peaks at 1.1 GiB (the largest unit of
the build is polars-core at 1.9 GiB).

Fix: under `-Clto=thin`, `fat` links native objects and does not merge
IR (`PLIRON_LTO_IR_THIN=1` merges anyway). ThinLTO is the mode that
scales, and LLVM never builds one module for it. `-Clto` (fat) keeps the
merge: whoever asks for fat LTO asks for that cost. No repo benchmark
builds with `lto = "thin"`, and dsa's build turns LTO off. The `lto`
stanza gets a thin leg. A public `thin_mix` that calls a private
`#[inline(never)]` helper, so rustc does not inline it across crates by
itself. Under `-Clto=thin` its symbol must stay, and under `-Clto` it
must be gone. The leg fails with `PLIRON_LTO_IR_THIN=1`, the old code
path. Also found: the stanza's older `lto_fold` check is vacuous on
Mach-O, since the symbol is gone from the binary and `--disassemble-symbols` prints
nothing.

Open: a program as large as nushell built with `lto = true` would still
merge. A budget on the decoded IR, falling back to the native link,
would cover that.

### I. tailrec kept a use of an entry param through a value alias (nushell, a hang)

Pass 4c (`8e3569a4`, H fixed) built all of nushell. In its test run the
`nu_command` unit tests stopped making progress: one worker at 100% CPU
for over 15 minutes, where stock's whole binary takes seconds. gdb on the
live process:

```
#0  regex_automata::meta::prefix::hir_can_consume_byte
#1  regex_automata::meta::prefix::hir_can_consume_byte::{closure#0}
#2  <core::slice::Iter<Hir> as Iterator>::any::<..>
#3  regex_automata::meta::prefix::hir_can_consume_byte
#4  regex_automata::meta::reverse_suffix::has_no_earlier_match
#5  <regex_automata::meta::strategy::ReverseSuffix>::new
 ...
#9  fancy_regex::compile::compile_inner_from_hir
 ...
#15 <nu_command::strings::str_::replace::Matcher>::new
```

The test is `strings::str_::replace::tests::test_examples`; the pliron
`nu` binary hangs on `'my_library.rb' | str replace -r '(.+).rb' 'x'`.
Standalone: a binary with only regex-automata 0.4.16 calling
`meta::Regex::new("(.+).rb")` hangs on both x86-64 and aarch64 when
regex-automata goes through pliron at `opt-level` 1, s or z (nushell's
profile is `s`), and passes at 2 and 3 and under stock. LTO makes no
difference. `PLIRON_TAILREC=0` cures it.

`hir_can_consume_byte` matches on `HirKind`; the `Capture` arm returns
`hir_can_consume_byte(&capture.sub, byte)`, and-ed with 1 in the shared
return block. tailrec makes that a loop: it moves the entry block into a
header with an accumulator and renames the entry params to the header's.
The rename compared operands literally, and the entry block read the
`hir` param through an alias (`v2 -> v0`). The header kept loading the
first call's tag, `licm` then hoisted the load as invariant, and the
`Capture` edge became `and w19, w19, #1; b <dispatch>`. At opt-level 1/s/z
the byte argument lives in a slot (the `any` closure takes `&byte`) and the
call keeps the tail shape tailrec looks for; at 2/3 the code differs.

Fix (`1641d045`): `tailrec::rename` also renames every operand that
resolves to the param. Test `pliron-clif-opt/tests/tailrec_alias.rs` (a
list walk with an `and` accumulator reading its param through an alias;
it fails without the fix). Latent since tailrec landed (`0b5e1d4d`,
2026-10-11): any self-recursive function with an accumulator and an
aliased entry param. Why the corpus replays (`--check`) never flagged it
was not looked into.

How it was narrowed, and one trap: the first probe deleted cargo's old
`deps/` paths, which this cargo (build-dir layout,
`release/build/<pkg>/`) does not use, so env-only changes
(`PLIRON_OPT_FNS`, `PLIRON_TAILREC`) did not rebuild regex-automata and
read as "no effect". Only profile changes, which change cargo's hash,
were real. With the right path, `PLIRON_OPT_FNS=0..0` and
`PLIRON_TAILREC=0` both pass. The hot loop came from `sample` and
`llvm-objdump` (a jump table entry that jumps back to its own dispatch),
then `PLIRON_CLIF=hir_can_consume_byte` before and after `tailrec`.

## What is left

- Checked 2026-12-23, not a bug: `slp.rs`'s lane-read `fix` in
  `acc_apply` takes its sites from `Uses` (which resolves aliases) and then
  replaces `v == old` literally, the shape of I. But `run_acc` calls
  `dfg.resolve_all_aliases()` before the first group and after each one
  (block-call and exception-table arguments included), and `acc_apply`
  makes its own aliases only after the lane reads are fixed, so no operand
  `fix` sees is an alias.

- uiua and makepad: no checkout available.
- Done in pass 4d: rapier (pliron 1820 s, inside `--timeout 5400`) and
  nushell's suite (4503 s), both equal to stock.
