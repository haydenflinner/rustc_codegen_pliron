# PLIRON patches to waffle 0.3.2

## `src/backend/localify.rs` — edge-transfer local coalescing

`Localifier::compute` gains a `compute_preferred()` step between
`find_ranges` and `allocate`. For every edge transfer (`BlockTarget`
arg `v` feeding target-block param `p`), each endpoint is recorded as
a coalescing candidate for the other (`preferred` map).

In `allocate`, when a value's live range starts and it has candidates,
the allocator first tries to take a candidate's already-allocated
local out of the type-matched freelist instead of popping an
arbitrary entry. Safety: a local only sits in the freelist when its
previous owner's range has ended, so preferring it can never merge
overlapping live ranges; the pairing only biases which *free* local
is chosen.

Effect: when an edge arg dies at the transfer (or the param died
before the arg's def, e.g. a backedge arg computed after the loop
param's last use), the arg and the param land in the same local and
the emitted `local.get L; local.set L` copy degenerates to a no-op
(removed by wpeep's existing get;set-same rule). This recovers a
small part of LLVM-style phi/copy coalescing that the type-freelist
linear scan previously missed.

`PLIRON_WCOAL=0` disables it (stock freelist order).

## `src/backend/localify.rs` — same-block param steal

`compute_steal()` runs after `compute_preferred`. For an edge
transfer arg `a` → param `p`, it records `a -> p` in `steal` when:

- `a`'s def is an instruction in the same block as the edge,
- `p`'s live range outlives `a`'s (`a.end <= p.end`), so `p`'s local
  cannot be recycled while `a` still needs it, and
- no use of `p` follows `a`'s def in that block — instruction args
  and all terminator args (every edge, including `cond`), and
- `p` is not live-out of the block: `a`'s write lands before the
  branch and dominates every outgoing edge, but only the edge to
  `p`'s own block rewrites the local — a sibling edge reading the
  old `p` would observe the clobber (br_table to a shared
  loop-header block vs a `)`-handler edge that still reads `i`).

In `allocate`, a single-typed value with a steal candidate whose
param's local is still owned by `p`'s range (`owner` map) takes that
local outright; nothing is pushed to `expiring` for the slot since
`p`'s range continues to own it.

Soundness: `p`'s uses outside this block can only be reached through
edges into `p`'s block, which rewrite the local — and the live-out
check rejects any `p` another successor edge could still read —
so writing it early inside the block is unobservable; within the
block the no-late-use scan rules out a stale read. This is the loop-carried update case:
`i+1` computed in the latch takes `i`'s local before the backedge,
turning `get i; iadd; tee tmp; set i` into `get i; iadd; set i` —
LLVM's destructive-update shape.

`PLIRON_WCOAL=0` disables it (stock freelist order).

## `src/backend/localify.rs` — lifetime-hole recolor (`PLIRON_WCOAL_HOLES=1`)

`coalesce_holes()` runs after `allocate`. The freelist colors
linearized reverse-RPO intervals, so a value live in B_early and
B_late looks live through every block between them in that order
even when `block_end_live` says it is dead there — a short-lived
value whose true range sits only in such a hole then gets a fresh
local. The pass rebuilds a local-interference graph from precise
per-block SSA liveness and greedily recolors same-type locals
(entry-param indices stay fixed). All block parameters of a block
are marked interfering with all live-in locals and pairwise with
every sibling parameter before any parameter is removed from the live
set, so a dead block parameter cannot share a local with a live
sibling parameter and clobber it on incoming edge transfers
(`pulldown-cmark` `cgu=1` `GenericShunt::next`). On kernels-wasm:
764→636 locals (−17%), CODE −345 B. Default on; `PLIRON_WCOAL_HOLES=0`
or `PLIRON_WCOAL=0` kills.

## `src/backend/stackify.rs` — SelectJoin / brif-fork / WBRIF

- `PLIRON_WSEL` (default on, `=0` off): same-join CondBr →
  `SelectJoin` (per-param `select` + `br`) instead of `if`/`else`.
- `PLIRON_WBFORK=1`: different-join CondBr → `block`+`br_if` fork.
  Removes if/else but **grows** CODE (~+7 KiB regex); opt-in only.
- `PLIRON_WBRIF` (default `=lean` since 2026-12-22, `=all`/`=1` every
  untyped If, `=exit` both-exit Ifs only, `=loop` Ifs inside a loop,
  `=0` off): post-pass If→block+br_if. Grows CODE. With wasm `SWITCH_GCC`
  limited to 2-case switches, parse_only is ≤1× LLVM and
  tokenize keeps its −17% (geomean 0.921). `=lean` rewrites the Ifs
  inside loops and, outside them, the guard of a loop (one arm with no
  code of its own, a `loop` in the other): bench 105,628 -> 104,543 B,
  real.sh 170,751 -> 169,352 B, kernel times unchanged, where `=0` and
  `=exit` lose hmget, hashmap and fib and `=loop` fib
  (`docs/history/2026-12-22-wasm-size-pure-wins.md`). Test
  `tests/wcoal_edge.rs::wbrif_modes_random_cfgs`.
- `PLIRON_WASM_COLDBR=1`: force `FunctionBody.cold` (CLIF cold marks)
  and short CondBr→join error tails into `merge_nodes`, so stackify
  emits a labeled `br` instead of inlining them into an `if` arm.
  Block-arg moves for the join then live inside the cold region; the
  hot edge stays bare (LLVM's shape for `Result::Err` / `len == 0`).
  Default off: parse_only A/B 2026-11-14 was neutral (±0.5%).

## `src/backend/mod.rs` — BlockParams identity skip + SelectJoin

Skip `get L; set L` identity blockparam transfers at emit. Lower
`SelectJoin` as true/false/`select`/`set` per param.

## `src/backend/treeify.rs` — edge-arg remat (`PLIRON_WTREEREMAT=0` off)

Pure single-use edge-only values rematerialize at the use instead of
`local.set`+`local.get`. Cheap unary ops (eqz/wrap/extend/…) with ≤2
uses also remat (`PLIRON_WTREEREMAT_UNARY=0` off). Regex-wasm CODE
404→385 KiB (−19 KiB); with SOLO=15+TINY=6 → 376 KiB; +`WIFRET` typed
single-param if results → 375 KiB (1.79×). `PLIRON_WIFRET=0` off.
Multi-param typed if (`PLIRON_WIFRET_MULTI=1` + `BlockTypeIntern`) is
wired but default-off — grew regex-wasm CODE in 2026-10-28 trials.
`PLIRON_WBRIF=exit` rewrites only both-exit Ifs to block+br_if (still
grows CODE vs off; full `=1` grows more). Label bump for the wrapper
block is depth-aware: only escaping `br`/`br_if`/`br_table` depths move
(+1); a nested `br 0` stays (blind bump miscompiled hmget/sortw/
parse_only under `=exit`).

`PLIRON_WTREEREMAT_CONDARG` (2026-11-16): a single-use value passed
to a target of a `CondBr`/`Select` is not rematerialized on that edge
when the edge stays inside the branch block's loops and is not a back
edge. The remat made a move-only arm (compiled by V8 as a branch
straight to the join) into an arm with code and its own jump. Loop
exits and back edges keep the remat (matmul's outer-loop steps on the
inner loop's exit; `i + 1` on the latch's back edge measured 2% better
than ahead of the test). parse_only -0.7% -> -11% against LLVM,
module +200 B. `=1` restores the remat on every edge.

All changes are marked `// PLIRON:` in the source.

## `src/backend/treeify.rs` — loop-nest guard (`PLIRON_WTREE_LOOP=0` off)

`Trees::compute` takes the `CFGInfo` and computes natural
loops (`LoopNest`: backward walk from each back-edge). A single-use
value is not treeified into a consumer that sits in a loop the def is
outside of: emission would re-run the def every iteration, undoing a
CLIF licm hoist (hmget's SipHash key-only half-round). Such a use marks
the value `multi_use`, so no later use can own it either.

## `src/backend/treeify.rs` — single-use load sinking

`is_movable` gains a `loads_ok` parameter so that a single-use memory
load can be recorded as owned by its consumer's operand tree, the
same as a pure op. Emission then places the load inline at the
ultimate consuming root's position — LLVM's wasm backend emits this
operand-stack shape — instead of a `local.set`/`local.get` round
trip per load.

Sinking reorders the load in program order, so a post-pass
(`validate_load_sinks`) reverts ownership unless the consuming root
is in the load's own block and every inst strictly between def and
root is pure or another load:

- Stores, calls, fences, divides, and any other effectful or
  non-load trapping op between def and root block the sink — they
  could clobber the loaded memory, diverge, or change which trap
  fires first.
- Other loads between are fine: loads don't write memory, and wasm
  OOB traps are indistinguishable, so swap order is unobservable.
- The same-block requirement prevents executing the load on CFG
  edges that never reached its def.

On by default; `PLIRON_WTREELOAD=0` disables it.

A load is never owned by a rematerialized tree (2026-11-16). A value in
`remat` (a constant, an edge-only pure value, a cheap unary with at most
two uses) is emitted again at each use, so a load inside its operand
tree would run at every use position, wherever those are; the
def-to-root check above only describes a tree emitted once. Unoptimized
code hit it: `x = wrap(load slot); slot = f(x); y = x - ..` re-read the
slot after the store (itoa printed 99 as "00"; every unoptimized dsa
page failed). `validate_load_sinks` now drops such loads from the tree
(they get a local), and also loads whose owner chain is longer than
its 64-step walk. Regression: `tests/wasm/smoke/raw.rs`, compiled with
`PLIRON_OPT_BISECT=0`.

## `src/backend/treeify.rs` — single-use effectful values in their consumer's tree (`PLIRON_WTREE_EFFECT`, default on since 2026-12-22, `=0` off)

`is_movable` gains `effects_ok`: under the knob every single-result op
(a call, a division, `global.get`, `memory.size`) may be owned by its
consumer's tree, as loads are. `validate_load_sinks` checks every owned
value that is not pure: a load may still pass pure ops and other loads
(`bad`), anything else pure ops only (`impure`, which counts loads too).
A call result used once by the next instruction took a `local.set` and
a `local.get` (`call g; local.set 1; local.get 1; local.get 0; i32.sub`).

Under the knob a tree whose root is rematerialized at its one use (an
edge-only pure value: `remat_once`), when that use is an argument of the
def block's own `return` or `br`, counts as emitted once at the end of
the block (position `insts.len()`). Such a root was treated like any
remat, emitted at every use, and dropped every impure value under it:
`return (call h) - d`. Roots used by `br_if`/`br_table` arguments stay
excluded (the arguments are evaluated before the condition).

Wasm bench module 102,381 -> 102,102 B, `tests/wasm/real.sh`
165,505 -> 165,162 B (both with `PLIRON_WASM_DIV32` and
`PLIRON_WASM_IFARM`), run time within noise. Test
`tests/tree_effect.rs` (a call whose result feeds the next op, a load
between two calls that must not move: reference results with the knob on
and off, and a smaller module with it on).

## `src/passes/dce.rs` — dead pure instructions (`PLIRON_WDCE`, default on since 2026-12-22, `=0` off)

Waffle had no dead code elimination, and the backend emits every
instruction of a block: an unused pure value was computed and written to a
local nobody reads. The pliron emitter leaves such values when it folds
them into something else: `waddr` puts `p + k` into a load's offset and
the add stays (`local.get 5; i32.const 40; i32.add; local.set 8;
local.get 5; i32.load offset=44; local.set 8`). real.sh had 140 locals
written and overwritten with no read in between, LLVM 0. `passes::dce`
runs in `compile_with_block_types` after the reducifier: use counts over
instructions and terminators (aliases and `PickOutput` count against the
operator they name), a worklist removes pure operators with no uses
(`Operator::is_pure`: loads and divisions stay). Instruction lists may
hold non-operator entries (`ValueDef::None`); the pass reads operands of
operators only (`ValueDef::visit_uses` panics on `None`: the first version
stubbed proc_macro's `span_parent` under `PLIRON_JUMPTHREAD=0`).

Wasm bench 102,102 -> 101,461 B, real.sh 165,162 -> 163,556 B, run time
within noise. Test `tests/wcoal_edge.rs` `dce_random_cfgs` (results equal
on 800 random CFGs, total size down; 11 bodies come out up to a few bytes
larger, from the allocator's packing).

## `src/passes/ivrebase.rs` — reads of a loop parameter below its step (`PLIRON_WIVREBASE`, default on since 2026-12-22, `=0` off)

A back edge passing `a = p + K` into the loop parameter `p` cannot
coalesce while `p` is still read after `a` exists (`a = p - 1; ...;
t = p - 5; br_if (t != end) H(a)`): every trip runs `local.get a;
local.set p`. When every use of `p` that `a`'s definition dominates is
`p + C`, `C + p`, `p - C`, `p == C` or `p != C` (`C` constant), they are
rewritten to `a + (C - K)`, `a + (-C - K)`, `a == C + K`, `a != C + K`
(exact mod 2^n), with the constant inserted in front of the use. Any other
use (a terminator, an ordered compare, an address, `x - p`) refuses the
pair: a partial rewrite would only lengthen `a`'s range. On real.sh 260
step-shaped pairs exist in all compiled code and most are refused (68 by
an edge passing `p`, 62 by `x - p`, 31 by `p < end`): those need an extra
op to rebase.

Wasm bench 101,461 -> 101,422 B, real.sh 163,556 -> 163,459 B, run time
within noise. Test `tests/wcoal_edge.rs` `iv_rebase_random_cfgs`: random
CFGs whose step blocks read the fuel parameter as `p + c`, `p - c`,
`p == c` on both sides of the step (and, with `cross`, from other
blocks), compiled with and without the pass under two coalescing
settings; a wrong constant and a reversed dominance test both fail it.

## Shared `br_table` edge blocks (`PLIRON_WASM_BRTAB_SHARE`, default on since 2026-11-17, `=0` off)

`backend/stackify.rs` `do_branch_select` wraps the `br_table` in one
`block` + parameter transfer + `br` per table entry and per default, so
a table whose entries repeat a few targets pays one wrapper per entry
(dsa's `Compiler::compile`: 35 entries, 35 distinct depths; LLVM's
93-entry table for the same match has 4). `do_branch_select_shared`
gives entries with the same target and the same argument values one
wrapper, and an entry that passes no arguments names its target's label
directly (plus the wrappers around the table). Read once per function
(`Context::brtab_share`). Test: `tests/brtab_share.rs` (compiles a
7-entry table both ways, re-parses, interprets every selector).

## Cut-block aliases in the reducifier's max-SSA (`PLIRON_WASM_MAXSSA_CUTALIAS`, default on, `=0` off)

`passes/maxssa.rs` gives a cut block (an irreducible loop's side entry
or exit, `backend/reducify.rs`) a parameter for every value live across
it and never turns one into an alias, because the predecessors may be
copies of a duplicated region in which a value defined inside the
region has another name. A value defined in a block that is never
copied has one name in all copies, so a parameter every edge passes it
for carries nothing. `run_with_clones` takes the blocks that may be
copied (a superset: blocks whose header set meets an irreducible
header; a copy is made only in a non-empty context, and contexts hold
only irreducible headers of the block's header set) and applies the
all-same alias rule at cut blocks for values defined outside them.
`remove_trivial_params` then removes parameters that carry one value
around a cycle (Braun et al.'s redundant-phi sets: a strongly connected
set of parameters whose incoming values from outside the set are one
value is that value; Tarjan, linear), which the per-use walk cannot see
because it decides each parameter before its cycle is closed. Tests:
`reducify.rs` `cut_alias_drops_outer_params` (parameter count) and
`tests/maxssa_cut.rs` (semantics through compile, re-parse and the
interpreter; a version without the "defined outside the copies" check
fails it with invalid IR).

## Tests run in place (`[workspace]`, `Cargo.lock`)

`Cargo.toml` ends with an empty `[workspace]` table, so the crate is its
own workspace root (the repo's workspace excludes `vendor/`; without the
table cargo walked up to it and refused). The lockfile, ignored by the
upstream `.gitignore`, is committed (`git add -f`) and the tests run
`--locked`: `cargo test --manifest-path vendor/waffle/Cargo.toml
--target-dir target/waffle-test`, job `unit:waffle` in `harness/gate.py`
and in `harness/quick.py` for `vendor/waffle/` changes. The backend still
builds the crate as a path dependency from the repo's `Cargo.lock`.

## `src/backend/localify.rs` — edge-copy coalescing (`PLIRON_WCOAL_EDGE (default on since 2026-11-17, `=0` off)`, opt-in)

`coalesce_edge_copies`, called by `coalesce_holes` on its precise local
interference graph before the greedy recolor: for each edge transfer
`arg -> param` (one local each, same type, the argument not a tree or a
rematerialized value) whose two local classes do not interfere, merge
the classes (union-find; the representative carries the union of the
members' interference; entry-param locals keep their index and never
merge with each other). The recolor then colors classes. The emitter
already skips a transfer between equal locals. Sound under the same
model as the recolor: transfers are emitted on their own edge, reading
every argument before writing any parameter. Counters
(`waffle::EDGE_COPIES`, `EDGE_NONINTERF`, `EDGE_MERGED`) feed the
backend's `PLIRON_WASM_COALSTATS=<file>` report. Payoff measured small:
of 24,273 edge copies in the kernel module's objects 560 pairs were
non-interfering when checked (2,801 transfers ended up between equal
locals); `mimas-compile` 406 of 19,843. Test: `tests/wcoal_edge.rs`
(rotating loop, a parameter read after the next value is computed, a
three-edge join; knob on and off through the interpreter; merging
without the interference check fails it).

## `src/backend/mod.rs` — constants in locals (`PLIRON_WASM_CONSTLOCAL=1`, opt-in)

`treeify::is_remat` rematerializes every constant at each use, and the
CLIF emitter makes one IR value per use, so a long constant is spelled
out again every time: the hashbrown group mask `0x8080808080808080` is
an 11-byte `i64.const` (542 KB of them in the 2026-11-16 dsa module,
138 KB in LLVM's). `const_locals`, run after the localifier, groups the
function's rematerialized constants by (type, bits), counts their
emitted uses (operator arguments and terminator uses), and gives a
group a new local when `n * c > c + set + n * get + 2` (the immediate
form against one `const; local.set` at function entry, a `local.get`
per use and the local's `(1, type)` declaration), best saving first so
the most profitable groups get the shortest indices. The prologue goes
before the body's first instruction: the entry dominates every use and
nothing else writes the new locals. `lower_inst` reads the local for a
mapped value. Kernel module 165,438 -> 162,902 bytes (-1.5%), timing
unchanged under `--perturb=4`. Test: `tests/const_local.rs` (long
`i64`/`i32`/`f64` constants in the entry, a loop, both arms of a branch
and an edge argument; knob on and off through the interpreter; the body
must shrink; dropping one prologue `local.set` fails it).

## `src/backend/stackify.rs` — straight-line code into a following `block` (`PLIRON_WASM_BLKHOIST (default on since 2026-11-17, `=0` off)`, opt-in)

`hoist_into_blocks`, the last step of `Context::compute`: the run of
leaves and local-only parameter transfers right before a `block` moves
to the front of the block's body, recursively, never into a `loop`.
Entering an empty-typed `block` does nothing and the moved items hold no
branch, so meaning and label depths are unchanged. Cause, confirmed on
the kernel module: `rewrite_ifs_to_brif` (`PLIRON_WBRIF`, default on)
replaces `Leaf; If` with `Leaf; block; block; br_if ..`, so a value the
leaf sets for the condition or an arm is read across the two openers
(`local.set X; block; block; local.get X`, which `wpeep` cannot fuse).
Counts on the kernel module: 1,010 such sites by default, 96 with
`PLIRON_WBRIF=0` (the merge-node openers account for few), 91 with the
knob (90 of them cross a `loop` opener, which stays). Module 165,438 ->
162,895 bytes (-1.5%). Transfers with an empty side (typed-`if` results
on the operand stack) stay put. Test: `tests/blk_hoist.rs` (a diamond
whose condition and arms read the entry leaf's value, and the same
inside a loop; knob on and off through the interpreter; with the knob no
value is parked across openers; moving the run to the end of the block
instead fails it).

## `src/backend/localify.rs` — value-level edge-copy coalescing (`PLIRON_WCOAL_VAL`, default on since 2026-12-21, `=0` off)

`coalesce_edge_copies` merges whole *locals* and refuses a pair whose
locals interfere. A local holds every value the linear-range freelist
packed into it, so an argument and its parameter usually conflict through
some other value. A counter split of the wasm bench build
(`PLIRON_WASM_COALSTATS=<file>`, now with three more columns) found 11,748
conflicting transfers. In only 162 of them was the parameter's old value
still read after the argument was defined. 3,100 conflicted through
packing. In 8,486 the argument was defined outside the predecessor.

`VInter` records value-level interference for the values on such edges,
in `coalesce_holes`'s backward walk. When a value becomes live it is
marked against every live value, a definition against every value live
across it, and sibling block params against each other. The walk is
budgeted (`VINTER_BUDGET` marks, then nothing moves). For a pair whose
locals still conflict after the local merge, `coalesce_edge_copies` then
moves the argument into the parameter's local, or the parameter into the
argument's, when no value overlapping it sits there. When each overlaps a
value in the other's local but not each other, both move to a fresh local,
which the recolor can still share. A move adds the value's overlaps to the
target's local interference, so the recolor that follows stays sound.

Wasm bench module 109,434 -> 108,023 B (code -1,411 B; the first form,
without fresh locals, 108,190). In the bench build 5,886 values moved;
1,227 pairs stay apart because the two values themselves overlap. Kernel
geomean within noise. hashmap +0.4% -> +1.8% against LLVM, repeatable, but
TurboFan's code for its closure is the same size (226 -> 223 stack
references): placement, not work. `tests/wasm/real.sh --wasm-only`: module
178,493 -> 175,574 B, run-time geomean 1.187 -> 1.176 against LLVM, no
mismatches. Test:
`tests/wcoal_edge.rs` `value_level_coalescing_keeps_semantics` (the edge
shapes plus `branchy`, whose back-edge arguments come from two
predecessors: 145 -> 133 bytes, all inputs interpreted).
`EDGE_VMOVED` counts the moves. The first default-on commit looked up a
fresh local's type with an index that could itself be a fresh local: the
backend panicked on three std/rustc_demangle functions, and pliron-wasm
emitted them as trap stubs, which no test called. Fixed the same day;
`value_level_coalescing_random_cfgs` (400 seeded random CFGs, coalescing
off against on, interpreted) fails without the fix. The wasm test scripts
now set `PLIRON_WASM_STUB_FATAL=1`.

## `src/backend/stackify.rs` — loop back edges as one `br_if` (`PLIRON_WBACKBRIF`, default on since 2026-12-21, `=0` off)

Stackify emits a loop latch `brif c, H(args), E(eargs)`, with `H` the
loop's header, as an `if` whose arm transfers `H`'s parameters and
branches back (`br H`), and whose other arm is the exit. The
`if` -> `block`+`br_if` rewrite and wpeep's threading then leave
`c; br_if E; <moves>; br 0; end`. In the wasm bench module 303 loops
were closed with `br`, against LLVM's 46. LLVM closes them with
`<moves>; br_if 0` and falls through to the exit (222 `br_if` to a loop,
ours 10).

`close_back_edges` runs on the tree before `rewrite_ifs_to_brif`. It
replaces such an `If` (the element after the latch's `Leaf`, its
condition the latch's) with `WasmBlock::BrIfMoves`, followed by the exit
arm with its labels shifted out by one. `BrIfMoves` emits the condition,
then the header-parameter transfer, then `br_if H`. A back edge on the
false side branches on `i32.eqz c`. The transfer now also runs when the
loop exits, so the rewrite is taken only when no local it writes is read
on the exit path. Identity transfers write nothing. The read set is
(1) the locals of the exit edge's arguments, following rematerialized and
tree-owned arguments to their operands' locals (`lower_inst` emits those
in place); and (2) the locals live on entry to the exit block,
`Localifier::live_in`, which localify fills when asked
(`compute_with_live_in`; one backward walk per block from
`block_end_live`, mapped through the final value -> local assignment).
An exit arm that names the `if`'s own label is left alone.

`PLIRON_WBACKBRIF_LIMIT=N` takes only the first N rewrites of the process
(bisecting). `PLIRON_WASM_COALSTATS=<file>` reports the count (last
column).

Test: `tests/wcoal_edge.rs::back_edge_brif_random_cfgs`, 1,200 random
CFGs compiled with the knob off and on and run in the interpreter with a
fuel bound. Half of them read the first loop header's parameters in every
block and on the way out. It fails at seed 28 (a loop that never ends)
without the live-in check, and at seed 24 without following
rematerialized arguments: an exit edge's `i32.xor` read the parameter
local the moves had just written.

Wasm bench module 107,379 -> 106,554 B (`br` to a loop 303 -> 50,
`br_if` to a loop 10 -> 263); `tests/wasm/real.sh` 175,574 -> 174,410 B.
Kernel and real.sh run times are within noise
(`docs/history/2026-12-21-wasm-real-size.md`).

## `src/backend/stackify.rs` — branch threading on the tree (`PLIRON_WTHREAD`, default on since 2026-12-21, `=0` off)

After the stackify rewrites, the bench module had branches to a `block`
whose `end` is directly followed by `br` (23 `br`, 85 `br_if`), or by
another `end` (69 and 113). It also had 16 `br`s that end a body and go
where the body falls through anyway. LLVM has almost none of these.
wpeep has no branch threading; its unused-block elision removes a block
once nothing names it.

`thread_branches` walks the finished tree with a frame stack. A frame's
`canon` is the outermost frame whose label is the same place as its own.
For a `block` (or an untyped `if`) that is what directly follows its
`end`, skipping empty transfers: a `br k` there gives `k`'s canonical
frame; a parent's end gives the parent's `canon` for a `block`/`if`, and,
for a `loop`, where falling off the loop goes. Anything else leaves the
frame as its own canon. A loop's label is its start and stays its own.
Every `br`, `br_if`, back-edge `br_if` and `br_table` entry then names its
target's canonical frame. A `br` that ends a body is dropped when its
target is the same place as the body's fall-through, unless the element
before it pushes values. Typed `if`s (`promote_if_results`) are opaque:
no label threads into one, and nothing inside one falls into an outer
label. Every other block type is empty, so either label sees the same
operand stack.

Test: `tests/wcoal_edge.rs::branch_threading_random_cfgs` (the 1,200
random CFGs, knob off against on). It fails at seed 0 when a loop's label
is treated as its end.

Wasm bench module 106,554 -> 105,660 B (with `PLIRON_WBACKBRIF`); tail
`br`s that only fall through 16 -> 0, `br` -> `end` 69 -> 3; real.sh
174,410 -> 172,693 B. Run time within noise.

## `PLIRON_WASM_DUPTEE` (default on since 2026-12-27, `=0` off; `src/backend/mod.rs`)

In `WasmBlock::BlockParams`, when the same value (or single non-remat local)
feeds multiple destinations on one edge, push it once and emit `local.tee`
for extra destinations and `local.set` for the last. All pushes happen
before any `local.tee`/`local.set`, so aliasing between any `from` and `to`
stays exact with 0 temps. On `ripgrep`, shrinks module size `1,933,084 ->
1,928,821 B` (`-4,263 B`) and `PikeVM::search_imp` `6,146 -> 6,058` lines
(`local.get` `1,747 -> 1,660`). Warm V8 TurboFan ARM64 output is identical
(`6,316` insns, `mov=939`). Kept opt-in.
