# Why pliron is vendored

Vendored from upstream pliron at the revision in `vendor/PLIRON_REV`, built
with its `llvm-sys` feature off. The changes are a memory-layout rewrite for
compile time and peak memory. Each is marked `PLIRON:` in the source
(`grep -rn PLIRON: vendor/pliron` lists them all); by theme:

- **Context-global pools** (`src/operation.rs`, `src/basic_block.rs`,
  `src/context.rs`): an operation's results, operands, successors and
  regions, and a block's arguments, are `(offset, length)` spans into flat
  pools on the `Context` instead of per-op `Vec`s. `PoolIter` re-borrows a
  span without allocating; whole-list rewrites (`replace operands`, rebuild
  results/successors) append a fresh tail span.
- **Intrusive use lists** (`src/value.rs`, `src/context.rs`): uses live in a
  Context-wide arena of 20-byte `UseSlot`s (align 4; split `u32` `user_op`
  halves + `slot_gen: u32` reconstructing `use_uid = (slot_gen << 32) | idx`) with a
  free list; a definition's uses are a linked list through that arena.
- **Dense links and dispatch** (`src/linked_list.rs`, `src/context.rs`):
  next/prev pointers of the op and block lists move to 20-byte dense side
  tables (`NodeLinks`, align 4; `tag_hi: u32` + split `u32` `next`/`prev`
  halves with `hi == 0` as `None`); `op_kind` is a dense table giving each
  op's concrete-type dispatch pair and `TypeId` without a hash lookup.
  `ContainsLinkedList::{extend_vec, collect_vec}` borrow the dense link
  table once per walk instead of once per hop.
- **Interned attributes** (`src/attribute.rs`, `src/builtin/attributes.rs`,
  `src/builtin/given_names.rs`, `src/builtin/ops.rs`,
  `pliron-llvm/src/ops.rs`): attribute dictionaries hold `AttrInstId` handles
  into `Context::attr_store`, deduplicated on hash and equality (closer to
  MLIR's uniqued attributes). Interned attributes are immutable; an edit
  clones, mutates and re-interns.
- **Compact locations** (`src/location.rs`): `Location::Dbg(u32)` indexes
  the embedder's debug-location table (`State::dbg` here), so every op is
  stamped without allocating; ops and blocks store a pointer-width tagged
  `CompactLoc` (`AtomicPtr<Location>`, strict provenance: null = `Unknown`,
  odd = inline `Dbg` when `i <= usize::MAX >> 1`, nonzero even = boxed
  `Location`, falling back to boxed `Dbg` above `usize::MAX >> 1` on
  32-bit/wasm32 hosts and lazily promoting inline `Dbg` on `&Location`
  borrow via `loc(&self) -> &Location` for upstream 0.20 compatibility while
  `dbg_loc()` / `loc_owned()` avoid boxing).
  8 bytes on 64-bit (`Operation` 72 → 64 B, `BasicBlock` 104 → 96 B).
- **0.20.0 rebase sync point (2026-12-27)**: rebased onto upstream `v0.20.0`
  (`435536c8611af34c48c8f73d78e77894a05d103d`): kept all flat-pool /
  intrusive use-list / dense-link / interned-attr / fast same-context
  cloning patches while adopting upstream `RegionBranchOpInterface`,
  `ToLLVMOptions` DWARF debug info (`pliron-llvm/src/llvm_sys/debuginfo.rs`),
  reference-based `loc(&self) -> &Location`, `Value::get_parent_block`, and
  cross-context cloning (`clone_*_into_context`).
- **Dense side tables** (`src/cols.rs`, new module): `Vec`-indexed maps and
  sets keyed by arena ordinals, with `retain`. `rustc_codegen_pliron`'s
  `State` tables (`ColMap`) are built on them. Opt-in
  `PLIRON_COLMAP_HASH=1` (`cols::set_compact`) switches newly created tables
  to a power-of-2 open-addressed Fibonacci-hash `Vec<u64>` index (`hslots`,
  packing `(ord << 32) | (1 + pos)` so misses never chase `ents`) with
  backward-shift deletion, shrinking `State`'s sparse `idx` overhead while
  preserving ordinal iteration order and stale-key semantics.
  `iter_unordered` and `values_unordered` expose dense storage order for
  unordered collectors.
- **Cloning** (`src/irbuild/cloning.rs`): value and block maps use dense
  ordinal tables up to a span limit, hash maps beyond it. `clone_blocks_into`
  reuses scratch `result_types`/`successors`/`operands`/`block_ops` buffers,
  stores `(src_op, new_op)` flat (skipping per-block `Vec`s and phase-3
  `lookup_op`), and copies raw `op_attr_pool` spans via `extend_from_within`
  instead of cloning `AttributeDict`s.
- **Interface casts** (`src/utils/trait_cast.rs`): the registered
  `(from, to)` pairs can be enumerated, so interface `TypeId`s are
  precomputed once.
- **Vec-backed small-map spill** (`src/utils/table.rs`): `SmallMap`'s
  spill backing is a plain insertion-ordered `Vec`, not an indexmap —
  attribute dictionaries (the only use) reach a handful of entries at
  most, so linear scans beat hashing string keys outright, and promotion
  is one small allocation with no indexmap machinery. Iteration order
  (insertion order) and swap-remove semantics are unchanged.
  `VacantEntry::insert` promotes in two phases so no borrow spans the
  spill reassignment — NLL problem-case-3, which only rustc >= 1.101
  accepts; stable builds reject the direct form. The measurement-only
  `PLIRON_ATTR_STATS` machinery is `std`-gated so the `no_std` build
  stays clean.
- **No-alloc interning hits** (`src/attribute.rs`, `src/type.rs`):
  attribute and type interning look up the intern tables before boxing
  the value, so a hit (97% of lookups on real code) neither allocates
  nor drops.
- **Slice op constructors** (throughout `src/builtin/`, `pliron-llvm/`):
  `Operation::new` and op constructors take `&[...]`/impl-`AsRef` slice
  arguments instead of `Vec`, so call sites with empty or small fixed
  operand/result/successor lists don't allocate.
- **Arena pre-sizing** (`src/context.rs`): `Context::reserve_ir`
  pre-reserves the op/block arenas and flat pools; the embedder sizes it
  from the CGU's mono-item count.
- **Span-pool compaction** (`src/context.rs`): at a pass boundary
  `Context::compact_ir_pools` rebuilds each flat span pool with only the
  entries live spans still reference, rewriting span offsets but not the
  entries' order or contents, with `+(total / 64).max(64)` headroom so
  post-compaction tail passes do not immediately double every pool.
  Empty spans can carry stale nonzero offsets;
  they receive `off = 0` immediately in a single arena pass, skipping sorting
  and rebuilding entirely when all non-empty spans are already packed in order
  (`sort_unstable_by_key`, no separate `span_keys` allocation).
  The embedder invokes it under `PLIRON_IRCOMPACT=1`.
- **Cross-context replication visibility** (`src/operation.rs`,
  `src/attribute.rs`, `src/basic_block.rs`): `Operation::concrete_op_info`
  and `ConcreteOpInfo` are pub, `attr_get`/`attr_intern` are pub, and
  `BasicBlock::label()` is exposed — the access
  `pliron-ir-opt/src/xclone.rs` needs to rebuild a body in a destination
  `Context` (`PLIRON_XCGU_SHARE`). Read-only or interning-only; no
  semantics change.
- **Bulk block dealloc** (`src/basic_block.rs`): `BasicBlock::erase_dead`
  frees a block and its contents when the caller already dropped every
  use (the inliner's `erase_body`), skipping `erase`'s second
  `drop_all_uses` and per-op use scans.
- **Boxed `BasicBlock::attributes`** (`src/basic_block.rs`,
  `src/builtin/given_names.rs`, `src/irbuild/{cloning,equivalence}.rs`,
  `src/irfmt/outlined.rs`): `Option<Box<AttributeDict>>` (8 bytes inline
  instead of a 48-byte `SmallMap`; allocates only when a block has
  attributes, saving 40 bytes per `BasicBlock` slot).
- **Compact `op_kind` table** (`src/context.rs`, `src/operation.rs`):
  replaces `Vec<(u64, ConcreteOpInfo)>` (32 B/slot) with parallel
  `op_kind_tags: Vec<u64>` + `op_kind_ids: Vec<u16>` (10 B/slot) indexing
  a small per-`Context` `op_kind_table` of `ConcreteOpInfo`. All mutators
  (`reserve_ir`, `alloc_with_kind`, `dealloc`, `intern_op_kind`) take
  `&mut Context`, so none of the four fields use `RefCell` (`Operation::dispatch`
  is three plain slice loads with no borrow counters or drop guards).
- **Operation attributes in flat pool (`OpSpan`)** (`src/operation.rs`,
  `src/context.rs`, `src/attribute.rs`, `src/irbuild/{cloning,equivalence}.rs`,
  `src/irfmt/outlined.rs`, `src/builtin/{given_names,op_interfaces,ops}.rs`,
  `src/op.rs`, `pliron-derive/src/{derive_op,derive_format}.rs`,
  `pliron-llvm/src/{op_interfaces,metadata,attributes,ops}.rs`):
  `Operation` stores an 8-byte `OpSpan` into `Context::op_attr_pool`
  (`Vec<(u32, AttrInstId)>`, 8 bytes/entry with per-`Context` interned key ids)
  instead of an inline 48-byte `SmallMap<Identifier, AttrInstId, 1>` that
  spilled to a heap `Vec` on the second attribute (62,137 spills on
  `regex-syntax`, ~23 distinct static keys). `attr_set_id` appends in place
  at the pool tail and updates/removes in place; `compact_ir_pools` compacts
  `op_attr_pool` too. `BasicBlock::attributes` is unchanged.
- **No duplicate `concrete_op` on `Operation`** (`src/operation.rs`,
  `src/irbuild/cloning.rs`, `src/irbuild/equivalence.rs`):
  `Operation::new` records `ConcreteOpInfo` only in `ctx.op_kind` via
  `alloc_with_kind`, saving 24 bytes per `Operation` arena slot.
  `concrete_op_info(&self, ctx)` and `concrete_op_info_in(ptr, ctx)`
  read from `ctx.op_kind`.
- **Dead operand allocation** (`src/irbuild/cloning.rs`):
  `clone_op_shell` passes `Vec::new()` as the operand list —
  `Operation::new` reads it as a slice, so the `with_capacity`
  reservation was a malloc nothing used.
- **Pre-sized `collect_vec`** (`src/linked_list.rs`):
  Return `Vec::new()` for empty lists, `vec![head]` for single-element
  lists, and `Vec::with_capacity(16)` before `extend_vec` for 2+ elements
  to avoid `0 -> 4 -> 8 -> 16` `do_rallocx` cascades in `inline::{ops, blocks}`.
- **`Context::mem_len_report`** (`src/context.rs`): bytes in use (length x
  element size, not capacity) per arena and pool, divided by the live op
  count. `PLIRON_MEM_MARK`'s `ctxlen` marks in `src/cgupool.rs` print it
  (`docs/history/2026-12-21-compile-mem-fix.md`, item 3). Reporting only.
- **Cheaper body cloning** (`src/irbuild/cloning.rs`, `src/operation.rs`,
  `src/linked_list.rs`, `src/irbuild/{inserter,rewriter}.rs`, `src/value.rs`;
  `docs/history/2026-12-23-clone-jt-cost.md`), all output-neutral:
  - `IrMapping`'s hash tables hash only the key's ordinal (`ByOrd`), and the
    dense table's hash fallback reserves for the expected count.
  - `clone_blocks_into_pairs` returns `(source, clone)` op pairs in body
    order; with `IrMapping::skip_top_ops` it does not record top-level ops
    in the op map at all (the inliner finds its clones by position).
  - `Operation::new_kid` takes an already interned kind id (a clone copies
    its source's, `kind_id_in`); a region-less op gets an empty region span
    without allocating; `rewrite_operands` skips `drop_operand_uses` when
    the op has no operands.
  - `linked_list::append_chain` and `Inserter::append_operations` link a
    block's cloned ops in one pass (one container update, one link-table
    borrow) instead of one `insert_after` each.
  - `Value`'s `get_defnode_ref`/`get_defnode_mut` take one deref and one
    pool borrow.
- **Attribute key ids by static address** (`src/context.rs`,
  `src/identifier.rs`): `attr_key_id` first looks up an `Identifier` built
  from a `&'static str` (every `dict_key!` key the derived `get_attr_*`
  getters pass) by its text's address and length, before hashing the
  string. `Identifier::static_key`. In front of that map sits a 64-entry
  direct-mapped cache (`Context::attr_key_cache`, slot
  `(address >> 3 ^ length) % 64`): a getter's lookup is a load and two
  compares. It holds only pairs the map holds, and key ids are never
  reassigned (polars_core about -0.7G).
- **Tagged ops and per-block tag counts** (`src/linked_list.rs`,
  `src/context.rs`, `src/operation.rs`, `src/basic_block.rs`): an op can be
  tagged (`Operation::tag`, `Operation::is_tagged`), and each block counts
  the tagged ops linked in it (`BasicBlock::may_hold_tagged`). The count
  follows the op through the `LinkedList` hooks `on_link`/`on_unlink`
  (default no-ops, called by every container change in `linked_list.rs`).
  The op tag stores the op's full pointer, so a reused arena slot is not
  tagged; the block count is keyed by the block's pointer the same way and
  goes sticky (always "may hold") on an underflow. A tag is never cleared,
  so the count is an upper bound. pliron-ir-opt's `state::Invokes` tags
  every invoke key, so block walks probe the invoke map only in blocks that
  may hold one (`docs/history/2026-12-23-invoke-tags-jtdirty-census.md`).
- `Context::compact_ir_pools` orders each pool's span owners by offset with
  `context::sort_owners_by_off`: a stable two-pass LSD radix sort once there
  are 4096 of them (below that the comparison sort). Offsets are unique in
  a well-formed pool, so the order is the comparison sort's; an equal pair
  is an overlap, which leaves the pool alone in either order. The
  `sort_unstable_by_key` it replaced was about 10G instructions of
  polars_core's compile; the radix sort saves 7.3G of it. Test
  `pliron-ir-opt/tests/sort_owners.rs`.
