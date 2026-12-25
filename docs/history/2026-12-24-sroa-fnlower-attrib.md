# 2026-12-24: sroa and FnLower compile-time attribution (polars_core)

Question (pass census, `2026-12-23-pass-census.md`; carry note,
`2026-12-24-inline-carry.md`): sroa was about 58G and ran at roughly 14x
LLVM's SROA area. FnLower, the pliron -> CLIF lowering driver, was about
56G "self" (71G inclusive). Is either real waste, or another price we chose
(as regalloc's quality additions are, `2026-12-24-regalloc-attrib.md`)?

Answer:
- **FnLower was a third waste.** About 25G of its 71G were analyses with
  superlinear cost that answered per-block questions one block at a time:
  - `cycle_blocks`: a DFS from every block;
  - `reaches` from every slot load and every expect hint;
  - terminators found by walking each block's op list inside a sweep
    fixpoint;
  - a SipHash visited set in `rpo_split`.

  That waste is gone now. The other ~45G is per-op translation, the cost
  of having a pliron -> CLIF step at all.
- **sroa is mostly productive work with a high constant per split.** It
  is not a chosen price, and it has no single hot spot. Its excess over
  LLVM is structural: every split re-walks the alloca's uses, and new
  slices are revisited in a later round. The census ratio also compares
  unlike things (below).

## Method

- A perf fp-callchain profile of a polars_core compile on big-vps
  (`r3`, 1868.7G user instructions; tree `07b089de`, line tables,
  `PLIRON_STEPCACHE=0`).
- `perf script --no-inline` charged by caller chain. Self cost by source
  line comes from batch `addr2line` on sampled IPs. Inlined call sites
  inside `iropt_head` were split by return address.
- Local counters, instrumented and not committed, on regex-syntax: split
  outcomes by round and reason, and timings of each part of `split`.

## sroa

Where it runs (inclusive, G; the four sroa calls of `iropt_head`, split by
call site):

| call site | G |
|---|---|
| `sroa` (cgupool.rs, all functions) | 45.5, of which `irunroll` 7.3 |
| `sroa-fwd` | 5.3 |
| `sroa2` (touched functions) | 1.9 |
| `sroa-fwd2` | 0.6 |

So it is one full pass, not repeated passes. `^sroa::` frames total 78.4G
because other passes call its helpers (`gep_offset`, `allocas`,
`mk_const`).

Inside `run_fn` (39.9G):

| part | G | what |
|---|---|---|
| `split` | 25.5 | `accesses` walk 7.6; `SplitDom::ensure` 4.9 (dominator tree 2.4, loop depths 2.5); `slices` 1.8; `validate` 1.2; knob reads 0.7; the rewrite (new allocas, loads, stores, GEPs; about 22% of `split` by the local timing) |
| `forward_single_store_d` | 11.5 | all three call sites: dominator tree 2.7, `gep_offset` 2.0, use walks |
| whole-function scans | about 8.6 | `allocas` 4.9 (four callers: sroa, constload, fwd, lowering), DCEPAD's `all_reachable` 2.0 and `erase_unreachable` 1.8 |

regex-syntax, instrumented (617 functions with allocas):

| round | split calls | outcome | time |
|---|---|---|---|
| 0 | 8,600 | 4,759 rewrites, 3,841 trivially promotable, the rest refused | 34.6 ms |
| 1, 2 | 23,000 | mostly cheap refusals of the slices round 0 made (`promoted`, `no accesses`); 144 more rewrites | about 4 ms |
| fwd1/fwd2/final validate | | | about 15 ms |

Refusals cost little; under 1 ms per reason in total. Of round 0's
34.6 ms:
- `accesses` 9.6 ms;
- the rewrite 7.7 ms;
- loop depths 5.3 ms and the dominator tree 4.5 ms (about 280 builds,
  once per function with a candidate, not per split);
- `slices` 2.6 ms.

Reading:
- No quality addition here costs what regalloc's does. sroa's time goes
  to splitting allocas it then promotes: about 5 µs a split, all parts
  included.
- LLVM builds an alloca's slices once and rewrites straight to SSA. Our
  `split` re-walks the uses for each candidate, makes one new alloca per
  slice, and promotes through "variables" that Cranelift's frontend
  resolves to SSA at lowering. So part of our mem2reg is in FnLower
  (`seal_all_blocks` 3.8G).
- The census's "~14x" puts our "SROA and slots" area (135.6G, which
  includes CLIF `slotmerge`/`slotprom` and `irunroll`) over LLVM's 9.8G.
  The 9.8G counts LLVM's SROA leaf symbols only; mem2reg and the analyses
  it calls land in LLVM's unsplit 31%. On like-for-like terms sroa is
  well under 14x, but still several times LLVM.
- The exact constant-factor items were taken the same evening (by another
  worker, in parallel):
  - DCEPAD in one walk (`1ab86e94`, about -2G);
  - `Dom::new`'s successor buffer, reused by `loop_depths` (`da7419f4`,
    -4.9G, shared with memcpyopt);
  - `accesses_walk`'s pooled visited set (`42c3ca3c`, -1.2G);
  - one `allocas()` pass and a shared tree (`2559d2eb`, -4.6G).

  I had built the same SCC and loop-depth cuts and dropped them.
- What is left in sroa:
  - the `accesses` walk per candidate. The fix is structural: one slice
    table per alloca, kept across rounds.
  - the four whole-function `allocas` scans. A per-block alloca tag count
    like `Invokes::may_be_in` would need a second tag class in vendored
    pliron.

## FnLower

`FnLower` frames (70.7G inclusive):

| part | G | what |
|---|---|---|
| `lower_op_inner` | 30.1 | per-op translation: `const_bits` 4.4 (2.1 of it `reaches`), `lower_call` 4.2, `lower_intrinsic` 3.8, `lower_gep` 3.5, CLIF builder calls, value maps |
| `lower` self | 23.0 | `cycle_blocks` 15.4 (line 5896); `cold_blocks` 4.4 (5797); `lt_loop_blocks` 1.2; block op collects 0.9 |
| `rpo_split` | 4.6 | `std` `HashSet` (SipHash), successor collection and two hash lookups per op |
| `seal_all_blocks` | 3.8 | Cranelift frontend SSA construction for promoted variables (the mem2reg half of sroa) |
| `reaches` | 2.7 | 2.1 from `const_bits`' cyclic test per slot load, 0.6 from `cold_blocks` per expect hint |

Reading:
- **Waste, about 25G:**
  - `cycle_blocks` ran a DFS from every block, up to 4,000 blocks a
    function, finding each block's terminator by walking its op list;
  - `const_bits` asked `reaches` for every slot load;
  - `cold_blocks` walked each block's op list for its terminator, once
    per block per sweep of its fixpoint;
  - `rpo_split` hashed blocks with SipHash.
- Taken:
  - Tarjan `cycle_blocks`: `aa705c9b`, -13.5G;
  - the `const_bits` SCC table: `aa745b43`, -3.5G;
  - `rpo_split` off the terminator: `e0ce0e1e`, -1.6G;
  - `cold_blocks` (this note): terminators off the list tail, the
    propagation as one worklist pass over predecessor lists instead of
    sweeps, and the `PLIRON_PGO_COLD` knob read once rather than per block.
    polars_core insn:u -5.1G (-0.29%, table below), objects identical. It was checked
    against the old sweep with a temporary assertion: regex-syntax and the
    whole gate green.
- **The remaining ~45G is translation**: one pass over every op, building
  CLIF through `FunctionBuilder`, plus the SSA construction for promoted
  slots. LLVM has no counterpart step; its closest work, building the
  SelectionDAG, is in its isel area, where we are at 0.7x. This is the
  price of a two-IR design, not of this code.

## Numbers

polars_core insn:u, `PLIRON_STEPCACHE=0`, two interleaved runs each, tree
`3842dfad`:

| | run 1 | run 2 |
|---|---|---|
| main | 1755.08G | 1755.39G |
| + `cold_blocks` | 1750.22G | 1750.13G |

Objects byte-identical (hash `e40676971c25c35e`).
