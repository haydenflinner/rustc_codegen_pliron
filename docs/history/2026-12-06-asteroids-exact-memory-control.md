# 2026-12-06: asteroids exact instruction attribution — explicit memory/control, not regalloc

This continues `2026-12-06-asteroids-hotwarm.md` and
`2026-12-06-asteroids-bunroll.md`. The question was what keeps
`SoftFemSystem::assemble_operator` at about 1.163x LLVM in the wasm
driver after the hot/warm inlining work.

## Exact native instruction counts

`bench/heldout/irdiff.py` does not normally know the ad-hoc `astdrv`
driver; for measurement it was added to `run.BENCHES` in the invoking
Python snippet. The pliron link needed rust-lld plus
`--allow-multiple-definition` because rapier2d and parry2d both contain
generic trait-method bodies such as
`Triangle::project_local_point_and_get_location` (itself a likely
xcgu/monomorphization visibility bug). That workaround is suitable for
attribution, not for exact fractional totals; the duplicated methods are
small beside the gaps below.

The exact aarch64-linux-musl callgrind total was:

```text
llvm   629,539,357 instructions
pliron 1,300,314,822 instructions  (x2.066, +670.78M)
```

This native total is much worse than the wasm driver's 1.163x and should
not be read as the same residual. It includes NEON/vector legalization,
Linux ABI and other rapier solve code. Its value here is the exact
instruction-class split. `assemble_operator` itself was:

```text
99,215,120 -> 302,034,756 instructions  (+202,819,636)
```

Major exact mnemonic/class deltas inside that symbol (small vector-shuffle rows omitted):

| class | llvm | pliron | delta |
|---|---:|---:|---:|
| integer/index ALU | 24,263,416 | 113,186,896 | +88,923,480 |
| load | 17,779,020 | 53,052,728 | +35,273,708 |
| store | 4,308,060 | 39,058,924 | +34,750,864 |
| conditional branch | 7,334,880 | 32,070,840 | +24,735,960 |
| vector/integer `dup` | 3,585,120 | 14,926,800 | +11,341,680 |
| scalar fp | 32,565,780 | 40,865,700 | +8,299,920 |
| jump | 327,840 | 7,523,644 | +7,195,804 |

So the function's excess is not floating-point arithmetic: scalar fp is
only about 4% of the +202.8M function delta. The dominant terms are
index/address/control integer work and explicit memory traffic.

The exact source-line table has the same shape. Examples:

```text
core_arch/macros.rs:173       +117.94M, almost entirely ALU/other
soft_fem_sparse.rs:133         +62.19M: load +10.53M, stack-store +11.14M,
                                ALU/other +40.52M
slice/index.rs:238             +31.33M: load +11.49M, cbranch -18.20M,
                                ALU/other +32.23M
clone.rs:716                   +31.32M: load +5.89M, stack-load +5.87M,
                                stack-store +1.96M, fp +9.78M, ALU +7.83M
soft_fem_system_assemble.rs:84  +7.40M: load +1.47M, stack-load +0.98M,
                                stack-store +0.52M, fp +3.91M
```

The line table is whole-program rather than only `assemble_operator`:
inlining differs, so it is evidence about the kind of work, not a clean
per-caller bill.

## Wasm evidence excludes regalloc as the primary boundary

The wasm driver comparison is more direct for the original question
because wasm memory operations are explicit linear-memory operations;
they are not spill slots invented by our native register allocator.

For the current pipeline (`target/astdrv/warmhotfp2.wasm`), the
`assemble_operator` body had:

```text
5,034 wasm ops, 22 loops
locals 2,448; int 873; control 717; memory 523; fp 422
memory: 157 f32.load, 133 f32.store, 82 i32.load, 62 i64.load, 76 i64.store
```

The corrected V8/TurboFan hot-loop attribution (after fixing
`harness/v8/hotloops.py` to select the requested wasm function index,
not every TurboFan section) put 31.3% of the function's ticks in one
99-machine-instruction innermost loop whose wasm slice is dominated by
scalar f32 loads/stores, local traffic and loop control. LLVM consolidates
more of the same work into a larger straight-line loop.

Thus the residual is present before native register allocation. It may
be made worse by regalloc, but regalloc quality is not the root cause.

## Blanket bunroll and slotprom-cap hypotheses both failed

The earlier `PLIRON_UNROLL2_BUNROLL=1024` artifact did flatten part of
the triangular loop shape, but the function became worse statically:

| artifact | ops | loops | local | control | memory | fp |
|---|---:|---:|---:|---:|---:|---:|
| warmhotfp2 | 5,034 | 22 | 2,448 | 717 | 523 | 422 |
| bun1024 | 6,592 | 21 | 3,383 | 830 | 719 | 727 |

The extra copies do not become LLVM-style straight-line scalar code.
They retain memory round-trips and branch scaffolding, so merely raising
the unroll budget is not a lever.

A second hypothesis was that `slotprom`'s fixed `MAX_FIELDS=48` cap was
refusing the small-matrix slots in this very large function. The exact
measurement says no: `PLIRON_SLOTPROM_EVICT=1` produced

```text
llvm 629,539,357; evict build 1,300,293,093 (x2.065)
assemble_operator 99,215,120 -> 302,034,756, unchanged
ConjugateGradient::solve 248,194,740 -> 542,930,383, unchanged
```

Either the hot slots are rejected for a different reason (escape,
overlap, call synchronization, dynamic indexing) or they never reach
slotprom in a promotable form. Cap eviction is not the missing piece.

## Attribution

The residual is pass territory, but not a single small cleanup:

1. fixed-size matrix/vector temporaries remain memory-resident across
   triangular loops and helper boundaries;
2. loop unrolling clones control instead of producing the straight-line
   exact-trip form LLVM reaches, so downstream scalarization cannot see
   simple constant-indexed memory;
3. address/index arithmetic and bounds/control structure multiply with
   the memory traffic.

The next attack should treat nested exact-trip straightening and
small-aggregate scalarization as one problem. A peel/copy unroller by
itself is not enough: it has to remove the control skeleton (or prove
the exact-trip prelude/postlude away) before memory forwarding/SROA can
turn the fixed arrays into SSA values. Helper-boundary copy elision and
sret/in-place return placement are the second adjacent term.

No runtime timing conclusion is drawn here; daytime machine load makes
timing unreliable. The evidence above is exact instruction counts and
static wasm shape.

## Bounded-round closeout: do not patch this as a budget problem

A further structural check of the existing `bun1024` artifact closes the
small version of the nested exact-trip idea. The loop count barely moved
(22 -> 21) while the body grew by 1,558 ops and every important class
grew with it. The unroller is copying controlled iterations, not
rewriting a provably exact nested counted nest into acyclic straight-line
code. The missing transform would have to prove the inner and outer
constant trip structure, remove both control skeletons in the same
rewrite, and only then let memory forwarding/scalar replacement see
constant-indexed fixed arrays. That is a new loop transform plus its
correctness scaffolding, not a bounded relaxation of `bunroll`'s budget;
landing a partial version predictably repeats the cap-1024 result.

The item-2 thread is therefore closed as attribution-complete rather
than transformed: the residual is explicit small-matrix memory/control/
index work, scalar fp and native regalloc are ruled out as primary
causes, blanket bunroll is a negative, slotprom cap eviction is a
negative, and the remaining fix is design-scale. Fresh effort is better
spent on the comparably sized `dims_page` wasm residual unless someone
takes the loop-transform project as its own lane.
