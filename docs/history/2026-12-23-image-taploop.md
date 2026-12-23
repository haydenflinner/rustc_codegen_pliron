# 2026-12-23: image's tap loop versioned (opt-in), tokio's guard-drop predicate

After httparse went under 1.2x (`2026-12-23-httparse-exitmerge.md`), image
(exact **1.5218x**) is the largest runtime gap. 82% of what is left is
`horizontal_sample::<Rgba<u8>, u8>`, the tap loop of the resize filter:

```rust
for (i, w) in ws.iter().enumerate() {
    let p = image.get_pixel(left + i as u32, y);   // x < width, slice i..i+4, i+4 <= len
    t.0 += p[0] * w; ..
}
```

LLVM bounds the trip once and runs a check-free loop (16 taps a pass with
`ld4`). We kept three checks per tap, and the loop was not a counted loop
for `bcheck` at all.

## 1. `PLIRON_NFOLD_EARLY` (step `nfold0`, ahead of `selknown`)

The first jumpthread if-converts `Enumerate<slice::Iter>::next`'s `Option`
join: the loop then tests `select(p == end, 0, select(p == end, 0, p)) == 0`,
and passes cursor and counter through `select`s. `nfold0`:

- `jumpthread::fold_same_cond_selects`: `select c, a, (select c, b, d)` is
  `select c, a, d`, so the niche fold sees the plain cursor;
- the niche fold (`niche::run`), which reads the test as `p == end`;
- `jumpthread::split_rejoin_tests`: a join of `brif c`'s two arms that
  re-tests `c` is copied into each arm (pure, at most 16 instructions; a
  value read past it must sit under one successor). The header then ends
  in the exit test and the back edge passes `p + 4`, `i + 1`;
- a dead-instruction sweep and `fusechains`.

A full jumpthread round in place of the split cost png's filter loops their
vectorization (`loopvec` runs later): image +75M instructions.

## 2. `PLIRON_BCHECK_NARROW`: checks through narrow index arithmetic

The pixel index is `(y * w + (left + i as u32) as u64) * 4`: `ireduce`, an
i32 add, `uextend`. `affine` now reads through `ishl` by a constant,
`ireduce` and `uextend`. The soundness argument:

- add, sub, mul, shl and `ireduce` are congruent mod 2^n, so a check
  proven in range on the wide (i128, or i64 for an i32 iv) value sees the
  machine value too;
- `uextend` is not congruent. Each one read is a synthetic check of its
  own in the same group: the operand's wide value must be at most `2^n - 1`.
  A group is dropped whole if any of its checks cannot be emitted;
- the slice range's overflow test `4 idx u> 4 idx + 4` is a check against
  the constant `u64::MAX - 4`.

In the fast copy `widen_ext` then rewrites `uextend.i64(iadd.i32(a,
ireduce(q)))` (with `q` the counter) as `uextend(a) + q`: the tap loop was
11 instructions a tap (`add w; mov w, w; madd`), now 9 with no `madd`.
`ptr_counted` also follows uniform block parameters, and `shl_arg` reads
`imul n, 2^k`.

## Measurements

| side | image macOS instr | image exact | `horizontal_sample` exact |
|---|---:|---:|---:|
| default | 1.5919x | 1.5218x | ~105.0M |
| `NFOLD_EARLY` + `NARROW` | 1.5198x | **1.5106x** | 101.6M |
| + `PLIRON_BCHECK_MAX_BODY=80` | 1.5109x | | |
| + `PLIRON_BCHECK_TIGHT_REGION=1` | 1.4964x | | |
| + both | 1.4857x | 1.4850x (before `widen_ext`) | 98.0M |

macOS gains are larger than callgrind's (the Mach-O build inlines
differently); the exact number is the one that counts.

Elsewhere, with both knobs:

- held-out exact: blind-sig **+0.192%**, regex -0.055%, html -0.080%, the
  other five within 30 instructions. blind-sig is
  `num_bigint_dig::algorithms::mac::long` (+79k, +12.7%): `for (i, xi) in
  x.iter().enumerate() { mac_digit(&mut acc[i..], y, *xi) }` becomes a
  counted loop under `nfold0`, and `bcheck` versions it. `long` only sees
  operands below the Karatsuba threshold: the guard costs more per call
  than the one `acc[i..]` check it removes per trip.
- popular crates: arrow exact unchanged; csv, sha2, blake3 byte-identical;
  rayon (two drop functions trade 16 bytes), httparse (same sizes), tokio
  (same sizes) layout only; zstd one function +256 B.
- std corpus: `NARROW` alone changes no function; `NFOLD_EARLY` 26, +927
  instructions of 297k (`proc_macro::quote` +692, bignum `mul_digits`
  +194: newly versioned loops). `clif-check report --check` under
  `PLIRON_VERIFY=full`: std and every 4th clcg function clean.

So both stay **opt-in**: -0.74% on image's exact count does not pay for
blind-sig's +0.19%. What would make it a default: a trip-count
profitability test in `bcheck` for loops `nfold0` made counted (the outer
loop of `long` runs a handful of trips per call), and then the real prize,
vectorizing the taps (LLVM's `ld4` loop); `TIGHT_REGION` (lz4 costs on
x86-64, `2026-12-21-tight-region-eval-and-serde-json-siz.md`) and
`MAX_BODY=80` (size) are worth another 1.6% on image.

Tests: `pliron-clif-opt/tests/nfold0.rs` (both rewrites, interpreter-checked,
and the refusals), `pliron-clif-opt/tests/bcheck_narrow.rs` (the tap loop
versions through `ireduce`/`uextend`; without the width check the guard
carries the `<= 0xffff_ffff` bound: a mutant that drops it fails the test,
random trials cannot reach the wrap), stanza `tapsample` (taps past the
row, a one-pixel-short buffer, `left` near `u32::MAX`, under `catch_unwind`:
output equals stock; on aarch64 `row` has both loop copies).

## 3. fdeflate (attribution only)

`fdeflate::decompress::Decompressor::read_compressed` (+20.2M against 0)
is LLVM inlining it into its caller: comparing the inclusive count of the
pair, the gap is about 1M. Nothing to do there.

## 4. tokio's guard drops: "the site knows the variant" is not `ref_consts`

`2026-12-23-paeth-ehcatch.md` §3 proposed giving `PLIRON_INLINE_CAPSAVE`'s
savings back only where `inline_cost::ref_consts` folds the drop glue's
guard. Tried as `CAPSAVE=2` (the give-back where `spec_cost_ref` with the
site's ref constants drops a call of the callee): tokio unchanged
(1.2288x -> 1.2305x macOS), csv unchanged. The trace shows why: of the
sites `CAPSAVE=1` takes, `ref_consts` finds constants at 6. tokio's
`Option<Waker>` lives in a struct field behind a pointer, and the `None`
that `take` leaves there is a store through that pointer, not into a local
slot, which is all `ref_consts` tracks. The predicate needs a field-level
"stored just before" walk (store to `p + k`, no intervening write or call
that may alias, then the drop glue's load of `p + k`). Not done; reverted.

## Review these

- macOS `ab.py` whole-process instruction counts moved 0.3..0.8% between
  invocations of the same binaries today (compression 56.19M, then
  55.75M); the html "+1.1%" under `NFOLD_EARLY` was -0.08% exact. Trust
  callgrind for sub-percent held-out deltas.
