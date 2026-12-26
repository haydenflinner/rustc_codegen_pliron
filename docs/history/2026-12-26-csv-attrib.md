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

## 4. Remaining open items (documented only)

- `read_record` DFA `b37`: `v1+280`/`v1+354` rematerialized as `add x20, x0, #0x118/0x162` (`+3.02M` net vs pre-`MEMOFF_HOIST`, `+6.03M` vs LLVM), `self.line` reload (`+3.02M`), `v77` reload after `self.line` store in `b41` (`+1.46M`), unconditional `ends` address add (`+2.82M`).
- `csv_core::writer::Writer::field` (`+4.31M`): LLVM unrolls `should_quote` 8/4-wide and calls out-of-line `memcpy`.
- `Row::deserialize` / `read_record` inlining split.
