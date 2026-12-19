# Round 3: x86-64 backward-jump layout fix (`PLIRON_PLACE_MERGE=5`), `toml_roundtrip`, `flate2_deflate`, `regex_search`, and branch harvest (2026-12-19)

Task `task_7512a6fc62ba` / `ctx_fc157d5f07ed` on top of `01574690`.

## Summary

1. **Root cause of global x86-64 backward-jump & `jmp` inflation**:
   Across all four hot functions we inspected (`compress_inner`,
   `decompress_fast`, `PikeVM::search_imp`, `is_word_unicode`,
   `write_toml_value`), `pliron` had **2–10x LLVM's backward `jmp`s** and
   **~2x LLVM's total `jmp`s**.
   - **Layout inversions (`placement.rs`, fixed here)**: `better_pred` only
     deferred a successor `s` when a *single* unplaced predecessor outweighed
     `tail -> s` (`pw > w`). On multi-exit loops and switches (e.g.
     `write_toml_value`'s 12-way escape merge `b21`, where `b16` had `0.395`
     and the other 11 exits totaled `1.300`), the first exit grabbed `s`
     immediately and dragged the rest of the outer loop (`~650 B`) between
     `b16` and its 11 siblings, stranding all 11 after `b21` with long
     backward jumps (`-500..-1,485 B`). Pass-knob ablations (`taildup0`,
     `jt0`, `unroll0`, `closelatch0`, `loopft0`, `coldcopy0`, `place_rot1`,
     `eqprob0`) left all three functions at `81–94` / `76–79` / `40–48` `jmp`s
     (`bwd` `45–56` / `22–28` / `34–40`).
   - **Extra `jmp` edge blocks (open)**: In `write_toml_value`, 4 of the 11
     `jmp 0x302b22` blocks are identical `xorl %r15d,%r15d; xorl %r10d,%r10d;
     jmp 0x302b22` emitted during regalloc edge resolution (after `tailmerge`
     ran). In `compress_inner`, `unique branch targets` is `173` vs LLVM `126`
     (`prev_mov=45` vs `18`, `prev_rsp=16` vs `6`), with identical pairs such
     as `0x422a7e`/`0x4233b2` and `0x423336`/`0x4233bd` and identical 4-load
     reload blocks `0x4227bc`/`0x4227d4`.

2. **Fix landed: `PLIRON_PLACE_MERGE=5` (`c1177164`, default flip `70405d6b`,
   `=0` off)**:
   - Defer `s` when the sum of its other unplaced non-back-edge in-region
     predecessors exceeds `w`, OR when any unplaced non-back-edge peer has
     weight `>= 0.25 * w` (`unplaced_max > 0.0`). Asymmetric 89/11 `if/else`
     diamonds (`0.11 < 0.2225`) remain un-deferred so the hot arm still falls
     through.
   - Single O(n) pass after `PLIRON_PLACEFIX`: when a contiguous run of
     non-empty, non-head single-successor blocks all jump to the immediately
     following merge `s`, swap the hottest non-fallen-into block into the last
     slot so it keeps the fallthrough edge.
   - Regression test: `pliron-clif-opt/tests/place_merge.rs` (verifies `=0`
     strands an arm after `b8`, default `=5` places all arms before `b8` with
     a `0.25`-weight arm in the fallthrough slot, and an 89/11 diamond keeps
     `[0, 1, 3, 4, 2]`).

   Wait: why `=5` instead of `=1..4`? `=1`/`=2` regressed `sha256` `br`
   (`1.0126 -> 1.0547 / 1.0722x`); adding the hottest-arm swap (`=3`/`=4`)
   recovered it (`1.0199 / 1.0227x`). Unit-testing `=4` on
   `multi_exit_graph()` caught that `b7` (`0.25`) stopped deferring when only
   `b5` (`0.125`) remained, stranding `b5` behind `b8`; adding the `>= 0.25 * w`
   peer rule (`=5`) fixed both the test and `sha256` (`1.0142x` vs LLVM,
   beating `m0` `1.0320x`).

## Verification

- `pliron-clif-opt/tests/place_merge.rs`: passed (`=0` strands arm after `b8`,
  default `=5` places all arms before `b8` with a `0.25`-weight arm in the
  fallthrough slot, 89/11 diamond stays `[0, 1, 3, 4, 2]`).
- Full `harness/gate.py` at `70405d6b`: **159/159 passed in 788.0 s**.

## Measurements (`big-vps`, `appbench`, 7 interleaved rounds, 8/8 exact checksums)

Baseline `m0` is `01574690`; `ll` is fresh stock LLVM (`llvm-size` `text`
`4,162,675 B`).

| Function | `ll` `n / jmp (f/b)` | `m0` `n / jmp (f/b)` | `m5` `n / jmp (f/b)` |
|---|---|---|---|
| `compress_inner` | `1585 / 44 (32/12)` | `1670 / 90 (40/50)` | **`1657 / 84 (66/18)`** |
| `decompress_fast` | `653 / 29 (19/10)` | `1194 / 79 (56/23)` | **`872+324 / 63+15 (61+10/2+5)`** |
| `write_toml_value` | `298 / 21 (18/3)` | `499 / 40 (6/34)` | **`501 / 42 (30/12)`** |

`appbench` `llvm-size` `text`: `m0` `4,761,138 B` -> `m4` `4,746,217 B` ->
**`m5` `4,729,245 B` (`-31,893 B`, `-0.67%`)**.

| Workload | `m5` vs `m0` `ins` | `cyc` | `br` | `bm` | `m5` vs `ll` `ins` | `cyc` | `br` | `bm` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `syn_parse` | 1.0007x | 0.9948x | 1.0034x | 0.9805x | 0.9883x | 0.9817x | 1.0365x | 0.9115x |
| `serde_json` | 1.0005x | 0.9785x | 1.0024x | 1.0130x | 0.9795x | 0.9490x | 0.9848x | 0.9792x |
| `tiny_skia_2d` | 1.0025x | 0.9942x | 1.0178x | 0.9375x | 0.9035x | 0.8945x | 0.8895x | 0.9180x |
| `toml_roundtrip` | 0.9979x | 1.0005x | 0.9882x | 0.9944x | 1.0496x | 1.0292x | 1.0690x | 1.0361x |
| `hashbrown_100k` | 0.9882x | 0.9594x | 0.9500x | 0.8505x | 1.0009x | 0.9553x | 0.9474x | 0.9428x |
| `flate2_deflate` | 1.0013x | 0.9809x | 1.0101x | 0.9985x | 0.9998x | 1.0388x | 1.0709x | 1.0079x |
| `regex_search` | 0.9985x | 0.9888x | 0.9925x | 0.9360x | 1.0279x | 0.9429x | 1.0994x | 0.9370x |
| `sha256` | 0.9999x | 0.9979x | 0.9828x | 0.9045x | 1.0056x | 0.9926x | 1.0142x | 1.0145x |
| **GEOMEAN** | **0.9987x** | **0.9868x** | **0.9932x** | **0.9504x** | **0.9935x** | **0.9720x** | **1.0117x** | **0.9674x** |

`l1i` geomean: `m5` vs `m0` `0.9985x` (`m5` vs `ll` `1.2721x`, `m0` vs `ll`
`1.2740x`).

## Per-item findings

- **`toml_roundtrip` (`1.0519x -> 1.0496x` insns, `1.0287x -> 1.0292x` cyc)**:
  `00fc10dc` (`docs/history/2026-12-17-toml-parse-attribution.md`) stands —
  `__memmove_avx_unaligned_erms` is flat (`13.36%` pl vs `12.92%` ll); the gap
  is diffuse post-inline copy-collapse in winnow combinators (`ir-opt` turf,
  owned by `carbon/toml-syn-iropt`). On the codegen side, `PLIRON_PLACE_MERGE=5`
  cut `write_toml_value` backward `jmp`s `34 -> 12` (`br 1.0818 -> 1.0690x`,
  `ins -0.21%`). Remaining codegen opportunity: post-regalloc tail-merging of
  identical edge-resolution blocks (`xor %r15,%r15; xor %r10,%r10; jmp`).
- **`flate2_deflate` (`0.9985x -> 0.9998x` insns, `1.0590x -> 1.0388x` cyc)**:
  `PLIRON_PLACE_MERGE=5` cut `compress_inner` backward `jmp`s `50 -> 18` and
  `decompress_fast` `23 -> 7`, dropping `flate2_deflate` cycles `-1.91%`.
  Inside `compress_inner`'s 3x-unrolled probe loop (`422dc0..422e73`),
  `max_dist` remains spilled at `0x18(%rsp)` (`cmpq 0x18(%rsp), %r13` 3x/iter,
  ~`3.60%` of cycles) with 5 free GPRs (`%rbx`, `%rbp`, `%rsi`, `%r9`, `%r12`).
  Probing `PLIRON_RA2_HOLEVICT_MAX=64`, `PLIRON_RA2_LOOPSPLIT=1`,
  `PLIRON_RA2_USESPLIT_MULTIBLOCK=1`, `PLIRON_RA2_LOOPTRIM=1`, and
  `PLIRON_RA2_MAXSPLITS=8` all left `compress_inner cmpq..rsp count: 4`
  unchanged (`ms8` trimmed `-1.1M` insns elsewhere).
- **`regex_search` (`1.0294x -> 1.0279x` insns, `0.9537x -> 0.9429x` cyc)**:
  `try_is_word_character` is already at parity (`59` vs `64` insns, `1` vs `0`
  `jmp`, `4` vs `4` `jcc`, `10` vs `10` `cmov`). The `+70M` branch excess came
  from `PikeVM::search_imp` (`279` vs `123` `jmp`) and `is_word_unicode` (`105`
  vs `66` `jmp`), i.e. the same `jmp`/placement mechanism. `PLIRON_PLACE_MERGE=5`
  cut `br 1.1077 -> 1.0994x`, `bm 1.0011 -> 0.9370x`, `cyc 0.9537 -> 0.9429x`.
- **Harvest (`origin/carbon/flate2-regex-x64`)**:
  `41e7e033` (alloc-churn fixes `-8.4GB/corpus`) and `00fc10dc` (toml
  attribution, cherry-picked as `93d7ac5e`) are both already on `origin/main`.
  Only `4e29841c` (`PLIRON_EQTREE_WIDE` opt-in, +1,015 lines, `0/149` on toml)
  remains unmerged; not harvested.
