# 2026-12-19 (Round 7) — `OpSpan` attributes, compact `op_kind`, and wasm panic-string attribution

## Summary

- **Landed `5a544758`** — `pliron: move Operation attributes into flat Context::op_attr_pool (OpSpan)`:
  - Replaced `Operation::attributes: AttributeDict` (`SmallMap<Identifier, AttrInstId, 1>`,
    `48 B` inline, `62,137` heap `Vec` spills on `regex-syntax`) with an 8-byte `OpSpan`
    into `Context::op_attr_pool: RefCell<Vec<(u32, AttrInstId)>>` (`8 B`/entry with
    per-`Context` interned key ids for the ~23 distinct static attribute keys).
  - `attr_set_id` appends in place at the pool tail and updates/removes in place;
    `compact_ir_pools` compacts `op_attr_pool` too. `BasicBlock::attributes` is unchanged.
  - **`pliron-ir-opt` tests**: `163/163` passed (including `attr_intern.rs` and `ircompact.rs`).
  - **`syn`**: `ops` **`165 -> 114 MB` (`-51 MB`, `-30.9%`)**, RSS **`682.6 -> 635.8 MiB`
    (`-46.8 MiB`)**, fp **`596.4 -> 580.6 MiB`**, wall **`2.681 -> 2.507s` (`-6.5%`)**.
  - **`regex-syntax`**: `ops` **`55 -> 35 MB` (`-20 MB`, `-36.4%`)**, RSS **`403.0 -> 387.8 MiB`
    (`-15.2 MiB`)**, fp **`286.9 -> 275.9 MiB`**.
  - **`regex-wasm`**: RSS **`329.6 -> 306.8 MiB` (`-22.8 MiB`, `1.299x -> 1.210x`)**.
  - All 5 `ctime.py` outputs are **100% byte-identical**.
- **Landed `cbf608a2`** — `pliron: compact op_kind dispatch table (32 -> 10 B/slot)`:
  - Replaced `Context::op_kind: Vec<(u64, ConcreteOpInfo)>` (`32 B`/slot) with parallel
    `op_kind_tags: Vec<u64>` + `op_kind_ids: Vec<u16>` (`10 B`/slot) indexing a tiny
    per-`Context` `op_kind_table`.
  - **`syn`**: `op_kind` **`36 -> 4 MB` (`-32 MB`, `-88.9%`)**, fp `580.6 -> 579.0 MiB`.
  - **`regex-syntax`**: `op_kind` **`8 -> 0 MB`** (`<1 MB`/CGU), fp `275.9 -> 273.0 MiB`.
  - Note: 3 `RefCell::borrow()` calls in `Operation::dispatch` moved `syn` wall
    `2.507 -> 2.565s` and `regex-syntax` `1.049 -> 1.068s` (still well under pre-Round-7
    `2.681s` / `1.064s`).
- **Cumulative Round 6+7 `Operation`-arena drop (`93db402c -> cbf608a2`)**:
  - `syn`: `ops` **`199 -> 114 MB` (`-85 MB`, `-42.7%`)**, `op_kind` **`36 -> 4 MB` (`-32 MB`)**
    = **`-117 MB`** summed across 16 CGUs.
  - `regex-syntax`: `ops` **`67 -> 35 MB` (`-32 MB`, `-47.8%`)**, `op_kind` **`8 -> 0 MB`**
    = **`-40 MB`** summed across 16 CGUs.
  - `MEM` rating: **`1.277x (82) -> 1.230x (85)`** (up **`+9 pts`** from Round 1's `76`).

## Stacked `harness/ctime.py --runs 3` (`cbf608a2`, release, macOS)

| input | LLVM (s / MiB / B) | pliron (s / MiB / B) | ratio (CMP / MEM / SIZ) |
|---|---|---|---|
| `kernels` | 0.294 / 148.8 / 29,260 | 0.326 / 192.5 / 37,884 | 1.109 / 1.294 / 1.295 |
| `kernels-wasm` | 0.366 / 129.4 / 26,827 | 0.307 / 163.1 / 32,198 | 0.839 / 1.261 / 1.200 |
| `regex-syntax` | 1.036 / 291.5 / 224,792 | 1.068 / 389.2 / 278,528 | 1.031 / **1.335** / 1.239 |
| `regex-wasm` | 1.802 / 253.5 / 207,914 | 1.470 / 310.5 / 241,663 | 0.816 / **1.225** / 1.162 |
| `syn` | 2.260 / 608.0 / 1,005,456 | 2.565 / 641.9 / 820,984 | 1.135 / **1.056** / 0.817 |
| **geomean** | | | **CMP 0.976 (102) / MEM 1.230 (85) / SIZ 1.128 (91)** |

Including `wasmbench.wasm` (`121,421 / 97,403 = 1.247`): **`SIZ 1.147` (rating `90`)**.
(On `5a544758` alone, `ctime.py` printed `MEM 1.208 / 86` because `syn` LLVM happened to
read `633.5M` vs the usual `590–608M`; normalized to `590M`, `5a544758` was `1.226 / 85`,
matching `cbf608a2`'s `1.230 / 85`.)

## Fresh `ctxmem` Progression (16-CGU sums at stage B)

| container | `regex-syntax` (`93db402c` -> `745ba6f6` -> `5a544758` -> `cbf608a2`) | `syn` (`93db402c` -> `745ba6f6` -> `5a544758` -> `cbf608a2`) |
|---|---|---|
| `ops` | `67 -> 55 -> 35 -> 35 MB` | `199 -> 165 -> 114 -> 114 MB` |
| `use_links` | `14 MB` | `54 MB` |
| `blocks` | `7 MB` | `42 MB` |
| `op_kind` | `8 -> 8 -> 8 -> 0 MB` | `36 -> 36 -> 36 -> 4 MB` |
| `op_links` | `3 MB` | `25 MB` |
| `operands` | `<1 MB/CGU` | `11 MB` |
| `attrs` | (inline 48B + 62k spills) -> `<1 MB/CGU` (182,898 entries) | (inline 48B + spills) -> `<1 MB/CGU` (444,254 entries) |

## Endgame MEM Queue (after `concrete_op`, `OpSpan` attrs, and compact `op_kind`)

1. **`use_links`** (`54 MB` on `syn`, `14 MB` on `regex-syntax`; `1,239,995` entries on `syn`):
   `UseSlot` is `user_op` (`8 B`) + `use_uid` (`8 B`) + `prev`/`next` (`8 B`) = `24 B`,
   taking ~`44 B`/entry at current capacity (~`1.8x` slack). Packing `generation: u32`
   (since low 32 bits of `use_uid` equal the arena index) shrinks `UseSlot` to `20 B`
   (or `16 B` with `u32` `user_op` index).
2. **`blocks`** (`42 MB` on `syn`, `7 MB` on `regex-syntax`; `111,866` entries):
   `BasicBlock` still holds inline `AttributeDict` (`48 B`) — applying the same `OpSpan`
   pattern (or `Option<Box<AttributeDict>>`, since blocks rarely carry attrs) shrinks it.
3. **`ops` remaining** (`114 MB` on `syn`, `35 MB` on `regex-syntax`; `465k` live / `799k`
   high-water slots = 42% dead slots): `5 × OpSpan` (`40 B`, though `regions` is used by
   only 1.4% of ops) + `block_links` (`16 B`) + `loc` (`16 B`) + `self_ptr` (`8–16 B`).
4. **`op_links`** (`25 MB` on `syn`, `3 MB` on `regex-syntax`; `799k` entries):
   `NodeLinks` holds `tag: u64` + `next`/`prev: Option<Ptr<T>>`.
5. **`LTO_IR` residual** (`+5.2M` RSS on `regex-syntax`, `+10.9M` RSS on `syn` above
   `PLIRON_LTO_IR=0` even after `PLIRON_LTO_STREAM`): `encode_body` per-op `Vec`/`String`
   temporaries + `2.5M` retained payload.

## Lever 2: `wasmbench.wasm` `Data` Panic-String Attribution

`wasmbench.wasm`: LLVM `97,403 B` (`Data 8,871 B`), pliron `121,421 B` (`Data 13,734 B`,
`+4,863 B`, `1.548x`).

**It is NOT missing linker string deduplication.** Every shared panic message (`user-provided
comparison function`, `rwlock overflowed read locks`, `Hash table capacity overflow`,
`00010203...`, `0123456789abcdef`, `dlmalloc.rs`, `smallsort.rs`, `no_threads.rs`, `other > 0`,
`noborrow`, `d.mant > 0`, `parts.len() >= 4`, `digits < 40`) appears **`1` vs `1`**.

Instead, the `+4,863 B` gap is:
1. **`+774 B` `-Zbuild-std` path prefix length** (harness artifact: 91 B `/Users/wow/.rustup/...`
   vs 48 B `/rustc/1a2c4797...` × 18 occurrences).
2. **`+4,090 B` from 6 extra `library/*.rs` cold panic paths that LLVM proves unreachable and
   elides** (unique `library/*.rs` paths: LLVM `11` vs pliron `17`):
   - `library/core/src/ptr/mut_ptr.rs` (`align_offset: align is not a power-of-two`: `0` vs `1`)
   - `edelta >= 0` in `flt2dec` (`0` vs `1`)
   - `library/core/src/str/mod.rs` (`out of bounds for string`: `0` vs `2`, `not a char boundary`:
     `0` vs `2` — pulled in by `slice_error_fail_rt`, `1,700 B` `only_pliron` in `Code`)
   - `library/core/src/escape.rs` (`escape_debug_ext`, `1,172 B` `only_pliron` in `Code`)
   - `library/core/src/fmt/mod.rs` & `library/core/src/fmt/num.rs` (`Range<u32>::fmt`, `1,429 B`
     `only_pliron` in `Code`)
   - `library/core/src/slice/sort/unstable/quicksort.rs`

Note: `slice_error_fail_rt` + `escape_debug_ext` + `Range<u32>::fmt` (`4,301 B` of `Code`) plus
their `Data` panic strings (`~3,500 B`) represent **~`7.8 KB` total** driven by un-elided `&str`
slice/char-boundary panic checks (and `out of bounds for string` / `not a char boundary` appear
twice each on pliron vs `0` on LLVM).

## Verification

- `cargo test -p pliron-ir-opt --tests`: `163 passed; 0 failed` (`5a544758`, incl. `attr_intern.rs`, `ircompact.rs`).
- `PLIRON_PROFILE=release python3 harness/gate.py --only wasm`: passed (`23.9s`, all 6 sysroot legs, `cbf608a2`).
- `PLIRON_PROFILE=release python3 harness/gate.py`: passed **159/159 jobs in 760.3s (`cbf608a2`)**.
