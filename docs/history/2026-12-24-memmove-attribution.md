# 2026-12-24: the 26G `memmove` in `memcpyopt` is a frame-pointer artifact

Follow-up to `2026-12-24-constfactor-memfwd-shape.md`, item 3 of its
"Next" list. That note charged 26.4G instructions of `memmove`/`memcpy`
to frames under `memcpyopt` (polars_core, x86-64 Linux, big-vps, `perf
record --call-graph fp`). **That copy does not exist.** `memcpyopt`
makes about 0.2G instructions of copies. Copies across the whole compile
come to at most about 28.6G (a cost model that overstates small copies),
spread over hundreds of sites. The site with the most calls, the step
cache's postcard serializer, is worth less than run-to-run noise once it
is removed (A/B below). No copy site is a compile-time lever.

## Why the profile was wrong

- glibc's `memmove`/`memcpy` keep no frame pointer. rustc's std and
  jemalloc are built without frame pointers too.
- The fp unwinder takes the return address from a copy's first frame and
  then follows whatever `rbp` the leaf left. That `rbp` is the last
  frame-pointer frame of *some* caller on the thread. `memcpyopt`'s
  walkers (`reached_after`, `dst_reader_scan`, `base_walk`) are deep and
  long-running, so their frames were often the ones found.
- `--call-graph dwarf` could not name a caller for 22G of the 29.5G in
  total (the stack copy is too short for these deep stacks).

## Method: an `LD_PRELOAD` copy interposer

- `mmprof.so` wraps `memcpy`/`memmove`. The real functions come from
  `dlsym(RTLD_NEXT)`, and a `ready` flag set in the constructor holds
  off the wrapper until then. Build it with `-O2 -fno-builtin
  -fno-tree-loop-distribute-patterns`, without `string.h`; otherwise gcc
  turns the wrapper's own loops back into `memcpy` calls.
- It uses initial-exec TLS for the recursion guard; global-dynamic TLS
  crashed.
- Stack words are read through `process_vm_readv` with a per-thread page
  cache. `pthread_getattr_np` allocates inside jemalloc and deadlocked.
- Attributing each call:
  - When the direct caller is in the backend `.so`, the wrapper walks
    frame pointers.
  - Otherwise it scans up to 256 stack words for return addresses into
    the backend mapping. It finds that mapping by parsing
    `/proc/self/maps` without `malloc`. Scanned frames are approximate:
    a stale word can name a function that no longer has the frame.
- Each call adds its count and bytes to a lock-free table keyed by
  (return address, two caller frames). A destructor writes the table to
  a file per process.
- Cost model for the table below: 25 instructions per call plus one per
  16 bytes. This overstates small copies; see the A/B below.

## Result (polars_core, one compile)

- 900M copy calls move 97 GB, which the cost model puts at about 28.6G
  instructions. The whole compile is 2,068G `instructions:u`.
- **`memcpyopt`: about 7.9M calls and 0.41 GB, roughly 0.2G
  instructions.**
- Largest sources by calls (stack-scan attribution, approximate):

| source | calls | note |
|---|---|---|
| postcard serializer in `stepcache` (`stencil_hash`'s `to_extend`, `store`'s `to_allocvec`) | ~206M | one `memcpy` per serialized field: postcard 1.1.3's `ExtendFlavor` is `extend(b.iter().copied())` |
| `pliron::irbuild::cloning::clone_operation` | 23.5M | |
| `fmt::write` under `lower::fn_worker` (number printing, `mul_digits`) | ~37M | symbol and name formatting |
| `RawVec::grow_one` reallocs | 13.2M | 243 B average |
| btree `eval` (regalloc2) | 11.4M ×2 | |
| `clifpeep::rekey` `RawVec` growth | 8.8M reallocs | 2.3 GB |
| `loadfwd` per-block `RawTable::clone` (`lin_form`, `pre`, `widen_narrow_load_pairs`) | 7.3M | 6.0 GB, the largest by bytes |

- Stack scanning also produced impossible callers: `xorcancel::run`
  appears "under" `core::fmt::write`, but it formats nothing. Treat the
  scanned rows as leads only.

## Tried: a postcard flavor without per-field `memcpy` (no measurable gain, not committed)

`stepcache::FastVec` serializes into a `Vec<u8>`. A slice of up to 16
bytes is written with one or two overlapping fixed-width stores after a
single `reserve(16)`. Longer slices use `extend_from_slice`. Both
`stencil_hash` and `store` use it. The bytes are postcard's: the unit
test `fast_flavor_writes_postcard_bytes` checks tuples with fields of 0
to 47 bytes against `postcard::to_allocvec`, into fresh and prefilled
buffers.

polars_core, cold step cache, objects hashed:

| run | `instructions:u` | hash |
|---|---|---|
| base | 2,068.54G | 5d67f82f33c9f157 |
| FastVec | 2,066.86G | 5d67f82f33c9f157 |
| base | 2,068.69G | 5d67f82f33c9f157 |
| FastVec | 2,069.05G | 5d67f82f33c9f157 |
| FastVec | 2,066.87G | 5d67f82f33c9f157 |
| base | 2,066.97G | 5d67f82f33c9f157 |
| FastVec | 2,068.39G | 5d67f82f33c9f157 |
| base | 2,067.84G | 5d67f82f33c9f157 |
| FastVec | 2,069.59G | 5d67f82f33c9f157 |

- Means: base 2,068.01G (4 runs), FastVec 2,068.15G (5 runs). The runs
  spread over about 2.7G.
- So the change saves nothing that 2,068G can show. The 206M calls are
  mostly small, and a glibc `memcpy` of a few bytes costs nearly what the
  inline stores do. The flat 25-instructions-per-call model overstates
  small copies.
- The change is not committed: unsafe code with no measured gain.
- This is also an upper bound for every other row of the table: the
  largest call count in the compile is worth less than run-to-run noise.
- What is left of the copy cost is bytes, not calls: `loadfwd`'s `Avail`
  clones, 6 GB. Making them cheaper is the dense-state redesign, not a
  copy fix.

## What this means for `memcpyopt` and `loadfwd`

- `memcpyopt`'s own profile is its walks, not copies. The walks were
  already measured at 3.3 steps per op (previous note).
- In `loadfwd`, the copies are the per-block `Avail` clones, 6 GB in
  7.3M calls. That is part of the dense-state cost of the "18 entry
  touches per instruction" in the previous note, not a separate item.

## Root-bucketed kills: how much is exact (item 2 of the dispatch)

Measured on the clcg corpus (aarch64 replay), using only per-root and
exposed-entry counts:

| kill | retains | provably no-op | entry visits saved |
|---|---|---|---|
| store to an `iso`/`ncc` root | 533k | 183k | 2.95M of 8.38M |
| other stores | 787k | 110k | 0.93M of 9.19M |
| calls | 1.24M | 801k | 0.27M of 4.77M |

- Skipping a retain that removes nothing is exact: the table and its
  iteration order stay as they are. That saves about 19% of retain
  visits, but it needs per-root counts kept next to `Avail` through every
  insert, clone, compare and meet. On the 15.5G of `retain` that is
  about 3G, roughly 0.15% of the compile, before the cost of keeping the
  counts.
- Visiting only same-root and exposed entries would save about 54%. It
  is not exact as it stands:
  - Removing keys one by one leaves different EMPTY/DELETED control
    bytes than `retain` does, so hashbrown's iteration order changes.
  - `loadfwd` has nine `av.iter().find_map` first-match scans (loads,
    PRE, `widen_narrow_load_pairs`) whose answer depends on that order.
  - An exact version first needs those scans made order-independent,
    for example by taking the smallest key that matches. That changes
    the output, so it would be a separate commit, gated and checked
    with `clif-check codegen` hashes.
- Not built this round.

## `cparm` incremental facts (item 3)

Not started. The shape is unchanged from the previous note: each round
rebuilds `facts_cfg`, `web_nf_facts` and `canon_map_facts` for the whole
function, and `apply_param_drops` runs a whole-function
`resolve_all_aliases`.

One trap for an incremental version: `alias_dirty` cannot be trusted as
a change signal, because the parser's `make_value` path does not set
it.
