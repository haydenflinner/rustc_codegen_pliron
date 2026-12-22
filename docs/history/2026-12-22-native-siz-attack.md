# Native SIZ: the attack plan from the genus table (2026-12-22)

The plan comes from `2026-12-22-native-siz-genus.md`. Its items, in order:
same-CGU identical bodies (LLVM's `MergeFunctions`), entry alignment, dead
internalized globals. The deep projects (the memcpy expansion genus, the
regalloc move census) are scoped at the end.

Sizes are `__text` bytes of the eight sizgenus inputs (release dylib,
`PLIRON_STEPCACHE=0`, `harness/sizgenus/b.py`), on macOS aarch64.

## 1. `PLIRON_MERGEFN`: MergeFunctions at emission

**What LLVM does for rustc.** `rustc_codegen_llvm` declares every
function `unnamed_addr` (`declare.rs`: "Function addresses in Rust are
never significant, allowing functions to be merged"). It runs LLVM's
`MergeFunctions` pass with `-mergefunc-use-aliases` when
`sess.merge_functions()` is `Aliases` (the target default, `-Zmerge-functions`)
and the objective is speed or size (opt-levels 2, 3, s, z; not 0 or 1:
`rustc_codegen_ssa::back::write::ModuleConfig::merge_functions`). With
`unnamed_addr` and aliases enabled, LLVM aliases any merged function, its
address taken or not, exported or not. In the LLVM objects of the genus
study: regex-automata 119 aliases, syn 131, serde-json 24, all at one
address as `external` (`T`) symbols (`key_must_be_a_string` in
`serde_json::ser` and in `serde_json::value::ser`, for example).

So the address-taken question has the same answer as in stock rustc: two
Rust functions may share an address (`std::ptr::fn_addr_eq` documents
it), and a program comparing function pointers already sees merged
functions under stock rustc. Restricting merging to functions whose
address is never taken would have kept 0.95 KB of the 30.7 KB (regex-automata
160 B of 16.8 KB): the duplicates are exported (`T`, regex-automata 12.9 KB)
or reached through vtables and function pointers (3.6 KB).

**What we do.** `lower.rs`, phase (C), before any body goes into the
object: `merge_plan` keys each compiled function by everything that reaches
the object (`merge_key`):

- the bytes;
- the alignment;
- every relocation: offset, kind, target and addend;
- the unwind instructions and frame layout;
- the call-site table (return addresses and exception handlers), from
  which `eh::add_function` builds the FDE and the LSDA.

Equal keys merge. The first function in emission order keeps its body, and
the others become alias symbols on it
(`ObjectModule::define_function_alias`, a new vendored cranelift-object
API: same section, value and size; applied in `lower_to_object` before
`finish`). An alias keeps no FDE and no DWARF subprogram. Its addresses are
the target's, so the unwinder finds the target's FDE, as with LLVM's alias.

As in LLVM's `FunctionComparator`, a relocation to the function itself is
written `SELF`, and a relocation to a function already merged is written as
its target. The plan is a fixpoint: callers of merged functions merge in
the next round (`wrap_a`/`wrap_b` in the test), and so do recursive
functions that differ only in calling themselves (`fib_a`/`fib_b`). Each
round is one linear pass over the CGU's code. The merged set only grows,
and the loop stops at the first round that adds nothing (at most 6
rounds).

Restrictions:

- Only `Local`, `Hidden` and `Export` symbols merge, on both sides. A
  preemptible (weak) or COMDAT body can be dropped at link time, and an
  alias into it would go with it.
- ELF and Mach-O only (COFF untested).
- Not with hot-reload thunks (`PLIRON_HOT`, one thunk per function).
- Only when `State::merge_fns` (rustc's setting) is true:
  `-Zmerge-functions=disabled` turns it off, and so does `-O1`.

**Test.** Stanza `mergefn` (`tests/mergefn/main.rs`). Output is pinned by
stock rustc with the knob off, on, on with 4 CGUs, and on with
`-Zmerge-functions=disabled`. In the 1-CGU object, these pairs must share an
address:

- two trait impls, called directly and through vtables;
- two functions with a landing pad (unwinding through either still runs
  the guard);
- two `#[no_mangle]` exports;
- `fib_a`/`fib_b`;
- two wrappers around two merged leaves.

`call_a`/`call_b` (the same code calling different functions) must not
share an address, and no pair may under `-Zmerge-functions=disabled`. With
the relocation target left out of the key, the stanza fails: `call_b`
returns `call_a`'s values. An aarch64-linux-musl build (ELF, rust-lld)
runs in docker with the same output, and its symbols share addresses the
same way.

**Size** (`__text` bytes):

| input | base | MERGEFN | delta |
|---|---:|---:|---:|
| regex-automata | 656,578 | 635,018 | -21,560 (-3.3%) |
| syn | 699,144 | 679,364 | -19,780 (-2.8%) |
| serde-json | 81,900 | 75,212 | -6,688 (-8.2%) |
| regex-syntax | 248,414 | 245,734 | -2,680 |
| num-bigint | 172,952 | 171,564 | -1,388 |
| aho-corasick | 154,152 | 153,096 | -1,056 |
| miniz-oxide | 44,844 | 44,764 | -80 |
| gimli | 50,312 | 50,312 | 0 |
| total | | | **-53,252** |

That is more than the genus table's 30.7 KB. Part of the difference is the
entry pad ahead of each dropped body. Most of it is that `icf.py`
undercounts: it compares disassembly text, and objdump labels a body's own
branch targets with the body's name, so two identical serde-json
`serialize_str` instances (502 lines each, identical byte for byte) read
as different there. The fixpoint adds syn -1,440 and serde-json -528 over
the single pass.

**Speed.** Identical code is folded, so only placement can move. Exact
callgrind counts, `harness/placement.py heldout` (2 placement copies):
html-rewriter -61, regex -15, pulldown-cmark -3, rust-json -528
instructions (`memcmp` and the allocator); nop counts are unchanged and
every delta is inside the placement spread.

**Validation.** `harness/gate.py` with `PLIRON_MERGEFN=1`: 162 jobs pass
(both the single-pass version and the fixpoint). `harness/crates.py --tier 2`
with `PLIRON_MERGEFN=1` (the fixpoint): 34 crates, no pliron-only failure.
Default on since 2026-12-22 (`25e69425`); the gate passes with it on by
default.

## 2. `PLIRON_FNALIGN_LOOPONLY`: entry alignment only where a loop needs it

**Why we pad entries.** The aarch64 `function_alignment()` prefers 16
bytes because the loop-head pads are buffer-relative: a pad aligns a
loop head to 16 only if the function starts on 16. A 16-byte pad did not
ask for it (only wider pads called `require_alignment`); it relied on the
preferred entry alignment. LLVM's aarch64 code has no entry pad. The genus
table puts 26.9 KB of entry gaps ahead of functions that have no padded
loop.

**Change** (vendored Cranelift, opt-in, aarch64):

- The preferred alignment is 4 under `PLIRON_FNALIGN_LOOPONLY=1`.
- A 16-byte loop-head pad calls `require_alignment(16)`, so a function
  with a pad still starts on 16.
- Constant pools and the 64-byte line rule already raised `min_alignment`
  themselves.
- x86-64 is unchanged: its preferred alignment stays 16, as LLVM's x86
  code has.
- With the knob off the build is byte-identical (the pad's request equals
  the preferred alignment): base `__text` equal on all eight inputs.

**Test.** Stanza `fnalign` (aarch64). Under the knob, compile `tests/std`
and check three things:

- every function holding a pad `nop` starts on 16;
- at least one function does not;
- the program runs.

With the `require_alignment` change reverted, 8 of the 14 padded functions
start off 16 and the stanza fails.

**Size** (`__text` bytes):

| input | base | FNALIGN_LOOPONLY | delta |
|---|---:|---:|---:|
| syn | 699,144 | 688,716 | -10,428 |
| regex-automata | 656,578 | 648,854 | -7,724 |
| regex-syntax | 248,414 | 245,790 | -2,624 |
| aho-corasick | 154,152 | 152,328 | -1,824 |
| serde-json | 81,900 | 80,736 | -1,164 |
| num-bigint | 172,952 | 172,380 | -572 |
| gimli | 50,312 | 49,884 | -428 |
| miniz-oxide | 44,844 | 44,596 | -248 |
| total | | | **-25,012** |

**Exact counts.** Exact callgrind counts on all eight held-out programs,
4 placement copies: every total delta is inside the placement range, and
nop counts are unchanged (entry pads never execute). Only blind-sig moves,
with +0.076% non-nop against a base spread of 0.19%: its allocator and RNG
noise. An entry pad never runs, so exact counts cannot see a cost. A cost
would show up only as fetch alignment in cycles.

**Cycles: a placement trade, so not flipped.** `harness/placement.py`'s
phase copies mask this knob. `PLIRON_PLACE_PHASE` starts every function at
64n+P on both sides, so only copy 0 compares the real layouts (the first
4-copy run reads as all-placement for that reason). New option
`--phases 0,0,0,0`: four random function orders (ld64 `-order_file`) of
each side's real layout. Held-out macOS cycles, median over the four
orders against base's own range:

| program | median | paired | verdict |
|---|---:|---|---|
| rust-compression | -0.96% | -1.70% [-4.14..+0.08] | win (outside base range) |
| rust-html-rewriter | -0.81% | -0.39% | placement |
| blake3-scalar | -0.74% | -0.61% | placement |
| blind-sig | -0.70% | -1.31% | placement |
| regex | +0.06% | -0.03% | placement |
| pulldown-cmark | +0.08% | -0.55% | placement |
| rust-protobuf | +1.48% | +1.44% [-0.91..+2.93] | placement |
| rust-json | +1.67% | +1.57% [+0.58..+3.08] | **loss** |

Mean over the eight: about 0.

The kernels, one real layout each (`--copies 1`, 11 rounds), are mixed
both ways:

- varint +5.0%, sortw +0.95%;
- strwork -2.4%, nbody -1.7%;
- the rest within ±0.8%.

Their hot loops are padded and aligned either way.

The Pareto read is about 1% of `__text` on the inputs (syn -1.5%,
serde-json -1.4%, regex-automata -1.2%) against single programs moving
±1.5% in cycles, one each way outside noise. That is a trade, not a pure
win. It stays opt-in (memory rule: don't trade wins).

A refinement to try first: keep the 16-byte entry for small leaf
functions (the ones called from loops). rust-json's loss is the place to
look, with `bench/heldout/ab.py rust-json pliron fa:PLIRON_FNALIGN_LOOPONLY=1
--prof` across link orders.

x86-64 is not touched: its preferred alignment stays 16, as LLVM's x86
code has.

## 3. Dead internalized globals: object-only, not mechanical here (not done)

**What the 7.8 KB is.** regex-automata has 119 such bodies (7,500 B in
the current build). All are `private external` (hidden) generic instances
that no object of the crate references, other than through their own FDE:
`Vec::spec_from_iter` over regex-syntax's range types, btree
`move_to_slice`/`slice_insert`, `copy_from_slice_impl`, hashbrown's
`new_uninitialized`. Each was placed in one home CGU because other CGUs
used it. Those CGUs then got an `xcgu` copy (internal) and inlined it, so
the home body lost its last caller. LLVM's crate-local ThinLTO
internalizes such symbols and GlobalDCE deletes them.

**It does not reach a binary.** rustc links Mach-O with `-dead_strip` and
ELF with `--gc-sections` (`rustc --print link-args`, both targets), and our
ELF functions have sections of their own. An unreferenced hidden body is
already dropped at link time. The 7.8 KB is object bytes (the card's SIZ
counts object `__text`) and the compile time spent on dead bodies, not
size in what ships.

**Why it is not mechanical in this backend.** Deciding that a home body is
dead needs every CGU's final references. Those are not known until the
other CGUs have run IR-opt. `xcgu-home` (`inline::home_copies`) turns a
copy that inlining left called back into a declaration of the home
definition. That happens in each CGU's parallel IR-opt, so CGU B's
reference to the home body in A appears or disappears after A has started.

The CGU pool has one cross-CGU edge by design: the xfacts merge, where a
CGU waits only on *lower* ordinals, which keeps the parallel output
byte-identical to the serial path. A home CGU would have to wait on every
ordinal, higher ones included, before lowering. That is a crate-wide
barrier, and it holds every CGU's IR in memory at once: MEM is the
card's other weak axis.

**What could get some of it cheaply.** These are untried; each needs its
own measurement.

- *Internalize at partition time.* A hidden home definition whose users
  in other CGUs all receive copies becomes `Internal` in its home CGU,
  and `dead_fns` strips it there. For that symbol, `xcgu-home`
  conversion must then be refused. That costs the copies-to-home
  benefit (blind-sig's `SmallVec::extend`) exactly where it applies, so
  the rule needs a size/speed read per crate.
- *A post-pass over the written objects* (a linker's `-dead_strip` on
  each crate's object set). Dropping a body from a written Mach-O or ELF
  section means moving code, relocations, symbols, FDEs, the LSDA and line
  tables. That is a linker, for bytes the real linker already drops.

Recommendation: leave it. It does not change shipped binary size, and
both routes cost more (compile memory, or a speed trade, or a linker)
than 0.2-1% of object bytes is worth.

## 4. Beyond: the two deep projects (scoped, not built)

### The regalloc call-argument move genus

A static census over every `bl`/`blr` (`mov` into x0-x7 inside the call's
block, classified by the source register). These are new numbers, not the
genus table's ablation:

| regex-automata | calls | arg copies | x0-x7 → x0-x7 | from x8-x18 | from x19-x28 | from x30 |
|---|---:|---:|---:|---:|---:|---:|
| LLVM | 8,130 | 4,612 (18.4 KB) | 274 | 705 | 3,633 | 0 |
| pliron | 7,448 | 6,601 (26.4 KB) | 1,424 | 526 | 4,296 | 355 |

serde-json: LLVM 693 copies (85 shuffles), pliron 971 (338 shuffles, 63
from x30).

We make fewer calls and more copies. The excess (+8.0 KB on regex-automata)
breaks down as:

- **x0-x7 → x0-x7 shuffles, +4.6 KB.** This is the largest part. The
  typical shape (btree `insert_recursing`, 96 sites of `mov x0, x3`):
  ```
  add x3, x26, #0x8        ; the call's first argument
  add x0, x20, #0x1        ; a temporary, read once on the next line
  add x1, x2, x0, lsl #3   ; second argument
  mov x0, x3
  bl  ...
  ```
  A short-lived temporary took x0, which the call needs a moment later, so
  the argument was built elsewhere and copied. LLVM gives the temporary a
  scratch register.
  First step: in regalloc2's register probe order, a bundle that ends
  before a fixed use of `r` in the same block should prefer any free
  register other than `r`, and the argument's bundle should take its
  fixed-use hint. Static census first: how many shuffles have their
  target register occupied only by a value that dies before the call.
  Then a knob.
- **Copies from x30, +1.4 KB.** `PLIRON_X30=3` makes the link register
  allocatable. A value in x30 dies at every call and is copied out first.
  These copies may be replacing spills, so they need their own A/B
  before anyone calls them waste.
- **Copies from callee-saved registers, +2.6 KB.** Values that live
  across the call are copied in both compilers; ours has 663 more with
  fewer calls. That is the live-across-call allocation, not coalescing.

The regalloc lane owns this (standing priority).

### The `memcpy` expansion genus (24%, 56.7 KB on four crates)

Scoped on 2026-12-21 as B5 (`2026-12-21-pgo-size-scoping.md`): a private
helper calling convention. Arguments go in fixed scratch registers and
nothing else is clobbered, so an out-of-line copy costs about 2
instructions at the site instead of about 7. Every runtime-size copy could
then go out of line for a little speed. It needs three things:

- a vendored Cranelift calling convention on three targets;
- helper bodies written against it;
- fixed-register operands in lowering.

That is about a week, with regalloc and unwind work.
`PLIRON_MEMFAST_STRIDE` (default on since 2026-12-21) took the slice that
needed no convention. The rest is a speed trade until the convention
exists. Nothing new here: the register-argument shuffle above would also
cut the cost of today's helper calls.
