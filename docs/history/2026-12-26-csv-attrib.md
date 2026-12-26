# `csv` attribution, `PLIRON_MEMOFF_HOIST`, and `PLIRON_LOADFWD_EXTSRC` (2026-12-26)

`csv` was the last unattributed popular crate on `bench/popular` (exact
callgrind, aarch64-linux-musl, `bench/popular/irdiff.py csv --iters 1 --sub`,
base `70b411b0`): LLVM `521.05M`, pliron `572.22M` (**`1.0982x`, `+51.18M`**).

## 1. Attribution on `70b411b0` (`+51.18M`)

`75.8%` (`+38.79M`) sits in `<csv_core::reader::Reader>::read_record`
(`193.15M -> 231.94M`):

| Genus | Cost in `read_record` | Root cause |
|---|---:|---|
| 1. `memoff_nest` destroys hoisted `base + k` | **`+17.10M`** (`scan_and_copy` `+11.07M`, DFA `b33` `+3.02M`, `b37` `+3.02M`) | `licm` hoisted `v1 + 16`, `v1 + 280`, `v1 + 354` into the preheader; `clifpeep::lcse_facts`'s `memoff_nest` (`clifpeep.rs:13044-13083`) mutated `(base + k) + idx` back to `(base + idx) + k` even on aarch64 (no `[reg, reg, #imm]` addressing mode), turning `ldrb [x_tbl, x_idx]` into `add t, x0, x_idx; ldrb [t, #k]` |
| 2. `uload8.i64` → `load.i8` unforwarded | **`+14.04M`** (`scan_and_copy` `+9.57M`, DFA `b37` `+3.02M`, `b41` `+1.46M`) | `lower.rs` emitted `uload8.i64 notrap v210` (and `v77`), followed by `load.i8 notrap v210` with zero stores between; `loadfwd` forwarded *to* `uloadN` from `av` without recording unforwarded `uloadN`/`sloadN` results under `mty` (`b41` `+1.46M` also sits past a store to `self.line`) |
| 3. `self.line` reload across `output`/`ends` stores | `+3.02M` (`b37`) | `self.line` (`[x0]`) reloaded every DFA trip; `PLIRON_LOADPRE_CARRY=1` left `read_record` unchanged (`+38.79M`) and regressed `Row::deserialize` by `+3.75M` (skipped) |
| 4. Unconditional `ends` address add | `+2.82M` (`b33` back-edge) | `add x17, x5, x3, lsl #3` computed before testing `state >= final_field` |

Outside `read_record` (~`+12.4M` net):
- `csv_core::writer` + `csv::writer`: `+7.61M` (`Writer::field` `+4.31M`: LLVM
  unrolls `should_quote` 8/4-wide and calls out-of-line `memcpy`, ours runs a
  scalar loop + inlined `memcpy`; `write_record` `+1.88M`,
  `terminator`/`quote`/`delimiter` `+1.42M`), offset by `memcpy -6.00M`.
- `Row::deserialize` / `DeRecordWrap` / `ByteRecord::validate` / `read_record`
  inlining split: ~`+13.5M` gross (`main -2.28M`).

### Note on the `csv +0.87M` from `PLIRON_INLINE_LEAN_WARM_DROP`

The `+0.86M` deterministic callgrind delta from `PLIRON_INLINE_LEAN_WARM_DROP`
([`2026-12-26-image-drift.md`](2026-12-26-image-drift.md)) is an
inlining-ordering artifact rather than an intrinsic cost in `read_record`:
exempting `drop_glue` shifted `+1.066M` into
`<csv::reader::Reader<&[u8]>>::read_record` (`22.674M -> 23.740M`) and
`-0.201M` out of `Row::deserialize::__Visitor` (`55.251M -> 55.050M`), leaving
`<csv_core::reader::Reader>::read_record` untouched.

## 2. Fixes landed

1. **`PLIRON_MEMOFF_HOIST`** (`a018618a` opt-in, default-on, `=0` off): adds
   `Target::amode_index_disp()` (`true` on x86-64, `false` on aarch64/wasm32).
   In `clifpeep::lcse_facts_target`, when `!target.amode_index_disp()`,
   `memoff_nest` skips peeling an inner `base + k` whose def block is outside
   the load/store's innermost loop (built lazily via `lcse_la`). x86-64 keeps
   nested `[base + idx + disp]` unchanged. Test: `pliron-clif-opt/tests/memoff_hoist.rs`.
   - `csv` `read_record`: `231.94M -> 221.07M` (**`-10.87M`**; `scan_and_copy`
     `-11.07M`, `b33` `-3.02M`, `b37` `+3.02M` because `v1+280`/`v1+354`
     rematerialized as `add x19, x0, #0x118/0x162` inside `b37` — left as a
     separate note).
   - Also hit `ripgrep` for **`-3.05M`** (`594.16M -> 591.11M`,
     `1.0586x -> 1.0531x`), matching `helium-rg`'s unhoisted-add genus.
2. **`PLIRON_LOADFWD_EXTSRC`** (`f634052f` opt-in, default-on, `=0` off): in
   `loadfwd.rs`, records unforwarded `uloadN`/`sloadN` results under their
   memory width `mty` (`I8`/`I16`/`I32`, LE-safe) in both dataflow and rewrite
   passes, guards `sel_split` and `loadpre`'s `carry` on exact value type,
   forwards `load.<mty>` via `Fwd::Narrow` (`ireduce`), and forwards exact
   same-opcode extending loads via `Fwd::V`. Wider loads (`load.i16`/`i32`/`i64`,
   `uload16`) never match (`loc` key is `mty`, `narrow_src` checks `t2 > bytes`).
   Test: `pliron-clif-opt/tests/loadfwd_extsrc.rs` (positive, signedness,
   exact-op, width-mismatch negative, store-kill).
   - `csv` `read_record`: `221.07M -> 208.48M` (**`-12.57M`**). `scan_and_copy`
     now matches LLVM **10-for-10 instructions** (`ldrb w18, [x1, x11]; ldrb w19, [x18, x16]; cbnz w19; strb w18, [x9, x30]; add; add; cmp; b.lo`).

## 3. Popular-crate verification (aarch64 callgrind, all checksums equal)

| Crate | LLVM | `70b411b0` | `+MEMOFF_HOIST` | `+LOADFWD_EXTSRC` | Total delta |
|---|---:|---:|---:|---:|---:|
| `csv` | `521.05M` | `572.22M` (`1.0982x`) | `561.35M` (`1.0774x`) | **`548.78M` (`1.0532x`)** | **`-23.45M`** |
| `ripgrep` | `561.28M` | `594.16M` (`1.0586x`) | **`591.11M` (`1.0531x`)** | `591.11M` (`1.0531x`) | **`-3.05M`** |
| `zstd` | `291.70M` | `327.74M` (`1.1236x`) | `327.74M` (`1.1236x`) | **`327.45M` (`1.1226x`)** | **`-0.29M`** |
| `image` | `242.02M` | `230.03M` (`0.9504x`) | `230.03M` (`0.9504x`) | **`229.89M` (`0.9499x`)** | **`-0.14M`** |
| `rayon` | `68.66M` | `75.72M` (`1.1028x`) | **`75.63M` (`1.1015x`)** | `75.63M` (`1.1015x`) | **`-0.09M`** |
| `tokio` | `275.05M` | `296.18M` (`1.0768x`) | **`296.13M` (`1.0766x`)** | `296.15M` (`1.0767x`) | **`-0.04M`** |
| `blake3` | `88.59M` | `89.62M` (`1.0116x`) | — | **`89.61M` (`1.0115x`)** | **`-0.01M`** |
| `arrow` | `139.27M` | `151.91M` (`1.0908x`) | `151.90M` (`1.0907x`) | `151.90M` (`1.0907x`) | `0.00M` |
| `httparse` | `100.40M` | `119.62M` (`1.1914x`) | `119.62M` (`1.1914x`) | `119.62M` (`1.1914x`) | `0.00M` |
| `sha2` | `21.73M` | `27.16M` (`1.2496x`) | — | `27.16M` (`1.2496x`) | `0.00M` |

## 4. Round 2 follow-up (re-measured on `08234677`)

Re-measure on `08234677`: LLVM `521.05M`, pliron `548.51M` (**`1.0527x`**,
`+27.46M`; `<csv_core::reader::Reader>::read_record` `193.15M -> 208.48M`,
`+15.34M`).

### Fixes landed default-on

3. **`PLIRON_ELABKEEP_ADDR`** (`adb8a66e` opt-in, default-on on aarch64 via
   `pliron_aarch64_knob`, `=0` off): with `PLIRON_ELABPOP=1`, a loop whose exit
   block precedes a body block in domtree preorder pops its loop stack entry
   early, letting an in-loop `iconst` operand trigger `ELABKEEP`'s
   operand-in-loop veto and sink `v1 + 280` / `v1 + 354` back into `b37`.
   Excluding `iconst` operands for hoisted 64-bit `iadd`/`isub` in call-free
   loops (cloning non-dominating `iconst`s into `e.hoist_block`, copying
   `value_to_best_value[nv]`, and setting `remat_arg = true`) keeps both bases
   in the preheader without `ELABPOP=0`'s `+6.70M` `Row::deserialize`
   regression. Gated to aarch64 by default (x86-64 folds `[base+idx+disp]`).
   Test: `pliron-clif-opt/tests/elabkeep_addr.rs`.
   - `csv`: `548.51M -> 542.86M` (**`-5.65M`**, `1.0419x`; `read_record`
     `208.48M -> 202.86M`).
   - 10/10 popular crates flat or better, equal checksums: `tokio -0.54M`
     (`296.15M -> 295.61M`), `zstd -0.03M` (`327.45M -> 327.42M`), `blake3`
     `-0.02M` (`89.61M -> 89.59M`), `ripgrep +0.03M` (`554.35M -> 554.38M`),
     `arrow +0.01M` (`151.81M -> 151.82M`), `image` `228.56M` (`0.9444x`),
     `httparse` `101.90M` (`1.0149x`), `rayon` `75.63M`, `sha2` `27.39M`
     (`0.00M` each).
4. **`PLIRON_INDUCT_AMODE_STEP`** (opt-in, default-on, `=0` off): in
   `indvars.rs`, `evicts_base` overrode the `amode_scale` skip for
   `ends + nend * 8` even though `nend` is conditionally incremented, so
   `edge_value` fell back to `emit_lin` (`v6 + v863 * 8`) inside the loop on
   both back-edges (`block50`/`block270`) — keeping `v6` live anyway and
   hoisting the address add out of `block41` onto 100% of iterations. Skipping
   the override unless every back-edge steps cleanly (`iv` or `iv + invariant`)
   leaves `str x18, [x5, x3, lsl #3]` in `block41`. Test:
   `pliron-clif-opt/tests/induct_amode_step.rs` (passes `=1`, fails `=0`).
   - `csv`: `542.86M ->` **`539.84M` (`1.0361x`, `-3.02M`**, `read_record`
     `202.86M -> 199.84M`, `+6.70M` vs LLVM `193.15M`).
   - 10/10 popular crates flat or better, equal checksums: `ripgrep +0.01M`
     (`554.38M -> 554.39M`), `tokio -0.01M` (`295.61M -> 295.60M`), all other
     crates `0.00M`.

### Opt-in finding (`PLIRON_LOADFWD_LOADADD=1`, NOT flipped default-on)

In `read_record`'s `lf-escape` trace, all four `noalias` parameters (`v1`
`self`, `v2` `input`, `v4` `output`, `v6` `ends`) were falsely marked escaped
in `loadfwd::isolated_escapes_x`: `v1`/`v4`/`v6` at `iadd(base, dyn_idx)` and
`v2` at the 2-pred BOM-strip block param. `PLIRON_LOADFWD_LOADADD=1` (test:
`pliron-clif-opt/tests/loadfwd_loadadd.rs`, 4/4 on including soundness
negatives covering `kill_inner`, `kill_st`, and `may_write_iso`; fails on
positive when `=0`) keeps load-only dynamic-offset `iadd` roots isolated with
`dyn_owner` invalidation:
- `csv`: `539.84M -> 535.97M` (**`-3.87M`**, `1.0286x`; `read_record`
  `199.84M -> 195.57M`, **`-4.27M`**, only `+2.42M` vs LLVM `193.15M`;
  `Writer::field` `+0.40M` because `loadpre` hoisted `self.state.quoting` into
  `block0` across `self.state.in_field = true`).
- With `PLIRON_LOADPRE_CARRY=1` added on top: `read_record` stayed `195.57M`
  (`0.00M` gain) while `Row::deserialize` regressed `+3.15M` (`54.85M ->
  58.00M`), so `LOADPRE_CARRY` remains skipped.
- Kept opt-in because on the other popular crates `ripgrep` regressed `+1.05M`
  (`554.39M -> 555.43M`, `PikeVM::search_imp`: `pikevm.rs:1298 +2.12M` vs
  `1379 -1.06M`) and `zstd` `+0.53M` (`327.42M -> 327.95M`), `arrow +0.06M`
  (all other 6 crates `0.00M`).

### `Writer::field` re-attribution (callgrind `memcpy` caller counts)

Counting `memcpy` calls and inclusive instructions per caller showed that the
headline `+4.31M` in `<csv_core::writer::Writer>::field` (`16.25M -> 20.56M`)
is mostly offset by our inline `memcpy` pyramid replacing LLVM's out-of-line
`memcpy` calls (`184,695` calls / `3.04M` in LLVM vs `210` calls / `0.27M` in
pliron; the remaining `-3.23M` of total `-6.00M` `memcpy` delta is in
`__libc_malloc_impl` / `deserialize_string`). Real net `Writer::field` gap is
**`+1.54M`** (~7.7 insns/call), not `+4.31M`. `csv-core`'s `needs_quotes` is
already manually 8-wide unrolled in source; LLVM also emits a 4-byte tail loop
and tail-merges `write_optimistic`'s two `copy_from_slice` arms with `csel`.
Not touched (anti-overfit).

### Remaining open items

- `<csv_core::reader::Reader>::read_record` `+6.70M` vs LLVM (`self.line`
  `+3.02M` and `b41` `v77` `+1.46M`, both closed by opt-in
  `PLIRON_LOADFWD_LOADADD=1`).
- `Writer::field` `+1.54M` net, `write_record` `+1.88M`, `deserialize_string`
  `+1.81M`, `drop_glue::<Row>` `+1.27M`, `terminator`/`quote`/`delimiter`
  `+1.42M`, and `Row::deserialize`/`read_record` inlining split.
