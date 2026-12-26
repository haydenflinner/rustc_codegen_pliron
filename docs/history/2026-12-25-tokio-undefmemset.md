# 2026-12-25: tokio, re-measured; the undef memset

Coordinator item 2 of the tail: tokio's poll machinery. Re-measured on
main at `af6ce1dc` (FLAGDUP/NEGSHL default on) before attributing.

## 1. What the campaign already bought

callgrind exact, aarch64-linux-musl, `irdiff.py --iters 1 --sub`:

| when | tokio exact |
|---|---:|
| 2026-12-22 popular attribution | 1.242x |
| 2026-12-23 `PLIRON_INLINE_EHCATCH_A64` | 1.2236x |
| `af6ce1dc` (this morning's main) | 1.2179x (+59.93M) |
| `PLIRON_UNDEFMEMSET` (this note) | **1.1962x** (+53.97M) |

The step from 1.2236x to 1.2179x came from unrelated work in between
(SMALLSLOT, FLAGDUP: -0.05M).

The largest rows at `af6ce1dc`:
- drop glue `ptr/mod.rs:853`: +10.4M (ours 17.79M, LLVM 7.36M).
  - `drop_glue::<ResetGuard>`: 162,866 calls from
    `drop_glue::<Result<ResetGuard, AccessError>>`, 20 instructions each.
  - `drop_glue::<[Waker]>`: 225,602 calls from `add_permits_locked`,
    about 13 each.
- `memset`: +5.5M (LLVM 0). It made 112,801 calls, all from
  `Semaphore::add_permits_locked`.
- `core.rs:338/347` (`TaskIdGuard` TLS): +2.5M each.
- the coop budget TLS lines; `mem::replace` +2.3M.
- `context::defer`: its TLS sequence equals LLVM's, but LLVM tail-calls.

## 2. The undef memset

`WakeList::new()` is `[UNINIT_WAKER; 32]` (512 bytes). rustc_codegen_ssa
(`rvalue.rs`, `is_entirely_uninit_const`) writes an all-uninit repeat as
`bx.memset(dest, const_undef(i8), size)`. Our builder lowered that as a
real fill. LLVM deletes a store of `undef`. Leaving the bytes as they were
is one of the values `undef` allows.

`PLIRON_UNDEFMEMSET=1` (`src/builder.rs` `memset`): a non-volatile memset
whose fill byte is `ConstVal::Undef` emits nothing. `=0` restores the
fill, which is also sound.

Results:
- tokio exact 1.2179x -> **1.1962x**: `memset` -5.50M, and
  `add_permits_locked` -0.45M (no call setup).
- Output checksums of all eight popular crates are equal to the default's.
- rayon, sha2, csv, httparse and blake3 binaries are byte-identical.
- zstd +281 (`build_table_from_probabilities`), arrow 0.
- Held-out exact, every program within 5k: blind-sig -4.5k, regex -2.8k,
  protobuf +245, json +160, the rest under 20.

Stanza `undefmemset`:
- output equal to stock at `-O` and opt-level 0, both knob settings;
- on aarch64, `List::new` (a `[MaybeUninit<u64>; 32]` and a length) is
  the length store alone. Without the knob it has eight `stp q` stores,
  and the check fails.

## 3. Next

- the drop glue rows (`ResetGuard` 20 instructions a call; `[Waker]`
  called with an empty or short slice);
- the TLS rows.

## 4. Flip

Default on (`DEFAULT_ON`), `PLIRON_UNDEFMEMSET=0` off. The numbers are
those of §2. Popular and held-out were measured with the knob on top of
`af6ce1dc`'s default.

## 5. `drop_glue::<[Waker]>`: partinline through the glue's own slot

`add_permits_locked` called `drop_glue::<[Waker]>` 225,602 times, twice
a call: `WakeList`'s drop and `wake_all`'s guard. Every call had an empty
slice, so each one was a frame, four callee saves, `cbz len` and their
undo: 13 instructions, 2.93M in all. LLVM inlines it. Our inliner kept the
call (`cost=106 t=34`).

`partinline` (default on) copies a kept drop glue's entry guard in front
of the call. It refused this one at rule 1. Before sroa, a slice's drop
glue keeps its loop counter in its own alloca:

```
entry:  alloca; alloca; store 0 -> cur; br header
header: c = load cur; icmp eq c, len; cond_br return, body
```

The store is not a pure guard op.

`PLIRON_PARTINLINE_SLOT=1` (`guard_of_multi`):
- A store of a known value to one of the callee's own allocas records it.
- A load of the same slot and type reads the recorded value. Nothing is
  copied for either: a constant becomes a `Const` step, anything else a
  `Bind`.
- Any other use of such an alloca is not a known operand, so it refuses
  the guard.
- `guard_of_multi` already follows a jump into a block with other
  predecessors (the loop header): it binds the first visit through this
  edge's arguments.

The copied guard is `if len != 0 { call }`.

Results:
- tokio exact 1.1962x -> **1.1847x**: `drop_glue::<[Waker]>` -2.93M,
  `add_permits_locked` -0.23M.
- The other seven popular crates are equal to the instruction, and all
  checksums are equal.
- Held-out:
  - regex -17.9k (`drop_glue::<[Literal]>` and other slice glue);
  - html -0.6k;
  - blind-sig +65.9k (+0.22%). `montgomery` and `sub2` are byte-identical
    between the two builds, and the delta sits in the allocator: placement
    noise, accepted;
  - the rest within 1.5k.

Stanza `partslot`:
- a counting `Drop` type in a `WakeList`-shaped container, lengths 0 to
  19, two drop loops;
- output equal to stock with the rule off and on, at 1 and 4 CGUs, `-O`
  and opt-level 0;
- the `[D]` glue's guard must be copied into `release` (no copy without
  the rule).

## 6. `ResetGuard`: CAPSAVE re-measured, still a trade

The `ResetGuard` call that callgrind charges to `raw::poll::<..>` is really
in `Context::run_task` (the call site is `0x545ac`, `run_task+0x15c`; the
caller name comes across `poll`'s tail call). The site:
`drop_glue::<Result<ResetGuard, AccessError>>`, `n=10 lean=7 cost=27
t=12`, the guard in a local slot.

`PLIRON_INLINE_CAPSAVE=1` on today's main:
- tokio 1.1962x -> 1.1823x (-3.84M);
- csv +2.28M (+0.40%: `Row::deserialize` +1.21M, `read_record` +1.07M,
  spread over the body);
- held-out: regex +0.011% (it was +0.48% on 2026-12-23), blind-sig
  +0.050%, json -0.016%, the rest flat.

csv still pays for it, so it stays opt-in. The `run_task` site does not
know the `Result`'s variant either, so "the site knows the discriminant"
(2026-12-23 §3) does not separate this winner from csv's losers.

## 7. Flip

`PLIRON_PARTINLINE_SLOT` default on (`DEFAULT_ON`), `=0` off; the numbers
are §5's. Not run: the crates matrix (same as the `UNDEFMEMSET` flip).

## 8. The TLSDESC `mov`

On today's main (`cdd177e3`, `PLIRON_INLINE_SLOTFLOW` default on) tokio
is 1.1889x. SLOTFLOW added +1.14M over §5's 1.1847x, and csv +1.34M.

`TaskIdGuard::enter` is 18 instructions to LLVM's 17. The difference is a
`mov x20, x0` after the TLS sequence. Our ELF TLSDESC pseudo-instruction
ended in `add x0, x0, tmp`, its result fixed in x0, and the address is
needed past a call (the lazy-init path). In tokio, 17 of the 40 sequences
are followed by such a `mov`: 746k executions.

`PLIRON_A64_TLSOUT=1` (vendored, `ElfTlsGetAddrOut`): the last `add`
writes any register but x0 and `tmp`.

Results:
- tokio exact 1.1889x -> **1.1860x** (-0.79M);
- the other popular crates are equal to the instruction (five
  byte-identical), and checksums are equal;
- held-out is flat (blind-sig +0.049%, protobuf +0.004%, the rest within
  0.002%).

Test `aarch64_tlsout.rs`: the result register is not x0, no `mov` follows,
and both accesses use the result register. It fails without the knob.

## 9. Flip

`PLIRON_A64_TLSOUT` default on (`!= "0"`; listed in the `DEFAULT_ON` doc
comment), `=0` off. The numbers are §8's.

## 10. The frame record on `RestoreOnPending::drop`'s early return

`<RestoreOnPending as Drop>::drop` ran 5.72M against LLVM's 3.72M. It
returns at once on 440k of its 560k calls (the budget is unconstrained),
and on that path ours was:

    stp x29, x30, [sp, #-16]!; mov x29, sp
    ldrb w13, [x0]; ldrb w14, [x0, #1]; tbz w13, #0, ret
    ...
    ret: ldp x29, x30, [sp], #16; ret

LLVM's path is `ldrb; cbz; ret`. Shrink-wrapping is already on (since
2026-11-17; AGENTS called it opt-in, corrected now), and it had moved
the `x19`/`x20` saves past the `tbz`. But it keeps the frame record at
the entry: `gen_prologue_setup` there, `gen_epilogue_frame_only` at a
return before the save block.

`PLIRON_SHRINKWRAP_FRAME=1` (vendored, opt-in) moves the frame record
to the save block too, and a return outside it becomes a bare `ret`. No
new analysis is needed: the save block dominates every block that needs
the frame (calls, stack, fp/lr), so the blocks outside it are already
frame-free.

Added conditions:
- no fp or lr allocated in those blocks (`PLIRON_X30` hands lr to
  regalloc);
- no pointer authentication (the entry signs lr);
- no stack arguments (a bare return pops nothing).

The unwind information stays exact at every call, all of which are under
the save block. As with the callee saves, a block laid out after the save
block but not dominated by it is described with the frame pushed. Only an
asynchronous unwind in that block would read the description. The stanza's
new `unwind.rs` panics below the save block and catches the panic above
the function; the drop of a local that lives there runs.

Results:
- tokio exact 1.1860x -> **1.1741x** (-3.28M): `drop` and its drop glue
  fell from 5.72M + 1.58M to below the table's 1.45M floor;
- the other seven popular crates are equal to 0.01M, and checksums are
  equal;
- held-out: pulldown -12.8k, protobuf +1.3k, blind-sig +1.1k, regex -0.6k,
  the rest within 400.

Test `aarch64_swframe.rs`: the entry does not push, the early return is a
bare `ret`, and the unwind information builds. It fails without the knob.

Still open on that path:
- one `ldrb w14, [x0, #1]` ahead of the branch. Lowering reads the whole
  `Copy` `Budget` (`self.0.get().0.is_some()`), and loadfwd answers the
  closure's later load of byte 1 from that dead load, so the load comes back
  to life ahead of the branch. Deleting dead loads before forwarding
  (`PLIRON_LF_DEADSRC`, being measured) leaves it in the slow arm.
- A function that needs only the frame record (it calls but has no callee
  saves) does not reach shrink-wrapping at all: `pliron_shrink_wrap` bails
  on `clobber_size == 0`.

## 11. `=2`: a frame that is the record alone

A function that calls but saves no callee-saved register has a frame
record and nothing else. `pliron_shrink_wrap` bailed on it at once
(`clobber_size == 0` and no frame storage: nothing to move), so the
record stayed at its entry. `PLIRON_SHRINKWRAP_FRAME=2` lets such a
function through and moves the record. When the split is refused (fp/lr
allocated before the save block), the function stays out.

Results, against `=1` (§10):
- popular: zstd 329.74M -> 328.01M (1.1304x -> **1.1245x**; ruzstd's
  `encode_offset` -0.85M, its callee `encode_literal_length` left the
  table's top), the other seven equal to 0.01M, checksums equal;
- held-out exact: html -84.0k, protobuf -56.0k, pulldown -40.5k, blind-sig
  -21.3k, regex -2.4k, compression -87, json +390, blake3 -4.

Against today's default (TLSOUT, §9), `=2` is:
- tokio -3.28M (1.1860x -> **1.1741x**) and zstd -1.73M;
- held-out: pulldown -0.115%, html -0.091%, protobuf -0.092%, blind-sig
  -0.066%, regex -0.007%, json +29, compression -182, blake3 -2.

Test `aarch64_swframe2.rs` (a call with no value live across it). It fails
under `=1`. The `shrinkwrap` stanza has `=2` legs and `unwind.rs` at 0, 1
and 2.

## 12. Flip

`PLIRON_SHRINKWRAP_FRAME` defaults to `2`. `=1` is the first mode and `=0`
keeps the record at the entry. It is listed in the `DEFAULT_ON` doc
comment. The numbers are §11's.

## 13. The payload `ldrb` ahead of the branch (`PLIRON_LOADSINK=1`)

With §12, `drop`'s early path is `ldrb w13, [x0]; ldrb w14, [x0, #1]; tbz
w13; ret`. LLVM's is `ldrb; cbz; ret`. The second load feeds only the
slow arm's store, through `x19`.

Deleting dead loads before loadfwd (`PLIRON_LF_DEADSRC`, tried and
dropped) fixed a repro where the early load was dead until loadfwd
forwarded the closure's reload from it. Tokio's own load is not dead:
measured, tokio +0.04M and the others flat.

What does fix it: move a `notrap` load that only one successor's region
reads to the top of that successor, when nothing between the load and
the branch writes memory. `guardsink` (opt-in, measured as a loss in
2026-11) already walks every `brif` block that way, but moves pure values
as well. Step `loadsink` (`PLIRON_LOADSINK=1`) runs its walk for loads
alone. On the repro, `drop` becomes `ldrsb; tbz; ret`, with the payload
load in the arm.

Measured on the popular crates, against the §12 default:
- As first written, loads inside loops included: tokio -0.39M, but zstd
  +3.24M and csv +2.23M. Most of it was split `ldp` pairs. zstd's
  `BitReaderReversed::refill` read `ldp x1, x2, [x0]`; with one load sunk
  that became two `ldr`s on the path that reads both.
- A load with a pair partner in its block now stays: same base, same
  4/8/16-byte width, offsets one width apart. zstd was still +2.61M:
  spill traffic in `encode_sequences`' loops (`ldur` +4.4M).
- Branch blocks inside loops are now skipped as well: tokio -0.79M
  (1.1741x -> **1.1712x**). csv, arrow, rayon, sha2, httparse and blake3
  are equal. But zstd is +0.57M: `encode_sequences` saves and restores one
  more callee-saved pair per call (`ldp` +563k, `stp` +445k).

That is a trade (no trading gains), so `PLIRON_LOADSINK` stays opt-in,
measured mixed. Tests in `loadsink.rs`: the pair rule and the loop rule.

## 14. `isb` inline (`PLIRON_A64_ISB`)

`core::hint::spin_loop` on aarch64 is `llvm.aarch64.isb`. It went to the
asm stub `__pliron_llvm_aarch64_isb` (`isb; ret`), so a function that might
spin was a non-leaf. A spin-wait (`while a.load() < n { spin_loop() }`)
saved x19-x21 and a frame record around it. `PLIRON_A64_ISB=1`: the call
is the CLIF op `a64_isb` (vendored: nullary, `other_side_effects` like
`fence`, a memory fence for alias analysis, one `isb` on aarch64). The
repro's `wait` is now a 13-instruction leaf (was 22 with the frame).

tokio's `list::Rx::pop` was the motive: 150k calls per copy, ten registers
saved on each, and its only calls looked like the `isb` stubs. It turns
out not to be a leaf even so: the block-reclaim path also calls
`drop_glue::<Box<Block>>`, inside the same loop as the fast path, so the
loop's values stay in callee-saved registers (nine now). tokio
322.94M -> 322.83M (1.1741x -> **1.1737x**). The other seven popular crates
are equal. Every held-out program's `.text` is byte-identical: their spin
loops are in the stock-built std. Stanza `a64isb`, which fails with the
knob off: `spin_n` keeps its call.

The per-function table makes Rx::pop look worse than it is. LLVM's single
copy runs 300k calls at 29 instructions each. Ours runs as two copies at
about 44, and the difference is mostly the prologue (9 saves against 4).

Measured but not taken: `drop_glue::<ResetGuard>`, 20 instructions per
call against LLVM's 18 (its `Drop::drop` also saves three registers for
the cold dtor-registration call). The +3.26M row is a naming difference:
LLVM's symbol is `<ResetGuard as Drop>::drop`.

## 15. LL/SC loops in allocated registers (`PLIRON_A64_ATOMFREE`)

The popular crates run on aarch64-linux-musl, whose baseline has no LSE:
every atomic RMW and compare-exchange is Cranelift's `AtomicRMWLoop` /
`AtomicCASLoop` pseudo-instruction (`ldaxr; op; stlxr; cbnz`). Upstream
pins its operands to x24-x28 and hard-codes those registers in emission.
All five are callee-saved, so a function with one atomic saved five
registers and built a frame record around it. tokio's
`<wake_by_val::DropRef as Drop>::drop` is a `fetch_sub` and a test: 20
instructions, LLVM's 9. tokio has 564 such loops, arrow 6,177, rayon 279.

`PLIRON_A64_ATOMFREE=1`: emission reads the allocated fields (under the
fixed constraints they are x24-x28, so `=0` emits the same bytes), and the
operands are plain uses and early defs. Every def then differs from every
use and from the other defs, which is all the loop needs: the status
register of `stlxr` must not be its data or address register, and the
address and operand must survive a retry. The 128-bit loops keep their
fixed pairs. `DropRef::drop` is 9 instructions, a leaf.

tokio 322.83M -> **305.67M** (1.1737x -> 1.1113x), checksums equal. The
top rows: `list::Rx::pop` -1.80M, `wake_by_val` -0.86M, `DropRef::drop`
-0.74M, `add_permits_locked` -0.34M, `poll_acquire` -0.34M,
`Arc<Handle>::wake` -0.30M, `AtomicWaker::register_by_ref` -0.30M. The
other seven popular crates are equal to the hundredth of a million (their
loops are not hot). Held-out: html -72.6k, blind-sig -29k (its noise is
about that), regex -5.1k, the other five within 20 instructions. Apple
targets have LSE (`ldaddal` etc.) and do not change.

Stanza `a64atomfree`: every RMW op at every width, compare-exchange strong
and weak, four threads, checked against stock rustc with the knob off and
on and LSE off and on; on an aarch64 host the `-lse` object's `drop_ref`
must have an `ldaxr` and no x24-x28 (fails with the knob off).

Default on (`=0` off) in the next commit: the vendored read is `!= "0"`,
named in the `DEFAULT_ON` doc comment.

Measured on the way and not taken:

- `PLIRON_INLINE_LEAN=16` on aarch64 (the drop glue tokio calls where LLVM
  inlines: `ResetGuard`, `DropRef`, `Acquire`, lean 8-16): tokio -3.58M,
  csv -1.60M, arrow -0.90M, protobuf -750k, but zstd +0.82M and
  compression +60.6k. zstd's loss is `compress_block`'s histogram loop
  (563k trips, a call inside): with one more inlined wrapper `sp + 0x4080`
  no longer has a callee-saved register and is rebuilt every trip
  (`mov x16, #0x4080; add x2, sp, x16; add x0, x2, x0, lsl #3`), +3
  instructions a trip. `=8` keeps the zstd loss (+0.85M) and loses tokio's
  win: the culprit wrapper is lean 8 or under. Capping the caller's size
  did not help (the size is the scan's, early), nor did denying a far slot
  address the rematerialization weight discount (zstd 328.83M either way).

## 16. Indexed frame bases stay hoisted (`PLIRON_REMAT_SADDR_IDX`)

Found while chasing the `PLIRON_INLINE_LEAN=16` zstd loss (§15). The
histogram loop in `compress_block` (`counts[byte] += 1` after a call per
sequence, 845k trips) keeps its base `sp + 0x4080` in x26 at the default
and folds it: `ldr x0, [x26, x30, lsl #3]`. With one more wrapper inlined
the base is rebuilt every trip: `mov x16, #0x4080; add x2, sp, x16; add x0,
x2, x0, lsl #3`. The CLIF shows why: after `slotmerge` every use block has
its own `stack_addr`, and the late egraph merges them (18 -> 3 at the
default) but rematerializes a frame address into each block that uses it
(`PLIRON_REMAT_SADDR`, since 2026-10-27). The elaborator refuses to clone a
remat value into a deeper loop, except a loop that calls
(`PLIRON_REMATCALL`: one cheap op next to a call beats the value's trip
across it). That exception was written for one-instruction values; a frame
address that is an indexed base costs the frame `add` (two instructions past
4 KiB) plus the address `add`, every trip. Which side of the exception the
loop landed on followed the egraph's merge order: the default build merged
the copy into the hoisted one, the LEAN build did not.

`PLIRON_REMAT_SADDR=0` (all frame addresses kept): zstd -0.83M, csv -0.26M,
regex -197k, compression -121k, but protobuf +476k, pulldown +176k,
blind-sig +100k. Not a default.

`PLIRON_REMAT_SADDR_IDX=1`: a `stack_addr` whose consumer is an `iadd` of
two computed values is priced like a two-instruction constant by the loop
rules (`keep_c2`'s path), so it stays hoisted. zstd 328.01M -> **326.89M**
(1.1245x -> 1.1207x): `compress_block` -1.13M, one other function +8k. The
other seven popular crates equal (tokio +0.01M). Held-out: compression
-63.8k, blake3 +6.1k (`compress_chunks_parallel`, `compress_parents_parallel`:
their stack arrays' bases now hold callee-saved registers across short
loops, one more `stp`/`ldp` a call; accepted), blind-sig +27k (allocator
rows: `alloc_slot`, `nontrivial_free`), the rest within 1.4k. Test
`aarch64_remat_saddr_idx.rs` (fails with the knob off: `add x20, sp, #16`
in the loop). Default on for an aarch64 build in the next commit
(`pliron_aarch64_knob`); x86-64 not measured, where a rematerialized base
folds into `[rsp + i*8 + off]`.

With it, `LEAN=16` (plus a cold-site exclusion, `PLIRON_INLINE_LEAN_WARM`,
measured and not committed: tokio -3.41M) still costs zstd +0.54M: a
vectorized fill loop in `MatchGenerator::add_data` loses its 16-way unroll
(512 B a trip -> 64 B) once the function grows, and `compress_block` +0.28M.

## 17. `PLIRON_IDIOM_PASSTHRU`, `PLIRON_INLINE_LEAN_WARM`, `PLIRON_INLINE_LEAN_A64=16`

The fill loop of §16 is `v[len..len + n].fill(0)` from `Vec::extend_with`,
which `LEAN=16` inlines into `add_data`. LLVM makes it a `memset`; our
`loopidiom` bailed ("exit args"), loopvec took it, and the vector loop had
two shapes depending on what `indvars` had done first:

- default: the counter became a pointer (`base` was live past the loop, so
  `evicts_base` let it convert), loopvec kept the pointer bound, and
  `punroll` unrolled the 64-byte body 8 times: 22 instructions per 512 B;
- `LEAN=16`: `base = ptr + (len << 3)` is computed in the loop body (licm
  hoists it, but only after `indvars`), `indvars` stepped `i * 8` with no
  base, `ivelim` could not drop `i`, loopvec emitted a countdown loop (`n -=
  8; cbnz`), and `punroll` reads only up-counting tests: 4 instructions per
  64 B, +0.92M.

(Moving such a base to the preheader before `indvars` was tried and is not
committed: with the base invariant, aarch64's amode rule keeps `[base, i, lsl
#3]` and nothing converts; zstd unchanged.)

Why loopidiom bailed: lowering passes the values the loop never changes
through the arms' own params, `brif c, body(a, b, c), exit(a, b, c)`, and
the latch passes `body`'s params back. `param_kinds` called the header params
`Other` (the latch argument is not the param itself), so the exit edge's
arguments were not invariant; and the exit block read another header param
directly, a "loop def in edge arg". `cparm` removes both, but after the first
`loopidiom` (the case `PLIRON_IDIOM2` covers when nothing else intervenes;
here loopvec did).

`PLIRON_IDIOM_PASSTHRU=1` (`loopidiom` only; loopvec and revnorm keep the
plain classification): a latch argument that is a copy of the param through
body-block params whose every incoming edge passes one value (at most four
deep, loops of at most 64 blocks) counts as the param; an outside read of an
invariant header param is allowed and rewritten to the entry value on
conversion (the entry argument dominates the header, so every block it
dominated). The fill is a `memset`, LLVM's form: musl's `dc zva` loop, 3.0M
instructions on both sides, against 2.03M for our unrolled stores. Alone:
zstd 326.89M -> 327.20M, csv +0.21M (one `mov x26, x1` per record in
`csv_core::Reader::read_record`, a register choice next to a call; the memset
list of the csv crate is the same, the conversions only happen a step
earlier), the other six popular crates and the eight held-out programs
unchanged; std corpus no function changes, clcg 49 functions, -1,944
instructions (`vec![x; n]` fills). Test `idiom_passthru.rs` (fails with the
knob off).

`PLIRON_INLINE_LEAN_WARM=1`: no lean waiver at a site that cannot reach a
`return` (§16's exclusion).

All three (`PASSTHRU=1 LEAN=16 WARM=1`) against main (exact, per iteration):

| crate | main | all three |
|---|---|---|
| tokio | 305.67M (1.1113x) | **302.25M (1.0989x)** |
| csv | 572.49M | 571.36M |
| arrow | 181.10M | 180.84M |
| httparse | 119.64M | 119.62M |
| zstd | 326.89M | 327.43M (+0.54M) |
| rayon, sha2, blake3 | | equal |

Held-out exact against `PASSTHRU` alone: protobuf -0.806%, html -0.327%,
regex -0.245%, json -0.215%, pulldown -0.039%, blind-sig +0.017%, blake3 and
compression flat. zstd's +0.54M is the memset (+0.31M, LLVM's instruction
count for that fill) and +0.23M from `LEAN` itself (`compress_block` and the
wrappers it now holds): accepted (logged here). The aarch64 names (`PLIRON_IDIOM_PASSTHRU_A64`,
`PLIRON_INLINE_LEAN_A64`, `PLIRON_INLINE_LEAN_WARM_A64`) are read when the
plain ones are unset and are default since the next commit
(`DEFAULT_ON`, `DEFAULT_VALUES`); x86-64 and wasm not measured (x86-64 keeps
`PLIRON_INLINE_LEAN_X64=32`). Crates matrix not run for the flip.

## 18. The coop budget guard through a `gep` (`PLIRON_PARTINLINE_SLOTGEP`)

What is left of tokio's gap after §17 (1.0989x, +27.2M a iteration), by
mnemonic against LLVM: `sturb` +8.6M (9.84M against 1.25M), `ldur`/`stur`
to the stack +9.6M/+8.7M (but `str` to the stack -7.6M), `cmp` +8.0M, the
LL/SC pairs +6.2M/+6.0M (LLVM calls the outline atomics). The byte stores
are frame bytes (`[sp]`, `[sp, #1]`, `[sp, #2]`, `[sp, #8]`, `[sp, #9]`) in
`batch_semaphore::Acquire::poll`, `PollFn::poll` (mpsc `recv`) and
`chan::Rx::recv`: tokio's coop `Budget` (`Option<u8>`, two bytes) and the
`RestoreOnPending` built from it, kept in memory because their address goes
to `drop_glue::<RestoreOnPending>` (inliner: cost 38 against 34, lean 18).

The glue is called 451k times and returns at once every time
(`made_progress` set the budget to `None`): `ldrb; ldrb; tbz; ret`. It is
drop glue whose entry test is a guard, but partinline refused it:
`Cell::get` copies the budget into a two-byte temporary before sroa, and
the test reads the tag back from it (`store tag, t; store v, gep t, 1; load
t; trunc; icmp`). §5's slot rule takes stores and loads of the alloca
itself; the `gep t, 1` was an unknown operand (`rule 7`; the trace now
prints the op that refused it).

`PLIRON_PARTINLINE_SLOTGEP=1`: a `gep` of an own alloca with constant
indices is an own pointer at (alloca, byte offset); stores and loads key on
that pair, and a store drops every entry of its alloca whose bytes it
overlaps (a load must find the same offset and type). Nothing is cloned for
them. tokio exact 302.26M -> 299.69M (1.0989x -> 1.0896x): `poll_acquire`
-5.87M, `drop_glue::<RestoreOnPending>` -1.80M, `Acquire::poll` +2.48M (the
copied guards). The other seven popular crates equal to the instruction;
held-out exact blind-sig -19.4k, protobuf +339, regex +177, json +124, the
rest within 10. Stanza `partslotgep` (a `Restore(Cell<Option<u8>>)` with a
`try_with` body: output equal to stock off and on, 1 and 4 CGUs, -O and
opt-level 0; the guard is copied into `poll2`; keying every `gep` at offset
0 changes the output).

## 19. Lean wrappers the two-pass rescore refused (`PLIRON_INLINE_LEAN_TP`, measured mixed)

After §18 the hottest coop call is `drop_glue::<Poll<RestoreOnPending>>`,
200k calls from mpsc `recv`'s `PollFn::poll`: `Result::unwrap_or` drops its
unused default `Poll::Ready(RestoreOnPending(None))`. The glue is 9 raw ops,
8 lean, one call. The raw score passes (cost 28), so §17's lean waiver,
which runs only where the raw score failed, never looks at it; two-pass
mode 2 then rescores it against its scaled threshold (23) and refuses.

`PLIRON_INLINE_LEAN_TP=1` runs the wrapper test after a mode-2 refusal too.
It takes 91 sites in tokio, all drop glue (`Option<Waker>`, the
`Poll`/`Result` coop wrappers, `MutexGuard`, `Notified`, ...): tokio exact
299.69M -> 297.30M (1.0896x -> 1.0809x); the other seven popular crates
equal to the instruction. Held-out exact: html -133.5k (-0.145%), blind-sig
-37.7k (-0.12%), json -5.7k, but regex +134.2k (+0.30%:
`drop_glue::<[Inst]>` +153k under `c_utf8_seq`) and pulldown +89.8k
(+0.19%: `scan_containers` no longer goes into `parse_block`, whose growth
budget the new inlines took: -1.98M there, +1.95M in the call). Not a
default under "no trading gains". `=2`, only where `ref_consts_in` sees
constants passed by reference (the default built in a slot), takes nothing
on tokio: the site is past the `match`'s join. Next: charge these inlines no
growth (they replace a call with a test), or decide them with the caller's
known slot bytes after the join.

`=3`: only where the site's first argument is a caller alloca of at most
16 bytes. The tokio win is that the glue's argument, a 3-byte
`Poll<RestoreOnPending>` (or a 16-byte `Option<Waker>`), stops escaping, so
sroa splits it and the byte stores go; regex's `Hole` (32 bytes) and
pulldown's sites fall outside. tokio exact 297.30M (1.0809x, as `=1`); the
other seven popular crates equal to the instruction; held-out exact against
§18: blind-sig +26.5k (+0.087%, within its build-to-build noise: its hot
functions are allocator and RNG paths), json -5.4k, protobuf -288, the rest
within 140. Read on aarch64 as `PLIRON_INLINE_LEAN_TP_A64` when the plain
name is unset (x86-64 has its own lean waiver, `LEAN_X64=32`, not measured
with it). Stanza `leantp` (the `unwrap_or` site; output equal to stock at
0, 3 and 1).
