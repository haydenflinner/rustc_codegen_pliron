# 2026-12-20: `pulldown-cmark` inliner cost-inflation attribution (`in6k` `-4.72M` ins / `0.945x` wall)

Task: `task_d6d727c0250d` (attribution only; no compiler code changes).
Backend: `00eb82f3` (macOS `aarch64-apple-darwin`, release dylib,
`SIGHTGLASS_BENCHMARKS=/Users/wow/code/purerust/are-we-fast-yet/sightglass/benchmarks`).

## 1. Headline verdict

1. **Plot twist: the `-4.5M` to `-5.7M` instruction drop in `pulldown-cmark`
   did NOT come from `FirstPass::parse_line::{closure#0}`.**
   In `ab.py --prof`, `parse_line::{closure#0}` stayed out-of-line (even at
   `PLIRON_INLINE=10000, PLIRON_INLINE_GROWTH=8000`, growing `1,716 -> 4,214`
   ARM64 insns) and got slightly slower (`1,095 -> 1,150` inclusive samples).
2. **`PLIRON_INLINE` (threshold), not `PLIRON_INLINE_GROWTH`, drove 100% of
   the win:**
   - `PLIRON_INLINE_GROWTH=8000` alone: `3.846 ms (1.015x)`, `67.93M` ins
     (`1.005x`), `21.47M` cyc (`0.988x`) — flat/worse.
   - `PLIRON_INLINE=6000` alone: **`3.578 ms (0.945x)`**, **`63.51M` ins
     (`0.940x`, `-4.72M`)**, **`20.81M` cyc (`0.958x`)**.
   - `PLIRON_INLINE=10000, PLIRON_INLINE_GROWTH=8000`: **`3.474 ms (0.917x)`**,
     **`62.49M` ins (`0.924x`, `-5.74M`)**, **`20.47M` cyc (`0.942x`)**.
   - **Code-size trade-off**: raw cap-cranking bloats `__TEXT` from
     `507,904 -> 589,824 B` (`+81,920 B`, `+16.1%`, `1.333x` LLVM `442,368 B`)
     at `in6k_only` (`573,440 B` at `in10k_gr8k`).
3. **Why the cost model rejected 8 genuinely profitable callees: a 3-layer
   cost inflation** (not just cold/panic branches, hypothesis `(a)` alone):
   - **Layer 1 (zero-cost IR scaffolding billed at `+1` per op in `callee_info`,
     `pliron-ir-opt/src/inline.rs:565-610`)**: `llvm.br` (`35%` of
     `scan_nextline`!), `llvm.lifetime.{start,end}`, and `llvm.alloca`.
   - **Layer 2 (pre-`sroa`/`srcfwd2` measurement)**: `inline` scores bodies
     before `srcfwd2`, lowering, and CLIF passes shrink them by **46%–86%**
     (`append_text` drops `479 -> 193` in `srcfwd2` -> `92` ARM64 insns, LLVM
     `34`).
   - **Layer 3 (`CALL_OP_W = 20` charged per *panic/cold* call in default
     `WARMCALLS=3`)**: `handle_emphasis` pays `+1,060` phantom panic-call
     cost (`57` total vs `4` warm); `scan_link_label_rest` pays `+400` (`28`
     total vs `8` warm), missing `t=1,380` by only `96`!
   - **Hypothesis `(a)` verdict (cold/panic elimination)**: real but **smaller**
     than Layers 1–3 (`panic_blk_ops` is `1%–11%` of IR ops, whereas `br +
     lifetime + alloca + pre-srcfwd2 scaffolding` is `46%–86%`).
   - Because all three layers interact across `callee_info` and `cost`, this is
     a principled cost-calibration / audit project, not a narrow single-line
     discount patch.

## 2. Cap-split benchmark (`ab.py pulldown-cmark`, 10 rounds)

| side | ms | `×` LLVM | min ms | instr M | `×` LLVM | cycles M | `×` LLVM | IPC | `__TEXT` (B) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `llvm` | `3.788` | `1.000` | `3.639` | `67.59` | `1.000` | `21.73` | `1.000` | `3.11` | `442,368` |
| `pliron` (default) | `3.741` | `0.988` | `3.597` | `68.23` | `1.009` | `21.69` | `0.998` | `3.14` | `507,904` |
| `gr8k_only` (`GROWTH=8000`) | `3.846` | `1.015` | `3.592` | `67.93` | `1.005` | `21.47` | `0.988` | `3.16` | — |
| **`in6k_only` (`INLINE=6000`)** | **`3.578`** | **`0.945`** | `3.440` | **`63.51`** | **`0.940`** | **`20.81`** | **`0.958`** | `3.05` | `589,824` |
| `in6k_gr8k` (`6000 / 8000`) | `3.580` | `0.945` | `3.370` | `63.72` | `0.943` | `21.26` | `0.979` | `3.00` | — |
| **`in10k_gr8k` (`10000 / 8000`)** | **`3.474`** | **`0.917`** | `3.334` | **`62.49`** | **`0.924`** | **`20.47`** | **`0.942`** | `3.05` | `573,440` |

Note: `PLIRON_INLINE_WARMCALLS` sweep (10 rounds): `=1` `68.36M (1.010x)`,
`=2` `69.19M (1.022x, 1.084x wall)`, `=3` (default) `68.28M (1.009x)`. `=2`
still left all 8 callees out-of-line (e.g. `escape_html_scalar` `551 + 3*20 =
611 > 320`, `append_text` `455 + 1*20 = 475 > 320`).

## 3. Profile attribution (`ab.py --prof`, `pliron` vs `in6k_gr8k`, 5 rounds)

Sample deltas (`0.01%` of `pliron`'s cycles; `7,239` vs `6,964` samples):

- **Self drops (callees absorbed)**:
  - `escape_html_scalar`: `2,308 -> 51` (`-2,258`, moved into `HtmlWriter::run` `+2,258`)
  - `Vec<u8>::reserve`: `416 -> 0` (`-416`)
  - `Tree<Item>::append_text`: `414 -> 0` (`-414`)
  - `scanners::scan_nextline`: `203 -> 0` (`-203`)
  - `Parser::handle_emphasis`: `170 -> 0` (`-170`)
  - `scan_paragraph_interrupt`: `112 -> 0` (`-112`)
  - `linklabel::scan_link_label_rest`: `115 -> 4` (`-110`)
  - `FirstPass::append_code_text`: `88 -> 0` (`-88`)
- **Inclusive check**: `Parser::new_ext` `6 -> 4,344` (parse phase folded into
  `new_ext`); `FirstPass::parse_line` `2,010 -> 2,074` (`+64`);
  `FirstPass::parse_line::{closure#0}` `1,095 -> 1,150` (`+55`).

## 4. Exact cost inflation vs post-`srcfwd2` & ARM64 reality

| Function | `inline.rs` `n` | `calls` / `warm` | `cost` (`n + 20*calls`) | `t` | `phantom call_w` | `srcfwd2` IR | `ab-pliron` ARM64 | `llvm` ARM64 | `%` gone by asm |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `append_text` | `467` | `7 / 1` | `607` | `320` | `+120` | `193` (`-60%`) | `92` | `34` | **`-80.8%`** |
| `scan_nextline` | `923` | `5 / 1` | `1,023` | `320` | `+80` | `790` (`-33%`) | `172` | *(inlined)* | **`-85.5%`** |
| `escape_html_scalar` | `577` | `15 / 3` | `877` | `320` | `+240` | `487` (`-22%`) | `337` | `149` | **`-45.9%`** |
| `handle_emphasis` | `2,058` | `57 / 4` | `3,198` | `320` | **`+1,060`** | — | `1,024` | *(inlined)* | `-50.2%` |
| `scan_paragraph_interrupt` | `440` | `15 / 7` | `740` | `320` | `+160` | — | `126` | `100` | `-71.4%` |
| `scan_link_label_rest` | `916` | `28 / 8` | `1,476` | `1,380` | **`+400`** | — | `398` | `273` | `-56.5%` |
| `append_code_text` | `289` | `14 / 6` | `569` | `320` | `+160` | — | `142` | `118` | `-50.9%` |
| `Vec<u8>::reserve` | `808` | `15 / 14` | `1,108` | `320` | `+20` | — | *(inlined in `in6k`)* | *(inlined)* | — |
| `parse_line::{closure#0}` | `5,265` | `130 / 56` | `7,865` | `720` | **`+1,480`** | `4,598` (`-23%`) | `1,716` | *(inlined)* | **`-71.1%`** |

Note: `append_text` drops `479 -> 451` through `sroa` and then **`451 -> 193`
(`-57%`) in a single `srcfwd2` pass**.

### `PLIRON_DUMPFN` IR op composition (`inline` stage)

| Function | total ops | `llvm.br` | `lifetime` | `alloca` | `panic_blk_ops` | `gep / load / store` |
|---|---:|---:|---:|---:|---:|---|
| `append_text` | `479` | `54` | `18` | — | `44` (9%) | `87 / 80 / 38` |
| `scan_nextline` | `1,187` | **`323`** (27%) | `34` | `36` | `8` (1%) | `82 / 93 / 82` |
| `escape_html_scalar` | `623` | `103` (17%) | `37` | `26` | `64` (10%) | `56 / 84 / 53` |
| `parse_line::{closure#0}` | `5,943` | `902` (15%) | `391` | `287` | `636` (11%) | `863 / 918 / 728` |

### Post-inline ARM64 survival (`ab-pliron` -> `ab-in6k_only`)

| Caller | before | after | Δ | standalone callee(s) | survival |
|---|---:|---:|---:|---|---|
| `handle_inline` | `12` | `1,016` | `+1,004` | `handle_emphasis` (`1,024`, ×1) | `98.0%` |
| `scan_link_label` | `116` | `1,197` | `+1,081` | `scan_link_label_rest` (`398`, ×4 = `1,592`) | `67.9%` |
| `parse_fenced_code_block` | `544` | `1,416` | `+872` | `scan_nextline` (`172`) + `append_code_text` (`142`) ×2 | — |
| `parse_paragraph` | `730` | `2,087` | `+1,357` | `scan_paragraph_interrupt` (`126`, ×4) + helpers | — |

High post-inline survival confirms the win is real (**call/boundary elimination
and downstream optimization**, plus removing `escape_html_scalar` ->
`Vec<u8>::reserve` and `append_text` call overhead) — **not** giant dead-branch
evaporation inside the callee once pasted. The discrepancy is in **how
`callee_info` scores the callee's IR before `srcfwd2`/lowering/CLIF**.

## 5. Recommended follow-up (invariants-audit / cost-calibration track)

1. Discount zero-cost IR scaffolding in `callee_info` (`llvm.br`,
   `llvm.lifetime.{start,end}`, `llvm.alloca`) — test each independently
   against `ctime-v3` `__TEXT` size, `appbench-ext`, and `heldout` 8/8.
2. Evaluate charging `CALL_OP_W` on `ci.nwarm` instead of `ci.ncalls`
   *independently* of `WARMCALLS=2`'s `nwarm_ops` switch (so panic/cold calls
   don't add `+240..+1,480` phantom cost).
3. Separately, check why `append_text` shrinks `451 -> 193` inside `srcfwd2`
   and whether `inline2` (after `srcfwd2`) should use those cleaner counts.
4. Keep `PLIRON_INLINE` global default unchanged (raw `=6000` inflates
   `pulldown-cmark` `__TEXT` by `+16.1%` / `+81.9 KB`).
5. Also noted in `append_text` (`100016d40..100016d48`): same minor un-SROA'd
   `sturb; ldur` pattern as `regex::dfa::Fsm::exec_byte`'s 6-byte local at
   `[sp]..[sp+0x14]`.
