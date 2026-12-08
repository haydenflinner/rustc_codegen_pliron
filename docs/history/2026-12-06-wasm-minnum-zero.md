# wasm `minnum`/`maxnum` signed-zero parity (fuzz seed 121)

The overnight wasm loop-kernel chain stopped at seed 121. Kernel 17 is an
`f32` maximum reduction over `(x - x) * x`: `x - x` produces `+0`, and the
multiply by negative `x` turns that into `-0`, so the reduction depends on
how `max` treats opposite-signed zeros.

Two separate parity gaps were present:

1. Scalar `llvm.minnum`/`llvm.maxnum` lowering used Cranelift `fmin`/`fmax`
   as the core operation. On wasm those become the `f32.min`/`f32.max`
   instructions, which canonicalize an opposite-zero tie (`max(+0,-0)=+0`,
   `min(+0,-0)=-0`). Stock LLVM instead emits an ordered compare plus
   `select`, so a tie chooses the second operand. This also depended on the
   lowering mode: using the job's `wasm` flag missed a simd128-enabled path;
   the target test must be `st.target.is_wasm()`.
2. After fixing the scalar operation, seed 121 still has 4/20 mismatches in
   the default simd128 build, while `--scalar` passes 20/20. Stock LLVM's
   vectorized reduction keeps four independent lane accumulators, then folds
   lanes with `fmaxf` before the scalar remainder. pliron does not currently
   recognize this compare/select min/max reduction in `loopvec`, so it runs
   the reduction in the scalar iteration order instead. Opposite-zero ties
   are ordering-sensitive, so the remaining mismatch is vector reduction
   reassociation/order parity rather than the scalar min/max instruction
   semantics. Seed 584 later closed the classification: that ordering
   divergence is accepted as nsz-licensed and excluded in the fuzz generator;
   see `2026-12-08-wasm-seed584.md`.

Regression coverage landed with the scalar lowering fix:

- `tests/wasm/smoke/run.mjs` checks both operand orders for f32/f64 min/max
  zero ties through the wasm emit/link/run path.
- `pliron-clif-opt/tests/vecsel_native.rs::minmax_tie_second_zero` pins the
  explicit tie-second mode.

Proof of regression: with pre-fix backend
`target/fuzzchain/backends/30a9e8f890f191f7/librustc_codegen_pliron.dylib`,
the updated wasm smoke test fails exactly

```text
FAIL fops32 max(+0,-0) = false (want true)
FAIL fops32 min(-0,+0) = false (want true)
FAIL fops64 max(+0,-0) = false (want true)
FAIL fops64 min(-0,+0) = false (want true)
```

With the fixed backend it passes; `tests/wasm/fuzz.sh 121 20 --scalar` passes
20/20. The failure artifacts remain in `target/fuzzchain/failures/wasm-121/`.
