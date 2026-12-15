# 2026-12-15 — x86-64: an invariant flag's three-stage trip back into the loop

Lane `carbon/flate2-regex-x64`. `regex_search`'s `PikeVM::search_imp`
carries ~+113M instructions over LLVM; the single biggest source-line
attribution is pikevm.rs:1379, the per-position
`input.get_earliest() && hm.is_some()` early-break check (+141.5M). The
`earliest` flag is loop-invariant; the question was why it is re-read
every position. The answer spans three pipeline stages:

1. **egraph1 rematerializes the address.** The `iadd v2, 40` feeding the
   `load.i8` is a cheap pure inst, so scoped elaboration clones it next
   to the use inside the per-position loop. licm runs 1-2 see the load's
   argument as loop-variant and skip it.
2. **licm cannot carry dependent hoists out of a split-edge preheader.**
   The per-position loop is entered through a `brif`, not a `jump`, so
   hoists land in a fresh block `nb` *after* `pinst` (the entry edge's
   terminator). `inv` tested `dt.dominates(def, pinst)` — a def in `nb`
   is dominated by `pinst`, never dominates it — so the `iconst` moved,
   the `iadd` on it stalled, and the load behind it stayed. Fixed by
   `PLIRON_LICM_PHB=1`: `inv` accepts defs in this run's own `nb`.
   (Corpus `6PikeVM10se_*.clif`, `clif-check vcode --print` +
   `PLIRON_CLIF=<substr> PLIRON_CLIF_STEPS=1` step dumps; load reaches
   `block2675` at licm3, `block24` after mergechain.)
3. **egraph2's elaborator re-sinks the load.** `keep_out_of_loop`'s
   operand-use veto (`use_blocks[x].none_in(...)`) treats `v2`'s other
   in-loop uses as "hoisting adds a live value" — correct for
   rematerializable insts, wrong for a `readonly can_move` load, which
   regalloc cannot rematerialize: sinking trades one hoisted flag for a
   per-iteration `reload input; testb 0x28(reg)`. Fixed by
   `PLIRON_ELABKEEP_LD=1` for i8/i16 results only — an unrestricted keep
   also held a `v2+8` i64 field live across the whole loop and cost +90
   in-loop instructions of spill churn.

With both knobs the L1379 check is LLVM's shape: `testb $1, slot(%rsp)`
per position (LLVM: `cmpb 0x47(%rsp)`), the `input` reload gone.

**Result: net-neutral.** Exact instructions vs LLVM on all 8 apps
unchanged (regex_search 1.0334x), 8/8 checksums OK, knob-off
`.text`/`.rodata` byte-identical to pristine main. The saved per-position
reload is offset by regalloc pressure elsewhere — or the flag test was
never the real cost of the line, which bundles `hm.is_some()` and the
two short-circuit branches. The line's remaining weight and the other
attributed deltas (dispatch match +67M, slot writes +60M, slice
bounds-check work +120M) are the next items.

Commit `1d66f177` (opt-in knobs, `licm_phb.rs` regression test).

## Follow-up: what the remaining ~+113M is made of

Per-(file,line) attribution inside `search_imp` only (callgrind, fn-scope
parse — line attribution across compilers is noisy for inlined code):

- **Flag family — covered.** Under `PHB+ELABKEEP_LD` the `anchored` /
  `input.start()` / `earliest` checks (L1288/1353/1379) now test a
  register flag and a spilled slot — LLVM's exact shape.
- **Dispatch chains are instruction-neutral.** `PLIRON_JT_SHAPE` turned
  the 9-entry `nfa.state(sid)` tag table into a 4-cluster cmp chain
  (~6 instrs vs LLVM's `lea/movslq/add/jmpq *` ~5). `PLIRON_JT_SHAPE=0`
  side build: regex_search flat (1.0334x) and syn_parse +2.4%, toml
  +4.8%, serde_json +0.6% — the clusters are a real win elsewhere. Kept.
- **Bounds checks are NOT elided on LLVM's side.** At the hot sites
  (sid bounds, `slot < curr_slots.len()`) both sides emit the same
  `cmp+jcc`. The +120M "bounds-check family" is mostly surrounding
  spill/bookkeeping: `hm`'s discriminant and loop-carried pointers are
  reloaded per position — the same three spill slots twice across a
  diamond — where LLVM holds `hm` in `r14`. Same 6 callee-saved pushes
  on both sides; ours frames 0x2e8 vs LLVM 0x1d8. This is regalloc
  spill quality in a 19.5KB function, not a check we can legally drop.
- **`set.iter()` `next()` is already cheap for us** — ptr/end live in
  `%r13`/`%r9` (`cmp;je`, 2 instrs) while LLVM reloads both from the
  stack (4). The +65M iter-line attribution is inline-boundary noise.
- **The one real structural gap: cross-crate bodies.** `PLIRON_REMARKS`
  shows `try_is_word_character` (regex-syntax, ~50 instrs, `pub fn`
  marked `cross_crate_inlinable` by rustc) rejected
  `external (no body in this CGU)` at every site — ~10.9M executed
  calls (24 static sites). LLVM emits 0 calls: rustc hands it the body
  (`available_externally`), our IR inliner never imports cross-crate
  MIR. rustc's own `-Zinline-mir` recovers part of it on our backend
  (regex_search −1.5% instr, −5% cycles) but regresses serde_json
  +6.2% / tiny_skia +2.3% / syn +3% — not a default. The fix is an
  `available_externally` equivalent: materialize `instance_mir` for
  `cross_crate_inlinable` + `is_mir_available` external callees as
  non-emitted IR bodies so the inliner's cost model decides per site.

  **Correction (same day, later):** the paragraph above misreads the
  callgrind. LLVM's `try_is_word_character` is a real function too —
  called ~11.3M times as a thin wrapper over `is_word_character`
  (~368M inside its own frame). Ours is fatter because
  `is_word_character` is inlined inside it (~344M combined vs LLVM's
  ~380M — we were already ahead on the word path). And the premise
  itself was wrong twice over: `try_is_word_character`'s MIR retains a
  call, so `cross_crate_inlinable` is FALSE for it (rustc's threshold
  heuristic wants ≤100 statements and zero calls); rustc only encodes
  MIR for `#[inline]`/generic/threshold-marked defs. The import
  mechanism was still built (`PLIRON_XCRATE_BODY`, opt-in) and does
  find real residue — 35 imports across the appbench build, all
  inlined — but it is instruction-neutral on the eight-program table.

Verdict for the lane: after the flag wave, the remaining search_imp
delta is ~+133M diffuse (spill quality + call boundaries) — no single
check to drop.
