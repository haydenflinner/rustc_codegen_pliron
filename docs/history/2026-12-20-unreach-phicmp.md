# 2026-12-20 — `PLIRON_UNREACH_PHICMP`: close wasm `chars_ascii` (+59.2% → −0.6%)

## Root Cause

In `k_chars_ascii` (`s.chars().filter(|c| c.is_ascii()).count()`), `unreach0`
dropped the `NonAsciiCodePoint` assume edges
(`(v191 - 128) <=u 0xffff_ff7f` -> `trap user2` on the multibyte UTF-8 arm)
before `jumpthread` / `egraph` could prove that the merged code point `cp`
was `< 128` on the ASCII arm and `>= 128` on the multibyte arm.

As a result, the merged block (`block25` / `block99`) kept
`v230 = icmp.i32 ule v211, 127` live on every iteration, keeping `cp` and
the entire 2/3/4-byte UTF-8 decode (`load8_s +1/+2/+3`, `band 63`, `ishl`,
`bor`) alive inside the hot loop (`366` WAT lines vs LLVM's `is_ascii` flag
reuse).

## Fix (`pliron-clif-opt/src/unreach.rs`)

Added `PLIRON_UNREACH_PHICMP=1` (default-off; lands before the flip commit):
- `edge_urange`: walks up to 8 single-predecessor blocks to bound an unsigned
  value along an incoming edge, peeling `uextend` and recognizing non-wrapping
  `(w - base) <=u span` (checking `base + span <= umask`) as well as direct
  unsigned/eq/ne compares.
- `path_guards`: collects dominating `Option::Some` / sentinel exclusion
  guards (`brif (valid & 1)`, `brif (p != -1)`, peeling `band/ireduce/select`).
- `thread_phi_cmp`: for an unsigned/eq/ne `icmp cc, v, K` returning `i8` over
  a block param `v`, solves backward across up to 3 joins (bounded `preds <= 8`,
  `visited <= 16`, all predecessors reachable, no `br_table` targets). Ruled-out
  edges receive `0` (don't-care); every live edge must prove `icmp cc, arg, K`
  constant. Replaces the compare with a threaded `i8` flag param (or a constant
  when all live edges agree).
- Runs inside `unreach::run_with` before assume edges are dropped.
- Unit tests in `unreach::tests`:
  - `phicmp_threads_ascii_flag_across_assume_merge`
  - `phicmp_skips_when_multibyte_edge_unbounded`
  - `phicmp_skips_wrapping_sub_range`

## Measurement (`node bench/wasm/run.mjs --perturb=8`, macOS `aarch64`, V8)

| variant | `wasmbench.wasm` | `k_chars_ascii` lines | `chars_ascii` (`--perturb=8`) | 16-kernel geomean |
|---|---:|---:|---|---:|
| LLVM 23.1.8 | 98,561 B | 710 | 1.446 ms | 1.000x |
| pliron base | 112,482 B | 366 | 2.297 ms (**+59.2%** `[+56.0%..+59.5%]`) | 0.960x |
| **`PLIRON_UNREACH_PHICMP=1`** | **111,638 B (−844 B)** | **302 (−64)** | **1.436 ms (−0.6% `[−2.5%..−0.3%]`)** | **0.932x (−2.8%)** |
| `PHICMP=1` + `SGNTEST=0` | 111,552 B (−930 B) | 300 (−66) | 1.436 ms (−0.6% `[−2.4%..−0.4%]`) | 0.934x |

`chars_ascii` inner loop WAT under `PHICMP=1` drops every continuation
`i32.load8_s offset=1/2/3`, `i32.and 63`, `i32.shl`, `i32.or`, and the
redundant `cp <u 128` test: the ASCII arm increments `acc += 1` directly and
the 2/3/4-byte arms only advance `ptr` by `+1/+2/+3`.

Other notable delta: `chars_alpha` upper perturbation tail narrowed
`+54.7% -> +15.2%` (median unchanged at `+7.6%`).

`PLIRON_SGNTEST=0` on wasm saved another `-86 B` (`-101 B` standalone) with
flat runtime (`0.933x -> 0.934x`); tracked as a separate follow-up.

## Flip Verification

- Wasm sysroot gate (`PLIRON_UNREACH_PHICMP=1 harness/gate.py --only wasm`):
  **passed** (`wasm 32.6s`, `87.9s` total).
- `big-vps` `std` corpus replay (5,428 fns, `PLIRON_UNREACH_PHICMP=1 PLIRON_VERIFY=full`):
  **`4798 ok`, `630 inconclusive`, `0 bad`** in `31.53s`
  (smaller 310-fn `rebase-verify` corpus: `265 ok`, `45 inconclusive`, `0 bad`).
- `big-vps` `x86_64` `harness/gate.py` (`PLIRON_UNREACH_PHICMP=1`):
  **passed** (`159/159` jobs in `810.2s`).
- macOS `aarch64` `harness/gate.py` (with `DEFAULT_ON` flip):
  **passed** (`159/159` jobs in `874.3s`).
- Flipped `PLIRON_UNREACH_PHICMP` into `DEFAULT_ON` in `pliron-cfg/src/lib.rs`
  (`PLIRON_UNREACH_PHICMP=0` off switch preserved).
