# 2026-12-17 — toml_roundtrip attribution: parse-side, post-inline plumbing

Callgrind exact instructions on big-vps, `toml_roundtrip` 60 iterations:
pliron `i128-base2` (built 2026-12-15, ~`41e7e033`) 1221.83M vs LLVM
(2026-12-13 binary) 1157.79M → **+64.04M (1.055x)**. Per-phase inclusive
counts (`carb_toml_cgtree.py` under `appbench::bench_toml`):

| phase | LLVM | pliron | delta |
|---|---|---|---|
| `parser::parse_document` | 377.59 | 439.11 | **+61.5M** |
| `de::...::deserialize_any` | 122.64 | 144.18 | +21.5M |
| `ser::to_string` (serialize) | 623.10 | 602.47 | **−20.6M** |
| `drop_glue::<toml::value::Value>` | 33.83 | 35.41 | +1.6M |

The serialize side already *wins*: `write_document` −26M, of which
`core::fmt::write` −45M (fmtfast), offsetting toml_write's own +15.9M
file delta. The remaining gap is ~96% parse + deserialize.

## Parse decomposition

- `parse_keyval` +45.6M inclusive (275.96 vs 230.34, x62940 keyvals).
  - `key::key` +22.6M (79.42 vs 56.86): the dotted-key `separated1_`
    loop +15.2M; inside it a `Map<Span<ws>>…` wrapper layer LLVM
    collapses. `trivia::ws` stays an out-of-line call at ~154k sites
    (self 14.57M vs LLVM's residual 1.83M — its 138-byte body is
    SPECREF-small but still a call, not inlined per-site).
  - `value::{closure#1}`/`cut_err` +~25M (structure differs; the
    winnow `Context`/`Verify`/`Map` frames persist where LLVM folds
    them into `value`'s body).
- `on_keyval` ≈ neutral, but the indexmap bookkeeping under it adds
  ~+25M spread across `IndexMap::entry` +14.0M, `insert_full` +11.3M,
  `push_entry`/`insert_unique`/`get_full` small amounts.
- Deserialize +21.5M: `visit_map`/`next_key_seed`/`next_element` glue.
- `__memcpy_avx_unaligned_erms` self: 117.9 vs 139.7 — we are *−21.8M
  better* on raw memcpy; not the gap.

## Task-lead verdicts (all three falsified for toml)

1. **compare-chain → jump-table in `write_toml_value`.** The byte
   dispatch arrives from MIR lowering as a `brif` *tree* (`uge 34`
   split + `uge 12`/`uge 8` subtrees + two small `br_table`s);
   `brchain` un-tables on x64 to a tree of compares (~5 cmps/byte,
   LLVM: one dense `[8..=34]` table + 3 residual cmps). `eqtree`
   — strict or `PLIRON_EQTREE_WIDE=1` — fires **0/149** on the toml
   corpus and 0/40 on a diverse sample, mid-pipeline: it walks linear
   chains/forwarders, and this is a tree. A fix needs a new
   tree→dense-table coalescing pass; low ROI anyway since serialize
   wins. Kept opt-in.
2. **cmov-eligible selects.** Already cmov'd at the hot sites
   (`escape_codes` flag + `max()` quote trackers in
   `TomlStringBuilder::new`); binary-wide we emit 6967 cmovs vs LLVM's
   3709. Not the gap.
3. **`PLIRON_REMAT` / LICM in scan loops** (2026-12-13 lead #4):
   fixed. `take_till_m_n` now hoists all six range-bound `[env+k]`
   loads into callee-saved regs pre-loop; ~12 insns/byte vs LLVM ~7-11.
   Near-parity.

## What remains — structural

Consistent with the 2026-12-13 verdict: post-inline copy collapse. The
per-combinator-frame costs LLVM's memcpyopt/SROA removes — stream-state
(`Stateful`/`LocatingSlice`/`Checkpoint`) copies and small-struct moves
at combinator boundaries, spread over ~63k keyvals × ~15 frames — not
one pass and not a knob. Largest coherent subtrees if someone picks at
it: `separated1_`/dotted-key loop (+15.2M), `IndexMap::entry`/insert
glue (~+25M), `ws` residual calls. `PLIRON_INLINE_SPECLEAF=3` was
measured (toml −0.45%) but left off for hashbrown/regex cycle
regressions — see 2026-12-14-wave4-specref.md.

`PLIRON_EQTREE_WIDE` (`4e29841c`, opt-in): measured no-op on toml — the
forwarder-separated chain shape it targets does not arise in this
corpus. Byte-identity vs `41e7e033` expected (sweep_head_dead only
touches post-emit heads in the strict path, which also did not fire on
the sampled corpus).
