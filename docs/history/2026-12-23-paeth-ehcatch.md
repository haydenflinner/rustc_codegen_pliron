# 2026-12-23: serial Paeth unfilter, EH at a catch, CAPSAVE

Defaults after this round (aarch64): `PLIRON_SLP_REC`, `PLIRON_LDZEXT`,
`PLIRON_INLINE_EHCATCH`. Board: image **1.6232x -> 1.5218x**, tokio
**1.2418x -> 1.2236x**; the other eight popular crates and the held-out
programs unchanged.

Dispatch items from the board after the sort round: image 1.62x and
tokio 1.24x were the biggest live numbers. All numbers are exact
instructions (callgrind, aarch64-linux-musl) against LLVM unless marked
macOS.

## 1. How does LLVM vectorize a byte-serial dependency chain?

It does not. png 0.18's Paeth unfilter:

```rust
while let ([c0, c1, c2, c_rest @ ..], [p0, p1, p2, p_rest @ ..]) = (current, previous) {
    *c0 = c0.wrapping_add(filter_paeth(a_bpp[0], *p0, c_bpp[0]));
    ..
    a_bpp = [*c0, *c1, *c2];
    c_bpp = [*p0, *p1, *p2];
}
```

`a` (the left pixel) is the previous trip's output, so the chain is serial
across pixels. None of the three guesses applies: there is no arithmetic
identity, no other decomposition and no speculation. LLVM's SLP vectorizer
packs the *channels* of one pixel. With four channels (RGBA) the predictor
is one `i16x4` tree:

- `uabd`, `abs`, `cmhi`, `umin`, `bit`, `uaddw`, `uzp1`;
- `a` and `c` carried around the loop in vector registers;
- about 25 instructions a pixel, against our ~120 scalar ones.

With three channels (RGB, which the image workload decodes) LLVM packs two
lanes (an `i32x2` built from `ldr h`) and leaves the third channel scalar:
about 54 instructions a pixel against our ~90.

The insight that carries over to other code: a loop-carried recurrence
whose lanes are independent is an SLP group *across the recurrence*. Its
carried state becomes one vector block parameter, and each trip is one
vector tree.

### `slprec` (`PLIRON_SLP_REC`, opt-in at this commit)

`pliron-clif-opt/src/slprec.rs` runs right after `fuse`:

- **Shape.** The loop body is one block there, and `cur` and `prev` are
  still separate induction pointers; later steps rewrite one as the other
  plus a difference, which hides the roots.
- **Detection.** Runs of 3 to 8 consecutive `store.i8` are matched as
  isomorphic trees. The leaves are byte loads at `ptr + o + j`, constants
  and header parameters, and each group of header parameters is fed on the
  back edge by the lanes of one tree node.
- **Rewrite.** Each node becomes a 128-bit vector whose low `K` lanes hold
  the lanes, and each parameter group becomes one vector parameter. A
  `K`-byte row is read and written in power-of-two chunks: RGB is
  `ldr h` + `ins b[2]` and `str h` + `strb`, RGBA `ldr s` / `str s`.
- **Memory safety.** Loads move to the last member store. Every member
  store before a packed load must be disjoint from it: same base and other
  bytes, or distinct `noalias`/slot roots, as loopvec rules.

Two aarch64 lowering rules came with it:

- `scalar_to_vector` of a sinkable `load.f32/f64/i16` is the load itself
  (`ldr s/d/h` zero the upper lanes; was `ldr; fmov`).
- `PLIRON_LDZEXT=1`: `put_in_reg_zext32` of a plain `load.i8/i16` emits no
  `uxtb/uxth`, since `ldrb/ldrh` already zero-extend.

The `ldr h` rule rarely fires. The egraph places the pure
`scalar_to_vector` after the row's other loads, and a load crosses no other
load when lowering sinks it. So the row is `ldrh; fmov`, and `LDZEXT` is
what removes the `uxth` between the two.

Repro: `$S/pa/pa3.rs`, a 3072-byte RGB row, 400 rows, macOS instructions.

| build | 4bpp | 3bpp |
|---|---:|---:|
| LLVM | 46.9M | 52.5M |
| pliron | 85.4M | 69.3M |
| `SLP_REC=1` | 49.1M | 48.4M |

At 3bpp we are under LLVM, because LLVM leaves the third channel scalar.
The 4bpp loop is 28 instructions against LLVM's 25: two `ushll` a trip
widen the `i8`-carried parameters, which LLVM carries at `i16`.

image (popular, `SLP_REC=1`): **1.6232x -> 1.5218x** (-24.5M).
`png::filter::paeth::unfilter` was +19.37M against LLVM and is now
**-5.17M** (17.49M against LLVM's 22.67M). Every other popular crate
measured under the knob gives the same number as without it: rayon 1.0918,
blake3 1.0112, arrow 1.3107, csv 1.0972, sha2 1.2496, httparse 1.4187,
tokio 1.2418, zstd 1.1597. The step does not fire on the std or clcg
corpora, and those replays under `PLIRON_VERIFY=full` with `--check` are
clean.

Tests:

- `pliron-clif-opt/tests/slprec.rs`: 3-, 4- and 6-byte pixels, each run in
  the interpreter before and after the step on 64 row pairs, with the step
  required to fire.
- Stanza `slprec`: png's own loop at widths 3, 4, 6 and 8, output equal to
  stock under the verifier, `abs.8h` in each loop on aarch64.

`LDZEXT` alone, held-out: flat except blind-sig +0.19%. That delta is
data-dependent counts spread over bignum helpers: montgomery -7.6k,
`sub2` +11k, `mac::long` +2k. It is the program's known RNG/allocator
pattern. csv is the same with `LDZEXT=0` (571.69M) and `=1` (571.67M).

## 2. tokio: EH at a catch (`PLIRON_INLINE_EHCATCH`, default on for aarch64)

`do_call` (the closure body under `catch_unwind`) was `reject (eh)`. It
has landing pads of its own, and its call site is an invoke whose pad
*catches*. The `eh_block` rule refused because the clone's pads only clean
up: the unwinder's search phase (phase 1) would walk past this frame
without seeing the catch.

LLVM's inliner appends the site's catch clauses to every inlined
`landingpad` and turns `resume` into a branch to the site's pad. In our IR
the clause is a flag on each invoke: `st.invokes[op] = (pad, is_catch)`,
which the LSDA reads per call site (`EXCEPTION_HANDLER_CATCH`). So clause
merging is one line in `inline_call_impl`: a cloned invoke under a catching
site keeps `catch || site_catch`. At runtime:

1. Phase 1 stops at this frame, at the clone's pad, which now catches.
2. Phase 2 lands there, and the pad runs its cleanup.
3. Its `_Unwind_Resume` (already an invoke of the site's pad) continues
   phase 2 into the real catch.

Rust's personality installs a `Catch` action in phase 2 too, so the handler
frame check in libunwind holds. The emulated EH paths (wasm, TLS-flag
Windows) ignore the flag. The knob is off on wasm, where it is not
measured.

The test needed care. With std's `lang_start` on the stack, its
`catch_unwind` is an outer handler, so phase 1 succeeds there, and phase 2
then runs the clone's cleanup and resumes into the inner catch anyway. The
missing flag goes unnoticed. `tests/ehcatch` is `#![no_main]`:

- without the flag inheritance it aborts with "failed to initiate panic,
  error 5";
- with it, the output equals stock (stanza `ehcatch`: knob off and on, 1
  and 16 CGUs, verifier).

tokio: **1.2418x -> 1.2236x** (-4.99M). `do_call` (-8.86M) is absorbed
into `block_on` (+8.63M), and the glue around it goes.

Default on for an aarch64 build the same day (`PLIRON_INLINE_EHCATCH_A64`
in `DEFAULT_ON`). The evidence:

- tokio's own test suite (`crates.py --tier 2 --only tokio --deps pliron`,
  dependencies through the backend too): 2310/0, no pliron-only failure;
- held-out exact unchanged (measured together with `SLP_REC` and
  `LDZEXT`);
- every other popular crate unchanged to four digits;
- the gate is clean.

x86-64 DWARF EH should behave the same, but it is not measured; Windows SEH
`.xdata` scopes with a catch on a cleanup pad are not measured either.

Not done: guard drop glue (`reject (score)` under `DROPLIM` and
`TWOPASS_NOSAVE`, item 3) and the `Context` TLS accessor
(`reject (external)`: the body is in std, and `XCRATE_BODY` does not reach
it).

## 3. CAPSAVE verdict: real, a speed-for-speed trade, stays opt-in

`PLIRON_INLINE_CAPSAVE=1` measured tokio -1.35% against csv +0.35% and
held-out regex +0.48%. Under placement phases (`PLIRON_PLACE_PHASE`) the
cost does not move:

| | phase 24 | phase 12 |
|---|---:|---:|
| csv, CAPSAVE off -> on | 572.23M -> 574.10M (+0.33%) | same, to the instruction |
| regex, off -> on | 45,487,857 -> 45,694,236 (+0.45%) | 45,487,951 -> 45,693,971 |

So it is code, not layout (size-speed.md §6).

Remarks (`PLIRON_REMARKS`) name the sites that leave the refusal list:

- regex: `drop_glue::<Hole>` into the `Compiler::c_*` methods (102 sites)
  and `CompileClass::compile`, plus regex-syntax AST drops.
- csv: `drop_glue::<Option<String>>` into `Row::deserialize`, and
  `drop_glue::<Result<bool, csv::Error>>` into `read_record`.
- tokio (245 sites): `Option<Waker>` drops in `Notified::poll`, the oneshot
  `Sender` drop and `JoinHandle`'s `Result<Poll<..>>` drops.

The narrow predicate of size-speed.md §5 is not in the inliner's own
fields. Winners and losers are the same shape: n = 8 to 11 ops, one warm
call, lean 7 or 8, cost 27 or 28 against t = 23. In each case a wrapper
tests the variant and calls the payload's glue. What differs is the site:

- tokio's `Option<Waker>` is usually `None` just after a `take`, so the
  inlined test folds;
- regex's `Hole` and csv's `Option<String>` hold an unknown variant, so
  inlining adds the test and keeps the call, and the hot `Compiler` and
  `read_record` bodies grow.

The predicate that would separate them is "the site knows the
discriminant": `inline_cost::ref_consts` already tracks the constant bytes
a site stores into a slot it passes by reference (`SPECREF`). Give the
savings back only where that folds the glue's guard. Not done: CAPSAVE
stays opt-in. In size-speed.md terms it is not a size trade at all, but a
speed-for-speed one with the cost and benefit in different site contexts,
not in different callee shapes.

## Review these

- blind-sig +0.19% under `LDZEXT` (RNG/allocator pattern, accepted).
