# Arena Conversion Guide (`PLIRON_ARENA=1`)

Per-worker bump arena built on Rust's stabilized `core::alloc::Allocator` API (`rustc 1.101.0-nightly`, no `#![feature(...)]`), implemented in [`pliron-clif-opt/src/arena.rs`](../pliron-clif-opt/src/arena.rs).

## Why this matters (measured ceiling)

On `big-vps` (`x86_64-linux`, `regex-syntax`, 2026-12-19):
- `llvm-stock`: `254.9 MiB` (`2.03 s`)
- `pliron-default`: `454.6 MiB` (`1.783×`, `2.87 s`) — matches `LD_PRELOAD=libjemalloc` default (`452.1 MiB`), confirming Linux `rustc` statically links jemalloc without exporting `_rjem_mallctl`.
- `je-decay100`: **`392.5 MiB`** (`−62.1 MiB` / `−13.7%`, `31%` of gap) at `+4.2%` wall (`2.99 s`).
- `je-decay0` / `je-narena2`: **`355.4` / `346.3 MiB`** (`−99.2` to `−108.3 MiB` / `−21.8%` to `−23.8%`, `54%` of gap) at `+12.9%` / `+13.6%` wall because of `madvise` + page-fault churn.
- A single converted region (`slotmerge::propagate`, `220935be`) moved `3.5 MiB` bumped (`0.14 MiB` peak) at flat wall (`3.11 s` vs `3.20 s`, `432.0` vs `439.3 MiB`). Capturing the `99–108 MiB` ceiling requires bulk conversion across the hot passes.

## Static conversion priority (2,419 sites in `pliron-clif-opt/src`)

Top 8 files (`1,134` sites, `47%` of `pliron-clif-opt`):

| File | Total | `HashMap` | `HashSet` | `SecondaryMap` | `Vec` |
|---|---:|---:|---:|---:|---:|
| `slotmerge.rs` | 182 | 27 | 14 | 6 | 135 |
| `licm.rs` | 175 | 117 | 52 | 0 | 6 |
| `clifpeep.rs` | 154 | 42 | 20 | 0 | 92 |
| `jumpthread.rs` | 143 | 49 | 31 | 4 | 59 |
| `punroll.rs` | 143 | 36 | 25 | 0 | 82 |
| `loadfwd.rs` | 134 | 60 | 41 | 1 | 32 |
| `loopvec.rs` | 109 | 23 | 20 | 0 | 66 |
| `slp.rs` | 109 | 15 | 39 | 0 | 55 |

(`pliron-ir-opt/src` has `752` sites; `pliron-clif-lower/src` has `325` sites.)

## Mechanical conversion idioms

1. **Scope and reset discipline**
   - `pipeline.rs` already calls `crate::arena::reset_tls()` after `stepcache::flush(&mut an)` at pipeline exit.
   - Wrap a pass entry point (or hot helper loop) with `crate::arena::with_tls(|arena| { ... })` and pass `arena: crate::arena::BumpRef<'a>` into helpers.
   - **Never** store an `ArenaVec` / `ArenaMap` / `ArenaSet` past `reset_tls()`. Returning owned data out of a pass stays on `Global`.
   - `PLIRON_ARENA=0` (default) delegates every call straight to `Global` on the same binary, making A/B checks trivial.

2. **`Vec` and `Box` (stable `core::alloc::Allocator`)**
   - Replace `Vec::new()` → `crate::arena::vec_in(arena)` (`ArenaVec<'a, T>` = `Vec<T, BumpRef<'a>>`).
   - Replace `Vec::with_capacity(n)` → `crate::arena::vec_with_capacity_in(n, arena)`.
   - Replace `Box::new(x)` → `Box::new_in(x, arena)`.
   - Replace repeated per-iteration `let mut tmp = Vec::new();` inside loops with one hoisted `let mut tmp = vec_in(arena);` plus `tmp.clear();` (see `slotmerge::propagate`).
   - On `rustc 1.103.0-nightly` (`nightly-2026-12-19`), `Vec::splice` and `Vec::drain` require unstable `AllocatorNightly`; use `insert` + `copy_within` + `truncate` instead (see `slotmerge::add_seg`).
   - For genuinely returned `Global` allocations inside a converted function, annotate the line with `// arena-return` so `arena_scratch_lint` allows it without a redundant copy.

3. **`HashMap` / `HashSet` (`hashbrown 0.17` + `allocator-api2` bridge)**
   - `std::collections::HashMap::new_in` is still gated behind `#![feature(allocator_ext)]` (`#163177`) on `nightly-2026-10-22`.
   - Replace `FxHashMap::default()` → `crate::arena::map_in(arena)` (`ArenaMap<'a, K, V>`).
   - Replace `FxHashSet::default()` → `crate::arena::set_in(arena)` (`ArenaSet<'a, K>`).
   - Both use `FxBuildHasher` and forward to the exact same `BumpArena` slab as `Vec` / `Box`.
   - Note for `loadfwd::Avail`: parameterize `Avail<'a> = ArenaMap<'a, Loc, Value>` across the pass's block walk (cloned maps stay inside the worker slab and vanish on `reset_tls()`).

4. **`VecDeque` and `SecondaryMap` (known stdlib/cranelift gaps)**
   - Neither `VecDeque` nor `cranelift_codegen::entity::SecondaryMap` accepts a custom `Allocator` stably.
   - For BFS/worklist queues: use `ArenaVec<'a, Inst>` + `let mut head = 0usize; while head < wl.len() { let i = wl[head]; head += 1; ... }` (see `slotmerge::propagate`).
   - For dense `Value`/`Inst`/`Block` side tables holding per-element `Vec`s: use `ArenaVec<'a, ArenaVec<'a, T>>` indexed by `k.index()` (replaces `N` separate heap allocations with one slab).

5. **Guardrail lint**
   - After converting a function, register `(file, fn_sig_prefix)` in `CONVERTED_FNS` inside [`pliron-clif-opt/tests/arena_scratch_lint.rs`](../pliron-clif-opt/tests/arena_scratch_lint.rs).
   - Run `cargo test -p pliron-clif-opt --test arena_scratch_lint`.

## Verification commands

```sh
cargo test -j 2 -p pliron-clif-opt --lib arena
cargo test -j 2 -p pliron-clif-opt --test arena_scratch_lint

# Telemetry (bumped MiB, max peak, alloc count, reset count)
PLIRON_ARENA=1 PLIRON_ARENA_STATS=1 PLIRON_TRACE=pliron::arena \
  rustc --edition=2021 -O --crate-type=lib --crate-name regex_syntax \
  -Zcodegen-backend=$DYLIB $RX/src/lib.rs -o /tmp/rx.rlib

# Peak RSS + wall A/B (compare against je-decay100 392.5 MiB / je-narena2 346.3 MiB)
/usr/bin/time -v env PLIRON_ARENA=0 rustc ...
/usr/bin/time -v env PLIRON_ARENA=1 rustc ...
```
