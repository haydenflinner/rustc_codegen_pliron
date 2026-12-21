# SROA audit: `exec_byte` 6-byte `EmptyFlags` and `append_text` `sturb`/`ldur` (2026-12-20)

Follow-up to [`2026-12-20-ins-wall-paradox-attribution.md`](2026-12-20-ins-wall-paradox-attribution.md) §8.1 (`regex::dfa::Fsm::exec_byte`'s `sturb`/`sturh`/`ldur` stack copy) and the `sturb w0, [sp]; ldur x23, [sp]` sequence in `pulldown_cmark::parse::Tree<Item>::append_text`.

## Root causes (two distinct shapes, both SROA policy/size-class cracks)

### 1. `regex::dfa::Fsm::exec_byte` — 6-byte `EmptyFlags` + `i48` container mismatch

Two pairs of allocas live in `exec_byte`:
- `v5785` (`6 B`) and `v5780` (`6 B`): `EmptyFlags`, written as 6 bytes and copied out via `llvm.memcpy(..., 6)`. Refused by **`fragcopy`** (default `PLIRON_SROA_FRAGCOPY_OUT=64` skips `< 64 B`).
- `v6118` (`8 B`) and `v5934` (`8 B`): the ABI arg-pack slot for `follow_epsilons`, read via `llvm.load [align : 8] : builtin.integer i48`.
  - Under default (`FRAGCOPY_OUT=64`): `memcpy(v5934, v5780, 6)` + `load i48` (`size_align = 8`) fails with **`copy/set cuts a typed slice`**.
  - Under `PLIRON_SROA_FRAGCOPY_OUT=1`: `v5785` and `v5780` **already split cleanly** (`unwritten []`, dropping `sturb`/`sturh`/`ldurb`/`ldurh` from `19 -> 12`), emitting 6 × `store i8` directly into `v6118`/`v5934`. Those 8-byte slots then fail with **`typed accesses overlap`** because `size_align(ctx, i48).0 == 8` (`pliron-ir-opt/src/types.rs:110`, rounded up via `next_power_of_two()`) while `int_bytes(ctx, i48) == Some(6)` (`pliron-ir-opt/src/sroa.rs:1006`).

Added default-off `PLIRON_SROA_SUBINT_NPOT=1` (via `subint_fits` in `pliron-ir-opt/src/sroa.rs`, unit-tested by `subint_npot_i48_bounds`, and using `int_bytes` width for the subint RMW mask at `sroa.rs:2239`).
- In `exec_byte`, `FRAGCOPY_OUT=1,PLIRON_SROA_SUBINT_NPOT=1` eliminates **all 19** `sturb`/`sturh`/`ldurb`/`ldurh` (`19 -> 0`), cuts `[sp` refs from `67 -> 53`, shrinks `exec_byte` from `593 -> 584` instructions, and packs `EmptyFlags` straight into `x22`/`x24` with 4 register ops (`lsl #24`, `orr lsl #8`, `orr lsl #32`, `orr lsl #40`), hoisting `mov x3, x22` out of the `follow_epsilons` loop.
- Output matches `pliron` identically on `regex`.

### 2. `pulldown_cmark::parse::Tree<Item>::append_text` — NOT a 6-byte local

`append_text` has no 6-byte local; it has two larger locals:
- `v4271` (`32 B` `Item`): refused by **`fragcopy (unwritten pieces)`** because `Item::Text` writes only byte `0` (tag `1`) and bytes `[16..32)` (`start`, `end`), leaving `unwritten [(1, 8), (9, 4), (13, 2), (15, 1)]` (`15 B >= word = 8`).
- `v11140` (`48 B` `Node<Item>`): refused by **`movewhole`** (`6 pieces, 2 direct, 2 touched, cw 1, cap 12 -> whole`).
- Default emits `mov w0, #1; sturb w0, [sp]; ldur x23, [sp]` (1-byte store -> 8-byte load STLF stall).
- `PLIRON_SROA_MOVEWHOLE=0` eliminates the stack slot completely (`sub sp, #0x50 -> #0x20`, `mov w1, #1; fmov h0, w1; stur q0, [x2]`) and drops `pulldown-cmark` by `-0.36M` ins (`68.25 -> 67.89M`).
- `PLIRON_SROA_FRAGCOPY=0` also removes `sturb w0, [sp]; ldur x23, [sp]` (emitting direct `sturb`/`sturh` into `[x2]`), flat on ins (`68.24M`).

## Evaluation (`ab.py --rounds 10`, macOS ARM64)

### Initial targeted A/B (ratios vs `llvm`)

| Program | Side | ms | `×` | instr M | `×` | cycles M | `×` | ipc |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `regex` | `llvm` | `2.872` | `1.000` | `62.81` | `1.000` | `16.45` | `1.000` | `3.82` |
| `regex` | `pliron` | `2.825` | `0.984` | `62.38` | `0.993` | `16.69` | `1.015` | `3.74` |
| `regex` | `FRAGCOPY=0` | `2.856` | `0.994` | `62.43` | `0.994` | `16.77` | `1.019` | `3.72` |
| `regex` | `FRAGCOPY_OUT=1` | `2.841` | `0.989` | `62.39` | `0.993` | `16.63` | `1.011` | `3.75` |
| `regex` | `FRAGCOPY_OUT=6` | `2.887` | `1.005` | `62.35` | `0.993` | `17.04` | `1.036` | `3.66` |
| `pulldown-cmark` | `llvm` | `3.838` | `1.000` | `67.48` | `1.000` | `21.85` | `1.000` | `3.09` |
| `pulldown-cmark` | `pliron` | `3.900` | `1.016` | `68.25` | `1.011` | `21.87` | `1.001` | `3.12` |
| `pulldown-cmark` | `FRAGCOPY=0` | `3.881` | `1.011` | `68.24` | `1.011` | `22.61` | `1.035` | `3.02` |
| `pulldown-cmark` | `FRAGCOPY_OUT=1` | `3.859` | `1.006` | `68.00` | `1.008` | `22.69` | `1.039` | `3.00` |
| `pulldown-cmark` | `MOVEWHOLE=0` | `3.920` | `1.021` | `67.89` | `1.006` | `21.86` | `1.000` | `3.11` |

### `heldout` 8/8 for `PLIRON_SROA_SUBINT_NPOT=1` (ratios vs `pliron`)

| Program | `npot_only` ms / ins / cyc | `npot_fco1` (`FRAGCOPY_OUT=1` + `NPOT=1`) ms / ins / cyc |
|---|---|---|
| `pulldown-cmark` | `1.020` / `1.000` (`68.10M`) / `1.002` | `1.004` / `1.004` (`68.36M`) / `0.995` |
| `regex` | `1.006` / `1.000` (`62.55M`) / `0.993` | `0.969` / `1.006` (`62.96M`) / `0.990` |
| `rust-compression` | `1.017` / `1.004` (`56.52M`) / `1.004` | `0.962` / `1.001` (`56.38M`) / `0.998` |
| `rust-html-rewriter` | `0.987` / `1.009` (`111.18M`) / `0.965` | `1.057` / `1.021` (`112.46M`) / `0.979` |
| `rust-json` | `1.203` / `0.995` (`72.80M`) / `1.008` | `0.807` / `0.997` (`72.92M`) / `0.954` |
| `rust-protobuf` | `0.871` / `0.994` (`103.96M`) / `0.928` | `0.875` / `1.001` (`104.73M`) / `0.938` |
| `blind-sig` | `0.999` / `1.001` (`47.04M`) / `0.974` | `1.007` / `1.001` (`47.02M`) / `0.968` |
| `blake3-scalar` | `1.013` / `1.000` (`64.48M`) / `1.020` | `1.019` / `1.000` (`64.48M`) / `0.997` |

## Verdict

Keep `PLIRON_SROA_SUBINT_NPOT=0` (default-off) and `PLIRON_SROA_FRAGCOPY_OUT=64`:
- While `SUBINT_NPOT=1` + `FRAGCOPY_OUT=1` cleanly fixes `exec_byte` (`sturb`/`sturh`/`ldur` `19 -> 0`, `[sp` `67 -> 53`, `593 -> 584` static insns, `regex` cycles `0.990x`), the wider RMW rewrite adds retired instructions on `rust-html-rewriter` (`+1.01M` `npot_only`, `+2.29M` `npot_fco1`), `regex` (`+0.40M` `npot_fco1`), and `pulldown-cmark` (`+0.27M` `npot_fco1`).
- Note: `ab.py --prof` on `regex` showed `+328` self ticks in `exec_byte` and `+267` in `follow_epsilons` in one noisy sample, while the 10-round sweep showed `regex` cycles `0.990x` and IPC `3.39 -> 3.45` — the instruction-count regression (`+0.6%` `regex`, `+2.1%` `rust-html-rewriter`) is the clear blocker against flipping default-on.
