# Compile memory on normal-sized crates: where the extra bytes are (2026-12-21)

Attribution only, no fix. macOS aarch64, release dylib at `f2a5fb7f`,
`ctime-v3` inputs, load average 10-19 (memory moves far less with load
than time does: repeated runs agree within about 2 MiB).

## Answer

- **There is no fixed floor.** With `--emit=metadata` the pliron dylib
  loaded costs nothing (`Pmeta` = `Lmeta` within 1 MiB on all 14
  inputs). A one-function lib costs +2 MiB footprint (+2-3 MiB RSS) and
  hello-world bin +6.5 MiB (+8 MiB RSS).
- **Crates with 9 or more CGUs** (aho-corasick, num-bigint, regex-syntax,
  regex-automata; syn has the same mechanism): the whole gap is the
  **concurrent live IR of the CGUs in flight**.
  - Up to 8 CGUs (`PLIRON_CGU_INFLIGHT`/`ACAP` = 8) sit in stage A at once.
    The peak falls during IR-opt, when every in-flight CGU's pliron
    `Context` arenas are resident together with the inliner's growth.
  - Run serially, pliron is at LLVM's level (−3..+10 MiB). The gap scales
    with the IR in flight: about 50-80 MiB per 100k in-flight ops, with
    ops counted when the CGU is submitted.
  - This part is attackable (scheduling, IR density, earlier compaction).
- **Crates with 3-7 CGUs** (kernels, miniz-oxide, gimli, serde-json): the
  concurrency cap gives nothing back. Serial runs are flat or *higher*,
  and syn is *below* LLVM. The gap is two smaller pieces:
  - **jemalloc's 10 s dirty-page retention of our churn** (+9..+20 MiB
    footprint). The compile ends long before the decay can return any page.
  - **One CGU's pliron IR is about 2x the size of LLVM's module** at the
    peak (+5..+19 MiB).
- **rustc's own heap is identical** on both backends at the peak (within
  ±2 MiB on every crate profiled). None of the gap is rustc structures.
- **LLVM loses heavily to jemalloc arena spread on big crates.**
  `narenas:1` takes syn from 532 to 301 MiB footprint on LLVM and only 444
  to 421 on pliron. That hides part of our working-set excess on the
  scorecard, and it is why syn reads 0.86x.

## Method

All tools are in `harness/heapprof/` (README there). Each one runs a
`ctime.py` input exactly as `ctime.py` does, through `memprobe.py`, with
a library injected through `DYLD_INSERT_LIBRARIES`.

- `memprobe.py CRATES "V1;V2"`: peak RSS from `wait4`.
  - `Lmeta`/`Pmeta` swap `--emit` for `--emit=metadata`, which is the
    frontend floor.
  - `NAME:K=V+K=V` sets env vars.
- `live.c` (`liblive.dylib`): exact live `malloc_size` total, peak
  footprint (`phys_footprint`) and RSS, sampled every 5 ms.
- `hprof.c` (`libhprof.dylib`) + `hpsym.py`: a sampled heap profiler.
  - Backtraces are taken about once per 64 KiB of allocation; large blocks
    are weighed by their resident pages (`mincore`).
  - It writes the per-stack snapshot with the most resident heap.
  - Every frame is attributed to a subsystem by crate.
- jemalloc's own options through `_RJEM_MALLOC_CONF`:
  - `J`: `dirty_decay_ms:0,muzzy_decay_ms:0`
  - `N`: `narenas:1` (this machine defaults to 56 arenas)
  - `T`: `tcache:false`
- **Why not jemalloc's stats:** rustc's bundled jemalloc is built
  **without stats** (`config.stats` = false; `mallctl("stats.allocated")`
  reads 0), so its counters cannot be read.
- `vmmap` of the process at exit, for the region table.

Footprint vs RSS:

- The card measures RSS (`ru_maxrss`).
- RSS = footprint (dirty anonymous pages: heap, allocator caches, stacks,
  dirty `__DATA`) + clean file-backed pages (dylib text, mmapped rmeta) +
  pages the allocator has marked reusable.
- The anonymous part is ours to explain.
- The file-backed part favours us by about 5 MiB. At exit L has 32.5 MiB
  of `libLLVM` text resident. P has 12.7 MiB (`libLLVM` is still loaded
  and partly used) plus 14.5 MiB of `librustc_codegen_pliron` text.
- At exit about 44 of 53 MiB of dirty pages on kernels are jemalloc's own
  mappings. `vmmap` lists them as "CoreMedia Capture Data", their VM tag.

## The gap today (fresh `ctime.py --runs 3`, MEM geomean 1.095x)

| crate | L MiB | P MiB | P−L | ratio | CGUs | submitted ops |
|---|---:|---:|---:|---:|---:|---:|
| syn | 614.1 | 525.9 | −88.2 | 0.856 | 16 | 363,010 |
| unicode-norm | 170.3 | 168.4 | −1.9 | 0.989 | | |
| futures-util | 270.9 | 269.0 | −1.9 | 0.993 | | |
| serde-derive | 516.5 | 534.9 | +18.4 | 1.036 | | |
| regex-wasm | 255.4 | 272.3 | +16.8 | 1.066 | | |
| gimli | 324.8 | 354.3 | +29.6 | 1.091 | 5 | 52,573 |
| serde-json | 219.2 | 242.6 | +23.4 | 1.107 | 7 | 38,695 |
| regex-automata | 520.7 | 578.2 | +57.5 | 1.111 | 16 | 309,877 |
| miniz-oxide | 156.8 | 177.5 | +20.7 | 1.132 | 3 | 25,501 |
| kernels-wasm | 127.3 | 145.5 | +18.2 | 1.143 | | |
| kernels | 146.8 | 174.6 | +27.8 | 1.189 | 4 | 23,926 |
| regex-syntax | 290.9 | 347.5 | +56.6 | 1.195 | 16 | 141,717 |
| aho-corasick | 262.4 | 317.4 | +55.0 | 1.210 | 11 | 81,171 |
| num-bigint | 241.4 | 312.2 | +70.8 | 1.293 | 9 | 74,116 |

The CGU and op counts come from `PLIRON_MEM_MARK=1`: the `submit` marks,
summing the first `ir=` field.

## Floor: no fixed cost

`--emit=metadata` RSS, median of 2 (MiB), with the codegen increment
(full build minus floor):

| crate | Lmeta | Pmeta | L−Lmeta | P−Pmeta | ratio |
|---|---:|---:|---:|---:|---:|
| kernels | 101.9 | 102.0 | 40.4 | 73.0 | 1.81 |
| miniz-oxide | 123.4 | 123.5 | 33.4 | 53.1 | 1.59 |
| gimli | 269.3 | 268.2 | 55.6 | 87.7 | 1.58 |
| serde-json | 154.9 | 154.9 | 64.6 | 85.6 | 1.33 |
| aho-corasick | 162.6 | 162.9 | 99.7 | 153.5 | 1.54 |
| num-bigint | 175.1 | 175.3 | 65.5 | 137.1 | 2.09 |
| regex-syntax | 165.3 | 165.8 | 129.9 | 175.4 | 1.35 |
| regex-automata | 268.7 | 268.9 | 260.7 | 311.6 | 1.20 |
| syn | 232.1 | 232.5 | 392.4 | 286.3 | 0.73 |
| serde-derive | 220.8 | 217.1 | 309.4 | 293.8 | 0.95 |
| unicode-norm | 148.2 | 147.6 | 21.9 | 20.5 | 0.94 |
| futures-util | 239.2 | 238.9 | 33.0 | 30.5 | 0.92 |

Every byte of the gap is codegen-phase memory.

Tiny crates, `/usr/bin/time -l`, 3 runs each (identical):

| input | L RSS / footprint | P RSS / footprint |
|---|---|---|
| `pub fn f` lib | 77.6 / 22.1 | 79.3 / 24.0 |
| hello-world bin | 92.5 / 25.4 | 100.8 / 32.1 |

There is no per-process infrastructure worth attacking: a few MiB of
thread stacks, pool state and the allocator shim module.

## Decomposition: allocator, concurrency, serial residual

Peak footprint (MiB, `liblive`, one run each) under four allocator
configurations. The last two columns are pliron with `PLIRON_CGU_INFLIGHT=1
PLIRON_CGU_ACAP=1` (`JNT1`), and that plus `PLIRON_PAR=1
PLIRON_FNPOOL_CAP=1` (`JNT1F`: everything serial), both under `JNT`.

| crate | base L/P | N L/P | JN L/P | JNT L/P | P JNT1 | P JNT1F |
|---|---|---|---|---|---:|---:|
| kernels | 61/93 | 55/88 | 48/67 | 46/58 | 67 | 65 |
| miniz-oxide | 83/105 | 66/97 | 61/70 | 58/66 | 78 | 72 |
| gimli | 238/257 | 214/248 | 207/228 | 201/223 | 217 | 213 |
| serde-json | 131/158 | 109/151 | 103/119 | 98/116 | 111 | 103 |
| aho-corasick | 177/214 | 137/225 | 134/195 | 126/182 | 140 | 126 |
| num-bigint | 166/220 | 128/223 | 125/197 | 117/187 | 140 | 127 |
| regex-syntax | 210/244 | 158/253 | 151/225 | 142/206 | 152 | 139 |
| regex-automata | 436/486 | 312/465 | 304/445 | 302/434 | 320 | 304 |
| syn | 532/444 | 301/421 | 289/393 | 274/385 | 259 | 240 |

The footprint gap P−L under the default allocator splits exactly into
three terms:

- **allocator** = gap(base) − gap(JNT): retention, arena spread and
  tcache, net of LLVM's own.
- **concurrency** = P(JNT) − P(JNT1F).
- **serial residual** = P(JNT1F) − L(JNT).

| crate | gap (base) | allocator | concurrency | serial residual |
|---|---:|---:|---:|---:|
| kernels | +32 | +20 | −7 | +19 |
| miniz-oxide | +22 | +14 | −6 | +14 |
| gimli | +19 | −3 | +10 | +12 |
| serde-json | +27 | +9 | +13 | +5 |
| aho-corasick | +37 | −19 | +56 | 0 |
| num-bigint | +54 | −16 | +60 | +10 |
| regex-syntax | +34 | −30 | +67 | −3 |
| regex-automata | +50 | −82 | +130 | +2 |
| syn | −88 | −199 | +145 | −34 |

How to read it:

- **Concurrency** is the big, size-proportional term.
  - It is 56-145 MiB on every crate with 9 or more CGUs.
  - It tracks the IR in flight. P(base) − P(IF1) RSS is 48 / 42 / 63 /
    92 MiB for aho / num-bigint / regex-syntax / regex-automata. With up
    to 9 of their 11/9/16/16 CGUs live, that is about 50-80 MiB per 100k
    in-flight submitted ops.
  - Below about 8 CGUs there is little to overlap, and the term is
    0..+13 MiB or negative.
- **Serial residual** is not size-proportional. It is +10..+19 MiB on the
  small crates, where one CGU's pliron IR is a large share of the run (see
  the heap profile below), and about zero (−3..+10) on the big ones.
- **Allocator**:
  - It is positive on the small crates. pliron churns more (`nalloc`:
    kernels 2.37M vs 1.60M, regex-syntax 13.5M vs 9.3M) across more
    threads (8 CGU workers, the 6-wide function pool, lowering threads).
    With a 10 s dirty decay nothing is returned before exit, so the
    footprint high-water mark includes every page ever freed and not
    reused.
  - It is negative on the big crates. There LLVM's 16 codegen threads
    spread across arenas and lose more (`N` alone: L syn −231 MiB, pliron
    −23 MiB).
- **RSS adds one more allocator term.** On the mid-size crates P's RSS −
  footprint is +13..+26 MiB above L's (aho 99 vs 79, regex-automata 95 vs
  69) by default, and equal under `JNT` (89-106 on both sides). These
  are pages jemalloc has handed back as reusable: they stay resident and
  count in RSS but not in footprint.

## What the bytes are: heap at its peak

`libhprof` snapshot at the peak of resident heap.

- **L** runs under `JNT`.
- **P** runs fully serial (`JNT1F`) on the small crates and with default
  concurrency under `JNT` on regex-syntax.
- **"backend"** is everything under the backend's frames:
  `rustc_codegen_pliron` + `rustc_codegen_ssa`, or `rustc_codegen_llvm` +
  `rustc_codegen_ssa` + LLVM.

| crate | heap peak L / P | rustc-owned L / P | backend L / P |
|---|---|---|---|
| kernels (P serial) | 35 / 51 | 23.8 / 23.5 | 10.7 / 22.6 |
| miniz-oxide (P serial) | 46 / 55 | 40.0 / 39.1 | 5.6 / 14.2 |
| gimli (P serial) | 185 / 188 | 175.6 / 171.5 | 7.2 / 16.8 |
| num-bigint (P serial) | 104 / 105 | 82.8 / 83.6 | 21.6 / 21.4 |
| regex-syntax (P concurrent) | 131 / 184 | 85.0 / 87.6 | 46.1 / 96.0 |

pliron's live sites at regex-syntax's peak (945 ms, during IR-opt):

| MiB | site | what |
|---:|---|---|
| 54.8 | `CodegenCx::new` | the `Context` IR arenas and pools: `reserve_ir` sizes them once per CGU, so every op, link and pool entry is charged here |
| 9.0 + 2.4 + 1.2 | `inline::inline_call_impl`, `inline::run`, `inline::Adj::build` | inliner clone growth ahead of `ircompact-postinline` |
| 3.9 + 2.0 + 1.4 | deduplicated symbol, `CodegenCx::ident`, `declare_fn_sym` | symbol and identifier tables |
| 1.3 | `Context::compact_ir_pools` | the compacted pools' new storage |
| 1.0 + 0.4 | `ColMap::hash_rebuild` | `State` side tables |
| 0.8 | `LtoPayload::encode_with_magic` | LTO payload buffer |

None of it is CLIF, Cranelift or regalloc2: lowering is never live at the
peak. The LLVM side at its peak is 34.1 MiB of `operator new` (LLVM IR
and codegen structures) plus 1.4 MiB of `SmallVector` growth.

On the small crates `CodegenCx::new` alone is 11.1 (kernels), 7.4
(miniz), 4.1 (gimli) and 11.8 (num-bigint) MiB at the serial peak. A
lower bound on density: 54.8 MiB for at most 9 live CGUs out of 141.7k
submitted ops is at least about 400 B per submitted op. `Operation` alone
is 168 B in its `RefCell` (`2026-10-26-memory.md`), and dead ops stay in
the arenas until `ircompact`.

The reservation itself is not resident. `reserve_ir` asks for
`nitems * 160 + 4096` ops' worth of capacity, which by `malloc_size` is
80 MiB of "live" heap on kernels against a footprint of 100. Its untouched
pages never become resident, and the `mincore` weighting above counts only
the touched part.

## The concurrency knob, as it stands

RSS and wall time, median of 2, default allocator:

| crate | L | P (IF8, default) | P IF4 | P IF2 | P IF1 |
|---|---|---|---|---|---|
| aho-corasick | 261 / 0.91 s | 315 / 0.78 s | 303 / 0.92 s | 281 / 1.16 s | 267 / 1.75 s |
| num-bigint | 241 / 1.02 s | 311 / 0.90 s | 281 / 1.01 s | 280 / 1.36 s | 269 / 2.01 s |
| regex-syntax | 287 / 1.45 s | 340 / 1.12 s | 314 / 1.27 s | 293 / 1.68 s | 277 / 2.81 s |
| regex-automata | 530 / 2.59 s | 578 / 2.92 s | 535 / 3.28 s | 497 / 4.42 s | 486 / 6.73 s |

The cap trades memory for time one-for-one: IF4 is −12..−43 MiB for
+13..+18% wall. The small crates do not move or get worse (kernels IF1
174 vs 162 MiB).

## Where a fix round could start (not done here)

1. **Return pages when a CGU's `Context` dies (small crates, the
   allocator term).**
   - Call jemalloc's `arena.4096.purge` (`MALLCTL_ARENAS_ALL`) at
     `LOWERFREE` / `doneB`, or lower `arena.<i>.dirty_decay_ms` once
     codegen starts.
   - The symbol is `_rjem_mallctl` in the macOS rustc. It must be found
     with `dlsym`, since rustc's jemalloc is prefixed there; check the
     name on Linux.
   - Process-wide `J`, as an upper bound: P RSS kernels 147 (L 147),
     miniz 156 (L 157), gimli 329 (L 325).
   - The time cost is unmeasured, and `J` also helps L when L runs under
     it. This is a fair comparison only because the card runs L with
     rustc's default allocator.
2. **Admit stage-A work by IR size, not CGU count (big crates, the
   concurrency term).**
   - Today 8 CGUs of any size may be in IR-opt together.
   - A budget in submitted ops (we have them at `submit`) would keep the
     small-crate parallelism and cut the peak where the CGUs are big.
     `PLIRON_CGU_MEMCAP` is the same idea keyed on the process footprint.
3. **Density of one CGU (both).**
   - The serial residual is the `Context` at at least about 400 B per
     submitted op, plus inliner growth before `ircompact-postinline`.
   - Compacting earlier, or holding less per op, shrinks both the residual
     and, multiplied by the in-flight count, the concurrency term.

Not covered:

- x86-64 Linux (`2026-12-20-x64-cgu16-live-heap.md` found the same
  concurrent-Context mechanism there) and Windows.
- The wasm inputs (kernels-wasm, regex-wasm).
- serde-derive, which is a proc-macro crate (1.04x).
