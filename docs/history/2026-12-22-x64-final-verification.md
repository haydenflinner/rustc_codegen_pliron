# x86-64 final verification at freeze `e2459412` (2026-12-22)

This note is the x86-64 half of the wrap. It covers correctness and
performance at the freeze commit
`e24594128940070561be54c517150efa829b912e` ("Flip PLIRON_EGSAFE_I128
default on, with its four readers"), measured on `big-vps`. The macOS
half is `00679e4a`. It does not edit `PARITY.md`.

**One finding.** Recording the clcg corpus crashed the x86-64 lowering
while compiling `cranelift-codegen` (§1.2). `b9839d61` fixes it, with a
regression test. Every measurement in §2 – §5 is at the freeze. The fix
changes only code that crashed before (§1.2), so the numbers stand for
`b9839d61` too.

## 0. Host and method

- **Host:** `big-vps`, NixOS, i7-7700 (4 cores / 8 threads), 62 GiB.
- **Toolchain:** from the flake (`nix develop`): `rustc 1.103.0-nightly
  (f80689d74 2026-12-18)`, the pinned `nightly-2026-12-19`.
- **Checkout:** `/root/pliron-fft-x64` at `e2459412`, clean. Its older
  uncommitted `jearena.rs` diff, already upstream in `87bb8dcc`, was
  saved to `/root/pliron-fft-x64-jearena-wip.patch` and reverted.
- **Backend:** a release `.so`, sha256 `a6c3dc6c…10b57f2`, kept as
  `/root/x64-final-e2459412.so`.
- **Timing:** ctime ran under `nice -n 10`, as in
  `2026-12-21-x64-rerating.md`.
- **Load.** The host was shared, and the 1-minute load average was
  logged every 30 s. A sister operation (`min`) held one core at 99%
  throughout. The `lina` nightly lane ran its e2e suite (vite,
  chromium), and the dsa devnet processes were up. No dsa bench sweep ran
  during the session, so the `/tmp/pliron-bench.lock` protocol was not
  used.

  | measurement | 1-minute load |
  |---|---|
  | correctness leg (gate, corpora) | 7 – 37 |
  | 8-app PMU run 1, appbench-ext run 1, STK (16:00 – 16:04, during the gate's builds) | 11 – 20 |
  | ctime-v3 run 1 | 6.2 – 10.8, median 7.6 |
  | ctime-v3 run 2 | 5.6 – 6.8, median 6.1 |
  | 8-app PMU run 2 and appbench-ext run 2 (16:49) | 3.5 (5-minute average 6.2) |

- **What load moves:**
  - Instruction counts (`instructions:u`), code bytes, frame bytes and
    peak RSS do not move with load. They are the firm columns.
  - Wall time and cycles do move with load. The second 8-app and
    appbench-ext runs were made at the session's lowest load for that
    reason.

## 1. Correctness

### 1.1 At the freeze `e2459412`

| check | result |
|---|---|
| `harness/gate.py --full` | **passed, 168 jobs in 865.2 s** (its `corpus:clcg` leg replayed the partial clcg corpus of §1.2) |
| `PLIRON_VERIFY=full clif-check report target/corpus/std --check` | 4,340 functions: **3,890 ok, 450 inconclusive, 0 bad** (17.4 s) |
| `PLIRON_VERIFY=full clif-check report target/corpus/smoke --check` | 4,436 functions: **4,063 ok, 373 inconclusive, 0 bad** (14.5 s) |
| `harness/corpus.sh clcg` (compiles our vendored `cranelift-codegen` for x86-64) | **ICE**: 14,325 functions recorded, then `rustc` panicked (§1.2) |

Smoke recording skipped ten programs that do not build on this host
(`asmcfi`, `asmextern`, `asmlabels`, `atomic128`, `lto`, `nostd`,
`proc_macro`, `repartscan`, `xcgulink`, `xfactsplugin`). These are the
usual Linux skips, not failures.

### 1.2 The clcg ICE and its fix (`b9839d61`)

**The symptom.** Compiling `cranelift-codegen` with the x86-64 backend
panicked here:

```
thread 'opt cgu.13' panicked at vendor/cranelift-codegen/src/machinst/lower.rs:2508:13:
assertion failed: !self.inst_sunk.contains(&inst)
```

The function was
`VCode<x64::MInst>::extend_debug_locations::{closure}`: hashbrown's SIMD
`find` followed by a `partition_point` over a sorted vector. The dumped
CLIF reproduces the panic in `clif-check vcode` with
`CLIF_CHECK_TRIPLE=x86_64-unknown-linux-gnu`, with no rustc. Turning off
any one of the day's knobs does not make it go away (`EGSAFE_I128`,
`MASKZX`, `X64_MULHILO`, `X64_SELCARRY`, `NULLSEL`, `X64_ADDRPARAM`,
`LFTR_KEEP`, `EGSAFE_LIVE`, `ARGREMAT`, `AMODESPLIT`). Only
`PLIRON_SINKCHAIN=0` does.

**The reduced case** (`n + (*p <= x) as usize`, tested against zero, and
decremented in another block):

```
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v0
    v4 = icmp ule v3, v2
    v5 = uextend.i64 v4
    v6 = iadd v5, v1
    v8 = icmp eq v6, 0
    brif v8, block1, block2
block1:
    return v2
block2:
    v10 = iadd v6, -1
    return v10
```

**The cause.** `1e3b27a0` (2026-12-13, `SINKCHAIN`, `PLIRON_PATCH.md`
item 146) lets a load sink into an instruction it reaches through a
short chain of single-use pure values. Three things happen in order:

1. `block2` is lowered first. Its `iadd v6, -1` becomes
   `lea -1(%a, %b)`, a rule that matches through `v6 = v5 + v1`, so it
   puts `v5` (the `uextend`) in a register.
2. In `block0`, the `cmp; sbb` rule for `v6` (`iadd_uext_ucmp`) then
   sinks the load `v3` through the chain `v4 -> v5` into its `cmp`. The
   only guard was that the load itself had no lowered use.
3. `v5` is still needed in a register, so its `icmp` is lowered on its
   own, and that `setbe` reads `v3` from a register that was never
   defined.

**The fix.** The chain walk skips an intermediate with
`value_lowered_uses != 0`. Users are lowered before their defs, so
every such materialization has already happened when the sink is
decided. This is the same argument as the existing test on the load.
The fix only changes code that panicked before: any sink it now refuses
left a standalone copy that read the sunk load from a register.

**Test.** `w12_x64_density::sink_chain_skips_an_intermediate_already_in_a_register`.
It fails without the fix (the same panic) and passes with it. The rest
of `w12_x64_density` (4 tests) and `carbon_x64_parity` (52 tests) pass
on `big-vps`. The macOS gate at the fix passed: 166 jobs in 260.5 s.

### 1.3 At the fix `b9839d61`

| check | result |
|---|---|
| `harness/corpus.sh clcg` | **18,291 functions, no ICE** (164 s). The x86-64 clcg build compiles only the host `x86` backend; the ~38k of the aarch64 corpus include more |
| `PLIRON_VERIFY=full clif-check report target/corpus/clcg --check` | 18,291 functions: **14,698 ok, 3,593 inconclusive, 0 bad** (79.3 s) |
| `harness/gate.py --full` (smoke, std and the full clcg corpora) | **167 of 168 jobs ok in 984.9 s**; `corpus:clcg` 275.9 s on the full corpus. The one failure, `dbgextpath`, was the scratch worktree's: its `target` was a symlink, and DWARF recorded the resolved path. With a real `target` directory, `gate.py --only dbgextpath` passed. |

## 2. ctime-v3 (14 inputs, med/3, interleaved; two runs)

The command was `harness/ctime.py --v3 --runs 3 --dylib <freeze .so>`,
with fresh LLVM baselines (no `--llvm-cache`). Code bytes are identical
across the two runs on all 14 inputs.

| input | LLVM ms | pliron ms | CMP | spread L/P % | LLVM MiB | pliron MiB | MEM | LLVM B | pliron B | SIZ | run 2 CMP / MEM / SIZ |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| kernels | 704 | 942 | 1.34 | 17/164 | 163 | 169 | 1.04 | 31,180 | 40,471 | 1.30 | 1.43 / 1.04 / 1.30 |
| kernels-wasm | 972 | 840 | 0.86 | 193/24 | 142 | 153 | 1.08 | 27,483 | 28,290 | 1.03 | 0.76 / 1.06 / 1.03 |
| regex-syntax | 2836 | 2791 | 0.98 | 22/113 | 268 | 363 | 1.35 | 248,336 | 303,554 | 1.22 | 1.01 / 1.34 / 1.22 |
| regex-wasm | 3021 | 2417 | 0.80 | 39/34 | 263 | 250 | 0.95 | 207,567 | 223,294 | 1.08 | 0.77 / 0.94 / 1.08 |
| syn | 5799 | 5034 | 0.87 | 1/45 | 422 | 502 | 1.19 | 1,118,137 | 785,300 | 0.70 | 0.81 / 1.19 / 0.70 |
| aho-corasick | 2157 | 2267 | 1.05 | 5/41 | 269 | 342 | 1.27 | 213,551 | 237,393 | 1.11 | 0.96 / 1.26 / 1.11 |
| regex-automata | 4467 | 5278 | 1.18 | 0/47 | 422 | 612 | 1.45 | 582,814 | 723,022 | 1.24 | 1.13 / 1.42 / 1.24 |
| gimli | 1483 | 1455 | 0.98 | 2/10 | 323 | 343 | 1.06 | 53,438 | 52,353 | 0.98 | 0.97 / 1.05 / 0.98 |
| serde-derive | 4530 | 5025 | 1.11 | 4/32 | 382 | 492 | 1.29 | 2,114,675 | 2,013,699 | 0.95 | 1.01 / 1.21 / 0.95 |
| serde-json | 881 | 911 | 1.03 | 16/37 | 226 | 256 | 1.13 | 67,397 | 80,414 | 1.19 | 0.91 / 1.13 / 1.19 |
| miniz-oxide | 758 | 607 | 0.80 | 8/55 | 166 | 176 | 1.06 | 43,083 | 53,204 | 1.23 | 0.78 / 1.06 / 1.23 |
| num-bigint | 1362 | 1825 | 1.34 | 12/15 | 253 | 369 | 1.46 | 138,859 | 215,270 | **1.55** | 1.30 / 1.46 / 1.55 |
| unicode-norm | 274 | 254 | 0.93 | 18/116 | 176 | 174 | 0.99 | 3,322 | 3,876 | 1.17 | 0.93 / 0.99 / 1.17 |
| futures-util | 987 | 1002 | 1.02 | 10/2 | 270 | 273 | 1.01 | 3,030 | 3,030 | 1.00 | 1.00 / 1.01 / 1.00 |
| **geomean v3 (14), run 1** | | | **1.008x** | | | | **1.156x** | | | **1.109x** | |
| **geomean v3 (14), run 2** | | | **0.967x** | | | | **1.145x** | | | **1.109x** | |
| subset v2 (8), run 1 / 2 | | | 0.995 / 0.960 | | | | 1.164 / 1.154 | | | 1.066 | |
| subset v1 (5), run 1 / 2 | | | 0.954 / 0.928 | | | | 1.114 / 1.107 | | | 1.043 | |

Against the last x86-64 rating (`613a4df9` / `40102372`, 2026-12-21:
CMP 1.039x / 1.055x, MEM 1.156x / 1.150x, SIZ 1.165x / 1.163x):

- **SIZ `1.163x -> 1.109x`** (firm, byte-identical across runs).
  - All 12 native inputs moved down: regex-automata 1.31 -> 1.24,
    regex-syntax 1.26 -> 1.22, serde-json 1.28 -> 1.19, num-bigint
    1.60 -> 1.55, futures-util 1.29 -> 1.00.
  - The wasm inputs went 1.10 -> 1.03 and 1.15 -> 1.08.
  - This is the 2026-12-22 SIZ work: `MERGEFN`, `MEMFAST_BARE`/`_LEAF`,
    `ARGREMAT`/`EDGESINK`, `MOVEHINT` and the wasm size rounds.
  - num-bigint is still the largest gap (§5 of the 12-21 note: the
    vectorized `reverse`).
- **MEM `1.156x` / `1.145x`**, unchanged. The worst inputs are the
  same: num-bigint 1.46, regex-automata 1.45, regex-syntax 1.35.
- **CMP `1.008x` / `0.967x`**, noisy. The load (6 – 11) was lower than
  on 12-21 (6 – 17), and LLVM's own times are about 60% of that run's
  (syn 5.8 s against 9.4 s). Single inputs moved by up to ±12% between
  the two runs (kernels-wasm 0.86 / 0.76, serde-derive 1.11 / 1.01).
  Quote only the geomean, as the two runs' mean, 0.987x.
- **STK** (`harness/frames.py`, regex-syntax): 343 shared functions,
  `42,880 B` against LLVM `43,880 B`, **`0.977x`** (12-21: `0.973x` on
  347). The worst functions are the same: `hir::lift_common_prefix`
  (376 B against 48 B), `ast::parse::parse_set_class_open` (872 against
  552), `ClassSetUnion::push` (344 against 24).

## 3. 8-app PMU (`appbench-w11` sources, 5 interleaved rounds, `perf stat`)

**Setup.**

- Source: `/root/x64-rerate-app`, the same eight workloads as the 12-21
  note.
- LLVM side: the 12-22 build with the same toolchain.
- pliron side: built fresh at the freeze.
- Harness: `ab.py`. Each value is the minimum of 5 runs, and all
  checksums matched in both runs.

| workload | instructions | instructions run 2 | cycles run 1 (load 11 – 20) | cycles run 2 (load ~4) | ms run 2 | `40102372` instructions |
|---|---:|---:|---:|---:|---:|---:|
| syn_parse | 1.0001x | 1.0001x | 0.9683x | 0.9908x | 0.9942x | 1.0044x |
| serde_json | 1.0034x | 1.0034x | 0.9973x | 0.9929x | 0.9917x | 1.0106x |
| toml_roundtrip | 1.0462x | 1.0462x | 1.0780x | 1.0578x | 1.0578x | 1.0522x |
| regex_search | 1.0270x | 1.0270x | 0.9234x | 0.9508x | 0.9604x | 1.0306x |
| flate2_deflate | 0.9888x | 0.9888x | 1.0386x | 1.0633x | 1.0701x | 0.9907x |
| sha256 | 1.0056x | 1.0056x | 1.1511x | 0.9883x | 0.9904x | 1.0056x |
| tiny_skia_2d | 0.8640x | 0.8639x | 0.8548x | 0.8619x | 0.8659x | 0.8667x |
| hashbrown_100k | 0.9687x | 0.9757x | 0.8656x | 0.9301x | 0.9307x | 0.9939x |
| **GEOMEAN** | **0.9865x** | 0.9874x | 0.9799x | **0.9775x** | 0.9807x | 0.9929x |

`.text`: pliron `2,893,408 B` against LLVM `2,854,688 B`, **`1.0136x`**
(`40102372`: `2,952,080 B`, `1.034x`).

How to read it:

- **Instructions `0.9929x -> 0.9865x`.**
  - Every workload improved or held.
  - The largest moves are hashbrown_100k -2.5%, serde_json -0.7%,
    toml -0.6%, syn_parse and regex -0.4%. By the knob notes in
    `AGENTS.md`, these come from the 12-22 x86-64 defaults:
    - `EDGESINK`: hashbrown -1.0%, regex -0.3%, syn -0.2%.
    - `INDUCT2_SHARED_X64`: hashbrown -1.3%.
    - `X64_SELCARRY`: hashbrown -0.6%.
    - `ARGREMAT`: serde -0.4%, toml -0.2%, syn -0.1%.
  - hashbrown moves by ±1% between runs of one binary: its
    `RandomState` changes the probe sequences.
- **Cycles.** Run 2 is the first x86-64 8-app cycle reading on a quiet
  host since `01574690`. It gives `0.9775x`. sha256's 1.15x in run 1
  against 0.99x in run 2 shows how much the load of run 1 distorts.
  regex_search reads 0.92 – 0.95x at 1.027x instructions; as on
  2026-12-14, its cycles follow placement.

## 4. appbench-ext (5 workloads, `perf stat`, 5 interleaved rounds)

`bench/appbench-ext/run.py --rounds 5 --offline --perf ...`, at the
freeze. All checksums matched in both runs.

| workload | LLVM ms | pliron ms | wall | ins | cyc | `613a4df9` ins |
|---|---:|---:|---:|---:|---:|---:|
| lz4_roundtrip | 47.04 | 45.80 | 0.974x | 1.063x | 0.974x | 1.067x |
| fft_f64 | 28.64 | 31.27 | 1.092x | 1.211x | 1.093x | 1.291x |
| petgraph_alloc | 9.36 | 10.14 | 1.084x | 1.158x | 1.079x | 1.201x |
| bigint_modpow | 34.11 | 37.89 | 1.111x | 1.071x | 1.109x | 1.240x |
| chacha_arx | 42.60 | 44.20 | 1.038x | 0.980x | 1.036x | 0.979x |
| **GEOMEAN, run 2 (load ~4)** | | | **1.058x** | **1.094x** | **1.057x** | 1.150x |
| GEOMEAN, run 1 (load 11 – 20) | | | 1.066x | 1.094x | 1.066x | |

- **Instructions `1.150x -> 1.094x`.**
  - bigint_modpow went `1.240x -> 1.071x`: `IVPTR_X64IDX` (-7.3%),
    `INDUCT2_SHARED_X64` (-3.8%) and the `EGSAFE_I128` flip (-3.1%).
    These are the measurements of
    `2026-12-22-x64-appbench-ext-attrib.md`.
  - fft_f64 went `1.291x -> 1.211x`: `UNROLL_GUARD_X64` with
    `PUNROLL_COUNTED_VEC_X64` (-4.9%) and `TWOADDR_F` (-1.4%).
  - petgraph_alloc went `1.201x -> 1.158x`: the `EGSAFE_I128` flip
    (-2.2%) and `X64_SELCARRY` (-0.7%).
- **Wall and cycles.** At load ~4 they are `1.058x` / `1.057x`. 12-21
  gave `1.090x` / `1.068x` at load 20 – 22. The workloads now run about
  half as long as on 12-21 (lz4 47 ms against 87 ms).

## 5. Card inputs (x86-64, freeze `e2459412`; rating `100 + 50 log2(1/r)`)

These are numbers for the coordinator's card. `PARITY.md` was not edited.

| row | freeze `e2459412` | rating | previous (`613a4df9` / `40102372`) | firmness |
|---|---:|---:|---:|---|
| CMP (ctime-v3, 14) | **1.008x** / 0.967x (mean 0.987x) | **99** / 102 | 1.039x / 1.055x (97) | noisy: load 6 – 11; single inputs swing up to ±12% between runs |
| MEM (ctime-v3, 14) | **1.156x** / 1.145x | **90** | 1.156x / 1.150x (90) | firm |
| SIZ (ctime-v3, 14) | **1.109x** | **93** | 1.163x (89) | firm; byte-identical across runs |
| STK (regex-syntax) | **0.977x** (343 fns) | **102** | 0.973x (102) | firm |
| 8-app instructions | **0.9865x** (run 2 0.9874x) | **101** | 0.9929x (101) | firm (hashbrown ±1% from `RandomState`) |
| 8-app cycles | **0.9775x** (load ~4) | — | 1.066x (load 4 – 10, not usable) | usable but placement-sensitive (regex 0.92 – 0.95x) |
| 8-app `.text` | **1.0136x** | — | 1.034x | firm |
| appbench-ext instructions | **1.094x** | **94** | 1.150x / 1.149x (90) | firm |
| appbench-ext wall / cycles | **1.058x / 1.057x** (load ~4) | — | 1.090x / 1.068x (load 20 – 22) | usable |
| COR | freeze: gate --full 168 jobs green, std/smoke 0 bad, clcg ICE; `b9839d61`: gate --full green (§1.3), clcg 18,291 fns 0 bad | — | not run on x64 | firm |

What is left:

- **num-bigint SIZ 1.55x** and MEM 1.46x stay the worst x86-64 inputs.
- **x86-64 `.text` against LLVM** is now within 1.4% on the eight apps.
  The ctime inputs (regex-automata 1.24x, regex-syntax 1.22x, miniz
  1.23x) are where the SIZ gap still is.
- **A broader x86-64 compile sweep.** The ICE in §1.2 was found only
  because clcg compiles a large, real crate through the x86-64 lowering.
  The std and smoke corpora replay the CLIF pipeline, not instruction
  selection, so they cannot see a lowering panic. `harness/crates.py` on
  x86-64 would compile more such code.
