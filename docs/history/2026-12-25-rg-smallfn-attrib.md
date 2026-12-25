# rg compile cost on main: small functions are not the gap; a rebuild is

2026-12-25, main `74f4c303` (code as of `c5ae4756`).

The question: rg measured 2.83x stock when polars_core was 2.14x. Is the gap
between them per-function fixed cost, which rg's many small functions pay and
polars' large ones amortize?

Short answers:

- **Progress.** rg is now 2.44x stock instructions for the crate alone (2.88x
  at the census tree) and 2.00x for the whole ripgrep tree (2.36x on 12-22).
- **Small functions are not the gap.**
  - Functions of 16 CLIF instructions or fewer are 80% of rg's functions but
    6% of its CLIF pipeline and compile time.
  - On generated crates, a one-unit function costs 1.16x LLVM's backend
    instructions on x86-64, and 1.00x without the cold step cache's writes.
  - rg's backend has the same area mix as polars_core's. LLVM is the side
    that changes: its middle end does far less work on rg's code than on
    polars', while our pipeline costs about the same per instruction.
- **What users feel is a rebuild, and that is the open front.**
  - An unchanged rg rebuilt with a warm step cache is 1.40x stock.
  - What the cache leaves: the IR passes (43.5G, never cached), Cranelift
    compile (16.8G, never cached) and about 100 to 200 large generic functions
    that miss on every rebuild.
  - Debug builds (opt-level 0) are already at parity: 0.96x.

## Setup, now in the harness

The rg capture rotted twice (deps deleted, a manual `cargo -v` line). It now
lives in `harness/census/capture.py` (README there):

- `capture.py setup rg|polars_core|syn` fetches the tree.
  - ripgrep comes from the checkout `harness/crates.py` uses.
  - polars_core and syn come from a scratch crate.
- It builds the tree with stock rustc, with this script as `RUSTC_WRAPPER`.
  It keeps the target crate's argv, working directory and cargo environment
  in `target/census/<crate>/cmd.json`, next to the stock-built dependencies.
- `stat` replays that line and reports insn:u, insn:k, faults and an output
  hash. Each run gets a fresh out-dir and a cold step cache, or `--cache DIR`
  for a warm one. Extra rustc arguments go after `--`.
- `--record` profiles the run for `census.py`.
- `smallfn.py` measures per-function cost by function size.

`census.py` now recognizes our backend by its symbols as well as by the DSO
name. A copy named `pl-fp.so` was charged entirely to the frontend before.

Host: big-vps (x86-64 Linux, load about 38), `nightly-2026-12-19`, release
backends. Figures are instructions:u.

## 1. Where rg stands

| rg crate alone | insn:u | x stock |
|---|---|---|
| stock | 73.82G | |
| census tree `306b4904` | 212.55G | 2.879x |
| main `74f4c303` | 180.36G | **2.443x** |
| main, `-C debuginfo=0` (stock 67.62G) | 164.73G | 2.436x |
| main, `PLIRON_STEPCACHE=0` | 173.38G | 2.349x |
| main, second build with a warm step cache | 102.98G | **1.395x** |
| main, opt-level 0, `debuginfo=2` (stock 13.23G) | 12.66G | **0.957x** |
| main, opt-level 0, `debuginfo=0` (stock 8.47G) | 9.62G | 1.136x |

Notes on the table:
- Repeat runs agree to 0.04%, and the output hash is the same on every run of
  one backend.
- The campaign took 32.2G off rg (-15.1%). The 12-23 measurement was 208.96G,
  2.83x.
- Debuginfo is not the rg/polars difference: the ratio is the same without it.
- The cold step cache costs 7.0G (3.9%).

The whole ripgrep tree (`popctime.py --only ripgrep`, `-j4`):
- Instructions: stock 284.9G, pliron 569.6G, **2.000x**.
- Wall: 87.6 s against 142.7 s, 1.629x.
- CPU 1.613x, peak RSS 1.654x, `.text` 1.171x.
- `docs/history/2026-12-23-rg-compile-attrib.md` had 2.36x instructions and
  1.95x wall.

For comparison, polars_core is 1721.8G against 975.7G, 1.765x
(`2026-12-25-cascade-death-frozenskip.md`).

## 2. Cost by function size (CLIF pipeline + Cranelift compile)

`clif-check bench` on a corpus of the rg compile, with
`PLIRON_MEMCACHE=0 PLIRON_STEPCACHE=0 CLIF_CHECK_COMPILE=1` and per-function
dumps.
- It was replayed on a quiet macOS host. On big-vps' load, short functions
  read up to 3x slow.
- Corpus: x86-64 (10,564 functions). The replay compiled for the host ISA,
  because the `CLIF_CHECK_TRIPLE` lookup fell back to it; 114 functions
  panicked in the aarch64 ABI and are left out.
- The aarch64 corpus (6,857 functions) has the same shape: functions of 8
  instructions or fewer are 52.5% of functions and 2.4% of time.

| CLIF insts | fns | % fns | % insts | % time | cum % | µs/fn pipeline | µs/fn compile |
|---|---|---|---|---|---|---|---|
| <=8 | 6720 | 63.6 | 3.5 | 4.5 | 4.5 | 43.6 | 16.0 |
| <=16 | 1764 | 16.7 | 1.8 | 1.3 | 5.9 | 49.4 | 17.7 |
| <=32 | 188 | 1.8 | 0.5 | 0.5 | 6.4 | 185 | 52 |
| <=64 | 252 | 2.4 | 1.3 | 1.1 | 7.4 | 300 | 72 |
| <=128 | 401 | 3.8 | 3.9 | 2.6 | 10.0 | 473 | 100 |
| <=256 | 466 | 4.4 | 9.0 | 6.2 | 16.3 | 1,014 | 172 |
| <=512 | 259 | 2.5 | 10.1 | 7.8 | 24.1 | 2,353 | 318 |
| <=1024 | 245 | 2.3 | 18.0 | 16.1 | 40.2 | 5,196 | 626 |
| <=4096 | 254 | 2.4 | 44.4 | 51.4 | 91.6 | 16,095 | 1,841 |
| <=16384 | 15 | 0.1 | 7.6 | 8.4 | 100.0 | 43,340 | 6,205 |

**The fixed cost of a small function.**
- A function of 16 instructions or fewer (5.9 on average) costs 61 µs.
- Cranelift compile is 16.3 µs of it (27%), and the two egraph steps 6.7 µs.
- The other 195 steps take about 200 ns each. 77 of them take under 100 ns
  each, 4.6 µs together.
- That is the "190-step fixed cost per tiny function". The 12-23 census put it
  at about 9% of rg's pipeline. This replay (no step cache, quiet host) gives
  about 6% of the CLIF stage.

**Where the time is.**
- 2.4% of rg's functions (more than 1024 instructions) take 60% of the time.
- The superlinear steps are all in that 2.4%:

| step | b | share of its time in the largest 10% of functions |
|---|---|---|
| jumpthread | 1.90 | 97% |
| ifconv2 | 1.38 | 97% |
| sameargs2 | 1.56 | |
| scopedfwd | 1.33 | |

  jumpthread alone is 12.6% of the pipeline.
- 36% of the pipeline's time is step runs that change nothing (the bench's
  no-effect line).

**Function sizes in the output** (`-C codegen-units=1`, `nm`).
- Our largest rg functions are smaller than LLVM's:
  - LLVM: `rg::run` 34.3 KB, `HiArgs::from_low_args` 27.5 KB.
  - Ours: largest 13.8 KB (`rg::search`).
- We emit more mid-sized functions: 2,766 functions against 2,155, and 287
  between 1 and 16 KB against 119.
- Text is 1.43x in that build. So we do not inline into bigger functions than
  LLVM does; more of the code is left in mid-sized bodies.

## 3. Per-function cost against LLVM: generated crates

`smallfn.py` builds rlibs of N functions, each of one body style and size
(size = number of repeated body units), as cargo's release profile compiles
them. The frontend's share (`--emit=metadata`, stock) is subtracted from both
sides. `be ratio` is pliron's backend instructions per function over stock's.

| style | size 1 | 2 | 4 | 16 | 64 |
|---|---|---|---|---|---|
| arith (no memory) | 1.16 | 1.01 | 0.82 | 0.69 | 0.63 |
| mem (bounds-checked loads, a store) | 1.19 | 1.11 | 1.01 | 0.88 | 0.57 |
| call (a call per unit) | 1.14 | 1.10 | 1.08 | 1.04 | 1.03 |
| glue (an iterator chain per unit) | 1.47 | 1.38 | 1.28 | 1.09 | 0.81 |

How to read it:
- For an `arith` function of size 1, LLVM's backend costs 2.2M instructions.
  Both backends have a large fixed cost per function.
- With `PLIRON_STEPCACHE=0` the size-1 ratio is 1.00 (`arith`) and 1.09
  (`mem`). The cold step cache's per-function key, serialization and file
  write are 0.37M to 0.42M instructions per tiny function.
- The census of the 2048-function `arith` crate agrees. Pipeline
  infrastructure (step cache, knobs, gates) is its largest area, 19.8% of the
  backend, ahead of peephole/egraph at 14.6%.
- `glue` is the closest to real code: small source functions whose closure
  instances are inlined into them. It costs 1.47x at size 1.

## 4. rg's backend by area, now

Census of the rg crate: frame-pointer backend, `perf record -c 2000000
--call-graph fp`, `census.py` + `areas.py`, 184.8G in all.
- Frontend 10.7G, backend 174.1G.
- Backend by phase: CLIF pipeline 101.7G, IR passes 43.2G, Cranelift compile
  16.7G, lowering 7.0G, MIR -> pliron 4.4G, object 1.0G.

| area | rg now | share | rg census (`306b4904`) | LLVM rg | polars_core share (endgame) |
|---|---|---|---|---|---|
| CFG restructuring | 38.5G | 22.1% | 43.3G | 1.5G | 19.9% |
| memory | 27.9G | 16.0% | 35.5G | 7.5G | 18.7% |
| inliner | 19.6G | 11.3% | 27.8G | 1.7G | 14.6% |
| peephole | 15.5G | 8.9% | 15.9G | 8.1G | 8.9% |
| loops/vec | 13.5G | 7.8% | 15.3G | 3.7G | 8.4% |
| isel/emit/vcode | 9.9G | 5.7% | 9.7G | 12.8G | 6.2% |
| sroa/slots | 8.1G | 4.7% | 10.4G | 0.4G | 6.6% |
| lowering | 7.0G | 4.0% | 9.8G | | 4.1% |
| regalloc | 6.8G | 3.9% | 7.5G | 4.3G | 4.8% |
| pipeline infrastructure | 6.7G | 3.9% | 10.1G | | 1.6% |
| ranges | 5.0G | 2.9% | 5.0G | | 2.1% |
| MIR -> pliron | 4.3G | 2.5% | 4.8G | | 2.6% |

Top single passes: `inline` 18.1G, `jumpthread` 13.3G, `regalloc2` 6.8G,
`ifconv2` 5.3G, `memcpyopt` 4.9G.

**Why rg's ratio is higher than polars'.** Our mix is polars' mix, except for
pipeline infrastructure (3.9% against 1.6%). That is the per-function part,
and it is the step cache.

The difference is on LLVM's side. LLVM's work per area grows far more from rg
to polars than ours does. LLVM's rows come from the census and are leaf-only
lower bounds (its inliner includes the 14.7G of clone/bitcode work). Ours come
from this census and the endgame one:

| area | LLVM, polars / rg | ours, polars / rg |
|---|---|---|
| inliner | 21x | 12x |
| memory | 15x | 11x |
| CFG | 13x | 8x |
| loops | 19x | 10x |
| peephole | 17x | 9x |
| isel | 11x | 10x |
| regalloc | 13x | 11x |

- Codegen (isel, regalloc) grows alike on both sides.
- LLVM's middle end does much more on polars' numeric generic code than on
  rg's control code. Ours costs much the same per instruction either way:
  190 steps run whatever there is to find, 36% of their time without effect.
- On code where LLVM finds little to do, a flat pipeline costs more relative
  to it. That is the rg-specific excess: not small functions.

## 5. The rebuild: what a warm step cache leaves

Second build of the same rg crate with the same `PLIRON_CACHE_DIR`.
- Cold: 184.8G. Warm: 105.3G on the frame-pointer backend, 102.98G on the
  release one.
- Stock has no cache in a release build (`CARGO_INCREMENTAL=0`) and pays
  73.8G every time.

| phase | cold | warm |
|---|---|---|
| IR passes | 43.2G | 43.5G (no cache) |
| CLIF pipeline | 101.7G | 25.2G |
| Cranelift compile | 16.7G | 16.8G (no cache) |
| lowering | 7.0G | 6.6G |
| MIR -> pliron | 4.4G | 4.3G |
| frontend | 10.7G | 8.0G |

**The CLIF misses.**
- In a warm build, 104 to 212 of 6,857 functions miss the pipe tier (macOS,
  repeated identical builds). They are the large generic copies, such as
  `grep_searcher::searcher::core::Core<RegexMatcher, ..>` and the
  `glue::MultiLine` bodies at 2,700 to 4,800 instructions.
- They are 11% of the instructions and, with the superlinear steps, about 25%
  of the cold pipeline time.
- The miss count falls with each further identical build (194, 111, 65 in one
  sequence). A miss is a pre-pipeline state the cache has not seen yet, not a
  failed read.
- So the lowered state of these functions differs from one identical compile
  to the next, while the objects are byte-identical. The key is a postcard of
  the whole `FunctionStencil` (`stencil_hash`). It sees construction-order
  differences that the CLIF text and the corpus do not show: two corpora of
  identical compiles have the same text for every function.
- The likely source is the CGU timing that decides which facts and copies a
  stage-B job sees. Not pinned down.

Two smaller findings:
- `PLIRON_TRACE_FILE` is recorded in a variant's read set. Two builds with
  different trace paths never share pipe entries, so a trace changes what it
  measures.
- Functions with `-g` value labels (`debuginfo=2`) skip the pipe tier
  altogether (`pipeline.rs`, `labelled`). A release build with full debuginfo
  gets no rebuild savings.

## What this points at

Ranked by what a user waits for:

1. **Rebuilds** (release edit-compile loop, 1.40x stock). All three items are
   output-neutral by construction.
   - **(a) Compile cache:** on a pipe hit, also replay the compiled machine
     code. The compile path's input is the post-pipeline function the hit
     installs, so keying it is the pipe key plus the compile flags. Up to
     -16.8G warm.
   - **(b) Identical-rebuild hits:** find what makes the large copies'
     lowered state depend on the compile run, and make it canonical, or key on
     a canonical form. About -20G warm.
   - **(c) The IR passes (43.5G warm, 41% of a warm build):** these are
     interprocedural, so caching them is a design question. The inliner alone
     is 18.2G, and a per-function cache would need its inputs (callee bodies
     and summaries) in the key.

   With (a) and (b), a warm rg would be about 66G, under stock's 73.8G.
2. **Cold step-cache writes for tiny functions.** They cost 0.37M to 0.42M
   instructions per function. For tiny functions the cache costs as much as
   recomputing them (61 µs). Not caching functions under about 16
   instructions, or batching their entries per CGU, would take most of the
   cold 7.0G. Measure the warm side before choosing.
3. **The flat pipeline** (cold, rg 2.44x).
   - 36% of the CLIF pipeline's time is no-effect step runs, and jumpthread's
     superlinear rounds stay the largest single step.
   - This is the deferred "jumpthread rounds" ceiling of the endgame
     accounting, plus prescreens that let a step skip a function it cannot
     change. It applies to polars too; rg only shows it more.

Debug builds need no work for now: 0.96x stock at opt-level 0 with
`debuginfo=2` (dev's default), 1.14x without debuginfo.
