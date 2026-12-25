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
