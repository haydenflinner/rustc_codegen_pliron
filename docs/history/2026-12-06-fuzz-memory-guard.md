# 2026-12-06: memory-aware fuzz chains and wasm seed 170

## wasm seed 170: i64 reduction identity

The wasm chain stopped on seed 170 with an `smin` reduction mismatch.
The root cause was `pliron-clif-opt/src/loopvec.rs::red_identity`: at 64
bits `mask` is `-1`, and Rust's `>>` on `i64` is arithmetic. The identity
for `smin` therefore became `-1` instead of `i64::MAX` (and the `smax`
identity became `0` instead of `i64::MIN`). The fix performs the shift in
`u64` and casts back, making it a logical shift at every width.

Regression coverage is `pliron-clif-opt/tests/loopvec_minmax.rs`; the
i64 smin test failed before the fix and passes after it. The archived
seed-170 repro passes all 20 kernels in both default and scalar modes.

## Memory pressure is an oracle hazard

earlyoom became active again while the restarted campaign and a gate build
were running. It SIGTERM/SIGKILLed rustc, cargo, rafuzz children, and even
small newly-spawned Python/Chrome helper processes. Two rustlantis stops
(seeds 201676 and 300868) were initially reported as pliron compile errors,
but their messages were only partial `static_mut_refs` warning output left
behind by killed rustc processes; `static_mut_refs` is a warning in the
edition used by these generated programs, not the compile error the
harness classification made it look like.

The chains now treat this as a resource event rather than a correctness
failure:

- `harness/run.py` reports externally SIGTERM/SIGKILLed fuzz compiles as
  `compile-killed` instead of trying to classify truncated stderr.
- `harness/rafuzz.py` treats SIGTERMed ra2/clif children as inconclusive
  and pauses rather than spinning through seeds and filling `failures.tsv`.
- `harness/fuzzchain.py` SIGSTOPs an in-flight batch while the memory/load
  guard is tripped and resumes it when pressure clears.

The standing chains were restarted with high stand-down thresholds
(48-54% kernel memory-free depending on lane, plus a 10% swap-free floor).
At the time of writing the machine was at ~49% memory-free with only ~5% of
swap free, so all lanes were correctly waiting rather than fuzzing. rafuzz additionally has a tiny shell wrapper
that rechecks once a minute if the Python loop itself is killed.

Consequence: coverage is intentionally zero during memory pressure. That
is preferable to earlyoom killing compiler processes and corrupting the
oracle. The cost is that the chain cannot make progress until the memory
level recovers; a full gate build was likewise blocked by SIGKILL, so the
local fixes could not yet be pushed under the standing gate-green rule.
