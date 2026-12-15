# 2026-12-15 — CMP (compile-time) attribution for regex-syntax

Corrected profile of the weakest scorecard axis (CMP 1.272 recorded).
**The earlier `PLIRON_TIMING` conclusion ("wide128 = 15.9s ≈ 20% of
wall") was load noise**: those lines are wall-clock per CGU and the box
was at load ~39. `PLIRON_TIMING_CPU=1` records thread-CPU per step —
immune to scheduling — and shows wide128 at ~10 ms total.

## Ground truth (big-vps, release dylib @ fba3822d, regex-syntax 0.8.9)

| | task-clock | wall |
|---|---|---|
| pliron | 14.68 s | 4.06 s |
| stock rustc+LLVM | 7.18 s | 2.63 s |

perf record: 74% of samples in librustc_codegen_pliron.so; rustc
front-end ~11%, alloc/mem (malloc/free/memmove) ~11%, emit+regalloc ~10%.

`-Ztime-passes` (both instrumented, so inflated but comparable):
`codegen_to_LLVM_IR` (our IR-build+iropt+lower) 2.33 s vs LLVM's 0.13 s;
`LLVM_passes` activity (our CLIF pipeline) 4.82 s vs LLVM 0.55 s + 1.26 s
thinlto; `finish_ongoing_codegen` ~1.5 s both.

## Per-phase CPU (PLIRON_MODGEN_FILE + TRACE_FILE, regex-syntax, 16 CGUs)

| phase | ms | note |
|---|---|---|
| iropt (pliron-IR opt) | ~3,900 | inline cluster ~2,700: in.call 746, in.scan 468, inline2 251, partinline 149, inline-always 49 |
| CLIF pipeline | 7,644 | 96% inside step calls |
| regalloc+emit (*compile*) | 1,112 | |
| phaseA lower (MIR→CLIF) | ~762 | |
| modgen | ~314 | defmono 281 (mono-item def), rest trivial |
| phaseC | ~25 | |

iropt sub-breakdown (pt!/trace lines, all CGUs): memcpyopt 342, sroa 317,
nocap+fixpoint ~300, guardelim 143, callgvn 136, phisimp 133, srcfwd 120,
instcombine 83, constbr_ir 74, sroa-fwd 63, xoridem 54, nowrite 87.

CLIF pipeline top steps (of 6,524 ms step CPU): jumpthread 740,
loadfwd+loadfwd2 476, ifconv2 329, licm+licm2+licm3 534, sameargs×3 303,
vrp+vrp_late+vrp_late2 341, egraph×2 267, mergechain 222, dse×3 227,
scopedfwd 198, slp×2 196, edgespec 179, tailmerge 166, clifpeep 138 —
then a flat tail: ~90 more steps each < 100 ms.

## What is already in place (do not re-propose)

- `Analysis` (`an`) shared per-version bundle: cfg/dt/la with edge-fp
  fingerprint validation, `facts`/`amap`/`iso`, shared `Uses` —
  lazily materialized, spare-pool reuse.
- `shape` gating: one lazy `shape_of` scan per fn per version,
  `creates`-mask widening keeps it a superset; steps declare
  `.needs(shape::LOOPS|...)` and skip O(1).
- `stepcache`: content-addressed on-disk per-step/pipeline memo
  (`PLIRON_STEPCACHE=1`) — opt-in; useless for single-shot CMP (pays
  hash+IO on a cold cache).
- jumpthread already has lazy internal CFG/dt caches, `evict`-shrinking
  NonNull seeds, memoized `edge_aux_deps`.
- `PLIRON_GIANT_STEPS` allowlist exists for capping steps on megafns.

## Verdict

The +1.4 s wall / +7.5 s CPU gap is **diffuse real work**: ~120 per-fn
CLIF steps + a second optimization tower (pliron-IR iropt with the
inliner at ~2.7 s). Top single step is 11% of pipeline; no pass is a
runaway. Reaching parity is a multi-front campaign, not a wave:

1. Inliner internals (~2.7 s): `in.scan` re-walks the growing caller up
   to 32 rounds; `in.call` is clone+remap. Candidate: worklist of
   call-site blocks instead of whole-body rescan; verdict memoization.
2. jumpthread (0.74 s): 6.2k-line iterative edge engine; rounds rescan
   terminators/params. Needs fn-level profiling to find which sub-pass
   dominates on real inputs.
3. Alloc churn (~11%): Vec/HashMap-per-pass-per-fn; a thread-local
   scratch pool for `Uses`/small maps is invasive but broad.
4. Systemic: per-fn `prof_hook` allocates a `Box<dyn Send>` per step
   (~120/fn) — cheap fix, ~1% at most.
5. `shape::I128` bit could gate wide128/iconst128/wide_minmax/mulpair on
   i128-free fns (~1% pipeline, easy but marginal).

Measured inputs for future CMP work: kernels 1.47x (0.78 vs 0.53 s),
regex-syntax ~1.5x (3.6 vs 2.4 s wall; 14.7 vs 7.2 s CPU).

## Repro

```
# CPU-accurate per-step profile (use TIMING_CPU, not TIMING alone):
PLIRON_TIMING=1 PLIRON_TIMING_CPU=1 PLIRON_TRACE=pliron::timing=info \
  rustc -O regex-syntax/lib.rs --crate-name regex_syntax --crate-type rlib \
  --edition 2021 --cfg 'feature="std"' --cap-lints allow \
  -Zcodegen-backend=target/release/librustc_codegen_pliron.so
# per-fn totals: + PLIRON_TRACE_FILE=/tmp/x.log (trace <pid> *pipeline* <ms> <fn>)
# modgen rows: PLIRON_MODGEN_FILE=/tmp/mg.log
# perf: perf record -F 499 -g rustc ... ; perf report --stdio --no-children
```
