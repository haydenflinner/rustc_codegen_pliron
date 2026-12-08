# 2026-12-07 — repartition survival cost model and first copy-benefit decision

This continues `2026-12-07-repartition-foundation.md`. The question is not
"how large is the MIR body?" but "what does the owned pipeline do to this
occurrence?". The first estimator is therefore a survival model multiplied by
a conditional lowered-size model. It is deliberately a small structural
decision tree, not a statistical fit.

## Measurement added

`PLIRON_REPART_DUMP=items` rows now include MIR shape and edge features:

- `blocks`, `stmts`, direct MIR call terminators (`mcalls`) and indirect
  calls (`icalls`), `loopy`;
- `uses`/`wuses` from the upstream used-item graph;
- per-slot reverse callers (`callers`, split root/copy as `rcallers` and
  `ccallers`);
- direct-call reverse edges (`dcallers`, `drcallers`, `dccallers`), obtained
  by resolving MIR `Call` and drop-glue terminators with `Instance::expect_resolve`;
- inline class `inl` (`0` none, `1` hint, `2` always, `3` never), `cold`,
  `glue` and `traitimpl`.

The distinction between `callers` and `dcallers` is the important new
structural fact. rustc's used-item graph records function-value references
as well as calls; those uses cannot be consumed by the inliner. Resolving the
MIR terminator separates them.

`harness/repart_size.py` now parses all row keys, uses the repository pinned
toolchain for crates outside the repository, and handles hyphenated crate
names (`regex-syntax` -> `libregex_syntax`). `harness/repart_survival.py`
replays the Rust estimator against those rows and joins post-object bytes.

## Survival evidence

Regex-syntax, identity+repartition pooled only for feature validation
(6,720 rows total; unelected `local-copy` rows shown here):

- all copies: 3,779 rows, 117 live (3.1%), 35,368 inferred text bytes;
- `callers=0`: 325 rows, 0 live;
- `inl=2` (always-inline): no survivors;
- address/data-held trait implementations (`callers>0`, `dcallers=0`,
  `traitimpl=1`): 64/64 live in regex;
- `#[inline(never)]` local copies: 4/4 live in regex, conditional mean
  1,428 bytes;
- ordinary direct-called copies: about 1.6% survival, but the rare survivors
  carry the large parser/comparator bodies;
- direct-called drop glue: about 11.6% survival.

Memchr is smaller but cleaner: the validation set has seven surviving
unelected local copies, all seven are exactly the address-held trait-impl
class; every ordinary direct-called local copy died. Conditional live bytes
were 584 actual vs 770 predicted.

Regex conditional byte mass is close in aggregate even though individual
bodies are coarse: 35,368 actual bytes vs 36,380 predicted bytes over the
live local-copy rows. The exact probabilities in the low-survival direct
bands are not calibrated (the model uses small nonzero priors there), and a
few large direct-called survivors mean this remains a byte-weighted tail
problem. Do not read row-count accuracy as success.

## First estimator and placement rule

`src/repart.rs` now has:

- `copy_lowered_bytes`: a coarse conditional size estimate. The breakpoints
  are empirical (`mir>=50`, `uses>=4`, tiny scaffolding) and intentionally
  insensitive to small MIR-size changes.
- `copy_estimate`: survival permille plus a local-copy benefit charge.
  Address-held trait implementations have benefit 0 because there is no
  direct call edge whose inlining/local-call optimization would be lost.
  Ordinary direct-called survivors have a high benefit charge and currently
  do not drive election.
- `occurrence_estimates`: linear unique-item shape/direct-edge scans plus
  per-slot reverse graphs.
- opt-in `PLIRON_REPART_COSTHOMES=1`: elects a home only when the
  high-confidence expected duplicate bytes exceed one owner body, while
  preserving the established glue/`PLIRON_XCGU_MONOMIN` floor.

The initial version replaced rather than preserved the existing glue floor.
That was a useful negative result: regex identity lost all 95 glue homes and
grew from 299,632 to 306,160 text bytes. Whatever the long-term owner-
retention cost is, unconditionally deduplicating drop glue is currently
paying for itself on this input; the additive rule is the measured one.

A second limitation is ownership legality: concrete nonlocal dependency
items are still excluded from home election because their upstream archive
may already contain a strong definition. This excludes some otherwise
obvious duplicated `core`/`alloc` fmt methods. Do not remove that guard
without a linkage design; duplicate strong definitions remain a hard zero.

## First measured decision

Regex-syntax, release rlib, 8 CGUs, byte counts only (machine contended):

| mode | text | vs identity | object bytes | duplicate strong |
|---|---:|---:|---:|---:|
| identity + costhomes | 299,632 | — | 1,494,040 | 0 |
| repart baseline (previous measurement) | 300,624 | +992 / +0.33% | 1,916,960 | 0 |
| repart + costhomes | 298,960 | **-672 / -0.22%** | 1,913,680 | 0 |

The swing from baseline repartition is -1,664 text bytes. It comes from only
five additional homes: local-type `Debug` implementations including
`HirFrame`, `Option<Box<_>>`, `Option<bool>`/`Option<char>`-style local
instantiations, and `Flags`. Non-owner copies rise from 796 to 810. Identity
is unchanged, as intended for the additive rule.

Memchr still does not beat identity: both before and after cost homes the
repartitioned text is 26,592 vs identity 26,520 (+72). One `Hash::fmt` home
is elected, but the byte effect is within the small-copy noise; the larger
`Finder::fmt` copy is correctly not elected because one occurrence is already
orphan/dead in the plan. This is an honest limitation, not evidence that the
first rule solves the small-copy class generally.

Object bytes remain much larger under repartition (about +420 KB on regex),
mostly `__const` and `__eh_frame`. That is still unowned by this estimator;
the present evaluation is final text bytes.

## Validation commands

```sh
python3 harness/repart_size.py \
  --crate ~/.cargo/registry/src/index.crates.io-*/regex-syntax-0.8.10 \
  --modes identity,on --prefix target/repart-cost2-regex \
  --env identity:PLIRON_REPART_COSTHOMES=1 \
  --env on:PLIRON_REPART_COSTHOMES=1

python3 harness/repart_survival.py \
  --crate ~/.cargo/registry/src/index.crates.io-*/regex-syntax-0.8.10 \
  --prefix target/repart-direct-regex
python3 harness/repart_survival.py --crate target/crates/src/memchr-2.8.3 \
  --prefix target/repart-direct-memchr
```

Syn was not measured through `repart_size.py`: building the registry source
directly asks Cargo to resolve the unpackaged `syn-test-suite` dev-dependency.
`harness/ctime.py` already knows the correct direct-rustc dependency setup;
that should be reused rather than treating the Cargo failure as a syn result.

## Direct ctime-input measurements (end-of-lane frozen state)

The dead lane's last uncommitted edit was a coherent measurement harness,
`harness/repart_inputs.py`, plus the matching direct-output rlib fallback in
`harness/repart_survival.py`. It reuses `harness/ctime.py`'s direct-rustc
input setup, so syn no longer goes through Cargo's unpackaged
`syn-test-suite` resolution path. The harness had already run successfully
before the lane froze; these are its frozen `target/repart-direct-*.out`
results, preserved here before the worktree was retired.

Eight CGUs, release rlibs, byte counts only:

| input | mode | text | object bytes | duplicate strong |
|---|---|---:|---:|---:|
| kernels | identity | 41,868 | 114,776 | 0 |
| kernels | repart | 47,312 (**+5,444 / +13.00%**) | 169,512 | 0 |
| syn | identity | 722,896 | 1,978,056 | 0 |
| syn | repart | 701,960 (**-20,936 / -2.90%**) | 2,292,488 | 0 |

The frozen invocation was not recorded. `repart_inputs.py` clears all
inherited `PLIRON_*` variables and only applies `--env` arguments, while its
default is plain `PLIRON_REPART=1`; no small non-glue elected homes appear in
either item dump, so `PLIRON_REPART_COSTHOMES` had no visible effect in these
two runs whether or not it was passed. Treat these as baseline-repartition
evidence, not as a verdict on the cost-home rule.

Read honestly, the first direct-input matrix is mixed and mostly negative:
syn's text shrinks by 2.90%, but its object bytes grow by 314,432; kernels
grow in both text (+13.00%) and object bytes (+54,736). The ownership
invariant held (`duplicate-strong=0` in every mode). Calibration still says
MIR size is not a cost model: live-row Pearson is 0.574/0.668 for
kernels/syn repartitioned, but most copies still vanish and survival remains
the first-order term. The kernels regression is the clearest evidence that
the current movement rule is not ready for enablement.

Validation commands:

```sh
python3 harness/repart_inputs.py --input kernels --modes identity,on \
  --codegen-units 8 --prefix target/repart-direct-kernels
python3 harness/repart_inputs.py --input syn --modes identity,on \
  --codegen-units 8 --prefix target/repart-direct-syn
```

## Next estimator work

1. Syn/kernels now have baseline direct-input measurements above: regex+memchr
   are no longer the only inputs, but the mixed/negative result means the
   cost model still needs feature-level validation before any default flip.
2. Add pre-opt IR op counts per ordinary repartitioned occurrence. MIR shape
   got the first structural classes, but conditional bytes for large direct
   survivors are still coarse.
3. Treat copy-benefit as an explicit cost term, not just a conservative
   exclusion. The current rule intentionally ignores ordinary direct-called
   copies because local IPO value is unmeasured.
4. Revisit owner retention for small glue only after measuring a no-home
   counterfactual; the first replacement experiment shows the existing floor
   is load-bearing.
5. Explain and own the non-text object growth (`__const`, `__eh_frame`) if
   object size becomes part of the card.
