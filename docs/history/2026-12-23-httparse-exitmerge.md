# 2026-12-23: httparse below 1.2x (exit merges, byte tests, NEON `not`)

httparse was the largest live runtime gap after image: exact (callgrind,
aarch64-linux-musl) **1.4187x** LLVM, 94% of it in
`parse_headers_iter_uninit`. Three changes take it to **1.1865x**.

| knobs | httparse exact | delta |
|---|---:|---:|
| (default, `fc1bb677`) | 1.4187x | |
| `PLIRON_UNROLL_EXITMERGE` | 1.2510x | -16.84M |
| + `PLIRON_TSTMASK` | 1.2195x | -3.16M |
| + `PLIRON_VNOT` | 1.1865x | -3.32M |

## 1. `PLIRON_UNROLL_EXITMERGE`: SSA repair at an exit merge

`offsetnz` in `simd/neon.rs` is `if low != 0 { clz(low) } else if high !=
0 { 8 + clz(high) } else { 16 }`, `clz` a `to_ne_bytes().iter().copied()
.enumerate()` scan that returns at the first non-zero byte. Since
`PLIRON_UNROLL_EXITS=8` three of the four inlined copies unroll fully,
keeping each data exit. The fourth, `clz(high)` in the vectored loops,
refused with `close_exits: v132 used in block93 under no kept exit`:

- `block95` is the kept exit (byte found), `block92` the scanned-all-eight
  exit;
- both jump to `block93` (`8 + clz(high)`), which hands the copied
  iterator's last byte (`v132`, a header parameter of the scan, dead state
  carried by the iterator's `Option<u8>`) on into the outer loop's
  parameters.

No kept exit dominates `block93`, so `close_exits` refused the whole
unroll. The rule now (`unroll::exit_merge`): for a use that a kept exit
reaches but none dominates, find `b` or a dominator of it (up to 16 steps)
outside the loop whose every predecessor lies under one kept exit or under
the header where no kept exit reaches (the last trip's way out). The merge
takes the value as a parameter: an edge under kept exit `k` passes `k`'s
parameter (made if no use asked for it), any other edge passes `v`, which
`run_round` then rewrites to the last trip's value like every use past the
loop. Sound by dominance: a path to the use that skipped the merge after
its last loop exit would give a path from the entry to the use without the
merge (entry to the header avoids the merge, which the header dominates).

The std and clcg corpora: 0 functions change. Of the ten popular crates
and eight held-out programs, only httparse's code changes. Test
`pliron-clif-opt/tests/unroll_exitmerge.rs` (fails without the knob: the
loop stays), stanza `unrollexit` (`scan16`: the shape through an outer
loop, which rustc's own unroller does not take first; `merge_carried` did
not reach the CLIF pipeline as a loop).

## 2. `PLIRON_TSTMASK`: byte tests of a shifted word

The unrolled scan tests `(x >> 8k) as u8 == 0`: `lsr x, #8k; tst w, #0xff`
where LLVM has `tst x, #(0xff << 8k)`. Egraph rule (`opts/pliron.isle`):
`icmp eq|ne (ireduce.N (ushr x, k)), 0` is `icmp eq|ne (band x, mask << k),
0` when the shift and the truncation have no other use (first version
without that: std corpus +257 instructions, a shared shift stayed next to
the new `and`), `x` is `i32`/`i64` and, on x86-64, the mask fits a
sign-extended 32-bit immediate. aarch64 then emits `and; cbnz` (two
instructions, LLVM's `tst; b.ne` is two too).

std corpus machine code: instructions equal, weighted +133 of 4.94M
(register shuffles). Exact counts: held-out html -0.046%, blind-sig
-0.03%, compression, regex and json within 450 instructions; rayon, arrow,
zstd, image, sha2 and ripgrep equal to the instruction although their code
changes. Test `pliron-clif-opt/tests/tstmask.rs`.

## 3. `PLIRON_VNOT`: the header-value predicate

`match_header_value_char_16_neon` is `vmvnq(vbicq(vorrq(vcleq(' ', x),
vceqq(x, '\t')), vceqq(x, 0x7f)))`. Our lowering of `vmvnq` and `vbicq` is
an `eor` with an all-ones vector on both sides of an `and`: seven vector
ops, LLVM five. Two egraph rules: a vector `x ^ all-ones` is `bnot x`, and
`bnot (band a b)` is `bor (bnot a) (bnot b)`; with upstream's `bnot (bnot
a) = a` the predicate extracts as `del | ~r`, which aarch64 lowers as one
`orn` (`cmeq; cmhs; cmeq; orr; orn`). The corpora do not change (no
vectors). Test `pliron-clif-opt/tests/vnot.rs` (also checks the `orn`).

## What is left in httparse (+18.7M)

- `HEADER_VALUE_MAP[b]` (lib.rs:97, +5.3M) and `TOKEN_MAP` (lib.rs:86,
  +1.0M): the per-byte table walks after the vector loops.
- The `iter.rs` cursor lines (+7M together): `Bytes::advance`/`slice`
  pointer bookkeeping around each `next!`.
- The exit sequences out of `clz`: each found byte is `mov #k; b; sub;
  add; sub; add`, LLVM's `mov #k; add; sub; add`, and the eighth byte's
  exit merges with the exhausted path through three `csel`s.

## Review these

- `PLIRON_UNROLL_EXITMERGE` and `PLIRON_TSTMASK` flipped without an x86-64
  run (TSTMASK refuses masks x86-64 cannot encode as an immediate).
