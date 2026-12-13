# 2026-12-13 — toml_roundtrip attribution: what the gap is NOT

Worker `swe21/w10-toml-memmove` set out to fix `toml_roundtrip` (1.146x
Windows / 1.253x Linux) chasing the profile's `__memmove` + L1i-miss
smoking gun. Most of the obvious theories turned out to be wrong for the
real workload; the negative results below are measurements, not guesses.
Linux instruction counts on big-vps (`toml` driver parsing+serializing a
Cargo.lock 60x; appbench numbers agree):

| config | instructions |
|---|---|
| LLVM -C codegen-units=1 | 250.8M |
| LLVM -C codegen-units=16 | 255.4M |
| pliron -C codegen-units=1 | 321.9M |
| pliron -C codegen-units=16 | 325.7M |
| pliron PLIRON_INLINE=2560 (8x) | 307.2M |

## Falsified theories

1. **"memmove is the independent smoking gun."** Flat instruction
   attribution (perf, no call graph): LLVM 177M memmove instructions vs
   pliron 190M — only +12M of the +305M delta. The cycle-time share is
   nearly identical too (15.4% LLVM vs 15.8% pliron); earlier large
   estimates came from stale/contaminated perf.data files.
2. **"Cross-CGU body availability is the bottleneck."** CGU=1 changes
   pliron by only -1.2% (325.7M -> 321.9M). The 2.6x scan-microbench gap
   *was* a cross-CGU copy failure and `PLIRON_REPART_INLFREE` fixed it
   there (47.6M -> 28.4M at CGU=16, see below), but the real crate does
   not care.
3. **"LLVM wins by inlining the winnow scan tower."** LLVM's real-binary
   profile keeps the same structure: 4 `take_till*` symbols in LLVM too,
   and the identical `take_till_m_n<RangeInclusive<u8>>` instantiation is
   a scalar byte-at-a-time loop in *both* compilers (LLVM 70 insns/248B,
   pliron 127 insns/443B — pliron's is worse but neither vectorizes).
4. **"The inliner threshold binds."** PLIRON_INLINE=2560 inlines
   essentially everything (0 take_till symbols left, entry/simple_key
   glue gone) yet only drops 5.7% — inlining happens but the work does
   not collapse. Post-inline simplification, not inlining, is where the
   win would be.

## What the delta actually is (clean flat attribution, +305M total)

- malloc/free family (**~+120M**): `_int_malloc` +51M, free-merge/unlink/
  create +48M, malloc +12M, grow_amortized +9M. Allocation churn — more
  or worse-fragmenting allocations, not slower libc.
- parser combinator bodies at 0-in-LLVM (**~+118M**): `value::{closure#1}`,
  winnow scan closures, `simple_key`, `basic_string`, `comment`,
  `call_mut` — LLVM inlines these *and then the work partly evaporates*;
  when pliron inlines them (INLINE=2560) the instructions mostly stay.
- drop/entry/hash/serde glue at 0-in-LLVM (**~+110M**):
  `drop_glue::<Decor>` +28M, `Item::entry` +28M, `hash_one` +22M,
  `next_key_seed` +19M.
- Serialize side is as bad as parse (parse 1.28x, serialize 1.24x in a
  split measurement) — `write_toml_value` keeps 7 out-of-line
  `core::fmt::write` calls per value vs LLVM's inlined fast paths.

Conclusion: the gap is *diffuse* — per-operation codegen and copy/alloc
elimination spread across everything, not one pass and not CGU
structure. This matches the long-grind narrative in performance.md.

## What DID land: `PLIRON_REPART_INLFREE` (default on)

Repart's cut-copy closure budget charged every upstream-`#[inline]` glue
node against `3*CUTCOPY` — budget exhaust that blocked profitable scan/
combinator copies. These items are already duplicated freely by rustc
and LLVM, so charging them was pure loss. They no longer spend the
budget (still fully copyability-checked; non-inlined bodies still
count). Regression test: `tests/repartscan` in the `repart` stanza —
5 copies with the fix, 0 with `PLIRON_REPART_INLFREE=0`.

End-to-end instructions (fixed/base, big-vps appbench):

- serde_json **0.952x** — now at instruction parity with LLVM (1.000x)
- hashbrown_100k **0.941x**
- syn_parse 0.995x, others neutral, toml_roundtrip 1.011x (slightly
  worse — extra copies compiled but not inlined; watch timing)

## Open leads for the next worker (ranked)

1. Why allocation churn differs: `finish_grow`/`grow_amortized` and the
   realloc-copy paths in string building — same library code, more work.
   Compare one `TomlStringBuilder` push chain instruction-by-instruction.
2. Post-inline copy collapse: even fully inlined, pliron keeps the
   stream-state copies LLVM's memcpyopt/SROA eliminates. The win is in
   the simplifiers, not the inliner — memcpyopt currently forwards only
   call-slot/sret shapes; the by-value stream copies at combinator
   boundaries are a different (harder) pattern.
3. `core::fmt::write` fast paths: pliron's serialize path calls the
   dyn-dispatch trampoline where LLVM resolves simple cases statically.
4. **LICM in scan loops (most concrete lead).** In the out-of-line
   `take_till_m_n` (identical instantiation in both binaries), LLVM
   hoists the character-class range bounds into registers before the
   scan loop (~6 insns/byte); pliron re-executes the invariant byte
   loads `[env+k]` every iteration (~12-14 insns/byte). A simple scalar
   repro (tuple-of-ranges scan over a slice) does NOT reproduce — pliron
   hoists fine there — so the failure is shape-specific: in the winnow
   loop the range loads are control-dependent on the sentinel/first
   check (`je` past them) and on multi-exit structure, so hoisting needs
   speculation on dereferenceability (`licm.rs` already has `deref_fact`
   machinery but does not fire for this shape) or the loads lack
   `notrap`. Fixing scan-loop LICM hits winnow/serde/syn/regex alike.
