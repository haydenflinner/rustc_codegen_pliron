# Agent instructions

`rustc_codegen_pliron` is a rustc codegen backend with no LLVM:
rustc MIR → rustc_codegen_ssa → pliron LLVM dialect (+ pliron-IR passes)
→ Cranelift IR (+ CLIF passes) → cranelift-object (native) or waffle
(wasm) → linker.

**Current goal: performance parity with stock rustc+LLVM, native and
wasm, for both the speed of generated code and compile time.** Where we
stand and what to work on next: [`docs/PARITY.md`](docs/PARITY.md).
Read it before picking a task.

## Rules

1. **Iterate with `harness/quick.py`** (tier 1 default, ~2 min, or
   `--tier 0`, seconds when warm): it reads `git diff`, builds, runs only the
   touched crates' unit tests, replays the CLIF corpora (when
   `pliron-clif-opt`, `pliron-cfg` or `vendor/` changed), runs the
   `test.sh` stanzas those paths select, `wasm_smoke`, and the fuzz
   regression seeds plus a rolling window of fresh ones, then prints what
   it skipped and the slow command that completes the proof. Green quick
   is ~90% confidence, not a merge licence.
   **Run `harness/gate.py` before merging to main** (~40 s — the wasm
   sysroot leg is off by default; `--full` or `--only wasm` adds it for
   wasm/wpeep/linker changes. `wasm_smoke`, always on, covers
   emit->link->run in ~1 s; `--install-hook` makes the gate a git
   pre-push hook). main stays green: a red gate is fixed before new work
   lands.
2. **New passes and new transforms land default-off**
   (`env_is("PLIRON_X", "1")`), then flip on in a separate commit once
   the gate and the corpus are clean, by adding the name to
   `DEFAULT_ON` (or a value to `DEFAULT_VALUES`) in `pliron-cfg/src/lib.rs`.
   Every pass keeps a `PLIRON_<PASS>=0` off switch. Knobs are one of
   three classes: **optimization/feature gates** may be switched off;
   **observability knobs** report, count or check (explicit diagnostic
   instrumentation is fine) but are not what makes the default pipeline
   sound; **correctness guards are unconditional** and must not have a
   `PLIRON_X=0` escape hatch. If a bisection probe
   needs the pre-fix unsound behavior, expose it only as exact
   `PLIRON_UNSAFE_<NAME>=1` (`pliron_cfg::unsafe_enabled`), never via
   `DEFAULT_ON`, and keep bulk `PLIRON_*=0` matrices/filter scripts from
   enumerating the `PLIRON_UNSAFE_` prefix. The legacy measurement-only
   probes `PLIRON_MUTX_FOLD*` and `PLIRON_DUPWEB_HACK*` predate the
   namespace; keep them affirmative opt-ins (never default-on) and use
   the `PLIRON_UNSAFE_` form for new probes or guard bypasses. A normal
   `=0` experiment may lose optimization or hide diagnostics, but must
   not manufacture a miscompile.
3. **A miscompile fix ships with a regression test**, and the test must
   fail without the fix (check it). Pass unit tests live next to the
   pass or in `pliron-clif-opt/tests/`; end-to-end ones are `test.sh`
   stanzas.
4. **Keep passes linear** — see "Optimizer complexity rules" below.
   stage2 rustc functions are big enough that one O(n²) loop is minutes.
5. Diagnostics go through `tracing` (`PLIRON_TRACE`), not `eprintln!`.
6. Commit and push completed work freely (personal fork). No
   `Co-Authored-By` trailers. Never leave `rustc-ice-*.txt` in the repo
   (scripts set `RUSTC_ICE=target/ices`).
7. Dated logs and superseded notes go in `docs/history/`, not the repo
   root. Update `docs/PARITY.md` when you move a number.

## Layout

| path | what |
|---|---|
| `src/` | rustc glue (needs `rustc_private`): `lib.rs` (driver; `finish_module` is the serial path), `cgupool.rs` (CGU job pool and the IR pass order: `finish_pre` → `iropt_head` → `iropt_tail` → `finish_b`), `builder.rs`/`intrinsic.rs`/`simd.rs`/`abi.rs`, `asm.rs` (`asm!` wrappers), `lto.rs` (fat LTO as a relocatable link), `wasm.rs` (CLIF→waffle emit, waffle inliner, `wpeep` byte peepholes) with `wpeep_audit.rs`/`wpeep_elide.rs`, `xcgu.rs` (cross-CGU body copies) |
| `pliron-ir-opt/` | pliron-IR passes: inline, sroa, memcpyopt, spec, phisimp, instcombine, constload, guardelim, callgvn, IPO summaries (nowrite/nocapture/nnret/retarg/nounwind/willreturn as `ascent!` Datalog), `State` side tables. Stable Rust. |
| `pliron-clif-lower/` | pliron IR → CLIF (`lower.rs`), parallel per-function lowering; `scalarize.rs` (vector legalization), `eh/` (`.eh_frame`/LSDA, COFF `.pdata`/`.xdata`), `objmerge.rs` (rsasm output spliced into the object), `hot.rs` (`PLIRON_HOT`), `dwarf.rs` |
| `pliron-clif-opt/` | all CLIF passes (the step list and order are `pipeline.rs::DEFAULT`), the differential checker (`diffcheck.rs`), the step and in-process pipeline caches (`stepcache.rs`). Stable Rust, `cargo test -p pliron-clif-opt` needs no rustc. |
| `pliron-clif-check/` | `clif-check`: run/check/time CLIF passes on saved functions, no rustc |
| `pliron-cfg/` | the one-shot `PLIRON_*` env parse (`pass_enabled`, `env_*`, bisect counters, `PLIRON_OPT_FNS`); `DEFAULT_ON`/`DEFAULT_VALUES` are the single list of opt-in knobs that are on by default |
| `vendor/` | patched Cranelift, regalloc2, pliron, rsasm, waffle; changes are marked `PLIRON:` in the source and listed in the crate's `PLIRON_PATCH.md` (`vendor/PLIRON_REV` pins pliron's upstream revision) |
| `harness/` | gate, corpus, live dashboard, bisectors, compile-time and disk tools |
| `bench/` | runtime kernels (benchfmt/benchstat native, `bench/wasm/` node) |
| `tests/` | `test.sh` programs (one dir per stanza) |
| `docs/` | `PARITY.md` (start here), `miscompile-triage.md`, `test-harness.md`, `audit.md` (audited wasm rewrites), `determinism.md`, `pgo.md`, `phi-web.md`, `platforms.md` (Windows/CRT-free, cross targets, self-host), `backend-path.md` (cargo/sccache and the keyed `-Zcodegen-backend` path), `seh-design.md` (real SEH catch, opt-in `PLIRON_SEH=1`), `aarch64-intrinsics.md` (which LLVM intrinsics are inline, stubs, or traps), `lutcorr.md`, `rustc-thorns.md`, `cubecl-burn.md`/`cubecl-burn-host.md`, `performance.md` (narrative history of the perf work), `history/` (dated logs) |

**Target facts.** A pass asks `Target` (`pliron-cfg/src/target.rs`):
architecture family (`is_wasm`/`is_aarch64`/`is_x64`), pointer width
(`ptr_bits`, `ptr_bytes`; the CLIF type is
`pliron_clif_opt::target::ptr_type`), the cost-rule word
(`word_bytes`), `opt_size`, register counts (`int_regs`) and named
facts (`cheap_br_table`, `mulhi64`, `own_isa`, `has_regalloc`,
`amode_scale`). It is built once from rustc's target in `src/target.rs`
and reaches IR passes as `st.target` and CLIF steps as `p.target`
(clif-check and tests: `Target::wasm32()`, `Target::host()`,
`target::of_isa(isa)`). The rule: no literal word sizes, no literal
pointer types, no private `wasm: bool` in a pass. A gate that only
records where something was measured stays `target.is_wasm()` with a
comment saying so; a new fact becomes a field or method when a pass
needs it. Lints: `pliron-clif-opt/tests/no_hardcoded_pointer_type.rs`
(address types and defaulted pointer types) and
`pliron-ir-opt/tests/no_target_literals.rs` (no `ptr32()` or
pointer-width CLIF type in IR passes). Not in `Target`: CPU features
(`Pipe::simd`, `Pipe::cmp64`) and the lowering's ABI (`Pipe::tcfg`, its
own `wasm` flag); `types::PTR32` is the layout's mirror of
`ptr_bits`.

`black_box` is a real optimization barrier: a call to a never-defined
`__pliron_bb*` symbol (opaque to every IR pass) that `lower.rs` turns
into the CLIF `black_box` op. Don't "simplify" it to a pass-through,
and don't let a pass number, hoist or forward it (`cse_key` returns
`None` for it: two executions are two opaque values). Native emits zero
instructions for the op. wasm emits what stock rustc emits there: a
store to a frame slot of its own and a reload (`clif_emit`,
`P::BlackBox`), because a bare identity would let V8 fold through it
and make our wasm benchmarks look better than they are. The reload is
a *volatile* load: the emitter gives it an alignment hint below its
width (`i32.load align=1`), which engines ignore and `wpeep` reads as
"never forward to or from this access". Until 2026-11-16 wasm used an
alloca and a volatile load in the IR instead, and our own CLIF passes
folded it (`k_fib`, `k_eqbug` and hmget's loop ran with no barrier);
`PLIRON_WASM_BBOP=0` restores that form for comparison.
`tests/wasm/smoke` checks the reload is still in the module.

## Build

Pinned toolchain `nightly-2026-12-19` (`rust-toolchain.toml`; needs
`rustc-dev`, `rust-src`, `llvm-tools-preview`).

- `cargo build` → `target/debug/librustc_codegen_pliron.{dylib,so}`,
  ~3–5 s incremental. Our crates build at O1, deps and vendored
  Cranelift at O3. Measure compile time with the **release** dylib
  (`cargo build --release`); the debug one is ~1.3x slower.
- Inner loop after a pass edit: `harness/dev.py` (`clif`, `corpus`, `rs`,
  `test`, `check`, `bench`, `watch ...`) builds with the `fast` profile
  (`target/fast`, 2-4x quicker to rebuild than `dev`) and prints
  before/after; `PLIRON_PROFILE=fast` points gate/quick/test.sh/run.py at
  the same build. Numbers and details: [`docs/dev-loop.md`](docs/dev-loop.md).
- **Unit tests on save: relax.** `../relax` (sibling checkout; override
  with `RELAX=<path>`) is a from-scratch Rust JIT that compiles and runs
  `pliron-clif-opt` / `clif-check` from source. Prefer it over
  `cargo test` when iterating on a CLIF pass or a shape/`tests/*.rs`
  oracle: after `harness/dev.py relax-build` once,
  `harness/dev.py test [FILTER]` (or `--test NAME`) runs
  `relax test --live` — tests stay loaded, a save recompiles only the
  changed functions and reruns the tests that entered them (~1–3 s vs
  ~35 s for `cargo test -p pliron-clif-opt --lib licm`). Use a filter;
  the first cold run and `target/relax` cache are large. Also
  `harness/dev.py test --test parse_digit_llvm_shape`,
  `harness/dev.py relax ARGS` (`clif-check` under the JIT). Cannot run
  the backend dylib (`rustc_private`) or `pliron-ir-opt` tests (no
  `linkme`/`inventory` sections). `dev.py` sets `RELAX_LAZY_BODIES=0`.
  Full notes: [`docs/dev-loop.md`](docs/dev-loop.md) "Unit tests on
  save: relax".
- One file: `rustc -O -Zcodegen-backend=$PWD/target/debug/librustc_codegen_pliron.dylib file.rs`
- cargo does not track the backend dylib or `PLIRON_*` vars, and neither
  does sccache (`~/.cargo/config.toml` may set it as `rustc-wrapper`): both
  see `-Zcodegen-backend=PATH` as a string. For a cargo build through the
  backend, pass the keyed path:
  `RUSTFLAGS="-Zcodegen-backend=$(harness/backend_path.py [--gc TARGET_DIR] [K=V ...])"`.
  It prints `target/backends/<key>/librustc_codegen_pliron.*`, a private
  copy whose name hashes the dylib's contents and the code-affecting
  `PLIRON_*` environment, so cargo recompiles exactly when either changed
  (no wipe, no `cargo clean -p`) and a rustc wrapper cannot return another
  backend's objects. Rules: run the helper under the same `PLIRON_*` as the
  build (per-build knobs as `K=V` arguments); every path leaves its own
  units in a target dir, `--gc` drops the others; reporting-only knobs
  (`PLIRON_TRACE`, `PLIRON_STATS`, `PLIRON_TIMING`, ..., the `IGNORED` list
  in the script) are not in the key and do not force a rebuild; crates
  compiled under two paths do not link together (E0460). With the raw
  `target/debug/...` path the old rule stands: a fresh `CARGO_TARGET_DIR`
  or `cargo clean -p` after changing the dylib or a knob, and no rustc
  wrapper (the repo's `.cargo/config.toml` turns it off for builds started
  inside the repo; outside it, `RUSTC_WRAPPER=`). Scripts on the keyed
  path, measurements and what sccache keys on:
  [`docs/backend-path.md`](docs/backend-path.md).

## Pick the loop for your task

`harness/parity.py` measures all of it (native + wasm runtime, compile
time, memory, code size, stack frames) in ~20 min and writes
`target/parity/summary.md`.

### Speed of generated code (runtime parity)

- `bench/run.sh [filter]` — native kernels (benchfmt::Suite, vendored
  `benchfmt.rs`): `COUNT` steady-state `-benchtime` epochs per side,
  `benchstat` per-kernel change with Mann-Whitney p-values, `B/op` and
  `allocs/op` via `CountingAlloc`, `-cpuprofile`/`-memprofile` pprof.
  Medians append to `bench/history.tsv` (commit it when a number moves).
  ~8 min for all; `BENCHTIME`/`COUNT` env vars tune it.
- `bench/wasm/run.sh [filter]` — same kernels on wasm32 in node.
  `node bench/wasm/run.mjs LLVM A [B] [filter] --perturb=4|8` judges a
  change that only moves code (ICF, a dropped instruction): V8's wasm
  inlining budget follows the module's small functions (`fib` 6.0 vs
  12.8 ms) and Apple cores care about a loop's address mod 8
  (`parse_only` 243 vs 259 ms), and `--layouts` covers neither; the
  copies append unused functions and shift every loop by 4 bytes
  (`docs/history/2026-11-17-v8-placement.md`).
- `bench/heldout/ab.py PROG SIDE...` — the fast A/B for one held-out
  program. Sides: `llvm`, `llvm-pgo`, `llvm:FLAGS` (ablate LLVM's own
  passes), `pliron`, `NAME:K=V,..`, `pgo`, `pgo-NAME:K=V,..`
  (profiled), `@FLAGS` for extra RUSTFLAGS. Builds are cached per
  side; each side is timed interleaved under `/usr/bin/time -l` and
  reported with retired instructions (repeatable to ~0.3%), cycles and
  IPC — so one run says whether a change removes work or only moves
  it. `--prof` adds inclusive/self per-function cycle deltas. Start
  here for any "is X faster" question on real programs.
- `harness/placement.py heldout PROG|all --cand NAME:K=V,..` and
  `harness/placement.py kernels FILTER|all --cand ...` — is a native
  delta within what code placement alone does? (the native
  `--perturb`). Builds K copies (`--copies`, default 4; 8 for a
  verdict) of the default and of each candidate: copy i sets
  `PLIRON_PLACE_PHASE=P_i` (vendored Cranelift, measurement aid: every
  function starts P_i bytes past a 64-byte line, loop pads and constants
  aligned for that address, the pad ahead of the symbol never runs) and,
  for timing, is relinked under random function order i. Held-out:
  callgrind exact counts per copy (aarch64-linux-musl, docker) with every
  executed instruction classified from its encoding (`nop`, jump,
  conditional branch, call, ret, load, store, other) and charged to its
  ELF symbol, so a delta reads `+23.3k, of which nop -8.6k, load +52.9k`,
  plus macOS cycles. Kernels: ns/op and exact instructions per op
  (`(I(2N) - I(N))/N` under `/usr/bin/time -l`). A phase moves only
  `nop`s (pulldown-cmark ±0.5%, `varint` ±5% per op), so the non-`nop`
  delta is the candidate's real code; timing verdicts call a delta real
  only when each side's median is outside the other's range. Prints the
  load average: on a busy machine (other agents) the cycle ranges are
  mostly noise; `--stat min` helps. The phase pad masks a candidate that
  changes function alignment (both sides start every function at 64n+P):
  `--phases 0,0,0,0` times four random link orders of the real layouts
  instead. Summaries in `target/placement/`.
- `bench/heldout/run.py --pgo` — the profile loop for all eight
  programs, ours and LLVM's, with build-time totals; `tune.py PROG`
  searches the profile knobs for one program. `harness/pgofuzz.py`
  fuzzes the generate/run/use loop. `PLIRON_REMARKS` +
  `harness/layout_score.py` score a profiled build's block layout.
  State of the profile work: `docs/pgo.md`,
  `docs/history/2026-11-12-pgo-baseline.md`.
- `bench/heldout/irdiff.py PROG [--env K=V] [--tag T] [--fn S | --line
  FILE:LINE] [--backend DYLIB]` — exact executed-instruction counts
  (callgrind, aarch64-linux-musl in docker), ours against LLVM's, per
  function and source line; all eight held-out programs run. `--tag`
  gives our side its own build dir so several run at once (delete
  `target/heldout/ir-pliron-<tag>` afterwards: ~0.5 GB each). The
  function table is by innermost inlined function (DWARF), not by ELF
  symbol.
- `bench/popular/run.py [crate..]` / `bench/popular/irdiff.py CRATE
  --iters K --sub` — ten popular crates (ripgrep, rayon, blake3,
  ruzstd, image, arrow, csv, sha2, httparse, tokio), each a pinned driver
  with a deterministic in-memory workload: instructions/cycles per
  iteration against LLVM, and exact counts per function and line
  (`bench/popular/README.md`, results in PARITY "Popular crates").
- `bench/heldout/asmvs.py [--only prog] [--fn F | --line FILE:LINE]` —
  our code next to LLVM's for a held-out program, keyed by source line
  (so inlining differences don't break the pairing) with every
  instruction classified (stack load/store, register copy, extend,
  ...) and weighted by self samples: a class table of what the gap is
  made of, the lines that lose most, and side-by-side listings. `--fn`
  ends with the function's optimization remarks.
- `PLIRON_REMARKS=<prefix>` + `harness/remarks.py <prefix> [--fn F]
  [--callee C]` — one fixed-shape record per decision *not* to
  optimize: each call the inliner kept (reason, cost vs threshold, cap,
  growth) and each loop `loopvec` left scalar. New passes report
  refusals with `pliron_cfg::remark!`.
- **A whole wasm program: `~/code/dsa/pliron-bench/`.** That repo owns
  the `literate-wasm` source (Loro CRDT, the Mimas compiler and
  interpreter, rapier2d) and the bench that compiles it.
  `build.sh {llvm,pliron} NAME` writes `/tmp/dsa-bench/pkg-*`
  (about 5 min; the build loads a keyed private copy of this repo's
  dylib, `PLIRON_ROOT` points here, so the backend can be rebuilt
  meanwhile, and a rerun with the same dylib and knobs compiles
  nothing: `DSA_WIPE=1` forces it; a rustc that earlyoom kills is
  rerun, `pliron-bench/test_retry.sh` checks that),
  `node pliron-bench/bench.mjs --llvm=DIR
  --pliron=DIR [--extra=DIR] [WORKLOAD..]` times the workloads
  interleaved and cross-checks every result (a mismatch is a
  miscompile until shown otherwise: five were, 2026-11-16).
  `prof.sh WORKLOAD` gives per-function self time on both sides,
  `cmpprof.py` joins the two profiles, and `hot.sh SIDE PKG FUNC
  WORKLOAD` attributes V8 ticks to machine instructions of one
  function and names V8 runtime calls (a `memory.copy` is one).
  This repo's own benches (`bench/`, `bench/wasm/`) do not need that
  checkout. Numbers and open gaps:
  `docs/PARITY.md` "Held-out wasm program"; how each bug was bisected
  (crate swap, stage knobs, `PLIRON_STEP_FNS`, per-body `wasm2wat`
  diff): `docs/history/2026-11-16-wasm-night.md`.
- To see why a kernel is slow: `PLIRON_CLIF=<fn substr>` dumps CLIF
  after every step; `rustc --emit obj` + `llvm-objdump -d` (or
  `wasm2wat`) for final code; compare with stock rustc's output for the
  same function. `PLIRON_STATS=1` shows which passes fired.
- `PLIRON_<PASS>=0` and `PLIRON_PIPELINE=a,b,c` change the pipeline with
  no rebuild — try them before editing code.
- The live dashboard's "size movers" panel shows which corpus functions
  your edit made bigger or smaller.
- wasm runtime under V8 — **profile, don't guess from insn counts**
  (static `i32.mul` / size lied on parse_only: 17-mul shared form was
  *slower* under TurboFan than 45-mul rematted arms; `hotw` shows both
  sides `load8_u`-bound with tick ratio ≈ wall time). Loop:
  `harness/v8/variant.sh NAME [PLIRON_X=…]` → `target/v8prof/NAME.wasm`;
  `cpuprof.sh mod k_parse_only iters reps` (per-fn self time);
  `hotw.sh mod k_parse_only parse_only iters reps` (ticks → wasm ops;
  paths may be relative — scripts absolutize);
  `mcode.sh mod k_parse_only parse_only` (TurboFan listing; diff before
  trusting a delta). Score with `node bench/wasm/run.mjs llvm.wasm
  a.wasm [b.wasm] --layouts=3`. Wasm defaults for parse_only ≤1×:
  `WBRIF` on (`=lean` since 2026-12-22, `=all` the full rewrite,
  `PLIRON_WBRIF=0` off) and `SWITCH_GCC` on for wasm
  only (`PLIRON_SWITCH_GCC=0` off, `=1` also on native). Together
  parse_only is **0.99×** LLVM and tokenize **−17%** (geomean
  0.921). The parse win is a 2-case `byte < '+'` split.
  `PLIRON_SWITCH_GCC_MAX` (default 2, `=0` no cap) keeps that
  and leaves the 4-case `c >> 8` bucket switch in
  `IsWhitespace::next_match` alone — clustering it stores the
  searcher cursor on every byte (tokenize ~+3%). Native
  `SWITCH_GCC` stays opt-in.
  `divconst` before the egraph on wasm is what narrowed `i % 5`.
  `PLIRON_WASM_BRI_NEST=1` and that plus `PLIRON_EGRAPH_IMULCAP=1`
  were slower (parse ~1.23× and ~1.28×).
  Details: `harness/v8/README.md`; what was already tried:
  `docs/history/2026-10-21-wasm-experiments.md`.

### Compile time

- `harness/ctime.py` — stock vs pliron (release dylib) on the bench
  kernels (native and wasm), regex-syntax (native and wasm) and syn;
  median of 3, ratios, plus peak RSS and machine-code bytes. These are
  the card's CMP, MEM and SIZ inputs.
- `clif-check bench target/corpus/std [reps]` — the CLIF pipeline alone
  over ~15k real functions, per-step time table, no rustc. The fastest
  loop for pass compile-time work; the live dashboard shows the same
  per-step times against a baseline on every save.
- `harness/headstart.py record --heldout PROG [--pliron]` (or `-- cargo
  build ...`) — a cargo build's schedule: per rustc, when interfaces
  were checked, metadata written, code generated; the critical path;
  and the same build replayed under early-metadata pipelining
  (`docs/headstart.md`, a prediction).
- `PLIRON_TIMING=1` — per-CGU per-step wall time for one real compile.
  `-Zself-profile` records `pliron_*` activities next to rustc's.
- `harness/prof.py -- rustc ...` (or `-p PID`, `-a FILE`) — wraps
  `/usr/bin/sample` and prints self-time buckets + per-thread
  busy/idle. Use this *first* for "where does the time go" before
  adding instrumentation; it needs no rebuild and symbolizes through
  dSYM. If `sample` hangs (it can wedge system-wide), use
  `samply record --save-only --unstable-presymbolicate -o p.json.gz --
  rustc ...` and `harness/sprof.py p.json.gz [--under FN]`.
- Compile **memory**: `harness/heapprof/` (README there).
  - `memprobe.py` gives peak RSS of `ctime.py` inputs under env variants:
    stock or pliron, `--emit=metadata` floor, `_RJEM_MALLOC_CONF`
    allocator splits.
  - `libhprof.dylib` + `hpsym.py` is a sampled heap profile at the peak,
    by subsystem; rustc's jemalloc has no stats to read.
  - `sameout.py` checks that a scheduling or allocator knob leaves the
    outputs byte-identical.
  - On normal-sized crates the gap is in-flight CGU IR plus jemalloc
    retention; there is no fixed floor
    (`docs/history/2026-12-21-compile-mem-attrib.md`). The retention has
    been returned since `PLIRON_JEDECAY`. The in-flight IR is the
    parallelism itself: an op budget only moves along the RSS/wall
    curve that `PLIRON_CGU_INFLIGHT` gives
    (`docs/history/2026-12-21-compile-mem-fix.md`).
- Known structure of the gap (details in PARITY.md): per-instruction
  cost of our passes on giant functions and IR-opt dominate, not
  Cranelift's own codegen. CGUs run IR-opt and lowering in parallel on
  the `src/cgupool.rs` job pool; the MIR → pliron front half is still
  serial on the main thread.

### Correctness

- **Triage order for a miscompile**: [`docs/miscompile-triage.md`](docs/miscompile-triage.md)
  — set up the oracle, then `PLIRON_DIFFCHECK=step` first, then
  `harness/fnbisect.py` (which function), then corpus replay (fast but
  lossy: a clean replay clears nothing), then `PLIRON_PIPELINE` prefix /
  `PLIRON_OPT_BISECT` bisects (rebuild per probe), then
  `PLIRON_TRACE=pliron::<step>` inside the named step.
- **Corpus**: `harness/corpus.sh smoke|std|cargo DIR` records every
  function's pre-pipeline CLIF + facts into `target/corpus/<set>`.
  `clif-check report target/corpus/std out.json --check` runs the whole
  pipeline + an interpreter diff on every function in parallel (~7 s
  for std). Re-record after lowering or IR-opt changes.
  `PLIRON_VERIFY=full` adds the verifier after every step (a failing
  step is a `panic` row naming it; the gate and quick set it), `--every
  N` replays a sample. `harness/corpus.sh clcg` records our vendored
  cranelift-codegen and its dependencies (~38k functions, ~1.5 min):
  compiling our own crates found bugs std does not show. The gate
  replays every 8th function of it (~20 s), `gate.py --full` all of it.
- **Off switches**: `harness/offswitch.py [--corpus DIR] [--every N]
  [--only X,Y] [--resume --out DIR]` runs `clif-check report` once per
  CLIF off switch (`PLIRON_<X>=0`, read from the source: `Gate::Env`
  steps, `pass_enabled` reads, the `FnFlags` categories, `DEFAULT_ON`
  knobs pliron-clif-opt reads; 245 on 2026-11-16) under
  `PLIRON_VERIFY=full` and fails on any row that is not `ok`. A pass
  turned off must not break a later one: `PLIRON_JUMPTHREAD=0` crashed
  loopidiom, `PLIRON_TAILDUP=0` broke slotprom. std every 4th function:
  about 9 min for all switches; `wasm-*` corpora replay as wasm32. IR-pass
  switches are not covered (corpora are recorded after the IR passes).
- **Real crates**: `harness/crates.py [--tier 1|2|3] [--only a,b]
  [--deps stock|pliron]` runs pinned crates' own test suites
  (`--release`) under stock and pliron and reports pliron-only failures,
  crashed test binaries included (tier 2 adds atomics/threads/async
  crates, tier 3 large applications; logs and `report.md` in
  `target/crates/`). The default `--deps stock` builds dependencies with
  stock rustc and sends only the crates' own code through the backend
  (no doc-tests); `--deps pliron` compiles dependencies and doc-tests
  with pliron too. Narrow a failure with a probe script (touch the
  crate's `src/lib.rs`, rerun the failing test) → `harness/fnbisect.py`
  → `PLIRON_OPT_FNS=~fn PLIRON_OPT_BISECT=N` (licm load hoists are
  separate `licm-load` units).
- **Live loop**: `harness/live/live.py` → http://localhost:8765. On
  every save to a pass it rebuilds `clif-check` (`PLIRON_PROFILE=fast`
  by default, ~3 s warm), replays corpora (defaults to `smoke` when
  present; larger sets sampled with `--every 8`), and shows new
  failures (with repro commands), size movers and step times. Full
  std: `--corpus std --every 1`. For pass **unit tests** on save, use
  relax (`harness/dev.py test`, under Build) — faster than cargo, and
  better than this dashboard for a single shape/`#[test]` oracle.
- **Which function?** `harness/fnbisect.py [--names F] -- <cmd>`
  delta-debugs `PLIRON_OPT_FNS` (optimize only selected symbols; stable
  across CGUs, processes, rebuilds). `<cmd>` exits nonzero when broken
  and must recompile. Beware: it accepts *any* failure, so check the
  minimized set reproduces the original symptom. Also, a few
  interprocedural rewrites still touch unselected bodies (`spec` rewrites
  a callee's parameter uses, `retarg` folds call results everywhere,
  `nounwind` turns invokes into calls everywhere), so a selected
  function can be blamed for a change made in an unselected one.
- **Which transform?** `PLIRON_OPT_BISECT=N` allows only the first N
  pass applications (CLIF steps, sroa splits/forwards, constload folds);
  `PLIRON_OPT_BISECT_DEBUG=1 PLIRON_TRACE=pliron::cfg=debug` names each
  unit. The numbering is deterministic: under `PLIRON_OPT_BISECT` the
  backend itself takes the serial paths (no CGU job pool, serial
  lowering; `cgupool::enabled`, `lower.rs`). The step and pipeline caches
  also turn off. `harness/optbisect.py -- <cmd>` automates it when
  `<cmd>`'s stderr is passed through.
- **Is that step wrong?** `PLIRON_DIFFCHECK=1` (`=step` for every step)
  interprets CLIF before/after on random inputs and saves
  `before.clif`/`after.clif` on a mismatch; `clif-check step <step>
  before.clif` replays in a second. wasm32 functions are checked too
  (i32 pointers in the sandbox since 2026-11-16): in the backend it
  follows the target, and `PLIRON_CLIF_WASM=1 clif-check ...` replays a
  corpus recorded from a wasm build (`PLIRON_CORPUS=<dir>` on
  `harness/v8/variant.sh` or the dsa repo's `pliron-bench/build.sh`) the way the wasm
  backend runs the pipeline. The stages after CLIF (waffle, `wpeep`)
  are not covered by it. Reading a report (which step of a corpus
  function, `PLIRON_DIFFCHECK_WATCH=<address>` / `PLIRON_DIFFCHECK_PATH=1`
  to follow a differing byte back, never-written bytes, lifetime markers
  an IR pass left stale, a corpus older than a fix):
  `docs/miscompile-triage.md` "Reading a corpus mismatch".
- **Did an IR pass change behaviour?** `harness/xcorpus.py --off
  PLIRON_<PASS>=0 [--on K=V] [wasm|std|rs FILE|cargo DIR]` records two
  corpora of one build, the pass off and on, and `clif-check xcorpus`
  compares every function by symbol: A against B and A against the CLIF
  pipeline's output for B (stale lifetime markers show only there).
  Functions whose call sets differ (inlining, devirt) are skipped.
  Names `mcrdwrap::build` with `PLIRON_UNSAFE_MEMCPYOPT_RDWRAP=1`; no false
  positive on the wasm kernels + std for `PLIRON_MEMCPYOPT=0`; on the
  full dsa corpus 77 not yet explained (0.3% of pairs compared, mostly
  serde/bincode `Deserialize` instances: compare a memcpyopt change's
  list with the tree's before it). How it works,
  what it cannot see:
  `docs/miscompile-triage.md` "IR passes".
- **wasm-only stages** (after CLIF): the waffle inliner
  (`PLIRON_WASM_INLINE=0`), byte peepholes (`PLIRON_WASM_PEEP=0`,
  `PLIRON_WASM_PEEP_LIMIT=N` peepholes only the first N bodies — bisect
  it; `PLIRON_WASM_PEEP_MOD=<substr>` + `PLIRON_WASM_PEEP_FI=N` target a
  deterministic module-local body instead — the global counter jitters
  under parallel CGUs — and `PLIRON_WASM_TRACE_BODY=N` dumps the body
  after each `wpeep` sub-pass, `PLIRON_WASM_BODYDUMP=<dir>` saves raw
  pre/post bytes), `PLIRON_WASM_DUMP=<substr>` dumps waffle bodies,
  `PLIRON_WASM_STUBLOG=<file>` lists functions that fell back to stubs
  (a function the backend fails on is emitted as a trap: nothing notices
  until it is called), `PLIRON_WASM_STUB_FATAL=1` makes that a panic
  (`tests/wasm/run.sh` and `smoke.sh` set it, so it is in the gate).
  `PLIRON_WASM_MODDUMP=<dir>` writes each module before and after the
  peepholes (`<name>.pre.wasm` / `.post.wasm`): `wasm-objdump -d` both
  and diff one function (`PLIRON_WASM_SFWD_FWLIM=N` / `_FWSKIP=N` pin a
  single forwarded load inside it).
- **Did a wasm peephole change behaviour?** `node
  harness/wasm/peepdiff.mjs <dir>` on a `PLIRON_WASM_MODDUMP=<dir>` dump
  (a new directory per build) calls every function body before and after
  `wpeep` in V8 with the same seeded arguments on the same seeded
  memory and lists the bodies that differ: import calls (callee,
  arguments, visible memory), results, traps, memory at return. A wrong
  body is told from its callers (`ISOLATED`: differs with every other
  body unchanged) and comes with a `--fn N --seed S --trace` replay
  line. Use it before bisecting a wasm-only miscompile, on the dump of
  the failing build: 0.8 ms per function (wasm bench + std 2,643
  functions 1.3 s, dsa 68,555 functions 52 s), no false positive on
  either, optimized or not. With the three wpeep bugs of 2026-11-16 put
  back one at a time it names the function of each report:
  `blake3::portable::compress_in_place`, rapier2d's `symmetric_eigen`
  and dsa's unoptimized `debugsession_compileInfo` shim.
  `tests/wasm/smoke.sh` runs it on the smoke objects plus the three
  shapes (`tests/wasm/smoke/peep.rs`, `peep_raw.rs`), so it is in the
  gate. A clean run is not a proof: `--coverage` says how much code the
  trials ran (40% of blocks on the bench, 27% on dsa) and `--mutate`
  how many one-instruction mutants they detect (67%, 62%); waffle and
  the CLIF pipeline are upstream of both dumps and not checked. Blind
  spots and how to read a report: `harness/wasm/README.md`.
- **wasm static constructors** (`.init_array[.N]` statics: `inventory`,
  `ctor`): `pliron-wasm-ld` calls them from `__wasm_call_ctors` by
  priority. A module that neither calls nor exports that function (a
  cdylib) gets every export wrapped (`<name>.command_export`) so they
  run once before the first export's body; `PLIRON_WASM_CTORWRAP=0`
  (read by the linker) leaves the exports alone. Tests: the `ctors`
  rows of `tests/wasm/smoke.sh`, `tools/pliron-wasm-ld/tests/ctors.rs`.
- **Identical-code folding** (`PLIRON_WASM_ICF=1`, opt-in, read by
  the linker): `pliron-wasm-ld` keeps one body per class of identical
  functions (same type, same bytes, call and `ref.func` targets equal
  by class: partition refinement to a fixpoint, so mutually recursive
  copies fold) and points calls, table entries, exports, `start` and the
  name section at the lowest-index member
  (`tools/pliron-wasm-ld/src/icf.rs`, tests `tests/icf.rs`).
  `PLIRON_WASM_LD_VERBOSE=1` prints the count, bytes and time.
- **Audits** (`docs/audit.md`): `PLIRON_WASM_AUDIT=1|panic` checks
  every wpeep copy-forward round with a Datalog translation validator
  (the code and the rewrite's assumptions as one fact stream) and
  reverts rounds that fail; `tests/wasm/run.sh` and `tests/wasm/smoke.sh`
  set `=panic` (so it is in the gate). Unused-`block`/`loop` elision
  (`PLIRON_WASM_ELIDEBLK`, default on) checks its own assumptions on
  every round, audit flag or not, and reverts on failure (`=panic`
  panics instead). The other wpeep rewrites are not audited.
- `harness/run.py --tier 0|1` — smoke/determinism/UI suites diffed
  against stock rustc, ratcheted in `harness/expectations/`
  (`docs/test-harness.md`). `selfhost/verify.sh` runs rustc's own UI
  suite under a pliron-built stage2 (`docs/platforms.md`).

## Optimizer complexity rules

- Never call a whole-function scan (`layout.blocks()`, `inst_values`) or
  a CFG/domtree rebuild inside a per-inst/per-edge/per-candidate loop.
  "Who uses `v`" is `uses::Uses`; mutation-aware loops keep incremental
  count maps (see `memspec`, `reap_dead`). Analyses come from the
  shared, version-keyed `Analysis` cache in `pipeline.rs`; mutating
  passes call `an.invalidate()`.
- `resolve_aliases`/`value_def` walk alias chains; `compact_aliases`
  runs after mutating steps. Iterating `dfg.values()` or stale pairs
  must use `try_resolve_aliases`/`try_value_def` (chains can end at
  tombstones).
- Every fixpoint has an explicit budget (`MAX_ACC_WALK`, `MAX_OPS`,
  `MAX_REGION_EXTRA`, `seen` sets). A bail leaves code unoptimized,
  never wrong. Converge incrementally with a worklist — never rescan
  the whole function per round.
- N overlapping per-item walks are one walk (one backward cone instead
  of N forward cones; one memoized walk with a shared budget).
- Read `PLIRON_*` config once per pass, not per instruction.

## Knob reference

- `PLIRON_<PASS>=0` — disable a pass (most default on); no rebuild.
  Opt-in knobs that are on by default are listed in `pliron-cfg/src/lib.rs`
  (`DEFAULT_ON`, `DEFAULT_VALUES`); the vendored Cranelift and waffle
  read a few of their own the same way (named in the `DEFAULT_ON` doc
  comment and the `PLIRON_PATCH.md` files).
- `PLIRON_PIPELINE=a,b,c` — explicit CLIF step list (`clif-check steps`).
- `PLIRON_OPT_FNS=lo..hi|~substr|@file` (`!` inverts),
  `PLIRON_OPT_FNS_LOG=<file>` — per-function optimization selection.
- `PLIRON_OPT_BISECT=N`, `PLIRON_OPT_BISECT_DEBUG=1` — transform budget.
- `PLIRON_UNSAFE_*=1` — bisection-only bypasses of correctness guards:
  `PLIRON_UNSAFE_JTSTALE` (jumpthread back-edge staleness),
  `PLIRON_UNSAFE_SM_STALECHECK` (slotmerge stale lifetime markers),
  `PLIRON_UNSAFE_MEMCPYOPT_RDWRAP` (post-copy reader wrap scan),
  `PLIRON_UNSAFE_MEMCPYOPT_DSTMARK` (destination lifetime markers) and
  `PLIRON_UNSAFE_DSE_UNWIND` (treat calls as never unwinding). Never
  default these; never enumerate them in bulk-off sweeps.
- `PLIRON_MEMCPYOPT_PATHWIN=0`, `PLIRON_CONSTCOPY2=0` — off switches
  for the 2026-11-16 dsa round
  (`docs/history/2026-11-16-wasm-night.md`, "dsa, performance"), each
  default on: memcpyopt's writer-to-copy window follows paths instead
  of dominators alone (a function's several `return` sites each
  forward their `store tmp; memcpy(sret, tmp)`), and
  `constload::forward_copies` runs again after phisimp.
  `PLIRON_WASM_SMALLCOPY=0`: off switch, default on again since the
  afternoon: the wasm emitter expands constant copies of at most 16
  bytes instead of emitting `memory.copy`. (The corruption once blamed
  on it was a waffle rematerialization bug, fixed in `5d703d0`.)
- `PLIRON_UNSAFE_MEMCPYOPT_RDWRAP=1` — memcpyopt without the loop-wrap
  scan of post-copy readers (a miscompile, for bisecting only: a temporary
  read again inside a loop that changes the copy's destination;
  `docs/history/2026-11-16-memcpyopt-reader-wrap.md`, stanza
  `mcrdwrap`). `PLIRON_TRACE=pliron::memcpyopt=debug` names the
  function (`fn <symbol>`) ahead of its `fwd:` lines.
- 2026-11-16 afternoon, each opt-in
  (`docs/history/2026-11-16-wasm-night.md`, "Afternoon"):
  `PLIRON_INLINE_ONCE_WASM` (wasm's single-caller inlining mode,
  **default `3` since 2026-11-17**: a callee with a loop goes only into a
  loop-free caller that has taken no such callee, loop-free callees
  always; `=0` the old wasm behaviour, `=2` loop-free callees only, `=1`
  every single-caller callee, which costs tokenize and sieve;
  `PLIRON_INLINE_ONCE` overrides it on every target). It is on together
  with `PLIRON_LICM_GTE_WASM` and `PLIRON_LICM_SLOTPROV_WASM` (default
  on, wasm only; `PLIRON_LICM_GTE=0` / `PLIRON_LICM_SLOTPROV=0` off
  everywhere, `=1` on native too): licm hoists a load that runs on every
  iteration without a dereferenceability proof, and a slot indexed by a
  loop counter stays its own object; without them single-caller
  inlining costs hmget. Kernels geomean 0.931 -> 0.929, hmget +5.7% ->
  +1.9%; dsa 14 like-for-like rows 1.030 -> 0.999, module -1.7 MB
  (`docs/history/2026-11-16-licm-gte.md`),
  `PLIRON_INLINE_RECX=1` (a site cloned out of an inlined body does not
  inline a member of a call-graph cycle its clone chain already
  entered: derived `Clone` of a recursive AST; **on by default for
  wasm** as `PLIRON_INLINE_RECX_WASM`, `PLIRON_INLINE_RECX=0` turns it
  off, test stanza `inlinerecx`),
  `PLIRON_LICM_SLOTPROV=1` (a stack slot indexed by a loop counter is
  still an object of its own for licm's clobber test,
  `pliron-clif-opt/src/slotprov.rs`), `PLIRON_PHISIMP_EARLY=1` (phisimp
  once before instcombine), `PLIRON_MEMCPYOPT_MOVEMARK=1` (a forward
  moves `dst`'s `lifetime.start` ahead of its writers instead of
  dropping `dst`'s markers).
- `PLIRON_WASM_SMALLFN=<insts>` (opt-in, wasm, 2026-11-17, queue item
  4): a function of at most that many CLIF instructions whose loops are
  all search loops (two or more exit edges) skips `looprot`, `looprot2`
  and `punroll` (with its peeling). V8 inlines a wasm callee only up to
  500 body bytes (`--wasm-inlining-max-size`); our `memchr_aligned` was
  1,329 bytes (LLVM 294) and `memcmp` 602 (LLVM 74), with `=120` they are
  340 and 116. A scratch string-search driver goes from 1.33x to 1.14x
  LLVM's time; the kernel module changes in one cold function.
- `PLIRON_VRP_SIGNEDEQ` (default on since 2026-11-17, `=0` off):
  `ranges::decide` also folds an equality whose operands' signed
  intervals are disjoint (dragon's `Ordering` `(a > b) - (a < b)`
  against the -2 niche; native exact counts: blind-sig -0.13%, the other
  seven unchanged). `PLIRON_WASM_MASKELIM`
  starts its fixpoint's operators at 0 bits (loop-carried carries lose
  their `& 255`); `PLIRON_WASM_MASKELIM_OPT=0` restores the old start.
- `PLIRON_IVMERGE` (default on since 2026-11-17, `=0` off; PARITY item 10) — step
  `ivmerge` after `retest`: loop-header params of one integer type in
  lockstep (`q = p + D`, `D` invariant, proven by joint induction over
  linear forms; a `select` the edge decides is its pick) share one
  register. `q`'s `eq`/`ne` end test becomes `p`'s and folds against
  `p`'s own; loads/stores take `p + D`, any other use `p + D` at the
  header top. Taken only when the adds it creates in the loop are at
  most the ones that die (`Target::post_index`: an aarch64 pointer
  stepped by its `[p]` access saves nothing; `Target::neg_mem_offset`:
  no negative wasm offsets). Native `big_cmp` loop 23 -> 15
  instructions, one end test. Exact counts: pulldown-cmark -0.68%,
  rust-compression -0.25%, none worse; wasm kernels geomean 0.889 ->
  0.884 (`parse_only` -5.1% -> -11.3% vs LLVM), module -1.2%; wasm-dsa
  corpus -0.7% instructions. Tests `pliron-clif-opt/tests/ivmerge.rs`.
- `PLIRON_PUNROLL_COUNTED_WASM_FNMIN=<insts>` (opt-in, wasm): the
  `COUNTED_WASM` 4-wide unroll skips functions under that many
  instructions, so small counted-loop callees stay under V8's 500-byte
  inline limit (bignum `add`/`sub` 596/586 -> 439/444 bytes; a
  `Big32x40` subtraction loop 1.61x -> 0.94x LLVM). Loses `sieve` at 100
  (its `vec![x; n]` fill is a small function with a long loop): not for
  default (PARITY queue item 10).
- `PLIRON_A64_CRYPTO` and `PLIRON_A64_TBL` (default on since 2026-12-22,
  `=0` off; aarch64) — the crypto intrinsics (AES, SHA-1, SHA-256,
  SHA-512, PMULL) are `a64_*` CLIF ops, one instruction each, instead of
  calls to `asm.rs` stubs; stdarch's `sha2`/`sha3` target-feature wrappers
  inline into callers with the feature; SHA3 `eor3`/`bcax`/`rax1`/`xar`
  are bitwise IR (were `brk #1`). `TBL`: `tbl1..4`/`tbx1..4` as CLIF
  `swizzle` (the `.v8i8` forms trapped). sha2 5.83x -> 1.51x LLVM
  instructions (cycles 2.45x -> 1.017x), httparse 1.60x -> 1.48x. Stanzas
  `a64crypto`, `a64tbl`. An intrinsic with no lowering and no stub body
  still traps, but the compile warns once per name
  (`PLIRON_INTRINSIC_FATAL=1`: an error; stanza `trapwarn`); what still
  traps: `docs/aarch64-intrinsics.md`. `PLIRON_UNROLL_PATHVAL=1` (opt-in,
  measured mixed): `unroll`'s entry-value walk follows feasible edges and
  evaluates `icmp`/`select`/shifts (sha2's `step_by(16)` round loop
  unrolls, instructions 1.51x -> 1.20x, but cycles +2.8%: spills).
  `docs/history/2026-12-22-a64-crypto.md`.
- `PLIRON_SELKNOWN_IMPL`, `PLIRON_VEC_SHORTUNROLL`, `PLIRON_VEC_XARGS`
  (default on since 2026-12-22, `=0` off each; png filters; x86-64 not
  measured). `IMPL`
  (`edgeknown::selects`, also as step `selknown0` ahead of `mintrip`):
  zip's if-converted `Option` joins give up a chunk's length:
  `select(c, a, K) != K` implies `c`, a select arm that is its block's
  parameter takes the argument of the edges where `c` can hold, decided
  selects are followed through each other and through single-edge
  params, and a header compare `p cc K` every incoming edge decides
  folds (`param_cmps`). `SHORTUNROLL`: loopvec gives a loop whose
  constant trip is below one 64-byte group the largest unroll one trip
  fits instead of staying scalar. `XARGS`: a post-tested loop with a
  constant trip whose counting exit passes args (an inner loop into its
  outer header) has that edge split, so the exit-skip lets the vector
  count take the last group (32 trips were 0 vector groups). Together
  image exact 2.428x -> 2.298x (`filter_internal` 100.2M -> 68.7M);
  held-out exact blind-sig +0.049%, regex -0.068%, the rest flat
  (`PLIRON_SELKNOWN_COND=1`, which `plain` zips need, is blind-sig +9.6%).
  Stanza `pngfilt`;
  `docs/history/2026-12-22-png-filter-vec.md`.
- `PLIRON_VEC_MASKCMP`, `PLIRON_IFCONV_TRI`, `PLIRON_VEC_IABS`,
  `PLIRON_VEC_TRIPLIN` (default on since 2026-12-23, `=0` off each;
  png 0.18's Paeth and
  `sum_buffer`, both pure `u8` work, not mixed-width). `MASKCMP`: in
  loopvec an `icmp eq|ne` of two masks is a mask (Paeth's
  `(a < c) == (c < b)`). `IFCONV_TRI`: ifconv merges a triangle at its
  join when the join is itself a pure forwarder (the walk went through
  it to the loop header, a chained fold `flat_loop` refused), under the
  same `flat_loop` gate (without it brotli's `is_mostly_utf8` ASCII path
  became selects: rust-compression +0.93%). `IABS`: `iabs` is a loopvec
  lane op (`(b as i8).unsigned_abs()`: NEON `abs`, SSSE3 `pabsb`, wasm
  `i8x16.abs`). `TRIPLIN`: loopvec's constant-trip rules (`SHORTUNROLL`,
  `XARGS`) also read `(p + 32) - p` (`loopidiom::ins_eval_lin`). Together
  image exact 2.298x -> 1.961x (`png::filter::filter` +24.6M -> +0.9M
  against LLVM; macOS cycles 2.433x -> 1.632x); held-out exact regex
  -0.071%, html +0.020%, the rest within noise; the other nine popular
  crates unchanged. Stanza `pngfilt`;
  `docs/history/2026-12-23-image-httparse.md`.
- `PLIRON_SLP_ACC` and `PLIRON_A64_FRINTA` (default on since 2026-12-23,
  `=0` off each; image's resize and blur). `SLP_ACC` (`slp.rs`, `run_acc`): loop-header
  params that accumulate one lane each (`t.0 += p[0] * w; .. t.3 += p[3]
  * w`, one op, one block, adjacent operand columns) become one vector
  param; the lanes are read with `extractlane` past the loop, the entry
  edges pass a splat/`vconst`/built vector. Up to four groups a loop, 16 a
  function; a lane read inside the loop (an early break on the sum)
  refuses. Under the knob `cross_block_load_safe` also lets a `notrap`
  load sit between a lane's load and the emission block (a bounds-checked
  pair loads block by block). Lane order is kept, so results are bit for
  bit the scalar ones. `A64_FRINTA` (aarch64): `f32::round`/`f64::round`
  are the CLIF op `a64_frinta`, one `frinta`, not a libm call (which also
  spilled the caller's float registers). image exact 1.842x -> 1.737x
  (`SLP_ACC`) -> 1.623x (both: `horizontal_sample` 141.0M -> 105.0M,
  `filter_symmetric_row/column` +12.1M -> +4.7M, `roundf` 6.0M -> 0);
  held-out exact and the nine other popular crates unchanged, wasm bench
  module byte-identical. Was not an inlining gap: LLVM inlines
  `horizontal_sample` into `resize` but its win is vectorizing the channel
  accumulators. Stanzas `slpacc`, `frinta`;
  `docs/history/2026-12-23-image-resize.md`.
- `PLIRON_SLP_REC` (default on for an aarch64 build since 2026-12-23 as
  `PLIRON_SLP_REC_A64`, `=0` off, `=1` on any target), `PLIRON_LDZEXT`
  (default on since 2026-12-23, `=0` off), `PLIRON_INLINE_EHCATCH`
  (default on for an aarch64 build since 2026-12-23 as
  `PLIRON_INLINE_EHCATCH_A64`, `=0` off, `=1` any target but wasm).
  `SLP_REC` (step `slprec` after `fuse`,
  `pliron-clif-opt/src/slprec.rs`): a loop recurrence whose lanes are
  independent (png's Paeth unfilter: each channel reads the same channel of
  the pixel just written) becomes one vector tree per trip, with the carried
  lanes as one vector header param. That is LLVM's SLP across channels; the
  serial chain stays. 3 to 8 byte lanes, rows read and written in
  power-of-two chunks (RGB `ldr h` + `ins b[2]`). image exact 1.6232x ->
  1.5218x (Paeth +19.4M -> -5.2M against LLVM); the other crates, held-out
  and the corpora do not fire. `INLINE_EHCATCH`: a callee with landing pads
  goes into an invoke whose pad catches (`catch_unwind`'s `do_call`); the
  clone's invokes inherit the catch action (LLVM's landingpad clause
  merging; not on wasm). tokio 1.2418x -> 1.2236x, its 2310 tests pass
  (`crates.py --deps pliron`); held-out and the other popular crates
  unchanged; x86-64 and Windows SEH not measured. `LDZEXT` (vendored
  aarch64): no `uxtb`/`uxth` after a plain `load.i8`/`i16`. Tests
  `pliron-clif-opt/tests/slprec.rs`, stanzas `slprec`, `ehcatch`
  (`#![no_main]`: with `lang_start`'s outer catch a missing flag goes
  unnoticed); `docs/history/2026-12-23-paeth-ehcatch.md`.
- `PLIRON_MEMCMPK_LATE` (default on since 2026-12-23, `=0` off) — step `memcmpk2` after
  `loadfwd2`: `memcmpk` again, for a `memcmp` whose length the late cleanups
  made constant (ruzstd's `mismatch_chunks::<8>` passes `select(c, 8, len)`
  around its chunk loop; after `looprot` it is a header parameter every
  edge passes 8, and `ivrefold` folds it). zstd exact 1.2651x -> 1.1598x;
  held-out and the other nine popular crates unchanged.
  `docs/history/2026-12-23-image-resize.md`.
- `PLIRON_CINC` (vendored aarch64 lowering, default on since 2026-12-23,
  `=0` off) — `x + uextend(icmp a, b)` is `cmp; cinc` (LLVM's form of a
  branchless counter: core's `partition_lomuto_branchless_cyclic`, which
  every `sort_unstable` reaches). The rule tests the compare's *direct*
  uses (`value_direct_use_count`): `value_has_multiple_uses` is
  transitive, so a compare whose `add` fed a loop parameter never matched
  (1 `cinc` in the stanza's object, 20 after); the `uextend` between them
  needs one direct use too. Popular crates exact:
  rayon 1.196x -> 1.139x, arrow 1.348x -> 1.321x, csv 1.102x -> 1.096x,
  the other seven unchanged; held-out within noise. Stanza `cinc`.
  `PLIRON_BUMPHOIST_CURSOR=1` (opt-in, vendored, measured mixed):
  `bump_hoist`'s phase 2 keeps only an `iadd/isub p, k` whose step an edge
  into the header passes (a plain `p - 16` address became the kept value
  and every later `p` was `(p - 16) + 16`): the sort repro's partition
  loop 23 -> 21 instructions, but httparse 1.409x -> 1.428x.
  `PLIRON_NEGNOT` (vendored egraph, default on since 2026-12-23, `=0`
  off): `-(x + 1)` is `~x` (`ptr.sub(i + 1)`): rayon 1.139x -> 1.113x,
  the other crates and the held-out programs unchanged, the wasm bench
  module byte-identical; x86-64 hashbrown -0.38%, the rest within 0.04%.
  `PLIRON_EXITPOST` (vendored compile path, last post-egraph pass; default
  on for an aarch64 build since 2026-12-23, `=0` off, `=1` on any target):
  a header parameter read in an exit
  block that its incremented value `a = p + c` dominates is read as
  `a - c`, so the back edge needs no copy and no split-edge jump (rayon's
  `partition_in_blocks` swap loop 18 -> 14 instructions with both): rayon
  1.139x -> 1.118x, both 1.092x; httparse +0.66%, all of it `b`s over a
  loop-head pad, and placement: under `PLIRON_PLACE_PHASE=36|24|12` it is
  +0.014% each; held-out exact compression -0.32%, blind-sig -0.19%, html
  -0.07%, json -0.02%, the rest flat. x86-64 was mixed (serde_json and
  petgraph +0.13%, flate2 -0.27%), so it stays opt-in there.
  `PLIRON_EXITPOST_DEBUG` names rewritten functions. Test
  `aarch64_exitpost`; `docs/history/2026-12-23-arrow-tokio-sort.md`.
- `PLIRON_REPART_FNPTR`, `PLIRON_LICM_FROZEN_LOOP` (default on since
  2026-12-23, `=0` off each; core's sort partition). `REPART_FNPTR` (`src/repart.rs`
  `direct_call_insts`): a call through a constant function pointer counts
  as a direct call of that function for the repartitioner's cut-edge
  copies. `quicksort::partition` calls `(const { inst_partition::<T,
  F>() })(..)`, so `partition_lomuto_branchless_cyclic` stayed a call in
  every CGU that sorts (LLVM inlines it). Inlined, its pivot key `&v[0]`
  was reloaded every trip: the element swaps store through `v + 16 +
  16k`, which licm's clobber scan cannot tell from `v + 8`.
  `LICM_FROZEN_LOOP`: licm trusts a frozen-operand or scoped-noalias
  record (the inlined callee's `&T` param, `inline::frozen_args`) despite
  writers the scan flags when every loop block carries a region label
  nested in the record's region and the loop writes only through plain
  stores; lowering-time records are unioned, not replaced, when the
  pipeline merges two values (`pipeline.rs` fact transfer), and licm reads
  a record under the alias or single-source param its key became. arrow
  exact 1.3212x -> 1.3107x (the partition loop 19 instructions, as
  LLVM's); rayon's pdqsort already had the pivot in a register
  (unchanged); held-out regex +0.05% (`REPART_FNPTR`: `compile_finish`
  takes `from_iter_in_place`), the rest within noise. Test
  `pliron-clif-opt/tests/licm_frozen_loop.rs`, stanza `sortfnptr`;
  `docs/history/2026-12-23-arrow-tokio-sort.md`.
- `PLIRON_INLINE_CAPSAVE=1` (opt-in, 2026-12-23, measured mixed) — under
  `TWOPASS_NOSAVE` the threshold gives back a site's fold/mem savings only
  where a cap since (`DROPLIM`'s 64 for drop glue, the cold ratio) has not
  already discarded them. Without it drop glue called with a local is
  priced against `(64 - save) * 170 / 320`, down to 12: tokio's
  `ResetGuard` drop (7 lean ops, one call: 27) stays a call. tokio exact
  1.2418x -> 1.2252x, but csv +0.35% (`Row::deserialize`,
  `Reader::read_record`) and held-out regex +0.48%
  (`CompileClass::compile`); the rest unchanged. Not placement: both
  costs are the same to the instruction at place phases 24 and 12. The
  winning and losing drop glue sites have one shape (8 to 11 ops, one
  warm call, cost 27 against t = 23); what differs is whether the site
  knows the variant (next step: gate on `ref_consts` folding the guard).
  `docs/history/2026-12-23-arrow-tokio-sort.md`,
  `docs/history/2026-12-23-paeth-ehcatch.md` §3.
- `PLIRON_UNROLL_EXITS=<n>` (default `8` since 2026-12-23, `=0` off),
  `PLIRON_UNROLL_SYM_NATIVE` (default on since 2026-12-23, `=0` off) —
  `unroll` fully unrolls a constant-trip loop with data
  exits, keeping up to `n` of them (`keep_exit`), as LLVM does; loop
  values read past the loop go through the exit edges (`close_exits`:
  loop-closed parameters on dedicated exits, a value every exit sees as
  one outside value is that value, a use no kept exit reaches takes the
  last trip's). `SYM_NATIVE`: `PLIRON_UNROLL_SYM`'s symbolic cursors
  (`p == end` decided by offsets of one base) on native too, which
  slice-iterator trips need. httparse's `offsetnz` (`clz` over
  `u64::to_ne_bytes().iter().copied().enumerate()`) becomes register
  byte tests: httparse exact 1.495x -> 1.409x (macOS cycles 1.142x ->
  1.105x); held-out exact within 700 instructions each. Stanza `unrollexit`;
  `docs/history/2026-12-23-image-httparse.md`.
- `PLIRON_UNROLL_EXITMERGE` (default on since 2026-12-23, `=0` off),
  `PLIRON_TSTMASK`, `PLIRON_VNOT` (vendored, default on for an aarch64
  build since 2026-12-23, `=0` off, `=1` on any target; httparse). `EXITMERGE` (`unroll::exit_merge`): a loop
  value read where a kept exit reaches but none dominates (the found and
  the exhausted exit of `clz(high)` join in `8 + clz(high)`, which passes
  the iterator's last byte on) goes through a merge parameter: edges under
  kept exit `k` pass `k`'s loop-closed parameter, the last trip's way out
  passes the last trip's value; was `close_exits: v used in B under no
  kept exit`. `TSTMASK` (vendored egraph): `(x >> k) as u8 == 0` is `x &
  (0xff << k) == 0` when the shift and the truncation have no other use
  (aarch64 `and; cbnz` instead of `lsr; tst; b.eq`; on x86-64 only a mask
  that fits an imm32). `VNOT` (vendored egraph): a vector `x ^ all-ones` is
  `~x` and `~(a & b)` is `~a | ~b`, so `vmvnq(vbicq(r, del))` is one
  aarch64 `orn`. httparse exact 1.4187x -> 1.2510x (`EXITMERGE`) ->
  1.2195x (`TSTMASK`) -> **1.1865x** (`VNOT`). `EXITMERGE` and `VNOT`
  change no other popular crate or held-out program and no corpus
  function; `TSTMASK` moves held-out html -0.046%, blind-sig -0.03%, the
  rest within 450 instructions. Tests `pliron-clif-opt/tests/
  unroll_exitmerge.rs`, `tstmask.rs`, `vnot.rs`, stanza `unrollexit`
  (`scan16`); `docs/history/2026-12-23-httparse-exitmerge.md`.
- `PLIRON_NFOLD_EARLY_A64`, `PLIRON_IVPTR_PARAM_A64` (default on for an
  aarch64 build since 2026-12-25, `=0` of `PLIRON_NFOLD_EARLY` /
  `PLIRON_IVPTR_PARAM` off, `=1` on any target) and `PLIRON_BCHECK_NESTONE`
  (default on since then, `=0` off). `nfold0` (below) now folds pointer
  niches only: the discriminant form folded this early decided regex's
  `Utf8Sequences::next` slice checks before `jtr` copied the stores per
  length (+9%). `IVPTR_PARAM`: `ivptr` follows a single-predecessor block
  parameter to its edge argument when it looks for a pointer's base (jtr0
  left blind-sig `mac::long`'s inner base behind one: the +0.19% below).
  `NESTONE`: bcheck does not version a loop nested in another for fewer
  than two checks (core bignum `mul_digits`: a guard per outer trip, +12%
  cycles). image exact 1.0453x -> 1.0259x (macOS cycles 1.178x ->
  1.071x; `resize` + `horizontal_sample` now LLVM's count); held-out html
  -0.157%, regex -0.035%, compression +0.042% (accepted), the rest flat.
  Tests `ivptr_param.rs`, `bcheck_nestone.rs`;
  `docs/history/2026-12-25-image-nfold.md`.
- `PLIRON_INLINE_SMALLSLOT=<bytes>` (default `16` since 2026-12-25, `=0`
  off; a size purchase), `PLIRON_INLINE_SMALLSLOT_LEAF=1` (opt-in) — a
  lean cost walk
  counts no load or store of a non-escaping slot of at most `<bytes>`
  even where the two-pass score keeps slot memory, and no op whose users
  are all such skipped accesses (the `gep`s addressing them). `_LEAF`:
  only in the two-pass walk of a callee with no warm call. fdeflate's
  `write_bits` (its `io::Result` temporaries) lean 202 -> 95. `=16`:
  image exact 1.0259x -> 0.9918x, held-out html -0.80%, json -0.87%,
  blind-sig -0.42%, protobuf +0.27%, ctime SIZ 1.063x -> 1.095x; with
  `_LEAF`: image 1.0148x, protobuf -0.68%, json +0.085%, SIZ 1.078x.
  ripgrep macOS instructions +0.65% at phase 0 is placement: at
  `PLIRON_PLACE_PHASE=36|24|12` it is -0.045% each (Linux exact -1.9%).
  `PLIRON_INLINE_COSTTRACE=<symbol>` with `pliron::inline_cost=debug`
  lists the ops a walk counts. `docs/history/2026-12-25-image-nfold.md`.
- `PLIRON_REJOIN_MULTI`, `PLIRON_TZCMP`, `PLIRON_EDGESINK_NOBACK`,
  `PLIRON_TOPPAGE_LATE` (default on since 2026-12-25, `REJOIN_MULTI`
  plainly, the other three for an aarch64 build as `_A64`; png's encoder
  `filter_internal`, four `chunks_exact(32)` zips). `REJOIN_MULTI`
  (inside `nfold0`, so aarch64 by default): `split_rejoin_tests` also
  splits a zip's `Option` join whose re-test reads the end test negated
  (`brif (c == 0)`) and whose successor has other predecessors (every
  `None` goes to one remainder block), when nothing past the join reads
  its values under that successor. `TZCMP` (step `tzcmp` after `ivmerge`,
  `pliron-clif-opt/src/tzcmp.rs`): an unsigned compare with a constant
  whose operand has `t` known trailing zero bits (a fixpoint through
  block parameters) is a zero test when no multiple of `2^t` lies between
  (`len >= 32` with `len & 31 == 0`: `len != 0`). `EDGESINK_NOBACK`:
  `edgesink` leaves a back edge's computation in its latch (the cursor
  steps: a sunk copy is a block on the back edge). `TOPPAGE_LATE` (step
  `toppage2`, not wasm): `fold_top_page_tests` again late, also reading
  `(p + k) == K` (the out cursor's `p + 32 == 0` after its stores). The
  last three read `PLIRON_X=1` (any target), `PLIRON_X_A64=1` (aarch64)
  and `PLIRON_X=0` (off). The filter repro 363M -> 262M instructions (LLVM
  225M), cycles 56M -> 40M (36M); image exact 0.9918x -> 0.9801x
  (`filter_internal` 8.12M -> 5.67M, LLVM 4.69M), macOS cycles 1.044x ->
  1.034x; held-out within 0.002%; std corpus weighted -1.2% (core bignum).
  `split_rejoin_tests` now leaves a join whose test, body or arm jump
  reads another split join's value for the next round (unconditional: the
  copy kept the deleted value; regalloc2's `build_home_live` under
  `REJOIN_MULTI`). Tests `nfold0.rs`, `tzcmp.rs`, stanza `pngzip`;
  `docs/history/2026-12-25-png-filter-zip.md`.
- `PLIRON_BITCAST_CHAIN`, `PLIRON_A64_PMULL_LANE` (vendored),
  `PLIRON_UNROLL_SYMSEL`, `PLIRON_UNROLL_LOOPS=<n>` (2026-12-25; crc32fast's
  `calculate_pmull`; default on since then: the first two plainly, `=0` off
  each, the unroll ones for an aarch64 build as `PLIRON_UNROLL_SYMSEL_A64`,
  `PLIRON_UNROLL_GUARD_A64` and `PLIRON_UNROLL_LOOPS_A64=32`;
  `PLIRON_UNROLL_SYMSEL=0`, `PLIRON_UNROLL_GUARD=0`, `PLIRON_UNROLL_LOOPS=8`
  off on every target). `BITCAST_CHAIN` (`clifpeep`): a chain of
  little-endian bitcasts reads its first operand (`vreinterpretq_u64_p128`
  of a `vmull_p64` result: `i64x2 -> i8x16 -> i128 -> i64x2` went through a
  general register pair). `A64_PMULL_LANE`: `vmull_p64` of lane 0 takes the
  vector itself, of both lanes 1 is one `pmull2` (new
  `VecCryptoOp::Pmull2_64`); the fold step is `pmull; pmull2; eor; eor` as
  LLVM's, was 13 instructions. `UNROLL_SYMSEL`: `unroll`'s symbolic cursor
  goes through a `select` the trip decides (a zip's `Option` join).
  `UNROLL_LOOPS`: the early round's loop budget (8). The 16-stream loop
  (4 KiB and up) unrolls only with those two and `PLIRON_UNROLL_GUARD` (its
  `a[..16]` check). All five: `calculate_pmull` 1,286k -> 299k (LLVM
  298k), image exact 0.9801x -> 0.9760x; held-out within 0.004% (blind-sig
  -0.14%, allocator), the other popular crates unchanged; the first two
  change no std or clcg corpus function, `GUARD` unrolls core's integer
  `Display` digit loops (std static +0.4%, weighted -0.04%). Tests `bitcast_chain.rs`,
  `unroll_symsel.rs`, stanza `pmulllane`;
  `docs/history/2026-12-25-crc32-pmull.md`.
- `PLIRON_LOADPRE_EXT=1|2` (2026-12-25; fdeflate's `write_bits`; `1` by
  default since then, `=0` off, `=2` opt-in)
  — loadfwd's load PRE also answers an extending load (`uloadN`/`sloadN`)
  from the narrow value it tracks for the location, as an extension of it.
  `self.nbits` (a `u8` field) is read as `load.i8` for `self.nbits += n`
  and as `uload8.i64` for `bits << self.nbits`: PRE gave the first a
  loop-header parameter and left the second a load every trip. `=1` takes
  hits only (a value known at the load); `=2` also places a parameter by
  edge PRE (measured mixed: the narrow parameter is not known
  zero-extended, and each compare the egraph narrows extends it again).
  `=1`: image exact 0.9760x -> 0.9735x (`write_data` -0.75M, `write_run`
  +0.16M: one more callee-saved register), macOS cycles 1.0226x ->
  1.0201x; held-out blake3 -0.068%, the rest within 0.03%; std 9
  functions, all better weighted; the other popular crates flat. `=2`: image
  0.9712x (`read_compressed` -0.53M more) but compression +0.15%, json
  +0.03%. Tests `loadpre_ext.rs`, `loadpre_ext_edge.rs`;
  `docs/history/2026-12-25-fdeflate-nbits.md`.
- `PLIRON_RECASSOC_A64`, `PLIRON_A64_UABDL` (default on for an aarch64
  build since 2026-12-25; `PLIRON_RECASSOC=0` / `PLIRON_A64_UABDL=0` off,
  `PLIRON_RECASSOC=1` on any target; png's Paeth unfilter; a pair) —
  step `recassoc` after `slprec` (`pliron-clif-opt/src/recassoc.rs`): in a
  loop of one block, or a header and a latch only it enters, that carries a
  vector around its back edge, add/sub trees mixing the carried value with
  this trip's values take the carried value last (`(a - c) + (b - c)` is
  `a + ((b - c) - c)`). `UABDL` (vendored aarch64 lowering): `|uwiden x -
  uwiden y|` is one `uabdl`/`uabdl2`. The loop reads the pixel it just
  wrote, so it is latency-bound: its carried chain was 8 dependent vector
  ops (LLVM 7), and is 6 with both knobs (`uaddw; abs; cmgt; uzp1; bsl;
  add`). Alone, `RECASSOC` keeps `a - c` for its `iabs` and adds an op.
  Repro: 78.9M -> 61.4M cycles (LLVM 68.4M). image: exact 0.9735x ->
  0.9716x; macOS cycles 1.0330x -> 0.9764x, wall 1.0352x -> 0.9922x.
  Held-out exact and the other popular crates unchanged; no std or clcg
  corpus function changes. Tests: `recassoc.rs`, stanza `slprec`;
  `docs/history/2026-12-25-paeth-chain.md`.
- `PLIRON_X64_SSE2SHUF` (vendored x64 lowering and loopvec, default on
  since 2026-12-25, `=0` off; x86-64 without SSSE3, the baseline) — a byte
  lane reverse is LLVM's SSE2 sequence (unpack with zero, `pshufd 0x4e;
  pshuflw 0x1b; pshufhw 0x1b` per half, `packuswb`), a word reverse the
  word shuffles alone, any other one-source shuffle one software `pshufb`
  call (was two and a `por`; the helper clobbers every vector register),
  and loopvec does not unroll a loop with a descending byte or word stream
  there. num-bigint .text 220,563 -> 208,636 B; 8-app exact instructions
  syn -0.05%, flate2 -0.02%, the rest equal. Test
  `pliron-clif-opt/tests/x64_sse2shuf.rs`;
  `docs/history/2026-12-25-x64-num-bigint.md`.
- `PLIRON_X64_CONSTRO` (default on since 2026-12-25, `=0` off; x86-64 ELF
  only, read in `src/lib.rs`; vendored `MachBuffer`, cranelift-object) — a function's
  constants (vector masks, float literals) go to one `.rodata` pool per
  object instead of an island after the function's code: the RIP-relative
  use is an `R_X86_64_PC32` relocation, not a label, and equal constants
  of one object share an entry (`ObjectModule::pliron_const_relocs`). Not a
  `SHF_MERGE` `.rodata.cst*` section (`object` 0.40 writes no entry size),
  so constants are shared per CGU, not across them. No instruction changes
  (a `disp32` either way). MERGEFN's key reads the pool (two bodies that
  differ only in a constant have equal code bytes). ctime x86-64 `.text`
  -39.2 KB over the 12 native inputs (SIZ 1.110x -> 1.094x; num-bigint
  186,035 -> 181,794 B, its `.rodata` +1,096 B); 8-app and appbench-ext
  checksums equal, exact instructions equal (hashbrown/petgraph run to run).
  aarch64 keeps islands (`ldr q, literal` is one instruction). Test
  `lower::tests::merge_key_reads_rodata_constants` (x86-64 host);
  `docs/history/2026-12-25-x64-num-bigint.md` §10.
- `PLIRON_INLINE_SLOTFLOW` (default on since 2026-12-25, `=0` off, `=2` the
  meet of visited edges only) — the
  inliner's specialized cost walk carried its slot memory (`specmem`
  store-to-load forwarding) in layout order, so a join read whatever the
  arm laid out last had stored: num-bigint's `Mul::mul for &BigUint`
  (1,000 ops, 21 warm calls) scored 21 and was inlined into every `pow`,
  `drop_glue::<RawVec<u8>>` scored 16 (its `dealloc` taken for dead). `=1`:
  a block starts from the meet of its incoming edges' states, or nothing
  while one is unvisited; `=2`: the meet of the edges visited so far.
  x86-64 num-bigint .text -10.6% (SIZ 1.588x -> 1.340x with SSE2SHUF),
  aarch64 syn -7.5%, regex-syntax -4.5%; exact instructions trade (`=1`:
  x64 syn -3.5%, hashbrown -3.1%, protobuf -0.40%, but html +0.53%,
  compression +0.45%, x64 toml +0.90%, serde +0.57%): thresholds were
  tuned with the bug in place. Flipped on the full surface (50 workloads,
  exact instructions, geomean -0.075%; §5). Test
  `pliron-ir-opt/tests/inline_slotflow.rs`;
  `docs/history/2026-12-25-x64-num-bigint.md` §3.
- `PLIRON_EHRESUME=1` (opt-in, 2026-12-25; closed as a measured negative;
  not wasm) — step `ehresume` after `scopedfwd`: an inlined callee's
  `resume` (`try_call _Unwind_Resume(e)` whose only handler is the site's
  cleanup pad) is a jump to the pad. The deleted calls never run, so it
  saves no instruction. Making the pad a normal-flow join re-splits
  loop-carried values: x64 syn_parse +0.148% (`token_stream`,
  `TokenBuffer::recursive_new`: +2.1M register moves), toml +0.089%,
  nothing faster. Its only win is size: 8-app `.text` -0.26%, num-bigint
  `_Unwind_Resume` references 206 -> 105. Candidate predicate, unmeasured:
  skip pads that are exception successors of in-loop invokes. Tests
  `pliron-clif-opt/tests/ehresume.rs`, stanza `ehresume`;
  `docs/history/2026-12-25-x64-num-bigint.md` §12.
- `PLIRON_A64_NARROWADD`, `PLIRON_EDITPAIR_SORT` (vendored, aarch64,
  default on since 2026-12-25, `=0` off each; fdeflate's literal decode, a
  pair) — `NARROWADD` (lowering, `iadd_narrow_src`/`isub_narrow_src`): an
  `i8`/`i16` add or sub with an `ireduce` operand of an `i32`/`i64` adds the
  wide registers instead of the `uxtb`s the `ireduce` rule makes (low bits
  depend only on low bits; no add counts as clean). fdeflate's three
  dependent table lookups `t[(bits >> (n + e as u8)) & 4095]` were `ldr;
  uxtb; uxtb; add; lsr; and; ldr` each, LLVM's `ldr; add; lsr; and; ldr`.
  `EDITPAIR_SORT` (emission, `pliron_epsort_runs`, ahead of EMITCSE, whose
  `mirror_dead` holds item positions): a run of consecutive spills to
  distinct slots or reloads into distinct registers is sorted by slot, so
  `EDITPAIR` pairs adjacent slots (a call's spill group: 11 stores 8 -> 6
  instructions). Alone `NARROWADD` cost zstd +0.09% (a spill group's order
  moved). Both: fdeflate repro cycles 977M -> 884M (LLVM 890M), image exact
  0.9716x -> 0.9684x (`read_compressed` 20.29M -> 19.54M), zstd -0.17%,
  held-out within 0.012%, std corpus -72 and clcg -707 static
  instructions (the sort alone: no corpus function worse). Tests
  `aarch64_narrowadd.rs`, `editpair_sort.rs`;
  `docs/history/2026-12-25-fdeflate-narrowadd.md`.
- `PLIRON_LOOPROT_XPRED`, `PLIRON_LOOPROT_SUCCSINK`, `PLIRON_JOINCMP_LATE`,
  `PLIRON_COLDREMAT` (default on for an aarch64 build since 2026-12-25 as
  `_A64`, `PLIRON_X=1` any target, `=0` off each; image's tap loops).
  `XPRED` (`looprot::rotate`): a header whose exit is also entered from
  inside the other successor's region (`take(n)` over a slice iterator,
  after `jtr0`: `n == 0 -> E`, `p == end -> E`) rotates; the cross edge
  passes that region's copy of what `E` reads (was `bail multipred`).
  `SUCCSINK` (`sink_to_succ`): before that, pure header work used only
  under the successor that leads into `E` moves there (single latch,
  nothing the latch passes back), else it becomes a carried parameter
  (`s = i << 2`: `rangechk` lost its fused check). `JOINCMP_LATE` (step
  `joincmp2` after `cmpcancel`): `joincmp` where a strict order on the edge
  (`i <u n`) also decides `i == n` (the rotated loop's inner guard:
  pulldown's `escape_html_scalar` paid a `cmp; b.eq` per escape).
  `COLDREMAT` (step `coldremat` ahead of `panicstub`): a cold block's
  operand `x << K` (or another cheap op of a constant) defined in hot code
  is rebuilt in the cold block when every hot use takes a shifted operand,
  so the hot shift dies (the panic's start index: an `lsl` per tap in
  `horizontal_sample`/`vertical_sample`). image exact 0.9684x -> 0.9420x,
  macOS cycles 0.9850x -> 0.9736x; held-out compression -0.37%, pulldown
  -0.12%, blind-sig -0.09%, html +0.10% (a cross edge's copies, a FASTCC
  ripple); popular rayon -0.22%, httparse +0.37% after placement (store
  pairing in `parse_headers_iter_uninit`), zstd +0.09%: accepted.
  `clif-check` replays `bytescan` with `CLIF_CHECK_TABLES=<index>:<bytes>`
  (a corpus does not record constant tables). Tests `looprot_xpred.rs`,
  `coldremat.rs`, `joincmp.rs`; `docs/history/2026-12-25-symrow-rotation.md`.
- `PLIRON_A64_FLAGDUP`, `PLIRON_A64_NEGSHL` (vendored, aarch64, default on
  since 2026-12-25, `=0` off each; driftsort's `bidirectional_merge`,
  arrow's small sort).
  `FLAGDUP`: aarch64's `flag_kind`, so the emit-time FLAGDUP elision (a
  compare whose flags are still live: same form, operands not redefined,
  only flag-free instructions between) runs there too; it was x64-only. A
  `cset` and a `csel` on one `icmp` were a `cmp` each: the merge step ran
  six compares where LLVM runs two. `NEGSHL` (lowering): `x + (-y << k)` is
  `sub x, y, lsl k` (`p.wrapping_sub(b as usize)`: `cset; neg; add lsl #4`);
  as an egraph rule it changed if-conversion (rayon +0.09%). `FLAGDUP`
  alone: arrow exact 1.3081x -> 1.3031x, html -0.073%, regex -0.04%, csv
  -0.04%, nothing worse anywhere (std 215 and clcg 1,355 corpus functions,
  every one smaller: a pure deletion). `NEGSHL` alone: arrow -0.38M, the
  rest flat (blind-sig montgomery noise: its code is byte-identical).
  `PLIRON_FLAGX=1` on top (cross-block, not reviewed for aarch64): std
  -212 more. Both: arrow 1.3081x -> 1.3003x (the merge loop 29 -> 23
  instructions, LLVM's), held-out html -0.073%, blind-sig -0.17%, regex
  -0.04%, the rest better or equal. Tests `aarch64_flagdup.rs`,
  `aarch64_negshl.rs`;
  `docs/history/2026-12-25-arrow-flagdup.md`.
- `PLIRON_UNDEFMEMSET` (default on since 2026-12-25, `=0` off;
  `src/builder.rs`) — a
  non-volatile memset whose fill byte is `undef` emits nothing (rustc writes
  `[MaybeUninit::uninit(); N]` that way; LLVM deletes the store). tokio's
  `WakeList::new()` zeroed 512 bytes on every `add_permits_locked`: tokio
  exact 1.2179x -> 1.1962x; the other popular crates and held-out programs
  within 5k, checksums equal. `=0` restores the fill (sound too). Stanza
  `undefmemset`; `docs/history/2026-12-25-tokio-undefmemset.md`.
- `PLIRON_PARTINLINE_SLOT` (default on since 2026-12-25, `=0` off;
  `partinline.rs` `guard_of_multi`) — a drop glue guard may keep values in the callee's
  own allocas: a store of a known value records it, a load of that slot
  and type reads it, and any other use of the alloca refuses the guard. A
  slice's drop glue keeps its loop counter that way before sroa, so its
  `len == 0` test was not a guard. tokio's `drop_glue::<[Waker]>` (225,602
  calls from `add_permits_locked`, all with empty slices): tokio exact
  1.1962x -> 1.1847x; the other popular crates are equal to the
  instruction; held-out regex -17.9k, blind-sig +0.22% (placement: its
  hot functions are byte-identical). Stanza `partslot`;
  `docs/history/2026-12-25-tokio-undefmemset.md` §5.
- `PLIRON_PARTINLINE_SLOTGEP` (default on since 2026-12-25, `=0` off; with
  `PLIRON_PARTINLINE_SLOT`) — the slot rule keys a constant-offset `gep` of
  the glue's own alloca as a slot too ((alloca, byte offset); a store drops
  every entry of its alloca that it overlaps). tokio's
  `drop_glue::<RestoreOnPending>` copies its two-byte `Budget` out of the
  `Cell` into a temporary before sroa (`store tag, t; store v, gep t, 1;
  load t`), so its `is_unconstrained` test was not a guard (`rule 7`; the
  trace now names the op): 451k calls, every one returning at once. tokio
  exact 1.0989x -> 1.0896x; the other seven popular crates equal to the
  instruction, held-out within 20k (blind-sig -19k). Stanza `partslotgep`;
  `docs/history/2026-12-25-tokio-undefmemset.md` §18.
- `PLIRON_INLINE_LEAN_TP=1|2|3` (2026-12-25; default `3` for an aarch64
  build since then as `PLIRON_INLINE_LEAN_TP_A64`, `PLIRON_INLINE_LEAN_TP=0`
  off; `=1` measured mixed) — the
  lean wrapper test (`PLIRON_INLINE_LEAN`) also runs where the raw score
  passed and the two-pass rescore (`TWOPASS_MODE=2`) refused: the waiver
  ran only where the raw score failed, so tokio's `Result::unwrap_or`
  dropping its unused `Poll<RestoreOnPending>` default (8 lean ops, one
  call, 28 against 23) kept the call. `=1`: tokio exact 1.0896x -> 1.0809x
  (-2.39M, 91 drop glue sites), the other seven popular crates equal; but
  held-out regex +0.30% (`drop_glue::<[Inst]>`), pulldown +0.19%
  (`scan_containers` no longer fits `parse_block`'s growth budget), html
  -0.15%, blind-sig -0.12%. `=2`: only sites passing constants by reference
  (`ref_consts_in`): nothing on tokio. `=3`: only where the site's first
  argument is a caller slot of at most 16 bytes (the inline is what lets
  sroa split it): tokio the same -2.39M, the other popular crates equal,
  held-out within 27k (blind-sig +26.5k, its build noise).
  `PLIRON_TRACE=pliron::inline=debug` prints `lean_tp` lines. Stanza
  `leantp`; `docs/history/2026-12-25-tokio-undefmemset.md` §19.
- `PLIRON_A64_TLSOUT` (default on since 2026-12-25, `=0` off; vendored
  aarch64, `ElfTlsGetAddrOut`) — the ELF TLSDESC sequence adds the thread pointer
  into a free register, not x0 (a TLS address live past a call took a
  `mov x20, x0`). tokio exact 1.1889x -> 1.1860x; the other popular crates
  and held-out flat. Test `aarch64_tlsout.rs`;
  `docs/history/2026-12-25-tokio-undefmemset.md` §8.
- `PLIRON_A64_ISB` (default on since 2026-12-25, `=0` off; aarch64, vendored op `a64_isb`)
  — `core::hint::spin_loop` (`llvm.aarch64.isb`) is one inline `isb`
  instead of a call to its asm stub, so a function that spins can be a
  leaf. tokio exact 1.1741x -> 1.1737x (`list::Rx::pop` keeps another call,
  so it is still a non-leaf); the other popular crates are equal and the
  held-out `.text` is byte-identical. Stanza `a64isb`;
  `docs/history/2026-12-25-tokio-undefmemset.md` §14.
- `PLIRON_A64_ATOMFREE` (default on since 2026-12-25, `=0` off; vendored
  aarch64) — the
  LL/SC atomic loops (`AtomicRMWLoop`/`AtomicCASLoop`: every atomic RMW
  and compare-exchange without LSE, so aarch64 Linux by default) take
  allocated registers instead of upstream's fixed callee-saved x24-x28.
  A leaf with one `fetch_sub` saved five registers and built a frame
  (tokio's `DropRef` drop: 20 instructions, 9 now). tokio exact 1.1737x ->
  1.1113x (-17.2M: `Rx::pop`, `wake_by_val`, the semaphore and waker
  paths); the other seven popular crates equal; held-out html -72.6k,
  blind-sig -29k, regex -5.1k, the rest within 20 instructions. macOS
  targets have LSE and do not change. Stanza `a64atomfree`;
  `docs/history/2026-12-25-tokio-undefmemset.md` §15.
- `PLIRON_REMAT_SADDR_IDX` (default on for an aarch64 build since
  2026-12-25, `=0` off, `=1` any target; vendored elaborator)
  — a frame address used as an indexed base (`slot + (i << 3)`) is not
  rematerialized into a loop that calls (`PLIRON_REMATCALL`'s exception),
  so the base stays in a register: zstd's `compress_block` histogram
  rebuilt `sp + 0x4080` per byte (`mov; add; add`). zstd exact 1.1245x ->
  1.1207x (-1.12M); the other popular crates equal; held-out compression
  -63.8k, blake3 +6.1k (accepted: two short functions save one more
  callee-saved pair), the rest within noise. x86-64 not measured (a
  rematerialized base folds there: `[rsp + i*8 + off]`). Test
  `aarch64_remat_saddr_idx.rs`; `docs/history/2026-12-25-tokio-undefmemset.md`
  §16.
- `PLIRON_ELABKEEP_EXACT` (vendored elaborator, default on for an aarch64
  build since 2026-12-25, `=0` off, `=1` any target; x86-64 not measured) —
  `ELABKEEP`'s operand rule (keep a pipeline hoist unless every operand is
  used in the loop anyway) reads the loops of an operand's uses instead of
  its first three use blocks: past three blocks a value counted as used in
  every loop, so a function argument read all over the function had licm's
  hoisted `load readonly can_move` of it, and sums of it, sunk back into the
  loop by the late egraph and the compile path (memchr's Rabin-Karp loop:
  `self.hash_2pow` reloaded and `hend - nlen` rebuilt per byte, 13 -> 10
  instructions). Outermost loops only: kept out of an inner loop a value
  runs per outer trip (regex's one-trip varint loop: `exec_byte` +6% with
  every loop). arrow exact 1.2984x -> 1.2667x; the other popular crates
  equal, held-out within 6k. Test `aarch64_elabkeep_exact.rs`;
  `docs/history/2026-12-25-arrow-attrib.md`.
- `PLIRON_IDIOM_PASSTHRU`, `PLIRON_INLINE_LEAN_WARM` (default on for an
  aarch64 build since 2026-12-25 as `_A64`; `=0` off, `=1` any target) and
  `PLIRON_INLINE_LEAN_A64=<k>` (`PLIRON_INLINE_LEAN` on aarch64 when that is
  unset; default `16` since then, `PLIRON_INLINE_LEAN=0` off). `PASSTHRU` (`loopidiom` only): a header param the latch passes back
  through body-block params (`brif c, body(a), exit(a)`, as lowering leaves
  values the loop never changes) is invariant, and an outside read of one
  reads the entry value once the loop is a `memset`/`memcpy`; the first
  `loopidiom` bailed ("exit args", "loop def in edge arg") and loopvec took
  the loop (zstd's `v[len..].fill(0)` once `Vec::extend_with` is inlined).
  `WARM`: no lean waiver at a site that cannot reach a `return`. The three at
  16: tokio exact 1.1113x -> 1.0989x, csv -1.13M, arrow -0.26M, zstd +0.54M
  (the fill is LLVM's `memset` now, +0.31M against our unrolled stores:
  accepted); held-out protobuf -0.81%, html -0.33%, regex -0.25%, json
  -0.22%. `PASSTHRU` alone: zstd +0.31M, csv +0.21M (a register choice),
  the rest unchanged. Test `idiom_passthru.rs`;
  `docs/history/2026-12-25-tokio-undefmemset.md` §17.
- `PLIRON_NFOLD_EARLY=1`, `PLIRON_BCHECK_NARROW=1` (opt-in, 2026-12-23,
  measured mixed; image's `horizontal_sample` tap loop; `NFOLD_EARLY` is
  default on for aarch64 as `_A64` since 2026-12-25, see above). `NFOLD_EARLY`
  (step `nfold0` ahead of `selknown`): `select c, a, (select c, b, d)` is
  `select c, a, d`, the niche fold reads an if-converted
  `Enumerate<slice::Iter>` test as `p == end`, and a join that re-tests
  its branch's condition is copied into both arms
  (`jumpthread::split_rejoin_tests`; a full jumpthread round there cost
  png's filter vectorization), so the loop is counted. `NARROW`: `bcheck`'s
  `affine` reads through `ishl` by a constant, `ireduce` and `uextend`
  (each `uextend` a synthetic `<= 2^n - 1` check in the same group), an
  `a u> a + K` overflow test is a check against `umax - K`, and the fast
  copy reads `uextend(a + ireduce(i))` as `uextend(a) + i`. image exact
  1.5218x -> 1.5106x, but held-out blind-sig +0.19% (`mac::long`'s short
  outer `enumerate` loop versioned), regex -0.055%, html -0.08%; with
  `PLIRON_BCHECK_TIGHT_REGION=1 PLIRON_BCHECK_MAX_BODY=80` image 1.4850x.
  Tests `pliron-clif-opt/tests/nfold0.rs`, `bcheck_narrow.rs`, stanza
  `tapsample`; `docs/history/2026-12-23-image-taploop.md`.
- `PLIRON_SELKNOWN_VEC`, `PLIRON_VEC_NARROWLD`, `PLIRON_VEC_ILV`,
  `PLIRON_UNROLL_NULLFOLD`, `PLIRON_LDFWD_PUN` (default on since
  2026-12-23, `=0` off each) and `PLIRON_LOOPVEC_CONV` (default `8` since
  then, `=4` the old cap; interleaved vectorization phases 1 and 2).
  `SELKNOWN_VEC` (`edgeknown::vec_loop_conds`; not on x86-64 since
  2026-12-25, `PLIRON_SELKNOWN_VEC_X64=1` turns it on there: x64
  appbench-ext lz4 +8.4% (`compress_internal` +10.6%), regex_search +1.0%,
  nothing better; history 2026-12-25-x64-num-bigint §13): `selknown` folds a select
  on a loop's exit condition in a lane loop (innermost, no call, no
  vector or >64-bit value), `jumpthread::remove_dead_webs` drops the dead
  param/select webs left at those headers, and step `mintrip2` counts a
  `take(n)` loop's second exit. `NARROWLD`: loopvec mixes element widths
  (a `u8` load widened into `f32` lanes, `fcvt_*` as lane ops, an in-body
  `stack_addr` invariant). `ILV` (`loopvec::interleave_groups`): strided
  accesses of one root, stride 2..=4 elements, are a group. Loads are S
  wide vectors plus `shuffle`s; a store group needs every field stored and
  none read; a group missing its last field keeps the last vector trip
  scalar. Not `ld3`/`ld4` yet. Together image exact 1.5218x -> 1.4225x;
  held-out blind-sig -0.27%, pulldown -0.27%, compression +0.30%
  (accepted: one 38-element fill in
  `BrotliCreateHqZopfliBackwardReferences` vectorizes and a callee-saved
  register goes to another value, so `max_backward + gap` is reloaded per
  `ComputeDistanceShortcut`; an unrelated `stack_addr` remat change gives
  the same reload). `PLIRON_UNROLL_NULLFOLD` and `PLIRON_LDFWD_PUN` (same
  day) take image's luma loop: inside `unroll2` the constant selects
  `unroll` leaves fold (`jumpthread::fold_const_selects`), then null tests
  (`fold_nulls_late`), and after its egraph an `i64` `p == K` with `K` in
  the top page of the address space folds where an access through `p`
  dominates it (`fold_top_page_tests`: an unrolled slice iterator's
  `p + 4 == 0` after reading `p`; no 64-bit user process maps that page;
  not wasm), then `loadfwd` again. `LDFWD_PUN`: a scalar load forwards
  from a same-size store of the other kind (`array::IntoIter` copies
  `[f32; 3]` as words). Under `NARROWLD` a mixed loop also stores
  `ireduce`d lanes (`narrow_lanes`: one byte shuffle and a scalar store)
  and `a64_frinta` is a lane op (vendored: vector `frinta`). All five:
  image exact 1.4081x; held-out as with three (blind-sig moves 0.1-0.2%
  between builds). `PLIRON_LOOPVEC_CONV=<n>`: loopvec
  converts up to `n` loops a function; image's `cast_pixels_by_layout`
  has one loop per layout arm and the first four took the budget. With
  the five knobs `=8` is image 1.4081x -> 1.3944x (the RGBA -> RGB copy
  vectorizes); alone, and on held-out, rayon and arrow, it changes
  nothing (12 corpus functions, 11 of them `core::slice::sort`). Tests
  `pliron-clif-opt/tests/loopvec_narrowld.rs`;
  `docs/history/2026-12-23-interleave-vec.md`.
- `PLIRON_VEC_NNTHREAD`, `PLIRON_MEMCALL_PARAM` (default on since
  2026-12-23, `=0` off each; image's own luma loop). `NNTHREAD`: inside `unroll2` (with
  `UNROLL_NULLFOLD`) `brthread` threads a zip join that re-tests the
  dominating `i < n`, then `nfold2`'s `ext` `NonNull` proof folds the
  `Option<&[f32; 3]>` null test; step `vecprep` ahead of loopvec runs
  `brthread` again (a bare re-test licm left), drops dead header params of
  every lane-typed innermost loop (`remove_dead_webs`,
  `edgeknown::lane_typed_headers`) and forwards loads of a non-escaping
  stack slot from a covering store in the same block, a little-endian
  narrowing pun included, then deletes stores to slots nothing reads
  (`slotpun.rs`: the `[f32; 2]` coefficient pair stored as one `i64` each
  trip). `MEMCALL_PARAM`: `memcall` also inlines a `memcpy`/`memset` whose
  length is a block param every edge passes the same constant (the
  threading left serde_json's one-byte literal copies as calls: json
  +0.99% without it). image exact 1.3944x -> 1.3741x
  (`cast_pixels_by_layout` 17.3M -> 11.6M, LLVM 7.6M). Tests
  `loopvec_narrowld.rs` (`slot_pun_*`);
  `docs/history/2026-12-23-interleave-vec.md`.
- `PLIRON_SLP_BYTES` (default on since 2026-12-23, `=0` off; image's
  `vertical_sample`) —
  slp packs a column of four `fcvt_from_uint.f32(x_k)`, `x_k` byte `k` of
  one `i32` word (followed through `ireduce`/`uextend`, byte shifts and
  `band`/`bor`: slotprom's `channels4` inserts), as `scalar_to_vector`,
  two `uwiden_low`s and a vector `fcvt_from_uint`, so `PLIRON_SLP_ACC`
  takes RGBA8 channel sums. image exact 1.3741x -> 1.2177x (`resize`
  105.3M -> 67.4M); held-out unchanged. Stanza `slpbytes`;
  `docs/history/2026-12-23-image-resample.md`.
- `PLIRON_SATCLAMP` (default on since 2026-12-23, `=0` off; image's per-pixel `as u8`) —
  step `satclamp` after `demanded`: `umax v, 0` (unsigned) is `v`, and the
  `umin(fcvt_to_uint_sat f, K)` of a narrow `as` cast goes where a
  dominating edge bounds `f < C` with `C <= K + 1` (num-traits' `NumCast`
  tests `f > -1.0 && f < 256.0` first; NaN converts to 0 either way).
  aarch64 `fcvtzu; cmp; csel; cmp; csel` -> `fcvtzu`. image exact 1.2177x
  -> 1.1681x (`horizontal_sample` -10.6M); held-out blind-sig -0.18%, the
  rest within 1k. Tests `pliron-clif-opt/tests/satclamp.rs`.
- `PLIRON_ELABKEEP_FC` (vendored elaborator, default on since 2026-12-23, `=0` off) —
  `ELABKEEP_C2` for float constants: an `f32const`/`f64const` that is not
  zero or an aarch64 `fmov` immediate (255.0: `mov w, #imm; fmov s, w`)
  keeps the pipeline's hoist instead of being rematerialized at each use
  (image's per-pixel clamp and `< 256.0` test, four times a pixel). image
  exact 1.1681x -> 1.1549x; held-out compression -0.03%, the rest within
  3k.
- `PLIRON_RANGECHK` (default on since 2026-12-23, `=0` off) — step `rangechk` after
  `satclamp`: `&v[s..s + K]`'s `s > s + K` and `s + K > len` checks, both
  to the panic (or to identical cold blocks: edge sinking copies the
  panic's stores), are one `(s | (K - 1)) >= len` when `K` is a power of
  two and `s` a multiple of `K` (exact, the wrapping `s` included; LLVM's
  `bfi`/`orr` form). `K` may be a parameter every edge passes the same
  constant. image's `get_pixel`/`put_pixel` on every resampler tap: image
  exact 1.1549x -> 1.1077x; held-out within noise. Tests
  `pliron-clif-opt/tests/rangechk.rs`.
- `PLIRON_SELKNOWN_PARAM`, `PLIRON_VEC_PHIROOT`, `PLIRON_VEC_ONETRIP`,
  `PLIRON_A64_UHADD` (default on since 2026-12-23, `=0` off each; png's `chunks_exact(32)`
  unfilter loops). `SELKNOWN_PARAM` (`edgeknown::param_known`, inside
  `selknown`'s implied mode): a join parameter whose incoming edges, but
  for those a fact live at the use contradicts (each edge's guard a `brif`
  side found at most four single-predecessor blocks up, its condition
  defined strictly above the join), all pass one constant is that constant
  (zip's `Option` join gives a chunk length `phi(0, 32)`; mintrip split the
  32-trip loop 31+1 and loopvec refused it). `PHIROOT`: loopvec's
  disjointness test also follows a stream's root through outer-loop header
  parameters to the one object every entry and back edge is based on
  (`based_obj`: the current and previous row pointers, both stepped from
  their own slices), so no runtime alias check. `ONETRIP`: a countdown
  vector loop with a constant trip of exactly one vector group runs its
  body once with no header test or back edge. `A64_UHADD` (vendored
  aarch64 lowering): `(a & b) + ((a ^ b) >> 1)` on 8/16/32-bit lanes is one
  `uhadd` (Avg). Repro (sub + avg, 20k rows): 724M -> 354M instructions,
  LLVM 347M; image exact 1.1077x -> 1.0941x; held-out flat (compression
  -0.018%, blind-sig -0.014%, the rest within 0.002%). Without the
  constants-only rule and with a `vrp` ahead of `mintrip`, json +1.8%.
  Tests `pliron-clif-opt/tests/selknown_param.rs`, stanza `pngchunk`;
  `docs/history/2026-12-23-png-chunk-vec.md`.
- `PLIRON_A64_LDN`, `PLIRON_A64_NSTMERGE`, `PLIRON_SATCLAMP_VEC`,
  `PLIRON_A64_FCVTAU` (default on since 2026-12-23, `=0` off each; image's RGB(A) f32 -> u8
  conversions). `LDN` (step `ldn` after `vstpair`,
  `pliron-clif-opt/src/ldn.rs`): three or four 16-byte loads whose users
  are all shuffles reading one field each (loopvec's interleave groups)
  are one `a64_ld3`/`a64_ld4`, and three or four stores of fields one
  `a64_st3`/`a64_st4` (vendored CLIF ops with interpreter semantics; the
  aarch64 lowering pins the consecutive registers at `v16`/`v20`/`v24`/
  `v28`, a store fed by one load's results reuses its base: RGBA -> RGB
  is `ld4` + `st3` with no moves). `NSTMERGE` (step `nstmerge`): the
  per-group narrow word stores are one 16-byte store of a `uzp1` tree.
  `SATCLAMP_VEC`: `satclamp` drops a vector `umax v, 0`. `FCVTAU`
  (vendored lowering): vector `fcvt_to_uint_sat(a64_frinta x)` is one
  `fcvtau`. Together image exact 1.0941x -> 1.0726x
  (`cast_pixels_by_layout` 11.42M -> 6.59M, LLVM 6.57M). Tests
  `pliron-clif-opt/tests/ldn.rs`, `satclamp_vec.rs`, stanza `ldn`;
  `docs/history/2026-12-23-image-ldn.md`.
- `PLIRON_NEON_ADDLP`, `PLIRON_VEC_LAST` (default on since 2026-12-24, `=0`
  off each). `ADDLP`
  (lowering, `neon_addlp`): `llvm.aarch64.neon.{u,s}addlp` and
  `{u,s}adalp` are `iadd_pairwise(widen_low x, widen_high x)` (plus the
  accumulator), one `uaddlp`, not a call to the asm stub (simd-adler32's
  NEON `update`: image exact 1.0726x -> 1.0679x). `VEC_LAST` (loopvec): a
  header parameter that every latch sets to one lane value and that nothing
  in the loop reads (a value read past the loop) is an ordered reduction
  whose fold is the group's last lane; before, the loop was refused as a
  "non-linear param". Image unchanged (its loop of that shape was taken by
  other means), held-out blind-sig -0.067%. Tests
  `pliron-clif-opt/tests/loopvec_last.rs` (a wrong lane fails it), stanzas
  `addlp`, `veclast`; `docs/history/2026-12-23-image-ldn.md`.
- `PLIRON_A64_UABD` (vendored aarch64 lowering, default on since 2026-12-24,
  `=0` off) —
  `max(a, b) - min(a, b)` on 8/16/32-bit vector lanes, and the select form
  loopvec emits for `pa.max(pb) - pa.min(pb)`, are one `uabd`/`sabd` (png's
  fpnge Paeth filter: 25 -> 15 instructions per 16 bytes, LLVM's count).
  image exact 1.0679x -> 1.0648x; held-out within blind-sig's build noise.
  Stanza `uabd`.
- `PLIRON_A64_STMERGE`, `PLIRON_SLP_ACC_INIT` (default on since 2026-12-24,
  `=0` off each; image's
  `filter_symmetric_row` and `resize` accumulators). `STMERGE` (in
  `nstmerge`, `ldn::run_narrow`): lane stores (`extractlane`) that write one
  vector's bytes in order are one store of the vector, the store bases
  followed through constant adds (`p`, `(p + 16) - 12`). `SLP_ACC_INIT`
  (`slp::init_tree`): an `SLP_ACC` group's initial vector whose lanes are
  one tree of lane-wise ops over adjacent loads (one block, no writer
  between) and shared scalars is that tree on vectors (`ldr q; fmul v, v,
  s[0]`), not `splat` + `insertlane`. image exact 1.0648x -> 1.0523x
  (`STMERGE`) -> 1.0453x (both); held-out flat. Tests
  `pliron-clif-opt/tests/stmerge.rs`, `slp_acc_init.rs`, stanza `slpacc`;
  `docs/history/2026-12-23-image-ldn.md`.
- `PLIRON_MERGEFN` (default on since 2026-12-22, `=0` off; ELF and Mach-O) — LLVM's
  `MergeFunctions` with aliases at emission (`lower.rs` `merge_plan`): a
  function whose bytes, relocations, alignment, unwind instructions and
  call sites equal another's of its CGU becomes an alias symbol on that
  body (vendored `ObjectModule::define_function_alias`). As in LLVM's
  `FunctionComparator`, a self-reference compares equal and a call to a
  merged function counts as a call to its target (a fixpoint of linear
  rounds). Only where rustc would run the LLVM pass (`State::merge_fns`:
  `-Zmerge-functions=aliases`, the default, at opt-levels 2/3/s/z), only
  `Local`/`Hidden`/`Export` symbols. Rust function addresses are not
  significant (`unnamed_addr`), so address-taken and exported functions
  merge, as under stock rustc. `__text` -53.3 KB on the eight sizgenus
  inputs (serde-json -8.2%, regex-automata -3.3%, syn -2.8%); held-out
  exact counts unchanged. `PLIRON_TRACE=pliron::mergefn=debug` names each
  alias. Stanza `mergefn`; `docs/history/2026-12-22-native-siz-attack.md`.
- `PLIRON_FNALIGN_LOOPONLY=1` (opt-in, aarch64, vendored Cranelift,
  2026-12-22, measured mixed): functions start on 4 bytes (LLVM's aarch64
  code has no entry pad) unless their code asks for more; a 16-byte
  loop-head pad now requests its alignment through `min_alignment`, so a
  function with one still starts on 16. `__text` -25.0 KB on the eight
  sizgenus inputs (about 1%), exact counts unchanged, but held-out cycles
  over four link orders move both ways: rust-compression -1.0%, rust-json
  +1.7% (paired +1.6% [+0.6..+3.1]). Stanza `fnalign`;
  `docs/history/2026-12-22-native-siz-attack.md`.
- `PLIRON_PUNROLL_FNMAX_WASM` (default `800` since 2026-12-22, `=0` off)
  — `PLIRON_PUNROLL_FNMAX` read on wasm when that is unset: `punroll`
  leaves functions of more than N instructions alone. Wasm bench
  104,543 -> 103,048 B (dragon's `format_shortest`/`format_exact`, no
  timed kernel changes), real.sh 169,352 -> 166,723 B. Not native:
  target-wide `FNMAX=800` cost rust-compression +0.567% exact
  instructions (`docs/history/2026-12-22-wasm-op-genus.md`, which also
  has the genus table of real.sh's op-count excess).
- `PLIRON_INLINE_ONCE_DEVIRT` (default on since 2026-12-22, `=0` off;
  read only in single-caller modes 3-5, so wasm by default) — a
  single-caller callee with a loop goes into a caller with loops when the
  site, outside the caller's loops, passes a constant function or vtable
  address (followed through casts and uniform block parameters) to a
  param that feeds the callee's indirect call. hashbrown's
  `reserve_rehash` -> `rehash_in_place(&dyn Fn)`: out of line the hasher
  closure is in memory and the resize loop reloads the `RandomState` keys
  per element. Wasm hashmap +2.1% -> 0.0% against LLVM (perturb=8),
  module -1,279 B (only the rehash bodies change), real.sh -436 B. The
  `inline` debug trace prints `dv=<site>/<params>`. `PLIRON_INLINE_PROBE`
  takes a comma list too. Test
  `inline_once_devirt_takes_a_looping_callee_whose_vtable_is_constant_at_the_site`
  (`pliron-ir-opt/tests/carbon_toml_syn.rs`);
  `docs/history/2026-12-22-wasm-hashmap-attrib.md`.
- `PLIRON_INLINE_V8CAP=<lean ops>` (opt-in, wasm, 2026-11-17): the
  inliner refuses an inline that would take a caller from at most that
  many `lean_cost` ops past it, when the caller has at least
  `PLIRON_INLINE_V8CAP_SITES` (2) call sites and at most
  `PLIRON_INLINE_V8CAP_CALLS` (3) calls of its own, and the callee is
  over `PLIRON_INLINE_V8CAP_TINY` (8) lean ops: V8 inlines a wasm callee
  only up to 500 body bytes, about 115 lean ops (calibration on
  rapier2d's 2,401 functions: median 4.4 bytes per lean op, `lean > 100`
  predicts `> 500 B` for 93%; `PLIRON_INLINE_SIZELOG=<prefix>` writes
  every function's raw and lean counts after inlining). The calls bound
  matters: without it dragon's `mul_pow10` stayed small, was inlined
  into `format_shortest`/`format_exact` with its twenty calls, and the
  kernel module grew 25%. dims driver with `PLIRON_WASM_SMALLFN=120`:
  1.114 -> 1.043; alone 1.326 -> 1.340; rapier2d driver unchanged.
- `PLIRON_INLINE_LEANCOST=<w>` and `PLIRON_UNROLL2_BUNROLL=<insts>`
  (opt-in, 2026-11-17, queue item 3). The first scores a callee with at
  most `w` warm calls by its `inline_cost::lean_cost` (jumps, slots,
  markers, slot loads/stores and dead compares free) when that is below
  the threshold and at most `PLIRON_INLINE_LEANCOST_PCT` (default 30) of
  its raw count: nalgebra's `Matrix<2,3> * Matrix<3,2>` is 2,294 raw ops
  and 478 lean, and is inlined into rapier2d's `assemble_operator`. The
  second (with `PLIRON_UNROLL2`) runs `bunroll` in the late round on
  loops that contain loops, up to three rounds, with exact trip counts
  and the copies' total capped at `<insts>` (256): `for q in 0..3 { for
  p in 0..=q { if blocks[..] == MAX { continue } .. } }`, which `unroll`'s
  trip walk cannot take. `PLIRON_UNROLL2_LOOPS` (default 32) is the late
  `unroll`'s loop budget. Rapier2d driver: 1.353 (item 2's knobs) ->
  1.281 (+LEANCOST) / 1.240 (+BUNROLL) / 1.197 (both); the wasm kernel
  module is byte-identical with `UNROLL2_BUNROLL`, LEANCOST changes
  `quicksort` and dlmalloc's `free`.
  `PLIRON_INLINE_LEANCOST_FP=<n>` (default 4 with `LEANCOST=2`,
  2026-12-06) narrows the lean-cost waiver to callees carrying at least `n` floating-point
  arithmetic ops; the evidence is constant-size numeric kernels, while
  the unqualified waiver also moved integer/memory scaffolding. At
  `LEANCOST=2, LEANCOST_FP=4` the wasm kernel module is byte-identical
  to the default (the broad waiver's differs), and the inlinelean
  fixture accepts the f32 matrix product but rejects the same
  scaffolded integer product.
- `PLIRON_FCMPFOLD=1`, `PLIRON_FMUL1=1` (opt-in) and `PLIRON_UNROLL2`
  (default on since the evening of 2026-11-17, PARITY item 9; `=0` off),
  2026-11-17, queue item 2: `fcmp` of two float constants folds (egraph
  rule and `jumpthread::eval`, so `unroll`'s trip walk decides it),
  `x * 1.0` is `x` (vendored egraph rule), and `unroll2` runs `unroll`
  again after the first `loadfwd`/`egraph` (then `loadfwd`, `slotprom`,
  `dse`, `egraph` once more when it unrolled anything; loops with a call
  or `black_box` stay; emission cap `PLIRON_UNROLL2_INSTS`, default 256).
  Together they turn nalgebra's small matrix products (`gemm` testing a
  constant `beta` against zero) into straight-line code: rapier2d's
  `Matrix<2,3> * Matrix<3,2>` 192 -> 33 CLIF instructions, and a
  rapier2d soft-FEM driver on wasm from 1.57x to 1.37x LLVM's time. The
  wasm kernel module is byte-identical with them on. Not yet timed on
  dsa (its tree did not build) or on native.
- 2026-11-17 STK round (`docs/history/2026-11-17-stk.md`), each default
  on: `PLIRON_MEMCPYOPT_BIGTMP=0` (memcpyopt's "tmp could promote" guard
  protects temps sroa could scalarize only, at most 512 B:
  `driftsort_main`'s 4 KiB scratch, stanza `bigtmp`),
  `PLIRON_SM_KILLSLIDE=0` (slotmerge moves an end kill past same-block
  reads a pass sank behind it instead of distrusting the slot's markers,
  test `slotmerge_killslide`), `PLIRON_SROA_FRAGCOPY_OUT=<min bytes>`
  (default 64, `=0` off: FRAGCOPY does not keep whole an aggregate that
  stores build, all but under a word of padding, and one copy moves out;
  stanza `fragcopyout`; `PLIRON_TRACE=pliron::sroa=debug` prints
  `fragcopy-out kept|split` lines with the unwritten pieces).
- `PLIRON_SROA_FRAGWORD=<bytes>` — the word size `PLIRON_SROA_FRAGCOPY`
  counts in; default the pointer width (4 on wasm32 since 2026-11-16,
  `=8` restores the old rule there; native is 8).
- `PLIRON_SROA_SRETNOSYNC` (default on since 2026-11-17, `=0` off) — sroa does not write a split
  temporary back before a call whose only pin on it is its whole
  `sret` argument (the destination is uninitialized when the call
  starts; invokes keep the writeback for their cleanup). An
  interpreter loop refilling one sret `Flow` lost 18 stores per step
  (PARITY item 7); stanza `sretnosync`,
  `PLIRON_TRACE=pliron::sroa=debug` prints `sret writeback skipped`.
- `PLIRON_WASM_CONSTLOCAL=1`, `PLIRON_WASM_BLKHOIST=1` (opt-in,
  vendored waffle, N9 #3/#4): a constant used often enough lives in a
  local set at function entry instead of an immediate per use; the
  straight-line code before a `block` opener moves into the block, so a
  value set for an `if`'s condition (the `block`+`br_if` rewrite) is not
  parked across the openers. Kernel module -1.5% each, -3.1% together,
  timing unchanged (PARITY item 6; tests `vendor/waffle/tests/
  const_local.rs`, `blk_hoist.rs`).
- `PLIRON_PUNROLL_DWLATCH` (default on since 2026-11-17, `=0` off) —
  `punroll` does not keep a do-while's counting latch test in every
  copy (PARITY items 5 and 9).
- `PLIRON_LDNARROW=1` (opt-in, 2026-11-17) — step `ldnarrow` after
  `dem64`: a `notrap` integer load whose every use is an `ireduce` loads
  the widest reduced type (enum tag reads forwarded out of a copy word:
  wasm `i32.load8_u` instead of `i32.load` + `&255`, aarch64 `ldrb`).
  Native exact counts: pulldown-cmark -0.28%, html-rewriter -0.14%,
  protobuf -0.09%, none worse (PARITY item 8).
- `PLIRON_DEMANDED` (default on since 2026-11-17, `=0` off) — step `demanded` after
  `egraph2` (`pliron-clif-opt/src/demanded.rs`): a demanded-bits
  analysis (LLVM's `DemandedBits`); constant `band`/`bor`/`bxor` on bits
  nobody reads drop, and `i8`/`i16` webs that are only extended or
  stored narrow are rebuilt at 32/64 bits when a per-target count says
  so (`Target::narrow_masked`: wasm masks every narrow op). Measure it
  with `PLIRON_LUCARRY` (vendored Cranelift, default on, `=0` off): `lastuse_schedule`
  no longer computes a block parameter's next value ahead of a read of
  it (regex's varint loop paid a back-edge `mov` without it). Both:
  exact counts better on all eight held-out programs, html `uxtb`/`uxth`
  637 -> 542, wasm kernel module -444 B; `LUCARRY` alone: blind-sig
  -0.8%, regex -0.18%, the rest equal
  (`docs/history/2026-11-17-demanded-bits.md`). `clif-check codegen`
  also reports `ext` (standalone narrow extensions).
- `PLIRON_SHRINKWRAP` (aarch64, vendored Cranelift; default on since
  2026-11-17, `=0` off) — callee
  saves and frame allocation move to the nearest closed dominator of the
  blocks that need them (`VCode::pliron_shrink_wrap`), after a CLIF
  live-range split at that block (`Context::shrink_split`) that runs only
  with a non-tail call, a warm early exit and at most
  `PLIRON_SHRINKWRAP_MAXLIVEIN` (default 3) live-ins
  (`PLIRON_SHRINKWRAP_LEAF=1` / `_COLD=1` drop the first two rules).
  `PLIRON_SHRINKWRAP_FNS=lo..hi` limits it to functions whose content
  hash is in range (bisecting; `PLIRON_SHRINKWRAP_DEBUG` prints hashes).
  Stanza `shrinkwrap`; PARITY item 10. The frame record stayed at the
  entry: `PLIRON_SHRINKWRAP_FRAME` (default `2` since 2026-12-25, `=0`
  off, `=1` only where callee saves move) moves it to the save block too, and a return before it is a bare `ret` (not with pointer
  authentication, stack arguments, or fp/lr allocated before the save
  block). tokio's `<RestoreOnPending as Drop>::drop` returns at once on
  440k of 560k calls through `stp x29, x30; mov x29, sp; .. ldp; ret`
  (LLVM `ldrb; cbz; ret`): tokio exact 1.1860x -> 1.1741x (-3.28M), the
  other seven popular crates equal, held-out within 13k (pulldown
  -12.8k). `=2` also takes functions whose frame is the record alone
  (calls, no callee saves): zstd 1.1304x -> 1.1245x, held-out html -84k,
  protobuf -56k, pulldown -40k, blind-sig -21k, none worse. Tests
  `aarch64_swframe.rs`, `aarch64_swframe2.rs`, stanza `shrinkwrap`
  (`unwind.rs`); `docs/history/2026-12-25-tokio-undefmemset.md` §10-11.
- `PLIRON_UNDEFPHI=1` (opt-in, not ready; PARITY item 10) — a block
  parameter whose inputs are one dominating value or the lowering's
  undefined zeros becomes that value (`pliron_clif_opt::undefphi`, run
  on the lowered function). Loop headers, in-loop joins and stored
  parameters keep the zero (`PLIRON_UNDEFPHI_HDR=1`, `_LOOPS=1`,
  `_STORED=1` lift each rule): pulldown-cmark -0.18%, html-rewriter
  -0.07%, no program worse.
- `PLIRON_SLOTCONST` (default on since 2026-11-17, `=0` off) — step `slotconst` before `loadfwd`: a
  stack-slot load of bytes that constant stores in the same block just
  wrote becomes the constant (stdarch's NEON constants built through
  memory). html-rewriter -25.9k exact, nothing worse (PARITY item 10).
- `PLIRON_JTVEC=1`, `PLIRON_SELKNOWN_COND=1`, `PLIRON_VEC_EXACT=1`,
 `PLIRON_VTRUEBR=1` (opt-in, 2026-11-17) — early-exit search loops:
 a second jumpthread round (`jtvec`) threads `take_while`'s done flag
 away, `edgeknown::selects` folds selects on any branch condition
 (`zip(..).take_while(..)`'s header pointers), `loopvec`'s resume
 re-enters the scalar loop at the first failing lane
 (`ctz(!vhigh_bits)`), and an aarch64 branch on `vall_true`/`vany_true`
 tests the reduced lane directly. Together: 4 KiB `take_ws` 41k -> 1.4k
 instructions, a hit at byte 0 19 -> 85 (no scalar prologue yet).
 `loopvec` now treats `select`s of masks as masks by default
 (`docs/history/2026-11-17-search-vec.md`, tests `search_vec.rs`).
- `PLIRON_COLDMARK=1`, `PLIRON_PUNROLL_GROWTH=<pct>` (opt-in,
 2026-11-17, measured, no default): mark cold every block that cannot
 reach a `return` (steps `coldmark`/`coldmark2`, `looprot` honours the
 marks), and stop `punroll` once its copies exceed `pct`% of the function
 (`_MIN`, default 256). Size -0.06% / -0.32%, retired instructions
 +0.1..0.7% on two held-out programs
 (`docs/history/2026-11-17-cold-gates.md`).
- `PLIRON_I128ID=1` (opt-in) — step `i128id` before the egraph: `x | 0`,
  `x ^ 0`, `x + 0`, `x - 0`, `x & 0` on `i128` with `iconcat` constants
  (foldhash's `u128` sponge). Neutral on the held-out programs.
- `PLIRON_WIDE128` (default on since 2026-11-18; `=0` off) — steps
  `wide128`/`wide128b`: 128-bit ops on word halves. Use gate +
  `PLIRON_WIDE128_FNMAX` (default 512) keep montgomery out. Callgrind:
  html −0.043%, blind-sig −0.12%, no program worse.
- `PLIRON_WIDE128_PHI` (default on since 2026-11-22, `=0` off) — `wide128` splits an
  `i128` block param into two `i64` params when every incoming argument
  is built from halves and every use folds (a greatest fixpoint over the
  candidates); `select` of two `iconcat`s folds to two `i64` selects.
  Over `PLIRON_WIDE128_FNMAX` the pass runs only where a split happened,
  and without multiply splits. foldhash's `u128` sponge crossed the
  flush/no-flush joins as a param, so lol_html's `add_execution_branch`
  (~650 insts, over the cap) shifted by the constants 0 and 64 with the
  generic sequence. Exact counts: html -0.060%, blind-sig +0.089%
  (allocator/RNG noise and `montgomery` +8.4k), the rest within noise.
  Every eligible param is split (`PLIRON_WIDE128_PHI_ALL`, default on,
  `=0` foldable ones only: html a further -0.107%, the rest within
  noise), but over the cap only in a function with a foldable param:
  `montgomery` has none, and the folds there cascaded (+12.7% blind-sig).
  Filetest `wide128_phi`.
- `PLIRON_VFACTS=1` (opt-in, 2026-11-23) — lowering keeps rustc's load
  ranges and `nsw`/`nuw` on add/sub/mul as side facts
  (`pliron_clif_opt::vfacts`); `ranges::Ranges` meets intervals with them
  (`vrp`, `esplit`), and step `vrpf` runs `vrp` first in the pipeline in
  functions where a fact decides a fold. A flag holds only while its
  value keeps the opcode and operands it was recorded for (a pass may
  rebuild `isub x, 1` as `iadd x, -1`). The differential checker stops a
  run of the original that breaks a fact and reseeds an out-of-range
  load. Code -0.2..-3.5 KB on six held-out programs, instructions within
  noise (html +0.2..+0.7%, placement suspected).
  `PLIRON_VFACTS_RANGE=0` / `_NW=0` drop one kind
  (`docs/history/2026-11-23-nocapsum.md`).
- `PLIRON_LINDIS` (default on since 2026-11-23, `=0` off) — loadfwd
  reads an address as `base + scale * idx + k` (`loadfwd::lin_form`): two
  with one base, index and scale differ by exactly their `k`s, so a store
  to `a[i + 1]` keeps `a[i]`. brotli's literal-cost prefix sums reloaded
  `a[i]` after every store in the unrolled body: rust-compression
  -0.5..-0.7% macOS instructions, the other seven byte-identical. Test
  `loadfwd_lindis`.
- `PLIRON_CMN_NARROW` (vendored aarch64, default on since 2026-11-23,
  `=0` off) — an 8/16-bit signed `icmp` against a constant is `cmp w, #k`
  / `cmn w, #-k` on the sign-extended operand, and a single-use narrow
  load operand becomes `ldrsb`/`ldrsh`: `is_char_boundary` behind every
  `&s[a..b]` is `ldrsb; cmn #0x40` as LLVM's (was `ldrb; mov #0xc0; sxtb;
  cmp w, w, sxtb`). Test `aarch64_cmn_narrow` (every `i8` value, run).
  `PLIRON_VRP2_NATIVE=1` (opt-in): the late range pass `vrp2` on native
  too (an escape loop's `i < n` then `i == n` folds).
- `PLIRON_EXTCLEAN` (vendored aarch64, default on since 2026-11-24,
  `=0` off) — `uload8`/`uload16`/`uload32` and narrow `umov` lane
  extracts count as zero-extended producers, so `ireduce` of them needs
  no `uxtb`/`uxth` (pulldown's per-byte `uxtb` in
  `scalar_iterate_special_bytes`). Statically: compression -146, regex
  -62, html -57 extends; executed instructions within +-0.3%. Test
  `aarch64_extclean` (every byte value, run).
- `PLIRON_CLOSELATCH` (vendored placement, default on since 2026-11-24,
  `=0` off) — on an edge-weight tie the chain walk prefers a successor
  that jumps to the chain's head (the loop's latch) over an if-arm:
  pulldown's byte loop pays one taken branch per byte, not two.
- `PLIRON_STEP_FNS=<step>=<lo>..<hi>` — run one CLIF step only in the
  functions whose `fn_hash` is in `[lo, hi)` (everything else as usual),
  `PLIRON_STEP_FNS_LOG=<file>` names them. Halve the range per probe to
  find the function one step breaks in a crate too big for the serial
  `PLIRON_OPT_BISECT` paths; set `PLIRON_MEMCACHE=0` with it.
- `PLIRON_SEH=1` (opt-in, windows-msvc x64, 2026-11-17) — real SEH
 catch: `try_call` with `.xdata` `UNW_FLAG_EHANDLER` scope tables and
 `__pliron_seh_personality` claiming via `RtlUnwindEx`, instead of the
 emulated TLS-flag EH; `catch_unwind` then catches stock std's throws.
 Statically checked only (`docs/seh-design.md` "Status"; cross build:
 `docs/platforms.md`).
- `PLIRON_PAR=0|N` — lowering threads.
- `PLIRON_VERIFY=1|full` — Cranelift verifier after the pipeline / each step.
  On wasm the verifier runs once after the pipeline by default (nothing
  after the pipeline would reject invalid IR there); `PLIRON_VERIFY=0` off.
- `PLIRON_RA_EXPLAIN=<symbol substring>` — regalloc2's decisions for
  matching functions (`ra2x:` lines: splits, evictions, weights, loop
  depth, minimal-bundle fallbacks) plus their pre-regalloc VCode, on
  stderr. Use it before guessing why a value is reloaded in a loop.
- `PLIRON_STATS=1`, `PLIRON_TIMING=1`, `PLIRON_FACTS=<substr>`,
  `PLIRON_CLIF=<substr>`, `PLIRON_DUMP=1` / `PLIRON_DUMP_OPT=1` (pliron
  IR before/after IR passes).
- `PLIRON_TRACE=<env-filter>` — all logging (`pliron` = everything;
  targets `pliron::<pass>`, `pliron::stats`, `pliron::timing`,
  `pliron::dump`). Old `PLIRON_*_DEBUG`/`_PROF` knobs map onto it
  (`KNOB_TARGETS` in `src/lib.rs`).
- `PLIRON_STEPCACHE` (default on; `=0` off) — content-addressed on-disk
  per-step/whole-pipeline cache (`~/.cache/pliron-steps`); keyed on the
  full transitive `pliron-clif-opt` dep graph, manifests, build scripts,
  profile/target env, and `rustc -vV` (no `git HEAD`), so unrelated
  commits keep hits. Size-bounded by `PLIRON_STEPCACHE_MB` (default 2048,
  `0` uncapped): soft-cap LRU by file mtime over every tree, hits refresh
  (the `reads/` sets pipe variants name were left out of the scan until
  2026-12-25 and grew without bound: 4.6 GB on one agent host);
  `harness/stepcache_probe.py` exercises it. An entry is valid for the
  `PLIRON_*` reads made while it was computed, so a knob a pass memoizes
  goes in a `pliron_cfg::EnvMemo` (not a `LazyLock`/`OnceLock`, which
  records only in the first window of a process) and a knob vendored
  Cranelift reads inside a step goes in `stepcache::VENDOR_KNOBS`; both
  are linted (`pliron-clif-opt/tests/stepcache_knobs.rs`). Until
  2026-12-21 they were not: `=0` A/B builds could replay entries made
  with the knob on (`PUNROLL_COUNTED_WASM=0` and `WASM_DIV64=0` gave the
  default module).
- `PLIRON_CODECACHE=1` (opt-in, 2026-12-25; compile time only, objects
  identical) — the step cache's compile tier
  (`pliron_clif_opt::codecache`, `$PLIRON_CACHE_DIR/code/`): a function's
  Cranelift compile (machine code, relocations, unwind and frame
  information, the FASTCC written set, debug slot variables) is replayed
  when its final CLIF (full stencil, name, external names by raw index,
  `base_srcloc`), the ISA and its flags, every `PLIRON_*` variable but the
  caches' own and pure reporting (`codecache::IGNORED`), the thread state
  `compile_job` sets (vector width, FASTCC callee table, ...) and both build
  ids (`PLIRON_BUILD_ID`, and pliron-clif-lower's `PLIRON_LOWER_BUILD_ID`,
  which also covers vendored regalloc2) equal the stored compile's. Off
  under tracing, remarks, checkers and any reporting-named knob (`_DEBUG`,
  `_STATS`, ...: `codecache::bypassed`), and under `PLIRON_OPT_BISECT`.
  `PLIRON_CODECACHE_CHECK=1` compiles on each hit anyway and panics if the
  entry differs (the oracle; stanza `codecache`). With `PLIRON_TRACE_FILE`
  each compile writes a `codecache-hit`/`-miss` line. Only functions of at
  least `PLIRON_CODECACHE_MIN` CLIF instructions take part (default 16,
  `=0` all: below that a store and a lookup cost more than the compile).
  ripgrep's crate, objects only: warm identical rebuild Linux insn:u 82.5G
  -> 68.2G (0.92x stock), macOS 79.1G -> 60.8G (0.64x); after a one-line
  edit one function of 2,767 compiles; cold +1.0% (macOS, at the default
  floor) (`docs/history/2026-12-25-rebuild-front.md`). `-Cincremental`
  crates take no part in the xfacts merge (unconditional: rustc reuses
  objects whose adopted facts it does not track; the merge also hung the
  pool on the first reuse; stanza `incrxfacts`).
- `PLIRON_CGUCACHE` (default on since 2026-12-25, `=0` off; compile time
  only, objects identical) — the step cache's CGU tier (`src/cgucache.rs`,
  `$PLIRON_CACHE_DIR/cgu/`): a codegen unit's IR passes, lowering, CLIF
  pipeline and compile replayed. Key A: the module as
  `lto_ir::encode_module_key` writes it, every `State` field (`residue`, an
  exhaustive destructure: a new field does not compile until it is
  classified), `CrateCfg`, the stage mode, the `PLIRON_*` fingerprint, the
  dylib's bytes, and the CGU name only where it reaches the object (ELF and
  COFF file symbols; rustc renumbers CGUs by size). Entry A: the facts stage
  A published and stage B's adopt keys; an A hit publishes them with no IR
  pass run. Key B: A plus the digest of the facts adopt reads
  (`State::adopt_digest`); entry B: the outputs. An A hit with a B miss
  reruns stage A and compares its facts with the stored ones (a difference
  is fatal). Pool and `PLIRON_CHUNK` serial paths; bypassed under PGO,
  devirt, LTO, wasm,
  `PLIRON_XFACTS_ALL`, Windows (no step cache), what `codecache::bypassed`
  names (except `PLIRON_TRACE=pliron::cgucache`: hits and misses, one stats
  line a crate) and knobs that trace, time or write a report during a
  compile (`cgucache::BYPASS`, any `PLIRON_*_PROF`, `*_TIME`, `*_FILE`: a
  replay would leave the report empty). Harnesses that time repeated
  builds of one source (`ctime.py`, `memprobe.py`, `capture.py`,
  `detcheck.py`, `run.py`'s determinism suite, the `test.sh` legs that
  compare builds) pass `PLIRON_CGUCACHE=0` unless asked for the tier.
  `PLIRON_CGUCACHE_CHECK=1` is the oracle (every CGU recomputed and
  compared with its entries; a difference panics). Unconditionally, a
  staged CGU's adopt returns the digest of what it read, and an output
  whose digest differs from key B's is not stored (`races=` on the stats
  line; CHECK panics). Every adopt happens inside `cgupool::iropt_tail`,
  which reruns `srcfwd2` on the adopted facts (`State::facts_adopted`: an
  adopt ahead of it panics, unconditionally). Chunks are numbered from `cgupool::CHUNK_ORD0` (1)
  and adopt from it: at 0 they shared the allocator shim's ordinal and
  followed thread timing (`PLIRON_TEST_SHIM_LATE=1` holds the shim back;
  leg `shimlate`); `PLIRON_CGUCACHE_PARTS=1`
  traces each CGU's key parts, its key B with every queried key's merged
  facts and publishing ordinals, and its output hash;
  `harness/cgucache_attr.py BASE.log EDIT.log` (editsweep keeps both logs)
  says why each CGU of an edited build missed: partition churn (`A: ir`), a
  rename, an ordinal move, or which facts moved key B and whether the
  output came out the same (history 2026-12-25-linux-edit-cascade). Probes, for
  the stanza only: `PLIRON_UNSAFE_CGUCACHE_NOIR=1` (key A without the IR),
  `PLIRON_UNSAFE_CGUCACHE_NODIGEST=1` (key B without the digest),
  `PLIRON_UNSAFE_CGUCACHE_NODBG=1` (no debug info in the keys). `-g` builds
  are keyed since 2026-12-25: `DbgInfo::key_hash` (an exhaustive
  destructure) in `residue`, and a side stream in the module key with each
  block's and op's location id, each value's notes and decl group, and the
  variable pieces constants carry (what `lower::dbg_const_pieces` reads).
  An edit that moves lines misses every CGU whose functions emit the moved
  positions (rustc's incremental recompiles the same CGUs); rg at
  `-Cdebuginfo=1`, 14 edits: misses like `-Cdebuginfo=0` but for two edits
  (`docs/history/2026-12-25-cgu-tier-g.md`). rg as
  cargo builds it (16 CGUs, `-Cdebuginfo=0`): warm identical rebuild macOS
  13.85G (stock 120.40G, 0.115x), Linux 10.05G (stock 67.62G, 0.149x); cold
  +1.7% (Linux), peak RSS +0..1.4%. Flipped on the tier-2 crate matrix
  (tier on, then under CHECK) and edit sweeps of seven kinds on rg and syn,
  macOS and Linux, every object equal to a tier-off build. Stanza
  `cgucache` (legs `pool`, `poolx`, `chunk`, `chunks`, `shimlate`, `g` (16 CGUs at `-g`, two edits) and
  `slrank`; the three probes must fail it);
  `docs/history/2026-12-25-cgu-tier.md` §7.
- `PLIRON_PIPECACHE` (cache configuration, not keyed; default `opt` since
  2026-12-25, `=1` every build, `=0` off) — the step cache's
  whole-pipeline tier (`pipe/`, one entry per function's CLIF pipeline),
  only in optimized builds. At `-O0` it is a pure loss: ripgrep's dev build
  (cargo's profile, CGU tier on) cold 263.3G with it, 191.1G with `=opt`
  (stock 143.2G), warm 117.4G / 117.9G, cache 215 / 60 MB.
  `PLIRON_PIPECACHE_SLRANK` (default on since 2026-12-25, `=0` off; not
  keyed): the
  pipe key reads a `-g` function's source locations by rank instead of id
  (lowering puts a function's srclocs on base 0: they are its CGU's location
  ids, and `dbg::compact` numbers them in table order, so an edit early in a
  CGU renumbers every later function's), the entry stores ranks and a hit
  maps them back through the function's own sorted list. Sound because no
  step computes with a srcloc (they are copied or grouped by equality):
  `clif-check slrank DIR` runs each corpus function with synthetic
  locations and again relabelled `3x + 7` and wants the relabelled output
  (std 4,129 and clcg 12,337 functions equal; a panicstub keyed on
  `loc / 2` fails 10), and the gate runs it (job `slrank`). rg at
  `-Cdebuginfo=1`, CGU tier off: an edit 204.1G -> 138.7G (`-Cdebuginfo=0`
  about 131G), cold 242.6G -> 230.7G; the 14-edit sweep with the CGU tier
  on 1,079G -> 762G, every object equal to a cold build.
  `PLIRON_PIPECACHE_LABRANK` (default on since 2026-12-25, `=0` off: such
  functions skip the pipe tier; not keyed): a function with value labels
  (variables, `-Cdebuginfo=2`) has its value labels and variable slot keys
  (CGU-numbered piece ids and decl groups, in the stencil and `dbg_slots`)
  keyed by rank too (`stepcache::lab_table`; an alias label or a label
  with a location still skips). `clif-check slrank` relabels them as well
  (std 4,129, clcg 12,337 equal; slotprom keeping only even labels fails
  2); stanza `cgucache` leg `labrank`. rg at `-Cdebuginfo=2`, CGU tier
  on, 14 edits: median 82.67G -> 61.66G, sum 1,253G -> 1,054G, every
  object equal; cold +5.1% (history 2026-12-25-cgu-tier-g §10).
- `harness/editsweep.py [--crate rg|syn] [--n N] [--kinds K,..] [--check]
  [--revert] [--same-line] [--backend SO|stock] [K=V..] [-- RUSTC ARGS]` —
  seeded one-line edits
  to a `capture.py` crate, `--n` per kind, each in its own function:
  `body` (`black_box` as the first statement, the default), `inline`
  (`#[inline]`), `noinline` (`#[inline(never)]`), `caller`
  (`#[track_caller]`: a hidden `Location` argument), `newfn` (a new
  `#[inline(never)]` function the body calls), `delstmt` (a statement
  commented out), `literal` (a string literal changed). Each is rebuilt
  warm on a kept cache and cold with the tiers off, outputs compared, hits
  and instructions per edit; an edit the tier-off build also rejects is
  `skipped`; `--revert` rebuilds the original source and wants the base
  object back. Keep cargo's `--emit` (`--emit=obj` makes rustc use one
  CGU: the chunked path); a registry crate is edited in a private
  copy; one sweep per crate at a time (a lock: two sweeps write each
  other's edits back). `--same-line` keeps later lines (panic `Location`s)
  where they were. `--backend stock --no-ref -- -Cincremental=DIR` times
  stock's own incremental loop (capture gives an incremental build one
  out-dir, `DIR.out`: with a fresh one stock reuses no `-g` CGU). Closing
  numbers, rg release and dev on both hosts:
  `docs/history/2026-12-25-compile-time-close.md`. On macOS a `-g` build is compared by its CGU objects
  (`capture.py` keeps them with a linker wrapper): the linked binary holds
  the objects' paths and mtimes.
- `PLIRON_REPART_STABLE=1` (opt-in, 2026-12-25; `PLIRON_CHUNK` only) — a
  chunk plan that an edit changes only near the edit: quantized sizes and
  caps, then the clusters in def-path order cut into equal-load ranges at
  hash-chosen points (content-defined chunking). One rg edit moved 17 roots
  over 4 chunks under the default packing, 0 with it. rg's 8 chunks: edit
  median 47.2G -> 33.4G (same line 46.5G -> 25.4G, stock 89.4G), cold
  +1.4%, `__text` +0.64%.
  `PLIRON_TRACE=pliron::repartplan=debug` prints the plan (one line a root)
  to diff two builds'. In affinity mode (many CGUs) every stable placement
  tried cost code size or balance, or still regrouped rg's CGUs after an
  edit; see the history note §4.
- `PLIRON_ANMEMO` (vendored Cranelift, default on, `=0` off) — a
  per-thread memo of the last CFG, dominator tree and loop analysis,
  reused when a step's function has exactly the same edge list
  (`analysis_memo.rs`); byte-identical, about -3% of the CLIF pipeline's
  instructions.
- `PLIRON_MEMCACHE` (default on; `=0` off) — in-process whole-pipeline
  cache sharing optimization results across CGU-duplicate functions
  (xcgu copies, shared generics). Symbol-normalized keys, `FuncId`
  remapping on replay. `PLIRON_MEMCACHE_MB` caps it (default 1024).
  Both tiers turn off under `PLIRON_OPT_BISECT` — a hit can't honor the
  consumer's remaining budget. `PLIRON_MCPROF=1` prints
  lookup/store/record counters per CGU.
- `PLIRON_XCGU=0`, `PLIRON_XFACTS=0` — cross-CGU body copies / fact
  sharing.
- `PLIRON_AMODESPLIT` (vendored post-egraph, written 2026-10-31, default
  on since 2026-11-22, `=0` off; `PLIRON_AMODESPLIT_MAX`, default 16 use
  blocks) — a loop's `p = a + b` address whose one use in its block is a
  zero-offset load/store gets a copy in each other use block, so the hot
  load folds `[a, b]` (serde_json's escape scan: `add; ldurb` per byte, LLVM
  `ldrb [s, i]`). Exact counts: json -4.996%, pulldown -0.518%, regex
  -0.389%, html -0.061%, blind-sig +0.092% (allocator noise and `sub2`),
  compression +0.026% (logged as accepted).
- `PLIRON_EDGECONST` (vendored, default `2` since 2026-11-22: `br_table`
  edges only; `=1` also `brif`, `=0` off) — a constant a multi-way branch
  passes to a join is materialized on its edge instead of ahead of the
  branch for every arm (pulldown-cmark's `item_to_event` jump table). `=2`:
  pulldown -1.202%, blind-sig -0.148%, the rest flat. `=1` adds html
  -0.335%, protobuf -0.372%, json -0.188% but costs regex +0.912%
  (`Fsm::next_state`); `=3` (`brif` outside loops, not into a header) still
  regex +0.907% though a replay of `next_state` shows no change: open.
- `PLIRON_ARGPARAM` (vendored lowering, default `1` since 2026-11-22, `=0`
  off, `=2` any block) — an entry-block parameter whose only use is a call
  argument is passed without the `arg_detach` copy: protobuf -0.048%, html
  -0.010%, the rest flat. Measured the same day and left off:
  `PLIRON_DUPPARAM=1` (flat), `PLIRON_RA2_COPYHINT=1` (protobuf +0.123%).
- `PLIRON_AMODENEG` (vendored aarch64, written 2026-11-17, default on since
  2026-11-22, `=0` off) — a reg+reg access with a negative constant offset
  subtracts it as an immediate (`sub x, x, #k`) instead of `mov xK, #-k;
  add`. Exact counts: pulldown -0.863%, json -0.315%, protobuf -0.234%,
  html -0.166%, blind-sig -0.161%, regex -0.014%, compression flat.
- `PLIRON_A64_PUSHFOLD` (vendored aarch64 ABI, default on since 2026-11-22,
  `=0` off) — a function whose frame holds only callee saves allocates it
  with the pre-indexed store of the save at offset 0 (`str x19, [sp,
  #-16]!`) and frees it with that save's post-indexed load, instead of a
  separate `sub sp`/`add sp`. Found by counting executed instruction
  bigrams against LLVM's binary (`add sp; ldp [sp], #16` ran 533k times
  for us, never for LLVM). Exact counts: pulldown -0.855%, protobuf
  -0.576%, html -0.508%, json -0.152%, blind-sig -0.106%, regex -0.049%,
  compression -0.022%.
- `PLIRON_MINCMP` (vendored egraph, default on since 2026-11-22, `=0` off)
  — `umin x, y` compared with `y` (and the `umax`/`smin`/`smax` mirrors)
  is a constant. Upstream's family binds one type to the compare result and
  its operands and never matches a scalar compare. lol_html's `Bytes::slice`
  bounds-checks its own clamp: html -0.083%, the rest flat. Test
  `egraph_rules::mincmp_*`. `PLIRON_ELABKEEP_WIDE` (default on since
  2026-11-22, `=0` off), narrowed to wide constants the loop does not use
  (a division's magic multiplier followed back into `init_items`' loop
  with its `umulhi`): html -0.019%, the rest flat.
- `PLIRON_LOOPCHAIN=1` (opt-in, vendored block order, measured loss) —
  a loop's chains are emitted together, inner loops first. html -0.087%
  (`tag_name_state`'s input slice no longer moves to `x4`/`x5` and back on
  every byte), but compression +1.93% (brotli's
  `BrotliCreateHqZopfliBackwardReferences` spills under the new linear
  order), regex +0.44% (jumps in `follow_epsilons`), pulldown +0.08%.
  The narrow form `PLIRON_EXITLAST=1` (opt-in, measured mixed: a chain
  outside loops that ends in a function exit and dominates nothing outside
  itself goes last, only while a placed loop still has unplaced blocks):
  json -0.078%, html -0.018%, protobuf +0.072%, pulldown +0.069%.
- `PLIRON_JT_DIRECT` (vendored Cranelift, default on since 2026-11-22,
  `=0` off) — an aarch64 jump table's entry load indexes with the index
  register itself: no copy and no Spectre clamp (`csel idx, xzr, idx, hs`)
  after the bounds branch, which LLVM does not emit for native code. Exact
  counts: pulldown -0.342%, protobuf -0.138%, html -0.093%, json -0.039%,
  the rest flat.
- `PLIRON_BRBITS=1` and the first, unnarrowed `ELABKEEP_WIDE` (2026-11-22,
  measured losses) — a `br_table` of at most 64 entries and three
  destinations as bit tests (`brbits`, test `tests/brbits.rs`), and the
  final egraph keeping a 3-4 instruction `iconst` where the pipeline
  hoisted it (vendored elaborator). Together html +0.34%, pulldown +0.52%,
  regex -0.12%; `ELABKEEP_WIDE` alone pulldown +0.45% (hoisted masks
  spill in `scalar_iterate_special_bytes`).
- `PLIRON_BITCAST2` (default on since 2026-11-22, `=0` off), and in
  vendored Cranelift `PLIRON_PAIRWISE_ISLE` and `PLIRON_MINMAXIMM` (both
  default on since then, `=0` off) — memchr's NEON path:
  `bitcast.T (bitcast.U x)` with `x: T` folds (`clifpeep::bitcast_pairs`;
  the round trip of `vshrn_n_u16` and `vreinterpret_u64_u8` kept the
  aarch64 `shrn` rule from matching: `ushr; movi; and; sqxtun` instead of
  `shrn`), `umax`/`iadd` of a vector's `uzp1`/`uzp2` halves is one
  `umaxp`/`addp` (`neon_pairwise`'s `vpmaxq_u8`), and `smax`/`umin`.. of a
  12-bit constant compare against the immediate. Together: html -0.312%,
  pulldown -0.338%, the rest flat (json +0.079% non-nop is one alignment
  nop in `parse_str` turned into a callee save). Stanza `simdshift`
  accepts `shrn`.
- `PLIRON_MEMFAST_SMALLFN=<ops>` (default `1024` since 2026-11-22, `=0`
  off) — a function of at most that many IR ops inlines its runtime-size
  copies below 16 bytes too, as `PLIRON_MEMFAST_SMALL`'s default `loop`
  mode does for copies on a cycle: a function that small and still out of
  line is called often (lol_html's output sink closure behind `&mut dyn
  FnMut`, 62.8k `memcpy` calls of a few bytes). Exact counts: protobuf
  -0.83%, json -0.41%, html -0.29%, pulldown -0.18%, the rest flat; .text
  +0.04%..+1.44% (regex). `MEMFAST_SMALL=1` adds json -1.6% more for up
  to +2.17% .text.
- `PLIRON_SELARGS_EXT` (default on since 2026-11-22, `=0` off) —
  `selargs` also resolves `select c, a, b` edge arguments of a `brif` on
  `uextend c` (lowering widens compares; the late egraph strips the
  extension after `selargs` ran), then `clifpeep::edge_selfcmp` sends an
  edge into a block that is only `icmp; brif` straight to the successor
  when its arguments make both operands one value. `Vec::with_capacity(len)`
  + extend kept `csel; csel; cbz` on the allocation's null test and the
  `len > cap` grow test. Exact counts: json -0.165%, html -0.056%,
  blind-sig -0.041%, the rest flat. Filetests `selargs_ext`,
  `selargs_ext_dom` (a block whose params are read past it stays: the
  first version broke SSA in serde_json).
- `PLIRON_JOINCMP` and `PLIRON_NFOLD2_BR` (default on since 2026-11-22,
  `=0` off) —
  step `joincmp` after `nfold2` (`pliron-clif-opt/src/joincmp.rs`): an
  `icmp` on a join's block parameter that every incoming edge decides the
  same way (the parameter replaced by the edge's argument; equal operands,
  constants, the edge's own `brif` side and the predecessor's dominator
  facts, `x == k` substituted) becomes a constant, and branches on it fold.
  `NFOLD2_BR` folds the constant branches `nfold2` leaves. Both then merge
  jump-only chains (a folded branch left a loop header split into a
  parameter block and its body: +108k in lol_html's `exec_without_attrs`).
  hashbrown's `new_uninitialized` (`len != size` after the allocation's
  `Result` join) and `Vec::with_capacity` + extend. Exact counts together:
  blind-sig -0.181%, compression -0.148%, html -0.099%, pulldown -0.013%,
  json -0.012%, protobuf -0.010%, regex +0.002%. Tests
  `pliron-clif-opt/tests/joincmp.rs`.
- `PLIRON_COST_NOPAD` (vendored Cranelift, default on since 2026-11-22,
  `=0` off) — the frequency-weighted code cost (`pliron_cost_take`, read by
  `ivsr::pick` under `PLIRON_IVSR=2`) leaves out loop alignment pads. With
  them the pick flipped on placement alone: brotli's
  `BrotliCreateHqZopfliBackwardReferences` +906k instructions in one
  placement copy and -53k in the other. Alone: noise on seven programs,
  blind-sig +0.084% (its placement copies disagree under the old cost).
- `PLIRON_SWITCH_BT_GCC=1`, `PLIRON_SWITCH_BT_OLD=1` (2026-11-22) — undo
  two changes to `SWITCH_GCC`'s bit tests: a cluster's size is counted in
  compares (two per range, LLVM's `isSuitableForBitTests`) rather than GCC's
  ranges, edges go most cases first, a cluster below 64 tests `x` itself,
  a one-case edge is an equality compare and the rest `(mask >> x) & 1`
  (`lsr; tbnz`). Only native `PLIRON_SWITCH_GCC=1` with
  `PLIRON_SWITCH_GCC_MAX=0` forms such clusters (wasm's default takes at
  most two cases). Native `SWITCH_GCC=1,GCC_MAX=0,JT_MIN=13` (LLVM's
  aarch64 jump-table minimum) before these changes: regex -4.68%,
  protobuf -0.04%, but json +3.17%, pulldown +1.22%, html +0.43%,
  compression +0.31%.
- `PLIRON_SWITCH_GCC=3` (default since 2026-11-22, `=2` the old wasm-only
  clustering, `=0` off) — wasm as before; on native, an
  enum `match` (the default is `unreachable`) of more than four cases is
  clustered (`switch_gcc`: bit tests, tables from `PLIRON_SWITCH_JT_MIN`
  ranges, default 8 in this mode, else a balanced compare tree), no
  `GCC_MAX` cap; four cases or fewer keep `small_switch`'s chain. regex's
  DFA `match inst` (8 variants, 5 ranges) dispatched through a table:
  `next_state`, `cached_state`, `follow_epsilons` -2.5M instructions. Exact
  counts: regex -4.968%, html +0.063% (`handle_token`'s 5-variant `Token`
  match as a tree, as LLVM's), the other six within noise. Thresholds: `JT_MIN=13`
  (LLVM's aarch64 minimum) cost json +0.15% and pulldown +0.31% (8-12
  range matches), 10 json +0.15%, 6 regex only -3.6%. All switches
  (`SWITCH_GCC=1,GCC_MAX=0`): byte switches lose (pulldown +1.2%).
  `PLIRON_SHRINKWRAP=1` measured the same day: noise on all eight.
- `PLIRON_MERGETHREAD2` (default on since 2026-11-22, `=0` off) — step `mergethread2`
  after `wide128b`: `mergethread` again, also on merges whose branch tests a
  value the merge computes from its parameters (decided through its body by
  `jumpthread::eval` with each edge's constants; `PLIRON_MERGETHREAD_EVAL=1`
  allows that in the early step too, measured no change), then the values
  that became constant fold, branches fold, and it goes again (up to four
  rounds), with `wide128` rerun when anything threaded. foldhash's sponge in
  lol_html's `add_execution_branch` / `finish_tag_name` (`sponge_len` a
  constant on every edge into the flush test). Exact counts: html -0.075%,
  pulldown +0.017% (`handle_inline_pass1`: a merge's two stores copied onto
  both paths; logged as accepted), the rest within noise. `mergethread` now
  drops the unreachable successor a decided merge leaves (it could keep
  reading the merge's values: regalloc2's `slot_pair_layout`). Tests
  `pliron-clif-opt/tests/mergethread_eval.rs`.
- `PLIRON_BUMPHOIST_LOOPONLY` (vendored, default on since 2026-11-22, `=0`
  off) — `bump_hoist`'s post-index rewriting takes parameters of blocks
  inside loops only. Entry parameters qualified: a function keeping `self +
  k` had every later use of `self` rebuilt as `(self + k) - k` (lol_html's
  `handle_end_tag_hint`: five `sub x, x21, #0x1e1` a call). Exact counts:
  pulldown -1.267%, html -0.289%, protobuf -0.135%, blind-sig -0.071%, json
  -0.067%, regex -0.049%, the rest flat. Test
  `pliron-clif-opt/tests/bumphoist_entry.rs`.
- `PLIRON_WIDE128_VARSHIFT` and `PLIRON_LOWBITS` (default on since
  2026-11-22, `=0` off) — `wide128` also splits an `i128` shift by an unknown amount into
  word halves (`(a >> 1) >> !s` for the crossing bits, selects on `s & 64`,
  as aarch64 lowers it), taking the amount from below its `uextend.i128`.
  foldhash's `sponge |= x << sponge_len` was the last `i128` left in
  hashbrown's rehash closures and lol_html's hashing paths, and a function
  with any value wider than 64 bits skips every egraph step
  (`egraph_safe`: ISLE's prelude panics on them). `LOWBITS` (vendored egraph,
  i64): `(x * k + c) & -2^s` is `x * k` and `x * k + c` cannot wrap when
  `k` (or `1 << sh`) has at least `s` trailing zeros and `c < 2^s`
  (hashbrown's `calculate_layout_for`). Exact counts together: html
  -0.119%, protobuf -0.013%, blind-sig +0.024% (allocator functions; logged
  as accepted), the rest flat. Tests `pliron-clif-opt/tests/wide128_varshift.rs`,
  `egraph_rules::lowbits_layout_rounding_folds`.
- `PLIRON_WIDE128_MULUNLOCK` (default on since 2026-11-22, `=0` off) — over
  `WIDE128_FNMAX`, when the only `i128` producers left are widening
  multiplies and their `uextend`/`iconcat` operands, `wide128` splits those
  too, so the function holds no `i128` and gets the egraph (lol_html's
  `add_execution_branch`). montgomery keeps `i128` adds and params and is
  left alone. Exact counts: html -0.007%, the rest within noise.
- `PLIRON_EXNCONST=1` (opt-in, 2026-11-22, measured, no default) — step
  `exnconst` near the end: a constant a `try_call`'s exception edge
  passes (a drop flag `edgefwd` moved onto the call) is defined in a cold
  landing block instead of being live across the call. html -0.10%, json
  -0.065%, compression +0.30% (one brotli loop's register assignment),
  pulldown +0.044%. Filetest `exnconst`.
- `PLIRON_XCGU_LEAF_DEPTH` (default `12` since 2026-11-22, `8` the old
  walk) and `_BUDGET` (64) — how deep and wide `xcgu`'s leaf test
  (`PLIRON_XCGU_LEAF`, 100) follows callees. A by-value `Vec::push`
  reaches the allocator through ten levels of unwind drop glue, so
  lol_html's `LimitedVec::push` stayed a call. Exact counts: html
  -0.094%, pulldown -0.057%, protobuf +0.037%, the rest flat.
  `PLIRON_XCGU_COLDPATH=1` (opt-in, measured a loss: html +0.12%): the
  `cold_path` intrinsic needs no body in a copy.
  `PLIRON_STATS_XCGU=<substr>` with `PLIRON_TRACE=pliron::stats` says
  why a function is not copied (`notleaf`, `toobig`, `reject`).
- `PLIRON_XNEED=0` — stage-B release falls back to the full ordinal
  prefix instead of waiting only on the ords that own this CGU's
  bodiless decls (adopt's lookups only read those ords' facts, so
  outputs are identical; the need-based wait just unblocks earlier).
- `PLIRON_DEADUNOPT=0` — callerless retained `xcgu` copies emit through
  `Gate::Always` lowerings only. `PLIRON_EARLYDEAD=0` — also marks
  them before the iropt passes so `bodied`/`opt_body` skip them too
  (default-on; marked bodies emit rawer, so object bytes differ;
  disabled under `PLIRON_OPT_FNS`).
- `PLIRON_CGU_MEMCAP=<MiB>` (opt-in) — memory-pressure throttle on the
  CGU pool: a stage-A job is admitted only if current footprint plus the
  committed growth of running jobs plus its own estimate stays under the
  cap. Deadlock floors: one job always runs, and an ordinal a parked
  stage-B job waits on is exempt. macOS only (`footprint_mib`).
- `PLIRON_CGU_IOPS=<ops>`, `PLIRON_CGU_AOPS=<ops>` (opt-in, 2026-12-21)
  — `PLIRON_CGU_INFLIGHT`/`ACAP` weighed by the ops counted at submit.
  `submit` waits while the CGUs in flight hold more than `IOPS` ops;
  a stage-A job starts only while the started jobs stay under `AOPS`
  (same floors as `MEMCAP`). Output is byte-identical at every setting
  (the `pardet` leg `ops1_16`). Neither saves memory at the default's
  wall time: `IOPS=150000` gives syn 502 -> 485 MiB for 2.62 -> 2.85 s,
  as a lower `INFLIGHT` would (`docs/history/2026-12-21-compile-mem-fix.md`).
- `PLIRON_JEDECAY` (default on since 2026-12-21, `=0` off;
  `pliron-cfg/src/jearena.rs`) — when codegen starts, every jemalloc
  arena's dirty and muzzy decay is set to `PLIRON_JEDECAY_MS` (0). Each
  CGU's `Context` is built on rustc's main thread, whose arena kept freed
  pages for 10 s, past the end of the compile. MEM geomean (memprobe,
  14 inputs) 1.089x -> 1.008x. CPU from -0.7% to +1.3% per crate (page
  faults: minor faults +3% on big crates); 100 ms already keeps nearly
  all the retention. `PLIRON_JEPURGE=1|2` (opt-in): purge every arena
  when a CGU finishes stage B (`2`: also when lowering frees its
  `Context`); it saves much less than decay 0. **On Linux** rustc's
  jemalloc has no prefix and does not export `mallctl`: the backend
  reads it from `/proc/self/exe`'s `.symtab` and uses it only when that
  table's `malloc`, at the executable's load bias, is the global `malloc`
  (`PLIRON_JEELF=0` off, as it was before 2026-12-22: then every
  jemalloc knob is a no-op there). x64 MEM 1.306x -> 1.138x on six
  inputs, CPU +4.5% geomean (minor faults 2-3x), wall +0.3%
  (`docs/history/2026-12-21-compile-mem-fix.md`, "Linux x86-64").
- `PLIRON_BUFPOOL` (default on since 2026-12-23, `=0` off; output-neutral)
  — `EMap`/`ESet` buffers of 32 KiB and up go to a per-thread pool on drop
  and come back on growth, released at the end of each function
  (`pliron-clif-opt/src/bufpool.rs`; at most `PLIRON_BUFPOOL_MB`, 64).
  With the backend arenas purging at once (`PLIRON_JEARENA_DECAY=0`), each
  dropped table gave its pages back and the next one faulted them in again.
  With the spare egraph tables (vendored, unconditional) and regalloc2's
  dense `postopt` columns: rg minor faults 2.35M -> 1.88M, insn:u -0.9%.
  `PLIRON_JEARENA_EPOCH=1` with `PLIRON_JEARENA_DECAY=-1` (measurement
  probe): a thread purges its own arena after each function job and CGU
  stage, which bounds what table reuse can reach (rg 0.78M faults, CPU
  -13%, RSS +3..9%). `clif-check`'s `PLIRON_ALLOCSTATS=1` has a column for
  bytes in blocks over 32 KiB (`PLIRON_ALLOCSTATS_SORT=big`).
  `docs/history/2026-12-23-table-reuse.md`.
- `PLIRON_JEARENA_EPOCH` (default on since 2026-12-23, `=0` off) and
  `PLIRON_JEARENA_DECAY=100` (default since then, was 0) — the backend's
  worker arenas keep freed pages 100 ms and each thread purges its own
  arena after every function job and CGU stage (`jearena::purge_epoch`):
  pages are reused inside a job, returned between jobs.
  `PLIRON_JEARENA_EPOCH=0 PLIRON_JEARENA_DECAY=0` is the old setting.
  Linux x86-64 roster (9 trees, exact): insn:u unchanged, insn:k -19.0%
  geomean (rg -40.6%, image -42.4%), minor faults -22.7% (rg -48.1%),
  peak RSS +0.3% (rg +2.8%), `.text` identical; polars faults -46%.
  macOS roster RSS +1.4% (rg +8.0%). Decay 100 alone was macOS rg
  RSS +19%, the purge alone (decay -1) Linux rg +9%.
  `docs/history/2026-12-23-decay-flip.md`.
- `PLIRON_JT_ROUNDS=<n>`, `PLIRON_JT_TAIL=<k>` (measurement probes,
  2026-12-23, no default) — jumpthread's fixpoint at most `n` rounds
  (default 8), or stop from the third round once a round changed fewer
  than one thing per `k` blocks. Large functions always ran all 8 rounds,
  one edit each, for a full rescan per round (the step's superlinearity
  with each phase's own ~n^1.3). `ROUNDS=3`: polars_core insn:u -0.46%,
  clcg weighted instructions +0.10%, clcg pipeline time within noise
  (later steps absorb it); `TAIL=64` -0.29% / +0.28%.
  `docs/history/2026-12-23-inliner-cost.md`. `PLIRON_JT_DIRTY=1`
  (opt-in, measured, no default): after the first round, jumpthread's
  `round` scans only the blocks next to an edit since its last call. Not
  exact (a fold elsewhere can open a thread it no longer sees): std 31,
  clcg 88 functions change, weighted +0.41% / +0.14%; polars_core insn:u
  -0.17%; clcg pipeline time within noise (the later rounds' cost is in
  domcond, ifconv, deadp and bypass, not the scan).
  `docs/history/2026-12-23-invoke-tags-jtdirty-census.md`.
- `PLIRON_LOWERFREE_DBG` (default on since 2026-12-23, `=0` off; native)
  — `PLIRON_LOWERFREE` in a `-g` build too: the variables' constant pieces
  are read before the `Context` goes and each function's variable slots
  before its CLIF body is shed, so DWARF does not hold either. ripgrep's
  `rg` crate (`debug = 1`) peak RSS 868 -> 781 MiB, objects byte-identical
  (stanza `lowerfree`, `-g` leg); `docs/history/2026-12-22-popular-crates.md`.
- `PLIRON_DBGCOMPACT` (default on since 2026-12-23, `=0` off; `-g`) — after
  the IR passes, `dbg::compact` keeps only the source locations an op,
  block, decl or variable piece names (with their `inlined_at` chains),
  renumbers them in order and drops the intern map: most of what
  `DbgInfo::inline_at` made belongs to deleted copies. ripgrep's `rg`
  crate: 1.29M -> 440k locations (about 100 -> 10 MiB of tables), peak
  RSS 696 -> 687 MiB (the peak is in the IR passes), objects
  byte-identical (stanza `dbgcompact`). Since 2026-12-23 lowering also
  puts a `-g` function's srclocs on base 0: Cranelift stores them as
  offsets from the first, and an id one below it was the "none" offset
  (`lower::set_dbg_srcloc`).
- `PLIRON_MEMFAST_STRIDE` (default on since 2026-12-21, `=0` off) — a
  runtime-size copy whose size is a known multiple of a stride (`len *
  size_of::<T>()`; `clif_stride` in `lower.rs` reads it from the size's
  CLIF) keeps only the inline tiers that hold a multiple of it: over 32
  bytes no tier is left and the copy is the plain libc call (a `small`
  site keeps its inline `n == 0`). Sizes a dropped tier covered still
  reach libc, so a wrong stride costs speed only;
  `PLIRON_MEMFAST_STRIDE_FORCE=<s>` claims `s` everywhere (stanza
  `memstride`). ctime -20.3 KB, SIZ 1.142x -> 1.136x; held-out exact
  counts flat. `PLIRON_TRACE=pliron::memfast=debug` prints one census
  line per copy site (count, cycle, stride)
  (`docs/history/2026-12-21-memstride.md`).
- `PLIRON_MEMFAST_BARE` (default on since 2026-12-22 except on x86-64,
  `=0` off, `PLIRON_MEMFAST_BARE_X64=1` on there) — a
  runtime-size copy site without the small tiers (outside loops, in a
  function over `MEMFAST_SMALLFN` ops) is the plain libc call, as LLVM
  emits, not `[16, 32]` inline ahead of it. ctime 14 inputs -9.2 KB,
  held-out exact rust-json -0.07%, the rest within noise. On x86-64 it
  is mixed (appbench toml +0.34%, syn +0.15%, hashbrown -0.63%).
  `PLIRON_MEMFAST_DROP=<mask>` (measurement probe) drops compact tiers at
  sites outside cycles (1 `[1,3]`, 2 `[4,7]`, 4 `[8,15]`, 8 `[16,32]`):
  each costs 0.1-0.8% on json/protobuf/pulldown/html
  (`docs/history/2026-12-22-memcpy-frontier.md`).
- `PLIRON_MEMFAST_LEAF` (default `1` since 2026-12-22, `=0` off, `=2`
  also in loops; aarch64 with FASTCC; B5) — after the pipeline, a copy whose inline size tiers survived
  becomes a call to a per-CGU frameless leaf helper
  (`__pliron_copy_leaf`, `n <= 2k`; libc above). `pliron_clif_opt::
  copyleaf` interprets the tiers for every size and rewrites only what
  checks; a CGU defines the helper only with `PLIRON_MEMFAST_LEAF_MIN`
  (2) sites, counted in FASTCC's first phase. `=1` sites outside loops,
  `=2` all. 12 native ctime inputs -3.5 KB / -5.1 KB; held-out json
  +0.001%, html +0.012% (a call costs about two instructions more than
  the tiers inline: the floor), blind-sig -0.05%. Outlining at lowering
  lost 4-8% (most sites fold to constant sizes later).
  `PLIRON_TRACE=pliron::copyleaf=debug` names each refusal. Stanza
  `copyleaf`.
- `PLIRON_BUNROLL_BODY=<insts>` — `bunroll` per-body inst cap
  (default 48). ~200 exposes memcpy'd chunk loops to `loadfwd`'s
  source-copy rule; costs .text on big crates.
- `PLIRON_WASM_DIV64` (default on since 2026-12-21, `=0` off) — on a
  target with no one-instruction i64 multiply-high (`Target::mulhi64`
  false: wasm32), an i64 `udiv`/`urem`/`sdiv`/`srem` by a constant that
  `divconst` cannot narrow to i32 stays a division (`divconst`, and the
  egraph's `arithmetic.isle` rules through the per-thread
  `cranelift_codegen::pliron_set_div64_keep` the pipeline sets). The
  magic multiply's `umulhi.i64` is ~60 wasm ops; LLVM keeps `i64.div_u`.
  dragon's `div_2pow10` (113 `u64 / 10^9` a `format_exact` call): wasm
  strwork +8.2% -> +2.3% vs LLVM, other kernels flat. Exact executed wasm
  ops: `wasm-interp --trace` (see the history note). Test
  `pliron-clif-opt/tests/wasm_div64.rs`;
  `docs/history/2026-12-21-wasm-strwork-div64.md`.
- `PLIRON_WCOAL_VAL` (vendored waffle, default on since 2026-12-21, `=0`
  off) — edge-copy coalescing at value level. Waffle merged an edge
  argument's local with its parameter's only when the two *locals* did not
  interfere. A local holds every value the freelist packed into it, so of
  11,748 conflicting transfers in the wasm bench build only 162 were real
  lost copies. Now one of the two values moves into the other's local,
  or both into a fresh one, when no value overlapping it sits there. The
  wasm bench module goes 109,434 -> 108,023 B, `tests/wasm/real.sh`
  178,493 -> 175,574 B, run time within noise (hashmap +1.5% is placement:
  TurboFan code the same size). `PLIRON_WASM_COALSTATS=<file>` appends
  the counters per module (copies, merges, interference causes, moves,
  refusals). `vendor/waffle/PLIRON_PATCH.md`;
  `docs/history/2026-12-21-wasm-module-size.md`.
- `PLIRON_WBACKBRIF` (vendored waffle, default on since 2026-12-21, `=0`
  off) — stackify
  closes a loop with `<header moves>; br_if H` and falls through to the
  exit, as LLVM does, instead of `br_if exit; <moves>; br H`. The moves
  then also run on the way out, so the rewrite is taken only where the
  locals they write are dead on the exit path (exit edge arguments,
  rematerialized ones followed to their operands, and localify's live-in
  set of the exit block). Wasm bench module 107,379 -> 106,554 B (`br` to
  a loop 303 -> 50, LLVM 46), real.sh 175,574 -> 174,410 B, run time
  within noise. `PLIRON_WBACKBRIF_LIMIT=N` bisects; the COALSTATS line's
  last column counts rewrites. Test `vendor/waffle/tests/wcoal_edge.rs`
  `back_edge_brif_random_cfgs`; `docs/history/2026-12-21-wasm-real-size.md`.
- `PLIRON_WTHREAD` (vendored waffle, default on since 2026-12-21, `=0`
  off) — branch
  threading on stackify's finished tree: every `br`/`br_if`/`br_table`
  label moves to the outermost label that is the same place (a block's
  end followed by `br k` or by an enclosing end), and a tail `br` to where
  the body falls anyway goes; wpeep's elision then drops the blocks nobody
  names. Typed `if`s are opaque. Wasm bench module 106,554 -> 105,660 B,
  real.sh 174,410 -> 172,693 B, run time within noise. COALSTATS counts it
  (last column). Test `vendor/waffle/tests/wcoal_edge.rs`
  `branch_threading_random_cfgs`. It exposed a wpeep `btr` bug (an `if`'s
  end reached by falling off its first arm was taken for dead code, and a
  `continue` after it deleted; `chars_alpha` returned 0 under
  `PLIRON_WBRIF=0`), fixed in `a6d7c13c`
  (`docs/history/2026-12-22-wasm-size-pure-wins.md`).
- `PLIRON_WBRIF=lean` (vendored waffle, the default since 2026-12-22;
  `=all` or `=1` the full rewrite, `=exit`, `=loop`, `=0` off) — the
  `if`/`else` -> `block`+`br_if` rewrite only inside loops and on the guard
  of a loop (one arm with no code, a `loop` in the other: `fib`'s `n < 2`).
  Bench 105,628 -> 104,543 B, real.sh 170,751 -> 169,352 B, kernel times
  unchanged; `=0` and `=exit` lose hmget, hashmap and fib, `=loop` fib.
  Test `wcoal_edge::wbrif_modes_random_cfgs`.
- `PLIRON_WASM_DIV32`, `PLIRON_WASM_IFARM` and `PLIRON_WTREE_EFFECT`
  (vendored waffle) (default on since 2026-12-22, `=0` off; wasm byte
  waste, `docs/history/2026-12-22-wasm-waste.md`). `DIV32`: i32 and
  narrower divisions by a constant that is not a power of two stay
  `i32.div_*`/`rem_*` (egraph `apply_div_const_magic_u32/s32` rules and
  `divconst`, through `cranelift_codegen::pliron_set_div32_keep`; about ten
  ops each otherwise); `divconst` deletes a dead kept division. `IFARM`
  (wpeep `ifarm_round`): `i32.const 0; i32.ne` and `eqz; eqz` ahead of
  `if`/`br_if`/`select` go, an empty `else` goes, an empty then arm is
  flipped by inverting the condition. `WTREE_EFFECT`: a single-use call,
  division or `global.get` sits in its consumer's tree when only pure ops
  lie between (as loads already did). Together: bench 103,048 ->
  102,102 B (1.036x), real.sh 166,723 -> 165,162 B (1.169x), times within
  noise. Tests `pliron-clif-opt/tests/wasm_div32.rs`, `pliron-wasm`
  `ifarm_*`, `vendor/waffle/tests/tree_effect.rs`. `br` before `end` is
  not waste (none target the fallthrough; the excess is join layout).
- `PLIRON_WDCE` and `PLIRON_WIVREBASE` (vendored waffle, default on since
  2026-12-22, `=0` off; `docs/history/2026-12-22-wasm-edge-copies.md`).
  `WDCE` (`waffle::passes::dce`): waffle had no dead code elimination and
  emits every instruction, so an unused pure value (a `p + k` that `waddr`
  folded into a load offset) was computed into a local nobody read.
  `WIVREBASE` (`passes::ivrebase`): reads of a loop parameter below its
  step (`p + C`, `p == C`, all of them) use the stepped value, so the back
  edge's copy coalesces. Bench 102,102 -> 101,422 B (1.029x), real.sh
  165,162 -> 163,459 B (1.157x), times within noise. Tests
  `vendor/waffle/tests/wcoal_edge.rs` `dce_random_cfgs`,
  `iv_rebase_random_cfgs`. The remaining edge copies are real overlaps
  (the coalescer's 2,010 refusals are all `direct`); `set; set` chains
  are parallel copies, the same size as sequential ones.
- `PLIRON_LDMERGE_MASK` (default on since 2026-12-21, `=0` off) — `ldmerge`
  walks through a constant `band` that clears no bit the `bor` tree under
  it can set: slotprom builds `u32::from_be_bytes([c[4i], ..])` in a
  promoted word as byte inserts with lane-clearing masks. real.sh sha256
  30 `i32.load8_u` -> 0 (`-270 B`); native has the shape too (a
  `from_le_bytes` copy: 30 `ldrb` + 15 `ldrh` -> 16 `ldr`) but no held-out
  binary changes. Filetest `ldmerge_mask`.
- `PLIRON_WASM_DATAMERGE` (default on since 2026-12-21, `=0` off; read by
  `pliron-wasm-ld`) — rustc's anonymous constants (`__rcg_alloc.N`, flagged
  `MERGEABLE` in `pliron.link`) with the same alignment, bytes and
  relocation targets share one address (`tools/pliron-wasm-ld/src/
  datamerge.rs`; targets compared by class, so `Location`s merge with
  their file names). real.sh 172,423 -> 170,751 B (each CGU had its own
  copy of every panic path); `PLIRON_WASM_LD_VERBOSE=1` prints the count.
  Native has the same duplication (regex 5.9 KB of repeated `.rs` paths,
  LLVM 0.55 KB): not addressed. Test `tools/pliron-wasm-ld/tests/
  datamerge.rs`.
- `PLIRON_COUNT_SWAP`, `PLIRON_BCHECK_FOLD_REVSUB`,
  `PLIRON_LOADPRE_LOOPGUARD` (default on since 2026-12-21, `=0` off) —
  `slice::reverse` vectorizes. `loopidiom::count` swaps the stay
  predicate when the iv is the right operand (`n > i`; `loopvec` bailed).
  `bcheck` folds the reversed index's tautological check
  `(n-1)-(i+k) u< n` instead of only skipping versioning. `loadfwd`'s
  load PRE carries a load onto a back edge only from inside that header's
  loop. sortw native 1.305x -> 0.908x LLVM instructions (cycles 1.094x ->
  0.941x), sieve 0.793x -> 0.747x; held-out callgrind blind-sig -0.25%,
  the rest within ±0.02%; wasm geomean 0.902 -> 0.897 (strwork +1%:
  `mul_pow2`'s zero fill became `memory.fill`). Tests
  `loopvec_revswap.rs`, `loadpre_loopguard.rs`;
  `docs/history/2026-12-21-sortw-reverse-vec.md`.
  `PLIRON_COUNT_SWAP_ONEEXIT` (default on since 2026-12-21, `=0` off)
  limits the swap to loops with no other live exit: the swap also let
  loopvec convert early-exit slice-equality loops over two-field structs
  (regex-syntax +2.3% bytes, `docs/history/2026-12-21-memstride.md`).
  Also there:
  `bench/wasm/run.mjs`'s even-count median averages the middle two, and
  `WASM_PER=1` prints each perturbed copy (parse_only is bimodal on the
  4-byte pad).
- `PLIRON_VEC_LOADFWD` (default on since 2026-12-20, `=0` off; not on
  x86-64 since 2026-12-21, `PLIRON_VEC_LOADFWD_X64=1` turns it on there)
  — loadfwd forwards scalar loads from 128-bit vector stores
  (`extractlane`) and builds vector loads from scalar stores. Measured on
  wasm32 (`wasmsimd` -454 B, `docs/history/2026-12-20-wasm-simd-loadfwd.md`).
  On x86-64 tiny-skia's lowp stages ran 1.240x LLVM's instructions with
  it, 0.867x without; 8-app geomean 1.040x -> 0.993x, no app worse,
  `.text` -56.5 KB, ctime -10.1 KB. aarch64 held-out `=0` is mixed within
  0.7% (html -0.66%, compression +0.14%), so it stays on there
  (`pipeline::vec_loadfwd_target`, `docs/history/2026-12-21-x64-rerating.md`).
- `PLIRON_IDIOM2=1` (opt-in, 2026-12-21, measured mixed) — step
  `loopidiom2` after `bcheck`: `loopidiom` again ahead of `loopvec`. The
  first run bails on a fill loop that still passes its invariant base and
  end around the back edge ("loop def in edge arg"); `cparm` (inside
  `ifconv2`) drops them before this point, and without the second run
  loopvec took the loop. `vec![None; n]` of a type without `IsZero`
  (regex-automata's `create_captures`, `Captures::matches`) became a
  512-byte store loop with tails; LLVM emits `__rust_alloc_zeroed` or a
  `memset`. ctime -8.5 KB (regex-automata -8.3 KB, SIZ 1.1332 ->
  1.1320); held-out macOS instructions blake3 -0.20%, protobuf -0.13%,
  pulldown -0.10%, but blind-sig +0.24%, json +0.17%, html +0.10% (short
  fills now pay the call). Test `pliron-clif-opt/tests/loopidiom2_fill.rs`;
  `docs/history/2026-12-21-x64-rerating.md`.
- `PLIRON_IVPTR_X64IDX`, `PLIRON_X64_TWOADDR_F` (default on since
  2026-12-22, x86-64 only, `=0` off) and `PLIRON_X64_SUAMODE_LEA=1`
  (opt-in, x86-64; appbench-ext attribution,
  `docs/history/2026-12-22-x64-appbench-ext-attrib.md`).
  `IVPTR_X64IDX`: in step `ivptr`, when two or more pointer header
  parameters step by one element of a shared index (`p = base + i*s`,
  `s` in 1/2/4/8), they are dropped for `base + (i << log2 s)` at the
  header top, so every access is `(base, i, s)` (`ivptr::run_index`):
  `ivptr`/`ivdown` were tuned on aarch64 (post-index bumps) and left
  num-bigint's `montgomery` three induction variables on x86-64, where
  LLVM keeps one index. `TWOADDR_F` (vendored x64 lowering): a vector
  `fadd`/`fmul` whose lhs is an unaligned load keeps the load as the tied
  operand under SSE (the stock swap made it the memory operand, which SSE
  cannot fold unaligned, and copied a live-on rhs first:
  `movdqu; movdqa c, t; mulpd`), and a scalar or vector one ties to the
  operand that dies here. `SUAMODE_LEA` (vendored): a use as `iadd v, K`
  does not make `SUAMODE` refuse folding `v = a + b` into an access
  (the add's own `lea` folds it). Linux 8-app + appbench-ext exact
  instructions: `IVPTR_X64IDX` bigint_modpow -7.32%, the 8 apps
  byte-identical; `TWOADDR_F` fft_f64 -1.42%, hashbrown_100k -0.63%,
  none worse; `SUAMODE_LEA` bigint -3.53%, hashbrown -0.77%, serde_json
  -0.28%, but regex_search +0.54% (PikeVM `search_imp`): not for
  default. `PLIRON_X64_SELCARRY` (default on since 2026-12-22, `=0` off;
  vendored x64 lowering; petgraph -0.74%, hashbrown -0.57%, regex -0.16%):
  `select (icmp uCC a, b), x, x + 1` (or `b + k`, `b + k + 1`) is `cmp;
  adc`/`sbb` on `x`, LLVM's form of `BinaryHeap`'s sift-down
  (`docs/history/2026-12-22-x64-appbench-ext-attrib.md`, test
  `pliron-clif-opt/tests/x64_selcarry.rs`). The two defaults together:
  bigint -7.32%, fft -1.42%,
  hashbrown -0.26%, nothing worse. Tests `pliron-clif-opt/tests/ivptr.rs`
  (`x64_index_mode_*`).
- `PLIRON_UNROLL_GUARD_X64` and `PLIRON_PUNROLL_COUNTED_VEC_X64` (default
  on since 2026-12-22, x86-64 only, `=0` off; `PLIRON_UNROLL_GUARD=1` /
  `PLIRON_PUNROLL_COUNTED_VEC=1|2` on any target). `UNROLL_GUARD`:
  `unroll`'s trip walk keeps a branch it cannot decide when the other side
  only traps (a bounds check against a length it does not know), with a
  trapping block of its own per copy, and unrolls the rest (rustfft's
  `for chunk in 0..4` under `chunks_exact(15)`: the iterator's `None`
  join hides that the chunk is 15 long). `COUNTED_VEC`: `punroll` unrolls
  a counted loop of unknown length whose body works on float vectors
  (`=2` any vector: fixedbitset's short `loopvec` loops, petgraph
  +2.68%). appbench-ext fft_f64 exact instructions: -1.62% / -3.23%,
  -4.85% together (1.274x -> 1.212x LLVM); no other function a workload
  runs changes (hashbrown/petgraph moves are placement). Tests
  `pliron-clif-opt/tests/unroll_guard.rs`, `punroll_counted_vec.rs`;
  `docs/history/2026-12-22-x64-appbench-ext-attrib.md` §7.
- `PLIRON_STEPSINK=1` (opt-in, vendored Cranelift compile path,
  2026-12-22) — a loop step `s = p +- k` that a block passes on an edge
  moves down to its first use when every read of `p` comes before it,
  counting a scaled-index read (`p * 8`, `base + p`) at the last access
  that folds it into an amode. For functions the egraph skips (a live
  `i128`: num-bigint's `mac_with_carry` in `montgomery`), where
  `Range::next`'s `i + 1` stays at the top of the body and costs `lea`
  into a second register plus a back-edge `mov` on x86-64. Alone: bigint
  unchanged (with `indvars2` on, the step is a pointer step),
  hashbrown -1.50%; with `PLIRON_INDUCT2=0` bigint -7.64% (1.150x ->
  1.062x LLVM) but lz4 +3.73%, so neither is a default. Test
  `carbon_x64_parity::step_sink_moves_a_loop_step_below_its_folded_reads`;
  `docs/history/2026-12-22-x64-appbench-ext-attrib.md` §8.
- `PLIRON_INDUCT2_SHARED_X64` (default on since 2026-12-22, x86-64 only,
  where it was measured, `=0` off) and `PLIRON_INDUCT2_SHARED=1|0` (the
  same on every target with scaled addressing, set either way it overrides
  the `_X64` default; aarch64 not flipped: no held-out run) —
  `indvars` leaves `base + i*{1,2,4,8}` (memory only, or
  passed out of the loop) in `(base, i, K)` form even when a pointer would
  evict `base`, if another array indexed by the same `i` keeps its form:
  the index register stays anyway, so the pointer is a second induction
  variable, which `ivrefold` later rebased on the index (`base` back in the
  loop, end test `base + off + 8 <u end`: two `lea`s a trip on x86-64).
  num-bigint `montgomery`'s `a[i]`/`b[i]` limb loop. x86-64 exact
  instructions: bigint_modpow -3.82%, hashbrown_100k -1.32%, the other
  eleven unchanged (lz4, the case for `indvars2`, too); with
  `PLIRON_STEPSINK=1` bigint -7.31% (petgraph +0.11%). aarch64 corpus:
  std unchanged, clcg weighted -0.05%. Tests `tests/indvars_shared.rs`,
  `tests/indvars_shared_x64.rs`;
  `docs/history/2026-12-22-x64-appbench-ext-attrib.md` §9, §10.
- `PLIRON_EGSAFE_I128` (vendored Cranelift, default on since 2026-12-22
  with `POSTINC_NEZ`, `LOOPVERSION_UB`, `RETEST_SEL`, `MULHI_ONEUSE`
  below, `=0` off) — the egraph
  (pipeline and compile path) also takes functions with a live scalar
  `i128`; `PLIRON_EGSAFE_LIVE` still skips wider values and vectors over
  64 lanes. The skip was conservatism: no rule mis-handles `i128` (41,140
  aarch64 corpus functions replay clean under `PLIRON_VERIFY=full`). The
  `ireduce` push-down (`extends.isle`) takes a source wider than 64 bits
  only when it has no other use (`pliron_reduce_push_ok`; otherwise the
  live wide value runs next to its narrow copy: montgomery +34%). With `PLIRON_LFTR_KEEP=1
  PLIRON_POSTINC_NEZ=1 PLIRON_INDUCT2_SHARED=1`: bigint -6.59%,
  hashbrown -2.24%, lz4 -0.40%, regex -0.15%, petgraph +0.35%, `.text`
  -8.6 / -6.1 KB; aarch64 std weighted +0.29% (core's `Big64x20::mul_digits`
  gets a two-header outer loop: one extra end test a digit, weighted 8x by
  the static depth model). The flip, with the four readers below (§12):
  x86-64 bigint -3.13%, petgraph -2.24%, lz4 -0.25%, regex -0.15%;
  aarch64 held-out blind-sig -0.92%, compression +0.016% (accepted), the
  rest within 0.004%; clcg weighted -7.66%. `PLIRON_LFTR_KEEP`
  (vendored egraph, default on for an x86-64 build since 2026-12-22, `=0`
  off, `=1` on any target): the `a + k == b + k` cancels leave a loop test
  on a stepped register against a hoisted `n + k` (`postinc_ne`'s, which
  every egraph undid: `lea; cmp; mov` on the back edge); hashbrown -0.65%
  alone. `PLIRON_POSTINC_NEZ=1` (opt-in): `postinc_ne` also reads an entry
  guard `n != 0` as `0 <u n` (the egraph's form of it); default on since
  2026-12-22, `=0` off. Tests
  `carbon_x64_parity::{egsafe_i128_keeps_the_low_limb_on_the_wide_multiply,
  egsafe_i128_narrows_a_single_use_truncated_product,
  lftr_keep_leaves_the_loop_test_on_the_stepped_register}`; §9 of the same
  history file.
- `PLIRON_MULHI_ONEUSE` (vendored egraph), `PLIRON_LOOPVERSION_UB`,
  `PLIRON_RETEST_SEL` (default on since 2026-12-22 with `EGSAFE_I128`,
  each `=0` off) — the three places where an
  egraph ahead of a pass (`EGSAFE_I128`) left a form the pass did not read.
  `MULHI_ONEUSE`: the open-coded `umulhi`/`smulhi` rules take only a wide
  `imul` nothing else reads (a shared `u64 x u64 -> u128` product kept
  both multiplies: wasm `__multi3` 6 -> 8 `i64.mul`). `LOOPVERSION_UB`:
  `loopversion`'s trip bound reads `select (a <u b), a, b` (a min) and
  `band x, K` (`((p + n*8) - p) >> 3` after the egraph), so
  num-bigint-dig's `montgomery` limb loop is versioned again on aarch64.
  `RETEST_SEL`: `retest` folds a `select` whose compare the dominating
  `eq`/`ult` chain decides, and the cascade folds to one `select` again
  (petgraph's `BinaryHeap` sift-down). Tests `egraph_rules::mulhi_oneuse_keeps_a_shared_wide_product`,
  `loopversion::diagonal_egraph_form_*`, `tests/retest_sel.rs`;
  `docs/history/2026-12-22-x64-appbench-ext-attrib.md` §12.
- `PLIRON_DDUP_ALLLATCH=1` (opt-in, 2026-12-22, measured mixed) —
  `mergechain`'s `dispatch_dup` copies a loop header into its latches only
  when every back edge gets a copy. A copy into the latches that end in a
  `jump` but not into a `continue` latch that ends in a `brif` gives the
  loop a second header (core's `Big64x20::mul_digits` under
  `PLIRON_EGSAFE_I128=1`: 3,182 -> 25,749 weighted; with the knob 3,409).
  aarch64 static weighted std -2.84%, clcg -6.43%; x86-64 exact
  instructions hashbrown -0.92%, petgraph -0.55%, but regex +1.27%,
  tiny_skia +0.38%, serde_json +0.34%, lz4 +0.34%. Test
  `tests/ddup_alllatch.rs`;
  `docs/history/2026-12-22-x64-appbench-ext-attrib.md` §11.
- `PLIRON_BUNROLL_UB`, `PLIRON_CMPCANCEL_SUB` (default on since
  2026-12-21, `=0` off) — `bunroll` fully unrolls a count-down loop that a
  dominating fact bounds (`len <= 8` ahead of `from_str_radix`'s
  unchecked digit loop: LLVM's `-unroll-max-upperbound`, at most 12
  visits, the last copy's exit a jump). `cmpcancel` turns `(p - a) == b`
  with `a`, `b` loop-invariant into `p == a + b` (the end pointer that
  `cparm`'s merged len/ptr param lost). Native `parse_only` 1.094x ->
  0.925x LLVM instructions, `strwork` -3.2%, held-out within ±0.01%, wasm
  module byte-identical. Tests `pliron-clif-opt/tests/parse_digits.rs`;
  `docs/history/2026-12-21-parse-only-attrib.md`.
- `PLIRON_RANGEFOLD_EARLY` (default on since 2026-12-21, `=0` off) and
  `PLIRON_ALIGN_JMPFT=1|2` (vendored Cranelift, opt-in, measured mixed)
  — step `rangefold0` runs `rangefold` ahead of `ifconv2` and keeps the
  result only when two intervals merged (`'a'..='z' | 'A'..='Z'` →
  `(c | 32) - 97 u< 26`; a lone interval stays a chain for `bittab`).
  Apple cores retire two conditional branches a cycle, and
  `chars_alpha`'s letter path took four: 5.99M -> 4.84M cycles per op
  (LLVM 5.43M). `ALIGN_JMPFT`: a loop head is not padded when its layout
  predecessor is an in-loop block that only jumps into it (`=2` pads
  that block instead). Tests `rangefold_early.rs`, `align_jmpft.rs`;
  `docs/history/2026-12-21-chars-alpha-attrib.md`.
- `PLIRON_SELCHAIN_EARLY`, `PLIRON_SELEQ_EXT` (default on since
  2026-12-21, `=0` off) —
  `clifpeep` folds `select c, (x + a), (x + b)` to `x + select c, a, b`
  before the mid-pipeline egraph shares `x + a` between the arms (the late
  `selchain` step did it until that egraph went default), and `sel_eqchain`
  decides an arm that is a compare as a value (`zext(x+3 == k)` is 0 where
  `x-5 == k`), with `zext(b) + K` then `select b, K+1, K` (aarch64
  `csinc`). eqbug's accumulator: `bench/run.sh` +17.5% -> +11.4% against
  LLVM, the kernels' other code unchanged; std 6 functions change.
  Tests `pliron-clif-opt/tests/selchain_early.rs`;
  `docs/history/2026-12-21-eqbug-selchain.md`.
- `PLIRON_PUNROLL_SEARCH=1` (opt-in) — `punroll` also group-unrolls
  search loops (a data exit into warm code: `position`, `any`,
  `take_while(..).count()`). Off by default without a measured trip
  count: pulldown-cmark's scanners make a trip or two and paid the
  guard (exact counts: pulldown -0.4%, html-rewriter -0.2% with the
  rule). Counted loops and loops whose other exits are cold unroll
  either way.
- `PLIRON_ELABHOT=1` (opt-in, vendored elaborator) — restore a popped
  loop-stack entry for blocks that dominate the latches of a call-free
  loop; hoists out of one-trip loops (pulldown-cmark +0.5%).
- `PLIRON_WM_KEEPCOUNT=0`, `PLIRON_EXITSINK=0`, `PLIRON_CMPCANCEL_INV=0`,
  `PLIRON_SELKNOWN=0`, `PLIRON_RETEST=0`, `PLIRON_DEADSLOT=0` — the
  byte-scan loop work of 2026-11-13
  (`docs/history/2026-11-13-six-features.md`, "Fourth item"), each
  default on.
- `PLIRON_PUNROLL_COUNTED=1` (opt-in) — `punroll` also group-unrolls
  plain counted loops whose trip count is neither measured nor a
  constant (the default until 2026-11-13; off: rust-protobuf -0.7%,
  html-rewriter -0.4% exact). Under a profile the floor is
  `PLIRON_PUNROLL_MINTRIP` (default 4 average trips);
  `PLIRON_PEEL_MINTRIP` (default 0) is the same for peeling.
- `PLIRON_LOOPROT_MERGE=1` (opt-in) — one latch for a loop with several
  back edges so `looprot` can rotate it. The repro
  (`tests/parity/prog_loop.rs`) is at 11 instructions a skipped state
  (LLVM 12) since `PLIRON_ELABKEEP`, `PLIRON_BUMPEDGE` and
  `PLIRON_WM_WIDE`; exact counts are still mixed (html-rewriter -0.39M,
  rust-json -0.17M, pulldown-cmark +0.78M, regex +0.25M, blind-sig
  +0.29M): regalloc2 rotates registers at the merged latch (see
  `looprot::merge_latches`).
- 2026-11-13 afternoon round (`docs/history/2026-11-13-six-features.md`,
  "Handoff: parity"): `PLIRON_RA2_REHOME` (vendored regalloc2, default
  `2`, `0` off: a value's register in a join-only block follows the
  cheaper side of its edges), `PLIRON_MEMCMPK_EQ=0` /
  `PLIRON_MEMCMPK_CONST=0`, `PLIRON_NEON_PAIRWISE=0` (aarch64 NEON pairwise ops inline), `PLIRON_XCGU_GLUEDEPTH=0` (drop glue free of copy descent
  depth), `PLIRON_SELXOR_SIGN=0`, `PLIRON_PHISIMP_DEADPRED=0`,
  `PLIRON_SROA_FRAGCOPY=<k>` (default 8, `0` off: whole-copied
  aggregates cut into sub-word pieces stay whole) — off switches for
  what is default on. Opt-in: `PLIRON_INLINE_LEAN=<k>` (wrapper
  callees pass the inline score; aarch64 held-out: 32 measured,
  pulldown-cmark +0.21M open; x86-64 has a default since 2026-12-14,
  `PLIRON_INLINE_LEAN_X64`), `PLIRON_VTRUNC_UZP=1` (aarch64 lane narrowing as `uzp1`; fails
  the `simdshift` stanza when on), `PLIRON_PADJUMP=<n>` (vendored Cranelift: jump over alignment
  pads of `n`+ instructions; unmeasured).
- `PLIRON_LICM_GTE` (default on everywhere since 2026-11-17, PARITY
  item 9; `=0` off) — licm hoists a `notrap` load that runs
  on every loop entry (the header's straight line, before any branch,
  call or trapping instruction) without a dereferenceability fact;
  with `PLIRON_INLINE_ONCE=1|3` and `PLIRON_LICM_SLOTPROV=1` (+`NCC` for
  `=1`) hmget goes from +11% to +1..2% against LLVM.
  `PLIRON_LICM_NOPRESS_WASM=1` (opt-in): no `INNERPRESS` cap on wasm32
  (`docs/history/2026-11-16-licm-gte.md`).
- `PLIRON_LICM_INNERPRESS` (default `2`; `=1` the old rule, `=0` off),
  `PLIRON_UNSWITCH_LOOP=0`, `PLIRON_LF_TRIVPHI=0`, `PLIRON_ELABKEEP=0`
  (vendored elaborator), `PLIRON_BUMPEDGE=0`, `PLIRON_WM_WIDE=0`,
  `PLIRON_PROBE_SP=0` (vendored aarch64 emitter) — the 2026-11-13
  parity round (`docs/history/2026-11-13-six-features.md`, "Sixth
  item"): pressure-aware hoisting of outer-loop loads, loop-only
  unswitching, no single-value block params from `loadfwd`'s PRE,
  elaboration keeps the pipeline's hoists, a cursor stepped on the
  edges into the block that only steps it, `webmerge` keeps the wide
  slot of an extended pair, and a stack-probe loop that moves `sp`
  (valgrind).
- `PLIRON_ALLOC_JMP=0`, `PLIRON_VEC_SHORT=0`, `PLIRON_SELXOR=0`,
  `PLIRON_LICM_DOMCOND=0` — off switches for the allocator shim as one
  jump (aarch64), `loopvec`'s short-trip dispatch, the zigzag select
  fold, and the dominated-branch fold ahead of LICM
  (`docs/history/2026-11-13-six-features.md`, "Fifth item").
- 2026-11-16 wasm round (`docs/history/2026-11-16-wasm-night.md`),
  each default on and wasm only (native was not timed):
  `PLIRON_ASSUME_RANGE=0` (`assume(i < CONST)` as an `llvm.assume`
  marker op that `lower.rs` turns into a branch to the unreachable
  trap), `PLIRON_UNREACH_EARLY=0` (`vrp0` + `unreach0` first in the
  pipeline: fold what an assume edge implies, then drop it),
  `PLIRON_UNREACH_PHI=0` (edges that decide a test toward the
  unreachable trap go with their guard: `unwrap_unchecked` on a
  branchy `Option<&T>`), `PLIRON_UNROLL_SYM=0` (full unroll of
  fixed-array pointer loops), `PLIRON_HALFUNROLL=0` (constant-length
  `binary_search` as a select chain), `PLIRON_REVCMP=0` (equal-length
  reverse compares drop the second end test) and `PLIRON_VRP2=0` (a
  second range pass ahead of `egraph2`). `PLIRON_WTREEREMAT_CONDARG=1`
  (vendored waffle) rematerializes arm arguments on their edge again
  (off: parse_only -11% against LLVM); `PLIRON_ARMHOIST=1` is opt-in.
- `PLIRON_FASTCC=0` — off switch for per-callee clobber sets (aarch64
  ELF/Mach-O, default on): a direct call to a function compiled in the
  same object destroys only the registers that function's code writes
  on a path that returns, so the caller keeps values in caller-saved
  registers across it. `PLIRON_FASTCC_NORET=0` counts paths that never
  return too, `PLIRON_FASTCC_HIDDEN=0` limits callees to internal
  linkage. `PLIRON_TRACE=pliron::fastcc` prints one `fastcc-sites` line
  per CGU (what happened to every direct call site); with `=debug` and
  `PLIRON_FASTCC_NORET=0`, `harness/fastcc_check.py LOG OBJECTS...`
  checks every recorded set against the disassembled code. Exact
  counts: pulldown-cmark -0.55%, the other held-out programs unchanged
  (`docs/history/2026-11-13-six-features.md`).
- `PLIRON_PANICSTUB=0` — off switch for shared panic tails (default on,
  native only): the cold `call f(..); trap` tails of one callee in a
  function become one block (.text -0.1..-0.2% on regex and
  rust-html-rewriter, less elsewhere; executed instructions unchanged). `PLIRON_PANICSTUB_STRIP=0` keeps
  each site's `coldargs` wrapper, `PLIRON_PANICSTUB_FWD=0` keeps
  forwarder blocks. Sites on different source lines stay apart when the
  build has line tables.
- `PLIRON_SCOPED_NOALIAS` (default on since 2026-11-24, `=0` off; the
  fuzz sweep it waited for ran on 2026-11-23/24: 2,000+ usable seeds with
  the knob on, no failure, `docs/history/2026-11-23-night.md`): an
  inlined callee's `&mut` param keeps its `noalias` fact for
  the span of the inlined body: a first pipeline step (`scopedfwd`)
  runs `loadfwd` on the function as lowered, where locs reached through
  the param survive stores and calls proven not based on it. The step
  runs only in functions where a probe finds such a loc
  (`PLIRON_SCOPEDFWD_PROBE=0`: wherever there is a candidate), and
  `phisimp` keeps a clone-entry arg only where the fact can be used
  (`PLIRON_SCOPED_PHI_ALL=1`: every `noalias` arg, `PLIRON_SCOPED_PHI_RO=1`:
  `readonly` ones too, `PLIRON_SCOPED_PHI_KEEP=<bits>`: one class).
  Exact counts: rust-protobuf -1.44%, rust-json -0.77%,
  rust-html-rewriter -0.04%, the other five held-out programs within
  0.01% or their noise (`docs/history/2026-11-13-six-features.md`).
  `PLIRON_TRACE=pliron::scopedna` says why candidates drop out;
  `PLIRON_SCOPEDFWD=0` skips the step, `PLIRON_SCOPEDFWD_PRE=0` its load
  PRE, `PLIRON_SCOPED_NCC=0` the `nocapture` relaxation. Corpora
  recorded with the knob on carry the candidates
  (`; diffcheck-facts: scopedna=`), so `clif-check report --check`
  replays the step.
- `PLIRON_LT_PINANCHOR=0` — a lifetime marker is anchored on the last
  instruction lowered before it again, pure ones included (default: the
  anchor steps back over instructions the egraph may move; a
  `stack_addr` anchor that sank below a slot's first writes made
  slotmerge reuse the slot at opt-level 0, stanza `o0std`).
- `PLIRON_INLINE_PAIR=<k>` (opt-in) — callees called from at most `k`
  functions get 2x their callsite limit (the body dies when all sites
  inline, LLVM's last-callsite bonus generalised). Reaches
  pulldown-cmark's `scalar_iterate_special_bytes` at k=2, but the
  held-out A/B is net-negative (regex +8% slower) — `fanin` still
  applies; no promotion path.
- `PLIRON_SRETNC=1` (opt-in) — the sret out-pointer counts as a bounded
  call operand (`CallInfo::sret_nocap`), so slotprom syncs the
  out-slot's covered fields instead of pinning it to memory. Costed
  +1.7–4.7KB .text on regex-syntax for no measured runtime — dormant
  by default.
- `PLIRON_SLOTPROM_EVICT=1` (opt-in) — over `MAX_FIELDS`, evict
  least-accessed slots to fit instead of the all-or-nothing bail. The
  bail doubles as a profitability bound; partial promotion measured
  +5.9KB .text on regex-syntax for no runtime gain.
- `PLIRON_SLOTPROM_EXT=0` — slotprom whole-slot call coverage, i.e.
  revert extent-limited syncs (`nocap` carries per-operand byte
  extents from `arg_extent`).
- `PLIRON_RA2_POSTOPT=<bits>` (default 15 since 2026-11-17, `=0` off; docs/regalloc.md) — regalloc2 post-allocation
  cleanup over the whole CFG: 1 redundant reloads, 2 reloads served
  from a register that already mirrors the slot, 4 redundant spill
  stores, 8 dead spill stores (`vendor/regalloc2/src/ion/postopt.rs`;
  `PLIRON_RA2_POSTOPT_STATS=1` counts). Check with `PLIRON_RA_CHECK=1`.
- `PLIRON_RA2_SRCVREG` (default on since 2026-11-17, `=0` off; docs/regalloc.md) — a block-parameter move is labelled
  with the branch argument's vreg, so a constant passed to a spilled
  parameter is rematerialized instead of loaded from its own spill
  slot (stack loads -3.5..-4.3% on three held-out binaries).
- `PLIRON_RA2_REGION` (default `1` since 2026-11-18, `=0` off) and
  `PLIRON_RA2_SPILLHOIST` (default on, `=0` off) — regalloc2 region
  splitting by an exact min-cut over the bundle's blocks per candidate
  register (LLVM's `tryRegionSplit`/`SpillPlacement`; `vendor/regalloc2/
  src/ion/regionsplit.rs`, knobs `_CAP`, `_K`, `_RATIO`, `_MAX`, `_MAXB`),
  and one spill store at the definition instead of one per split point
  (`spillhoist.rs`). Exact counts of the flip: compression -3.14%,
  pulldown -1.04%, regex -0.87%, html-rewriter -0.67%, protobuf -0.54%,
  json -0.20%, blake3 +0.012%. Spillhoist skips block-parameter edge
  stores (with `SRCVREG` those are labelled with the branch argument;
  deleting them failed smoke's `neonpair` checker). `PLIRON_RA2_REGION_TIE=1`
  (opt-in) prefers, among equal gains, the register free in more blocks.
  `PLIRON_RA_EXPLAIN` prints `region` lines; `clif-check vcode` honours
  it. Stanzas `regionsplit`, `neonpair` (with `PLIRON_RA_CHECK=1`).
  `PLIRON_RA2_REGION_CAP` default `2` since 2026-11-18 (was 1):
  pulldown −64k, blind-sig −40k, html −34k non-nop (copies=2);
  compression +7k (+0.017%).
- `PLIRON_X17` (default on since 2026-11-18, aarch64; `=0` off) — x17
  allocatable. Callgrind non-nop: blind-sig −0.16%, pulldown −0.10%,
  protobuf −0.08%, compression +0.004%.
- `PLIRON_RA2_REMATW` (default `7` since 2026-11-18, `=0` off;
  docs/regalloc.md) — rematerializable bundles get half spill weight
  when they have at least `PLIRON_RA2_REMATW_MINUSSES` uses (default 8).
  Plain `=1` wins pulldown but costs protobuf `merge_loop` +205k;
  mode 7 keeps pulldown −0.21% non-nop (copies=2) with protobuf
  +0.017%. Modes 1–6 are A/B knobs (`docs/history/2026-11-18-ra-night.md`).
  Weight membership is cheap-only by default (`PLIRON_RA2_REMATW_CHEAP`,
  `=0` off: immediates, not GOT/near loads — LLVM/Go/GCC).
- `PLIRON_RA2_USESPLIT` (default on since 2026-11-18, `=0` off) — before
  minimal-bundle fallback, cut at the largest use-free gap in a
  single-block bundle (`_GAP` default 128; `_MULTIBLOCK=1` lifts the
  one-block rule). blake3 `compress_in_place` −154k non-nop;
  `docs/history/2026-11-18-ra-five-start.md`.
- `PLIRON_RA_ALGO=greedy` (opt-in) — all-spill+edits (checker-clean);
  `PLIRON_RA_GREEDY_COLOR=1` promotes single-block non-param vregs
  (branch args OK; linear scan; checker-clean, unmeasured). Default
  remains ion.
- `PLIRON_RA_ALGO=mcts` (opt-in; or `PLIRON_RA_MCTS=1` under greedy) —
  Gumbel-root / PUCT home search minimizing distinct preg count + spill
  weight (`vendor/regalloc2/src/mcts_ra.rs`); `PLIRON_RA_MCTS_SIMS`
  (default 256), `PLIRON_RA_MCTS_TOPM` (8), `PLIRON_RA_MCTS_GUMBEL=0`
  off. `tools/raproof --algo mcts` prints `preg_pressure` as usual.
  See `docs/history/2026-11-18-ra-mcts.md`. Pomodoro: `harness/ra_pomodoro.py`.
- `PLIRON_RA_PROOFCOLOR=1` (opt-in, needs COLOR) — apply a checked
  chromatic colouring on classes ≤ `MAX_EXACT`: rematch homes when
  footprint > `upper_k`, steer emit temps to those K pregs. Fitness
  on the fixed 40-seed window 0.20 → 0.30; rafuzz-clean. See
  `docs/history/2026-11-18-ra-raproof-learn.md`.
- `tools/raproof` — exact clique / chromatic certificates on fuzz
  funcs vs ion/greedy/fast preg footprint (`regalloc2::prove`;
  docs/regalloc.md). Research harness, not in the gate.
- `PLIRON_RA2_POTTS=1|2` (default `1` since 2026-11-20, `=0` off; vendored regalloc2) —
  after allocation, each value's register is relabelled block by block
  to remove edge moves: a Potts energy (edge frequency where the ends
  disagree) minimized by α-expansion, each step a min-cut
  (`ion/potts.rs`). `=1` takes only Pareto steps (no edge gains a move:
  safe under any profile); `=2` trusts the static frequencies, which an
  eight-way `match` in regex's `follow_epsilons` fooled (+0.41%). Exact
  counts `=1`: blind-sig -0.18%, html -0.10%, protobuf -0.08%, no
  program worse. `PLIRON_RA2_POTTS_LIMIT=N` bisects;
  `PLIRON_RA_EXPLAIN` prints `potts` lines with every changed edge.
  `docs/history/2026-11-19-ra-flow.md`.
- `PLIRON_RA2_POTTS_COPY` (default on since 2026-11-20, `=0` off) — after allocation a
  register copy whose two sides differ becomes an identity when one side
  is a single plain live range (no block parameter or branch argument)
  and the other side's register is free over it (call arguments
  `arg_detach` copied whose other uses lowering folded away: pulldown's
  `Parser::next` computed `sp` into `x4` and moved it to `x0`). Pareto
  over every copy of that range. Exact counts: pulldown -0.41%, protobuf
  -0.20%, html -0.12%, regex -0.07%, nothing worse.
- `PLIRON_RA2_POTTS_PIECES` (default on since 2026-11-20, `=0` off) — `POTTS` nodes also
  include a value's partial block pieces (live in and dying there, or
  defined there and leaving or dying), and register copies inside a
  piece are pairs of the energy (the copy's other side fixed): the copy
  phase's preference inside the same α-expansion; a piece ending at an
  in-block split pairs with the value's next range, and no relabel brings
  a callee-saved register into a block that has none (shrink-wrapping).
  Exact counts: protobuf -0.45%, html -0.43%, regex -0.23%, json -0.22%,
  pulldown -0.19%, blind-sig -0.09%, compression -0.08%, none worse.
  `rastat.py static` splits weighted moves by kind (`mov:edge`, ...).
- `PLIRON_RA2_MOVEHINT` (vendored regalloc2, default `2` since 2026-12-22,
  `=0` off; `=1` only without a spillset hint) — a bundle about to be
  allocated tries first the register a program move hands its value to or
  takes it from (the other side's register, else its fixed-register
  constraint): a multi-use call argument copied into a fresh vreg
  (`arg_detach`) no longer leaves `mov x0, x1` ahead of the call.
  regex-automata argument shuffles 1,378 -> 1,020 (LLVM 274); ctime 14
  inputs -10.5 KB; held-out exact pulldown -0.57%, compression -0.32%,
  blind-sig -0.22%, protobuf -0.12%, none worse. `PLIRON_RA_EXPLAIN` prints
  each copy `POTTS_COPY` leaves and why (`potts copy vN: refuse rK`)
  (`docs/history/2026-12-22-memcpy-frontier.md`, item 2).
- `PLIRON_ARGREMAT` (vendored compile path, default on for aarch64 and
  x86-64 since 2026-12-22, `=0` off, `=1` on any target) and
  `PLIRON_RA2_EDGESINK` (vendored regalloc2, default on since 2026-12-22,
  `=0` off) — the RA move genus. In code of the same size LLVM has fewer
  moves (regex-automata 1.26x, num-bigint 1.41x; aarch64 has no encoding
  excuse). `ARGREMAT`: a multi-use `stack_addr` or one-instruction
  `iconst` call argument is rebuilt right before each call instead of
  living in a callee-saved register that every call copies from (`add x20,
  sp, #K; .. mov x8, x20`, LLVM `add x8, sp, #K`). `EDGESINK`: when every
  predecessor ends in the same move group ahead of a jump into a join, the
  join takes the group once (each `if` arm's `mov x21, x0; b join`).
  Four genus crates -5.2 KB / -3.0 KB, -8.7 KB together; held-out exact
  together json -0.185%, html -0.131%, pulldown -0.126%, compression
  +0.007% (accepted). x86-64 Linux exact instructions: `EDGESINK`
  hashbrown_100k -1.00%, regex_search -0.34%, syn_parse -0.24%, none
  worse, `.text` -11.5 KB; `ARGREMAT` serde_json -0.44%, toml -0.20%,
  hashbrown +0.04% (accepted), `.text` -10.3 KB (Windows not measured).
  The `spills` frame-info legs and `repro_serde_json`
  pin `ARGREMAT=0`. Tests `aarch64_argremat`, `aarch64_edgesink`;
  `docs/history/2026-12-22-siz-ra-moves.md`.
- `PLIRON_RA2_POTTS_STACK=1` (opt-in, 2026-12-15) — `POTTS` also tries a
  value's own spill slot as a label for use-free block pieces. A split
  piece cut behind a loop held its register through the loop blocks in
  its stretch while the blocks ahead sat in the spilled piece, so the
  value was reloaded on the boundary every trip without being read
  (winnow `take_till1`'s struct-return pointer, twice a byte). The slot
  is already reserved over the spillset's ranges, so it needs no freeness
  test; only pieces without uses or defs may take it. Linux exact counts:
  toml_roundtrip -0.46% (1.1025x -> 1.0979x), flate2 -0.1%, rest equal;
  cycles unresolved on the i7-7700. regalloc2 `PLIRON_PATCH.md`.
- `PLIRON_LATCHSPEC_LIVE` (default on since 2026-11-20, `=0` off) — `latchspec` does not
  fold a latch whose header parameter is still live into the other
  successor of the folded branch (reachability from that successor, not
  passing the header): the old and new value would both be live and the
  back edge would need moves plus the split edge's jump (brotli's
  `is_mostly_utf8`: `add; add; cbnz` then `mov; mov; b` -> `cbnz` then
  `add; add; b`). Exact counts: compression -0.56%, pulldown -0.36%,
  blind-sig -0.07%, nothing worse. Tests `tests/latchspec.rs`.
- `PLIRON_A64_HALFCLOB` (default on since 2026-11-20, `=0` off; vendored Cranelift) — a
  plain call across which no value wider than 64 bits is live no longer
  clobbers aarch64's `v8`-`v15` for regalloc (the ABI keeps their low 64
  bits; regalloc2 has no partial registers, so every `f32`/`f64` across a
  call was spilled). Liveness of wide vregs per call, plain calls and
  invokes (the unwinder restores `d8`-`d15` from CFI like `x19`-`x28`); the
  FASTCC summary keeps reporting the registers. compression -0.12%
  (brotli's literal cost: 56k stores and 56k loads become moves), the rest
  within noise; std: 904 needless `d8`-`d15` prologue saves/restores gone
  (a call to a function of another convention folded the old all-vector
  clobber set into the caller's). What stays spilled across a call: values
  wider than 64 bits (LLVM spills them too). Stanza `halfclob` (doubles
  across libm calls and across invokes read by an unwinding destructor; a
  vector across a local call).
- `PLIRON_SLOTCOMB` (default on since 2026-11-20, `=0` off) — `slotconst`
  also forwards an integer load of a single-read slot wholly covered by
  at most two narrower non-constant stores (and constants) in the same
  block: `const | uextend(p) << 8k`. brotli's
  `nodes[pos].u = Union1::shortcut(x)` built the enum in a stack temp and
  reloaded it as one word (240k stores, 120k loads in compression).
  Exact counts: compression -0.56%, no program worse. Tests
  `tests/slotconst.rs` (`comb_*`).
- `PLIRON_IVSR` (default `2` since 2026-11-20, aarch64; `=0` off) and
  `PLIRON_BUMPHOIST_INLOOP` (vendored, default on, `=0` off) —
  `ivsr` (`pliron-clif-opt/src/ivsr.rs`): in-loop `base + (i + k) * S`
  (`S` not a power of two, `base` invariant, `i` a header parameter
  stepped by a constant) becomes a pointer header parameter stepped by `S`
  on the back edge (brotli's 20-byte `nodes[i + 1]`: `madd` plus a spilled
  base reloaded per trip become `ldr w0, [x21]`). Skipped: an address
  passed back to the header, a loop with a parameter already stepping by
  `S*c`, a group with no address on every trip. `=2` (aarch64): the
  backend applies it to a copy after the pipeline, compiles both and keeps
  the copy when its frequency-weighted code (vendored
  `pliron_cost_take`) is smaller and the part that runs once per call is
  not larger (`ivsr::pick`; `PLIRON_IVSR_MARGIN=<pct>`), or when the
  weighted loop component is no worse and any once-cost growth is below
  `PLIRON_IVSR_COSTNOISE` (default 0.5 instruction per call — fractional
  setup noise must not reject the structural every-trip win); `=1` always
  rewrites, as a pipeline step after `lsr` (html-rewriter +0.10%: short
  loops where aarch64's `madd` already did the work).
  `BUMPHOIST_INLOOP` keeps vendored Cranelift's `bump_hoist` off a base
  read again in more every-trip blocks than an emptied latch saves.
  Exact counts with both: compression -1.17%, blind-sig -0.10%, pulldown
  -0.04%, none worse; `INLOOP` alone compression -0.03%, none worse.
  Compile time: two scratch compiles per function the rewrite changes
  (about 0.5% of functions)
  (`docs/history/2026-11-20-ivsr.md`). `PLIRON_TRACE=pliron::ivsr`
  (`pick` lines); `clif-check vcode` replays `=2` (`ivsr-pick:` line).
- `PLIRON_VEC_REM=1` (opt-in, 2026-11-20), `PLIRON_VEC_MASKSHL` (default
  on since 2026-11-25, `=0` off) —
  `loopvec`: the scalar loop a conversion keeps (up to `vf*4 - 1`
  iterations) is converted once more with one vector per iteration, at
  half width on aarch64 (`i8x8`; plain map/store loops with contiguous
  ascending streams only), so `make_ascii_lowercase` on 8..63 bytes runs
  vector code (40 bytes: 379 -> 86 instructions, LLVM 66). `MASKSHL`
  folds `ishl(band(cmp, splat 1), k)` to `band(cmp, splat(1 << k))` and
  `imul` of a mask or `band(mask, splat 1)` by a splat const the same way
  (`and #0x20` instead of `and #1; shl #5`; matches `splat(iconst)` too,
  not just `vconst`). Exact counts: `MASKSHL` html
  -1.5k, none worse; `REM` + `MASKSHL` compression -0.025%, html +0.063%
  (lol_html lowercases names under 8 bytes: the extra dispatch costs
  about 7 instructions a call). Tests `tests/loopvec_rem.rs`.
- `PLIRON_BRTHREAD` (default on since 2026-11-20, `=0` off) — step `brthread` before
  `bittab2`: an edge into a block that is only `brif c` goes straight to
  the successor `c` selects when the edge decides `c` (its own `brif`
  side, or a fact inherited down the dominator tree from a single-edge
  `brif`), following chains of such blocks. lol_html's
  `tag_is_one_of!(name, [..])` over `LocalName::Hash(u64) | Bytes`
  re-tested the variant and reloaded the payload per constant (21 `cbz`
  per `is_void_element` call): microbench 308.9M -> 207.2M instructions
  (LLVM 214.7M). Exact counts: html -0.32%, protobuf -0.13%, json
  -0.06%, pulldown -0.03%, none worse. Tests `tests/brthread.rs`.
- `PLIRON_LOOPROT_MULTI=<k>` (default 4 since 2026-11-20, `=1` off) — `looprot` rotates a
  loop with up to `k` latches: each latch takes its own copy of the
  header's exit test, so every arm ends in one conditional branch back
  (lol_html's `LocalNameHash::update`, one latch per `match` arm: 164.8M
  -> 146.1M instructions, LLVM 147.0M). Only headers whose computed values
  stay inside them (brotli's `is_mostly_utf8` keeps an accumulator there:
  compression +0.49% before the rule) and call-free latch-reaching bodies.
  Exact counts at `k=4`: html -0.43%, compression -0.40%, json -0.06%,
  protobuf -0.02%, but regex +0.09% (aho-corasick's DFA loop: the copied
  test's end bound, also a call argument elsewhere, loses its register and
  is reloaded in the hot latch) and pulldown +0.05%; with
  `PLIRON_RA2_MAXSPLITS=4` (that bound's split budget) every program
  gains: html -0.62%, compression -0.39%, json -0.11%, blake3 -0.11%,
  protobuf -0.06%, pulldown -0.05%, regex -0.003%.
  Test `tests/looprot_multi.rs`.
- `PLIRON_RA2_MAXSPLITS=<n>` (vendored regalloc2, default 4 since
  2026-11-20; upstream 2) — splits per value before the minimal-bundle fallback (a reload at
  every use). See `LOOPROT_MULTI` and `docs/history/2026-11-20-ivsr.md`.
- `PLIRON_PARTINLINE` (default on since 2026-11-20, `=0` off; IR pass after the inliner,
  before `xcgu-home`) — partial inlining of a callee's entry guard (LLVM's
  `PartialInlining`): when a callee's entry block is only `gep`/`load`/
  `zext`/`trunc`/`icmp` ending in a `cond_br` whose one side is a bare
  `return` (enum drop glue: return unless the variant owns something),
  each direct void call the inliner kept becomes `if guard { call }`, the
  side where the callee returns expected (`PLIRON_PARTINLINE_EXPECT=0`
  drops the expectation). lol_html's `finish_tag_name` called
  `drop_glue::<TreeBuilderFeedback>` 21k times for a variant owning
  nothing. Exact counts: regex -0.10%, html -0.045%, blind-sig -0.03%,
  none worse. The copied guard is not yet folded where the caller knows
  the variant only through a join (html: 3 instructions per call left).
  `PLIRON_TRACE=pliron::partinline` names guards and sites. Stanza
  `partinline` (fails with the guard inverted).
- `PLIRON_PARTINLINE_WIDE` (default on since 2026-11-21, `=0` off) — `partinline` also
  takes drop glue guards that decode a niche (`select`, `sext`, integer
  add/sub/and/or/xor before the compare: `Cow`'s drop glue) and guards
  reached through jumps (block arguments followed), allocas and lifetime
  markers, as inlining leaves a body's entry; the return side may pass
  markers and jumps too. Sites in lol_html 4 -> 58. Exact counts: pulldown
  -0.089%, html -0.079% (`Cow<[u8]>`/`Cow<str>` drops), protobuf -0.032%,
  regex -0.004%, json -0.001%. Taken on plain functions too it cost json
  +0.23% (`parse_str`'s callee usually does the work: the copied test runs
  twice), so drop glue only. `PLIRON_TRACE=pliron::partinline=trace`
  numbers the rule that refused a guard. Stanza `partinline` (`Name`).
- `PLIRON_RANGEFOLD_TREE=1` (opt-in, 2026-11-20) — `rangefold` takes hit
  edges whose arguments are pure trees of up to three levels (lol_html's
  `b'a'..=b'z' | b'A'..=b'Z' => (c & 31) + 5`, a copy per arm), so both
  range pairs fold and merge into one case-folded test `(c | 32) - 97 u<
  26`; a tree of more than one inst is re-emitted in a landing block on the
  hit edge. Exact counts: html +0.052% (`tag_name_state` -12k, but
  `tag_open_state` +63k: the slice's pointer and length are copied to other
  registers on every call, and a later pass hoists the landing block's hash
  step back in front of the test), json +0.001%, the rest flat. Filetest
  `rangefold_tree_arms`.
- `PLIRON_MERGETHREAD` (default on since 2026-11-21, `=0` off) — step `mergethread` after
  `brthread`: a merge block of at most six pure ops and plain stores,
  ending in `brif` on one of its parameters that every incoming edge
  passes as a constant, is copied into each edge (a new block on a `brif`
  edge), each copy jumping to the successor its constant selects; uses
  of the merge's values under each successor read that copy's (both
  successors must have the merge as their only predecessor, each picked
  by at most one edge). lol_html's tag scanner consumes a byte as
  `Option<u8>` and bumps the stored position in the merge before the
  `match`: `jumpthread` takes pure merges only. `tag_open_state` 103 ->
  88 instructions. Exact counts: json -0.21%, html -0.047%, none worse.
  Filetest `mergethread_consume`.
- `PLIRON_MEMCPYOPT_SOLECOPY=1` (opt-in, 2026-11-21) — memcpyopt's "tmp
  could promote" guard does not protect a temporary whose only reader is
  the copy into its destination. Exact counts: html -0.16%, blind-sig
  -0.12%, regex -0.02%, json -0.005%, but pulldown-cmark +0.15%
  (`parse_block`: the changed frame moves which values spill; requiring
  writers in the copy's block or disjoint writers kept that loss and lost
  html's win). Stanza `solecopy`.
- `PLIRON_MEMCPYOPT_SRCFWD` (default on since 2026-11-21, `=0` off) — a stack temporary
  that only a copy of an entry param's bytes writes (rustc `noalias`: a
  by-value aggregate passed by pointer, a `&mut`, a frozen `&T`) reads the
  param instead, and the copy and the temporary go
  (`memcpyopt::run_srcfwd`, after phisimp and again after the xfacts
  adopt). Refused when an op that may write the param lies on a path from
  a copy to a read; if a call may keep the param's address, every op that
  may write memory other than an alloca or a fresh allocation counts. Drop
  glue on the temporary is rebased too and counts as a write. Exact
  counts: html -0.354% (`LimitedVec::push`'s by-value item: -134k in push,
  -134k in `memcpy`), compression -0.174% (`Vec::extend_with`), the rest
  within noise. lol_html's `exec_without_attrs` keeps its 144-byte copy:
  `add_execution_branch(&mut ctx)` reaches cross-CGU `RawVec::grow_one` and
  hashbrown's `reserve_rehash`, so `ctx` may be captured.
  `PLIRON_TRACE=pliron::memcpyopt=debug` prints `srcfwd:` lines. Stanza
  `srcfwd`.
- `PLIRON_RA2_RELOADCOPY` (vendored regalloc2, default on since
  2026-11-23, `=0` off) — after allocation, a reload (or any edit) filling
  `r` just before a copy `mov d, r`, with `r` dead after it in the block,
  fills `d` instead and the copy becomes `mov d, d`, which emission drops
  (`ldr x11, [sp, #k]; mov x1, x11` for a spilled call argument:
  rust-compression 776 pairs -> 156, LLVM 142). std corpus -0.19%
  instructions; held-out instructions within placement, compression
  cycles -3%. Checker clean on 400k rafuzz seeds and the std corpus.
  `PLIRON_X30=3` (default since 2026-11-23; `=0` off): `=2` plus leaves of
  at least `PLIRON_X30_MIN` (256) instructions. blake3 -1.04% instructions,
  -2.0% cycles over placement copies; the other seven within placement.
- `PLIRON_RA_STATS=1` — one `ra2stats:` line per function (splits /
  minimal / use_cluster / region / evicts).
- `PLIRON_X18=1` (opt-in) — the platform register x18 is allocatable,
  on aarch64 Linux ELF targets only (`Target::platform_reg_free`; Darwin
  and Windows reserve it, and before 2026-11-19 the knob took it there
  too). Not default-on yet. Stanza `x18`.
- `PLIRON_SIBCALL` (default on since 2026-11-19, aarch64; `=0` off;
  vendored Cranelift reads it too) — step `sibcall`: `v = call f(..);
  return v` becomes `return_call` when caller and callee share a
  convention (platform or `tail`), neither has stack arguments or a stack
  return area, and no slot address can reach the callee (indirect calls
  on `tail` only). FASTCC adds a known tail callee's set to the caller's.
  html-rewriter `b <fn>` tails 276 -> 935 (LLVM 845). With
  `PLIRON_DEADSLOT_WRITEONLY` (default on, `=0` off: deadslot deletes
  stores into slots nothing reads) exact counts: html-rewriter -0.74%,
  pulldown-cmark -0.56%, protobuf -0.41%, json -0.25%, regex -0.15%, the
  rest equal. Stanza `sibcall`; `docs/history/2026-11-19-sibcall.md`.
- `PLIRON_INLINE_SPECREF` (default on since 2026-12-14, `=0` off) — the
  inliner sizes a callee with the constant bytes a site passes *by
  reference*. `inline_cost::ref_consts` interprets the straight-line
  blocks ahead of the call (at most 256 ops, 16 single-predecessor blocks:
  what inlining a constructor leaves) and tracks local slots byte by byte
  through constant stores, constant-length `memcpy`/`memset` and loads
  from immutable globals; `spec_cost_ref` then folds the callee's loads of
  those bytes like constant arguments, until the callee writes them or
  hands the pointer to a call. Used only when the specialized size is at
  most `PLIRON_INLINE_SPECREF_PCT` percent of the raw one (default 15: the
  callee is mostly a dispatch on what the slot holds) and the callee is
  at most `PLIRON_INLINE_SPECREF_MAX` (4096) raw ops. winnow's `ws` is
  `take_while(0.., (b' ', b'\t'))`: the closure (2,043 ops, a `match
  (start, end)` over four scan loops) was a call into an 832-byte body,
  LLVM's `ws` is a 26-instruction loop. Linux x86-64, 8-app bench:
  `toml_roundtrip` -2.32% instructions (1.123x -> 1.097x LLVM), the other
  seven within 0.01%; `.text` -8.3 KB (only toml_edit and winnow symbols
  change). `PCT=50` is toml -2.55% but `.text` +9.1 KB, in regex-syntax
  and tiny-skia-path bodies no benchmark moves for.
  `PLIRON_TRACE=pliron::specref=debug` prints every site it sized.
  A cost-model estimate, never a fact to transform on. Test
  `inline_specref_sizes_callee_by_constants_passed_through_a_stack_slot`
  (`pliron-ir-opt/tests/carbon_toml_syn.rs`);
  `docs/history/2026-12-14-wave4-specref.md`.
  `PLIRON_INLINE_PROBE=<symbol substring>` (measurement probe, never a
  default): a callee whose symbol contains the substring scores as free
  at every site, so "what would inlining X buy" is one build; the
  structural rules (recursion, EH, growth caps) still apply.
  `PLIRON_INLINE_NOPROBE=<substr>[,<substr>..]` (measurement probe,
  never a default) is the inverse: a matching callee is never inlined, so
  "what does inlining X cost" is one build (real.sh: keeping
  `Big32x40::mul_pow2` out of line is -3,587 B,
  `docs/history/2026-12-22-wasm-op-genus.md`).
- `PLIRON_INLINE_LEAN_X64` (default `32` since 2026-12-14, x86-64 only;
  `PLIRON_INLINE_LEAN=<k>` overrides it on every target, `=0` off) and
  `PLIRON_INLINE_LEAN_DISC` (default on, `=0` off). A callee of at most
  `k` lean ops and one call (`inline_cost::lean_cost`) passes the inline
  score whatever its raw count, and its caller is scored as if the call
  were still there (`State::lean_discount`): std's drop glue for
  `RawVec`, `Vec`, `String` and the enums around them, 63 raw ops for
  `if cap != 0 { __rust_dealloc(ptr, cap, 1) }`. `LEAN_DISC` keeps such a
  wrapper as lean as it was once it has absorbed one: its lean size is
  taken less what the wrappers inlined into it added, and the test also
  runs for a callee that passes the plain score. Without it a wrapper's
  standing depended on what went *into* it (toml_edit's
  `drop_glue::<RawString>` cost its caller nothing at 8 lean ops, and 12
  ops once the `String` glue was inside), and three levels up
  `Value::decorated` went from `cost=355` to `387` against `t=360`: at 24
  and up toml_roundtrip lost what 20 won. Linux x86-64, 8-app bench, exact
  instructions against `PLIRON_INLINE_LEAN=0`: syn_parse -1.87% (1.070x
  -> 1.051x LLVM), toml_roundtrip -0.71% (1.097x -> 1.089x), serde_json
  -0.55%, the other five within 0.02% and none up; `.text` +23.1 KB
  (+0.7%). `LEAN=20` without `LEAN_DISC`: syn -0.68%, toml -0.29%, `.text`
  -10.6 KB. Cycles follow for syn and toml (-2.3% each with `SPECREF`);
  the 8-app cycle geomean does not, regex_search moves 3 to 6% with its
  address at an unchanged instruction count.
  The `_X64` scope records where it was measured, not a property of the
  architecture. `PLIRON_TRACE=pliron::inline=debug` prints each site's
  `lean=` and a callee's `lean discount`. Tests
  `inline_lean_disc_keeps_a_wrapper_lean_after_it_absorbs_one`,
  `inline_specleaf_inlines_scaffolding_heavy_leaf_into_small_wrapper_only`
  (`pliron-ir-opt/tests/carbon_toml_syn.rs`);
  `docs/history/2026-12-14-wave4-specref.md`, "Wave 5".
- `PLIRON_FASTPATH=1|2|3` (opt-in, 2026-12-14; IR pass
  `pliron-ir-opt/src/fastpath.rs`, inside `partinline::run`, so off under
  `PLIRON_PARTINLINE=0`) — fast-path partial inlining: the blocks of a
  callee that only read memory and write its own slots, and from which a
  `return` is reachable, are cloned in front of a call the inliner kept
  (`inline::inline_prefix`). A clone that reaches a `return` skips the
  call; one that leaves the region runs it, and it starts over; a loop's
  clone is its first iteration. Exact for any region, so regions and sites
  are a cost question: a region is taken whole or not at all, at most
  `PLIRON_FASTPATH_OPS` ops (1000) counted without slot traffic, markers
  and address arithmetic; callees under `PLIRON_FASTPATH_MIN` ops (300)
  are the inliner's; at most `PLIRON_FASTPATH_SITES` (2) clones of one
  region per CGU. `=1` takes the sites of an *alternation* (`a(x)` else
  `b(x)` else `c(x)`: two sites of one caller that share an argument, the
  first's block dominating the second's, with a path from the first to a
  `return` that skips the second), `=2` any caller with two sites, `=3`
  every site. proc-macro2's `literal_nocapture` tries `string`,
  `byte_string`, `float` and `int` on every token. Linux x86-64, 8-app
  bench, exact instructions, `=1`: syn_parse -1.74% (1.032x -> 1.014x
  LLVM), the other seven unchanged, `.text` +13.0 KB. Not a default:
  Windows wall time (three 31-trial runs) shows no gain on syn_parse and
  regex_search 2.6 to 3.5% slower, at an instruction count Linux says is
  unchanged. `=2`: regex +6.2% (`search_imp`'s `match` arms), `=3`:
  flate2 +12.4% (`compress_inner`): probes only. `PLIRON_FASTPATH_X64` is
  the knob read on x86-64 when `PLIRON_FASTPATH` is unset;
  `PLIRON_FASTPATH_FNS=<substr>,..` (measurement probe) limits callees by
  symbol.
  `PLIRON_TRACE=pliron::fastpath=debug` prints `region` and `site` lines,
  `PLIRON_REMARKS` records callees without a region and sites refused.
  Test `fastpath_clones_the_effect_free_prefix_of_a_fail_fast_callee`
  (`pliron-ir-opt/tests/carbon_toml_syn.rs`);
  `docs/history/2026-12-14-wave4-specref.md`, "Wave 7".
- `PLIRON_INLINE_SPECREF_LEAN` (default on since 2026-12-14, `=0` off;
  part of `PLIRON_INLINE_SPECREF`) — a callee with no warm call, at a site that
  passes it constants by reference (`inline_cost::ref_consts_in`), is
  scored by its lean size there (`inline_cost::lean_cost_ref`) when the
  raw count missed the threshold, and the caller's growth budget is
  charged that size. `SPECREF` takes a callee that is mostly a dispatch
  on its configuration; once the dispatch is inlined the scan loop under
  it is a call again, with its byte set in the caller's slot. winnow's
  `take_till1` under `take_while(1.., BASIC_UNESCAPED)` is 878 raw ops and
  124 lean, a call from toml_edit's `basic_chars` that loads its nine set
  bytes from the closure on each call. Under the knob the constant scan
  also goes through conditional branches and
  `PLIRON_INLINE_SPECREF_SCAN` ops back (default 1024; the call sits
  inside the inlined dispatch). The constants are evidence that the
  caller built this callee's configuration, not a size estimate: the
  score folds none of `take_till1`'s loads. Linux x86-64, 8-app bench,
  exact instructions: toml_roundtrip -1.97% (1.089x -> 1.067x LLVM), the
  other seven within 0.01%; `.text` +6.3 KB. Windows medians: toml 1.020x
  -> 1.007x, geomean 1.018x -> 1.014x; the apps whose code does not
  change move up to 1.4% either way with their address.
  `PLIRON_TRACE=pliron::specref=debug` prints each site's `lean=`. Test
  `inline_specref_lean_scores_a_leaf_by_its_lean_size_where_the_site_passes_constants_by_reference`
  (`pliron-ir-opt/tests/carbon_toml_syn.rs`);
  `docs/history/2026-12-14-wave4-specref.md`, "Wave 8".
- `PLIRON_NN_KOFF` (default `1` since 2026-12-14, `=0` off, `=2` a
  measured probe; `jumpthread::NonNull`) — a null test of `v = b + k` folds when `b` is the base `derived` records
  for `v` and `k` is a non-zero constant, whatever is known of `b`:
  `derived` says `v` is null only if `b` is, and `b + k` and `b` are not
  both 0, so it follows from the fact the other rules use (LLVM's
  `isGEPKnownNonNull` walks an inbounds GEP's indices to the same
  conclusion). The constant must be added to the recorded base itself:
  `(b + i) + 8` proves nothing. hashbrown's `HashMap::get` returns
  `find(..).map(|bucket| &bucket.as_ref().1)`: `bucket - 16 + 8`, with
  `bucket` the join of the bucket pointer and `None`, so the caller's test
  of the `Option<&V>` stayed in the lookup loop (`lea; cmp; je` per hit).
  `=1`: for the value a null test compares. Linux x86-64, 8-app bench,
  exact instructions: hashbrown_100k -1.59% (1.083x -> 1.066x LLVM),
  syn_parse -0.05%, the other six identical; `.text` -176 B; wall time
  0.996x -> 0.994x LLVM over the eight (15 reps). Windows: no change
  outside the run's noise (minimum-of-31 geomean 1.022x both ways).
  Measured on x86-64 only; the fold removes a compare and has no cost
  model, so it is not scoped to a target. `=2`: in
  every non-null proof, block parameters included; measured mixed
  (serde_json -0.23%, toml_roundtrip +0.49%: a parameter test rewritten
  to its guard is one the threader would have threaded, toml_write's
  `write_toml_value` +11.7%). Test
  `nn_koff_folds_the_null_test_of_a_constant_offset_of_its_recorded_base`
  (`pliron-clif-opt/tests/carbon_toml_syn.rs`, differentially checked);
  `docs/history/2026-12-14-wave4-specref.md`, "Wave 9".
- `PLIRON_INLINE_LOOPENG_LEAF_X64` (default on since 2026-12-14, x86-64
  only; `PLIRON_INLINE_LOOPENG_LEAF=0` off, `=1` on every target) — the
  single-caller rule's looping-engine guard (no two looping
  bodies of over 500 ops merged into a frame of over 2,500: miniz_oxide's
  `compress_inner` and its three engines) leaves a callee with no call at
  all alone: leaf arithmetic, not an engine. tiny-skia's lowp blend
  stages call one closure per channel over `[u16; 16]`; on Windows the
  fourth closure of `source_over` (753 ops, lane loops, no call) met the
  guard and stayed a call taking four vectors by reference. Windows, 31
  trials: tiny_skia_2d 1.084x -> 0.969x LLVM (median), geomean 1.015x ->
  1.002x. Linux x86-64: instructions identical on the 8 apps (the Linux
  build partitions the crate differently and never met the guard there),
  `.text` -11.3 KB, 37 symbols change, all tiny-skia pipeline stages.
  The `_X64` scope records where it was measured.
  `PLIRON_TRACE=pliron::inline=debug` prints `guard=loopeng|bigframe` for
  a single-caller callee one of the two frame guards kept out.
  Test `inline_loopeng_leaf_exempts_a_call_free_looping_leaf_from_the_engine_guard`
  (`pliron-ir-opt/tests/carbon_toml_syn.rs`);
  `docs/history/2026-12-14-wave4-specref.md`, "Wave 10".
- `PLIRON_REPART_WHY=<symbol substring>` (with
  `PLIRON_TRACE=pliron::stats`) — why the repartitioner did or did not
  give a callee split from its callers a cut-edge copy: eligibility per
  calling slot, and the dependency a batch died on.
  `PLIRON_REPART_CUTCLOSURE=<stmts>` (measured, no default; unset: three
  times `PLIRON_REPART_CUTCOPY`, at least 240) is the budget for the
  bodies such a copy drags in. toml_edit's `ws` needs 312; at 360 syn_parse
  and toml_roundtrip are -0.16% instructions each for `.text` +20.3 KB,
  from 480 serde_json is +0.30%
  (`docs/history/2026-12-14-wave4-specref.md`, "After Wave 10").
- `PLIRON_INLINE_LEAN_FANIN=1|2` (opt-in, 2026-12-14, measured, no
  default) — the lean wrapper test (`PLIRON_INLINE_LEAN`) also runs for a
  callee that passes the plain score and that only `fanin` would refuse:
  `RawVecInner::deallocate` is 59 raw ops, `cost=79 t=320`, and was
  `reject (fanin)` at 1,234 sites of the 8-app bench, so every `String`
  and `Vec` drop glue called it. `=2` runs the wrapper test for every
  callee. Linux x86-64, exact instructions, `=1`: syn_parse -0.12%, the
  other seven within 0.002%, `.text` +7.0 KB; too little to carry the
  size. `=2`: serde_json -1.16%, but regex_search +7.7%, flate2_deflate
  +2.7%, toml_roundtrip +0.83%, `.text` +178 KB. Test
  `inline_lean_fanin_exempts_a_wrapper_that_passes_the_plain_score`.
- `PLIRON_UNREACH_PHI_X64` (default on since 2026-12-14, `=0` off;
  `PLIRON_UNREACH_PHI_NATIVE=1` the same on every native target, opt-in)
  — `unreach`'s constant-edge threading on x86-64: an edge whose constants
  decide a test toward the `unreachable` trap goes into the trap, and the
  branch that chose the edge with it. wasm has had it since 2026-11-16
  (`PLIRON_UNREACH_PHI`, whose `=0` turns it off on every target).
  `str::chars()` reads a continuation byte as
  `*iter.next().unwrap_unchecked()`: native kept `p == end ? null : p` as
  a `cmov` in front of each load, and syn's `peek_punct` pushed six
  registers for it (LLVM two). Linux x86-64, 8-app bench, exact
  instructions: syn_parse -1.79% (1.051x -> 1.032x LLVM), the other seven
  within 0.002%; `.text` -8.8 KB; Windows medians syn 0.968x -> 0.961x,
  geomean 1.011x -> 1.005x. The `_X64` scope records where it was
  measured. Opt-in and measured losses the same day:
  `PLIRON_UNREACH_FOLD_NATIVE=1` (wasm's dominated-compare fold: no
  change on top of it), `PLIRON_UNREACH_EARLY_NATIVE=1` (`vrp0` +
  `unreach0` first in the pipeline: syn a further -0.42%, but
  regex_search +1.0% and serde_json +0.14%), and `PLIRON_VRP2_NATIVE=1`
  on top (flate2_deflate +3.5%). `unreach::modes` is the one place that
  says which half a target gets. Test
  `unreach_phi_folds_the_end_test_of_an_unwrap_unchecked_slice_next`
  (`pliron-clif-opt/tests/carbon_toml_syn.rs`);
  `docs/history/2026-12-14-wave4-specref.md`, "Wave 6".
- `PLIRON_PARTINLINE_PEEK=1`, `PLIRON_DEADBACK=1`, `PLIRON_LICM_EXTCAP=1`,
  `PLIRON_INLINE_SPECLEAF=3` (opt-in, 2026-12-14, measured, no default;
  `docs/history/2026-12-14-wave4-specref.md`): `partinline` also extracts
  the fast-false guard of an `i1`-returning callee (a symbolic walk of its
  entry: syn's `peek` helpers; syn_parse +0.27% instructions);
  `cleanup::fold_dead_backedges` folds a loop exit guard that always exits
  on the first iteration (runs only inside `simplify_fn`, so nothing
  changes without `PLIRON_INLINE_SIMP`; budget `DEADBACK_WORK`); `licm`
  caps extending-load hoists per loop by `Target::int_regs_alloc`
  (instruction-neutral on the 8 apps); the specleaf waiver for `sret`
  callees given a constant or slot argument (toml -0.45% instructions, but
  hashbrown +1.5..6% and regex +1% cycles in three runs).
- `PLIRON_INLINE_CARRY` (default on since 2026-12-24, `=0` off; compile
  time only, objects identical) — the full inliner run hands its cost-model
  memos (`callee_info`, `callee_tags`, `ref_setup`, the spec/lean/specref/
  twopass memos) to the touched run (`inline2`) that directly follows it;
  each memo is carried only where its own in-run invalidation keeps it
  exact (`inline::InlineCarry`). No IR pass may run between the two runs.
  syn's touched round was 98% repeated cost walks. polars_core insn:u
  -0.97%. `PLIRON_INLINE_QSTATS=1` (observability, with
  `PLIRON_TRACE=pliron::stats`) prints one `qstats` line per inliner run:
  calls, ops walked and repeats (same function, key and body fingerprint)
  per query kind. `docs/history/2026-12-24-inline-carry.md`.
- `PLIRON_MEMCPYOPT_WALKMEMO` (default on since 2026-12-24, `=0` off;
  compile time only, objects identical) — memcpyopt's per-candidate walks
  share what does not change between two forwards: a destination's
  `base_walk` in `try_forward_sret`, the function's `may_write_nonlocal`
  list and one `reached_after` per writer range in `srcfwd_one` (a
  budget bail falls back to the per-writer walks). Cleared on each
  forward. polars_core insn:u -0.23%.
  `docs/history/2026-12-24-memcpyopt-walks.md`.
- `PLIRON_INLINE_MOVEKIND`, `PLIRON_INLINE_FROZENLA` (default on since
  2026-12-24, `=0` off each; compile time only, objects identical).
  `MOVEKIND`: `PLIRON_INLINE_MOVE`'s body move drops moved entities from
  the side tables a clone would not have copied to, one hash probe per
  table per op or value; it now skips a table on an entity of a kind the
  table never keys (call tables on non-calls, `ne_null`/`eq_null` on
  non-`icmp`s, alloca tables on non-allocas, parameter tables on op
  results; a debug assertion checks each skip). `FROZENLA`: `frozen_of`'s
  fallback maps the caller's frozen params to entry args once per
  `frozen_args` call, not once per clone load. polars_core insn:u -0.70%
  and -0.08%. `docs/history/2026-12-24-inline-movekind.md`.
- `PLIRON_INLINE_FROZENSKIP` (default on since 2026-12-25, `=0` off;
  compile time only, objects identical) — after each inline `frozen_args` walks every load
  of the clone to its pointer base (`ptr_base_memo`, 13.4G on polars_core)
  to tag the ones that read inside a frozen pointee; about 2.4% get a tag.
  A tag needs a record whose region is on the clone entry's region chain
  or a frozen param of the containing function, so the walk is skipped
  when no region of the chain is in `State::frozen_regions` (every region
  a `region_frozen`/`_op` record names, kept by each writer of those
  tables) and the function has no frozen param. Skips 58-73% of the
  walks; polars_core insn:u -0.48%, syn -1.4%. `_CHECK=1` walks anyway
  and asserts no tag was made. Measured with it: the inliner's
  "cascade-death ceiling" is about 1k ops on polars_core, not 17-42G
  (`docs/history/2026-12-25-cascade-death-frozenskip.md`).
- `PLIRON_RA2_REGION_WALK`, `PLIRON_RA2_POTTS_OIDX` (vendored regalloc2,
  default on since 2026-12-24, `=0` off each; compile time only, objects
  identical). `REGION_WALK`: region split's candidate scan walks one
  range iterator per preg along the bundle's pieces (block order; it
  seeks again after 8 steps) instead of a `BTreeMap::range` seek per
  piece. `POTTS_OIDX`: `potts_build` reads each vreg's start in
  `blockparam_outs` from a one-sweep index. polars_core insn:u -0.29%,
  syn -0.36%. The regalloc attribution behind it (core ion about 30-33G
  against LLVM's 54.9G; the excess is region split, Potts and postopt):
  `docs/history/2026-12-24-regalloc-attrib.md`.
- `PLIRON_INLINE_WARMCALLW` (default `3` since 2026-11-22, `=0` off) — the inliner's
  per-call charge (`call_w`, 20 per nested call) is waived for a callee's
  cold calls (panic and unwind paths) when the callee has no warm call
  at all and its ops alone fit the base limit: `Vec::extend_trusted` for
  `to_ascii_lowercase` (317 ops, 6 calls, all cold) goes into `from_iter`.
  Exact counts: html -0.179%, pulldown -0.030%, the rest within 0.002%.
  `=2` drops the size rule (pulldown -2.24%: `scan_containers` into
  `parse_block`, which LLVM keeps a call; but compression +0.93%: miniz's
  `transfer` into `decompress`), `=1` drops both (also blake3 +0.16%: its
  recursive `compress_subtree_wide` went into its own closures).
- `PLIRON_TMPARAM_DEDUP` (default on since 2026-11-22, `=0` off) — `tailmergep` gives
  external operands that agree member by member one shared-block param
  instead of one per occurrence. lol_html's `finish_tag_name` merged two
  "store a 56-byte result through the `sret` pointer and return" tails
  into a 14-param block; regalloc gave the pointer's seven params seven
  registers (`mov x1..x8, x0` before the stores). Exact counts: html
  -0.160%, pulldown -0.077%, regex -0.064%, protobuf -0.018%, json
  -0.007%, the rest within noise. Filetest `tailmergep_dedup`.
- `PLIRON_CSE_SYM` (default `2` since 2026-11-22, `=0` off, `=1` also
  across dominator scopes) — one `symbol_value` per global within a
  block (`lcse`). hashbrown's `reserve_rehash` (lol_html) loaded
  foldhash's seed address five times in one block, copies `licm` had
  hoisted side by side. Exact counts `=2`: html -0.149%, every other
  program flat. `=1` also merges across the dominator tree (`dgvn`):
  pulldown +0.051% (`parse_block`: one long-lived copy spills and
  reloads, +14k loads). Flipped without the gate/crates runs.
- `PLIRON_GUARDSINK=1` (opt-in, 2026-11-22, measured, not for default) —
  step `guardsink` after `edgesink`: pure values and `notrap` loads that
  `licm` left in a preheader `looprot` turned into the zero-trip guard
  move past the guard's `brif` into the loop side when only that side
  reads them. Exact counts: html -0.046%, but compression +1.62% and
  pulldown +0.55% (loads +294k / +262k in their hottest functions: not
  yet understood). Tests `pliron-clif-opt/tests/guardsink.rs`.
  `PLIRON_LOADSINK=1` (opt-in, 2026-12-25, measured mixed; step
  `loadsink` after it) is the same walk for `notrap` loads alone, outside
  loops, a load with an `ldp` partner staying (tokio's
  `RestoreOnPending::drop` loaded its payload byte on entry for the slow
  arm's store): tokio -0.79M, but zstd +0.57M (`encode_sequences` saves
  one more callee-saved pair). Test `pliron-clif-opt/tests/loadsink.rs`;
  history `2026-12-25-tokio-undefmemset.md` §13.
- `PLIRON_TAILARGCOPY` (default on since 2026-11-22, `=0` off; vendored
  Cranelift) — `arg_detach` for `return_call` too: a tail call's
  multi-use arguments are copied into fresh vregs so the long-lived value
  carries no fixed register. lol_html's state functions tail-call the next
  state with the input in `x1`/`x2` and call helpers with it in `x2`/`x3`;
  the conflict split the input's bundle inside the byte loop (`mov`s of
  pointer and length on every byte). Exact counts: html -0.396%, protobuf
  -0.144%, json +0.007%, blind-sig +0.020%. Flipped without the
  gate/crates runs (stanzas sibcall, std, unwind, neonpair, halfclob pass).
- `PLIRON_EQTREE` (default on since 2026-11-22, `=0` off) — step
  `eqtree` after `bittab2`: a chain of blocks each testing `icmp eq|ne
  x, K` on one value against at least six distinct sparse constants
  becomes a balanced search tree (`x u< K_mid` splits, leaves of up to
  three tests), as LLVM lowers a sparse switch. lol_html's
  `get_feedback_for_start_tag` tested a tag-name hash against a dozen
  64-bit constants one by one. Exact counts: html -0.384%, the rest within
  noise. Gate/crates not run. Test `pliron-clif-opt/tests/eqtree.rs`
  (every `i8` input against the interpreter).
- `PLIRON_INLINE_GLUET=<n>` (opt-in) — drop-glue call-site threshold at
  least n (after the `DROPLIM` cap). At 90: html-rewriter -0.84%,
  pulldown -0.31%, protobuf -0.34%, but compression +1.25%, regex +0.35%.
- `PLIRON_X30=1|2|3` (aarch64; `=3` the default since 2026-11-23, `=0` off)
  — the link register is allocatable.
  `=1` everywhere (a frameless leaf grows a frame record). `=2` only in
  a function that already makes a regular call, or when frame pointers
  are kept. With X17, `=1` is blake3 `compress_in_place` −669k but
  pulldown +0.42%; `=2` helps pulldown, costs blind-sig.
- `PLIRON_DEADCONST` (default on since 2026-11-22, `=0` off; vendored
  Cranelift) — at emission, drop a rematerializable definition whose
  register is overwritten before it is read (lol_html's
  `add_execution_branch` ran eleven dead `adrp; ldr` GOT loads per call).
  Exact counts: pulldown -0.42%, html -0.173%, the rest within noise.
  Flipped without the gate/crates runs (stanzas std, unwind, asm,
  sibcall, halfclob, neonpair, regionsplit pass).
- `PLIRON_ELABLOOPS=2` (opt-in) — `=1`'s egraph loop hoisting, but
  cheap invariants stay inside loops that contain a call.
- `PLIRON_LICM_PHB=1` (opt-in) — `inv` accepts defs already hoisted into
  this run's own split-edge preheader, so dependent hoists (remat'd
  `iadd` → its `load` use) can follow on a loop whose entry edge is not
  a plain `jump`. `PLIRON_LICM_DBG=1` (observability) — `licm?` tracing
  for non-load insts, logging which operand fails `inv`.
- `PLIRON_ELABKEEP_LD=1` (opt-in; vendored Cranelift) — a
  `readonly can_move notrap` i8/i16 load keeps the hoist the pipeline
  gave it even when its address operand has other in-loop uses: the flag
  shape LLVM gives invariant bytes (`testb slot(%rsp)` per iteration).
  Wider loads stay sunk — a kept i64's live-across-loop range spills
  hotter registers (PikeVM `search_imp`: v2+40 flag now hoists and reads
  as LLVM's two-instruction test; net instructions vs LLVM unchanged).
- `PLIRON_XCRATE_BODY=1` (opt-in, 2026-12-15; `src/xcrate.rs`) — the
  `available_externally` equivalent: `cross_crate_inlinable` +
  `is_mir_available` external call callees rustc's collector did not
  give this CGU (mostly non-`#[inline]` fns the threshold heuristic
  marks, reached only inside bodies the collector's used-walk misses)
  materialize as `Internal` pliron-IR bodies (`State::xcrate_body`) so
  the IR inliner's cost model scores them per site. `inline::xcrate_erased`
  (pipeline step `xcrate-erased`, right after `xcgu-home`) unconditionally
  erases every import back to a bodiless `Import` — the real symbol is
  always exported by the defining crate or a sibling CGU, so nothing
  imports emits. `PLIRON_XCRATE_BODY_MAX` (default `256`) caps the
  `size_estimate` per body, `PLIRON_XCRATE_BODY_N` (default `512`) the
  imports per CGU, `PLIRON_XCRATE_BODY_DBG` lists candidates and reject
  reasons. Skips `OptLevel::No` and `PLIRON_REPART`. Measured
  instruction-neutral on the eight-program x86-64 appbench (regex_search
  1.0000x): 35 imports across the build, all inlined. Note the premise
  check in `docs/history/2026-12-15-searchimp-flag-lifecycle.md` was
  wrong in one spot: LLVM also calls `try_is_word_character` (~11.3M
  execs, thin wrapper) — the real word-path gap was already in our
  favour, not a 50M prize.
- `PLIRON_HOT_LAYOUT=1` — type-layout table in each object for the
  hot-reload loader's layout guard; `PLIRON_HOT_REACH=1` — thunks mark
  their function entered (tests on save, `examples/hot-test.sh`);
  runtime `PLIRON_HOT_DIRECT=1` (direct-jump thunks, arm64 macOS) and
  `PLIRON_HOT_FREE=protect` (`docs/hot-reload.md`).
- `clif-check bench <corpus>` (with `PLIRON_MEMCACHE=0`) also prints
  each step's time on functions it left unchanged and the repeat rounds
  that ran with nothing changed since the family's last no-effect run.
  `CLIF_CHECK_FNTOP=<step>[,<n>]` (`*` for the whole pipeline) lists the
  `n` functions that spent most time in the step, with the running
  share: is a step's cost a few functions or all of them?
- `clif-check codegen <corpus>` rows carry `code`, a hash of each
  function's machine code: two builds' JSONs compared by `code` say
  whether a compile-time change left every function's output alone
  (`docs/history/2026-12-23-clone-jt-cost.md`).
- `PLIRON_VERSION=1` — print the source revision the dylib was built
  from (check it before trusting a self-host or bisect result).
- `PLIRON_CLOSURE_HINT` (default on since 2026-12-14, `=0` off;
  `src/context.rs`, read with `pass_enabled`) — an item with no inline
  attribute that rustc must be able to inline (`requires_inline`: closures,
  constructors, shims) carries the inline hint, as rustc_codegen_llvm
  marks it `inlinehint`. tiny-skia 0.11's blend stages call one 16-lane
  closure per colour channel, 753 IR ops against a limit of 320: three of
  four calls stayed. x86-64 appbench against LLVM: Windows tiny_skia_2d
  1.08x -> 0.92..0.96x, toml_roundtrip about -0.5%; Linux toml
  instructions 1.1227x -> 1.1153x, the rest unchanged. Stanza
  `closurehint`.
- `PLIRON_RA2_HOLEVICT` (vendored regalloc2, default on since 2026-12-14,
  `=0` off; `_MAX` 32 instructions, `_RATIO` 2, `_PER` 2) — a bundle that
  lies inside one small cycle takes the register of bundles that only
  pass through the cycle; those are cut at the cycle's entry
  (`ion/holevict.rs`). miniz_oxide's match-length loop in `compress_inner`
  kept its counter, cursor and both loaded words on the stack: Linux
  flate2_deflate instructions 1.0360x -> 1.0258x, cycles about -1.5%;
  two functions change in the eight-program appbench. Test
  `hole_eviction_keeps_compare_loop_state_in_registers`.
- `PLIRON_RA2_FIXDETACH=1|2|3` (vendored regalloc2, opt-in, measured,
  not for default) — a bundle pinned to one register by a few fixed uses
  (a `shl %cl` count, a call argument) that cannot have that register is
  cut around the fixed use instead of at the conflict
  (`ion/fixdetach.rs`). `=3` (only in place of the per-use reload
  fallback): Linux flate2_deflate cycles -1.3..-2.2% (`decompress_fast`'s
  bit count leaves the stack), but serde_json +0.5..1.0% and regex_search
  +0.5..0.8%; `=1` trades the other way. Table in
  `vendor/regalloc2/PLIRON_PATCH.md`.
- `PLIRON_RA2_LOOPTRIM=1|2` (vendored regalloc2, opt-in, measured, not
  for default) — the first piece of a split is not trimmed back to its last
  use in block order when a later block jumps back into it (the value rides
  that back edge, and the trim costs a reload per trip); it reaches the end
  of the last such block instead, and the second piece starts at the first
  block it jumps back to. `=1` every trimmed split (Linux regex_search
  +1.1% instructions), `=2` only the cuts a hole eviction makes (Linux: two
  functions change, no count moves; Windows flate2_deflate about -1%, inside
  the noise of four tables). Helps only where the longer piece finds a free
  register: the test's shape is 2 back-edge reloads -> 0 with ten through
  values and 2 -> 4 with twelve. Test
  `looptrim_keeps_a_cut_value_in_its_register_to_the_back_edge`; table in
  `vendor/regalloc2/PLIRON_PATCH.md`.
- `PLIRON_EH_FREQ=1|2|3` (vendored Cranelift; default `1` for an x86-64
  build since 2026-12-14, `=0` off; elsewhere opt-in and **not measured**)
  — EDGEHOIST moves an edge block's regalloc moves ahead of the conditional
  branch, where they run on both ways out. `=1` leaves an edge alone when
  its static frequency is under half the branching block's: a loop exit
  whose edge reloads what the code behind the loop reads kept those reloads
  inside the loop. `=2` only edges whose moves touch the stack, `=3` as 2
  and under an eighth. Linux appbench exact instructions against LLVM:
  geomean 1.0175x -> 1.0131x (toml_roundtrip 1.1153x -> 1.1094x,
  flate2_deflate 1.0258x -> 1.0215x, serde_json 0.9953x -> 0.9913x,
  hashbrown_100k 1.0079x -> 0.992x, none worse); cycles geomean -0.5..-0.7%
  in three runs. Windows wall time: flate2_deflate -0.4..-2.4% in four
  tables, geomean unchanged. Test
  `edgehoist_leaves_the_moves_of_a_loop_exit_on_the_exit`; item 175 of
  `vendor/cranelift-codegen/PLIRON_PATCH.md`.
- `PLIRON_EMITCSE=0` (vendored Cranelift emit loop; default on,
  2026-12-17) — an emit-order mirror of SPILLCSE: EDGEHOIST's hoisted
  loads run on both exits of the retargeted conditional, so the
  fallthrough successor's head reloads of the same slots into the same
  pregs are dead — a shape invisible to the CFG-edge edit model of
  `reload_cse` and ra2 POSTOPT. Deletion only; facts cross a block edge
  only along a proven sole entry (single emitted pred, no label aliases,
  no hoisted-edge or TAILDUP-copy entries). search_imp disasm: 7
  redundant sites -> 0; regex corpus -406 insts; appbench exact
  instructions regex_search -5.49M / hashbrown_100k -0.77%, 8/8
  checksums identical. Entry in `vendor/cranelift-codegen/PLIRON_PATCH.md`.
- `PLIRON_X64_JCCALIGN=1|2|3` (vendored Cranelift, x86-64, opt-in,
  2026-12-14) — the buffer pads ahead of a `jcc`, a compare fused with a
  `jcc`, or a `jmp` that would cross a 32-byte boundary or end on one, and
  aligns the function to 32 bytes (`MachBuffer::relax_short_branches`):
  on Skylake-family cores with the microcode fix for the
  jump-conditional-code erratum such a branch keeps its 32-byte window out
  of the decoded-uop cache. `=1` blocks that are not cold, `=2` only
  blocks more frequent than the entry, `=3` all. Linux appbench on an
  i7-7700, cycles against LLVM: geomean 1.0097x -> 0.9781x (regex_search
  1.0045x -> 0.8760x, flate2_deflate 1.0830x -> 1.0206x, none worse);
  legacy-decoder uops in flate2 948M -> 20M. Not a default: it helps one
  CPU family, costs `.text` +2.6% and executed NOPs elsewhere, and LLVM
  leaves the same option off (`docs/history/2026-12-14-x64-frontend-jcc.md`).
  Test `jcc_align_keeps_branches_off_32_byte_boundaries`.
- `PLIRON_EGSAFE_LIVE` (vendored Cranelift; default on for an x86-64 build
  since 2026-12-14, `=0` off; `=1` turns it on for any target, where it is
  **not measured**) — `Context::egraph_safe` fails a function only for a
  value wider than 64 bits that is still in the layout (block parameters,
  results and operands of instructions), not for one whose instruction was
  removed. Without it a function whose `i128` multiply `wide128` split
  keeps the dead `i128` values in its value table and gets **no egraph
  step at all**, pipeline or compile path: every function that inlined
  foldhash (hashbrown lookups and inserts; on aarch64 and wasm too). Linux
  appbench exact instructions against LLVM: hashbrown_100k 1.0829x ->
  1.0528x, syn_parse 1.0703x -> 1.0671x, the other six unchanged; 12
  functions differ. The per-target default comes from
  `cranelift_codegen::pliron_set_x64_target` (`src/lib.rs`, `clif-check`).
  Test `egraph_safe_counts_only_values_in_the_layout`;
  `docs/history/2026-12-14-x64-frontend-jcc.md`.
  `PLIRON_EGSAFE_DEBUG=1` (reporting only): one `egsafe:` line on stderr
  per function the compile path's egraph still skips, with the first wide
  value in its layout (171 functions in the appbench build; regex-automata's
  `find_fwd` is the only hot one).
- `PLIRON_MASKZX` and `PLIRON_X64_MULHILO` (vendored; default on for an
  x86-64 build since 2026-12-14, `=0` off) — `vhigh_bits.i32` of a 128-bit
  vector narrowed to `i16` is widened and compared without an instruction
  (egraph rules; x64 `uextend.i64` of a mask emits nothing), and `imul a,
  b` with `umulhi`/`smulhi a, b` in one block is one widening `mul`
  (foldhash's folded multiply was `mul` + `imul`). With `EGSAFE_LIVE`:
  hashbrown_100k 1.0528x -> 1.0079x exact instructions (`MASKZX` only
  shortens four tests there; `MULHILO` alone, without the egraph, made the
  function 3.2% longer). Cycles within placement noise on both hosts.
  Test `mul_hilo_and_mask_zx`.
- `PLIRON_X64_ADDRPARAM` (vendored Cranelift; default `1` for an x86-64
  build since 2026-12-14, `=0` off, `=2` opt-in; the pass runs for an
  x86-64 ISA only) — a block parameter that is only the address of loads and
  stores in its block, and that every incoming edge computes as `base +
  index` for nothing else, carries `index` instead; the block rebuilds the
  sum and the access folds it as `(base, index, scale)`
  (`Context::x64_addr_param`, on the compile path after the pipeline). The
  pipeline's `paramsink` asks no target and sinks such a chain onto the
  edges: miniz_oxide's hash-chain walk (`pos = next[pos]`, three probes a
  trip) paid an `lea` on the latch, ahead of the header's load. One base
  on all edges (a value that dominates the block, or another of its
  parameters); the parameter is `i` itself when all edges pass `iadd i, i`
  or `ishl i, k`; an edge may come through a block that only hands a
  parameter on. `=2` also takes an `icmp` that every edge computes
  (3 functions, no count better: measured, not for use). Linux appbench
  exact instructions against LLVM: flate2_deflate 1.0215x -> 1.0048x, the
  other seven unchanged (17 functions differ); cycles with
  `PLIRON_X64_JCCALIGN=1` on both sides: flate2 1.011x -> 0.992x (cycles
  on that host otherwise follow placement). Windows
  wall time (four tables of 11): flate2_deflate 1.051..1.063x ->
  1.009..1.013x, regex_search equal or better in all four, the rest
  within their noise. Test `addr_param_goes_back_into_the_addressing_mode`;
  item 183 of `vendor/cranelift-codegen/PLIRON_PATCH.md`; `PLIRON_PARAMSINK=0`
  measured next to it in `docs/history/2026-12-14-x64-frontend-jcc.md`.
- `PLIRON_X64_TAILLEAF` (vendored Cranelift x64 ABI; default on for an
  x86-64 build that does not target Windows since 2026-12-15, `=0` off)
  — a frame-pointer-less function whose only calls are tail calls and
  whose frame would hold nothing else gets no alignment pad, as a leaf
  (`compute_frame_layout`, `FunctionCalls::TailOnly`): it jumps with the
  stack it was entered with. The allocator shims (`__rust_alloc` ->
  `__rdl_alloc`, built as functions and tail-called by `sibcall`) and every
  other forwarding function were `sub $8, %rsp; add $8, %rsp; jmp`; LLVM's
  are the `jmp`. Linux appbench exact instructions against LLVM: syn_parse
  1.0660x -> 1.0535x, toml_roundtrip 1.1094x -> 1.1027x, serde_json
  0.9913x -> 0.9864x, the other four fixed-count workloads equal (423
  functions differ, 406 instructions of code fewer); cycles geomean better
  in five tables of five (1.0001x -> 0.9960..0.9994x). Windows wall time,
  ten tables of 11 on a quiet host: syn_parse better in all ten
  (-0.5..-1.2%), but tiny_skia_2d slower in nine (up to 3%) and
  regex_search in ten (0.1..1.1%), geomean equal: **not for a Windows
  default**. tiny_skia's reading follows the functions of the internal
  `tail` convention (with only the others changed it reads as before),
  but the NULLSEL build moves the same row with none of tiny-skia's code
  changed: layout or a real cost of the shorter stage functions is open.
  Test
  `tail_only_function_has_no_alignment_pad`; item 184 of
  `vendor/cranelift-codegen/PLIRON_PATCH.md`.
- `PLIRON_NULLSEL` (vendored Cranelift, x86-64 compile path; default on
  for an x86-64 build since 2026-12-14, `=0` off) — the address of a `notrap` load or store that is `select c,
  0, p` is `p` when the select has no other use (`Context::
  null_select_addr`, ahead of the compile-path egraph): the access cannot
  fault and nothing maps the first page, as LLVM's instcombine folds `load
  (select c, null, p)`. The shape is `unwrap_unchecked` on the `Option<&T>`
  a slice iterator's `next` returns, so every `str::chars` loop: each
  continuation byte of `next_code_point` was read through a `cmov` against
  a zero register. syn's `peek_punct`, a leaf, pushed six registers and
  now pushes three (LLVM two). Linux appbench exact instructions against
  LLVM: syn_parse 1.0660x -> 1.0537x, regex_search 1.0351x -> 1.0334x, the
  rest equal; 70 functions differ, 764 instructions of code and 324
  `cmov`s fewer. Windows wall time, seven tables: syn_parse and the rest
  inside their noise, tiny_skia_2d 0..4% slower in six with none of its
  functions changed (that row moves with layout there, see TAILLEAF).
  Measured and left out: folding a select another use keeps
  alive (toml and serde +0.03%: the pointer becomes a second live value),
  and deciding the other selects on `c` that the access dominates (18
  more functions, no count better). Test
  `null_select_address_is_the_other_arm`; item 185.
- `PLIRON_SW_SRET` (vendored Cranelift, x86-64; default on for an x86-64
  build since 2026-12-14, `=0` off; no effect on Windows, where
  shrink-wrapping is off) — `Context::shrink_split` also
  hands the struct-return parameter to the save block, and a `return`
  inside the block's region gives back that copy (`Lower::gen_return`,
  thread-local `PLIRON_SPLIT_SRET`). x86-64 returns the `sret` pointer in
  `%rax`, and lowering read it from the parameter's own register at every
  `return`: the parameter stayed live across the region's calls, took a
  callee-saved register in the entry block, and the saves could not leave
  the entry in any struct-returning function. proc_macro2's
  `token_stream::IntoIter::next` ran five pushes, a frame and their undo
  around a copy of four words: 28 instructions -> 16. Linux appbench exact
  instructions against LLVM: syn_parse 1.0664x -> 1.0618x, toml_roundtrip
  1.1094x -> 1.1091x, the rest equal; 19 functions differ.
  `PLIRON_SHRINKWRAP_MAXLIVEIN=4` with it: flate2_deflate +0.6%, stays 3.
  Test `shrink_wrap_region_returns_its_own_copy_of_the_sret_pointer`;
  item 186. All three knobs together: syn_parse 1.0664x -> 1.0370x,
  toml_roundtrip 1.1094x -> 1.1024x, serde_json 0.9913x -> 0.9864x,
  regex_search 1.0351x -> 1.0334x, `.text` -0.28%.
- `CLIF_CHECK_FP=0`, `CLIF_CHECK_OPT=speed_and_size` (`clif-check`) — replay
  with the backend's flags for a target that omits frame pointers. Without
  `CLIF_CHECK_FP=0` an x86-64 Linux function is allocated with one register
  fewer than in the build and the replay's code is not the build's
  (`compress_inner`: 233 stack references against 166).

## Housekeeping

- `harness/disk.sh [--sweep|--prune]` — build-dir sizes; drop stale
  build units / scratch `target-*` dirs.
- `target/backends/` holds the keyed dylib copies of
  `harness/backend_path.py` (`--list` shows them). Each call keeps the 8
  most recently used and anything used in the last 2 hours;
  `harness/backend_path.py --prune --keep N [--min-age 0]` or
  `disk.sh --sweep` (keeps 2) removes more.
- Worktrees: reclaim space with `cargo clean` inside one rather than
  `git worktree remove`, which loses uncommitted work.
