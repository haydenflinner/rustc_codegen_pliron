# `PLIRON_INLINE_SWITCHSHAPE`: switch-arm `max` `MEM_USE` + sticky `combinator_shape`

Date: 2026-12-20
Base: `42d3888c` (following [`2026-12-20-token-clone-inline-cost.md`](2026-12-20-token-clone-inline-cost.md))
Status: **flipped to `DEFAULT_ON`** (`PLIRON_INLINE_SWITCHSHAPE=0` off switch) following deterministic Linux `callgrind` confirmation

## Summary

Implements both halves of the bottom-up self-blinding fix in
`pliron-ir-opt/src/inline.rs` + `pliron-ir-opt/src/state.rs` behind a single
default-off knob **`PLIRON_INLINE_SWITCHSHAPE=1`**:

1. **`SwitchOp`-arm `max`-not-`sum` in `param_uses` (`switch_arm_owners` + `switch_arm_tally`):**
   - Functions with no `SwitchOp` return `None` immediately (unchanged fast
     path, zero extra allocation).
   - Otherwise, one iterative RPO walk (`O(B + E)`) assigns each block
     exclusively reachable from one distinct successor of a top-level `SwitchOp`
     an arm tag `(sw_id, arm_idx)`. Internal `if/else` diamonds inside an arm
     (e.g., `CowRcStr::clone` inlined inside a `Token::clone` arm) inherit the
     arm tag; merge blocks and loop headers revert to un-owned (`None`).
   - For each entry parameter, `mem` and `fold` uses inside mutually-exclusive
     arms take `max` across arms per switch (and sum across distinct switches),
     instead of summing all 33 arms simultaneously.
2. **Sticky `combinator_shape` across the CGU's inlining passes (`State::comb_shape`):**
   - Exact semantics: `st.comb_shape: FxHashMap<Ptr<Operation>, u8>` records two
     independent bits — bit 0 (`SHAPE_STICKY_NONLOOP`) for
     `combinator_shape_parts(nwarm, nwarm_ops, eh, false)` and bit 1
     (`SHAPE_STICKY_LOOP`) for `in_loop = true` — so a callee like
     `Token::clone` (`orig_nwarm=10 < LOOP_COMBINATOR_WARM=12`) stays shaped at
     non-loop sites without losing its loop-site exemption, while loop
     combinators (`num-bigint` `Mul::mul`, `nwarm=21`) stay shaped inside loops.
   - Populated on both possible bottom-up visit orders:
     - **Order A** (`selectors-cgu.3`): when `callee_info` scores the callee
       before it absorbs callees.
     - **Order B** (`cssparser-cgu.1`/`2`): right before a caller's first
       inlining mutation (`body_shape_facts`), when `sites` first becomes
       non-empty and the caller was not previously scored.
   - Stored in `State` (cleared/retained alongside `lean_discount` in
     `purge_dead` and `clear`) so stickiness holds across all `inline::run`
     rounds inside a CGU. Moved into a pass-local `FxHashMap` for the duration
     of `inline::run` so the hot scan loop keeps immutable `&State` borrows.

## Unit tests

Added in `pliron-ir-opt/src/inline.rs`:
- `switch_arm_tally_takes_max_per_switch_and_sums_distinct`
- `sticky_comb_shape_survives_nwarm_drop_and_respects_loop`
- `param_uses_switch_arm_max_with_internal_diamond` (real parsed IR: `mem_sum[0] == 6` vs `mem_max[0] == 4`)

All 16/16 `inline` unit tests pass.

## Measurements (macOS aarch64, `target/fast`)

### `rust-html-rewriter` — `Token::clone` collapse

| Side | `__text` | `selectors_vm` | `cssparser` | `selectors` | `bl Token::clone` |
|---|---:|---:|---:|---:|---:|
| `llvm` | 587,120 B | 93,300 B | 29,456 B | 3,376 B | **24** |
| `pliron` (`=0`) | 716,208 B | 148,640 B | 50,768 B | 6,720 B | **2** |
| `sw` (`=1`) | **699,376 B** | **142,512 B** | **43,232 B** | **4,464 B** | **27** |
| delta vs `pliron` | **`-16,832 B (-2.35%)`** | **`-6,128 B (-4.1%)`** | **`-7,536 B (-14.8%)`** | **`-2,256 B (-33.6%)`** | **`+25`** |

Top symbol deltas (`pliron -> sw`):
- `Parser::expect_exhausted`: `3,200 -> 0 B` (`-3,200 B`)
- `nth::parse_nth`: `6,192 -> 3,232 B` (`-2,960 B`)
- `selectors::parser::parse_qualified_name` (×2): `3,856 + 2,704 -> 2,128 + 0 B` (`-4,432 B`)
- `parse_one_simple_selector`: `5,168 -> 2,688 B` (`-2,480 B`)
- `parse_attribute_selector`: `5,568 -> 3,232 B` (`-2,336 B`)
- `parse_attribute_flags`: `2,896 -> 576 B` (`-2,320 B`)
- `expect_no_error_token`: `2,240 -> 0 B` (`-2,240 B`)
- `parse_number_saturate`: `1,936 -> 0 B` (`-1,936 B`)
- `parse_signless_b`: `1,456 -> 0 B` (`-1,456 B`)
- Biggest grow: `Token::clone` itself `1,040 -> 4,192 B` (`+3,152 B`) — 4 CGU-local out-of-line copies survived instead of being dead-freed.

### `heldout` 8/8 (non-PGO, ratios to `llvm`)

5 rounds all 8, plus 10-round re-check on `pulldown-cmark` and `rust-html-rewriter`:

| Program | `pliron` ms (×) | `sw` ms (×) | `pliron` ins (×) | `sw` ins (×) | `pliron` cyc (×) | `sw` cyc (×) | `__text` delta |
|---|---:|---:|---:|---:|---:|---:|---:|
| `blake3-scalar` | 2.992 (1.036×) | 2.993 (1.037×) | 64.41M (1.004×) | 64.48M (1.005×) | 17.35M (1.010×) | 17.39M (1.013×) | `+0 B` (0.00%) |
| `blind-sig` | 1.287 (0.986×) | 1.288 (0.987×) | 46.96M (1.000×) | 46.95M (0.999×) | 10.45M (0.988×) | 11.04M (1.044×) | **`-2,176 B`** (-0.49%) |
| `pulldown-cmark` (10r) | 3.613 (1.045×) | 3.622 (1.048×) | 69.05M (1.020×) | 69.25M (1.023×) | 19.81M (1.034×) | 20.00M (1.044×) | `+512 B` (+0.13%) |
| `regex` | 2.660 (0.998×) | 2.737 (1.027×) | 61.95M (0.986×) | 61.92M (0.985×) | 15.73M (0.957×) | 15.92M (0.968×) | `+2,112 B` (+0.32%) |
| `rust-compression` | 2.368 (1.005×) | 2.406 (1.021×) | 56.55M (0.997×) | 56.55M (0.997×) | 15.17M (0.967×) | 15.19M (0.967×) | **`-4,352 B`** (-0.55%) |
| `rust-html-rewriter` (10r) | 4.820 (1.031×) | 4.876 (1.044×) | 110.99M (1.070×) | 112.40M (1.084×) | 23.65M (1.027×) | 23.76M (1.032×) | **`-16,832 B`** (-2.35%) |
| `rust-json` | 3.028 (0.944×) | 3.083 (0.961×) | 73.00M (1.006×) | 73.10M (1.007×) | 18.85M (0.994×) | 18.82M (0.992×) | `+0 B` (0.00%) |
| `rust-protobuf` | 4.804 (0.829×) | 4.755 (0.820×) | 101.74M (0.981×) | 101.76M (0.981×) | 31.32M (0.939×) | 30.43M (0.913×) | `+0 B` (0.00%) |

Net `__text` across 8 held-out apps: **`-20,736 B` (`-20.25 KB`)**.
(Note: the initial 5-round `pulldown-cmark` run had a `1.171x` spike on `pliron`; 10-round re-check confirmed it is flat `1.045x` vs `1.048x`. On `rust-html-rewriter`, 10-round re-check shows the real tradeoff: `-16,832 B` `__text` for `+1.41M` (`+1.27%`) retired instructions, `+0.11M` (`+0.5%`) cycles, `+0.056 ms` (`+1.2%`) wall.)

### `appbench-ext` 5/5 (5 rounds, all checksums OK)

| Workload | `=0` wall | `=1` wall | `=0` ins | `=1` ins | `=0` cyc | `=1` cyc |
|---|---:|---:|---:|---:|---:|---:|
| `lz4_roundtrip` | 1.076× | 1.086× | 1.252× | 1.252× | 1.075× | 1.081× |
| `fft_f64` | 1.085× | 1.084× | 1.071× | 1.071× | 1.081× | 1.085× |
| `petgraph_alloc` | 1.101× | 1.096× | 1.190× | 1.190× | 1.075× | 1.086× |
| `bigint_modpow` | 0.996× | 1.012× | 1.062× | 1.065× | 1.009× | 1.009× |
| `chacha_arx` | 0.989× | 0.991× | 1.012× | 1.012× | 0.989× | 0.991× |
| **Geomean (5)** | **1.048×** | **1.053×** | **1.114×** | **1.114×** | **1.045×** | **1.050×** |

### Leaf-crate sizes (`harness/ctime.py --runs 1`, 7 inputs)

| Crate | `=0` SIZ | `=1` SIZ |
|---|---:|---:|
| `regex-syntax` | 1.21× | 1.21× |
| `syn` | 0.74× | 0.74× |
| `regex-automata` | 1.37× | 1.37× |
| `serde-derive` | 0.98× | 0.98× |
| `serde-json` | 1.49× | 1.49× |
| `miniz-oxide` | 1.50× | 1.50× |
| `num-bigint` | 1.41× | **1.40×** |
| **Geomean (7)** | **1.209×** | **1.208×** |

Warm `regex-automata` compile-time sanity check (1 run each): `=0` `2,802 ms (1.755×)`, `=1` `2,851 ms (1.789×)`, `SIZ 1.367×` identical. (The first `=1` pass in the 7-crate run hit `6,795 ms` from a cold stepcache miss.)

## Flip decision & deterministic `callgrind` confirmation

Decision: **FLIPPED to `DEFAULT_ON`** (`pliron-cfg/src/lib.rs`, off switch
`PLIRON_INLINE_SWITCHSHAPE=0`) after deterministic `valgrind --tool=callgrind`
verification on Linux x86-64 (`big-vps`):

| Metric (`rust-html-rewriter`, `x86_64-unknown-linux-gnu`) | `sw0` (`=0`) | `sw1` (`=1`) | Delta |
|---|---:|---:|---:|
| `.text` | `1,153,693 B` | `1,131,737 B` | **`-21,956 B` (`-1.90%`)** |
| `callgrind` `I refs` (exact) | `60,867,271` | `60,867,131` | **`-140` (`-0.00023%`)** |

(Note: building `cssparser` without `--target x86_64-unknown-linux-gnu` on
`big-vps` — i.e., compiling host proc-macros/build scripts with pliron — hit
`compiler/fallback mismatch L522`; separate from `SWITCHSHAPE`, not investigated
here. With `--target`, matching `bench/heldout/run.py`, both `sw0` and `sw1`
built cleanly.)

macOS follow-up investigation confirming why the apparent `+0.30M/+1.41M/+2.31M`
delta on `rust-html-rewriter` was noise:

1. **Neither (a) call overhead nor (b) lost discriminant elimination explains it.**
   Disassembly of the two documented victim functions shows `pliron` got **zero**
   discriminant elimination from inlining `Token::clone` — it simply duplicated
   every arm inline:

   | Function | `llvm` | `pliron` (`=0`) | `sw` (`=1`) |
   |---|---|---|---|
   | `parse_attribute_flags` | `312 B`, `79` insns, `14` br, `bl=1`, `0` `ldur` | `2,896 B`, `723` insns, **`135` br**, `bl=0`, `26` `ldur` | `576 B`, `144` insns, **`15` br**, `bl=2`, `12` `ldur` |
   | `parse_nth` | `1,780 B`, `446` insns, `92` br, `bl=2`, `9` `ldur` | `6,192 B`, `1,547` insns, **`338` br**, `bl=0`, `87` `ldur` | `3,232 B`, `808` insns, **`140` br**, `bl=5`, `64` `ldur` |

   Partial inlining of `Token::clone` is therefore **not** needed to recover
   caller optimizations.

2. **`rust-html-rewriter` does not spend time in `Token::clone`/`cssparser`/`selectors`.**
   Its `main.rs` calls `rewrite_str` **once** on a 732 KB `default.input` with
   four static selectors (`"div"`, `"a[href]"`, `"head"`, `"img"`). Neither
   `parse_nth` nor `parse_attribute_flags` is called; `ab.py --prof` (9,305 /
   9,329 samples) shows **zero** samples (`<0.01%`) in `cssparser`/`selectors`.

3. **Full binary mnemonic diff (`1,510` vs `1,508` symbols): zero hot-path changes.**
   - Non-`OUTLINED` mnemonic diffs: **`15` total** — `14` in `cssparser`/`selectors`
     plus **1** outside: `TreeBuilderSimulator::get_feedback_for_start_tag_in_foreign_contents0_0::call_once::vtable`
     (`912 -> 16 B`, `227 -> 3` insns, now a single `b` tail-call to the identical
     closure body, matching LLVM's `4 B` vtable thunk).
   - Non-`cssparser`/non-`selectors` `_OUTLINED_FUNCTION_*` call-count diffs: **`0`**.
   - Every hot function (`TagScanner`, `Dispatcher`, `ExecutionCtx`, `RawTable`,
     `RawVec`, `encoding_rs`, `Lexer`, `TransformStream`, `rewrite_str`, `Stack`)
     has identical instruction mnemonics in both builds.

4. **macOS `/usr/bin/time -l` instruction noise + unresolved residual shift.**
   Across 15 back-to-back runs of each **unchanged** binary:
   - `llvm`: med `104.51M`, range `[102.40, 110.52]` (**`8.12M` spread**, `sd=2.19M`)
   - `pliron`: med `110.51M`, range `[109.18, 114.34]` (`5.16M` spread, `sd=1.56M`)
   - `sw`: med `112.64M`, range `[110.89, 115.30]` (`4.41M` spread, `sd=1.26M`)
   `ab.py --prof` showed `mach_absolute_time` swinging `+369` (`1569 -> 1938`
   samples, `+3.69%` of total cycles) even as `pliron` and `sw` tied on wall
   (`5.145` vs `5.127 ms`, `0.997×`). Because `sw` still sat `~0.3–2.3M` above
   `pliron` in multiple macOS runs with no changed hot instruction (and Docker
   was unavailable locally for `callgrind`), `PLIRON_INLINE_SWITCHSHAPE` stays
   **default-off** until verified under deterministic `callgrind` on Linux.

## Deeper pattern: inliner cost-model invariants audit

Three distinct inliner cost-model bug classes surfaced in one night:
1. **Stale call-graph snapshots** (`PLIRON_INLINE_SINGLE_LIVE` — reading
   run-start caller counts instead of live adjacency).
2. **Free-callee growth accounting** (single-caller callees bypassing both the
   growth cap and `grown` counter even when they survived or multi-inlined).
3. **Bottom-up self-blinding** (`PLIRON_INLINE_SWITCHSHAPE` — absorbing
   `CowRcStr::clone` dropped `nwarm` `10 -> 0`, erasing `combinator_shape`'s
   own guardrails and inflating `MEM_USE` `80 -> 1,340` across 33
   mutually-exclusive `SwitchOp` arms).

Next-week lane item: write a documented-invariants audit of `pliron-ir-opt/src/inline.rs`
covering snapshot freshness, growth accounting, mutual-exclusion in `param_uses`,
and monotonicity across bottom-up rounds.

## Filed follow-up items

1. **`OnAttributesExpr::compile_expr` closure duplication of vectorized
   `eq_ignore_ascii_case`** (`20 syms, ~14.9 KB vs LLVM ~2.4 KB`) — next in
   queue (`lol_html-2.7.0` confirmed present in cargo cache).
2. **Minor codegen quality item (filed):** `eq_ci` (`i8x16` `band` reduction in
   `pliron-clif-opt/src/loopvec.rs`) emits a 4-step `ext.16b + and.16b` tree
   instead of aarch64 `uminv.16b` (`vendor/cranelift/codegen/src/isa/aarch64/`
   currently has no `uminv` instruction). Standalone `eq_ci` is `480 B` vs
   LLVM's `300 B`.
3. **Separate note:** compiling `cssparser`'s host proc-macros/build scripts
   through pliron on `x86_64-unknown-linux-gnu` (omitting `--target`) hit
   `compiler/fallback mismatch L522`.
