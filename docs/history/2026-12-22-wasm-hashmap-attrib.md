# 2026-12-22 — wasm `hashmap`: the gap was the resize, not the probe loop

The wasm `hashmap` kernel ran +1.7..+2.1% behind LLVM in every perturbed
copy. No recent flip explained it: the earlier follow-up switched twelve
off one at a time, and none moved it more than 0.4%
(`2026-12-22-final-macos-verification.md`). Older PARITY tables had it at
1.037x and 1.045x. On native the kernel is 0.970x instructions and 0.984x
cycles. The gap is wasm-only.

Kernel (`bench/benches/hashmap.rs`): 300 rounds. Each round is
`HashMap::with_capacity(1024)`, then 5,000 xorshift `entry().or_insert`,
then `get(i * 977)`. The map grows past its capacity, so `reserve_rehash`
runs three times per round.

## Method: executed wasm ops

1. Patch the rounds constant from 300 to 3 (`i32.const 300` is `41 ac 02`;
   write `41 83 00` in the body with the kernel's name).
2. Run `wasm-interp X.wasm -r k_hashmap -a i32:1 --trace`.
3. Charge each traced op to a function through a call/return stack.

This is the method from `2026-12-21-wasm-strwork-div64.md`, with
per-function charging added.

| | ours (`45ff3ce7`) | LLVM |
|---|---:|---:|
| total | 16.50M | 14.71M (ours +12.2%) |
| main loop | 11.05M (kernel closure, all inlined) | 10.26M (`hashmap::run` 6.13M + `rustc_entry` 4.13M) |
| `reserve_rehash` | 5.44M | 4.45M |

The main-loop excess of +0.79M is almost all `local.get`/`set`/`tee`
(+0.64M). The rest:
- `load8_u` + extend, +30k each;
- `i64.ne` against `eqz`.

V8 removes locals in register allocation, so op counts overstate them.
The resize's +0.99M is different: its excess includes real memory and
ALU work.

Hypotheses from the dispatch:
- **(a) Group-load width.** Ruled out. Both sides load 8-byte groups as
  `i64` (no SIMD128 in this build on either side).
- **(b) The ctz bitmask idiom.** Ruled out. The idiom is the same; ours
  differs by a few `eqz`/`ne` per hit.
- **(c) Branch layout of the probe hit.** Ruled out. The main loop
  differs in locals, not in branches.
- **(d) black_box.** Ruled out. The harness is the same on both sides.

## Cause

hashbrown's `reserve_rehash` calls `rehash_in_place(&self.table, &hasher
as &dyn Fn, ..)` when the table can rehash in place, and a resize loop
otherwise. `rehash_in_place` is 591 ops and has a single caller.

- **LLVM** inlines `rehash_in_place`. The `&dyn Fn` becomes a direct call,
  and the `make_hasher` closure is SROA'd.
- **Ours** keeps it a call. The inliner remark is `cost=591 t=160 reject
  (score)`. Wasm's single-caller mode `PLIRON_INLINE_ONCE_WASM=3` refuses
  a callee with a loop into a caller that has loops.

Because of that call, the closure's address escapes:
- slot `ss1` holds `&ss2`;
- slot `ss2` holds the `&RandomState`.

The resize loop beside the call then does this for every element:
- loads `ss1 -> ss2 -> k0/k1`, and `self.ctrl`;
- recomputes the key-only start of SipHash: 29 `rotl` per element against
  LLVM's 25. LLVM hoists three `rotl`s and the key loads out of the loop.

The `&RandomState` param already had a frozen extent. Once the slots are
gone, the key loads hoist.

`reserve_rehash` per op, 3 rounds:

| op | ours | probe-inlined | LLVM | ours−LLVM | probe−LLVM |
|---|---:|---:|---:|---:|---:|
| local.get | 1,364,451 | 1,283,796 | 1,071,887 | +292,564 | +211,909 |
| local.set | 265,121 | 216,750 | 37,042 | +228,079 | +179,708 |
| i64.const | 649,761 | 536,904 | 539,209 | +110,552 | −2,305 |
| local.tee | 599,205 | 550,836 | 698,308 | −99,103 | −147,472 |
| i64.xor | 486,144 | 405,534 | 405,533 | +80,611 | +1 |
| i32.load | 64,554 | 30 | 18 | +64,536 | +12 |
| i64.rotl | 467,712 | 419,346 | 403,218 | +64,494 | +16,128 |
| i64.load | 99,105 | 66,858 | 66,866 | +32,239 | −8 |
| total | 5,441,408 | 4,909,212 | 4,446,412 | +994,996 | +462,800 |

Inlining `rehash_in_place` brings these to LLVM's counts:
- the pointer chase (`i32.load` +64.5k to +12);
- the key loads (`i64.load`);
- the SipHash constants and xors.

What is left in the resize is mostly locals (+244k net). There are also
about 13 small ALU ops per element: `eqz`, `i32.sub`, `wrap`. LLVM uses
`load8_s` and `ne` there.

## Probes

All probes use `PLIRON_INLINE_PROBE`, which now takes a comma list.

| variant | ops (3 rounds) | `reserve_rehash` | module | hashmap vs LLVM (perturb=8) |
|---|---:|---:|---:|---:|
| base | 16.50M | 5.44M | 101,294 B | +2.2% [1.5..2.7] |
| probe `rehash_in_place` | 15.95M | 4.91M | 100,015 B | +0.4% [−0.1..0.7] |
| probe `rehash_in_place,fallible_with_capacity` | 15.99M | 4.96M | | |
| probe `fallible_with_capacity` alone | 16.57M | | | |
| `PLIRON_INLINE_ONCE=1` | | 4.91M (main 10.23M) | 101,867 B | (costs tokenize/sieve, known) |

## Fix: `PLIRON_INLINE_ONCE_DEVIRT`

The rule applies in single-caller modes 3-5. Mode 3 is wasm's default.
Native's mode 1 has no loop rule, so the knob changes nothing there.

The rule: a single-caller callee with a loop may go into a caller with
loops when both of these hold:
- the site lies outside the caller's loops;
- the site passes a constant function or vtable address to a param that
  feeds the callee's indirect call.

That is the case where inlining turns a `dyn` call into a direct one and
lets SROA take the closure.

Two details were needed to make it fire:
- **`callee_info` computes `dvirt` only for the model and bonus paths.**
  In wasm's small mode neither applies. It now computes `dvirt` whenever
  the knob is on.
- **The vtable reaches the site through a block parameter, with no
  defining op.** `reserve_rehash_inner` is inlined into `reserve_rehash`
  in the same round, and the inliner passes the callee's params as
  block arguments. `const_fn_arg` follows a block parameter while every
  predecessor passes the same value (the existing `arg_src`), through
  casts, to a `Sym` constant or an `addressof`.

Results with the knob on:
- the module is byte-identical to the `rehash_in_place` probe: 100,015 B
  against 101,294 B;
- only the rehash family changes: the other diffs are one-byte call-index
  LEB shifts;
- the body dies, since it has a single caller.

`node bench/wasm/run.mjs llvm base dv --perturb=8`, all kernels:

| kernel | base | ONCE_DEVIRT |
|---|---:|---:|
| hashmap | +2.1% [1.0..2.6] | **0.0% [−0.8..0.3]** |
| every other kernel | | within its interval (fib's is the usual bimodal 97% upper end) |
| geomean | 0.891 | 0.892 (fib's bimodality) |

`tests/wasm/real.sh --wasm-only`:
- module 163,598 B with the knob off, 163,162 B with it on (−436 B);
- no mismatches;
- times within noise (wordfreq, a `HashMap` user: 1.06 to 1.05).

Not measured: the dsa module. It was not built this round.

## Checks

- Test
  `inline_once_devirt_takes_a_looping_callee_whose_vtable_is_constant_at_the_site`
  (`pliron-ir-opt/tests/carbon_toml_syn.rs`) covers four cases:
  - knob off: the callee stays;
  - constant vtable through a block parameter: inlined;
  - vtable loaded from memory: stays;
  - site inside the caller's loop: stays.

  The test fails when the block-parameter step of `const_fn_arg` is
  disabled.
- `harness/quick.py`: green.
- `harness/gate.py --full` with the flip: green, 168 jobs.

## Commits

1. Opt-in knob, test, and comma-list `PLIRON_INLINE_PROBE`.
2. The flip: `PLIRON_INLINE_ONCE_DEVIRT` added to `DEFAULT_ON`. The
   default build's kernel module equals the measured one.
