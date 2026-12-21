# Compile memory on normal-sized crates: the fix round (2026-12-21)

This round follows `2026-12-21-compile-mem-attrib.md` and takes its three
items in that doc's order. Setup: macOS aarch64, release dylib, `ctime-v3`
inputs, load average 7-19. The tool is `harness/heapprof/memprobe.py`
(`wait4` `ru_maxrss`, the same number the card's MEM uses, plus user+sys
CPU and minor faults). Medians are of 3-8 interleaved runs. On this host
repeated runs agree to about 2 MiB of RSS and about 1% of CPU.

## Result

| item | status | effect |
|---|---|---|
| 1. return freed pages | **default on**: `PLIRON_JEDECAY` (`cead7909`); opt-in `PLIRON_JEPURGE` | macOS: MEM geomean (memprobe, 14 inputs) **1.089x -> 1.008x**; CPU from -0.7% to +1.3% per crate; output identical. **Linux: a no-op** (`mallctl` is not exported there; see below) |
| 2. admission by IR ops | opt-in: `PLIRON_CGU_IOPS`, `PLIRON_CGU_AOPS` (`9edc1ca2`) | no memory saved at the same wall time: the curve is the same one `PLIRON_CGU_INFLIGHT` gives; output byte-identical at every setting |
| 3. IR bytes per op | measured; one fix tried and dropped | 238 B/op at submit; a peak of 317-395 B/op before `ircompact-postinline`; compacting during the inliner saves nothing measurable |

The card's own tool, `harness/ctime.py --runs 3` at `df1ce3e9` with
`PLIRON_JEDECAY` on, gives **MEM 1.013x** (`v2 1.014`, `v1 0.975`; the
`b475b154` card had 1.087x), CMP 0.887x and SIZ 1.137x. Per crate: syn
0.83x, regex-wasm 0.90x, serde-derive 0.94x, unicode-norm 0.94x. The
worst are num-bigint 1.26x, aho-corasick 1.16x and regex-syntax 1.15x:
these crates have 9 or more CGUs, and their gap is the IR in flight
(item 2).

## Item 1: jemalloc retention

The attribution blamed jemalloc's 10 s `dirty_decay_ms` for most of the
gap on crates with 3-7 CGUs. `PLIRON_JEARENA` already binds the
backend's worker threads to four arenas with decay 0. But each CGU's
`Context` is built by `define` on rustc's main thread, so its buffers
belong to the main thread's arena, and that arena keeps the 10 s decay.
A compile is over before 10 s pass.

Three ways to return those pages (`pliron-cfg/src/jearena.rs`):

- `PLIRON_JEPURGE=1`: `arena.<all>.purge` when a CGU finishes stage B
  (the targeted "purge when a CGU's Context drops").
- `PLIRON_JEPURGE=2`: the same purge, and also when lowering frees the
  CGU's `Context` (`LOWERFREE`).
- `PLIRON_JEDECAY=1`: once codegen starts (`codegen_crate`), set every
  arena's dirty and muzzy decay to `PLIRON_JEDECAY_MS` (default 0), and
  set the default for arenas created later.

RSS in MiB (5 runs):

| crate | P | purge 1 | purge 2 | decay 0 | LLVM |
|---|---:|---:|---:|---:|---:|
| kernels | 170 | 167 | 159 | 147 | 147 |
| miniz-oxide | 177 | 174 | 166 | 157 | 157 |
| gimli | 352 | 352 | 348 | 331 | 325 |
| serde-json | 238 | 237 | 235 | 225 | 220 |
| regex-automata | 572 | 567 | 567 | 558 | 527 |

The targeted purge does much less than decay 0. One purge per CGU
returns only what is dirty at that moment. Freed memory accumulates
between purges (other CGUs, rustc's own churn on the main thread), and
the peak falls between two purges. Decay 0 returns pages as they become
free.

All 14 inputs, 3 runs: MEM geomean (memprobe) **1.0887x -> 1.0080x**;
CPU at the minimum run 0.986x of the default; wall time against LLVM
0.849x -> 0.820x. The two runs with the largest change: regex-wasm
274 -> 230 MiB (0.90x LLVM), serde-derive 527 -> 480 MiB.

**CPU cost.** Pages returned to the kernel must be faulted in and zeroed
again when jemalloc reuses them. Minor faults go up about 3% on the big
crates. Paired user+sys CPU, decay 0 against `PLIRON_JEDECAY=0`:

| crate | 8 runs (`cpu8`) | 6 runs (`decay`) | RSS off -> on (MiB) |
|---|---:|---:|---|
| syn | +0.09% | | 523 -> 510 |
| serde-derive | +1.14% | +0.3% | 517 -> 484 |
| regex-automata | +1.34% | +0.4% | 584 -> 564 |
| regex-syntax | +0.48% | +0.8% | 345 -> 331 |
| gimli | -0.48% | -0.6% | 356 -> 338 |
| kernels | -0.67% | +0.4% | 170 -> 147 |

Medians of paired differences. The minimum-CPU run is equal within 1%
(regex-automata 8.39 s vs 8.30 s, serde-derive 8.95 s vs 8.91 s). The
cost therefore lies between 0 and about 1% on crates with 30k+ ops. On
small crates it is noise. Wall time does not move. **Logged as accepted:**
about 8% of the MEM axis for at most about 1% CPU on big crates.

Nonzero decays (6 runs, RSS MiB / paired CPU):

| crate | off | 0 ms | 100 ms | 300 ms | 1000 ms |
|---|---|---|---|---|---|
| serde-derive | 540 | 485 / +0.3% | 522 / -0.5% | 509 / -0.8% | 542 / +0.2% |
| regex-automata | 587 | 573 / +0.4% | 590 / +0.2% | 587 / -0.5% | 588 / -0.4% |
| gimli | 357 | 344 / -0.6% | 358 / -0.2% | 356 / -0.3% | 359 / +1.2% |
| kernels | 170 | 148 / +0.4% | 170 / +0.2% | 171 / -0.1% | 170 / +1.3% |
| regex-syntax | 346 | 332 / +0.8% | 343 / -0.3% | 345 / +0.0% | 347 / -0.1% |

Even at 100 ms, the retention is almost all back. The churn reuses its
own pages within milliseconds, so no decay window returns memory without
the fault cost. Decay 0 stays the default. `PLIRON_JEDECAY=0` turns it
off, and `PLIRON_JEDECAY_MS=<n>` sets another value.

Output: objects are byte-identical with decay on and off
(`harness/heapprof/sameout.py`). jemalloc is found through `dlsym`
(`_rjem_mallctl`). Where rustc is built without that symbol, every knob
in this item has no effect.

### Linux x86-64: a no-op (big-vps, `2afdf225`)

**`PLIRON_JEDECAY` and `PLIRON_JEARENA` do nothing on Linux and never
have.** The two platforms build rustc's jemalloc differently:

- **macOS** uses the `_rjem_` prefix, and `_rjem_mallctl` is exported.
- **Linux** has no prefix: rustc's jemalloc replaces `malloc` itself.
  - It reads `MALLOC_CONF`, not `_RJEM_MALLOC_CONF`.
    `MALLOC_CONF=abort_conf:true,bogus_opt:1 rustc -V` aborts with
    `<jemalloc>: Invalid conf pair`.
  - The rustc executable exports only the libc allocation API: `malloc`,
    `free`, `calloc`, `realloc`, `memalign`, `posix_memalign`,
    `aligned_alloc`, `valloc`, `malloc_usable_size` and the glibc hooks.
  - `mallctl` is in the binary's static symbol table (`nm` shows
    `T mallctl`), but not in its dynamic symbol table (`nm -D`).

So `dlsym` finds neither `_rjem_mallctl` nor `mallctl`, `find_mallctl`
returns `None`, and every jemalloc knob of the backend is skipped.

RSS in MiB, 3 runs. `Pmc` sets `MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0`
for the whole process, as the closest stand-in for what the two knobs
would do if they could reach jemalloc:

| crate | LLVM | P | `PLIRON_JEDECAY=0` | `Pmc` | P / L | `Pmc` / L |
|---|---:|---:|---:|---:|---:|---:|
| kernels | 162.5 | 196.1 | 201.9 | 169.0 | 1.207 | 1.040 |
| miniz-oxide | 165.4 | 213.4 | 204.4 | 175.6 | 1.290 | 1.062 |
| gimli | 322.8 | 360.4 | 353.2 | 337.1 | 1.116 | 1.044 |
| serde-json | 229.8 | 268.4 | 272.1 | 257.8 | 1.168 | 1.122 |
| regex-syntax | 265.7 | 451.5 | 443.8 | 361.2 | 1.699 | 1.359 |
| syn | 416.2 | 594.9 | 600.0 | 496.2 | 1.429 | 1.192 |
| geomean | | | | | **1.305** | **1.131** |

- `P` and `JEDECAY=0` agree within run-to-run noise on every crate
  (the mechanism does not fire).
- Allocator retention explains much of the x64 MEM gap: the x64 card
  reads 1.40-1.46x, macOS 1.15x before this round. On macOS
  `PLIRON_JEARENA` has returned the worker threads' freed pages since
  October; Linux never got that.
- `Pmc` is an upper bound for the CPU cost. It applies decay 0 from the
  start of the process, so rustc's frontend churn is faulted in again
  too: minor faults go up 2-3x (regex-syntax 107k -> 297k). The knobs,
  which act only on codegen, would pay less.
- syn on Linux is above LLVM (1.43x) while it is below LLVM on macOS
  (0.83x). This is not explained here.

**Not fixed in this round. A follow-up for the x64 lane:** resolve
`mallctl` from the executable's own symbol table.
1. `dladdr(dlsym(RTLD_DEFAULT, "malloc"))` names the module that defines
   `malloc` and its load base. Require that module to be the main
   executable.
2. Parse that file's ELF `.symtab`/`.strtab` (`/proc/self/exe`) for
   `mallctl` and `malloc`.
3. Require `base + st_value(malloc)` to equal the `dlsym` result before
   using `base + st_value(mallctl)`.

This is about 60 lines. Every step can only fail closed: no symbol table
(a stripped rustc), or a different module or address, gives `None` as
today. The rows above say it would be worth up to 1.30x -> 1.13x on x64
MEM. `MALLOC_CONF` set by the user does the same today with no code
change, for the whole process.

## Item 2: admission by IR ops instead of CGU count

`PLIRON_CGU_INFLIGHT` (8) limits how many CGUs the main thread hands to
the pool before it waits. `PLIRON_CGU_ACAP` (8) limits how many start
stage A. CGUs differ in size by 10x or more, so the attribution's "50-80
MiB per 100k in-flight ops" suggests a limit on ops:

- `PLIRON_CGU_IOPS=<ops>`: `submit` waits while the CGUs in flight hold
  more than `<ops>` ops (counted at submit, `ir_stats().0`). One CGU is
  always admitted.
- `PLIRON_CGU_AOPS=<ops>`: a stage-A job starts only while the started
  jobs' ops stay under `<ops>`. It is never refused when nothing has
  started, or when its ordinal is one a parked stage-B job waits on
  (the same deadlock floors as `PLIRON_CGU_MEMCAP`).

RSS MiB / wall s (3 runs):

| crate | P | IOPS 150k | IOPS 100k | IOPS 60k | AOPS 60k | INFLIGHT=ACAP=4 |
|---|---|---|---|---|---|---|
| regex-syntax | 328 / 1.09 | 328 / 1.07 | 329 / 1.11 | 308 / 1.18 | 310 / 1.18 | 295 / 1.26 |
| regex-automata | 556 / 3.24 | 533 / 3.28 | 496 / 3.76 | 474 / 4.93 | 542 / 3.16 | 513 / 3.37 |
| syn | 502 / 2.62 | 485 / 2.85 | 432 / 3.46 | 401 / 4.57 | 484 / 3.26 | 452 / 3.20 |
| serde-derive | 498 / 2.51 | 476 / 2.76 | 416 / 3.22 | 389 / 4.60 | 470 / 3.14 | 420 / 3.19 |
| num-bigint | 302 / 0.94 | 303 / 0.94 | 303 / 0.90 | 282 / 0.97 | 295 / 0.98 | 268 / 0.99 |
| gimli, aho-corasick | unchanged within noise ||||||

Every budget that saves memory costs wall time, on the same curve as a
lower `INFLIGHT`. An ops budget is a finer way to choose a point on that
curve, not a way to leave it. No point saves memory at the default's
wall time. The reason is that the in-flight IR is the parallelism itself:
the peak is several CGUs in IR-opt at once, and the work done is the
same. **Opt-in only.** A user on a small machine can set
`PLIRON_CGU_IOPS=150000` for -3..-5% RSS on the big crates at +1..+10%
wall time.

**Determinism.** Admission by ops changes when stage A starts and in what
order the jobs run. Output must not depend on that (`docs/determinism.md`
R3). Emission follows ordinals, and stage B waits on the facts of lower
ordinals. Checked:

- `harness/heapprof/sameout.py` compiled regex-syntax, regex-automata, syn,
  serde-derive and num-bigint under each of these settings and hashed
  every object (the dylib by section contents, since its link metadata
  holds temporary paths):
  - default
  - `IOPS=60000`
  - `AOPS=30000`
  - `IOPS=AOPS=20000`
  - `INFLIGHT=ACAP=1`
  - fully serial (`+PLIRON_PAR=1 PLIRON_FNPOOL_CAP=1`)
  - `JEDECAY=0`

  All objects were byte-identical.
- The `pardet` stanza in `test.sh` has a new leg, `ops1_16`:
  `PLIRON_CGU_IOPS=1 PLIRON_CGU_AOPS=1` (one CGU at a time, the extreme
  case) at `-Ccodegen-units=16` on `tests/xcguhome`. It is compared with
  `par16`. The stanza passes.

## Item 3: IR bytes per op

`PLIRON_MEM_MARK` now prints `ctxlen` lines from
`Context::mem_len_report`: bytes *in use* (length x element size) per
arena and pool, divided by the live op count. The lines come at four
points: submit, before and after `ircompact-postinline`, and publish.

At **submit** (after `define`, before IR-opt; no garbage yet), **238
B/op**:

| container | B/op | element |
|---|---:|---|
| op slot (`RefCell<Operation>` + slotmap version) | 80 | 64 B `Operation` |
| operand pool | 42 | 32 B `Operand<Value>`, about 1.3 per op |
| use links | 32 | 20 B `UseSlot` |
| blocks | 24 | |
| result pool | 22 | 32 B `OpResult`, about 0.7 per op |
| op links | 20 | 20 B `NodeLinks` |
| op kind tag | 10 | |
| attrs | 9 | 8 B pair |

**Before `ircompact-postinline`**, 317-395 B/op. Inlining multiplies the
op count by 1.5-2.4. Clones and erased ops leave orphaned entries: the
operand pool is 80-120 B/op (43 live), the result pool 45-55 (20 live).
**After compaction**, 250 B/op. **At publish**, 264-278 B/op (op links
at about 1.45x the op count: the arena keeps its high-water mark).

So no single field dominates. The `Operation` slot is a third of the
total; operands with their use links are another third. The cheap,
output-neutral fix was the garbage before `ircompact-postinline`.
`PLIRON_INLINE_COMPACT=<pct>` was tried: it called `compact_ir_pools`
inside the inliner's caller loop whenever the operand pool had grown
`pct`% since the last compaction. Results:

- Output byte-identical on 8 crates.
- RSS changes of -6..+2 MiB over 5 runs (regex-syntax 329/331/327,
  regex-automata 561/555/556, syn 506/500/504, num-bigint 303/302/303
  for off/150/120). This is within noise.

The peak is not at the end of the inliner. It is where the most CGUs are
in IR-opt at once (item 2), and the orphaned pool entries are a small
part of the whole. **Dropped, not committed.**

What is left in this item is a longer job: a smaller `Operation` (64 B)
or `Operand` (32 B: value, use-slot index, and the op back-pointer), or
operands stored inline for ops with one or two operands. Each change
touches every pass that reads operands. None of them is cheap enough for
this round.

## Measurement files

These are in the session scratchpad and will not be kept:

- `purge1`, `all14`, `cpu8`, `decay` (item 1)
- `ops2`, `pardet` (item 2)
- `compact1` (item 3)

The summary tables above are the record.
