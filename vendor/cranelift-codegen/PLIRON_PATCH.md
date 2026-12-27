# Vendored cranelift-codegen 0.138.0

Vendored (like `vendor/regalloc2`) only for small x64 backend changes we want
tight control over; each is marked `PLIRON:` in the source. Submit upstream
once proven out on the stage2 benchmark, then drop this copy.

## 0.138.0 rebase sync point (2026-12-04)

The same pliron patch series was replayed onto pristine crates.io 0.138.0 and
integrated after the workspace compile/fix loop. The numbered entries below
remain the patch log; this section and the 0.137 sync-point notes together
are authoritative for what is present. Rebase-specific integration decisions:

- **upstream structure and API migrations stay upstream.** In particular,
  `MemFlagsData` carries the new volatile bit (`volatile` is mutually
  exclusive with `readonly`/`can_move` and is verifier-enforced), the
  boolean memflag setters take an explicit `enabled` argument, and the ISLE
  `InstDataEtorIter` yields the instruction controlling type rather than a
  result type. pliron code migrated to those APIs instead of reinstating the
  0.137 forms.
- **`opts/pliron.isle` uses the 0.138 `has_type` idiom where a compare's
  result type is needed.** Compare constructors still receive the controlling
  operand type. This affects the constant-producing `mincmp`, `lowbits`, and
  floating-point compare folds; equality-movement rewrite rules that only
  move compares did not need structural changes.
- **volatile memory accesses are real volatile accesses.** Lowering no longer
  encodes volatility with the old `can_move` marker. Consequently no pliron
  volatile access is also `notrap`; ordinary nonvolatile accesses keep their
  prior trap flags.
- **x64 `winx64.rs` clobber-area alloc: dropped duplicate PLIRON patch.**
  Upstream 0.138.0 added the same `if offset_downward_to_clobbers > 0 {
  StackAlloc }` in `DefineNewFrame`; keeping the replayed PLIRON `clobber_span`
  alloc emitted it twice and broke real Windows SEH unwinding
  (`optin:rusttailcc` under `PLIRON_SEH=1`).
- upstream's new aarch64 `bitfield_move.isle` and `mov.isle` sources are part
  of the 0.138 base and are tracked as upstream files, not pliron patches.

- **R10 audit (`src/machinst/vcode.rs` `EMITCSE`):** `EMITCSE` now checks `emitcse_is_remat_reload` (using `remat_def` + bounds-checked `regalloc.edit_vregs`) in addition to `dead_slots` for `Stack -> Reg` edits, so a rematerializable vreg sharing a spill slot with a plain vreg is neither dropped as a mirror hit nor recorded as mirroring the slot. Regression: `pliron-clif-opt/tests/r10_emitcse.rs`.
- **x64 `X64_RELOADFOLD` unconverged live-out fallback (`src/machinst/vcode.rs`):** replaced the `reloadfold_edit_index` hash map (which was only populated when `reloadfold_liveout` converged, causing a `no entry found for key` panic in the intra-block overwrite-only fallback when `event_steps > event_cap`) with O(1) pointer-offset indexing into `regalloc.edits`, and shared `reloadfold_enabled` via `OnceLock`. Regression: `pliron-clif-opt/tests/x64_reloadfold_unconverged.rs`.
- **AArch64 Tier 1 leaf frame-pointer omission (`src/isa/aarch64/abi.rs`, `PLIRON_A64_LEAF_NOFP`):** frameless leaf functions (`FunctionCalls::None`, zero clobbers/fixed/outgoing stack, non-Winch call conv) with `incoming_args_size > 0` omit the `x29`/`x30` linkage frame and read stack arguments SP-relative (`AMode::IncomingArg` in `emit.rs::mem_finalize` is already SP-relative). Regression: `pliron-clif-opt/tests/a64_leaf_nofp.rs` and `test.sh` stanza `ehomit`.

The historical 0.137.3 sync-point discussion below is retained because most
structural decisions are unchanged; read version references there as applying
to the replayed series unless this section says otherwise.

The 406-commit patch series was extracted patch-at-a-time from the 0.136.7
vendor tree and first replayed onto pristine crates.io 0.137.3; the present
tree is the subsequent replay of that series onto crates.io 0.138.0, integrated
after another workspace compile/fix loop. The conflict decisions below were
taken at the 0.137 boundary and still apply unless the 0.138 notes above say
otherwise:

- **MachBuffer/CompiledCode rewrite: upstream structure kept.** Compile-phase
  generics stay out of `MachBufferInner`; upstream's `CompiledCodeStencil`
  tuple wrapper, `LabelOrOffset`, 31-bit `SourceLoc` and `MaybeRelSourceLoc`
  bitpacking are kept. Pliron's deferred narrow jump tables
  (`deferred_jts`, `jt_tail_bound`) and placement phase are transient outer
  `MachBuffer<I>` emission state, not final inner metadata. Constant
  finalization updates `min_alignment` in place; object emission uses that
  field rather than the removed `alignment` field.
- **use-state rewrite: union.** Upstream 0.137's explicit `mark_use` stack
  walk owns multiplicity propagation. Pliron's exact-SSA
  `value_direct_uses` counting and AMODESHARE cross-block pressure accounting
  are layered immediately before `mark_use`; the old manual multiplicity
  increments are not reintroduced.
- **x64 APX vs pliron vector encodings: union.** Upstream APX `_MAP4` and
  `ApxClass::LegacyGpr`/NDD payload handling coexist with the pliron
  `_MAP5`/`_MAP6` EVEX map selectors used by the wide-vector tables; the map
  values are disjoint. The initial upstream `addq` NDD rule is inert unless
  the target enables `apx`.
- **xmm1 as a second x64 xmm return: dropped as upstreamed.** 0.137 carries
  the same `1 => xmm1` rule for the WindowsFastCall-shaped pair return.
- **elaborator active-loop correction: upstream, with pliron state ported.**
  Upstream's `active_loop_depth`/`loop_stack_index` distinction stays. The
  pliron `loop_entries` used by `PLIRON_ELABHOT` and the `PLIRON_ELABLOOPS`
  nest rebuild are maintained alongside it; a restored loop entry updates the
  upstream index and active-depth calculation too. Upstream's explicit
  domtree-subtree `Pop` truncation remains in the default mode, but is skipped
  under `PLIRON_ELABLOOPS=1`: that mode rebuilds the stack from each block's
  nest, so a captured ancestor depth is not a valid length to restore.
- **multi-use compare extends: local sharing guard kept, priority raised.**
  The pliron rule still wins when an `icmp`/`fcmp` feeding `uextend` is
  transitively multi-use, avoiding duplicate `cmp;cset` pairs. 0.137 added a
  priority-2 scalar-f16 `uextend(fcmp)` rule in the same slot, so the pliron
  sharing rules are priority 3; upstream's direct single-use lowering remains
  below them.
- **i128 atomics: local non-LSE fallback retained.** The exclusive-loop
  `atomic_cas` fallback is still required with `-C target-feature=-lse`;
  the more specific LSE/caspal rule stays above it.
- additive upstream/pliron unions were taken for the aarch64 bitfield-move
  port, ISLE priority renumbers, mid-end simplification rules, and the
  assembler/codegen-meta generated-table infrastructure.
- **aarch64 unchecked inline jump-table index copy: deliberate pliron
  divergence.** Upstream clamps every table unconditionally, so its inline
  load index `rtmp2` is always written. Pliron's unchecked dead-default fast
  path skips that clamp; the `else if !direct` copy of `ridx` into `rtmp2`
  is therefore load-bearing whenever the table falls back to the inline form.
  This is not upstreamable as-is and must survive future rebases.
  Regression: `pliron-clif-opt/tests/jt_unchecked_inline.rs`.

Compile integration followed upstream's final metadata API: exception-handler
entries are `MachExceptionHandler` values whose `LabelOrOffset` has been
resolved to a code offset in the finished buffer, and final source locations
are absolute `MaybeRelSourceLoc`s after `CompiledCodeStencil::apply_params`.
`pliron-clif-lower` reads them through `as_offset()`/`as_abs()`.

The numbered entries below are the historical patch log. Entries describing
mechanisms dropped or rewritten above are kept for measurement provenance;
this sync-point section is authoritative for what is present in the 0.138.0
tree.

1. `src/isa/x64/abi.rs`: every x64 function, not only leaves, gets no
   `push rbp; mov rbp, rsp` / `mov rsp, rbp; pop rbp` and addresses its frame
   RSP-relative (as LLVM does with frame pointers off). `machine_env_inner`
   then frees RBP as an allocatable callee-saved register
   (`PLIRON_NO_FREE_RBP` keeps it reserved). A frame is still built for a tail
   call with more stack args than incoming args, and when
   `pliron_force_fp()` asks for one; the frame pad keeps RSP 16-aligned at
   call sites. Skipped entirely when `preserve_frame_pointers` is set, i.e.
   `PLIRON_OMIT_FP=0` or a target that requires frame pointers.
2. `src/isa/x64/lower.isle` (+ `jump_table_size` made `pure` in
   `src/prelude_lower.isle`): a `br_table` whose index is `band x, k` with
   `k < table size` skips the `cmp; cmov` bounds clamp. Our `dense_switch`
   emits that form (`PLIRON_SWITCH_MASK`) when the switch default is
   `unreachable`, padding the table to a power of two.
3. ELF initial-exec TLS on x64: `tls_model = "elf_ie"` (added to
   `vendor/cranelift-codegen-meta/src/shared/settings.rs`) lowers `tls_value`
   to `mov %fs:0, r; add sym@gottpoff(%rip), r` (`Inst::ElfTlsIe`) instead of
   a `__tls_get_addr` call. New `Reloc::ElfX86_64GotTpOff`, mapped to
   `R_X86_64_GOTTPOFF` in `vendor/cranelift-object`; both of those crates are
   vendored only for this.

4. aarch64 `udot` (FEAT_DotProd): new `VecALUModOp::Udot` variant (same
   encoding as `sdot` plus the unsigned bit), `udot` helper in
   `isa/aarch64/inst.isle`, and a `lower.isle` rule folding the
   `iadd_pairwise(uwiden* lo) + iadd_pairwise(uwiden* hi) + acc` tree —
   the shape our loopvec emits for `u8 * u8 → i32` widening dot products.
5. aarch64 `mla`/`mls`: new `VecALUModOp::{Mla,Mls}` variants (same
   `vec_rrr_mod` encoding shape as `sdot` but with element-size bits; `.2d`
   excluded — integer `mla`/`mls` have no i64-lane form), `mla`/`mls` helpers
   in `inst.isle`, and `lower.isle` rules folding vector `iadd(acc, imul a, b)`
   in either operand order plus `isub(acc, imul a, b)` (non-commutative, one
   order only). The two `iadd` orders sit at distinct priorities (10/11) so
   the ISLE overlap checker can prove them disjoint from each other and from
   the scalar `madd`/`dot` folds; `iadd(imul, imul)` matches only the first,
   leaving the second product as the accumulator operand.
7. aarch64 logical-op shifted-operand fusion: `lower.isle` rules folding
   `band`/`bxor` of i32/i64 with an `ishl`/`ushr`/`sshr`/`rotr`/`rotl`
   immediate operand into `and`/`eor` with a shifted register operand
   (`eor x, y, z, ror #k`, as LLVM emits for SipHash rounds). New
   `rotr_from_u64` extern in `lower/isle.rs` + decl in `inst.isle`.
   `rotl x, k` lowers as `ror x, bits-k`. `bor` deliberately skipped: ten
   priorities can't fit below `extr_32_or_64`'s 5 without shadowing it.
   ROR is only valid in the logical (shifted register) encoding — never
   extend this to `iadd`/`isub` (their shifted-register form has no ROR).
6. aarch64 `smlal`/`umlal` widening MAC: new `VecRRRLongModOp::{Smlal8,16,32}`
   variants (`umlal` already existed for 8/16/32), helpers, and `lower.isle`
   rules folding `iadd(acc, iadd(imul(widen_lo a, widen_lo b),
   imul(widen_hi a, widen_hi b)))` into `smlal`+`smlal2` at priorities
   12-15. Lane-exact because the inner `iadd` is elementwise; loopvec emits
   this shape for widening dot products at i8→i16/i16→i32/i32→i64, i.e. the
   widths with no `sdot`-family instruction.
7. aarch64 `shuffle` rotation → `ext`: `lower.isle` rule (priority 7) plus
   the `vec_rotate_imm4_from_immediate` extractor in
   `isa/aarch64/lower/isle.rs` — a mask `bytes[i] = (n+i) mod 16` rotates a
   single vector by `n` bytes, which is `ext a, a, n`. All mask bytes are
   < 16 so the second operand is never referenced. Turns the loopvec
   descending-stream lane reversal for two-lane vectors (e.g. `u64x2`) into
   one instruction instead of a mask load + `tbl`.
8. aarch64 `shuffle` full lane reversal → `rev64`+`ext`: `lower.isle` rules
   (priority 8) for the i8x16/i16x8/i32x4 reversal masks. `rev64` flips the
   element order within each 64-bit group and `ext #8` swaps the halves —
   two instructions, no literal-pool mask and no `tbl` table register
   dependency. Used by loopvec's descending streams; identical to what LLVM
   emits for `shufflevector` reversals.
9. aarch64 widening adds: new `VecRRRLongOp::{Saddw,Uaddw,Saddl,Uaddl}8/16/32`
   variants (`enc_vec_rrr_long` generalized from a `bit14` flag to the full
   six-bit opcode field — `uaddw`/`uaddl` live at opcodes `0b000100`/`0b000000`,
   next to `umlal`/`umull`). `lower.isle` rules fold `iadd(acc, widen(x))` →
   `uaddw`/`saddw` (+`2` for the high half) in both operand orders,
   `iadd(widen a, widen b)` of equal halves → `uaddl`/`saddl`, and
   `iadd(acc, iadd(widen_lo x, widen_hi x))` → `uaddw`+`uaddw2` chained on
   `acc`, at priorities 20-24 (above the `smlal`/`umlal` block; each operand
   order needs its own priority since the orders overlap on
   `iadd(uwiden,uwiden)`). loopvec's widening reductions emit
   acc-chained `iadd(acc, widen half)` trees into per-half accumulators —
   the exact shape LLVM produces for `sum += (x as u64)*(x as u64)`.

10. aarch64 `ldp`/`stp` fusion at emission: new `MachInstEmit::fuse_with_next`
    hook (default `None`), called from `VCode::emit` when the next block item
    is the next instruction — no intervening regalloc edit, whose moves could
    clobber either inst's registers. The AArch64 impl folds two adjacent
    `UnsignedOffset` loads/stores of equal size and flags on the same base
    register into `LoadP64`/`StoreP64`/`FpuLoadP64`/`FpuStoreP64`/
    `FpuLoadP128`/`FpuStoreP128` with a `PairAMode::SignedOffset` amode
    (offsets may be in either order; `rt` takes the lower slot). The second
    inst is squashed to `Nop0`, keeping inst indices stable for srclocs and
    regalloc edits; its operands are pre-applied so the fused inst carries
    physical registers. Loads require distinct destination regs (`ldp` with
    `rt == rt2` is unpredictable).

11. aarch64 pair fusion across pure-ALU gaps: a second
    `MachInstEmit::pair_fusion_crossable` hook whitelists pure
    register-dataflow insts (no memory, control flow, traps, calls or hidden
    state). `VCode::emit` scans up to 8 insts ahead for a fusable partner
    (regalloc edits still stop the scan). Post-alloc use/def regs are
    recorded per inst during allocation application — `get_operands` skips
    already-physical regs, so they cannot be collected after the fact. The
    fused pair emits at one of two slots: early (partner moves up — unsafe
    when a gap inst writes a reg the partner touches or reads one it
    defines, or when the partner reads this inst's defs since pair uses
    precede defs) or late (this inst moves down — symmetric hazard set on
    this inst's regs). The `fmul; str` interleave produced by
    demand-driven lowering fuses via the late placement, yielding
    `ldp/fmul/stp` blocks for vectorized map loops. The pairing set
    covers `ULoad64`/`Store64` plus 32-bit `ULoad32`/`Store32` via
    `LoadP32`/`StoreP32` (`ldp`/`stp` on W registers, `opc=0b00`);
    `SLoad32` (`ldrsw`) and the sub-32-bit widths have no pair
    encodings.

12. x64 `psadbw`: new CLIF op `x86_psadbw` (`i8x16,i8x16 -> i64x2`, added in
    `vendor/cranelift-codegen-meta/src/shared/instructions.rs`), plus
    `x64_psadbw` in `isa/x64/inst.isle` and a `lower.isle` rule (the splat-0
    operand folds to `xmm_zero`). The encoding itself is added in vendored
    `cranelift-assembler-x64-meta` (`instructions/avg.rs`); codegen-meta's
    assembler.isle generator emits `x64_psadbw_a_or_avx` automatically.
    loopvec emits `iadd(acc, x86_psadbw(chunk, splat 0))` for unsigned
    u8→u64 widening sums — one instruction per 16 bytes instead of a
    14-unpack widen tree.

13. direct-use side-effect sinking (`src/machinst/lower.rs`):
    `compute_use_states` additionally returns `value_direct_uses` — raw
    argument-position use counts, *not* coarsened by the transitive
    `Multiple` propagation. The side-effect branch of
    `get_value_as_source_or_const` accepts a def as `UniqueUse` when either
    upstream's `value_ir_uses == Once` holds, or the value has exactly one
    direct use, that use is `cur_inst` itself, and nothing has already
    materialized the value (`value_lowered_uses == 0`). Upstream's `Once`
    is poisoned to `Multiple` whenever a consumer's result fans out (e.g.
    a scalar `fadd` accumulator feeding both backedge and exit args), so
    `load; fadd` could never fuse into `addss (mem), %xmm` in a reduction
    loop. The two extra tests are load-bearing: `cur_inst`-is-user rejects
    probes that reach the value through a still-live pure sub-pattern
    (`(store (iadd (load l) k) addr)` matching `l`), and the
    `lowered_uses` test rejects sinking after an earlier-lowered inst
    legitimately put the value in a register — fusing then would leave
    that register's definition unemitted.

## x64 PIC calls use PLT32

`CallKnown`/`ReturnCallKnown` emit `R_X86_64_PLT32` instead of `R_X86_64_PC32`
when `is_pic` is set (`isa/x64/inst/emit.rs`). Together with the backend marking
direct-call `FuncRef`s colocated (`PLIRON_PLTCALL`), calls to symbols from other
CGUs become `call rel32` (the linker resolves PLT32 directly when the definition
is local, else through the PLT) instead of a GOT load plus `call *reg`.

14. aarch64 `add`/`lsr` fusion (`src/isa/aarch64/lower.isle`): `iadd` with
    a logical-right-shift immediate operand lowers to `add x, y, z, lsr #k`
    (priorities 20/21, above the `iadd_imul` folds at 7 but below the
    imm12 rules). Hashbrown's probe-index `off + (hash >> 3)` pattern.

15. `PLIRON_PRECOMPILE` debug hook (`src/context.rs`): dumps each func's
    CLIF inside `compile_stencil` after `optimize()` — the exact form
    `compile_function`/isel consumes, unlike the backend-side `PLIRON_CLIF`
    `final` dump which precedes `remove_constant_phis`/egraph.

16. Loop-header 16-byte alignment (`src/machinst/vcode.rs`, every ISA, not
    only x64): blocks
    targeted by back-edges in the final emission order get `gen_nop`
    padding before their label binds, like LLVM's `.p2align 4` loop tops.
    `PLIRON_ALIGN=0` disables. `PLIRON_ALIGN_MAXB=<bytes>` caps it:
    loops whose emitted body exceeds the cap get no pad (a body bigger
    than a few fetch lines gains nothing from the 16-byte head). A
    companion fix lives in vendored
    `cranelift-object` (`backend.rs`): `define_function_inner` maxes the
    ISA's `function_alignment().preferred` into symbol
    alignment — the buffer minimum is usually 1, so without it functions
    land at arbitrary offsets and buffer-relative 16-alignment means
    nothing in the final image.

17. x64 `icmp` memory-operand compares (`src/isa/x64/inst.isle`): a
    sinkable `load` on the LHS of `icmp` is swapped to the RHS (`cmp reg,
    [mem]` + `intcc_swap_args`); against a constant it instead lowers to
    `cmp r/m, imm` via new `x64_cmp_mem` helper; `is_nonzero` of a sinkable
    load (or `uextend` of one) lowers to `cmp $0, mem` instead of
    materializing for `test reg, reg`. Both forms use
    `sinkable_load_exact` (narrow loads read at their own width) so byte
    scans like `is[i]`/`cmpb $0, mem; jne` fold to a single memory compare.

18. Alias-chain hardening (`src/ir/dfg.rs`): `compact_aliases` rewrites
    each alias to point at its fully-resolved terminal (skipping chains
    that dead-end at reserved/tombstoned targets) so per-use
    `resolve_aliases`/`value_def` calls stay O(1) after merge-heavy
    passes. `try_value_def` returns the shallow def without chasing
    aliases and `None` for invalid/reserved entries; `try_resolve_aliases`
    returns `None` on invalid, tombstone-ended, or cyclic chains instead
    of panicking — pipeline carry logic iterates all values and must not
    panic on stale pairs.

19. `Context::egraph_safe` (`src/context.rs`): the ISLE prelude's
    `ty_smin`/`ty_smax`/`ty_mask`/`ty_lane_mask` `expect` ≤64 — any
    >64-bit scalar (rustc's routine i128) or >64-lane vector panics the
    whole egraph pass. `optimize` and the pipeline's opt-in egraph step
    skip functions containing such values. `PLIRON_COMPILE_EGRAPH=0`
    disables the compile-path egraph entirely for A/B measurement —
    it still earns ~7-13% runtime on hash/string kernels as of the
    last benchmark, so it stays on by default.

20. Encoding-aware ALU-immediate remat (`src/opts/remat.isle`,
    `src/opts.rs`, `src/prelude_opt.isle`): the ALU-op-with-`iconst`
    remat rules fired unconditionally, marking e.g. `bxor v, 0x7465...`
    for re-emission at every use block. A remat only pays when the
    immediate folds into the target operand — otherwise the constant
    still needs a register *and* the op re-executes per use (hmget's
    lookup loop re-xored a hasher key with a full-width constant every
    iteration). `imm64_addsub_imm` gates iadd/isub on the 12-bit
    (optionally shifted) add/sub immediate form; `imm64_logic_imm`
    gates band/bor/bxor on logical-immediate encodability (replicated
    element pattern that is one cyclic run of set bits). Conservative
    on targets with wider immediate fields — only a neutral remat is
    lost.

21. `PLIRON_STATS=1` also prints per-function `EgraphPass` stats in
    `egraph_pass` (`src/context.rs`; previously only reachable via
    `log::debug!`). Used to size egraph's contribution: scoped-GVN hits,
    alias-eliminated loads (~0 — nothing emits `alias_region` metadata),
    licm hoists, and `elaborate_remat` clone counts.

    A loop-aware variant of `maybe_remat_arg` (pin outer-loop constants /
    redirect in-loop constant clones to the preheader) was implemented
    and benchmarked, then reverted: the eliminated per-iteration `movz`s
    were ~free while the pinned live ranges spilled measurably worse
    (hashmap `main`: 96 → 121-178 stack ops; upstream won or tied every
    A/B). Upstream's per-use-block cloning is already the pressure-
    optimal placement; remat wins have to come from *what* gets marked
    (patch 20's encodability gate), not *where* clones land.

22. `black_box` instruction (`cranelift-codegen-meta` shared
    `instructions.rs` + a `lower.isle` rule per ISA): a unary op over any
    scalar/vector type marked `can_store` + `other_side_effects`, so no
    optimization may fold `a` back to `x`, eliminate it, or move memory
    ops across it — the CLIF equivalent of LLVM's
    `asm("" : "r,~{memory}" :: v)` used for `core::hint::black_box`.
    Each ISA lowers `(black_box x)` to `x`, aliasing the result vreg to
    the input's: zero machine instructions emitted. The vendored
    interpreter evaluates it as the identity. pliron's `black_box`
    intrinsic lowering emits `call __pliron_bb*`/`__pliron_bbm` ops that
    `src/lower.rs` rewrites into this instruction (the call shape keeps
    pliron's own IR opts opaque); wasm keeps a volatile load fallback.

23. `VCode::emit` `preg_ops` table hoisted out of the per-block loop
    (`machinst/vcode.rs`): it was allocated `insts.len()`-sized per
    block, making emit O(blocks × insts) memset on many-block
    functions (16k-block match dispatch: 6.3s in `VCode emission`
    → ~0.1s). Entries for a block's insts are repopulated by the
    eager `apply_allocs` pass before hazard checks read them, so
    cross-block leftovers are unreachable. Also adds the
    `PLIRON_EPROF=1` per-function emit-phase timers
    (`eprof frame=/loop=/items=/apply=/fuse=/inst=/allocs=/island=/obr=/fin=`),
    gated so no `Instant` calls run when unset, and a `self_times()`
    accessor on `timing::PassTimes` plus the `timing` feature enabled
    in `Cargo.toml` so `src/lower.rs` can report `emit:<pass>`
    pseudo-steps under `PLIRON_TIMING`/`PLIRON_TRACE_FILE`.
||||||| dd0fb97
24. x64 wide-vector boolean ops (`vendor/cranelift-assembler-x64-meta/
    src/instructions/wide.rs`, `src/isa/x64/lower.isle`): the lane-generic
    `sse_and`/`sse_and_not`/`sse_or`/`x64_xor_vector`/`bnot`/`bitselect`
    rules match 256/512-bit vectors but emit xmm-width instructions —
    `Xmm` wraps an allocated ymm/zmm reg unchecked, so the high lanes
    were silently dropped. New `vpand`/`vpandn`/`vpor`/`vpxor` ymm and
    `vpandd`/`vpandnd`/`vpord`/`vpxord` zmm forms plus `vpcmpeqb` ymm /
    `vpternlogd` zmm wide all-ones; `lower.isle` rules at priorities
    20/21 emit them for `band`/`bor`/`bxor`/`bnot`/`bitselect` on
    256/512-bit vectors. The lane-generic `sse_*`/`x64_xor_vector`/
    `bnot`/`bitselect`/`pblendvb` fallbacks are guarded to ≤128-bit
    types so any other wide use fails to lower instead of truncating.
    `ty_bits` (`src/isle_prelude.rs`) saturates at `u8::MAX` for
    >255-bit types instead of panicking. Covered by
    `pliron-clif-opt/tests/widevec_lower.rs`.

25. x64 wide-operand types (`src/isa/x64/inst/args.rs`,
    `src/isa/x64/inst.isle`, `src/isa/x64/lower/isle.rs`,
    `src/isa/x64/lower.isle`,
    `cranelift-assembler-x64-meta/src/dsl/format.rs`,
    `cranelift-assembler-x64-meta/src/generate/operand.rs`,
    `cranelift-assembler-x64-meta/src/instructions/wide.rs`):
    new `xmm_m256`/`xmm_m512` DSL locations generating `XmmMem256`/
    `XmmMem512` ISLE operand types (`size:256`/`512` in
    `newtype_of_reg!`), with `xmm_to_xmm_mem_*`,
    `synthetic_amode_to_xmm_mem_*`, `writable_xmm_to_xmm_mem_*` and
    `xmm_mem_*_to_xmm_mem` converters. Every wide instruction in
    `wide.rs` now takes an operand of its true access width — ymm
    instructions take `xmm_m256`, zmm `xmm_m512` — while 128-bit
    lane-chunk ops (`vextractf128`/`vinsertf128`/`vextractf32x4`/
    `vinsertf32x4`, `vcvtph2ps`/`vcvtps2ph`/`vpmovzxwd` at Y, the
    `*ph` X forms) keep `xmm_m128`. This closes the latent hole where
    a 128-bit `RegMem` operand could be passed to a ymm/zmm
    instruction and read out of bounds. All wide `lower.isle` rules
    use the matching-width converter. `widevec_lower.rs`
    `float_ops_*` covers the sibling's vmovups/fadd/fmul/fma path.
    `put_in_xmm_mem_256`/`_512` (`src/isa/x64/lower/isle.rs`) enable
    load folding into wide operands: they delegate to
    `put_in_reg_mem` (sinkable load → amode) but skip
    `put_in_xmm_mem`'s u128 const-pool path, which can't
    materialize a >128-bit constant; bound-Value operands in the
    wide `lower.isle` rules are passed bare so the fold fires.
    `fold_load_256` checks a single-use load folds into `vaddps`'s
    memory operand.

26. x64 wide-vector full op coverage (`src/isa/x64/lower.isle`,
    `src/isa/x64/lower/isle.rs`, `src/isa/x64/inst.isle`,
    `src/isa/x64/inst/mod.rs`, `src/prelude.isle`,
    `vendor/cranelift-codegen-meta/src/isa/x86.rs`,
    `cranelift-assembler-x64-meta/src/dsl/features.rs`): ISLE
    lowerings for the full op set at 256/512 bits — int
    add/sub/mul/min-max/sat-add/avg/mulhi/shifts/abs/neg for all
    lane widths, `vpmullq` (avx512dq) for i64x8; f64x4/x8 and the
    missing f32 wide float ops (min/max/sqrt/div/neg/abs/round);
    `icmp`/`fcmp` masks (512-bit compares split into two 256-bit
    halves — the DSL has no k-register location — reassembled via
    `vinsertf64x4`); `select`, `splat` and `vconst` for all wide
    types; `iconcat`/`isplit`. Byte/word ops at 512 are gated on
    the new `has_avx512bw` ISA flag (CPUID.07H:EBX[30], added to
    skylake-avx512/znver4/x86-64-v4 presets and `Feature::avx512bw`)
    so they fall through to loud Unsupported instead of emitting
    an encoding the host lacks. Helpers: `wide_lane_mask_amode`
    (Generated const-pool mask vectors of arbitrary width),
    `wide_shift_amt_128` (mask scalar count then movq to xmm),
    `put_low128_in_xmm_mem` (sinkable-load folding of the low half).
    Int `splat` uses `bitcast_gpr_to_xmm` — scalar ints live in
    Int-class regs, not Xmm. Tests: `pliron-clif-opt/tests/
    widevec_lower.rs` byte-checks each family at both widths.

27. x64 wide lane ops and widening (`src/isa/x64/lower.isle`,
    `src/isa/x64/lower/isle.rs`): `extractlane`/`insertlane` for
    all wide int and f64 types — pull the 128-bit chunk containing
    the lane down via `vextractf128`/`vextractf32x4` (chunk index
    from the new `wide_lane_chunk128`/`wide_lane_sub128` helpers,
    generalizing the f32-only `wide_lane_chunk`), run the existing
    `pextr*`/`pinsr*` lane op, reinsert the chunk. f64 uses
    `shufpd` for the in-chunk half-lane select (`wide_f64_sub_lane`
    merges scalars by parity). `swiden_low/high` and
    `uwiden_low/high` for `i16x16 -> i32x8` via `vpmovsxwd`/
    `vpmovzxwd` ymm — the only wide widen CLIF can express
    (inputs are capped at 16 lanes and outputs exclude i64, so
    i8x32->i16x16, i32x8->i64x4 and any 512-bit widen are
    unrepresentable and loud-fail on the verifier). `shuffle` is
    i8x16-only and `gather`/`scatter` do not exist in this CLIF —
    nothing to lower there.

28. x64 dot-product opcodes (`src/isa/x64/lower.isle`,
    `src/isa/aarch64/inst.isle`, `src/isa/aarch64/lower.isle`):
    new CLIF opcodes `sdot` (signed i16xN pairwise dot -> i32xN/2,
    pmaddwd), `udot` (unsigned x times signed y pairwise -> i16xN/2
    saturating, pmaddubsw — x is the unsigned operand, matching
    `udot x y` -> `vpmaddubsw x y`) and `udot_acc` (four-wide
    u8x4N x i8x4N accumulate into i32xN, vpdpbusd). The opcode
    definitions live in `vendor/cranelift-codegen-meta/src/shared/
    instructions.rs` — see that crate's PLIRON_PATCH.md. `udot_acc`'s
    byte operands are free typevars (the 4x lane relation to the
    i32 accumulator is not expressible one derived level down), so
    the lowering rules match concrete input types. aarch64's
    internal `sdot`/`udot` ISLE terms were renamed `a64_sdot`/
    `a64_udot` to free the names for the CLIF opcodes. VNNI gating:
    `udot_acc` prefers the VEX AVX-VNNI form, falls back to the EVEX
    AVX512-VNNI(+VL) forms; byte/word 512-bit forms gate on
    `has_avx512bw`.

29. x64 runtime-index swizzles (`src/isa/x64/lower.isle`): new CLIF
    opcodes `vswizzle` (`a[i] = x[idx[i] mod N]` — a register-indexed
    crossbar `shuffle`, sidestepping `shuffle`'s fixed `uimm128` mask)
    and `vswizzle2` (`a[i] = (x++y)[idx[i] mod 2N]`, x86 `vpermt2*`
    semantics — the index operand is the read-write register).
    Definitions in `vendor/cranelift-codegen-meta` patch 2; index
    operand is a free typevar (idx lane count/width relation to the
    data vector is enforced by the concrete-type lowering rules).
    Dword forms: `vpermd`/`vpermps` Y (avx2), X/Z (avx512f, +vl at
    128); qword reg-index permutes are EVEX-only: `vpermq`/`vpermpd`
    X/H/Z (avx512f, +vl at 128/256). `vswizzle2` X/H/Z `vpermt2d`/
    `vpermt2q`/`vpermt2ps`/`vpermt2pd` (avx512f, +vl at 128/256).

30. x64 VSIB gather/scatter (new CLIF opcodes `vgather`/`vscatter`;
    definitions in cranelift-codegen-meta patch 3, parser arm in
    vendored cranelift-reader, interpreter arms in
    vendor/cranelift-interpreter). `src/isa/x64/lower.isle`: VEX
    `vpgatherdd/dq/qq/qd` + `vgatherdps/dpd/qpd` at 128/256 (avx2)
    fed a fresh all-ones mask (`vpcmpeqb`); EVEX `vpgather*`/
    `vgather*` at 256/512 (avx512f) unmasked. `vscatter` is
    EVEX-only (`vpscatterdd`/`vscatterdps`/`vpscatterqd`/
    `vpscatterdq`/`vscatterqps`/`vscatterqpd`/`vscatterqpd` H/Z;
    avx512f, +avx512vl for ymm-index). `src/verifier/mod.rs` +
    `src/write.rs`: `Scatter` instruction-data arms. Trap to note:
    the generated operand collector ties a `rw` write to use-index
    0 (`read_write_xmm`), so the VEX gather's mask operand must be
    declared first; the dst result comes out as `value_regs_get`
    index 1.

31. Wide vector emit support for load/store + sized type extractors:
    `src/prelude.isle`/`src/isle_prelude.rs` add `ty_vec256`/`ty_vec512`
    extern extractors (`ty_bits_u64` is a converter — it cannot appear
    in rule patterns). `src/isa/x64/lower.isle`: generic `load`/`store`
    rules for all 256-bit types at pri 5 → `x64_vmovups_ya`/`_yb_mem`
    (avx2), all 512-bit types at pri 7 → `x64_vmovups_za`/`_zb_mem`
    (avx512f); pri 7 keeps them disjoint from the pri-4 128-bit
    concrete-type rules (same-priority rules with disjoint extractors
    still collide in this ISLE).

32. x64 wide-vector register-class gate (`src/isa/x64/inst/mod.rs`):
    `rc_for_type` now rejects a vector type wider than
    `WIDE_VECTOR_BITS` with `CodegenError::Unsupported`. Previously a
    >128-bit value reaching codegen with the atomic at its 128 default
    compiled "successfully": the ISLE wide rules emit ymm/zmm ops at the
    operand's full width, but the vreg's Float class stayed xmm-canonical,
    so class moves (`gen_move`) and spill slots kept only the low 128
    bits — a silent low-lane-only miscompile for `bnot`/`bitselect`/
    `band`/`bor`/`bxor` et al. Now the unsupported combination fails at
    vreg allocation like any other unexpected SSA type. `src/lib.rs`
    raises the ceiling in step with `X64_WIDE_VECTOR_BITS` when the
    target has AVX2/AVX512F, so real compiles are unaffected; the gate
    catches stray users that emit wide CLIF without the flag (test
    harnesses, the `clif-check` replayer, or an out-of-sync mirror).
    Regression test: `pliron-clif-opt/tests/widevec_gate.rs` asserts the
    loud error at ceiling 128 and (on non-x86 hosts, where no wide ISA
    exists) that wide `bnot`/`bitselect` never compile silently.

33. aarch64 dead extension after `cset` (`src/isa/aarch64/lower.isle`):
    `uextend`/`sextend` of an `icmp`/`fcmp` result is a no-op — the
    `cset`/`fcset` materialization already writes a clean full-width 0/1.
    New rules return `put_in_reg` of the compare instead of emitting
    `MInst.Extend`. Visible as `cset; uxtb` pairs on every
    bool-as-integer idiom (`(x == y) as i64`, `select c, 1, 0`).

34. DFG alias epoch + write list (`src/ir/dfg.rs`): `alias_epoch`
    counter bumped on every alias write (`change_to_alias`,
    `replace_with_aliases`, `make_value_alias_for_serialization`);
    tombstone writes and same-root retargets (`compact_aliases`,
    `resolve_all_aliases`) don't bump since they create no new
    resolvable pairs. `alias_dirty` records each write's `dest` in
    order (duplicates kept), so `carry_aliases` scans only the
    watermark backlog and `compact_aliases` walks writes instead of
    the whole `values` table — the epoch early-out and
    whole-`values()` scans were ~1.5% of bench pipeline time and the
    backlog scan was ~2% of regex-syntax phaseB CPU.

35. `imul.i8x16` x64 lowering (`src/isa/x64/lower.isle`, `inst.isle`,
    `lower/isle.rs`): upstream leaves i8x16 multiplication unimplemented
    (no `pmullb` exists). Lowered as even/odd byte split — `pand`/`psrlw`
    into 16-bit lanes, `pmullw`, keep each product's low byte with a
    pooled 0x00FF mask (`mask_00ff`), weave back with `psllw`+`por`.
    Wider i8 lanes (i8x32/i8x64) still unsupported — no VEX/EVEX
    `vpmullw` forms exist yet.

36. aarch64 narrow-int compare/extend lowering (`src/isa/aarch64/inst.isle`,
    `src/isa/aarch64/lower.isle`, `src/isa/aarch64/lower/isle.rs`):

    - `imul_pow2p1_shamt`/`imul_pow2m1_shamt` externs + rules: `imul x, 2^n+1`
      lowers to `add x, x, lsl #n`; `imul x, 2^n-1` to `lsl` + `sub`. Kills
      the `movz` constant materialization and `madd`'s 3-cycle latency.
    - `val_already_extended`: partial bool oracle answering "does this
      value's register already hold the `ArgumentExtension`-extended form".
      Covers 32/64-bit values, `uextend`/`sextend`, `icmp`/`fcmp` (cset
      writes full-width 0/1), `uload8`/`uload16`/`sload8`/`sload16`,
      narrow-typed `load` (`ldrb`/`ldrh` zero-extend — `Uext`-clean),
      narrow `ireduce` (see below), and narrow `black_box`. NB: `(if (oracle))` in this ISLE only tests
      that the partial call returned `Some` — a `Some(false)` result still
      passes. Guards that need the bool value must use `if-let true` /
      `if-let false`.
    - `emit_icmp_narrow` + `put_in_reg_ext32_maybe`: for i8/i16 compares,
      when `rm` is clean and `rn` is dirty, swap operands (and `intcc_swap
      _args` the cond) so the dirty operand rides `cmp`'s fused extend slot
      and no standalone `uxtb`/`sxtb` is emitted; the imm-compare path also
      elides a redundant ext on a clean operand. Bumps the string-compare
      kernels; LLVM gets the same operand cleanliness for free via `ldrb`
      /`ldrh` black-box traffic.
    - `lower (ireduce (fits_in_16 ..))` now materializes `uxtb`/`uxth`
      instead of the wide passthrough, producing the clean narrow regs the
      oracle advertises.
    - `lower (black_box i8/i16)` emits `uxtb`/`uxth` when the operand's
      high bits are dirty (oracle says not clean); clean inputs still pass
      through with no inst.

37. aarch64 `CSInc` MInst + adjacent/zero const select lowering
    (`src/isa/aarch64/inst.isle`, `src/isa/aarch64/inst/emit.rs`,
    `src/isa/aarch64/inst/mod.rs`):

    - New `MInst.CSInc { rd, cond, rn, rm }` — the `(op,o2)=(0,1)` csel-family
      encoding (`csinc rd, rn, rm, cc` = `rn` if cc else `rm + 1`), with emit,
      reg-collect, and display arms, and a `csinc` ISLE helper.
    - `lower_select_cond` rules: `select c, K+1, K` /
      `select c, K, K+1` lower to one `csinc` off the shared materialized
      base register (LLVM's `cinc` idiom) instead of two movs + `csel`;
      `select c, 1, 0` / `select c, 0, 1` use `xzr` as the base so they
      stay a single inst like `cset`; `select c, t, 0` / `select c, 0, e`
      use `xzr` for the zero arm, dropping a `mov w_, 0` per select.
      Priorities are staggered (adjacent 5/6 < zero-arm 7/8 < 0/1 9) so the
      more-specific const pairs win; `u64_gt 0` keeps the adjacent rules off
      the zero shapes.

38. Egraph remat: no `iconst` marking, no remat into deeper loops
    (`src/opts/remat.isle`, `src/egraph/elaborate.rs`):

    - `remat.isle` no longer marks `iconst` (the `imm64_remat_cheap`
      rule is gone). The elaborator clones a marked def into every
      use block, so a deduped constant (e.g. `iconst 10` feeding a
      digit-parse `imul`/`icmp` chain inside a loop) became a `movz`
      per use block per iteration — strictly more dynamic work than
      keeping the vreg live; under real pressure regalloc spills
      either way. op-with-imm remat stays: it re-executes the op but
      folds the immediate into the encoding.
    - `maybe_remat_arg` takes `&LoopAnalysis` and refuses to remat
      when `insert_block` sits in a deeper loop than the arg's block
      — that trades the def's single execution for per-iteration
      work, which even a one-inst materialization loses.

39. aarch64 i128 add/sub with provably-zero high half rides `xzr`
    (`src/isa/aarch64/lower.isle`):

    `iadd.i128`/`isub.i128` against `uextend` or `iconcat .., iconst 0`
    now lower the high half to `zero_reg` (`adc`/`sbc`/`ngc` with `xzr`)
    instead of materializing `mov xN, #0` per use. Priority 40/41 keeps
    them above the generic i64-pair rules; zero-hi-right outranks
    zero-hi-left so both-extended inputs resolve deterministically.

    The `uextend` variants take the operand via `put_in_reg_zext64`, not
    `put_in_reg`: narrow values live in X registers whose bits above the
    value width are garbage (a 32-bit `lsl`/`eor` leaves them set), so
    the raw register is not the zero-extension the `uextend` promised
    (rustlantis seed 24 miscompiled `-65535` as `-5439487`).

40. `#[inline]` on hot DFG/Layout readers (`src/ir/dfg.rs`,
    `src/ir/layout.rs`): dev-profile builds have no LTO, so every
    `value_def`/`resolve_aliases`/`inst_args`/`Insts::next` call from
    pliron-clif-opt was a real cross-crate function call.
    `ValueData::from` alone measured ~6% leaf samples in the opt
    pipeline. Annotated the small leaf readers + the two `ValueData`
    packed-conversion `From` impls + `Values`/`Blocks`/`Insts`
    iterator `next`/`next_back`. No behavior change.

41. Fused resolve+def accessors (`src/ir/dfg.rs`):
    `resolved_value_def`, `try_resolved_value_def`, `resolve_and_def`,
    all built on `resolve_to_data` — the alias walk hands back the
    resolved entry's decoded `ValueData`, so the ubiquitous
    `value_def(resolve_aliases(v))` pattern costs one map hit + one
    decode instead of two. ~95 opt-crate call sites converted.
    Panic/Option semantics identical to the unfused pair.

42. More `#[inline]` on hot cross-crate readers (`src/ir/dfg.rs`,
    `src/ir/instructions.rs`, `src/ir/types.rs`, `src/ir/function.rs`):
    `Insts`/`Blocks` `Index`/`IndexMut`, free `maybe_resolve_aliases`/
    `resolve_aliases`, `BlockCall::block`, `BlockArg::decode_from_value`,
    `branch_destination`/`_mut`, `Type::index`/`from_repr`,
    `Function` `Deref`/`DerefMut`. A fresh profile of
    `cargo rustc -p pliron-clif-opt` through the backend put these at
    ~11k/233k leaf samples combined. Same no-LTO rationale as #40.

43. `#[inline]` on generated `InstructionData` methods
    (`cranelift-codegen-meta/src/gen_inst.rs`): `opcode`, `arguments`,
    `arguments_mut`, `typevar_operand` — the generated code is all
    non-generic, so every `inst.opcode()`/arg read from the opt crates
    was an outlined call.

44. aarch64 packed-f16 support (`src/isa/aarch64/lower.isle`,
    `inst.isle`, `inst/emit.rs`, `inst/mod.rs`): NEON fp16 is universal
    on Apple Silicon but upstream had no lowering for it. Adds scalar
    `fpromote.f32`/`fdemote.f16` (`fcvt s,h`/`fcvt h,s` via new
    `FPUOp1::Cvt16To32`/`Cvt32To16`), fp16 three-same encodings for
    `VecALUOp` fadd/fsub/fmul/fdiv/fmax/fmin and `VecALUModOp`
    fmla/fmls on `f16xN`, `FpuMoveFromVec` Size16 (`dup h, v.h[i]`),
    an `fcvtn2` ISLE helper, and rules for the vendored packed-half
    casts (`fvpromote_f16`/`_lo`/`_hi` -> `fcvtl`/`fcvtl2`,
    `fvdemote_f16_pair` -> `fcvtn` + `fcvtn2`). Used by the pliron
    lowerer's CubeCL path when `types::NATIVE_F16`/`F16C` are set.

45. Exact `size_hint` on the layout iterators (`src/ir/layout.rs`):
    `BlockNode` gains a per-block inst `count` and `Layout` gains a
    `num_blocks` counter (maintained in append/insert/remove/split),
    feeding `Blocks`/`Insts` `size_hint`/`ExactSizeIterator`. Passes
    that snapshot `layout.block_insts(b).collect()`/`blocks().collect()`
    were hitting `spec_from_iter_nested` growth — a ~1% leaf —
    because the linked-list iterators reported `(0, None)`. The serde
    round-trip rebuilds counts through the public insert path.

46. `LoopAnalysis::is_in_loop` O(1) (`src/loop_analysis.rs`): `compute`
    now also assigns each loop an Euler-tour interval `[tin, tout)` over
    the loop forest (`assign_loop_intervals`); `is_in_loop` tests
    `tin[lp] <= tin[innermost(block)] < tout[lp]` instead of finger-
    walking the parent chain. The opt pipeline calls it per
    (loop, block) pair inside `layout.blocks()` filters — O(loops ×
    blocks × depth) per pass — ~40k/2.65M leaf samples in the rustc
    profile.

47. Seedable `cfg`/`domtree` in `Context::optimize` (`src/context.rs`):
    the initial `compute_cfg`/`compute_domtree` pair is now guarded by
    `is_valid()` — the pliron pipeline moves its own exact analyses
    (built by `Analysis` on the final IR) into the context before
    `compile`, so emit no longer rebuilds them per function. Paths
    that mutate the function after seeding (the narrow-vector
    `veclegalize` retry in pliron-clif-lower) must `clear()` both.

48. Sub-128-bit vector ops in wide xmm regs (`src/isa/x64/lower.isle`):
    an F32X2/F16X4 value lives in the low 64 bits of an xmm and only its
    real lanes are observable, so the packed 128-bit op is used and the
    high lanes carry unobservable garbage. Adds F32X2
    fadd/fsub/fmul/fdiv/fsqrt/fneg/fabs/fmin/fmax rules, an `x64_round`
    F32X2 arm (ceil/floor/nearest/trunc), F32X2 arms on all eight
    vfmadd/vfnmadd/vfmsub/vfnmsub 213/132 decls (fma.f32x2 arrives via
    the type-polymorphic fmadd rules), f32x2 pshufd extractlane +
    f32x4_insertlane reuse, xmm `fvpromote_f16`/`fvdemote_f16` arms for
    <4 x f16> <-> <4 x f32> (F16C), f16x4 pshuflw/pinsrw lane ops, and
    F16X4 vaddph-family arms for AVX512-FP16 hosts. Lets
    pliron-clif-lower's `simd_leaves` admit these 64-bit leaves; the
    fmin/fmax helpers copy the F32X4 NaN-safe sequences verbatim.

49. Per-function wide-xmm gating (`src/machinst/abi.rs`,
    `src/isa/x64/abi.rs`): `Callee` records `has_wide_vector` (any CLIF
    value whose vector type is >256 bits) computed in `new` from
    `f.dfg.values()`, and `machine_env()` calls a new defaulted
    `ABIMachineSpec::get_machine_env_for(has_wide, flags, call_conv)`.
    On x64 it forces the hi=false env for functions with no >256-bit
    values: when `wide_vector_bits() >= 512` offered all 32 zmm regs to
    every function, regalloc parked narrow (<=256-bit) vregs in
    zmm16-31 under pressure — those functions never need the regs for
    their own ops — and the parked values read back corrupted
    (observed: lanes 12-15 of each 64-byte region returned the
    slot's chunk-0 bytes). Functions that actually manipulate 512-bit
    data keep the wide env, so zmm codegen stays profitable where it
    is used. The `high_xmm_regs()`/`WIDE_VECTOR_BITS` knobs are
    unchanged — they cap the maximum, this patch gates it per fn.

50. `src/machinst/blockorder.rs`: the chained-order successor pick prefers
    a block that is itself a loop latch (its terminator reaches back to a
    dominator — `is_latch`) over a non-latch of the same rank; in-count
    breaks remaining ties as before. Placing the latch right after the
    loop head puts the hot continuation on the not-taken edge of the
    head's `brif`, so each iteration pays only the latch's own back-edge
    branch instead of an extra taken branch to reach the arm block
    (LLVM's latch-before-head shape; ~25% on a per-element
    `filter().count()` loop). `PLIRON_BCHAIN_DEBUG` prints pick
    decisions.

51. OnceLock-cached `PLIRON_*` env reads (`src/context.rs`,
    `src/machinst/{vcode,lower,compile,abi,blockorder}.rs`,
    `src/isa/aarch64/lower.rs`, `src/isa/x64/abi.rs`): debug/gate
    env vars that were re-read via `std::env::var{,_os}` per inst,
    per block, or per function are now read once into `OnceLock`
    statics (`PLIRON_POSTIDX_DEBUG`, `PLIRON_COMPILE_EGRAPH`,
    `PLIRON_POSTOPT`, `PLIRON_LUDEBUG`, `PLIRON_REMATSINK_DEBUG`,
    `PLIRON_STATS`, `PLIRON_PRECOMPILE`, `PLIRON_ALIGN`,
    `PLIRON_LOWER_DEBUG`, `PLIRON_FN_DUMP`, `PLIRON_FP_FNS`,
    `PLIRON_FP_RANGE`, `PLIRON_PREVCODE`, `PLIRON_RA2_VERBOSE`,
    `PLIRON_RA2_EDITS`, `PLIRON_BCHAIN_DEBUG`, `PLIRON_NO_FREE_RBP`,
    `PLIRON_HI_ALWAYS`). `std::env::var` takes the process env lock
    per call — a backend-codegen profile showed ~11% of samples in
    `getenv`/lock waits even after the workspace-side reads were
    cached.

52. Conditional domtree recompute after the egraph (`src/context.rs`,
    `src/egraph/mod.rs`): `EgraphPass::run` now returns
    `remove_pure_and_optimize`'s `cfg_maybe_changed`. The pass already
    recomputes `cfg` itself when it rewrites a terminator and
    `eliminate_unreachable_code` maintains it through block removal, so
    `Context::egraph_pass` no longer recomputes `cfg` unconditionally
    and recomputes `domtree` only when edges actually moved — about
    1.4s of analysis rebuilds per bench build was unconditional.

53. Flat CSR `ControlFlowGraph` (`src/flowgraph.rs`): the per-block
    `bforest::Map`/`Set` edge storage is replaced by packed arrays
    (`edges` + `succ_off`/`succs` + `pred_off`/`preds`) built by two
    sort+dedupe passes. Iteration order is unchanged — successors in
    block order, predecessors in branch-inst order. `compute`/`clear`
    retain Vec capacity, so the tens of CFG rebuilds per function in
    pliron's pipeline stop regrowing bforest node pools (the single
    largest allocator leaf in the pipeline profile, ~3.5% of samples
    via `visit_block_succs`/`add_edge`). `recompute_block` patches the
    edge list and rebuilds (still O(E); nothing calls it hot).

54. `ControlFlowGraph::build` counting-sorts (`src/flowgraph.rs`): the
    two whole-edge-list `sort_unstable` calls (by `(from, inst, to)`
    then `(to, inst)`) are replaced by O(E + B) counting scatters keyed
    on block index — histogram + prefix-sum offsets + scatter into
    `scratch`/`edges`, then per-block segment sorts by `(inst, to)` /
    `inst` (a block names at most a handful of destinations, so these
    stay tiny). Output order is unchanged; `edges` still ends grouped
    by destination. CFG build time on the corpus roughly halved.

55. Multi-use `iadd` amode sharing (`src/isa/aarch64/inst.isle`,
    `src/isa/aarch64/lower/isle.rs`, `src/prelude_lower.isle`,
    `src/machinst/isle.rs`, `src/machinst/lower.rs`): new amode rules
    keep a multi-use `iadd` load/store base whole (`UnsignedOffset` /
    `Unscaled` on its own register) instead of decomposing it into a
    reg+reg amode — the sum is materialized for its other uses anyway,
    so decomposing only kept the operands' registers live as well and
    emitted a redundant address computation per load. Enables the
    generic reg+imm path (and `ldp`/`stp` pairing) for shared
    `base + index` addresses. `PLIRON_AMODESHARE=1` enables
    (`Lower.value_has_multiple_uses` is exposed to ISLE for the guard;
    the gate lives in `amode_share_ok` on the aarch64 isle context).

56. Liveness- and pressure-aware amode sharing gate
    (`src/machinst/lower.rs`, `src/isa/aarch64/lower/isle.rs`): the
    multi-use-`iadd` amode rules from #55 now require
    `Lower::amode_shareable` — share when the sum is genuinely needed
    as a value (a use that cannot fold into an addressing mode;
    `compute_use_states` builds `value_non_amode_use` in the same
    inst scan, `arg_is_mem_addr` identifies the address arg of plain
    loads/stores), or when the all-address fanout is ≤3 AND the
    block's live-in count is ≤ `PLIRON_AMODESHARE_PRESS` (default 5).
    The pressure proxy counts cross-block arg uses per block and
    rolls the max up per value (`value_max_pressure`) — a kept base
    would hold a register across those blocks, and measured
    regressions (sortw +5%, hashmap +2.6% unbounded) live in
    high-pressure blocks while the win (sieve −5.5%) lives in
    low-pressure ones. Default on (PRESS=5): paired medians give
    sieve −5.5% / parse_only −3% wins with sortw/hashmap hot fns
    byte-identical to OFF; `PLIRON_AMODESHARE=0` disables.
    Extension: a multi-use `iadd` whose operand is an `imul` result is
    always shareable, regardless of the pressure cap — decomposing it
    pays a fresh `mul` per access, while keeping it whole lowers to a
    single `madd` shared by every use (the Brotli
    `HqZopfliBackwardReferences` node-walk paid a `mul` plus a base
    reload per store). The pressure cap still applies to plain
    `iadd reg, reg` sums.
57. `DominatorTree::try_dominates` is false across blocks unless both
    are reachable in the tree (`src/dominator_tree.rs`). Unreachable
    and newer-than-the-tree blocks keep default preorder numbers, and
    `block_dominates` answered yes for any two of them: a dead loop's
    latch def "dominated" its header, `remove_trivial_params` aliased
    the header param to `iadd param, 16`, and the def cycle hung
    `clifpeep::lin_flat` (rustc UI `test-case-on-use-item-129765.rs`
    with `--test`). Callers only lose transforms on dead code.
58. `iconst_bounds` reports a bad controlling type instead of
    `unreachable!()` (`src/verifier/mod.rs`): upstream assumes every
    `iconst` is i8..i64 and panics on anything else, which aborted the
    per-step verifier before it could name the pass that emitted the
    bad inst (rustlantis seeds 65/89 — `iconst.i128` out of lcse/bandk).
59. `DataFlowGraph::resolve_all_aliases` moves value labels from an alias
    onto the value it resolves to instead of dropping them
    (`src/ir/dfg.rs`). Our CLIF passes replace values by aliasing them, so
    upstream's rule lost most variables' labels (`-g` at `-O`, see
    `pliron-clif-lower/src/dwarf.rs`). Labels never affect code.
60. `VCode::extend_debug_locations` (`src/machinst/vcode.rs`): value-label
    ranges continue past the end of the vreg's liveness until the location
    is overwritten (a def, a call clobber or a regalloc move into it), the
    label's next assignment, or the block end; a block whose predecessors
    all precede it in layout starts with the locations they agree on.
    LLVM's LiveDebugValues, roughly: a dead value's register still holds
    it. Debug info only. `PLIRON_DBGEXT=0` restores upstream ranges.
61. Cold-arg rebind copy (`src/isa/aarch64/lower.isle`
    `iadd_coldcopy_*`, `umulhi_zero`, `src/isa/aarch64/inst/emit.rs`):
    `iadd x, (umulhi 0, 1)` lowers to a 64-bit `Inst::Mov` into a fresh
    vreg, a bare `umulhi 0, 1` to `mov #0`, and emitting a 64-bit `Mov`
    with `rd == rm` writes no bytes. pliron's
    `coldargs` emits that form under `PLIRON_COLDCOPY=1`, replacing the
    `umulh` + `add` per cold call arg with a `mov` that regalloc often
    makes a self-move.

62. aarch64 clean narrow ints (`PLIRON_NARROWEXT`, default on, `=0` off;
    `src/isa/aarch64/{inst.isle,lower.isle,lower.rs,lower/isle.rs}`,
    `src/machinst/{lower.rs,isle.rs,abi.rs}`). `narrow_uext_clean` (Rust,
    budget 16) extends the `val_already_extended` oracle (patch 36) to
    canonical narrow `iconst`s, `band` with one clean operand, and
    `bor`/`bxor` of two clean operands (all exact 32-bit `and`/`orr`/`eor`;
    the `bic`/`orn`/`eon` forms need a `bnot` operand, never clean), plus
    blockparams whose every incoming blockcall arg is clean
    (`build_clean_blockparams` — a per-function greatest-fixpoint sweep,
    memoized in `Lower::narrow_clean_params`, sound coinductively so
    loop-carried `y = phi(clean, band(y, k))` phis qualify) and call
    results whose signature return slot declares `uext`. Users:
    - `Lower::gen_return` asks the new `LowerBackend::narrow_ret_uext_clean`
      for each i8/i16 `uext` return and passes `skip_uext` to
      `gen_copy_regs_to_retval`, dropping the ABI `uxtb`/`uxth` (309 of
      381 on regex-syntax were after `and #k`, `mov #k` or `cset`);
    - `uextend_clean` (priority -2; the general `uextend` rule moved to -3):
      `uextend` of a clean narrow value is a passthrough;
    - `is_nonzero` rule 4: a clean i8/i16 tests with `cbnz w` instead of
      `tst #0xff` / `uxth`;
    - `is_nonzero` rules 5/6 (`narrowext_tst_mask`): a single-use narrow
      `ireduce` or `band (ireduce y), k` tests the unmasked source —
      `tst y, #W-1` / `tst y, #k&W-1` — instead of materialising the
      value's `uxtb`/`uxth`/`and` (LLVM's `tst w, #0xff` shape). `y` goes
      in via `lo_reg`, not `put_in_reg`: an `ireduce.i8 (i128)` source is
      a register pair and only its low half is ever tested (rustlantis
      seed 21920, fixed 2026-11-11);
    - `band_ireduce_imm` (priority 30): `band (ireduce x) k`, canonical `k`,
      masks `x`'s register directly, so the `ireduce`'s `uxtb` (patch 36)
      is not materialized. `x` goes in as a plain register (`alu_rr_imm_logic`
      / `alu_rrr`): through `alu_rs_imm_logic_commutative` an `ishl.i64 y, 34`
      defining `x` folded into `and w, w, w, lsl #2`, its amount masked by the
      narrow type (rustlantis seed 12309, fixed 2026-10-27).
    - call args: `Lower::gen_call_args`/`gen_return_call_args` take a
      `skip_uext` bitset (`call_arg_uext_skips` maps the call's narrow
      operands through `value_regs` and asks the new
      `LowerBackend::narrow_arg_uext_clean`); `ABIMachineSpec::
      gen_call_args` then takes a clean i8/i16 `uext` register slot's
      source reg as-is, dropping the `uxtb`/`uxth` before the call
      (172 of 1447 on regex-syntax; stack slots still widen);
    - narrow compare of `isub`/`iadd`-by-constant against a constant
      (`narrow_addsub_cmp` + `emit_icmp_addsub_k`, `emit_icmp` rules
      10/11): for eq/ne the constant is rolled (`(c∓j) mod W == k` is
      `c == (k±j) mod W` — one `cmp` on `c`, the arithmetic goes dead);
      for the unsigned relations the unmasked 32-bit `sub c, j` (the
      `iadd` j ≥ W/2 form rewritten to `sub c, W-j`) orders identically
      to the masked result against `k` whenever the bound `j + k' ≤ W`
      (`Sub`) or `k' ≤ j` (`Rewrite`) holds, so the operand's
      `uxtb`/`uxth` is never materialized. `put_in_reg_uext_narrow_maybe`
      still widens a dirty operand before the sub/cmp — the bounds are
      checked against `c & mask` either way (886 uxtb/uxth and 1510
      insns off rust-html-rewriter's benchmark, -6144 B __text).
    `PLIRON_NARROWEXT_MASK=<bits>` (default all) keeps only some users live,
    for bisecting: 1 extra facts, 2 return, 4 `uextend`, 8 `cbnz`, 16 `band`,
    32 narrow `ushr`-of-clean (a narrow `lsr` result is always canonical)
    plus `bor`/`band`/`bxor` with a constant `ushr` operand folding to
    `orr`/`and`/`eor ..., lsr #k` when the shifted value is clean,
    64 `ireduce` passthrough when `wide_uext_clean` proves the wide
    source already zero above the destination width (small-const `select`
    arms, narrower `uextend`s, masked `band`s, top-byte `ushr`s),
    128 `ireduce` source fusions (`ireduce (ushr x, k)` → one `ubfm`,
    `ireduce` of a single-use `load` → narrow `uload`, byte/halfword
    `store`/`istore8`/`istore16` of an `ireduce` stores the wide
    register), 256 `ireduce` consumer sinks: `ushr` of a narrow `ireduce`
    by a constant → `ubfx` on the wide register, `ireduce (ireduce x)`
    extends once, and `select` arms that are `ireduce`s read the wide
    source directly (the low bits are exact and a `select` result is
    modelled dirty anyway), 512 call-arg `uext` skip, 1024 narrow
    `iadd`/`isub`-by-const `icmp`-vs-const fusions and the same fold on
    a `br_table` bounds check (`uextend (iadd c, -s)` index →
    `sub c, s; cmp c-s, N` when `s + N <= W`), 2048 blockparam and
    `uext`-declared call-result cleanliness (the oracle extensions
    above; −315 uxtb/uxth and −2112 B `__text` on rust-html-rewriter's
    benchmark). A dirty-source
    passthrough variant of 256 was tried and reverted: it converted one
    shared `uxtb` into one extension/test per fusing use and grew
    regex-syntax `.text`.

63. Shared `br_table` split-edge blocks (`PLIRON_EDGEDEDUP`, default on,
    `=0` off; `src/machinst/blockorder.rs`, `src/machinst/lower.rs`). Table
    entries passing the same block call (target and args) map to one
    `CriticalEdge` lowered block instead of one identical `mov*; b` block
    each. `lower_branch_blockparam_args` skips the repeated successor so
    regalloc2 sees each CFG edge once (a repeat would read as a critical
    edge); repeated successors carry no args. The jump table itself keeps
    one entry per case, now pointing at the shared label.

66. Edge-block tail merging, `PLIRON_EDGEMERGE=1|2` (default mode `1`,
    `=0` off; `src/machinst/vcode.rs` `emit` and `edge_merge_key`, plus
    `MachBuffer::alias_label` in `src/machinst/buffer.rs`). Before
    emission, every block that is only regalloc edits (moves, spills,
    reloads) and an operand-less jump is keyed by (edits, successor,
    indirect-target flag). The first block in emission order with a key is
    emitted. A later block with the same key (a dup) is not emitted, and
    its label becomes an alias of the first copy's label. Predecessor
    branches and jump-table entries resolve through the alias, and
    MachBuffer folds `b.c L; b dup; L:` into `b.!c canon`. With `=1`, a
    hot dup is kept when its predecessor is the block emitted just before
    it (the dup is that block's fallthrough) or when its successor comes
    next: merging it would add a taken branch on that path (+9% on
    `tokenize`). `=2` merges every dup. The entry block and loop heads are
    never merged. Merging is off under `machine_code_cfg_info`, which
    needs every block's start offset. Under `-g` merging stays on: the
    jump of a dropped block has no offset, like a cold-block inst, so `-g`
    changes no code. On regex-syntax, `=1` removes 1,291 `b`s and 14.7 KB
    of `__text`, and `=2` removes 1,716 `b`s and 20.4 KB
    (docs/history/2026-10-27-branches.md).
67. Shared epilogue, `PLIRON_EPIMERGE=1|2|3|4|5` (default mode `5`, `=0` off;
    `src/machinst/vcode.rs`). The first `return` that merges binds a label
    in front of its epilogue. Each later merging `return` jumps to that
    label in place of its own copy. `=2` merges every epilogue of 2 or more
    insts — the `ldp x29, x30, [sp], #N; ret` form included (−453 `ret`s,
    −1,728 B `__text` on rust-html-rewriter's benchmark). `=1` merges an
    epilogue of 5 or more insts, or any epilogue in a cold block: `fib`'s
    3-inst base-case return was +8% when merged prior to shrink-wrapping
    (post shrink-wrapping `fib`'s base case is frame-only and unaffected,
    but `=2` still costs +0.76% paired cycles / +1.13% median / +0.145%
    retired instructions on `rust-protobuf` under `placement.py` by
    merging hot 2-4 inst returns in `decode_varint`, `decode_varint_slow`,
    `string::merge`, `uint32::merge`, `uint64::merge`, `bool::merge`,
    `hash_map::merge`, and `RawVecInner::grow_amortized`; `=3` is also a
    real loss at +2.02% paired cycles / +0.142% retired instructions). Frameless `ret`
    stays inline, and return calls are not changed. `=3` (opt-in) keeps
    the `=2` merge set but hosts the shared epilogue at the hottest
    `return` by `block_freq` rather than the first one in emission
    order, so the hottest exit falls through and colder returns pay the
    `b`; without frequency data the first `return` wins as under `=2`.
    `=4`/`=5` (opt-in) instead shrink the merge set: only a `return`
    that is cold — by block-order cold mark or a `block_freq` of at
    most 2% of the entry's — jumps to the shared copy, so a hot exit
    never pays a taken `b`; `=5` additionally keeps the `=1`-style
    unconditional merge of 5+-inst epilogues.
68. Eager bare-jump label aliasing, `PLIRON_BJALIAS` (default `1`,
    `=0` off;
    `src/machinst/vcode.rs` `emit`). A block that is a single
    operand-less `b label` with no regalloc edits emits nothing:
    `MachBuffer` aliases its label to the target — but only lazily, once
    the block's `b` reaches the buffer tail. Forward branches to the
    block have by then left the branch-purgatory window, so a `b` to a
    bare-jump block whose true target lands on the next instruction
    survives as a dead `b .+4` (rust-html-rewriter carried 616 of them).
    With `=1`, emission computes the bare-jump blocks up front, resolves
    chains of them to the final non-bare successor (cycles — `b .` and
    mutual loops — keep their code), aliases their labels, and skips
    their emission like an edge-merged dup. Every branch to such a block
    then resolves to the real target while it can still fold at the
    tail: 616 dead `b`s drop to 7 (−1,024 insns, −1,130 `b`s on
    rust-html-rewriter). The entry block, `noret_dead` blocks (which
    bind a label without code), and `machine_code_cfg_info` compiles are
    excluded. The remaining dead `b`s are odd landing-pad/edge pairs.

Fix: `iadd_ushr_right`/`iadd_ushr_left` (the add-with-`lsr` folds from
a47132a) matched any scalar width up to 64 bits. An i8/i16 operand's
register has unspecified bits above its width, which `lsr #k` shifts into
the sum; plain `ushr` lowering zero-extends first. They now require
`ty_32_or_64`, like the `band`/`bxor` shifted-operand rules (fuzz seeds
1939 and 3441; tests/narrowlsr).

- `src/machinst/abi.rs`: `pliron_last_frame()` returns the frame breakdown
  (stack slots, spill slots, clobber saves, outgoing args) of the last
  function the thread compiled, for `PLIRON_FRAME_INFO`. Debug aid only.
- `src/opts/remat.isle` (+ `pliron_remat_saddr` in `prelude_opt.isle` and
  `opts.rs`): rematerializes `stack_addr` per use (default on since
  2026-10-27; `PLIRON_REMAT_SADDR=0` turns it off)
  block, as LLVM's RA does for frame indices, instead of keeping one
  GVN'd frame address live across calls.
- `PLIRON_REMATCALL` (default on since 2026-10-27, `=0` turns it off; `src/egraph/elaborate.rs`,
  `src/opts/remat.isle`, `pliron_remat_call` in `prelude_opt.isle` and
  `opts.rs`; `egraph::elaborate` made `pub(crate)` for the switch): marks
  one-instruction `iconst`s (`imm64_remat_cheap`) for remat again, and the
  elaborator's two loop rules in `maybe_remat_arg` (never into a deeper
  loop, never into another block of the def's loop) give way when the
  use block's innermost loop contains a call (`Elaborator::call_loops`,
  one pass over the blocks). A constant hoisted above such a loop
  otherwise lives across its calls in a callee-saved register or a spill
  slot: regex-syntax reloaded spilled 0/1/-1/element sizes 778 times (with
  `PLIRON_COLDCOPY=1`; 1,319 without).
  Call-free hot loops keep the old rules. docs/history/2026-10-27-spills.md.
- `PLIRON_REMATLOOP` (default off since 2026-10-28, `=1` restores; same
  `maybe_remat_arg`): rematerializing into another block of the def's own
  loop. Default-off avoids a second per-trip copy of e.g. `byte - '0'`
  past the digit test (parse_only); sieve layout-checked
  (docs/history/2026-10-27-slow-kernels.md).

64. Deferred narrow jump tables (`PLIRON_JT_NARROW`, default on since
    2026-10-28, `=0` off; docs/history/2026-10-27-jump-tables.md).
    `src/machinst/buffer.rs`:
    `MachDeferredJumpTable` records, `can_defer_jump_table`,
    `defer_jump_table`, and `emit_deferred_jump_tables`, which `finish`
    runs after the last island — every label is bound and nothing can move
    — to write each table at the end of the function with 1-, 2- or 4-byte
    unsigned entries `(target - lowest target) / unit`, the narrowest that
    fits, then patch the dispatch's table address, base address and entry
    load. Labels go through `resolve_label_offset`, so aliased (jump-only)
    targets resolve to their final block. `src/machinst/vcode.rs`: per
    block in emission order, a sound bound on everything still to come
    (every inst and regalloc edit at worst-case size plus a veneer,
    constant re-emission and island jump; epilogues; 4 bytes per CFG edge;
    padding), so deferral happens only where both placeholders provably
    stay in pc-relative range; otherwise the stock inline table is used.
    `isa/aarch64/inst/emit.rs` (`JTSequence`): `adr; ldr{b,h,} [uxtw];
    adr; add lsl #2; br`, one instruction more than the stock sequence,
    table out of `__text`'s hot path. `isa/x64/inst/emit.rs`
    (`JmpTableSeq`): `lea; movz{bl,wl}/movl (NOP-padded); lea; add; jmp`,
    unit 1, the default as the last entry as before. `PLIRON_JT_WIDTH=2|4`
    forces a minimum width (tests). Tests: `pliron-clif-opt/tests/jt_narrow*.rs`
    (run the machine code; x86-64 under Rosetta with
    `--target x86_64-apple-darwin`).

65. No trap after a noreturn call (`TrapCode::NORETURN_CALL`, user code
    250; only pliron's lowering emits it, under `PLIRON_NORETTRAP`
    (default on; `=0` off); docs/history/2026-10-27-noreturn-trap.md).
    `src/ir/trapcode.rs`: the constant. `src/machinst/mod.rs`: provided
    `MachInst::{trap_code, elide_noreturn_continuation,
    noreturn_continuation}`, implemented for aarch64 (`Udf`, `Call`,
    `CallInd`) and x64 (`ud2`, `CallKnown`, `CallUnknown`).
    `src/machinst/buffer.rs`: `last_call_ret_addr`. `src/machinst/abi.rs`
    + `isle.rs`: `TryCallInfo::continuation_elide`; both ISA emitters
    skip the inline continuation trap when it is set.
    `src/machinst/vcode.rs` (`emit`), each only when another block follows
    in emission order (the last block keeps its trap, so a return address
    never points past the function; LLVM drops these traps under
    `NoTrapAfterNoreturn` and likewise keeps one where the call would end
    the function):
    - a `NORETURN_CALL` trap whose previous inst in its block is a regular
      call, and which sits exactly at that call's return address (no
      regalloc edit, pad or island in between), is not emitted;
    - a `try_call` whose continuation is a lone `NORETURN_CALL` trap gets
      `continuation_elide`: nothing after the `bl`/`call`;
    - `noreturn_dead_blocks`: blocks reached only through such a
      `try_call`'s normal-return edge (the lone trap block, or the
      split-edge block in front of it; one forward walk from the entry)
      bind their label and emit nothing. Off under
      `machine_code_cfg_info`.
    `PLIRON_NORETUDF` (default on; `=0` off) additionally drops the
    last-block `NORETURN_CALL` trap: the call's return address then
    points past the function, but DWARF unwind lookups use
    `ret_addr - 1`, which still lands on the `bl` (LLVM emits no trap
    there either). Not on Windows: `RUNTIME_FUNCTION::EndAddress` is
    exclusive and `RtlLookupFunctionEntry` matches the raw return PC
    against `[begin, end)`, so a call ending a function resolves to no
    entry, the frame is treated as a leaf and the OS unwind derails
    (observed: a multi-frame `catch_unwind` dispatch looped on a `ud2`
    and the personality was never invoked). `VCode::keep_tail_trap`
    (set from the triple in `machinst::compile::compile`) keeps the
    last-block trap and, after the emit loop, appends `TRAP_OPCODE`
    whenever the buffer still ends at a call's return address (e.g.
    `continuation_elide` followed by only dead/zero-byte blocks).
    −1.1 KB and −323 `udf`s on regex-syntax. Covered by `optin:` gate
    runs of `noret`, `unwind` and `unwindstd`.
    Tests: `pliron-clif-opt/tests/noret_trap.rs` (trap and call-site
    records, incl. the pinned-windows-triple tail-keep case; x86-64
    under Rosetta with `--target x86_64-apple-darwin`).

66. Egraph elaboration: loop stack by loop nest (`PLIRON_ELABLOOPS=1`,
    opt-in; `src/egraph/elaborate.rs`, `Elaborator::start_block`). The
    elaborator pops a loop's `LoopStackEntry` as soon as the domtree
    preorder visits a block outside that loop. A loop's exit block is
    dominated by the header, so it can come before the rest of the body
    among the header's domtree children; every body block visited after
    it then sees no entry for its own loop and its invariants are placed
    in the body instead of the hoist block (parse_only's `ptr + len` end
    pointer recomputed per digit: 9 instructions per digit instead of 8).
    Under the knob, `start_block` rebuilds `loop_stack` from the block's
    loop nest (`innermost_loop` → `loop_parent`), using the entry
    recorded when each header was visited (`loop_entries`; headers
    dominate their bodies, so the entry exists, and the hoist block still
    dominates the body, so the scope depth it carries is still open).
    Test: `pliron-clif-opt/tests/elabloops.rs`.
    `PLIRON_ELABHOT=1` (opt-in) is a narrower form: in the pop-on-leave
    mode, a block whose own loop was popped gets the entry back when the
    loop contains no call and the block dominates every latch (it runs
    on each completed iteration). Loop-exit edge blocks (`edgesink`) are
    domtree children of in-loop blocks, so a byte-scan loop with sunk
    exit values hits the pop: `scan_while`'s 64-bit mask constant and
    `base + len` are rebuilt each trip (10 instructions against 7 with
    the knob). Exact counts on pulldown-cmark say the hoist still loses
    without a trip count: +0.5% executed instructions (`ELABLOOPS=1`:
    +2.4%) — its loops make a trip or less, so the preheader work is
    the larger cost. Opt-in until hoisting can see trip counts.

68. aarch64 `fvdemote_f16` to a 64-bit `f16x4` (`src/isa/aarch64/lower.isle`):
    one `fcvtn v.4h, v.4s` (matching x64's `(multi_lane 16 4)` arm). CubeCL's
    4-lane f16 lines are an `F16X4` leaf under `types::NATIVE_F16`; without
    the rule every such kernel panicked in the JIT ("should be implemented
    in ISLE"). Test: `pliron-clif-opt/tests/f16x4_demote_aarch64.rs`.

69. aarch64 scalar f16<->f32 `fcvt` encoding (`src/isa/aarch64/inst/emit.rs`):
    #44's `FPUOp1::Cvt16To32`/`Cvt32To16` had bits 20:15 = 000000/000011
    (`fmov h,h` / `fsqrt s,s`) instead of 000100/000111, so every scalar
    f16 widen/narrow produced garbage (the vcode text still said `fcvt`).
    Test: `pliron-clif-opt/tests/aarch64_f16_cvt_encoding.rs` (checks the
    emitted words).

70. aarch64 `brif (band (ireduce y), 2^k)` / `brif (icmp eq (band (ireduce y), 2^k), 0)`
    (`src/isa/aarch64/lower.isle`, `PLIRON_TBNZ_IREDUCE=1`, opt-in): `tbnz`/`tbz`
    on `y`'s own register. The i8/i16 `ireduce` rule (patch 36) materializes
    `uxtb`/`uxth`, which only clears bits a single-bit test never reads
    (`bl f; uxtb w3,w2; tbnz w3,#0`, 149 sites in regex-syntax; -172 `uxtb`).
    Test: `pliron-clif-opt/tests/tbnz_ireduce.rs` (two fail with the knob off).

71. aarch64 rotate folding into logic ops only for single-use rotates
    (`src/isa/aarch64/lower.isle` `*_ror_op`/`*_rol_op`, `rot_fold_ok` in
    `src/isa/aarch64/lower/isle.rs`; `PLIRON_RORFOLD_MULTI=1` restores the
    old rule). Upstream folds `bxor/band x, (rotr y, k)` into `eor/and x, y,
    ror #k` whatever the rotate's other uses; with another use the `ror` is
    emitted anyway, so the fold duplicates it and puts a shifted-operand op
    (2-cycle latency on Apple cores, 1 for the plain op) on the dependency
    chain. LLVM folds only single-use shifts (`isWorthFoldingALU`).
    blake3's compression: 1.39x -> 1.13x LLVM's
    (docs/history/2026-10-31-tune-heldout.md). Test:
    `pliron-clif-opt/tests/rorfold_multi_use.rs` (the multi-use case fails
    with the old rule).

    `PLIRON_RORFOLD_DIRECT=1` (2026-11-26, opt-in) also folds when the
    rotate has at most one *direct* use (`value_direct_uses`) even if the
    transitive `ValueUseState` is `Multiple` — i.e. the single consumer's
    own result fans out (a loop's `bxor` feeding both the backedge and the
    exit args). The mark exists for producers that could be emitted once
    per consumer site, but a fold here never materializes the rotate: with
    one direct use the `ror` simply dies — strictly fewer instructions, no
    added latency (the blake3 hazard is the genuinely multi-use case,
    still refused). SipHash-1-3's chunk loop (`RandomState::hash_one` on
    regex's DFA-state cache) is exactly this shape: -163k executed
    instructions on regex (aarch64-linux callgrind), loop 21 -> 17 insts.
    Test: `pliron-clif-opt/tests/rorfold_direct.rs`.

72. aarch64 unsigned-carry idiom (`src/isa/aarch64/lower.isle`
    `iadd_carry_*`, `carry_cinc_on` in `src/isa/aarch64/lower/isle.rs`;
    `PLIRON_CARRYCINC=0` disables): `iadd x, (select (icmp ult (iadd a b), a|b), 1, 0)`
    and the `uextend` form lower to `cmn a, b; cinc x, hs` (LLVM's
    `adds`/`cinc`) instead of `add; cmp; cset; add`. The sum keeps its own
    `add` for other uses. In a multi-word add the carry is loop-carried, so
    the chain drops from four dependent instructions to two:
    num-bigint-dig's Montgomery loop, blind-sig 0.88 s -> 0.67 s (LLVM
    0.54 s). Test: `pliron-clif-opt/tests/carry_cinc.rs` (fails with the
    rule off).

73. `remat_sink` (`src/context.rs`, the post-egraph clone of
    `symbol_value`/`func_addr`/`tls_value` into loop use blocks) now runs on
    x86-64 only: there the clone is one RIP-relative `lea`, on aarch64 it is
    `adrp` + `add` per iteration (pulldown-cmark's escape-table scan; LLVM
    hoists). `PLIRON_REMATSINK=1` sinks on every target, `=0` nowhere. The
    pliron-side `splink` address cloning and `licm`'s skip of symbol
    addresses changed the same way (`PLIRON_SPLINK_ADDR=1`,
    `PLIRON_LICM_SYM=0`). Test: `pliron-clif-opt/tests/symaddr_loop.rs`
    (fails with `PLIRON_REMATSINK=1`).

74. aarch64 64-byte loop placement (`src/machinst/vcode.rs`,
    `MachInst::fixed_inst_size`, `MachBuffer::require_alignment`;
    `PLIRON_ALIGN64=0` disables): with fixed-size instructions, a loop
    whose estimated size (instructions + regalloc edits) fits in 64 bytes
    and would straddle a 64-byte line gets its head padded to the next
    line, and the function asks for 64-byte alignment so the offset is
    absolute. The kernel A/B saw chars_ascii at 1.77x with byte-identical
    code whose 36-byte loop crossed a 64-byte boundary.

75. Call arguments detached from the ABI's fixed registers
    (`src/machinst/lower.rs` `arg_detach`; `PLIRON_ARGCOPY=0` disables):
    the call-side twin of `ret_detach`. An argument whose value has other
    uses (or is a block param) is copied into a fresh vreg before the call.
    Otherwise regalloc2 merges the value into a bundle whose requirement
    is the argument register everywhere (`compute_requirement` ->
    `FixedReg`); every call clobbers it, so the bundle splits into minimal
    pieces with the gaps on the stack. serde_json's `serialize_str` stored
    and reloaded its string base every byte of the escape loop because the
    base was also `memcpy`'s `x1`; 64 -> 42 stack accesses in the function.
    LLVM gets this from a `COPY` to the physical register at the call.

76. Rematerialization at reloads (`src/machinst/vcode.rs` `remat_def`,
    `MachInst::rematerialize`; aarch64 `MovWide`, `LoadExtNameNear`,
    `LoadExtNameGot`; `PLIRON_REMAT=0` disables): a reload of a vreg whose
    definition is a single register-free instruction (a constant or a
    symbol address) re-executes that definition into the target register
    instead of loading the spill slot. Needs the destination vreg of each
    edit (vendored regalloc2 `Output::edit_vregs`). serde_json's escape
    table address was reloaded from the stack every byte; with 75 the loop
    has no stack traffic (42 -> 32 in the function). Test for 75 and 76:
    `pliron-clif-opt/tests/ra_callarg_remat.rs` (fails with either off).

77. Dead spill stores of rematerialized values (`src/machinst/vcode.rs`
    `dead_slots`; `PLIRON_REMAT_STORE=0` keeps them), plus `orr rd, xzr,
    #imm` (bitmask immediates) in aarch64 `rematerialize`. With 76 a
    constant's reloads re-execute its definition, but its spill store at
    the definition stayed. A slot whose every read is a rematerialized
    reload (no plain reload, no instruction operand in it; checked per
    slot because regalloc2 shares a slot across a spillset's vregs) gets
    no stores. Off when debug value labels exist (they may name the slot).
    regex's `Utf8Sequences::next`: 136 -> 111 spill stores; held-out
    geomean 1.280 -> 1.264 (5 rounds, interleaved). Test:
    `pliron-clif-opt/tests/ra_callarg_remat.rs` `no_stores_into_remat_only_slots`.
    `PLIRON_REMATGOT=0` (aarch64 `inst/mod.rs` `remat_got`) excludes
    `LoadExtNameGot` from `rematerialize`: re-executing the GOT form at a
    reload is `adrp`+GOT-`ldr` (two instructions, the second a memory
    load depending on the first) where the spill reload it replaces is a
    single `ldr`. Re-materializing it also cancels any loop-invariant
    symbol hoisting under spill pressure (the hoisted vreg spills, the
    reload re-executes the GOT load inside the loop — exactly the cost
    the hoist removed). `LoadExtNameNear` (`adrp`+`add`, no memory) is
    unaffected.

78. Opt-in constant sinking into calling loops (`src/context.rs`
    `const_sink`, aarch64, `PLIRON_CONSTSINK_OLD=1`, shared
    `PLIRON_CONSTSINK` with the other sinks until 2026-11-25): a one-instruction
    constant used in a loop that contains a call, but defined outside
    it, gets a copy just inside the outermost such loop (the use block,
    or the preheader of the call-free loop the use sits in). pliron's
    licm hoists every constant out of every loop; across a call each
    then needs a callee-saved register or a spill slot. Held-out A/B
    (5 rounds): 1.274 vs 1.264 without; stays off. The aarch64
    `ImmLogic` bitmask-immediate oracle is `#[cfg(feature = "arm64")]`
    gated so non-arm64 hosts still compile (it reports false there).

79. Rematerialization-aware spill weights (`PLIRON_RA2_REMATW`, default
    `7` since 2026-11-18, `=0` off; `VCode::compute_remat_vregs`, vendored
    regalloc2 `Function::is_remat` / `rematw_mode`): a bundle whose vregs
    are all single-def rematerializable values gets a reduced weight
    instead of pliron's long-range sqrt favor. Mode `7`: `/2` only when
    uses ≥ `PLIRON_RA2_REMATW_MINUSSES` (default 8). Plain `/2` (`=1`)
    cost protobuf `merge_loop` +205k; the use floor keeps pulldown's
    `parse_block` win (−0.21% non-nop, copies=2) with protobuf +0.017%.
    Spill-weight membership uses `MachInst::rematerialize_cheap` by
    default (aarch64: `MovWide` / ImmLogic `orr xzr` / VecDup* /
    `FpuMoveFPImm` — not `LoadExtNameNear`/`Got`), matching LLVM's
    `isTriviallyReMaterializable`, Go's constants-only remat, and GCC
    LRA's no-memory remat candidates. `PLIRON_RA2_REMATW_CHEAP=0`
    restores every `rematerialize` form for the weight set; reload
    remat via `edit_vregs` still remats symbol loads either way.

80. 64-bit integer vector shifts on aarch64 (`src/isa/aarch64/lower.isle`):
    upstream's `ishl`/`ushr`/`sshr` vector rules match only 128-bit types,
    so `ushr.i32x2` (zmij's `vshr_n_u32`) failed with "should be
    implemented in ISLE". The same rules now also match `ty_vec64_int`
    (I8X8, I16X4, I32X2) on the `.8b/.4h/.2s` arrangements; the emitter
    already set the Q bit from the size. Priorities -10..-12: ISLE cannot
    prove the two extern type extractors disjoint. Test: simdshift's
    `neon` (`ushr.2s`), `narrow` and `varshift` (`dup` + `ushl`/`sshl`).

81. aarch64 `rematerialize` also takes vector and FP immediates
    (`VecDupImm` = `movi`/`mvni`, `VecDupFPImm`, `FpuMoveFPImm`). Every q
    register is caller-saved, so a splat constant live across a call
    spilled: serde_json's `skip_to_escape` stored its three escape-scan
    masks and reloaded them in every scan block (28 -> 8 stack accesses).

82. aarch64 callee saves at fixed offsets after one `sp` adjustment
    (`src/isa/aarch64/abi.rs` `flat_save_slots`; `PLIRON_A64_FLATSAVE=0`
    keeps upstream's pushes). Upstream pushes each pair with
    `stp ..., [sp, #-16]!` and pops with `ldp ..., [sp], #16`: every one
    writes `sp` back, a serial chain through `sp` on every call. Same
    frame layout and unwind offsets; used when the frame record is set up
    (FP-based CFA) and the incoming-arg area is not resized for tail calls;
    the clobber area and fixed frame share one `sub` when all slots stay
    in `stp`'s +504 range. Measured (dynstack.py): prologue/epilogue was
    the largest excess sample class (pulldown +171, serde_json +114);
    held-out geomean 1.292 -> 1.269.

83. vcode disassembly names the CLIF block (or critical edge) each block
    lowers (`block7: ; block158`), so `clif-check codegen` can weight code
    by CLIF loop depth.

84. Shrink-wrapping (`PLIRON_SHRINKWRAP`, aarch64; default on since 2026-11-17, `=0` off):
    `VCode::pliron_shrink_wrap` picks the save block (nearest common
    dominator of blocks that need the frame, climbed off cycles until every
    block reachable from it is dominated by it); the frame record stays at
    entry, callee saves and frame allocation move to that block
    (`Callee::gen_prologue_setup`/`gen_prologue_body`), and a return outside
    it gets `gen_epilogue_frame_only`. `MachInst::pliron_frame_free`
    (aarch64 whitelist) marks instructions that may run before the saves.
    `Context::shrink_split` (CLIF, before lowering) makes the save block's
    live-ins block params, clones constants into it and duplicates small
    shared return blocks; the vendored regalloc2 `Function::no_param_merge`
    keeps those params from merging back with their inputs. Correct on the
    full test suite; applies to 2 of 26 hot functions; neutral in two
    held-out A/Bs, so off.

85. Loop-exit constants on the exit edge (`src/context.rs`
    `exit_const_sink`, post-egraph; `PLIRON_EXITCONST=0` disables). The
    egraph rematerializes a constant in the block that uses it; a branch
    argument's user is the branch, so a loop latch passing `(255, 0, 0, 0)`
    to its exit block materialized them every iteration. A constant whose
    every use is an argument of one exit edge (target outside the source
    block's innermost loop) moves into a new edge block that jumps to the
    target. pulldown-cmark's `parse_block` scan: latch `add; cmp; b.lo`
    instead of five instructions. Test: `pliron-clif-opt/tests/loop_exit_codegen.rs`.

86. Shared amodes need two direct uses (`src/machinst/lower.rs`
    `amode_shareable`; `PLIRON_AMODESHARE_DIRECT=0` restores the old test).
    `value_ir_uses` is propagated through results, so a single-use
    `base + index` whose loaded value has two uses read `Multiple` and was
    kept whole (`add x5, x19, x27; ldurb w5, [x5]` instead of
    `ldrb w5, [x19, x27]`).

87. Opt-in load rematerialization (`src/context.rs` `load_remat`,
    `PLIRON_LOADREMAT=1`, `PLIRON_LOADREMAT_DIST`): a `notrap` load is
    re-issued before a use more than DIST instructions after the previous
    copy, within one block, when no store/call/side effect intervenes.
    blake3's `compress_pre`: 67 -> 11 stack loads, 16 -> 10 stores, but no
    runtime change (its time is the round functions' dependency chains,
    not the spill traffic the profile samples land on), so it stays off.

88. aarch64 low-half vector extracts (`src/isa/aarch64/lower.isle` bitcast
    rules 8, 9): `bitcast.<64-bit vec> (extractlane.i64 (bitcast.i64x2 v)
    0)` is `v`'s register (no `mov x, v.d[0]; fmov d, x`), and when `v`
    is an `unarrow` only its low half is narrowed (`sqxtun`, no
    `sqxtun2`). memchr's movemask through pliron's `vtrunc`: 8 -> 4
    instructions.

89. aarch64 `shrn` (`VecShiftImmOp::Shrn`, `inst.isle`/`emit.rs`/`mod.rs`,
    encoding test in `emit_tests.rs`): shift right narrow, low half; `size`
    is the destination arrangement. `lower.isle` extractlane rule 4: the
    4-bits-per-byte movemask `extractlane.i64 (bitcast.i64x2 (unarrow
    (band (ushr m, 4) 0x00ff..) _)) 0` (splat or `vconst` mask) is `shrn
    v.8b, m.8h, #4; fmov x, d` instead of `ushr; and; sqxtun; sqxtun2;
    mov` (pliron's `bytescan`).

90. Emit-time post-index sweep (`machinst/vcode.rs`): a chain element
    at offset 0 whose writeback step is 0 (a load and a store at the base
    before `add base, base, #c`) stays a plain access instead of
    `ldr x, [base], #0` (a writeback micro-op for nothing). Not at a
    nonzero offset: chain offsets are from the original base, which
    earlier writebacks have advanced by that offset.

91. Flag twins (`machinst/vcode.rs` emit-time sweep, before pair fusion;
    `MachInst::flag_twin_candidate`/`flag_twin`/`nzcv_free`, aarch64 in
    `inst/emit.rs`; `PLIRON_FLAGTWIN=0` disables). `add d, a, b` followed
    in its block by `adds xzr, a, b` (or `sub`/`subs xzr` with the same
    operand order, and the `#imm12` forms) becomes `adds d, a, b` and the
    compare is squashed. Lowering cannot keep flags live across
    instructions, so a sum stored as a value and tested for its carry
    computed twice: num-bigint-dig's `mac_with_carry` in montgomery's
    inner loop, `add; str; cmn; csinc` -> `adds; str; csinc`. Every inst
    in between must be `nzcv_free` (no flag reads or writes) and not
    write `a`/`b`; `d` may not be `a` or `b`; no regalloc edit in between.
    Test: `pliron-clif-opt/tests/flag_twin_codegen.rs`.
92. Unchecked jump tables (`PLIRON_SWITCH_KEEPDEAD=0` disables; extern
    `jump_table_default_dead` in `prelude_lower.isle`/`machinst/isle.rs`,
    rules in `x64/lower.isle` and `aarch64/lower.isle`, `checked` field on
    aarch64 `JTSequence`): a `br_table` whose default block starts with
    `trap user2` (pliron's `unreachable`) has an out-of-range index as UB,
    so it skips the bounds clamp (x64 `cmp; cmov`; aarch64 `cmp` plus the
    default-entry clamp, replaced by one `mov`). Test:
    `pliron-clif-opt/tests/switch_dead_default.rs`.
93. Reload CSE (`PLIRON_RELOADCSE=0` disables, `machinst/vcode.rs` `reload_cse`, run
    with reload PRE as `post_alloc` at emission and under
    `PLIRON_RELOADPRE_CHECK=1`'s checker): regalloc2 reloads a spilled
    value before each use, often into a fresh register, so one stretch of
    code loads the same slot several times (pulldown's
    `handle_inline_pass1`: `[sp, #0x3c0]` into four registers). Tracking
    which registers hold which slot through each block, and into a block
    from its only predecessor, a reload into a register already holding
    the slot is dropped and one into another register becomes a register
    move. Rematerialized values are skipped. pulldown: 206 stack loads
    become moves.
94. Spill CSE (on since 2026-11-02, `PLIRON_SPILLCSE=0` disables; in `reload_cse`): a spill of a
    register already known to hold that slot's value is dropped, and the
    register/slot facts flow into every block as the intersection over
    its predecessors, iterated optimistically to a fixpoint (nothing is
    rewritten unless it settles within 8 rounds), so they survive loop
    headers. Dropping a reload or a store leaves the register and slot
    contents unchanged, so the facts don't depend on the rewrites.
    pulldown with its `parse_line` closure inlined
    (`PLIRON_INLINE_FREEMUL=12`): the special-byte scan loop reloaded a
    loop invariant and stored it straight back every iteration. pulldown:
    394 spill stores dropped (2,936 -> 2,542); checker clean.
95. Extra allocatable integer registers (`aarch64/inst/regs.rs`
    `x17_allocatable`/`x30_allocatable`, `aarch64/abi.rs`
    `get_machine_env`/`get_regs_clobbered_by_call`/`compute_frame_layout`,
    `aarch64/inst/emit.rs` `LoadAddr`, `aarch64/inst/mod.rs` veneers).
    Cranelift reserves x16 and x17 as emit scratch and never allocates
    the link register: 26 integer registers to LLVM's 29. x17's
    post-regalloc users are the prologue's stack-limit check and probe
    loop (nothing is live there), `LoadAddr`'s large-offset path (now
    uses `rd`, or x16 when `rd` is the base) and the 26-bit branch veneer
    (now saves x17 below sp around its use). x30 is clobbered by every
    call, and a function that allocates it sets up the frame record so the
    prologue saves it and the epilogue restores it before `ret`. Not
    safe with `get_return_address`, which pliron emits only for wasm.
    **`PLIRON_X17` default on since 2026-11-18** (`=0` off): callgrind
    non-nop blind-sig -0.16%, pulldown -0.10%, protobuf -0.08%,
    compression +0.004%, the rest within 0.02%. `PLIRON_X30=1|2` stays
    opt-in: with X17, `=1` takes blake3 `compress_in_place` -669k but
    costs pulldown +0.42%; `=2` helps pulldown but costs blind-sig.
96. Alignment knobs: `PLIRON_LOOPALIGN=<bytes>` (power of two, default
    16; `machinst/vcode.rs` loop heads) and `PLIRON_FNALIGN=<bytes>`
    (aarch64 preferred function alignment, `aarch64/inst/mod.rs`).
    Across 3 function orders x 4 stack pads loop heads at 32/64 cost
    regex 2.5%/4% (NOPs on inner-loop entry); 64-byte functions are
    within noise. The aarch64 function default is 16, the minimum that
    keeps buffer-relative 16-byte loop pads aligned; 32 cost regex-syntax
    about 9.7 KB of inter-function padding without a measured runtime win.
97. regalloc2 decision logging hook (debug): `lib.rs` re-exports
    `regalloc2::set_explain` as `ra_set_explain`; `machinst/compile.rs`
    dumps the pre-regalloc VCode when regalloc2's explain flag is set, so
    pliron's `PLIRON_RA_EXPLAIN=<symbol substring>` shows a function's
    VCode next to its allocation decisions (vendored regalloc2 patch log).
98. Chain-based block placement with static branch probabilities (on by
    default since the 2026-11-03 batch, `PLIRON_PLACE=0` restores the
    lowering order; `machinst/placement.rs`, hooked in `VCode::emit`
    where cold blocks were already sunk). Edge probabilities in the
    Ball-Larus style (cold or trapping target 1/33, back edge 124/128,
    loop exit 4/128, CLIF hint 4/36, else even); block frequencies by
    packaged loops (`1 / (1 - back-edge mass)`, capped 4096 per loop);
    MachineBlockPlacement-style chains per loop innermost first (hottest
    successor, skipped when a hotter predecessor is still unplaced; ties
    to a successor with no other unplaced predecessor; fallback to the
    hottest block whose predecessors are all placed, else the first
    unplaced in RPO), loop chains as units in the function chain, cold
    blocks last. Empty jump-only blocks (label-aliased at emission) are
    placed last and chains see through them. `PLIRON_PLACE_ROT=1` rotates
    loop chains by a branch-cost model (worse: a taken jump per loop
    entry that `looprot`'s guard avoids). Chain heads are aligned like
    loop heads unless entered by a conditional fallthrough, directly or
    through an empty edge block (the pad turned regex `follow_epsilons`'s
    hot fallthrough into a taken branch plus a jump, +24% on the
    function). `PLIRON_PLACE_DEBUG=1` dumps the graph, frequencies and
    order. Branch hints: `Layout::set_unlikely_arm`/`unlikely_arm`
    (`ir/layout.rs`), forwarded by `BlockLoweringOrder::is_unlikely_succ`
    (`machinst/blockorder.rs`); pliron's `brhint` step sets them (compare
    cascades on one value, zero tests). Tuning A/B, 3 layouts x 3 rounds x
    2 pads: placement alone 0.996-1.013 of base (regex +5-10% from the
    cascade split and the padded head), with hints and the padding rule
    0.993-0.995 (blind-sig -2%, pulldown -1%, json -0.6%, regex and
    blake3 neutral). Full held-out (8 programs, 5 rounds x 3 layouts x 2
    pads, release dylib): 1.111 -> 1.104 (html-rewriter -2.3%, json
    -3.2%, blind-sig -1.4%, regex +2%); gate and 400 fuzz seeds clean
    with the flags on, so placement and `brhint` were flipped on.

    Addendum (11-03): `nzcv_free` now includes the post-index
    `LoadPost`/`StorePost` forms (patch 90). The sweep stopped at a
    writeback store between the `add` and its `cmn` (montgomery's inner
    loop once the zip pointers refold onto the index, `PLIRON_IVREFOLD2`),
    leaving the carry recomputed: blind-sig +7% on the tuning set.

99. Block frequencies for the register allocator (opt-in,
    `PLIRON_RA2_FREQ=1|2`; `machinst/placement.rs` `frequencies`,
    `machinst/vcode.rs` `compute_block_freq` / `block_freq` /
    `RegallocFunction::block_hotness`, called from `compile.rs` before
    `run_with_ctx`): patch 98's loop forest, edge probabilities and
    packaged-loop block frequencies are split out of `place` into
    `analyze`, and before regalloc the same graph (successors, cold marks,
    `brhint` arms) gives every block its frequency relative to the entry.
    regalloc2 uses it as the spill-weight hot bonus instead of
    `1000 * 4^depth` (vendor/regalloc2/PLIRON_PATCH.md
    `PLIRON_RA2_FREQ`). Cold and unlikely blocks fall below the entry's
    weight; loops get their real nesting weight even where the lowering
    order's block indices made a cold rejoin look like a back edge.

100. One writeback per post-index chain (`machinst/vcode.rs` emit-time
    sweep, default since 11-03, `PLIRON_POSTIDX_ONEWB=0` restores the chain; `MachInst::mem_offset_ok` /
    `set_mem_offset`, aarch64 in `inst/emit.rs`). The sweep's telescoping
    writebacks (`str [b], #4; str [b], #4; str [b], #4; str [b], #8` for
    brotli's 20-byte `BrotliInitZopfliNodes` fill) make every access's
    address wait on the previous access's writeback, and the next
    iteration's first access on the last: a 4-cycle loop recurrence
    through the base where the deleted `add` cost one (the fill ran at
    196 profile samples against LLVM's 86). With the knob the last
    offset-0 member takes the whole bump `#C` and the members after it are
    re-addressed to `[base + (o - C)]` (`stur`'s signed 9-bit, else a
    scaled unsigned offset; pairs by scaled 7-bit); members before it keep
    their offsets. LLVM's loop-strength reduction lays the loop out the
    same way (`stur [x10, #-16]; stur [x10, #-8]; str wzr, [x10], #20`).
    When a re-addressed offset does not encode the chain is left alone
    (the `add` stays) rather than telescoped. Patch 90's load-and-store
    at offset 0 keeps its shape: the writeback lands on the store, the
    last offset-0 member. Test: `pliron-clif-opt/tests/postidx_onewb.rs`.
    rust-compression: HqZopfli's post-index stores 18 -> 5, the binary's
    2109 -> 1395; held-out 0.980 [0.974, 0.991] of base on compression,
    geomean 0.997 [0.992, 1.001], no program worse.

101. Unencodable memory offsets stay a register base (default since
    11-03, `PLIRON_BIGOFF=0` disables; `amode_fold_ok` in `aarch64/inst.isle` rules 1/2 of `amode`,
    extern in `lower/isle.rs`). `amode` folds every `iadd base, K` into
    the access offset and `amode_no_more_iconst`'s base case then
    materializes an offset past `simm9` / scaled `uimm12` with
    `mov`+`movk` at every access: miniz_oxide's `compress_inner` read
    three `Box` fields at `d + 0x10018..0x10028` per byte, 224 `movk`
    in the function, LLVM none (it hoists `d + 0x10000`). With the knob
    the fold is refused when the sum would not encode, so the `iadd`
    (which pliron's lcse has split into `base + hi`, `hi` a multiple of
    4096, hoisted and shared — `clifpeep::amode_off_fits`/`set_bigoff`,
    `pliron-clif-opt/tests/bigoff.rs`) is one register and the access
    keeps its small immediate. Off, nothing changes. Held-out: alone,
    compression 0.989 [0.981, 0.995] and json 0.984 [0.976, 0.996] of
    base; with patch 100, compression 0.962 [0.954, 0.972], json 0.978
    [0.966, 0.990], geomean 0.993 [0.988, 1.003], nothing significantly
    worse. Without the lcse
    split a single-use unencodable `iadd` would cost one more
    instruction than the materialized fold, which is why the knob gates
    both sides together.

102. Migrated clifpeep rewrites as egraph rules (`opts/pliron.isle`,
    listed in `cranelift-codegen-meta/src/isle.rs`; `pliron_rules_on`
    extern in `opts.rs`; default since 11-04, `PLIRON_EGRAPH_RULES=0`
    disables). First batch:
    addnorm's constant chains on an additive spine (`(x + k1) + k2`,
    the three `isub` mixes) and icmpk's constant across an equality
    (`(x ± k) ==/!= c`, `(a - b) ==/!= 0`, `-x ==/!= c`). Tests:
    `pliron-clif-opt/tests/egraph_rules.rs`. The pipeline's mid-pipeline
    `egraph` step (and its second round, `PLIRON_EGRAPH2`) are default
    since 11-04 too, with `egraph::Stats::renames` (patch 104) feeding
    pliron's fact carry.

103. `BlockCall::update_args` (`ir/instructions.rs`) returns on an empty
    value list. The egraph pass frees the lists of instructions it
    drops from the layout; `DataFlowGraph::resolve_all_aliases` walks
    every instruction in the dfg, so pliron's `apply_param_drops` (cparm,
    right after the egraph step) indexed `[1..]` of a zero-length list
    and panicked on the first crate built with `PLIRON_EGRAPH=1`.

104. `egraph::Stats::renames` and `Context::egraph_renames`: the egraph
    pass records every `(survivor, original, is_clone)` value pair it
    creates (GVN merges and rule rewrites in `remove_pure_and_optimize`,
    skeleton merges, elaboration clones and remat clones) and the
    context hands them to the client after the pass. pliron carries its
    value-keyed facts (derived, non-null, noalias, frozen, deref) across
    them: clones outright, merges under its site rule (an unconditional
    carry on merges gave a GVN survivor's earlier uses a `!nonnull`
    site fact: regex segfaulted). Without it the egraph step lost the
    inbounds mark on brotli's byte-compare pointer and that loop ran
    2.3x slower (docs/codegen-plan.md "Direction").

105. aarch64 scaled-amode recovery for doubled/multiplied indices
    (`src/isa/aarch64/inst.isle` `amode_no_more_iconst`): the egraph's
    `ishl y, 1` → `iadd y, y` strength reduction hid the scaled-index
    pattern upstream rule 6/7 keys on, so `base + 2*i` addressing (e.g.
    miniz_oxide's halfword-table indexing) materialized a standalone
    `add` plus a reg+reg amode. New rules fold `iadd x, (iadd y, y)`
    (either operand order) into `amode_reg_scaled` when
    `ty_bytes == 2`, and `iadd x, (imul y, C)` when `C == ty_bytes` —
    the same `lsl #1`/`lsl #2`/`lsl #3` single-insn form LLVM emits.
    `emit.rs::enc_ldst_reg` keeps its uxtw/sxtw/sxtx/lsl whitelist with
    a note: the ldst-register option field rejects uxtb/uxth/sxtb/sxth
    (verified — they trap on Apple Silicon), so i16-typed indices fall
    through to `RegScaled` on the already-extended value.
    `args.rs::PrettyPrint` now prints the W/X index width correctly for
    the wider extendop space (relevant to `add`-with-extend forms,
    where those ops ARE legal).

106. aarch64 bitfield fusion (`PLIRON_BFUSE`, default on, `=0` off):
    `(x>>k)&m`, `(x&m)<<k`, `(x<<k)&m'` and `ushr (band x, field<<k), k`
    lower to one `UBfm` (`ubfx`/`ubfiz`); `y | ((x&m)<<k)` and
    `y | ((x<<k)&m')` lower to `Bfm` (`bfi`) when `y`'s field bits are
    provably zero. New `Inst::UBfm`/`Bfm` variants emit through the
    existing `enc_bfm` (UBFM opc 0b10, BFM 0b01); `Bfm` carries a tied
    `rd_in` like `MovK`. Disjointness is a bounded known-bits walk
    (`bf_known_zero` in `lower/isle.rs`): iconst, band/bor/bxor,
    ishl/ushr by const, uextend, uload8/16/32, compares, ireduce,
    black_box; a miss answers "not disjoint" and the `orr` stays. The
    `bor` rules sit above `extr_32_or_64` but can't steal a rotate — an
    `extr` operand's live bits are exactly the field, so disjointness
    always fails there. `PLIRON_BFUSE=0` restores the decomposed code.
    LLVM emits the same `ubfiz`/`bfi` pairs for UTF-8 codepoint
    assembly (`is_mostly_utf8`): 2 insns where we had 6.
    Fix (fuzz seed 6279): the `(x<<k)&m` rules encoded `imms` with the
    `ubfx` convention (`bf_field_imms` = `k+w-1`) instead of `ubfiz`
    (`bf_field_ubfiz_imms` = `w-1`), so a standalone
    `band (ishl x, k), m` emitted the wrong field — `w = 64-2k` or
    wider flipped the UBFM to `ubfx x, #64-k, ...` outright. Usually
    hidden because `ushr (band x, m), k` absorbs such a `band` first;
    `dem64`'s `ireduce.i32` passthrough exposed it.
    Fix (fuzz seed 20430): `bf_ubfiz_immr` computed `rs - k` inside
    `then_some` — eager, so an `ishl` constant past the type width
    (`x << 100` reaching ISLE unmasked at `opt_level=none`, where
    preopt's masking fold doesn't run) panicked on underflow. Lazy
    `then` now; `bf_ubfiz_imms`/`bf_ubfx_imms` `k + w` uses
    `checked_add` — a wrapped sum would otherwise pass `<= bits` and
    emit a wrong immediate in release.

107. aarch64 `cmn` for negative compare immediates (`PLIRON_CMN`,
    default on, `=0` off): `emit_icmp` on a 32/64-bit `icmp x, -c`
    emits `cmn x, c` (`AluRRImm12 AddS` into the zero register) when
    the negated immediate fits imm12 — one insn where `movn`+`cmp`
    otherwise materializes. `imm12_from_negated_value` already
    sign-extends by the iconst's type, so i32 immediates stored
    zero-extended are handled. Zero is excluded: `icmp x, 0` stays on
    the `is_nonzero` path. Motivating case: `sextload`'s `x <s -64`
    UTF-8 continuation bound.
    `Inst::AluRRImm12` pretty-print now aliases flag-setting ops into
    the zero register: `adds xzr, rn, #i` prints `cmn rn, #i` and
    `subs xzr, rn, #i` prints `cmp rn, #i` — matches the disassembler
    reading of the same encoding.

108. `PLIRON_PREVCODE` name match (`machinst/compile.rs` +
    `src/lib.rs`, `pliron-clif-lower`): rustc-lowered CLIF functions
    carry a generic `UserFuncName`, so a substring match on `f.name`
    never fires for real symbols. The matcher now also consults the
    `PLIRON_FN_NAME` thread-local, and `lower.rs` populates it when
    `PLIRON_RA2_STATS` *or* `PLIRON_PREVCODE` is set (previously only
    the former — `PLIRON_PREVCODE=<symbol>` matched nothing).

109. `PLIRON_OUTCOPY=1` (runtime, opt-in; `machinst/lower.rs`
    `out_detach` + `pending_out_movs`): result-side twin of
    `arg_detach`. A multi-use call result's `FixedReg` def pins its
    whole merged bundle to the return register for its full extent;
    `out_detach` substitutes a fresh tmp into `defs` and queues
    `mov result, tmp` in `pending_out_movs`, which `finish_ir_inst`
    appends to `ir_insts` so it lands right after the call. Single-use
    results keep the direct def (their pin is free — the range ends at
    the use). try_call results are deliberately untouched: they are
    edge-delivered (`BlockArg::TryCallRet`), short-range already, and a
    block-tail mov after a terminator is invalid vcode — their pin
    propagation is handled by regalloc2's `PLIRON_RA2_NOPINMERGE`
    merge guard instead. Measured neutral on the motivating function
    (the pin there spread through merges, not the def itself); kept
    opt-in for workloads with long-lived plain-call results.

110. aarch64 `ldp`/`stp` on regalloc spill/reload edits
    (`PLIRON_EDITPAIR`, default on, `=0` off): spill/fill traffic is emitted as
    `Edit::Move` items in `VCode::emit`, invisible to the inst-level
    `fuse_with_next` scan. The emit loop now peeks at the next item
    when it is also an `Edit`, generates both memory insts
    (respecting `dead_slots` and the remat path), and emits the fused
    pair when `fuse_with_next` accepts. Crate-wide: +194 pairs with
    slot pairing on (+504 were already adjacent naturally).

111. aarch64 fp-relative pair fallback (`pair_amode` in
    `isa/aarch64/inst/emit.rs`): when both accesses resolve to
    `stack_reg()` and the pair base exceeds `SImm7Scaled` range
    (±512 B), retry with `off - sp_to_fp()` — the top of the spillslot
    area sits just below the clobber area, so high-index slots are
    within simm7 of fp even in huge frames (every spilling function
    establishes fp since `fixed_frame_storage_size > 0` forces
    `setup_area_size = 16`). Unlocks `ldp`/`stp` on deep-frame spill
    pairs: `BrotliCreateHqZopfliBackwardReferences` emits real
    `stp/ldp [x29, #-0x..]` pairs (2202 -> 2164 insns). Pairs with
    `PLIRON_RA2_SLOTPAIR` in vendored regalloc2, which repacks
    pairing-edge chains to the top of the spillslot area.

112. `PLIRON_MCP` (runtime, default on, `=0` off; `VCode::emit`):
    post-allocation copy propagation — an LLVM MachineCopyPropagation
    analogue. A per-emitted-block map preg -> value-class: `mov d,s`
    propagates s's class to d (and is skipped when d already holds
    it), any other operand def freshens the dest's class, calls and
    block boundaries clear the map. Only allocatable Int-class pregs
    participate: Float-class movs have mixed widths (`fmov d` zeroes
    the upper half, `fmov v` copies 128 bits) so one class cannot
    express equality for both, and non-allocatable regs (sp/fp/lr/xzr)
    take writes that never appear as operand defs (SP writeback amodes
    in prologue/epilogue code). Both dests of a fused `ldp` edit pair
    are freshened — the `k += 2` skip would otherwise leave the second
    edit's dest stale (this was a real miscompile found by fuzz seed
    5042: a restore mov was deleted and a store used stale data as its
    base). ~214 dead movs crate-wide on rust-compression; held-out
    A/B neutral (0.999 [0.981,1.017]); gate green and a 400-seed fuzz
    sweep clean before the default-on flip.

113. aarch64 `cmp; ccmp` compare-chain fusion (`PLIRON_CCMP`, default on, `=0` off; `isa/aarch64/inst.isle` + `lower.isle` +
    `lower/isle.rs`): `band`/`bor` of two integer compares, and
    `select` of a compare against a constant arm, lower as one
    `cmp; ccmp` flag chain — the `a && b` / `a || b` idiom LLVM emits
    (~421 `ccmp` on html-rewriter vs our prior 163 div-check uses).
    `ccmp u,v,#nzcv,cc` applies the secondary compare only when the
    guard held on the primary's flags and forces a constant NZCV
    otherwise; `nzcv_for_cond` picks the constant by enumerating the
    16 flag states. The secondary compare is restricted to 32/64-bit
    operands (plain reg/reg `ccmp`); the primary may be anything
    `emit_icmp` lowers. Both operand orders are tried (band/bor have
    no canonical order). The externs are total — when they decline
    they build exactly what the generic rules would (`is_nonzero` of
    the combination, or `and`/`orr`/`select`), so `PLIRON_CCMP=0` is
    byte-identical. Pairs with `PLIRON_FOLDCOMMON` in pliron-clif-opt,
    which creates the `brif`-consumed `band`/`bor` shape upstream.
    html-rewriter: +44 ccmp, −73 cset, −46 cmp, −36 and (−10 static
    net, regalloc churn absorbs the rest); 12-round runtime wash.

114. `PLIRON_MCPBB` (runtime, default on, `=0` off; `VCode::emit`): extends
    `PLIRON_MCP` across block boundaries — each block's exit value-class
    map is recorded, and a block's entry map is seeded from the
    intersection of the exit states of its already-emitted CFG preds; a
    pred emitted later (backedge) or merged/skipped (`None` out-state)
    empties the seed conservatively. Blocks merged by `PLIRON_EDGEMERGE`
    or `PLIRON_BJALIAS` alias their label to a canonical block, so their
    preds' edges enter the canon too: the seed also intersects those
    (`canon_dups`). Missing that miscompiles — `syn`'s
    `fixup::FixupContext::precedence` (and `tests/edgemerge`'s
    `restore`) has a jump-table edge block and an ordinary edge block
    carrying the same `mov` restore merged into one copy; the canon's
    own pred happened to satisfy the restore's dead-move condition while
    the jump-table edge arrived with the register clobbered, and the
    dedup'd copy left the continuation reading the table index as a
    pointer (SIGSEGV in generated code). Also drops `mov x,x` no-ops at
    both emit sites (`Edit::Move` same-preg metadata moves and inst-level
    `Mov{Size64}` self-moves — `is_move` only matches 64-bit, so 32-bit
    `w` self-moves still correctly freshen). syn rlib: −471 emitted
    `mov`s (56636 vs 57107), all deleted insns movs.

115. `try_postindex` dominator-bound use relaxation (`isa/aarch64/lower.rs`;
    lazy `postindex_cfg_dt` on `Lower` in `machinst/lower.rs`). The
    fusion's profitability gate rejected a candidate whenever `base`
    had any use in another block — even a use that provably executes
    *before* the fused access on every path. A use of `base` in a
    dominator `ub` of the fusion block where `base` is *bound* (param
    of `ub`, or result of an inst in `ub`) is inside a binding epoch
    that ends before `block` runs: re-entering `ub` re-binds `base`,
    so the use can never observe the post-writeback vreg and no
    reuse-def copy is wasted. This is the canonical `ldrb [ptr];
    ptr' = ptr + 1` decode-loop shape, where `ptr` is a header param
    consumed by the header's own exit test — fusion fired on it
    (`ldrb w1, [x23], #1` on chars_alpha). Any other out-of-block use
    keeps the old reject. `PLIRON_POSTIDX=0` still disables the whole
    fusion.

116. Post-egraph cursor-bump hoisting (`src/context.rs` `bump_hoist`,
    `PLIRON_BUMPHOIST`, default on, `=0` off). The compile-path egraph's
    elaborator sinks pure insts into use blocks: a loop cursor's
    `iadd p, k` lands in a successor block, splitting the `load [p]` /
    `p+k` adjacency patch 115's post-index fusion needs. For each block
    param `p` used as a load/store base in its own block `h`, a
    dominated `iadd p, k`/`isub p, k` moves back next to `h`'s
    terminator — but only the *cursor* bump (its result must appear in
    the site block's terminator args, i.e. it feeds the next
    iteration's base); cold-path bumps like a decode arm's `p+2` stay
    home, since hoisting them would compute them unconditionally on the
    hot path. If the egraph also sank the bump's `iconst` into a
    non-dominating block, a fresh `iconst` is materialized at the hoist
    point. Phase 2 then makes `p` die after its memory op: duplicate
    `p ± k` bumps in `h` fold to one (`resolve_all_aliases` afterwards,
    since lowering's use counts key the raw arg value), and every other
    use of `p` is rewritten to a remat `isub q,k`/`iadd q,k` at the top
    of the using block — `q` the kept bump's result, which dominates
    those blocks because `p` does. On `chars_alpha`'s ASCII loop the
    hoisted `p+1` restores the fusion patch 115 needed:
    `ldrb w10, [x23], #0x1`. A second `iadd p, k` with the kept bump's
    own constant in a dominated block (the elaborator gives every using
    successor its own copy; a loop exit that reads `q` after
    `edgesink::exit_sink`) aliases to the kept result instead of being
    rematerialized as `(q - k) + k`. `PLIRON_BUMPHOIST_INLOOP=1`
    (opt-in, 2026-11-20) weighs the fusion against the base's other reads
    in blocks every trip of the loop runs (they dominate each latch; other
    constant bumps do not count): fused, each such block pays a remat
    `sub`; unfused, the bump stays in its latch, which costs a jump when
    the bump was all that block held. A base with more such blocks than
    that is skipped by both phases. brotli's `ivsr` pointer IV is read in
    two (`ldr w0, [x4], #20` and then `sub x0, x4, #20` in each; hoisted
    without the fusion `q` spilled); pulldown-cmark's byte cursor in one,
    its end test, with an `add; b` latch (a plain "skip if read every
    trip" rule kept that latch: +109k executed jumps).
    x86-64 skips the hoist entirely unless `PLIRON_BUMPHOIST=1` is set
    explicitly (2026-11-30): the pass exists to expose the aarch64
    post-index fusion, x64 has no post-index addressing mode, and the
    hoisted bump only costs a remat `sub` in every other block that reads
    the base. Measured with callgrind exact instruction counts on
    x86-64-linux (Rosetta): arrayvec x1.286 -> x1.214 vs LLVM with the
    hoist off (its `find_all` scan recompute of the cursor per element
    disappears), sortw x1.135 -> x1.149 (its insertion-sort shift loop
    loses the folded duplicate bump -- second-order against sortw's
    intrinsic x1.5 gap in the smallsort hot loop, which needs its own
    root-cause work).
    The pass is phased per ISA (2026-11-30, second commit): phase 1 HOIST
    moves the latch bump into the header, phase 2a FOLD merges duplicate
    bumps (header copies and the elaborator's per-successor copies,
    including the latch's own), phase 2b REMAT rewrites remaining base
    uses to `q ∓ k`. `PLIRON_BUMPHOIST_HOIST` / `_FOLD` / `_REMAT`
    override each phase; `PLIRON_BUMPHOIST` non-zero still forces all
    three. Defaults are `!x64` for all three — including the fold: the
    x64 fold-on experiment measured zero effect on every kernel (exact
    counts identical to base on sortw/arrayvec/tokenize/sieve/hashmap)
    because the fold is architecturally downstream of the hoist — with
    no hoisted copy in the header there is no duplicate to fold into
    (the egraph's GVN merges redundant pure copies; its elaborator only
    re-duplicates into blocks that have uses). Positive control:
    `PLIRON_POSTIDX_DEBUG=1` on the sortw repro fires bumphoist in 3
    functions with legacy forcing, zero times fold-only. The sortw
    x1.149 regression itself did not reproduce at dc32c8d7 (x0.997
    without any bump phase — the loop shapes changed underneath, see
    target/x64misc-report.md).

117. aarch64 `x + (a cc b ? 1 : 0)` to `csinc` (`PLIRON_CINC`, opt-in,
    `=1` on; `isa/aarch64/lower.isle` `iadd_cinc_{r,l}` +
    `iadd_cinc_for` in `isa/aarch64/lower/isle.rs`): a single-use
    `iadd x, uextend(icmp cc a b)` lowers to `cmp a, b; csinc x, x, !cc`
    (LLVM's `cinc`) instead of `cmp; cset; add` — one instruction and
    one register shorter, same flag work. The extern declines to the
    plain `add` when the `icmp` has other uses (its `cset`
    materializes anyway, so the fused compare would be a second
    `cmp`), or when `emit_icmp` did not produce a single
    flag-setting inst (`ProducesFlagsTwiceSideEffect`, const-folded
    compares). `csinc` increments on the false arm, so the rule
    inverts `cc`. The rules sit below `carry_cinc` (priorities 69/68
    vs 70-77): the unsigned-carry shape is a subset of this pattern
    and the extern's decline path emits a plain `add`, which would
    shadow them. Test: `pliron-clif-opt/tests/aarch64_cinc.rs`.

118. x64 amode: fold `(idx + K) << s` into the load/store displacement
    (`isa/x64/inst.isle` `amode_imm_reg_reg_shift_iadd_shl_{lhs,rhs}{,2}`,
    priorities 3-6 over the plain `ishl` rules; `PLIRON_X64_AMODEIADD=0` disables): pliron lowers indexed
    addressing as `iadd (ishl (iadd idx K) s) base`, which used to
    materialize `idx+K` in a register (`leaq` per element in unrolled
    loops). Now `K<<s` joins the amode's imm32, checked with
    `i64_try_into_i32` + `i32_checked_add`, so `[base + idx*4 + 4*K]`
    is one memory operand like LLVM's.

119. x64 Windows `CallConv::Tail` xmm8-15 callee-saves (`PLIRON_X64_TAILXMM=0`
    disables; `isa/x64/abi.rs` `tail_winxmm`/`is_tail_windows_xmm_save`/
    `TAIL_WINDOWS_CLOBBERS`, `pliron_set_x64_windows` thread-local set
    from the ISA triple in `isa/x64/mod.rs::compile_vcode`): pliron's
    internal ABI is `Tail`, and a Tail callee reported the SysV clobber
    set, so every WindowsFastcall caller of an internal function
    clobbered all ten callee-saved xmm regs and saved xmm6-15 (~160 B,
    20 movdqu) even with no xmm values live. On Windows, Tail calls now
    report `SYSV_CLOBBERS \ xmm8-15` and Tail callees save xmm8-15 when
    they use them — same contract as the Windows ABI, so callers keep
    live xmm8-15 across internal calls and save nothing they don't use.
    xmm6/7 stay volatile (Tail float args/rets use xmm0-7), so the floor
    is 32 B. regex-syntax STK ratio 1.556 -> 1.269. Test:
    `pliron-clif-opt/tests/x64_tail_winxmm.rs`.

120. x64 Windows `CallConv::Tail` fastcall-lane args (`PLIRON_X64_TAILARGS=0`
    disables; same file, `tail_winargs` — requires `tail_winxmm` so the
    callee-save filter and call-site clobber set can't disagree):
    `get_intreg_for_arg`/`get_fltreg_for_arg` map Tail args by absolute
    position to the fastcall lanes (rcx,rdx,r8,r9 then rsi,rdi;
    xmm0-3 then xmm4/5) instead of the SysV order — a WindowsFastcall
    caller passes its first four args straight through with no shuffles.
    Float args/rets then never touch xmm6/7 (`get_fltreg_for_retval`
    caps at xmm5), so `is_tail_windows_xmm_save` adds them to the
    preserved set and `TAIL_WINDOWS_ARGS_CLOBBERS` (SysV minus xmm6-15)
    reports them unclobbered at Tail call sites. i128 halves still take
    consecutive absolute positions; args past index 5 spill to the
    stack as before. `translate` frame 2024 -> 1992 B; STK 1.269 ->
    1.218. Same test file.

121. x64 `is_move` now also matches a `movl_mr` *self*-move
    (`isa/x64/inst/mod.rs`). `gen_move` emits `movl` for <=32-bit vregs;
    when regalloc places source and destination in the same preg the
    emitted `movl %r, %r` is dead — low 32 bits unchanged, and upper
    bits of narrow vregs are undefined so no consumer can read them.
    Only the equal-preg case matches: `movl_rm` (`movzx`'s real
    zero-extend, whose self-move is load-bearing) is deliberately not a
    move, and a non-self `movl` must not join MCP's 64-bit value-class
    tracking, which models full-width equality. fib loop drops the
    `movl %ecx,%ecx` arg self-move (isub result already in the arg
    lane); gated by the same `PLIRON_MCP` switch that runs the block.

122. x64 dead flag-recompute elision (`machinst/vcode.rs` emit loop;
    `PLIRON_FLAGDUP=0` disables). One `icmp` feeding several consumers
    lowers to a fresh `cmp`/`test` per consumer even when nothing
    between writes flags or redefine the operands. During emit, vcode
    tracks the last flag-setting compare as `(key, preg_a, preg_b)` —
    key distinguishes `cmp` from `test`, `*_rm` from `*_mr`, and
    opcode/size — and skips an identical compare when only
    flag-preserving insts intervene and neither operand preg is
    redefined. Classification is a new `MachInst::flag_kind`
    (`machinst/mod.rs`): `Cmp`/`Test` (updates state), `Neutral`
    (flag-preserving — checked against the operand defs so a neutral
    inst rewriting a tracked operand clears state), `Other` (clears).
    `Neutral` is whitelist-by-mnemonic (moves, `lea`, `cmov`, `setcc`,
    `nop`, sign/zero-extends...) via a generated `mnemonic()` on the
    assembler enum (`cranelift-assembler-x64-meta/src/generate.rs`) —
    not a blacklist, so unmodeled insts (calls, terminators, prologue
    insts, fixed-preg pseudos) conservatively clear. Implicit-operand
    writers (`cbw`/`cwde`/`cdqe`/`cwd`/`cdq`/`cqo` — rax/rdx defs
    invisible to `preg_ops`) are excluded from the whitelist. Block
    boundaries reset via the `bind_label` sites, and every RA edit
    (`Move`, fused spill/reload/remat pairs) clears state if it writes
    either tracked preg — edits route through the same `do_emit`
    funnel. Bisect aids: `PLIRON_FLAGDUP_BISECT=N` (first N elisions
    only), `PLIRON_FLAGDUP_FORMS=rc,rt,ic,it` (reg-reg cmp/test,
    reg-imm cmp/test), `PLIRON_FLAGDUP_FN=<substr>`/`!<substr>`
    (per-function, deterministic unlike the process-global counter),
    `PLIRON_FLAGDUP_LOCAL=N` (function-local elision budget),
    `PLIRON_FLAGDUP_TRACE` (prints each elision + running total).

    cmp3 miscompile: `lea` was whitelisted, but `emit_lea` shrinks
    `lea` to flag-writing `add` when the destination equals the base
    (`ImmReg`) or base/index (`RegReg`, scale-1, offset-0) —
    `leal 2(%rdx),%edx` emitted as `addl $2,%edx` clobbered the flags a
    still-elided `cmpb` relied on, flipping sort order. `flag_kind`
    now calls `lea_encodes_as_add` (`isa/x64/inst/mod.rs`, mirroring
    `emit_lea`'s shrink conditions) and classifies those `leal`/`leaq`
    as `Other`. Regression: `tests/cmp3` e2e stanza (the lea->add
    shape is regalloc-dependent, not CLIF-controllable);
    `pliron-clif-opt/tests/x64_flagdup.rs` covers same-block reuse,
    operand rewrite, and intervening flag writers.

123. Edge-move hoisting at conditional-branch tails (`machinst/vcode.rs`
    emit loop; opt-in `PLIRON_EDGEHOIST=1`). A `b.cc T, F` whose edge E
    is a pure move+jump block (a split critical edge, typically a loop
    back-edge) pays an unconditional `b H` per trip on top of the
    conditional. Hoist E's regalloc edits ahead of the branch, retarget
    it at E's destination H, and let the exit block fall through —
    `moves; b.cc H`, one taken branch, the shape LLVM's
    MachineBlockPlacement picks. Both orientations are tried
    (`taken=E` directly, `not_taken=E` after `invert_cond_br`), via new
    `MachInst` hooks `cond_br_targets` / `set_cond_br_taken` /
    `invert_cond_br` / `uncond_br_target` (`machinst/mod.rs`, x64 and
    aarch64 impls). Safety: E must be a single `jmp` with no params and
    no non-edit items, not an indirect-branch target, not already
    merged; `edgehoist_clobbers` runs a bounded forward may-liveness scan
    over the physical locations written by the hoisted edits. A use before
    a rewrite on any exit path rejects the candidate. Because the scan is
    over locations rather than vregs, a live-in value forwarded to a
    successor param needs no special bailout: an edge move names the
    location when one exists, and otherwise source and param locations
    agree at the eventual use. A `to` colliding with a preg the branch
    itself reads (aarch64 cbz/tbz) also rejects. E merges away
    only when physically adjacent AND single-CFG-pred AND free of
    EDGEMERGE/BJALIAS duplicates (`canon_dups`) — a dedup'd edge block
    shares E's label, so merging E would route the dup's preds to H
    skipping the shared moves (the selmul `Option::fmt` miscompile).
    Bisect aids: `PLIRON_EH_TRACE`, `PLIRON_EH_FN=<substr>`/`!<substr>`,
    `PLIRON_EH_LOCAL=N` (function-local budget), `PLIRON_EH_BISECT=N`
    (global, nondeterministic across parallel lowers). Regressions:
    `optin:cmp3`/`optin:elabloops`/`optin:selmul` gate stanzas.

124. Call-crossing guard in `lastuse_schedule` (`context.rs`; default
    on, `PLIRON_LUCALLX=0` restores). The pass moves a pure producer to
    just before a later RMW use to expose destructive two-address
    forms; when the move crosses a `call` it stretches the value's live
    range across a register clobber, typically forcing it into a
    callee-saved register — worse than the copy the RMW saves (fib's
    `next` was scheduled pre-call, overlapping the loop-carried param
    and blocking the back-edge param merge; with the guard the update
    stays post-call, `cur` keeps one register, `addl $-2` in place —
    LLVM's loop shape). A cached per-block `call_pre` prefix count
    (rebuilt with `pos`) makes the check O(1) per candidate.

125. Cross-block flag-state propagation + conditional-move folding
    (`machinst/vcode.rs` emit loop; opt-in `PLIRON_FLAGX=1`,
    `PLIRON_FLAGX_TRACE` diagnostics). FLAGDUP's tracked compare and a
    `(mask, value)` known-EFLAGS-bit pair propagate to a successor that
    has exactly one CFG predecessor — the pred's exit state is
    snapshotted per block (`exit_flags`, keyed by block index, taken at
    its terminator's entry) so layout order doesn't matter. A
    conditional-branch pred additionally proves flag bits on each edge
    (`MachInst::flag_branch` → `FlagBranch{taken,not_taken,taken_bits,
    fall_bits}`; x64 `JmpCond` via `cc_proven_bits`: e.g. `jz`-taken
    pins ZF, `jb`-taken pins CF, `jbe`-fallthrough pins CF=ZF=0;
    compound signed ccs pin nothing). In-block flag effects then apply
    as usual (`Cmp` rewrites everything, `Other`/operand rewrites
    clear). Two consumers: the propagated compare lets FLAGDUP kill a
    re-issued `cmp` across the boundary, and `MachInst::flag_cc_eval`
    (`cc_eval_flag` over CF=1,ZF=2,SF=4,OF=8,PF=16) decides a
    `cmov`'s cc — `Some(false)` elides it (a proven-false cmov is a
    no-op). `cmov` with a memory source still performs the load, so
    only register-source `cmov{w,l,q}` forms may fold (checked
    per-variant against `GprMem::is_memory`). Regressions:
    `pliron-clif-opt/tests/x64_flagdup.rs`

    Status: **superseded by `EDGESEL`, stays opt-in.** Post-EDGESEL
    corpus check (all bench kernels + std deps): 1516 cross-block
    propagations, **0** `FLAGX elide` cmov folds, and identical
    FLAGDUP elide counts (98) with `PLIRON_FLAGX=0` vs `=1` — the
    CLIF-level pass already folds the selects/cmovs this was built
    to kill, so the emit-level machinery finds nothing to do. Kept
    behind `PLIRON_FLAGX=1` for future shapes that reach emit with
    edge-pinned conditions.
    (`edge_cc_folds_cmov`, `multi_pred_keeps_cmov`) and the
    `optin:cmp3`/`optin:elabloops`/`optin:selmul` gate stanzas.

126. Call-arg zero-extension skipping for i32 (`PLIRON_ARGUEXT=1`,
     opt-in). The shared `skip_uext` machinery queried
     `narrow_arg_uext_clean` only for i8/i16 call operands; a new
     `LowerBackend::arg_uext_skip_bits` (default 16) lets x64 raise the
     cap to 32, and `call_arg_uext_skips` takes the max as a parameter.
     x64's `narrow_arg_uext_clean` answers with `arg_uext_clean32`: an
     i32 operand is "clean" when its register already holds the
     zero-extended form, which every 32-bit-writing producer gives for
     free on x86-64. `clean32` walks the producer cone (budget 8):
     passthroughs (`ireduce` of a dirty i64, `copy`/`black_box`
     aliases, blockparams, call results without `uext` on the return
     slot) are dirty, everything else writes a 32-bit GPR.
     `clean_upper32` answers the i64 side for `ireduce` sources
     (`iconst <= u32::MAX`, `uextend` of <=i32, `uload32`, `band` with
     one clean half, `bor`/`bxor` with both, `ushr` by >=32). The
     `clean` gate in `machinst/abi.rs` widened `ty_bits <= 16` to
     `< word_bits` — the skip list itself is now the width gate. No
     observed wins on the corpus yet (our own signatures don't mark
     u32 args `uext`); kept opt-in for extern-ABIs that do.

127. Call-arg detach on direct uses only (default-on;
     `PLIRON_ARGDIRECT=0` restores the transitive test).
     `arg_detach` copied any arg whose
     `value_ir_uses == Multiple` into a fresh vreg so the ABI's
     fixed-register use doesn't pin the value's whole bundle. But
     `value_ir_uses` propagates `Multiple` transitively through the
     producer cone of a multiply-used value — a call *result* that
     feeds a multi-used accumulator back-marks the call's args — so
     single-use args were detached too, costing a `mov` per call
     (fib's `leal -1(%r12), %eax; movl %eax, %ecx; call`). A value
     used only by this call dies at the call; pinning it to the arg
     register is free, so the copy is pure waste. ARGDIRECT gates the
     `ValueDef::Result` case on `value_direct_uses[v] > 1` (the
     non-transitive map) — block params still always detach. Read per
     call inst so tests can toggle within one process. Fib's
     recursive loop now matches LLVM's shape exactly
     (`leal -0x1(%r12), %ecx; call`). Regression:
     `pliron-clif-opt/tests/x64_argdirect.rs`; gate clean with
     `PLIRON_ARGDIRECT=1` (four pre-existing environmental failures:
     Windows fat-LTO, missing `nm`, catch_unwind/SEH, loop-align).

128. Diamond-arm chain placement (default-on; `PLIRON_CHAINJOIN=0`
     restores the in-count preference).
     `BCHAIN`'s fallthrough pick scores each successor by rank, then
     latch, then predecessor count — so a brif whose successors are
     `arm` + `join` (the join's other predecessor being the arm) picks
     the join: it has more preds, and inside a loop it dominates the
     latch, earning the rank-2 spine bonus. The arm is then deferred
     to the far end of the function and every trip through it pays
     two taken branches (`jcc` out, `jmp` back) — `iter().filter`'s
     keep-block cost a `ja`+`jmp` per kept element in `iterw`
     (~1.40x vs LLVM). CHAINJOIN detects the diamond — a sibling
     successor of `block` is also a predecessor of `succ`, and is a
     viable chain target itself (non-cold, not a back edge, idom
     dominated by `block`) — and caps the join's rank at 1 while
     tie-breaking for non-joins, yielding `block, arm, join` with
     both edges fallthrough. A cold-arm diamond keeps the join
     preference. iterw's filter loop now matches LLVM's shape and
     runtime (~1.0x). Read per function so tests can toggle within
     one process. Regression:
     `pliron-clif-opt/tests/x64_chainjoin.rs`.

129. Small-multiplier `lea` for `imul x, d` (default-on;
     `PLIRON_X64_IMULEA=0` keeps `imul`). LLVM strength-reduces `x·d` for
     `d ∈ {3,5,9}` to `lea (x, x·(d-1))` — 1c vs `imul`'s 3c, one
     inst. The `·2^k` tail of `d·2^k` multipliers is NOT handled
     here: emitting `lea` + `shl` for `x·(d·2^k)` measured slower
     than the `imul` + consumer `lea` pair it replaced (~320ms vs
     ~300ms on parse_only) because it inserts an inst LLVM never
     needs — LLVM instead folds the `·2^k` into the *consumer's*
     addressing mode. So `clifpeep::mulea_sweep` (post_sweep stage,
     same gate) splits `imul x, d·2^k` into `imul x, d` +
     `ishl …, k` only when every use is an `iadd`: x64's existing
     `to_amode_add` then folds the `ishl` into `base + idx<<k`.
     `parse::<u32>`'s `acc·10 + digit` emits `leal (%r,%r,4)` +
     `leal -0x30(%r,%rdx,2)` — LLVM's exact shape. The rule itself:
     `pliron_mul_lea_d` extractor (pure, `imulea_enabled()` env
     check) matching a `u64_from_iconst` multiplier of 3/5/9 at
     priority 10, emitting `x64_lea` over
     `Amode.ImmRegRegShift(0, x, x, log2(d-1))`. Multi-use or
     non-`iadd`-fed `d·2^k` products keep `imul`. Regression:
     `pliron-clif-opt/tests/x64_mulea.rs`.

130. Single-use gate on the `iadd x, K` displacement fold
     (default-on; `PLIRON_X64_SUAMODE=0` = stock unconditional fold).
     `to_amode_add_const_fold_iadd_*` folded a constant `iadd`
     operand into the lea/load displacement regardless of how many
     uses the sum had. When the sum feeds something else too it is
     materialized regardless, and the fold then keeps the *addend*
     live next to the materialized result — `parse::<u32>`'s
     `char - 0x30` is used by the digit range check and by
     `acc*10 + digit`, and the folded `leal -0x30(char, acc*2)`
     kept the raw char live across the check (extra live range in
     an unrolled loop; ~283ms vs ~270ms on the parse bench). The
     stock four rules are replaced by two using the
     `pliron_iadd_su_iconst` extractor (pure, both operand orders):
     under the gate it declines when `value_single_direct_use` is
     false, so the sum materializes and the lea reads its register
     — `leal -0x30(%rdx), %r10d` + `cmpl` + `leal (%r10,%rdx,2)`,
     LLVM's exact shape. The use count is `value_direct_uses`
     (direct, not the transitive `value_ir_uses`). 2026-11-30
     refinement: the outermost `to_amode` `iadd` decomposition now
     uses the same knob but the sharper `has_non_amode_use` test —
     when a compare/edge/arithmetic use already forces the sum into a
     register, refolding the access through its pre-add input is a
     pure live-range lengthening. This is the arrayvec outer-cursor
     recurrence copy (`lea step; …; mov` → one in-place `add`); the
     fallback constructs `Amode.ImmReg` directly because
     `amode_imm_reg` would recursively undo the refusal. Memory-only
     multi-use address sums still decompose. New accessor:
     `Lower::value_single_direct_use` (machinst/lower.rs).
     Regression: `pliron-clif-opt/tests/x64_suamode.rs` (+ `_off`).

131. Loop-side fallthrough placement (default-on; `PLIRON_LOOPFT=0`
     disables).
     When a brif's two arms are a leaf/return block and a block that
     can reach a back-edge latch, prefer the loop arm as the
     fallthrough: loop work stays on the straight-line fetch path
     while the leaf arm takes the out-of-line spot. Recursive hot
     loops otherwise pay a taken front-end redirect per non-leaf
     call — fib measured ~1.4x slower with the (more frequent) leaf
     arm inline, then ~1.0x (LLVM parity) once the loop arm fell
     through. Both mechanisms that pick fallthrough successors get
     the same signal, computed once per function by reverse BFS:
     `BCHAIN`'s chain pick gains a `reaches_latch` tie-break after
     `latch` (back-edge sources seeded from `is_latch`), and
     `PLACE`'s edge-weight key gains `reach_loop` between `w` and
     `!unplaced_other` (blocks reaching `innermost.is_some()`).
     Ties only — explicit edge weights still dominate. Regression:
     `pliron-clif-opt/tests/x64_loopft.rs`.

132. aarch64 large frame offsets use the plain register amode
     (`src/isa/aarch64/inst/emit.rs`, `mem_finalize`): an `SPOffset`/
     `FPOffset`/`RegOffset` access whose offset fits no immediate form
     is `mov tmp, #off; ldr x, [base, tmp]` (option `011`, LSL #0)
     instead of `[base, tmp, sxtx]` (option `111`). The index is a
     64-bit register, so both address the same byte, and SP is a legal
     base in both. valgrind decodes only the LSL form for `ldr q`/`str
     q`: regex's `ExecBuilder::build` (14KB frame) stopped
     `bench/heldout/irdiff.py` with SIGILL on `ldr q0, [sp, x16, sxtx]`.

133. aarch64 stack-probe loop moves `sp` (default-on; `PLIRON_PROBE_SP=0`
    restores; `isa/aarch64/inst/emit.rs`, `Inst::StackProbeLoop`).
    Upstream's loop stores at `[sp, x16]` with `sp` unmoved. Linux grows
    the stack for that; valgrind extends it only for accesses at or
    above `sp`, so a program with a frame of more than three guard
    pages died under valgrind with SIGSEGV in that prologue
    (rust-compression's `main`, 17KB; regex's `RegexBuilder::build`
    once more was inlined into it). The loop is now `sub x16, x16,
    #step; sub sp, sp, #step; str wzr, [sp]; cmn x16, x17; b.gt`, then
    `sub sp, sp, x16, uxtx` puts `sp` back. The unrolled probes (up to
    three pages) already moved `sp` (wasmtime#7454). Test:
    `pliron-clif-opt/tests/stack_probe.rs`.

134. Elaboration keeps the pipeline's hoists (default-on;
    `PLIRON_ELABKEEP=0` off; `egraph/mod.rs` records, per pure
    instruction, its block and operands and, per value, the blocks that
    use it; `egraph/elaborate.rs` `Elaborator::keep_out_of_loop`). The
    elaborator's loop stack loses a loop's entry when the domtree
    preorder visits a block outside the loop, so body blocks visited
    after an exit or cold block place their invariants at the use: a
    value our LICM had put ahead of the loop came back inside it, once
    per using block. A pure instruction is now placed at the entry of
    the outermost loop that holds its use but held neither its original
    block nor any use of one of its operands (hoisted, the result then
    takes that operand's register; without the operand test the rule
    cost pulldown-cmark 1.3M instructions). `PLIRON_ELABLOOPS=1` hoists
    every invariant instead. Exact counts: rust-compression -0.23M,
    pulldown-cmark +0.08M, others within 0.02M; `tests/parity/
    prog_loop.rs` with `PLIRON_LOOPROT_MERGE=1` keeps its end pointer
    in one register. Test: `pliron-clif-opt/tests/elabkeep.rs`.

## `PLIRON_ELABLOOPS=2` (opt-in): pressure-aware egraph hoisting

`src/egraph/elaborate.rs` (`elab_loops_pressure`, `cheap_to_recompute`,
the hoist-level choice in the `PendingInst` arm): `=1`'s loop-stack fix,
except that a cheap single-instruction invariant (add/sub/logic/shift/
extend/compare) is not hoisted out of a loop that contains a call — it
stops below the innermost enclosing call loop. Hoisted, the value is
live across the call for the whole loop and takes a callee-saved
register or a spill slot with a reload per iteration. `call_loops` is
built under this knob as well as under `PLIRON_REMATCALL`.

## `PLIRON_FASTCC=1` (opt-in): per-callee call clobber sets

`src/machinst/abi.rs` (`PlironRegSet`, `pliron_fastcc_begin`/`_end`, the
thread-local callee table and recorded set; re-exported from `lib.rs`),
`src/machinst/vcode.rs` (`VCode::pliron_written_regs`, called from
`emit` next to `compute_clobbers_and_function_calls` while recording),
`src/isa/aarch64/lower/isle.rs` (`gen_call_info`): a direct `call` to a
callee whose written-register set the embedder installed gets
`ABI clobbers ∩ (callee set ∪ {x16, x17, x30, x9 if a stack return})`
as its clobber set. Never for `try_call` or patchable calls. Nothing
changes unless the embedder calls `pliron_fastcc_begin` on the thread.
The recorded set counts only blocks from which a `ret` is reachable
(`PLIRON_FASTCC_NORET=0`: every block): a path that ends in a trap, a
noreturn call or an endless loop is never resumed by a caller of a
plain `call`, and without the rule one bounds-check panic gave a leaf
the whole ABI set. `PlironRegSet::contains_enc` exposes membership by
hardware encoding for the embedder's trace (`fastcc-set` lines, read by
`harness/fastcc_check.py`, which checks the sets against the
disassembled code).

## `alias_analysis.rs`: volatile accesses (2026-11-16)

A load that may trap (no `notrap`) is our volatile load. The egraph
pass's alias analysis replaced it with the value of a preceding store to
the same address and recorded it as a known value for later loads; a
may-trap store could be removed as dead. `process_inst` now skips both
for accesses with a trap code. (The `black_box` op no longer depends on
this on wasm, see `src/wasm.rs` `P::BlackBox`; `read_volatile` does.)

## `PLIRON_FCMPFOLD`, `PLIRON_FMUL1` (default on since 2026-11-30, `=0` off): float constant rules (2026-11-17)

`src/opts/pliron.isle` (`fcmpfold`, `fmul1`), `src/opts.rs`
(`pliron_fcmpfold_on`, `pliron_fmul1_on`, `f32_cmp_fold`,
`f64_cmp_fold`, `pliron_fcmp`): `fcmp cc` of two `f32const`/`f64const`
operands folds to `iconst` 0/1 with `FloatCC`'s unordered semantics
(upstream's cprop lists `fcmp` as a TODO), and `fmul x, 1.0` (either
operand order, f32 and f64) is `x`. The second is exact for every
non-NaN `x`; for a NaN it keeps `x`'s payload (and a signaling NaN stays
signaling), which Rust's NaN rules allow and LLVM does too. Both exist
for nalgebra's `gemm`/`gemv` (`!beta.is_zero()` on a constant `beta`,
`alpha = 1.0`), with the pipeline's `PLIRON_UNROLL2` step; tests in
`pliron-clif-opt/tests/fcmpfold.rs`.

135. Placement phase (`PLIRON_PLACE_PHASE=<bytes>`, a measurement aid,
default 0 = off; a multiple of 4 below 64). `machinst/mod.rs`
(`pliron_place_phase`, exported from the crate root),
`machinst/buffer.rs` (`MachBuffer::{set_,}pliron_phase`: `align_to`
aligns `offset + phase`, so constants stay aligned in memory),
`machinst/vcode.rs` (the loop-head pad and the 64-byte loop rule compute
on `offset + phase`), and `vendor/cranelift-object`'s
`define_function_inner` (the function starts `phase` bytes past a
64-byte boundary, behind a pad that is never executed). The code is the
default's laid out as if `phase` bytes preceded it: loop pads and line
crossings change, nothing else. `harness/placement.py` builds copies
under several phases to measure what placement alone moves.

## `PLIRON_AMODENEG` (default on since 2026-11-22, `=0` off): negative amode offsets as `sub` (2026-11-17)

`src/isa/aarch64/inst.isle` (`amode_add` rule 3, `amode_neg_imm12`),
`src/isa/aarch64/lower/isle.rs` (`amode_neg_imm12`): a reg+reg access
with a constant offset adds the offset to the base first. A positive
offset was `add x, x, #imm`; a negative one was `mov xK, #-imm` + `add`,
two instructions where `sub x, x, #imm` is one (pulldown-cmark's
escape loops `ldr w1, [x26 - 4 + x25]`: about 330k executed `mov`s).
Static, html corpus: -531 instructions, loop-weighted -8.6k.

## `PLIRON_MINMAXIMM=1` (opt-in): integer min/max against a small constant (2026-11-17)

**Superseded at the 0.136.7 sync point: dropped; upstream subsumes it (see above).**

`src/isa/aarch64/lower.isle` (`cmp_and_choose_imm`, `cmp_and_choose_zero`),
`src/isa/aarch64/lower/isle.rs` (`pliron_minmax_imm`): `smax x, 0` was
`mov x1, #0; cmp x0, x1; csel x0, x0, x1, gt`; a 32/64-bit min/max whose
second operand is a 12-bit constant now compares with the immediate, and
a zero operand is `xzr` in the `csel` (no constant at all). pulldown-cmark
`scan_nextline`'s `max(0, ..)`.

## `PLIRON_EDGECONST` (default `2` since 2026-11-22, `=1` brif too, `=0` off): constant branch arguments on their edges (2026-11-17)

`src/context.rs` (`edge_const_sink`, after `exit_const_sink` in the
aarch64 post-egraph section): every argument of a branch is evaluated
before it, so a `brif` / `br_table` that passes constants to its targets
materializes all of them on every path. pulldown-cmark's `item_to_event`
ran eleven `movz` ahead of its jump table per call (484k executed), each
arm then copying one into the join's parameter. For each edge whose
target has two or more predecessors (the lowering makes an edge block for
it anyway) and that passes an `iconst` of the branch's block used nowhere
else, an explicit edge block holds a copy of the constant per argument
(a constant passed twice gets two copies, or the two parameters could not
share its register) and jumps on; edges with the same target and
arguments share one block. Static html corpus: +2.5k instructions (a copy
per edge), loop-weighted -3k.

## `PLIRON_DUPPARAM=1` (opt-in): duplicate block parameters (2026-11-17)

`src/context.rs` (`dup_param_elim`, after `edge_const_sink` in the
aarch64 post-egraph section): two parameters of one block that receive
the same value on every incoming edge become one (LLVM's duplicate-phi
elimination). The egraph passes the survivor of each proven-equal pair,
so `encoding_rs::mem::check_str_for_latin1_and_bidi` had
`block454(v3069, v3071, v3072)` fed `(v2293, v2293, v2293)` on every
edge: three registers and an edge move per extra parameter, which
regalloc2 cannot merge because the parameters overlap. An argument that
is one of the pair itself (a loop passing both back) counts as equal.
Edges with exception payload arguments are left alone; four rounds at
most. Static loop-weighted instructions: html corpus 6.970M -> 6.966M,
std 6.659M -> 6.647M.

## `PLIRON_ARGPARAM=1|2` (default `1` since 2026-11-22, `=0` off): forwarded parameters skip the argument copy (2026-11-17)

`src/machinst/lower.rs` (`arg_detach`, `argparam_mode`): patch 75 copies
every block parameter passed to a call into a fresh vreg first. The
copies are instructions in sequence, so a wrapper passing `(0, a, b, c,
d)` on to its callee shuffled through scratch registers and wrote `x0`
twice: 9 moves where 5 do. With the knob, a parameter of the call's own
block (`1`: the entry block only; `2`: any block) whose only use is this
call, with no other call before it in the block, is passed as is: its
range ends at the call without crossing a clobber, and regalloc2 splits
its fixed def / fixed use conflict with the other arguments' moves in one
parallel move (6 moves; the constant's `movz` is an instruction ahead of
it). Static: `=1` html corpus -571 instructions, std -267, loop-weighted
about even; `=2` html +1.2k (weighted +25k), std weighted -28k.
`pliron-clif-opt/tests/edge_consts.rs` `forwarded_params_one_parallel_move`.

## `PLIRON_LUCARRY` (default on, `=0` off): last-use scheduling keeps loop-carried updates late (2026-11-17)

`Context::lastuse_schedule` (`context.rs`) moves later uses of an RMW
op's operand, with their pure producers, ahead of the op so it is the
operand's last use. With the knob it refuses a move whose set computes
an edge argument into a block parameter the op itself reads: the
parameter and its next value would overlap at the op and the back edge
needs a copy (the in-place form is worth nothing on aarch64's
three-address ops anyway). regex's varint writer with the byte computed
wide (`PLIRON_DEMANDED=1`): the `lsr` was hoisted above `orr x, #0x80` to
make the `orr` the last use of the shared constant 128, costing a `mov`
and a `b` per byte. Test `pliron-clif-opt/tests/lucarry.rs`.

## `PLIRON_X30=2` (opt-in): the link register only where a frame record already exists (2026-11-17)

`src/isa/aarch64/inst/regs.rs` (`x30_mode`), `src/machinst/abi.rs`
(`get_machine_env_calls`, `Callee::has_calls`), `src/isa/aarch64/abi.rs`.
`=1` allocates x30 in every function, and a frameless leaf then grows a
frame record to save it (rust-json +46k executed instructions in one
`Deserialize` leaf). `=2` allocates it only when the body already makes
a regular call, or frame pointers are preserved. `=0` off.

## `PLIRON_DEADCONST` (default on since 2026-11-22, `=0` off): drop dead rematerializable definitions (2026-11-17)

`src/machinst/vcode.rs` (`deadconst_on`, the emission walk): a constant
or address definition whose register is overwritten before anything
reads it is not emitted. A spilled constant is rematerialized at every
reload, so its spill store is already dropped and the definition itself
is dead (`parse_block`'s `mov x22, #0x12; mov x22, #0x19`). Backward
liveness starts with every register live at the block end, so a value
live into a successor stays. Default on since 2026-11-22 (exact counts:
pulldown -0.42%, html -0.173%, the rest within noise; lol_html's
`add_execution_branch` ran eleven dead `adrp; ldr` GOT loads per call).

## `PLIRON_VTRUEBR=1` (opt-in): branch on the reduced lane of `vall_true`/`vany_true` (2026-11-17)

`src/isa/aarch64/inst.isle` (`is_nonzero_cmp`, rules at priority 6),
`src/isa/aarch64/lower/isle.rs` (`vtruebr_on`). A `brif`, `select` or
trap on `vall_true x` uses `uminv; fmov` and a `cbz`/`cbnz` on the result;
on `vany_true x`, the `vanytrue` flags. The default materializes the
bool first (`cmp; cset`) and then tests it (`tst; b.eq`), three extra
instructions on every iteration of a vectorized search loop.

## `try_call` to a Windows fastcall callee (2026-11-17)

`src/isa/call_conv.rs` (`supports_exceptions`): `WindowsFastcall` is
accepted, with no exception payload values (`exception_payload_types` and
the x64 `exception_payload_regs` stay empty). Only rustc_codegen_pliron's
`PLIRON_SEH=1` emits such a call: its personality claims the call site
through the `.xdata` scope table and resumes at the landing pad with
`RtlUnwindEx`, which restores the nonvolatile registers; the exception
travels through a TLS slot. Without the knob nothing changes.
`src/isa/x64/abi.rs` (`get_regs_clobbered_by_call`): the exceptional
edge of such a call clobbers what a normal fastcall call does
(`WINDOWS_CLOBBERS`; `RtlUnwindEx` restores nonvolatiles); it panicked
before.

## `PLIRON_SIBCALL` (default on since 2026-11-19, `=0` off): `return_call` on aarch64's platform ABIs

`src/isa/call_conv.rs` (`supports_tail_calls`, `pliron_sibcall`):
`SystemV` and `AppleAarch64` accept `return_call` unless `PLIRON_SIBCALL=0`. Only
`pliron-clif-opt`'s `sibcall` step emits one there, and it guarantees
that neither side has stack arguments or a stack return area, so the
`tail` convention's incoming-argument bookkeeping is empty (the
`debug_assert` in `src/machinst/abi.rs` allows exactly that). Nothing else
reads `supports_tail_calls` but the verifier.

FASTCC with tail calls: `src/isa/aarch64/inst/mod.rs` (`ReturnCallInfo::
pliron_clobbers`, `pliron_tail_clobbers`), `src/isa/aarch64/lower/isle.rs`
(`gen_return_call_info` looks up the callee's recorded set),
`src/machinst/mod.rs` (`MachInst::pliron_tail_clobbers`),
`src/machinst/vcode.rs` (`pliron_written_regs`): a direct `return_call` to
a function whose set was recorded adds that set to the caller's own and
counts as a returning block; a tail call to an unknown callee still
records nothing. Callers add `x16`, `x17` and `x30` at every narrowed call
site, which covers the epilogue's scratch and linker veneers on the `b`.

## `PLIRON_X18=1`: Linux targets only (2026-11-19)

`src/isa/aarch64/inst/regs.rs` (`x18_allocatable`): the knob takes effect
only when `isa_builder` recorded a Linux triple (`set_x18_linux_default`,
which nothing read before). It used to make x18 allocatable on Darwin and
Windows too, where the platform reserves it (macOS zeroes it on context
switches). Stanza `x18`.

## `pliron_move` for regalloc2's `PLIRON_RA2_POTTS_COPY` (2026-11-20)

`src/machinst/vcode.rs` (`RegallocFunction for VCode`): `pliron_move`
reports `MachInst::is_move` copies as `(source, destination)` vregs.

## `PLIRON_A64_HALFCLOB` (default on since 2026-11-20, `=0` off): v8-v15 survive calls for values of at most 64 bits

`src/machinst/vcode.rs` (`pliron_strip_half_clobbers`,
`pliron_calls_without_wide_live`, `pliron_written_regs`),
`src/machinst/compile.rs` (called before regalloc),
`src/machinst/mod.rs` / `src/isa/aarch64/inst/mod.rs`
(`MachInst::pliron_call_half_clobbered`: aarch64 `v8`-`v15`).
`default_aapcs_clobbers` marks every vector register clobbered by a call
because regalloc2 has no partial registers, so every `f32`/`f64` live
across a call was spilled (LLVM keeps them in `d8`-`d15`). For each plain
call (not a terminator, `CallType::Regular`) across which no vreg wider
than 64 bits in the float class is live (liveness of the wide vregs only,
bitsets, round and count budgets), the half-clobbered registers leave the
call's clobber set before allocation; `try_call`s included (on the unwind
edge the unwinder restores `d8`-`d15` from CFI, which records their saves
as DWARF registers 72-79). regalloc2, its checker and the
emission-time liveness read the stripped sets; the prologue saves what the
allocation used (as `d` registers). The FASTCC summary adds the registers
back so a caller holding a 128-bit value never believes such a function
preserves them whole. Stanza `halfclob`.

## Frequency-weighted code cost for a compile-both choice (2026-11-20)

`src/machinst/vcode.rs` (`pliron_cost_begin`, `pliron_cost_end`,
`pliron_cost_take`; re-exported from `lib.rs`). Between begin and end,
`VCode::emit` records each emitted block's start offset and its placement
frequency (`block_freq`, entry = 1); after emission it stores
`[total, once]`: frequency times bytes / 4 summed over all blocks, and over
the blocks whose frequency is at most the entry's. Regalloc's moves, spills
and reloads count because they are emitted; a branch the buffer deletes
moves the next start back, and the emptied blocks drop out. Used by
`pliron_clif_opt::ivsr::pick` (`PLIRON_IVSR=2`) to choose between two CLIF
versions of a function.

## `PLIRON_TAILARGCOPY` (default on since 2026-11-22, `=0` off): detach tail-call arguments

`src/machinst/lower.rs` (`gen_return_call_args`): `arg_detach` runs for
`return_call` as it does for calls, so a multi-use argument's fixed
register binds only a copy made at the tail call. lol_html's tag scanner
state functions leave their byte loop through `return_call next(self,
input, len)` (`x1`, `x2`) and through calls taking the same values in
`x2`, `x3`; the input's whole-function bundle carried both requirements,
was split at the tail call inside the loop, and moved the pointer and
length through scratch registers on every byte (`tag_name_state` 9
instructions per byte, LLVM 3). Exact counts: html -0.396%, protobuf
-0.144%, json +0.007%, blind-sig +0.020%, the rest within noise.

## Pairwise max/add as `umaxp`/`addp` (`PLIRON_PAIRWISE_ISLE`, default on since 2026-11-22, `=0` off)

`src/isa/aarch64/lower.isle` (rules at priority 31 before the `uextend`
section), `src/isa/aarch64/lower/isle.rs` (`pliron_pairwise_isle`):
`umax`/`iadd` of the `uzp1` and `uzp2` shuffles of one pair of vectors,
`i8x16` directly or `i16x8`/`i32x4` through bitcasts, either operand
order, is one `umaxp`/`addp`. pliron-clif-lower's `neon_pairwise` emits
`vpmaxq_u8(a, b)` that way; memchr's NEON search tests its compare masks
with it (`uzp1; uzp2; umax` was three instructions per 16 or 64 bytes).

`PLIRON_MINMAXIMM` (the `cmp_and_choose_imm` rule in `lower.isle`) was
default on since 2026-11-22 (`=0` off), flipped with `PLIRON_BITCAST2`
and `PLIRON_PAIRWISE_ISLE`: html -0.312%, pulldown -0.338% exact non-nop.

## Wide constants keep their hoist (`PLIRON_ELABKEEP_WIDE`, default on since 2026-11-22, `=0` off)

`src/egraph/elaborate.rs` (`wide_const`, a `wide` argument to
`keep_out_of_loop`), `src/egraph/mod.rs` (`orig_block` also records such a
constant): an `iconst` of three or four `mov`/`movk` instructions (no
repeating pattern a logical immediate could encode) stays ahead of the
loop the pipeline hoisted it out of. `ELABKEEP`'s rule needs an operand
the loop does not otherwise use, which a constant never has, so
elaboration put a bit test's 64-bit mask back into lol_html's
`tag_name_state` byte loop.

## Jump tables index with the unclamped index (`PLIRON_JT_DIRECT`, default on since 2026-11-22, `=0` off)

`src/isa/aarch64/inst/emit.rs` (`JTSequence`): with the deferred narrow
table and an unchecked (unreachable-default) jump table, the entry load
indexes with `ridx` itself (`uxtw`); the copy into `rtmp2` is not emitted.
Checked tables originally skipped the Spectre clamp in the same way, but
the wasmtime#14826 backport (below) makes the clamp to the final default
entry mandatory for correctness, so the knob now affects only unchecked
tables.

Original measurement of the broader form: pulldown -0.342%, protobuf
-0.138%, html -0.093%, json -0.039%, the rest flat.

## Loop chains stay together (`PLIRON_LOOPCHAIN=1`, opt-in)

`src/machinst/blockorder.rs` (chained order): after a chain that ends
inside a loop, the loop's remaining chains (its blocks in RPO, inner loops
included, one cursor per loop) are emitted before anything outside it,
then the enclosing loop's. Chains start at RPO positions, so a loop body
chain RPO reached after the loop's exits was laid out behind them, and a
value split at a call in an exit block kept its second register over that
body (linear ranges): lol_html's `tag_name_state` moved its input slice to
`x4`/`x5` and back on every byte.

## Function-exit chains last (`PLIRON_EXITLAST=1`, opt-in)

`src/machinst/blockorder.rs`: a chain that starts outside every loop and
ends in `return`/`return_call`/a trap is emitted after all other chains.
The narrow form of `PLIRON_LOOPCHAIN` (which cost compression +1.9% and
regex +0.4% by regrouping every loop).

## Clamp compares (`PLIRON_MINCMP`, default on since 2026-11-22, `=0` off)

`src/opts/pliron.isle`, `src/opts.rs` (`pliron_mincmp_on`): `umin x, y`
compared against `y` (and the `umax`/`smin`/`smax` mirrors) folds to a
constant. Upstream's `(ule ty (umin ty x y) x)` family binds one `ty` to the
compare result and the operands, so it never matches a scalar compare.
lol_html's `Bytes::slice` clamps then bounds-checks against the same length.

`PLIRON_ELABKEEP_WIDE` narrowed (2026-11-22): a wide constant keeps its
hoist only when the incoming function used it outside the loop alone (its
users were hoisted with it: a division's magic multiplier, whose `umulhi`
followed it back into lol_html's `init_items` loop). The first form, every
wide constant, cost pulldown +0.45% (bit-test masks used in the loop).

`PLIRON_MINCMP` exact non-nop: html -0.083%, the rest within noise.

Narrowed `PLIRON_ELABKEEP_WIDE` exact non-nop: html -0.019%, the rest within
noise; default on since 2026-11-22.

## Pre/post-indexed save at offset 0 (`PLIRON_A64_PUSHFOLD`, default on since 2026-11-22, `=0` off)

`src/isa/aarch64/abi.rs` (`pushfold`, flat save/restore): when the flat
allocation holds only the callee saves, the save at offset 0 is a
pre-indexed store that does the `sub sp` and its restore a post-indexed load
that does the `add sp`. Two instructions per call of a function with callee
saves and no locals (lol_html's state functions: `stp fp, lr; mov fp, sp;
str x19, [sp, #-16]!`). Same layout and unwind offsets.

`PLIRON_A64_PUSHFOLD` exact non-nop: pulldown -0.855%, protobuf -0.576%,
html -0.508%, json -0.152%, blind-sig -0.106%, regex -0.049%, compression
-0.022%, blake3 flat.

`PLIRON_AMODENEG` exact non-nop (2026-11-22): pulldown -0.863%, json
-0.315%, protobuf -0.234%, html -0.166%, blind-sig -0.161%, regex -0.014%,
compression flat. Default on.

2026-11-22 measurements of the 2026-11-17 opt-ins (exact non-nop):
`PLIRON_ARGPARAM=1` protobuf -0.048%, html -0.010%, regex -0.006%, blind-sig
-0.166% (noisy), the rest flat: default `1`. `PLIRON_DUPPARAM=1` flat
(pulldown +0.026%, blind-sig -0.088%): stays opt-in. `PLIRON_RA2_COPYHINT=1`
(regalloc2) protobuf +0.123%, html +0.080%, compression +0.056%: stays off.
`PLIRON_EDGECONST=1` pulldown -1.391%, protobuf -0.372%, html -0.335%, json
-0.188%, blind-sig -0.175%, but regex +0.912% (`Fsm::next_state`) and
compression +0.018%.

`PLIRON_EDGECONST=2` (jump tables only) exact non-nop: pulldown -1.202%,
blind-sig -0.148%, the rest flat (regex's `brif` loss is mode 1 only).
Default `2`.

`PLIRON_EDGECONST=3` (`brif` edges outside loops and not into a loop
header, opt-in): html -0.287%, protobuf -0.161%, json -0.130%, blind-sig
-0.105%, but regex +0.907% (`Fsm::next_state`, the same loss as `=1`) and
pulldown +0.035%. Unexplained: a `clif-check vcode` replay of the recorded
`next_state` gives mode 3 the code of mode 2. Left opt-in.

## `PLIRON_AMODESPLIT` (default on since 2026-11-22, `=0` off)

`src/context.rs` (`amode_split`, written 2026-10-31): a loop block's
`p = iadd a, b` whose one use there is a zero-offset load/store address gets
a copy in each other use block, so the load folds `[a, b]`. The limit on
other use blocks is `PLIRON_AMODESPLIT_MAX` (default 16; at the old 4
serde_json's escape scan, whose escape path uses `p` in more blocks, was
left out). Exact non-nop: json -4.996% (`format_escaped_str_contents`: six
instructions a byte, LLVM's), pulldown -0.518%, regex -0.389%, html
-0.061%, blind-sig +0.092% (allocator functions and `sub2`), compression
+0.026% (brotli's register-assignment swing), protobuf and blake3 flat.

Measured 2026-11-22 and left off: `PLIRON_CONSTSINK=1` pulldown +0.683%,
html +0.058%, json +0.021%; `PLIRON_LOADREMAT=1` html +0.606%.

More opt-ins measured 2026-11-22 (exact non-nop), all left off:
`PLIRON_ARGUEXT=1`, `PLIRON_CINC=1`, `PLIRON_FLAGX=1`: no change.
`PLIRON_OUTCOPY=1`: protobuf -0.111%, blind-sig -0.137%, regex -0.042%, but
json +0.197%, pulldown +0.158%, compression +0.096%.
`PLIRON_REMATLOOP=1`: html +0.156%, regex +0.121%; `PLIRON_REMAT_CARRIED=1`:
regex +1.508%, html +0.187%. `PLIRON_RA2_USESPLIT_MULTIBLOCK=1`: noise.
`PLIRON_RORFOLD_MULTI=1` saves instructions everywhere (regex -0.328%,
blake3 -0.211%, protobuf -0.128%) but is the rule patch 71 turned off for
time: the shifted-operand ops' latency made blake3 1.39x LLVM. Fewer
instructions, slower; stays off.

## `PLIRON_COST_NOPAD` (default on since 2026-11-22, `=0` off)

`src/machinst/vcode.rs`: the frequency-weighted code cost
(`pliron_cost_begin`/`pliron_cost_take`, which `ivsr::pick` compares under
`PLIRON_IVSR=2`) leaves out the loop alignment pads (`LOOPALIGN`, `ALIGN64`
and the skipped-header-jump pad). Pads move with every byte emitted before a
loop and with `PLIRON_PLACE_PHASE`, so the pick flipped on code placement
alone: in one placement copy brotli's `BrotliCreateHqZopfliBackwardReferences`
ran +906k instructions, in the other -53k. With the fix both phases give
identical costs. Alone: noise on seven programs, blind-sig +0.084% (its
copies under the old cost disagree; logged as accepted).

**2026-12-20 fix**: `PLIRON_ALIGNFT=2` (2026-11-26) and `PLIRON_PADJUMP=2`
(2026-11-27) later added 4-byte jump-covered pads before `pad_cum` was
updated, and `LOOPALIGN=16` retained a residual offset leak (`-0.9697` on
`rust-html-rewriter::exec_without_attrs`). Under `cost_nopad` (`want_cost &&
cost_nopad_on()`), `VCode::emit` now forces `phase = 0` and skips
`LOOPALIGN`, `ALIGN64`, `PADJUMP`, `ALIGNFT`, and `skip_jmp` alignment pads
and jump covers outright rather than subtracting them after the fact.
Regression: `pliron-clif-opt/tests/cost_phase_invariance.rs`. Details:
`docs/history/2026-12-20-exec-without-attrs-determinism.md`.

## `PLIRON_BUMPHOIST_LOOPONLY` (default on since 2026-11-22, `=0` off)

`src/context.rs` (`bump_hoist`): only parameters of blocks inside loops are
post-index candidates. Entry-block parameters qualified, so a function that
kept `self + k` (a field address passed on or stored) had every later use of
`self` rewritten as `(self + k) - k` in its block: lol_html's
`handle_end_tag_hint` ran `sub xN, x21, #0x1e1` five times per call. Exact
non-nop: pulldown -1.267%, html -0.289%, protobuf -0.135%, blind-sig
-0.071%, json -0.067%, regex -0.049%, compression and blake3 flat. Test
`pliron-clif-opt/tests/bumphoist_entry.rs`.

## `PLIRON_LOWBITS` (default on since 2026-11-22, `=0` off)

`src/opts/pliron.isle`, `src/opts.rs`: known low zero bits of `x * k` or
`x << sh` (i64): `(x * k + c) & -(2^s)` is `x * k`, and `x * k + c <u x * k`
(the overflow test) is false, when `k` has at least `s` trailing zeros and
`0 < c < 2^s`. hashbrown's `calculate_layout_for` (`48 * n + 7` rounded down
to 8, then tested for wrapping). Measured with `PLIRON_WIDE128_VARSHIFT`
(which lets the egraph see hashbrown's rehash closures at all): html
-0.119%, protobuf -0.013%, blind-sig +0.024% (allocator noise).

## `PLIRON_X30=3` (default since 2026-11-23; `=0` off, `=1`/`=2` the older modes)

`src/machinst/abi.rs` (`has_calls`), `src/isa/aarch64/inst/regs.rs`
(`x30_mode`): mode 2 (the link register is allocatable where a frame
record exists anyway) plus leaves of at least `PLIRON_X30_MIN` (default
256) instructions, which spill and set up a frame record anyway. blake3's
`compress_in_place` (a leaf with a frame record) gets `x30`: -0.8% macOS
instructions; small leaves stay frameless (`=1` cost rust-json and
pulldown-cmark there). `harness/placement.py --no-exact`, 4-8 copies:
blake3 instructions -1.04%, cycles -2.0% (real); html, json, pulldown,
regex, compression, protobuf, blind-sig within placement.

## `PLIRON_CMN_NARROW` (aarch64, default on since 2026-11-23, `=0` off)

`src/isa/aarch64/inst.isle` (`emit_icmp` rules 12/13,
`put_in_reg_sext32_sink`), `src/isa/aarch64/lower/isle.rs`
(`cmn_narrow_on`): an 8/16-bit signed `icmp` against a constant compares
the sign-extended operand with the sign-extended constant as an immediate
(`cmp w, #k`, or `cmn w, #-k` for negative `k`); a single-use narrow load
operand becomes the extending load (`ldrsb`/`ldrsh`). UTF-8's
`is_char_boundary` (`(b as i8) >= -0x40`, behind every `&s[a..b]`) was
`ldrb; mov w0, #0xc0; sxtb; cmp w1, w0, sxtb` and is `ldrsb; cmn #0x40`,
as LLVM's. Extended-register compares: pulldown-cmark 117 -> 0, regex 74
-> 0, html 71 -> 11, json 21 -> 11. Test
`pliron-clif-opt/tests/aarch64_cmn_narrow.rs` runs every `i8` value (and
an `i16` sweep) against eleven constants and four conditions, from memory
and from a register with junk above the narrow value.

Fix (2026-12-22): the load sinks only when the root instruction being
lowered does not read the value itself (`sext_sink_ok`,
`Lower::root_rereads`). Scalar `smax`/`smin`/`umax`/`umin` lower as
`emit_icmp x, y` then `csel x, y`, so the `csel` read the load after the
compare had sunk it: `assertion failed: !self.inst_sunk.contains(&inst)`
in `put_value_in_regs` on zune-jpeg 0.5.17's `validate_progression`
(`smax (load.i8), 0`; the `image` crate). Test
`minmax_of_a_narrow_load_keeps_the_load` in the same file (fails without
the check).

## `PLIRON_EXTCLEAN` (aarch64, default on since 2026-11-24, `=0` off; opt-in 2026-11-23)

`src/isa/aarch64/lower/isle.rs` (`wide_uext_clean`: `uload8`/`uload16`/
`uload32`), `src/isa/aarch64/inst.isle` (`val_already_extended`: narrow
integer `extractlane`): `ldrb`/`ldrh`/`ldr w` and `umov` zero the
register above the narrow width, so `ireduce` of such a value and narrow
compares on it need no `uxtb`/`uxth`. pulldown-cmark's byte dispatch in
`scalar_iterate_special_bytes` (`ireduce.i8 (uload8.i64 p)` feeding the
`match`) lost its per-byte `uxtb`; 30 `umov.b; uxtb` pairs in pulldown.
Test `pliron-clif-opt/tests/aarch64_extclean.rs` (every byte value, run).

## `PLIRON_CLOSELATCH` (aarch64, default on since 2026-11-24, `=0` off)

`src/machinst/placement.rs` (chain walk's successor key): a successor
that jumps to the chain's head is the loop's latch — on an edge-weight
tie it now beats an if-arm for the fallthrough slot (new `closes` key
between `reach_loop` and `!unplaced_other`). pulldown-cmark's
`scalar_iterate_special_bytes` head `brif is_special, dispatch, latch`
picked the dispatch arm and ordinary bytes paid `cbz` + `b.lo` (two
taken branches per byte); now `cbnz dispatch; add; cmp; b.lo`, one —
LLVM's shape. std corpus: 11 of 4,979 fns change, weighted insts -136
net (memchr's two_way searchers +96 each are the loss: an unrolled
compare chain moves out of line). Held-out: instructions within +-0.3%
everywhere; ms/cycles lean down (pulldown min -2.5%).

## `PLIRON_SIBCALL_IND` (aarch64, opt-in)

`src/isa/aarch64/inst/mod.rs` (`ReturnCallInfo::call_conv` field,
`ReturnCallInd` operand collection), `src/isa/aarch64/lower/isle.rs`
(`gen_return_call_info` / `gen_return_call_ind_info` fill it from the
sig): upstream pins the indirect tail-call target to `x1`, which is only
free under the `tail` convention — it is an argument register on
`SystemV`/`AppleAarch64`. The pin is `x17` (`tmp2`) on the platform
conventions: never an argument register, never callee-saved, and
untouched by `emit_return_call_common_sequence` (`gen_sp_reg_adjust`
uses `x16`/`spilltmp` only). With `PLIRON_SIBCALL_IND=1` the sibcall
pass emits `return_call_indirect` on the platform CCs — lol_html's
`FnMut::call_mut` vtable shim (`ldp; ldr; br x17`, as LLVM's `br x3`
shape) and state-machine `next(state)` transitions through function
pointers. rust-html-rewriter A/B (release dylib): instructions -0.8%,
cycles -0.9%.

## `PLIRON_X16` (aarch64, opt-in): x16 allocatable

`src/isa/aarch64/inst/regs.rs` (`x16_allocatable`), `abi.rs`
(`get_machine_env_calls` env key grows to 16 slots; `gen_sp_reg_adjust`
chains `imm12` add/sub forms — no scratch register, so it stays safe at
the shrink-wrap save point mid-function), `inst/emit.rs`
(`emit_scratch_reg` + `mem_finalize`'s new `avoid`/`post_insts`: the
far-stack-offset address scratch is borrowed with a
`str tmp, [sp, #-16]!` / `ldr tmp, [sp], #16` bracket — veneer
convention — avoiding the mode's base and the access's value/dest
register; x29 is the last-resort borrow), `inst/mod.rs` (LoadAddr print
mirror; `Branch26` veneer gains an x16-only variant that saves x16 and
branches through x17), `machinst/abi.rs` + `machinst/vcode.rs` +
`machinst/compile.rs` (`machine_env`/`get_machine_env_calls` take the
lowered instruction count). Prologue users (stack-limit check,
probestack, frame setup) run where no allocated value is live in x16
and need nothing.

Both IP registers allocatable at once had one residual: an
indirect-branch veneer cannot preserve the register that carries the
target (inherent — `br` has no memory-indirect form and the ABI
reserves IP regs for this), so a live x16 across an intra-function `b`
more than ±128MB away would be clobbered. Closed by
`ip_regs_allocatable` (`aarch64/abi.rs`): when both `PLIRON_X16` and
`PLIRON_X17` are on, a function whose vcode count could let its buffer
exceed `b`'s ±128MB reach (`num_insts × 1KiB ≥ 128MB`, several times
the ~240B/inst worst case including regalloc edits) keeps both IP
registers reserved — upstream's env exactly — so wherever a veneer can
actually fire both are dead at the branch edge. Single-knob
combinations never needed it: the veneer's target carrier is the
reserved register and its save restores the allocatable one. `bl`
sites have dead scratch regs regardless; the only remaining hole is
the `force_veneers` debug hook, which has no in-tree users.

## `PLIRON_CONSTSINK_V` (on by default, `=0` disables): rematerializable-constant sinking

`src/context.rs` (`Context::pliron_constsink`, runs inside
`Context::optimize` post-pipeline; the same pass also exists as the
`s_constsink` pipeline step in `pliron-clif-opt`, where it runs on
pre-preopt CLIF — gated there on `PLIRON_CONSTSINK`, and the older
`const_sink` below on `PLIRON_CONSTSINK_OLD`; the three were one knob
`PLIRON_CONSTSINK` in 469b00c1, split 2026-11-25 when their held-out
deltas turned out to differ: `_V` carries the html/regex wins, the
pipeline pass and `const_sink` carry the compression/pulldown
regressions). `constdedup` and the block-cloning passes park one
def per distinct constant at a dominating block — often the entry —
so a constant used only in deep bail arms pins a register across the
whole function: encoding_rs's `utf8_valid_up_to` banked 0..=8 in
x2-x11 and paid five callee-saved pairs for the ASCII loop's working
set, where LLVM materializes a `mov` inside each cold exit.

For every `iconst`/`f32const`/`f64const` def: when every use sits
below one deeper common dominator, move the def to its top (never
into a deeper loop nest); otherwise clone a copy per use block ahead
of the earliest use, with use blocks sharing an innermost loop
getting one shared copy at their in-loop common dominator. A deeper
loop block only gets a copy when it kills the banked def outright —
every deeper group's uses must be cheap: a `brif`/`br_table`
selector arg never is, nor is a `try_call`/`return` operand — those
take a register per execution (brotli's `SetCost(model, 704, .., 0)`
clone paid a `mov` per trip until 2026-11-25); a terminator use is
cheap iff the block dominates no latch of its innermost loop and no
carrying edge feeds a latch (regex's `next_state`, `c_utf8_seq` paid
per trip otherwise); an inst use is cheap iff the operand folds into
an aarch64 immediate at lowering. Held-out irdiff vs baseline:
regex -91K (next_state flat, `c_utf8_seq` -26K), rust-html-rewriter
-618K (`utf8_valid_up_to` -319K).

## `PLIRON_ALIGNFT` (on by default at 2 since 2026-11-26; `=0` disables, `=1` suppress-pads diagnostic): loop-head pads on hot fallthrough entries

`src/machinst/vcode.rs` (`VCode::emit`). The NOP pad that 16-byte-aligns
a loop head sits on the head's *fallthrough* entry too, and when that
entry comes from inside an enclosing loop the pad is a per-trip cost
(rust-html-rewriter ran ~537k pad NOPs to LLVM's ~11). `loop_span` is a
difference array over `final_order` positions marking emitted
backward-edge spans (cold blocks excepted, edge blocks resolved to
their real target); a head's fallthrough entry is "hot" when the last
byte-emitting block before it is inside such a span and actually falls
through — the walk-back skips `merged`/`noret_dead` blocks and
label-aliased `b`-only blocks, mirrors `skip_jmp` (a trailing `b` to
the head is dropped, so the inst before it ends the stream), and then
reads the ending terminator: `None` falls through, a lone `Branch`
with the head in its (≤2) successors is a `b.cond`'s not-taken arm,
anything else (a `b` elsewhere, a condbr-plus-trampoline pair, a jump
table) leaves the pad dead.

Two sites emit those pads and both check the same predicate: the head's
own `new_offset` pad (predecessor ends mid-stream or in a `b.cond`),
and the `skip_jmp` tail pad that lands the head's 16-byte alignment at
the end of a block whose `b` to the head was dropped — that second
site is where nearly all the executed pads are. `=1` drops the pad on
a hot entry (the head lands unaligned on every path); `=2` keeps the
pad but starts it with a `b` to the head — one executed instruction
on the hot entry, the NOPs dead bytes, the head still aligned for the
backedge (its label binds after the pad). Measured (aarch64-linux
callgrind, macOS `ab.py`): mode 2 -135k executed NOPs on
rust-html-rewriter (-0.10% instructions, cycles ~neutral); mode 1
removed the same pads but cost +0.8% cycles from the lost alignment,
so `=1` is kept only as a diagnostic. pulldown-cmark and blake3-scalar
within noise.

Addendum (2026-11-30): the analysis-phase conditional-fallthrough skip
(patch 98's "aligned like loop heads unless entered by a conditional
fallthrough") is now hotness-aware: it reads the same `loop_span` table
(hoisted — computed whenever alignment or ALIGNFT is on, not only
under ALIGNFT) and skips the pad only when the layout predecessor's
emission position is inside a loop span. The unconditional skip was
the only protection x86-64 has (the jump-cover needs fixed-size
instructions for the pad accounting), and it also fired on heads whose
fallthrough entry is *cold* — x64-linux `tests/loopalign`'s remainder
loop was entered once per call from the unrolled preamble's last exit
test and sat at 0x...7 unaligned. Cold entries now keep the pad (a few
NOPs once per loop entry) on every ISA; hot in-loop entries are skipped
exactly as before. Oracle: `test.sh loopalign` on x86-64-linux.

## `PLIRON_PADJUMP` (default `2` since 2026-11-27; `=0` off): cover large pads with a jump

`src/machinst/vcode.rs` (`VCode::emit`), same site as `PLIRON_ALIGNFT`.
A pad of `n` or more instructions ahead of any non-entry block starts
with a `b` to the block it pads: the NOPs keep the head's alignment but
stop executing on the fallthrough entry, one executed instruction
replacing the pad's. Count-safe by construction — an executed pad loses
at least one instruction, a dead one is unchanged. Where `ALIGNFT=2`
covers only pads whose fallthrough entry is inside a loop span (per-trip
hot), this covers the rest: loop heads entered hot from outside the loop
(state-machine inner loops re-entered per token) and every other large
pad. Exact counts (aarch64-linux callgrind): rust-html-rewriter -164k
executed instructions (nops 297k -> 99k, x1.072 -> x1.070), rust-json
-126k, regex and blind-sig flat.

## xreduce: `ireduce` of packed-field deposits (`PLIRON_XREDUCE`, opt-in `=1`)

`src/opts/pliron.isle`, `src/opts.rs` (`pliron_xreduce_on`,
`pliron_ishl_clears`, `pliron_band_clears`, `pliron_field_clear`):
truncation leftovers the upstream `ireduce` push-down rules
(`(ireduce ty (bor a b))` and friends) create in scalarized
packed-field code — key/enum types whose bytes get deposited into and
extracted out of a word.

- `ireduce.N (x << k)` is 0 when the effective shift reaches `N`.
- `ireduce.N (x & m)` is 0 when `m` clears every bit below `N`.
- `ireduce.N (((x & m) | (y << k)) >> k)` is `ireduce.N y` when `m`
  clears the `[k, k+N)` window (either `bor` order) — extracting the
  field a deposit chain just wrote.

regex's `c_utf8_seq` suffix-cache loop ran `lsl; uxtb; orr` for the
first fold and `ubfx` for the second every iteration (LLVM keeps the
byte registers directly). `cargo test -p pliron-clif-opt --test
egraph_rules` covers all three; `--tag xr` callgrind on regex for the
measurement.

## uncheckdiv: unchecked `/`/`%` lowering (`PLIRON_UNCHECKDIV`, opt-in `=1`)

`src/isa/aarch64/lower.isle` (rules `udiv_*_unchecked`, `sdiv_*_unchecked`,
`urem_*_unchecked`, `srem_*_unchecked`, `pliron_unchecked_div` extern in
`lower/isle.rs`): skip `trap_if_zero_divisor` and, for `sdiv`,
`intmin_check`+`trap_if_div_overflow` when `PLIRON_UNCHECKDIV=1`. rustc MIR
dominates every `/`/`%` with its own `Assert` that calls
`panic_const_*`, so the `cbz`+dead-trap-edge cranelift appends per op is a
duplicate LLVM doesn't have (`h % sparse.len()` in regex's c_utf8_seq runs
it ~29k times). Off by default: a CLIF producer that relies on the CLIF
trap semantics (e.g. a fuzzer feeding bare `urem x, 0`) keeps them.

## taildup: post-RA tail duplication (`PLIRON_TAILDUP`, opt-in `=N`, `=1` means 3)

`src/machinst/vcode.rs` (`emit`): when an emitted block ends `b T` and T
is a small jump-terminated block (at most N insts before its terminator;
no calls, traps, safepoints, `args` pseudos, flag-setting compares, or
trailing edits; not the shrinkwrap save block, `noret_dead`, entry, or
an indirect-branch target), the `b T` is replaced by a replay of T's own
inst/edit stream so the path runs T's insts then T's `b` — one taken
branch instead of two. Unconditional-`b` terminators only: a two-target
`b.cc`'s not-taken edge is an implicit fallthrough at T's own emission
position and cannot be replayed elsewhere (the first version allowed it
and miscompiled cmp3/lto — the fallthrough landed on whatever followed
the pred in `final_order`). Cold preds are skipped (size for nothing)
and `b T` where T is the next block in emission order (MachBuffer folds
it anyway). Spliced copies do not update `inst_offsets` (T's own site
keeps the canonical record). LLVM's analog is `TailDuplicator`.
`PLIRON_TAILDUP_BUDGET` (default 96, `=0` unlimited) caps the total
insts duplicated into one function — the outlier is a giant generated
body where every block ends `b T` (protobuf worst: ~38 sites ≈ 150
insts; 96 covers ~24 sites at the 4-inst `=3` maximum). Earlier `=6`
measurement: protobuf −10.7k / pulldown −49.2k executed insts for
+0.6% / +2.1% `.text`. Gate 139 green under `PLIRON_TAILDUP=6`.

## zrmov / zrstp: `iconst 0` rides the zero register (`PLIRON_ZRMOV` / `PLIRON_ZRSTP`, opt-in `=1`)

`src/isa/aarch64/inst.isle` + `lower.isle` (externs `pliron_zrmov` /
`pliron_zrstp` in `lower/isle.rs`): `PLIRON_ZRMOV` materializes `iconst 0`
as `mov rd, xzr` (ORR with the zero register — LLVM's spelling and a
move-elimination candidate on Apple cores, where `movz` executes on an
ALU; instruction-count neutral). `PLIRON_ZRSTP` stores an `iconcat` with
an `iconst 0` half via `stp xzr` through `put_in_reg_or_zr`. protobuf
executed `mov xN,#0` is ~561k vs LLVM's ~13k `movz` + ~483k `mov wN,wzr`;
the remaining delta is folding `zr` into `str`/`csel`/`csinc`/`cmp`
operand positions — not yet implemented.

## carrycmp: `icmp ult (a+b), a` emits `cmn a,b` for flag_twin (`PLIRON_CARRYCMP`, opt-in `=1`)

`src/isa/aarch64/inst.isle` emit_icmp rules 14/15 + extern
`carry_cmp_cond` in `lower/isle.rs`: the checked_add idiom
`icmp ult (a+b), {a|b}` (and `uge`/`ugt`/`ule` mirrors) is the carry-out
of `a+b` — emit `cmn a,b` with the remapped cond (`hs`/`lo`) instead of
`subs sum,a`. The `cmn`'s operands are the iadd's own, so vcode's
flag_twin merges it with the sum's `add` into one `adds` — LLVM's
`adds; b.hs` shape. Count-neutral when the twin doesn't reach (iadds in
different blocks). protobuf −63.6k executed.

flag_twin's madd variant (machinst/vcode.rs twin loop +
`MachInst::madd_mul_operands`/`mul_def_with_operands`/`flag_twin_madd`
hooks, aarch64 impls in emit.rs) covers the madd-fused shape
`mul m,a,b; madd d,a,b,c; cmn {m,c}`: the backward scan proves `m`'s def
is `mul`/`madd ,,,xzr` on the same multiplicands with no redefinition
between, the forward twin replaces the madd with `adds d,m,c` (same
flags as the cmn — no cond remap). The `rd ∉ uses` veto applies to the
fused inst's uses `{m,c}`, so `madd` with `rd` aliasing a multiplicand
still fuses. Fires whenever a `cmn` sits adjacent — practical trigger is
the carrycmp emit path. protobuf +1 net site (its checked_add sites are
mostly not this shape); digit-accumulation loops (the /tmp/cadd repro)
fuse every iteration.

## csetbr: `cset;tst;b.ne` / `cset;cbnz` → `b.cc` (`PLIRON_CSETBR`, opt-in `=1`)

`machinst/vcode.rs` post-RA pass + `MachInst::flag_tested_reg`/
`flag_test_on_cset`/`flag_cc_branch`/`flag_zero_test`/
`flag_branch_cset_fuse` hooks (aarch64 impls in emit.rs). The
`uadd_overflow`+`brif` residual: ISel can't look through a
multi-result def, so the flag materializes as `adds; cset of,cc; tst
of,#0xff; b.ne`. The pass removes *both* the `tst` (itself a flag
write — the fused branch inherits the flags the `cset` sampled, which
is why the zero-test must be deleted rather than rewritten) and, when
the materialized bool has no other use (inst operands + block-param
`edit_vregs` use-count == 1), the `cset` — `adds; b.cc` remains, LLVM's
ISel shape. The direct `cset; cbz/cbnz` arm rewrites the branch in
place (no flag writer between). Gaps allow only `nzcv_free` insts and
flag-free regalloc edge moves; `rd`'s def-scan runs ≤15 items back.
Gate clean under the knob; protobuf −61k executed.

## switchpretest: padded `br_table` indexed by the raw value (`PLIRON_SWITCH_PRETEST`, default on since 2026-11-27, `=0` off)

`src/isa/aarch64/lower.isle` (three rules mirroring the `btsub_imm` forms
at priorities 4/4/5) + `btsub_pre`/`jt_pad_targets` in `lower/isle.rs`: a
`br_table` on a narrow `(c - s) mod W` index (`uextend (isub c, j)` /
`uextend (iadd c, -j)`, the `btsub_imm` match) normally folds the
subtraction into the bounds compare. With the knob on and `s` at most
`PLIRON_SWITCH_PRETEST_PAD` (default 64), the table instead gains `s`
copies of the default target in front and is indexed by the raw value:
the bounds check is `cmp x, #(s+n); b.hs default` with no subtraction
anywhere — one instruction less per dispatch for bytes above the highest
case (the dominant default arm of lol_html's state machines: letters sit
above the dense `0x9..0x3e` range) and one less for in-range bytes.
Values below the lowest case take the full table trip through a padding
entry instead of the short bounds branch (+4), which is why the padding
is capped small: they are control characters the parsed formats exclude.
Exact equivalence for every `x` in `[0, W)`: `[s, s+n)` hits the same
entry, `[0, s)` wraps to `>= n` in the subtracted form and lands on a
default padding entry in the padded form, `[s+n, W)` fails both bounds
checks.

Exact instructions, html (the target): 91,876,434 -> 91,705,997
(-170k; one per dispatch iteration across the lexer/tag_scanner state
machines, no symbol regressed). Regression tests:
`pliron-clif-opt/tests/jt_pretest.rs` (runs every byte value, decodes the
padding; red without the rules).

## zfresh: edge-local `iconst 0` vregs (`PLIRON_ZFRESH`, default 3, `=0` off)

`src/machinst/lower.rs`, `src/machinst/isle.rs`, `src/machinst/mod.rs` and
`src/isa/aarch64/inst/mod.rs`: an `iconst 0` used as a branch/blockparam
argument (bit 0) or call argument (bit 1) is materialized into a fresh vreg
at the use edge instead of reading the constant's shared, often long-lived
vreg. `MachInst::gen_zero` is the backend hook; aarch64 implements it as
`orr rd, xzr, xzr` (the `mov rd, xzr` alias). The ORR form is deliberate:
vcode rightly rejects the architectural zero register as the source of its
coalescable `Mov` pseudo-instruction. Because regalloc block arguments
cannot name a pinned nonallocatable register at all, the zero still has to
be materialized for phi edges; the win is that the fresh short-range vreg
coalesces with the edge/argument register instead of forcing
`mov shared, xzr; mov arg, shared` (and sometimes spilling the shared zero
across a loop or call).

Edge materializations are emitted while collecting successor arguments,
after the branch in the backwards vcode builder and flushed before the
block boundary, so they land before the branch in final order; synthetic
critical-edge blocks flush them separately. Constants are pure and the
original `iconst` simply goes dead when all of its uses are rewritten.

Exact executed instructions, rust-html-rewriter, same release dylib:
`PLIRON_ZFRESH=0` 91,705,965; both bits (`=3`, the default)
91,404,860 (-301,105). Bit ablation on the equivalent pre-cleanup implementation gave
branch-only (`=1`) 91,408,380 (about -297.6k) and call-only (`=2`)
91,702,558 (about -3.4k).
The branch bit removes about 160k executed `mov xN, xzr` plus copies and
zero-live-range spill traffic (it adds about 39k placement nops in that
build, included in the net). Collateral exact totals for `=3` vs `=0`:
regex 45,522,742 -> 45,473,341 (-49,401), blind-sig 32,054,866 ->
32,006,847 (-48,019). A native `dtoa-short` cargo smoke test covers the
critical-edge form that initially exposed the edge-block flush bug.

## `PLIRON_IMMSYNTH` (default on since 2026-11-28; `=0` off): logical-immediate constant synthesis

`src/isa/aarch64/lower/isle.rs` (`load_constant_full`, module-level
`synth_plan` and the `*_plan` candidate builders). Upstream materialized
integer constants only as movz/movn/movk 16-bit slices. The value (or a
nearby reconstruction of it) is often a valid aarch64 bitmask immediate,
and then `orr`/`and`/`eor` immediate forms materialize it in fewer
instructions. This is a port of the candidate set of LLVM's
`AArch64ExpandImm.cpp`, driven strictly by instruction count — a
candidate replaces the slice sequence only when strictly shorter, so the
transform can never lengthen a materialization:

- the exact logical immediate (already mostly caught by the ISLE rules
  for zero-extended values; this also covers sign-extended narrow ones);
- `orr xzr` base + one `movk` patch, with the patched chunk reconstructed
  three ways (zeroed, all-ones, copied from the opposite half — the last
  is what covers replicated-pattern constants with one deviating chunk,
  serde_json's `0xfefefefefefefeff`);
- `orr` of two logical immediates (repeated bytes with two runs per
  element, serde_json's `0x5c5c5c5c5c5c5c5c = 0x1c1c.. | 0x4444..`);
- `orr`+`and` (De Morgan on the inverse) and `orr`+`eor` decompositions;
- a replicated 16-bit chunk + `movk` patches;
- a contiguous run of ones interrupted by one or two chunks;
- identical 32-bit halves: movz/movk of the low half, then
  `orr xd, xd, xd, lsl #32`.

Every plan is checked bit-exactly against the target value by a
reference evaluator in debug builds (`debug_assert` in
`load_constant_full`). Exact counts (same-dylib A/B against
`PLIRON_IMMSYNTH=0`, aarch64-linux callgrind): rust-json -331k
instructions (x1.012 -> x1.004; the three SWAR constants of
`skip_to_escape` now materialize in the same two instructions LLVM
uses), rust-html-rewriter -66k, regex and blind-sig neutral
(blind-sig's exact counts are not deterministic at all: the random RSA
blinding factor makes montgomery's data-dependent paths vary +-25-90k
between two runs of one binary). Regression test: `test.sh` stanza
`immsynth` — 472 generated constants bit-exact at runtime on both knob
settings, plus disassembly pinning of the three serde forms.

## Cost-2 constants keep their hoist (`PLIRON_ELABKEEP_C2`, opt-in `=1`)

`src/egraph/elaborate.rs` (`elab_keep_c2_on`, `const_cost`, a `keep_const`
argument to `keep_out_of_loop`; `maybe_remat_arg` prices the REMATCALL
exception), `src/egraph/mod.rs` (`orig_block` records such a constant):
an `iconst` needing two or more instructions on aarch64 (a bit-test
mask's `movz`+`movk`, neither a logical immediate nor a single-chunk
constant) keeps the position the pipeline gave it. `ELABKEEP`'s rule
breaks on a constant's empty operand list at the innermost loop, so
elaboration re-materialized switchadapt's 64-bit bit-test mask inside
lol_html's `tag_name_state` byte loop — two extra instructions per byte,
erasing the switch transform's gain. `ELABKEEP_WIDE` (three-plus
instructions) does not cover it and deliberately narrows to constants
whose uses are all outside the loop; the use here is in the loop, which
is exactly what licm hoisted the constant out of. One-instruction
constants stay free remats, so the exception in `maybe_remat_arg` for
loops containing a call (the clone costs one instruction, a reload of
the spilled vreg costs one too) now also compares materialization cost
against the one-instruction reload.

## `PLIRON_AMODEISUB` (aarch64, default on, `=0` off): `isub` base folding into load/store offsets

`src/isa/aarch64/inst.isle` (amode rule 1 next to the `iadd` fold) and
`src/isa/aarch64/lower/isle.rs` (`amode_isub_offset`): a load or store
through `(isub base, K)` with instruction offset `off` folds to
`[base + (off - K)]` when the result still encodes (the same
`amode_fold_ok` simm9/scaled-uimm12 test the `iadd` fold uses — negative
outcomes are the point: `ldur`/`stur` simm9 reaches -256..255). This is
the mirror image of the post-index sweep's ONEWB writeback: ivsr
strength-reduces a struct-copy loop onto a pointer IV stepped by the
copy width, the sweep makes the wide access post-indexed, and the
out-of-scan uses that LLVM addresses as negative-offset `ldur`
(`[x6, #-12]`) were materializing `sub x0, x6, #0x10` per iteration
instead. brotli-7.0.0 `BrotliHistogramCombine`'s compaction loop
(cluster.rs:202), rust-compression exact-count validation with
`PLIRON_AMODEISUB=1` (2026-11-28): BrotliHistogramCombine +252k ->
+173.4k (-78.6k executed instructions vs LLVM), total x1.031 -> x1.029;
regex/rust-json/rust-html-rewriter unchanged in that first measurement.
Regression tests: `pliron-clif-opt/tests/amodeisub.rs`. Flipped
default-on after the 2026-11-28 post-index-negative-offset evaluation:
compression overlap with `PLIRON_POSTIDXNEG` is complete, and exact
collateral is positive (regex about -12k, html about -26k, rust-json
about -0.1k).

## `PLIRON_POSTIDXNEG` (aarch64, opt-in `=1`): single-use `sub` base re-addressing

`src/machinst/mod.rs` (`set_mem_base_offset`, `sub_imm`),
`src/isa/aarch64/inst/emit.rs` (the aarch64 implementations), and
`src/machinst/vcode.rs` (the emit-time sweep): a post-index writeback can
leave an access behind the bumped base in another block, where it is
materialized as `sub tmp, base, #K; load/store [tmp, #off]`. The access
is `[base + (off - K)]` in the same wrapping 64-bit address ring. When
the subtraction result has exactly one use in the whole function
(instruction operands, branch blockparam arguments and edge moves all
counted), the difference encodes post-allocation (`simm9` or scaled
`uimm12`; pair accesses use their scaled `simm7`), and neither input
register is redefined across the gap, the sweep rebases the memory
instruction and deletes the subtraction. Plain signed/unsigned-offset
forms only: `mem_signed_offset` never matches the writeback-defining
post-index instruction itself. A zero-register base is refused because
memory base encoding 31 denotes SP rather than XZR. Calls, terminators
and regalloc moves involving either input stop the scan conservatively.
Regression tests:
`pliron-clif-opt/tests/postidxneg.rs`.

## Zero-operand symbol materializations keep their hoist (`PLIRON_ELABKEEP_SYM`, opt-in `=1`)

`src/egraph/mod.rs` + `src/egraph/elaborate.rs`: `ELABKEEP`'s `orig_block`
recording required a non-constant operand, so zero-operand instructions
were never remembered and `keep_out_of_loop` could not apply to them;
independently its operand-use rule breaks vacuously on an empty operand
list, and its def-placement rule is meaningless for them once the egraph
unions identical copies across sibling loops (the canonical copy can be
one inside a loop even when licm hoisted every copy). A
`symbol_value`/`func_addr`/`tls_value` the pipeline LICM hoisted out of a
loop was thus re-materialized at its in-loop uses — on aarch64 mach-o an
`adrp`+GOT-`ldr` per iteration per use arm (brotli
`EstimateBitCostsForLiterals`: the `kBrotliLog2Table` base twice per
iteration of both bit-cost scan loops, and twice per
`CompareAndPushToQueue` call; rust-compression exact counts,
`target/nm-report.md`). With the knob the instructions are recorded like
any other and both vacuous rules are skipped for them (no operands whose
live range sinking could protect; per-iteration cost is a memory load —
never cheaper than the spill reload a kept register pays under pressure).
Post-egraph the table base sits in both loops' preheaders, but the end-to-end
win is currently eaten by `PLIRON_REMAT` re-materializing the GOT load when
regalloc spills the loop-spanning vreg — see `target/nm-report.md`; the
knob stays opt-in until the regalloc side lands. Regression test:
`pliron-clif-opt/tests/elabkeep_sym.rs`. `PLIRON_ELABKEEP_DEBUG=1` traces
the keep walk.

Discrimination (session ed, `target/ed-report.md`): the uncapped keep
committed a register across every loop in the nest — eight levels in
inflate's `decompress`, including the 3000-instruction main loop — and the
hot paths spilled for it (`decompress` +51k, `serialize_str` +79k,
`utf8_valid_up_to` +43k exact). `=1` now discriminates: the walk vetoes
the keep entirely when any loop in the insert block's nest is bigger than
`PLIRON_ELABKEEP_SYMLIM` (default 256) incoming instructions, counted once
per egraph round before pure instructions leave the layout. It is
all-or-nothing because a partial escape measured worse than both extremes
(the def lands in a bigger loop's body: live across its hot paths AND
still re-materialized per outer iteration — `decompress` 529k vs 424k
baseline / 475k vacuous); a nest of small loops only bounds the pressure
by construction, and a value used inside a big loop is almost always
nested in one in these programs. `=2` is the vacuous pre-discrimination
behavior for comparison.

Second gate, `PLIRON_ELABKEEP_SYMU` (default 2): the keep also vetoes when
the incoming function uses the materialization's result in fewer than this
many distinct blocks. One use position sinks to at most one
re-materialization per iteration, so a single-use keep's upside is
marginal even before pressure — serde's escape scan indexes its table in
one place and its keep measured net-negative even in a small nest
(`serialize_str` +78k, both gates off vs on), while the brotli win indexes
in two scan arms per iteration. Measured end-to-end (exact counts,
aarch64-musl callgrind, SYMLIM=256 + SYMU=2 vs baseline): compression
−60.7k (estbc −60k captured in full, `decompress` exactly baseline), json
−0.6k noise (was +77k vacuous), html +0.02k noise (was +30k), regex noise.
Regression tests: the scan shape plus
`big_use_loop_vetoes_keep`/`padded_scan_control_keep_fires` in
`pliron-clif-opt/tests/elabkeep_sym.rs` (the veto test fails under `=2`).

## `PLIRON_AMODEMAT=1` (opt-in): keep a materialized `iadd`/`isub` out of the amode fold (2026-11-29)

`src/machinst/lower.rs` (`Lower::has_non_amode_use` exposes the
`value_non_amode_use` scan added for AMODESHARE), `src/isa/aarch64/lower/isle.rs`
(`amode_no_fold_imm`), `src/isa/aarch64/inst.isle` (the two `iadd`+iconst
amode-fold rules and the `isub` one): folding the constant of a base
`iadd x, K` into the access offset is only free when the sum is nothing
but addresses. When the sum materializes in a register anyway — a
non-amode use (compare, arithmetic, branch argument) forces it — the
fold saves no instruction and only lengthens `x`'s live range. In a
stepped-cursor loop that is exactly the recurrence-copy force:
`w = p + 1` is the recurrence step (live to the back edge regardless),
a rotated read `ldrb [p, #1]` keeps the pre-update cursor alive past
the step, and the allocator bridges the back edge with a per-iteration
`mov` (`compress_inner`'s byte loop, 59.5k executions per run,
`target/bc-report.md`). With the knob the fold is refused when (a) the
sum has a non-amode use and (b) the access's own offset already encodes
— when it does not, the fold is the only cheap path (a `p + 4096` base
accessed at `+3000` encodes only as the merged `+7096`) and blocking it
would materialize an offset add per access. The companion CLIF step is
`memrebase` (`pliron-clif-opt/src/rebase.rs`), which rewrites the
dominated accesses onto the step in the first place; neither half
changes codegen alone on the census loop (the CLIF rewrite is exactly
undone by the fold; the fold-block alone leaves the read on the
pre-update cursor), together they remove the copy: exact
aarch64-linux-musl counts for rust-compression −59,814 instructions
program-wide, `compress_inner` −59,498 of them. Regression tests:
`pliron-clif-opt/tests/memrebase.rs`.

## `PLIRON_PLACEFIX=0` (opt-out): machine-block placement covers every block exactly once (2026-11-29)

`src/machinst/placement.rs` (`place`): the trailer that appends the
empty (jump-only) blocks appended them wholesale — but an empty block
can itself be a chain head (a jump-only loop forwarder header, common
in loop-heavy code with critical-edge blocks), in which case it was
already placed inside its loop chain. The duplicate made the order one
entry longer per such block than vcode's `final_order`, the length
check in `vcode.rs` rejected the whole placement, and emission fell
back to raw lowering order: **for exactly the hot multi-loop functions
placement matters most for, it never ran at all**. regex
`Fsm::next_state` (237 machine blocks, 8 loops) had three duplicated
empty headers — scan-loop exit edges interposed in the hot body, a
taken branch into the scan body per iteration, and an unconditional
backward trampoline per varint-decoded transition. With the knob the
tail is built by membership (`!cold && !in_order`), the order is a
permutation, and the placement is adopted. Exact aarch64-linux-musl
taken control transfers in regex `next_state`: 914,561 → 466,389
(−49%, LLVM: 612,774); whole-program instructions 44.57M → 44.42M
(x0.966 of LLVM); native cycles x1.03 → x1.00 of LLVM.
`PLIRON_PLACE_DEBUG` now takes a mangled-name substring and prints the
frequency model, the chosen order, the loop table, and (from
`vcode.rs`) each block's emitted offset, so the placement model can be
mapped onto the disassembly.

## aarch64 lane-indexed `fmla`/`fmls` accepts `.2s` (2026-11-29)

`src/isa/aarch64/inst/emit.rs` (`Inst::VecFmlaElem`): the by-element
floating-point FMLA/FMLS encoding is architecturally valid for both
`Size32x2` (`.2s`) and `Size32x4` (`.4s`); llvm-mc accepts e.g.
`fmla v0.2s, v1.2s, v2.s[0]` as `0x0f821020`. The emitter previously
reached `unreachable` for the 64-bit vector arrangement, killing CubeCL
JIT compilation when SLP produced f32x2 lane ops. Regression test:
`pliron-clif-opt/tests/aarch64_f32x2_fmla_elem.rs`.

## Windows x64 `.xdata`: undo the clobber area between `SetFPReg` and `PushNonVol RBP` (2026-11-30)

`src/isa/unwind/winx64.rs` (`create_unwind_info_from_insts`, the
`UnwindInst::DefineNewFrame` arm): a frame-pointer-mode prolog
(`push rbp; mov rbp, rsp` — `extern "tail"` calls and
`preserve_frame_pointers` / `PLIRON_OMIT_FP=0`, i.e. every framed
function) puts RBP at the saved-FP slot, so the unwind codes must
restore RSP to that slot before `PushNonVol RBP` pops it. The emitted
sequence was `SetFPReg` (lands RSP on `FP - frame_offset*16`, the base
of the clobber area) immediately followed by `PushNonVol RBP` — RSP was
`clobber_size` bytes short, `RtlVirtualUnwind` read a clobber slot as
the saved RBP, and the frame walk derailed into garbage return PCs
(observed: `tests/rusttailcc` under `PLIRON_SEH=1` resumed at a call's
return PC and looped on its `ud2`). Now a `StackAlloc` of
`frame_offset*16` is emitted between the two (file order), when the
clobber span is nonzero. Latent upstream: wasmtime never builds framed
winx64 functions, so no upstream function exercises the path.
Regression: `optin:rusttailcc` gate job (`PLIRON_SEH=1`).

## aarch64 128-bit atomics (2026-12-03)

`src/isa/aarch64/{inst.isle,lower.isle}`, `src/isa/aarch64/inst/{args.rs,emit.rs,emit_tests.rs,mod.rs}`,
and `src/isa/aarch64/lower/isle.rs`: port wasmtime PR #14475 ("cranelift:
Add 128-bit atomics support for AArch64", merge commit
`89b18a7b3fab8e8d2826a1ef8bdb7bb867a7fc09`) plus the small post-PR
operand-constraint fix now in upstream main.

`atomic_load.i128` lowers to an acquire exclusive-pair loop that stores the
same value back (`ldaxp`/`stxp`) so the load participates in the modification
order; `atomic_store.i128` to a `ldxp`/`stlxp` retry loop; every i128 RMW to a
fixed-register `ldaxp`/op/`stlxp` loop; i128 CAS to the analogous baseline loop,
with the upstream LSE `caspal` fast path under `use_lse`. This also restores
the prerequisite upstream `AtomicCAS128`/`AtomicCAS128Args`/`casp` encoding
infrastructure missing from the vendored base. Trap metadata is attached at
each memory access inside the retry loops, as in the upstream patches.

Unlike the original PR head, `LoadAcquire128`'s two result registers and its
store-status scratch are early defs. Ordinary defs let regalloc reuse the
address register; contention then makes a failed `stxp` write status 1 into
that register and retries the load at address 1 (observed end-to-end as a
bus error in the contended test). Current upstream main contains the same
correction. Regression: `test.sh --only=atomic128` covers both limbs,
load/store/CAS/RMW variants, and 4-thread contended `fetch_add`; the old
pliron handwritten aarch64 atomic-stub diversion in `pliron-clif-lower` is
removed so this test exercises native Cranelift lowering.
## aarch64 zero-store fold (`PLIRON_XZRFOLD`, default on since 2026-12-03, `=0` off)

`src/machinst/mod.rs` (trait hooks), `src/isa/aarch64/inst/mod.rs` (aarch64
implementations), `src/machinst/vcode.rs` (the scan and emission integration):
stores of a materialized zero fold to the architectural zero register and the
materialization dies — `orr xN, xzr, xzr; str xN, [sp, #off]` becomes a single
`str xzr, [sp, #off]`, with adjacent pairs fusing to `stp xzr, xzr` through the
existing EDITPAIR path. Targets the threaded-zero spill storms zfresh leaves in
edge blocks (measured: syn -2,288 B, regex-syntax -752 B machine code, strictly
fewer dynamic instructions).

`xzr_fold_scan` in vcode.rs runs in `emit` after `post_alloc`, in the
`reload_cse` walk shape. First pass: backward preg liveness (per-block
upward-exposed-use / written-anywhere sets, fixpoint iteration). Second pass:
track each preg whose in-block def is a zero materialization
(`pliron_zero_def` — `orr xN,xzr,xzr` or `movz xN,#0`); if every read of the
preg before its next write is a foldable store — an edit move to a spill slot,
or the data operand of a plain integer store (`pliron_int_store_data`, never
atomic/writeback/FP forms) — the store is rewritten to source the zero
register and the def emits nothing. A chain with no reads at all is a dead
materialization and dies the same way. Chains still open at block end fold
only when the preg is not live-out: the preg physically holds zero there, and
the dataflow's pass-through propagation makes any downstream observation an
upward-exposed read somewhere — the precise soundness condition, since an
identity-homed blockparam continuation emits no edit and is otherwise
invisible. Edit rewrites go into a cloned `regalloc2::Output` (the
`edit_vregs` side table stays parallel); stream-store data operands rewrite
inside emission's `apply_allocs` closure keyed by operand ordinal, so operand
metadata is untouched; dead defs ride the existing `squashed` skip path so the
inst-level peepholes never match them as producers. Uses scan before clobbers
in both passes: a call's clobber would otherwise finalize a chain before the
call's own fixed-use argument (the zero being passed) poisons it — the original
miscompile. Debug value labels deliberately do not gate the fold: codegen must
be `-g`-invariant (the debuginfo stanza checks it) and the vreg-to-location
mapping is untouched. aarch64-only: x64 has no architectural zero register and
`mov [mem], imm32` is larger than `xor`+store.

## aarch64 `br_table` default target rides the final table entry (wasmtime#14826 / GHSA-mghf-wjfp-p5xm backport, 2026-12-03)

`src/isa/aarch64/inst/emit.rs` (`JTSequence`), `inst.isle`,
`inst/mod.rs`, `lower/isle.rs`, and `src/inst_predicates.rs`: upstream
wasmtime PR #14826 adapted
to the local checked/unchecked and deferred-table forms. A checked
`JTSequence` no longer emits `b.hs default`. That conditional branch has
only +/-1MiB of range, while the inline table is part of the same atomic
macro-instruction and can exceed that range, leaving no island inside it
where a veneer can be materialized; release patching then truncated the
displacement and jumped to a wrong target. The emitter now materializes
`targets.len()`, uses the flags from the existing unsigned bounds
comparison to `csel` the index to that final slot when out of bounds,
and appends the default label as the final entry of both the stock
inline table and the deferred narrow table. This reproduces upstream's
semantics while preserving patch 92's unchecked dead-default form: an
unchecked table has UB out of range, emits no compare/clamp, and does
not grow the extra entry. Because it emits no clamp, its non-direct form
must still copy `ridx` into `rtmp2`; that copy is a deliberate divergence
from upstream, where the unconditional clamp always writes `rtmp2`.
`PLIRON_JT_DIRECT` consequently applies only
to unchecked tables. `targets_jt_space` reserves the extra entry. Because the default edge is
now indirect, `visit_block_succs` marks it as a table target; when BTI is
enabled the default block therefore receives the same `bti j` block start
as every ordinary table target. Regression for that interaction:
`pliron-clif-opt/tests/jt_bti.rs`.

Also from the upstream review: aarch64 `LabelUse::patch` range checks
are unconditional `assert!`s rather than `debug_assert!`s, so any
remaining out-of-range label patch is a compile-time failure instead of
silent wrong code in release builds.

Regression: `pliron-clif-opt/tests/jt_huge_default.rs` forces the
inline form and compiles/executes a repeated-target `br_table` whose
inline entries exceed 1MiB; it asserts the absence of the old `b.hs`
and checks in-range plus unsigned-out-of-range indices.
`pliron-clif-opt/tests/jt_unchecked_inline.rs` covers the separate
unchecked inline fallback and asserts the adjacent copy into the table-load
index register. The existing
`jt_narrow*`/`jt_pretest` machine-code tests cover the deferred form and
were updated for the final default slot. x64 already used the
clamped-index/final-default-entry shape with 32-bit rip-relative table
entries and is not in this bug class.

70. Egraph elaboration: keep the pre-0.137 lossy loop stack
    (`PLIRON_ELABPOP`, default on at the 0.137.3 boundary, `=0` restores
    upstream 0.137 semantics; `src/egraph/elaborate.rs`,
    `Elaborator::start_block`, the `Pop` handler and the hoist-level
    computation). Upstream 0.137 keeps each loop's `LoopStackEntry` for
    the header's whole domtree subtree (`Pop { loop_depth }` truncation)
    and bounds hoisting by `active_loop_depth` with a dominance-based
    hoist-level test, so scan-loop invariants the input function or the
    egraph's rewrites produced in the body are hoisted to the preheader.
    For a pipeline that runs its own licm before the egraph this is a
    strict regression, not an improvement: the hoisted values live across
    the whole loop and evict the scan loop's own working set, which then
    pays a spill reload plus a re-materialization chain per iteration.
    Exact instructions at the boundary (macOS, interleaved; callgrind
    per-function on aarch64-linux-musl): regex `follow_epsilons` +14%
    self (+1.98M of the +2.87M total), `next_state` +14%, rust-json
    `visit_map` +15%, all recovered by the restoration; pulldown-cmark
    x1.0125 upstream -> x0.9970; blake3-scalar neutral; blind-sig +0.4%
    inverse (small, accepted). LLVM's own instruction counts in the same
    loops match 0.137 upstream, i.e. the lossy shape was a competitive
    advantage of this pipeline, and LLVM pays the same pressure inversion
    upstream now imposes. Full evidence:
    `target/rebase-clif2-attribution-report.md`. The restoration is the
    exact pre-0.137 upstream semantics (lazy pop on block entry, no
    subtree truncation, membership hoist-level test over the full stack,
    length-based fallback and no-hoist condition); it only ever hoists
    less than upstream, so it cannot miscompile, and the pre-rebase
    `elabkeep`/`elabkeep_sym` oracles pin it unchanged.

71. x64 zero-extend to 64-bit (`src/isa/x64/inst.isle`,
    `src/isa/x64/inst/mod.rs`): emit `movzbl`/`movzwl` instead of
    `movzbq`/`movzwq` for `ExtMode::BQ` and `ExtMode::WQ` (matching the
    existing `ExtMode::LQ -> movl`), dropping the redundant `REX.W` prefix
    byte (Intel SDM 3.4.1.1: 32-bit GPR writes zero-extend to 64 bits).

72. x64 spill slots placed near RSP (`PLIRON_X64_SPILLFIRST`, default on,
    `=0` restores; `src/machinst/abi.rs`, `src/isa/x64/{abi.rs,inst/{args,emit,external}.rs}`,
    plus `StackAMode::SpillSlot` and `FrameLayout::{stackslots_offset,spills_first}`
    fields on the other ISAs): when `spillslot_bytes > 0 && spillslot_bytes <= 128`
    and `stackslots_size > 128`, place spill slots before sized stack slots
    in the fixed frame so every spill reload/store uses a 1-byte `disp8`
    offset instead of a 4-byte `disp32` without pushing small stackslots out
    of `disp8`.

73. x64 frameless callee-save `push`/`pop` (`PLIRON_X64_PUSHPOP`, default on,
    `=0` restores; `src/isa/unwind.rs`, `src/isa/unwind/{systemv,winx64,winarm64}.rs`,
    `src/isa/x64/abi.rs`): in frameless functions (`setup_area_size == 0`),
    save/restore GPR callee-saved registers with `pushq`/`popq` (1-2 bytes
    each) instead of `sub rsp` + `mov [rsp+disp], reg` / `mov reg, [rsp+disp]`
    + `add rsp` (5-8 bytes each), eliminating `sub`/`add rsp` entirely when
    `rest_size == 0` and dropping the redundant 16-byte pre-round of
    `clobber_size` before the overall alignment pad. New
    `UnwindInst::PushReg { reg }` emits DWARF `CfaOffset`+`Offset` in
    `systemv.rs` and `UWOP_PUSH_NONVOL` in `winx64.rs`. Measured on x86-64:
    `kernels` -5.2%, `regex-syntax` -4.2%, `syn` -5.9%.

74. x64 fixed-point `rel8` short-branch relaxation (`PLIRON_X64_SHORTJMP`,
    default on, `=0` restores; `src/machinst/{mod,buffer,vcode}.rs`,
    `src/isa/x64/inst/{mod,emit}.rs`): new `ShortBranchKind::{X64Jmp, X64Jcc}`
    and `LabelUse::{JmpRel32Short, JccRel32Short, JmpRel8}` with unconditional
    `assert!((-128..=127).contains(&disp))`. `MachBuffer::relax_short_branches()`
    runs at the start of `finish()` (when no fixups are patched and no
    inline constants are pending), shrinking in-range `E9 rel32` to `EB rel8`
    (-3 B) and `0F 8x rel32` to `7x rel8` (-4 B), resizing any recorded
    `PLIRON_LOOPALIGN` pure-NOP pads (`align_pads`) in lockstep with Intel SDM
    multi-byte NOPs to preserve loop-header alignment, monotonically
    un-relaxing any branch pushed outside `[-128, 127]` by a grown pad, and
    shifting `pending_fixup_records`, `label_offsets`, `deferred_jts`,
    `traps`, `relocs`, `call_sites`, `patchable_call_sites`, `debug_tags`,
    `user_stack_maps`, `unwind_info`, and `srclocs`. Measured on x86-64:
    `kernels` -4.4%, `regex-syntax` -3.2%, `syn` -4.2%.

75. `DataFlowGraph::clone_inst` deep-clones jump and exception tables
    (`src/ir/dfg.rs`): `InstructionData::deep_clone` only cloned inline
    `ValueList` operands, leaving `BranchTable`'s `JumpTable` handle and
    `TryCall`/`TryCallIndirect`'s `ExceptionTable` handle aliased between the
    original and cloned instructions. Mutating block arguments on one copy
    (e.g. `apply_param_drops` after `taildup`) double-edited the shared
    `BlockCall` `ValueList`, causing OOB panics (`ravif` in `image`) and
    miscompiled EH edges (`hashbrown` `RawTable::clone_from` under
    `PLIRON_SEH=1`). `clone_inst` now pushes deep-cloned `JumpTableData` /
    `ExceptionTableData` entries. Regression: `dfg::tests::cloning_tables`.

76. x64 density alignment and memory-operand CISC folds (2026-12-11):
    `x64/inst/mod.rs` lowers the preferred function alignment from 32 to
    16 bytes (`PLIRON_FNALIGN` still overrides it); 32-byte entry alignment
    was unconditional padding even in functions without a wide aligned loop.
    `machinst/vcode.rs` now raises `buffer.min_alignment` for every
    `PLIRON_LOOPALIGN` greater than 16 (previously only greater than 32),
    so functions that actually emit a 32-byte aligned loop still request a
    32-byte symbol while ordinary functions stay 16-byte aligned like LLVM.
    In `x64/lower.isle` the load+ALU+store RMW folds use
    `sinkable_load_exact` and cover i8/i16 as well as i32/i64 for
    add/sub/and/or/xor; in `x64/inst.isle` a masked single-use load in a
    nonzero test folds to `test r/m, imm` through the new `x64_test_mem`
    helper. Single-use zero-extending `uload8/16/32` values in equality
    comparisons fold to exact-width `cmp r/m, imm` or, when the other
    operand is independently proven zero-extended to the same width,
    `cmp r/m, reg`; ordered comparisons are not narrowed. Constants cover
    the full unsigned memory width (`u8`/`u16`/`u32`); high immediates use
    raw-width compare encodings while small positive constants keep the
    shorter sign-extended forms. Masked nonzero tests of those loads
    similarly fold to exact-width `test r/m, imm`; mask bits above the
    zero-extended load width are irrelevant. Exact-width i8/i16 masked
    loads use the same raw-width immediate forms, avoiding the signed
    narrow immediate extractors for values such as 255/65535. Regression:
    `pliron-clif-opt/tests/x64_cisc_memop.rs`.

77. x64 spills-first frames without the 128-byte spill-area cap
    (2026-12-11): `machinst/abi.rs` now places the spill area before
    explicit stackslots whenever the target's `spills_first` hook is on,
    there is at least one spill byte, and there is at least one explicit
    stackslot byte. The old additional `spillslot_bytes <= 128 &&
    stackslots_size > 128` condition inverted the worst high-pressure
    frames: beyond sixteen spill words every spill moved above the locals
    and into disp32 `%rsp` addressing. `stackslots_offset` remains rounded
    up from the full spill area by the target stack-alignment mask, so
    explicit-slot alignment and the existing x64 return-value `spill_base`
    adjustment are unchanged. The matching regalloc2 hook implementation in
    `machinst/vcode.rs` reports `spillslots_prefer_low` from
    `I::ABIMachineSpec::spills_first()`; x64 is the only current true
    implementation, so AArch64 keeps high/fp-oriented spill pairing.
    Regression: `pliron-clif-opt/tests/x64_spill_layout.rs`.

78. x64 post-register-allocation spill-reload folding (2026-12-11):
    `machinst/vcode.rs` recognizes a regalloc reload edit (`stack ->
    register`) immediately feeding one x64 instruction and, when the
    reloaded physical register is provably not read before it is overwritten
    (with exact CFG physical live-outs computed from post-RA operands and
    edit moves), rewrites that instruction's register operand to the spill
    slot and removes the reload. Intervening edits that touch the register
    or rewrite the slot reject the candidate; rematerialized reloads are not
    treated as memory reloads. The dataflow worklist is event-capped (falling
    back to the overwrite-only proof), and TAILDUP-spliced multi-block streams
    use only that local proof rather than the wrong block's live-out set. The
    backend hook is the small
    `MachInst::fold_reload_operand` addition in `machinst/mod.rs`; x64's
    implementation is `x64/inst/reloadfold.rs`. It covers exact-width GPR
    ALU/logical forms, `cmp`, `test`, integer multiply forms, and cmov;
    low-width reads are safe because GPR spill slots are 64-bit little-endian
    stores and only the width encoded by the instruction is read. Symmetric
    `cmp`/`test` register operands are commuted when that exposes the
    memory-capable operand. The x64 `lea` used for plain integer addition is
    rewritten to the corresponding memory-operand `add` only in the exact
    base+index/no-displacement case where the non-tied addend is spilled and
    the other addend is already the destination register (the same condition
    under which x64 emission already encodes that `lea` as `add`). The hook
    mutates nothing when it returns false. XMM/vector folding is not yet
    enabled because legacy SSE memory forms have stronger alignment rules.
    `PLIRON_X64_RELOADFOLD=0` disables the transform. Regression:
    `pliron-clif-opt/tests/x64_reload_fold.rs`.
    Measured on big-vps with release backend builds keyed by
    `PLIRON_X64_RELOADFOLD=0/1` (static `llvm-objdump` counts; runtime
    stdout sha256 identical in each pair): appbench folded rsp ALU/cmp
    operands 113 -> 1059, rsp `mov` loads 68710 -> 67712, instructions
    819588 -> 818581, `.text` 3562455 -> 3559527 bytes; spillbench 4 ->
    144, 12905 -> 12750, 181403 -> 181243, 769955 -> 769539 bytes. In
    `regex_automata::PikeVM::search_imp`: 0 -> 45 folded operands, 955 ->
    910 rsp `mov` loads, 4273 -> 4218 instructions. In
    `miniz_oxide::compress_inner`: 0 -> 6, 160 -> 154, 1833 -> 1828. In
    the `syn` rlib: 91 -> 213, 25020 -> 24894, 264559 -> 264439,
    1156834 -> 1156438 bytes. In the `toml_edit` rlib: 1 -> 179,
    11123 -> 10941, 104082 -> 103900, 476337 -> 475720 bytes.

79. x64 two-address copy folding and commutative operand selection
    (`PLIRON_X64_TWOADDR`, default on, `=0` restores;
    `src/isa/x64/inst/twoaddr.rs`, `src/isa/x64/lower.isle`,
    `src/isa/x64/lower/isle.rs`,
    `src/machinst/{mod,vcode}.rs`): after register allocation, a
    register-to-register `Edit::Move` immediately feeding a tied
    two-address integer `add`/`sub $imm`/`shl $1` is folded into a
    three-address `lea` at the arithmetic instruction's own emit site.
    The fold is dataflow-checked against the tied operand and refuses a
    second register source aliasing the tied destination. A bounded
    forward scan in the same block tracks individual CF/ZF/SF/OF/PF bits:
    it crosses only classified flag-neutral instructions or partial/full
    flag writers until every bit produced by the candidate is overwritten,
    and stops at any possible reader, unknown instruction, non-register
    edit, or scan bound; returns and unconditional branches end the
    implicit chain. `lea` writes no flags, so no fold is made without
    that proof. Before register allocation, commutative scalar
    `band`/`bor`/`bxor` and 32/64-bit `imul` reverse their operands when
    the lhs is multi-use, the rhs dies at the operation, and the rhs is
    not more profitably an immediate or sunk memory operand, letting the
    tied destination overwrite the dying input instead of copying the
    live one. On x86_64 Linux the bit-exact benchmark comparison
    (`PLIRON_X64_TWOADDR=0` vs `=1`) is: appbench whole binary
    reg-reg movs 80982 -> 80721 (-261), instructions 819616 -> 819344
    (-272), .text 3562503 -> 3561911 bytes (-592); spillbench whole
    binary reg-reg movs 16725 -> 16639 (-86), instructions 181415 ->
    181349 (-66), .text 770051 -> 769827 bytes (-224). Runtime checksums
    are identical. In the named compilation units, `syn` reg-reg movs
    31934 -> 31933 (instructions -3, .text unchanged), `toml_edit`
    12242 -> 12223 (instructions -14, .text -44), while `compress_inner`
    (167 movs, 1833 instructions) and `search_imp` (329 movs, 4273
    instructions) are unchanged by this first fold set. Regression:
    `pliron-clif-opt/tests/x64_twoaddr_lea.rs`.

80. x86-64 rematerialization, zero materialization, shrink-wrapping and
    FASTCC tail-call write-set hooks (`src/context.rs`,
    `src/isa/x64/{inst.isle,inst/mod.rs,inst/emit.rs,lower/isle.rs}`): x64
    now implements `MachInst::rematerialize`/`rematerialize_cheap` for
    immediates, zero-input frame/RIP-relative `lea` forms, internal labels
    and external-symbol addresses; `gen_zero` with flag-preserving
    `movl $0`; `pliron_frame_free`; and `pliron_tail_clobbers` for direct
    user tail calls. Integer and xmm zero lowering uses write-only
    `GprZeros`/`XmmZeros` pseudos so the original compact xor encoding has
    the exact single-def operand shape regalloc requires. Reloads of integer
    zero are re-emitted as `movl $0`, never flag-writing `xor`; xmm zero
    rematerialization reuses `pxor`, which is flag-neutral. PIC
    `LoadExtName` byte offsets are applied with a directly encoded `lea`
    rather than `add` so every rematerializable symbol form preserves
    EFLAGS. `rematerialize_cheap` deliberately excludes symbol loads: they
    remain legal reload rematerializations but are not treated as free by
    spill-weight pricing. The frame-free scan is conservative for calls,
    traps, TLS, atomics, implicit-stack instructions, fixed RSP/RBP uses
    and emission-time frame offsets, while ordinary virtual-register use is
    left to the allocation scan in vcode. `shrink_split` now runs on x64 as
    well as AArch64. Regression: `pliron-clif-opt/tests/x64_remat.rs`
    covers loop rematerialization of constants/symbol addresses/frame-slot
    addresses, integer/vector zero rematerialization, insertion of flag-safe
    zero between `cmp` and `cmov`, and an early-return path without
    callee-save pushes.

81. `src/isa/x64/inst/external.rs` + `src/machinst/vcode.rs`
    (`PLIRON_X64_ANYMEM`, default on, `=0` restores the
    pre-fold allocation constraints): read-only GPR r/m operands of
    an exact whitelist of integer ALU (`add/adc/and/or/sbb/sub/xor`), `cmp`,
    `test`, `cmov*`, and signed-multiply forms are presented to regalloc2 as
    early-use `OperandConstraint::Any` operands. The whitelist is exact
    because operand shape is not enough: `bt` shares `test`'s shape but its
    memory form has bit-string rather than modulo-register semantics. The
    generated assembler visitor announces the exact instruction name through
    the new `start_instruction` hook (see the assembler vendored patches).
    During post-allocation application, an early-use `Any` operand receiving
    `Allocation::stack(slot)` is not written back as a spillslot pseudo-reg.
    Instead `vcode` publishes the byte offset for that one synchronous
    operand application, and the x64 `read_gpr_mem` visitor rewrites the
    enclosing `GprMem::Gpr` directly to the standard keyed
    `[rsp + spill-offset]` amode. No register allocation entry is consumed
    for the amode's fixed RSP base; physical-register allocation results are
    unchanged. GPR spill slots are little-endian word stores, so the low
    8/16/32/64-bit reads used by the whitelisted forms are exact. Read-write
    and write-only `GprMem` operands are unaffected, as are non-whitelisted
    instructions (`mov`, `lea`, `xchg`, shifts, division, `bt`, control
    flow, and vector conversion/insert forms).
    Measured incrementally on big-vps with release backend builds keyed
    by `PLIRON_X64_ANYMEM=0/1` (the baseline already had the post-RA
    reload-folder enabled): appbench folded rsp ALU/cmp
    operands 1066 -> 4047, rsp `mov` loads 66251 -> 64352, rsp `mov`
    stores 59279 -> 59532, all rsp references 142798 -> 144135,
    instructions 814257 -> 811211, `.text` 3482631 -> 3474807 bytes;
    spillbench 154 -> 553, 12304 -> 12038, 9128 -> 9134, 23893 ->
    24033, 180378 -> 180085, 754563 -> 753715 bytes. Runtime stdout
    sha256 is bit-identical in both pairs. In appbench `compress_inner`:
    8 -> 25 folded operands, 135 -> 130 rsp `mov` loads, 88 -> 91 rsp
    `mov` stores, 1789 -> 1754 instructions; appbench PikeVM
    `search_imp`: 68 -> 134, 903 -> 889, 550 -> 553, 7189 -> 7131. In
    spillbench `compress_inner`: 8 -> 24, 138 -> 131, 91 -> 93, 1809 ->
    1788; spillbench `search_imp`: 46 -> 48, 524 -> 534, 390 -> 378,
    3810 -> 3812. In the `syn` rlib: 204 -> 1178 folded operands,
    24422 -> 23937 rsp `mov` loads, 20442 -> 20587 rsp `mov` stores,
    263226 -> 262485 instructions, 1137246 -> 1135364 bytes. In
    `toml_edit`: 143 -> 416, 10990 -> 10789, 10982 -> 11015, 103754 ->
    103351, 470211 -> 469277 bytes. In `miniz_oxide`: 41 -> 202, 1106 ->
    985, 1022 -> 1013, 16395 -> 16197, 74854 -> 74166 bytes. Total rsp
    references can rise even while reload `mov`s fall: each folded use is
    still a memory reference, and a multi-use spilled value may now be
    read independently at each use instead of reusing one reload. Exact
    hardware counts on the spillbench checksum binary nevertheless move
    in the intended direction (median of three `perf_event_open` runs):
    retired instructions 1262500367 -> 1241894177 (-1.63%) and L1D read
    accesses 291688921 -> 289920653 (-0.60%). An experimental regalloc2
    change that let all-`Any` bundles scan and evict for registers before
    spilling was measured and not retained: versus plain ANYMEM it changed
    folded operands by only -22/-7 in appbench/spillbench, moved whole-file
    instructions by -71/+17, and changed exact dynamic retired instructions
    and L1D reads by well under 0.1%, while adding allocator complexity and
    extra scan work. Regression: `pliron-clif-opt/tests/x64_anymem.rs`.

    `PLIRON_X64_ANYMEM_XMM` (default on, `=0` restores the integer-only
    whitelist) extends the same exact-whitelist mechanism and the post-RA
    reload folder to scalar FP/SSE and VEX AVX/AVX2 `XmmMem` operands. Scalar
    legacy `ss`/`sd` forms are included because their dword/qword memory
    operands never require 16-byte alignment; packed folding is restricted to
    VEX xmm/ymm forms because VEX memory operands are unaligned-load capable.
    Legacy SSE 128-bit packed forms remain excluded: their memory operands
    require 16-byte alignment, while frameless/leaf x64 spill slots can sit at
    an 8-byte-aligned RSP depending on pushes, outgoing arguments, and frame
    layout. x64 float spill slots are little-endian lane order and at least
    xmm width (wider in per-function wide-vector frames), so scalar low
    32/64-bit reads and VEX xmm/ymm reads are exact. The extension also adds
    exact read-only GPR forms for `movz*`/`movs*`/`movslq`, bit scans and
    counts, BMI/BMI2 `mulx`/`andn`/`bzhi`/`shlx`/`shrx`/`sarx`/BLS/RORX forms,
    integer-to-float conversions, and GPR-to-XMM transfers. x86 Rosetta
    regression coverage in `pliron-clif-opt/tests/x64_anymem.rs` includes
    high-pressure scalar f32/f64, AVX scalar, AVX xmm, AVX2 ymm, bit-exact
    scalar execution, and `movz*` spill-operand tests. x86-64 release
    verification passes `x64_anymem` 14/14, `pliron-clif-opt --lib` 237/237,
    `rafuzz.py quick --jobs 2`, tiny-skia 218/218 under both gate settings,
    and the full release `test.sh`. The keyed-backend A/B keeps integer
    ANYMEM enabled in both sides and changes only `PLIRON_X64_ANYMEM_XMM`.
    Static `llvm-objdump` counts, off -> on: appbench folded XMM operands 0 ->
    550 (456 scalar, 94 packed), GPR folded operands 4535 -> 4824,
    total folded operands 4535 -> 5374, instructions 815591 -> 815160,
    `.text` 3494679 -> 3493671 bytes, XMM-class spill-move loads 8810 ->
    8525, `movss`/`movsd`/`movups` spill loads 1659 -> 1659; appbench stdout
    is bit-identical. In the tiny-skia rlib: folded XMM operands 0 -> 170
    (all scalar in this build), GPR folded operands 427 -> 521,
    total folded operands 427 -> 691, instructions 98577 -> 98335, `.text`
    473764 -> 472888 bytes, XMM-class spill-move loads 3519 -> 3420,
    `movss`/`movsd`/`movups` spill loads 1467 -> 1467. tiny-skia-path, whose
    geometry code is particularly scalar-FP pressure-heavy, folds 0 -> 333
    XMM operands, drops instructions 23578 -> 23394, XMM-class spill-move
    loads 1155 -> 975, and `.text` 115384 -> 114687 bytes. The tiny-skia
    fill example's output PNG is byte-identical across the gate
    (`2c0c194bb08b39f08e8a0477b6ec4c86bcb0b5489bdebc638584248944c80888`).
    The unchanged `movss`/`movsd`/`movups` subset is not evidence of no
    reload elimination here: register-allocation spill moves for float-class
    values are emitted as whole-class vector moves (predominantly `movdqu`
    in these binaries), whose loads do fall as shown above.

82. x64 per-function wide-vector moves and AVX2 byte masks
    (`src/lib.rs`, `src/isa/x64/inst/mod.rs`, `src/isa/x64/lower.isle`):
    `WIDE_VECTOR_BITS` remains the process ceiling, but compilation can
    install a thread-local width matching the widest vector value in the
    function being compiled. Register-allocation moves, spills, reloads,
    and spill-slot sizing therefore use ymm width only inside functions
    that actually carry 256-bit CLIF values; baseline SSE2 callers in a
    crate containing `#[target_feature(enable = "avx2")]` functions keep
    xmm moves. Adds I8X32 `x86_pshufb` lowering through AVX2 `vpshufb`
    and 256-bit `vhigh_bits` rules for i8x32/i32x8/i64x4/i16x16
    (`vpmovmskb`/`vmovmskps`/`vmovmskpd`, with the i16 duplicate-bit
    compression). `pliron-clif-lower` installs the width/vector-return
    facts around `Context::compile`.

81. x64 AVX ymm transition hygiene (`src/machinst/abi.rs`,
    `src/isa/x64/{abi.rs,inst/emit.rs,inst/mod.rs,lower/isle.rs}`): functions
    compiled with the per-function wide-vector ceiling emit `vzeroupper`
    at the start of the epilogue, before any SSE callee-saved XMM restores,
    except when the function returns a wide vector in a register (clearing
    there would zero the result's upper half). Normal direct/indirect calls
    and tail calls in such functions also emit `vzeroupper` before transfer,
    conservatively protecting unknown baseline callees. `CallInfo` and x64
    `ReturnCallInfo` record whether the call signature carries a wide vector
    argument in a register; cleanup is suppressed there because it would
    clobber the argument itself. On Windows, wide-vector functions treat
    XMM6-15 as call-clobbered because the ABI preserves only their low 128
    bits. The encoding itself is the custom zero-operand assembler form
    documented in the assembler patch files.

82. x64 AVX2 immediate 256-bit permutes (`src/isa/x64/lower.isle`):
    lower the narrow `x86_vpalignr`, `x86_vperm2i128`, `x86_vpermq_imm`,
    and `x86_vpshufd_imm` CLIF ops to their generated ymm assembler forms.
    `pliron-clif-lower` recognizes constant lane-aligned byte shuffle masks
    as one of these machine permutes where possible and otherwise falls
    back to a memory/shuffle correctness floor, so unrecognized masks do
    not force incorrect splitting or scalarization. Also complete the
    256-bit fcmp condition matrix by composing OrderedNotEqual and
    UnorderedOrEqual from the AVX comparison predicates. `x86_cvtt2dq`
    also has an AVX2 F32X8->I32X8 rule using `vcvttps2dq ymm`, letting
    tiny-skia/highp keep its truncating float-to-int conversions native.

83. x64 wide extractlane-to-memory correctness (`src/isa/x64/lower.isle`):
    the store-of-extractlane `pextr{b,w,d,q}` memory fusion is constrained to
    lanes in the low 128-bit vector chunk. The fusion passes the lane
    immediate directly to `pextr*`, whose lane field is only wide enough for
    one xmm register; on a 256-bit vector the high bits are ignored by
    hardware, so extracting lanes in the upper 128-bit half silently repeated
    the low half. High-half lanes now fall through to the explicit
    `vextractf128`/`vextractf32x4` wide extractlane lowering, which adjusts
    both chunk and lane, while low-half lanes keep the single-store fusion.
    Regression: `pliron-clif-opt/tests/x64_cisc_memop.rs` (fails without
    this rule).

84. x64 power-of-two index scaling (`src/isa/x64/{inst.isle,lower.isle,lower/isle.rs}`,
    `PLIRON_X64_IMULAMODE` and `PLIRON_X64_IMULSHL`, both default on with
    `=0` kill switches): a power-of-two `imul` used as an index folds into
    the scaled-index byte of `base + index*2/4/8` addressing modes, as does
    its strength-reduced `index + index` spelling for scale two. Standalone
    i32/i64 power-of-two multiplies lower to the equivalent one-cycle shift
    instead of a three-cycle immediate `imul`. These shapes occur on rustc's
    usize table-indexing paths (regex lazy-DFA transitions and compressor
    hash/match tables), where the multiply otherwise sits on the load's
    critical path once per byte or probe. In the x86-64 appbench
    `regex_search` binary this removes all 211 static immediate `imul $4`
    forms, shrinks `.text` by 1,712 bytes, and reduces retired instructions
    by 2.2% (the largest measured dynamic improvement; most other workloads
    are instruction-count neutral). Regression:
    `pliron-clif-opt/tests/x64_runtime_perf.rs`.

85. x64 AVX signed integer-vector conversion (`src/isa/x64/lower.isle`):
    lower `fcvt_from_sint` on I32X8 directly to `vcvtdq2ps ymm`, matching the
    existing I32X4 packed conversion one width up. Without the rule, AVX2
    stdarch integer-to-float vector casts scalarize into eight lane extracts,
    scalar conversions, and inserts. Regression:
    `pliron-clif-opt/tests/widevec_lower.rs` (`cvt_s32_256`).

86. x64 compact checked signed multiplication (`src/isa/x64/{inst.isle,lower.isle,lower/isle.rs}`,
    `PLIRON_X64_SMUL_IMM`, default on with `=0` restoring the stock
    widening form): i16/i32/i64 `smul_overflow` now uses the two-operand
    `imul r, r/m` form for register/memory multipliers and the
    three-operand `imul r, r/m, imm` form for representable signed
    constants. Both forms write the same low product and set OF/CF on
    exactly the same signed-overflow condition as the one-operand widening
    `imul`, while avoiding its fixed RAX/RDX register constraints and dead
    high-half definition. Constants not representable as the width's signed
    immediate encoding (for i64, not sign-extensible from 32 bits) remain
    in the read-only r/m operand. i8 still uses one-operand `imulb`, and
    `umul_overflow` is unchanged because the compact forms' flags test
    signed rather than unsigned overflow. Materialized overflow booleans
    use `seto` as before, while a folded `brif` on the overflow result uses
    the multiplication's flags directly with no redundant `seto`/`test`.
    Regression: `pliron-clif-opt/tests/x64_checked_mul.rs` covers the
    immediate-width selection, register and memory forms, folded branches,
    i8 fallback, and runtime boundary overflow behavior.
    Measured on big-vps in the eight-workload appbench workspace with the
    companion imm8 encoding fix present in both sides: aggregate rlib
    `.text` 4,485,618 -> 4,485,074 bytes (-544), linked binary `.text`
    3,419,447 -> 3,419,143 bytes (-304), winnow rlib `.text` -92,
    toml_edit -264, tiny-skia -70. `winnow::try_from_dec_int::<i64>`
    shrinks 456 -> 418 bytes; stock LLVM's corresponding function is 330
    bytes. All eight workloads produced bit-identical off/on checksums.

87. x64 `lea`-to-`add` shrink immediate encoding (`src/isa/x64/inst/emit.rs`):
    when emission intentionally shrinks a destructive `lea disp(base), base`
    into `add base, disp`, choose the sign-extended imm8 encoding whenever the
    displacement fits, as the ordinary integer add lowering already does. The
    prior emission always used the imm32 form, costing four bytes per `addq
    $1`-style loop pointer increment in indexed-parser code. The instruction
    selection and semantics are unchanged; only the encoding width changes.
    In the same appbench workspace this reduced linked binary `.text` from
    3,438,039 to 3,419,447 bytes with checked-multiply compacting disabled
    (-18,592), and from 3,437,815 to 3,419,143 bytes with it enabled
    (-18,672). `winnow::try_from_dec_int::<i64>` shrank 464 -> 456 bytes
    in the disabled-control build. Regression coverage is the destructive
    cursor-increment encoding test in
    `pliron-clif-opt/tests/x64_checked_mul.rs`.

88. x64 shift/and identity elimination (`src/isa/x64/{lower.isle,lower/isle.rs}`,
    `PLIRON_X64_SHIFTAND`, default on with `=0` off): `(x << s) & mask` is
    just the shift when the constant mask covers every bit the constant left
    shift can leave set (for example `(state << 32) & 0xffffffff00000000`).
    The regex PikeVM explicit-state stack uses this pack operation in hot
    epsilon-closure code; stock lowering emitted a constant-pool memory `and`.
    Regression: `pliron-clif-opt/tests/x64_regex_hot.rs`.

89. x64 direct near-symbol addressing under PIC (`src/isa/x64/inst/emit.rs`,
    `PLIRON_X64_NEARSYM`, default on with `=0` off): `RelocDistance::Near`
    already carries the producer's promise that the target is non-preemptible
    and in range, so PIC code may use `lea sym(%rip)` instead of loading the
    address through `sym@GOTPCREL`. Regex-syntax's Unicode range tables are
    module-local statics addressed this way; the GOT form added a dependent
    memory load before every binary-search table access. Regression:
    `pliron-clif-opt/tests/x64_regex_hot.rs`.

90. x64 zero-extension reuse after loads (`src/isa/x64/{inst.isle,lower/isle.rs}`,
    `PLIRON_X64_ZEXTLOAD`, default on with `=0` off): plain i32 and
    zero-extending narrow loads already write their destination through a
    32-bit-or-narrower x64 instruction, architecturally zeroing the upper
    half. Treat them like the integer ALU producers already recognized by
    `value32_zeros_upper32`, so a following `uextend.i64` does not emit a
    redundant `movl %eax, %eax` when a multiply-used load cannot be resunk.
    Regex NFA state ids follow this shape in `PikeVM::search_imp`.
    Regression: `pliron-clif-opt/tests/x64_regex_hot.rs`.

91. x64 narrow saturating float-to-unsigned conversion (`src/isa/x64/{inst.isle,lower.isle}`):
    f32/f64 `fcvt_to_uint_sat` to i8/i16 clamps in floating-point to
    `[0, 255]` or `[0, 65535]` and emits one truncating conversion, rather
    than first running the general branchy signed-i32 saturation sequence
    and then integer-clamping its result. The bounds are exactly
    representable and below `i32::MAX`, NaN becomes zero through the x86
    scalar `maxs*` operand-order semantics, and values just below
    `UINT_MAX + 1` truncate identically whether clamped before or after
    conversion. This is hot in tiny-skia's lowp pipeline (`scale_1_float`,
    whose coverage/alpha computation ends in a `f32 as u16` cast); LLVM
    emits the same branchless `maxss`/`minss`/`cvttss2si` shape. The x64
    lowering also recognizes rustc's widened narrow-cast composition
    (`fcvt_to_uint_sat.i32` + unsigned clamp to 255/65535 + `ireduce`),
    which is the form the tiny-skia lowp pipeline actually reaches the
    backend in. Regression: `pliron-clif-opt/tests/pikevm_switch.rs`.

92. x64 frameless register-only tail calls (`src/isa/x64/inst/emit.rs`):
    the x64 `return_call` emitter no longer requires frame pointers when
    neither the caller nor callee has tail-call stack arguments. Such a
    sibling call is only the ordinary epilogue followed by a jump; the
    frame-pointer dependency exists solely for rewriting stacked argument
    and frame metadata. Calls with stack arguments still require frame
    pointers. This is the backend half of making tiny-skia's lowp pipeline
    stage chain (`next(self)` at every stage tail) a `jmp` rather than a
    nested `call`/`ret` on x86-64. Regression:
    `pliron-clif-opt/tests/pikevm_switch.rs`.


136. x64 SHA-NI: new CLIF ops `x86_sha256rnds2` (ternary),
    `x86_sha256msg1` and `x86_sha256msg2` (binary), assembler-table encodings
    (`vendor/cranelift-assembler-x64-meta/src/instructions/sha.rs`), a `has_sha`
    x86 ISA setting, and ISLE lowering rules. The round instruction's generated
    operand list includes fixed xmm0 for W+K, so regalloc2 sees both that pin
    and the destination/input `Reuse(0)` tie. Sources are placed in registers
    rather than memory-folded because legacy 128-bit memory operands require
    16-byte alignment and spill slots do not guarantee it.

137. Win64 fastcall sibling calls (`src/isa/call_conv.rs`,
    `src/machinst/abi.rs`, `src/isa/x64/inst/emit.rs`): `WindowsFastcall`
    joins `SystemV`/`AppleAarch64` in `supports_tail_calls` under the
    `PLIRON_SIBCALL` contract (the `sibcall` step only ever emits
    register-only platform-CC `return_call`s). Register-only fastcall is
    inherently frameless-safe: the uniform 32-byte shadow-space floor
    makes both sides measure the same argument area, so the return-address
    rewrite is a no-op. The machinst debug assertion admits exactly that
    case (`stack_arg_space == 32` is register-only — any real stack
    argument pushes the aligned size to 48 or more) and the x64 emit
    assertion admits any zero-diff pair, not just zero-plus-zero. This is
    what LLVM already emits for tiny-skia's lowp pipeline stage chain on
    Win64 (`jmpq *%rdx`). Regression:
    `pliron-clif-opt/tests/w3_sibcall_jt.rs`.

138. Win64 fastcall register allocation ordering (`src/isa/x64/abi.rs`):
    `machine_env_inner` now dispatches on `CallConv::WindowsFastcall` to a
    Win64-specific `create_reg_env_win64` that keeps rsi/rdi and xmm6-15
    out of the preferred sets (all callee-saved on Win64, unlike SysV).
    The SysV ordering incorrectly preferred these, costing prologue/epilogue
    saves in every function — acutely in tiny-skia's small vectorized lowp
    pipeline stages where volatile xmm0-5/rax-r11 would have sufficed.
    `PLIRON_X64_SYSV_ENV=1` restores the SysV ordering for A/B comparison.

139. x64 memory-indirect calls and scaled small multipliers
    (`src/isa/x64/{lower.isle,lower/isle.rs}`): `call_indirect` keeps its
    callee operand as `RegMem`, allowing a single-use function-pointer load
    to fold directly into `callq *(mem)` instead of reload-to-register plus
    `call *%reg`. Constant multiplies `x·(d·2^k)` for `d ∈ {3,5,9}` lower
    as one scaling `lea` plus a tail shift; tiny-skia's 80-byte `Edge`
    linked-list indexing (`80 = 5·16`) is the motivating shape. The scaled
    multiply path remains controlled by `PLIRON_X64_IMULEA` (`=0` off).
    Regressions: `pliron-clif-opt/tests/w5_tinyski_scalar.rs`.

140. x64 vector narrow float-to-u16 conversion (`src/isa/x64/lower.isle`):
    recognize `unarrow.i16x8` of two `umin(fcvt_to_uint_sat.f32x4, 0xffff)`
    halves and lower the whole composition as the scalar narrow-cast
    sequence does: packed floating-point clamp to `[0, 65535]`, one
    `cvttps2dq` per half, then direct lane compaction. The general vector
    unsigned conversion otherwise performs two conversions plus unsigned
    saturation fixups per half, followed by redundant integer re-clamping;
    the composition is hot in tiny-skia's lowp `f32 as u16` stores.
    Regression: `pliron-clif-opt/tests/w6_tinyski_ra.rs`.

141. Win64 Tail wide-vector call clobbers (`src/isa/x64/abi.rs`): a caller
    carrying 256-bit vector values treats internal `CallConv::Tail` calls as
    clobbering every xmm register, rather than using the narrow Windows Tail
    callee-save set. xmm6-15 preserve only their low 128 bits on Win64 and
    callees may clear dirty upper ymm state with `vzeroupper`, so the narrow
    set let a live ymm value survive in a callee-saved register without a
    spill (corrupting `_mm256_shuffle_epi8` and other AVX2 intrinsics at
    `-O0`). Regression: unit test `wide_vector_tail_call_clobbers_xmm6_15`.

142. x64 packed float-to-u16 narrowing (`src/isa/x64/lower.isle`): the
    tiny-skia lowp composition `unarrow(umin(fcvt_to_uint_sat.f32x4,
    0xffff), ...)` now reuses the packed floating-point clamp and integer
    conversion for both halves, then emits one `packusdw` when SSE4.1 is
    available. On baseline SSE2 it instead subtracts 32768 in each i32
    lane, uses `packssdw` (exact because the biased values cover its signed
    range), and adds the bias back modulo 2^16: four integer/pack ops in
    place of seven shuffles. `PLIRON_X64_PACKUSDW=0` disables the SSE4.1
    form and `PLIRON_X64_PACKSSDWBIAS=0` disables the SSE2 form, restoring
    the exact low-half shuffle fallback. Regression:
    `pliron-clif-opt/tests/w8_x64_final.rs`.

143. x64 narrow constant masks as wide zero-extending `and`
    (`src/isa/x64/{lower.isle,inst.isle,lower/isle.rs}`): constant `band`
    masks at i8/i16 are emitted as the equivalent 32-bit `and` with the
    mask truncated to the narrow type. The low bits read by narrow uses are
    unchanged and the wide destination write proves the value zero above
    the narrow width, so `extend_to_gpr` can reuse the producer register
    instead of emitting a separate `movzx` even when the hash value has
    another narrow use. The higher-priority shift-and identity deletion is
    excluded from that proof because it bypasses the wide `and`. This is
    the miniz rolling-hash shape `(hash << 5 ^ byte) & 0x7fff` followed by
    a table index. `PLIRON_X64_NARROWAND=0` disables it. Regression:
    `pliron-clif-opt/tests/w8_x64_final.rs`.

144. x64 memory-destination shifts (`src/isa/x64/{lower.isle,inst.isle}`):
    the existing load+op+store memory-RMW folding now covers
    `ishl`/`ushr`/`sshr` as well as the integer ALU ops. Shift counts are
    first masked to the CLIF type width with the same helper used by the
    register forms, since x86 otherwise counts narrow memory shifts modulo
    32/64. This turns miniz's flag-byte update `*flag >>= 1` from
    load+shift+store into one `shrb`, matching LLVM. `PLIRON_X64_MEMSHIFT=0` disables it. Regression:
    `pliron-clif-opt/tests/w8_x64_final.rs`.

145. x64 zero-guarded `ctz` (`src/machinst/lower.rs`,
    `src/isa/x64/{lower.isle,lower/isle.rs}`): when the current block has a
    unique predecessor whose `brif` tests `icmp eq/ne val, 0`, uses on the
    nonzero edge lower `ctz.i32/i64 val` as one plain `bsf` rather than
    `bsf` plus constant materialization and a zero-input `cmov`. Besides
    the two directly removed instructions, avoiding the extra live scratch
    register reduces pressure in miniz's qword match-extension loop (the
    generic sequence spilled the xor operand and then re-read it as the
    `bsf` memory operand). The proof is deliberately local and exact: it
    requires a unique predecessor edge and either a comparison of the same
    SSA value with zero or the egraph's canonical `(x ^ y) == 0` -> `x ==
    y` form, where the xor/subtraction operands themselves are the compared
    values. `PLIRON_X64_CTZNZ=0` disables it. Regression:
    `pliron-clif-opt/tests/w8_x64_final.rs`.

146. x64 ordered load sinking through single-use pure chains
    (`src/machinst/lower.rs`): `get_value_as_source_or_const` no longer
    requires the side-effecting-for-lowering producer's one direct use to be
    literally an operand of the instruction currently being lowered. It may
    now reach that instruction through a short chain (fuel 4) of single-use,
    single-output, side-effect-free values. The existing guards are unchanged:
    the producer still has one output and one direct use, no already-lowered
    use, and its side-effect color must be adjacent to the current scan color,
    so a load cannot move across a store/call or be duplicated. This is the
    branchless binary-search shape `load -> icmp -> select` (and compare-fed
    branches): the select is the current lowering instruction, not the `icmp`,
    so the old direct-operand test kept every ordered table load materialized
    as a separate `mov` even when the x64 `cmp` rules already accepted the
    exact-width memory operand. regex-syntax's Unicode word search now emits
    `cmp` directly against the table entry at each unrolled probe.
    `PLIRON_SINKCHAIN=0` restores the direct-operand test.
    Regression: `pliron-clif-opt/tests/w12_x64_density.rs` covers the fold,
    a multiply-used compare, and the no-motion-across-store case.
    Fix (2026-12-22): the chain does not pass through an intermediate that
    an earlier-lowered instruction already put in a register
    (`value_lowered_uses != 0`). That intermediate is lowered on its own
    too and reads the load from a register. `n + (*p <= x) as usize`
    tested against zero, with `- 1` in a later block (an x64 `lea` that
    matches through the add), sank the load into the add's `cmp; sbb`.
    The standalone `setbe` then panicked in `put_value_in_regs`
    (`inst_sunk`), compiling cranelift-codegen for x86-64 (hashbrown
    `find` + `partition_point`). Test
    `sink_chain_skips_an_intermediate_already_in_a_register`.

147. x64 deferred jump tables with signed table-relative entries
    (`src/machinst/buffer.rs`, `src/isa/x64/inst/emit.rs`,
    `src/isa/aarch64/inst/emit.rs`): the deferred-table record now has a
    format enum. aarch64 keeps the narrow unsigned lowest-target encoding;
    x64 defaults to signed 32-bit `target - table_start` entries, the same
    displacement base as the stock inline table. The dispatch is therefore
    the stock four instructions — `lea table; movslq; add; jmp` — while the
    table bytes remain deferred out of the hot path. The previous x64 narrow
    form used byte-granular unsigned entries (nearly always two bytes wide),
    a width-reserved load encoding that could include NOP padding, and a
    second `lea` for the lowest target. In regex-automata's PikeVM
    epsilon-closure dispatch this removes the extra base `lea` and any
    width-reservation padding.
    In a min-of-4 interleaved Linux appbench run of the combined backend,
    regex_search moved from 1.0764x to 1.0042x cycles and from 1.1314x to
    1.1046x retired instructions versus LLVM, and the eight-workload cycle
    geomean moved from 1.0500x to 1.0403x, with all checksums unchanged;
    the jump-table half accounts for about half of regex's 2.4% retired
    instruction reduction. `PLIRON_JT_X64_NARROW=1` restores the legacy
    x64 narrow encoding for comparison; its width tests continue to cover
    that opt-in form.
    Regression: `pliron-clif-opt/tests/jt_x64_table32.rs` runs every arm of
    the deferred signed form and checks the padding/second-base `lea` is
    absent; `jt_narrow*.rs` covers the legacy opt-in encoding.

148. Dominance-guided single-use additive reassociation
    (`PLIRON_ADD_REASSOC_DOM=0` off; `src/egraph/mod.rs`, `src/opts.rs`,
    `src/opts/pliron.isle`): precompute incoming saturated value use counts
    (`orig_use_count`, accumulated across GVN merges) in `remove_pure_and_optimize`,
    push signed-32-bit inner constants to the outer root of single-use additive
    spines (`(x + k) + y -> (x + y) + k` for non-constant `x, y` when `x` does
    not already strictly dominate `y`), and reassociate single-use non-constant
    `(a + b) + c` / `c + (a + b)` to `(u + v) + w` whenever `u` and `v` are
    available in blocks strictly dominating `w`, canonicalizing `(u, v)` by
    `Value` id. In `miniz_oxide`'s 3x-unrolled `compress_inner` hash-chain
    probe loop, this groups `dict_base + match_len` ahead of per-probe
    `probe_pos` and leaves `-1` as the addressing-mode displacement without
    duplicating multi-use loop sums (`pos = dict_pos + idx`) or un-hoisting
    preheader base offsets (`d + 0x10000`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

149. Provably-nonzero niche `select` equality folding
    (`PLIRON_SELECT_ZERO_EQ=0` off; `src/opts.rs`, `src/opts/pliron.isle`):
    detect integer values boundedly known nonzero (`iconst != 0`, `select` with
    both arms nonzero, `bor` with a nonzero arm, `uextend`/`sextend` of
    nonzero), fold `eq/ne(v_nz, 0)` to `0/1`, collapse `{0, nonzero}` `select`
    zero-comparisons directly to `eq/ne(cond, 0)`, and fold nested single-use
    niche `select` trees (such as `regex_syntax::try_is_word_character`'s
    `Result<bool, _>` range check) into boolean `band`/`bor` without expanding
    general runtime-data `select(cond, val, nz) == 0` checks. Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

150. x64 integer immediates in `put_in_reg_mem` (`PLIRON_X64_REGMEM_IMM32=1`
    opt-in; `src/isa/x64/lower/isle.rs`): optional knob keeping 32-bit /
    `simm32` scalar integer constants in a rematerializable register instead of
    an 8-byte `.text` constant-pool operand; kept opt-in because VCode lowering
    materializes the register move unhoisted in the `cmov` block.

151. x64 zero-extension masks and 32-bit `andl` narrowing
    (`PLIRON_X64_BAND_MOVZX=0` off;
    `src/isa/x64/{lower.isle,inst.isle,lower/isle.rs}`): lower 32/64-bit `band`
    masks `0xff`, `0xffff`, and `$I64` `0xffff_ffff` to non-destructive
    `movzbl`/`movzwl`/`movl`, lower `$I64` masks in `0x8000_0000..0xffff_ffff`
    directly to `andl`, and omit `REX.W` on `$I64` `and` with non-negative
    8/32-bit sign-extended masks. Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

152. x64 narrow/LCP-free immediate `test` (`PLIRON_X64_TEST_NARROW=0` off;
    `src/isa/x64/{inst.isle,lower/isle.rs}`): in `x64_test` (whose immediate
    callers read only `ZF`), narrow masks `<= 0xff` to `testb`, widen `$I16`
    masks `> 0xff` to `testl` to eliminate Intel `0x66` length-changing-prefix
    decoder stalls (`miniz_oxide` `decompress_fast` executes three
    `test cx, 0x8000` per Huffman loop), and lower `$I64` masks in
    `0x100..=0xffff_ffff` to `testl` without `REX.W` or `.text` constant-pool
    loads. Regression: `pliron-clif-opt/tests/carbon_x64_parity.rs`.

153. x64 4-lane `splat`+`insertlane` vector gather
    (`PLIRON_X64_VECBUILD4=0` off; `src/isa/x64/{lower.isle,inst.isle,lower/isle.rs}`):
    lower 4-lane `$I32X4`/`$F32X4` `(insertlane ... (splat a) b 1 c 2 d 3)`
    without a dead broadcast shuffle under SSE4.1, and via a balanced
    `punpckldq`+`punpcklqdq` (or `unpcklps`+`movlhps`) tree on baseline SSE2
    (7 insns / 3-cycle latency vs 11 insns / 9-cycle serial `shufps` chain);
    also cover baseline SSE2 2-lane `$I64X2` via `punpcklqdq`. Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

154. x64 spill-reload folding for immediate `cmp`/`test` and self-`test`
    (`PLIRON_X64_RELOADFOLD_CMP=0` off; `src/isa/x64/inst/reloadfold.rs`,
    `src/machinst/vcode.rs`): fold dead reloads into all 11 `cmp*_mi*` and
    `test*_mi` encodings, guard binary `cmp`/`ucomis*` against self-compare,
    and fold `mov reg, [rsp+off]; test reg, reg` into `cmp [rsp+off], 0` with
    identical architectural flags. Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

155. Unhinted in-loop variable-equality branch tie-breaking (`PLIRON_PLACE_EQPROB=0`
    off; `src/machinst/{blockorder.rs,vcode.rs,placement.rs}`) and Win64
    `CallConv::Tail` XMM preference (`PLIRON_X64_WIN_TAIL_ENV=0` off;
    `src/isa/x64/abi.rs`): inside loops (`lp.is_some()`), weight unhinted
    `>= 16`-bit non-constant `var1 == var2` arms at `6:32` strictly below cold,
    back-edge, explicit `unlikely`, and loop-exit rules so unrolled probe
    chains (like `compress_inner`) keep their inequality fallthrough into the
    loop latch without perturbing non-loop shrink-wrapped early returns;
    and move `xmm6`/`xmm7` out of the preferred XMM set for Windows
    `CallConv::Tail` functions where `tail_winargs` makes `xmm6..15`
    callee-saved. Regression: `pliron-clif-opt/tests/carbon_x64_parity.rs`.

156. Route x64 `sink_load` through ISLE `to_amode` (`PLIRON_X64_SINK_AMODE=0`
    off; `src/isa/x64/lower/isle.rs`): `sink_load` previously called legacy
    `lower_to_amode`, which bailed to `Amode::imm_reg` whenever an outer
    constant offset wrapped `base + index*scale` (forcing a separate `lea` for
    every sunk `[base + index*scale + disp]` compare/ALU operand, as well as
    missing `stack_addr` frame-slot folding and power-of-two `imul` scales).
    Delegating to `constructor_to_amode` folds the full `SyntheticAmode` on all
    sunk loads. Regression: `pliron-clif-opt/tests/carbon_x64_parity.rs`.

157. Post-egraph latch equality shift (`PLIRON_LATCH_EQ_SHIFT=0` off) and
    loop-entry invariant guard hoisting (`PLIRON_GUARD_HOIST=0` off;
    `src/context.rs`): when a block computes `v_next = iadd/isub(x, K)` and
    `icmp eq/ne(x, C)` and `x` is dead on exit from that block (including dual
    sibling latches sharing a loop-header IV as in `miniz_oxide`
    `compress_inner`), shift the equality compare to `icmp eq/ne(v_next, C ± K)`
    so `x` dies at `v_next` (enabling in-place two-address `add`/`sub`,
    eliminating backedge copies, and fusing `C ± K == 0` into flag-setting
    `sub + jnz`); and hoist a loop-invariant exit guard out of a pure/`load
    notrap` loop-entry guard chain into the preheader when all preceding guards
    in the chain exit to the identical outside block with identical
    loop-invariant arguments and every external use of values defined in the
    guard chain is dominated by the continuation block (`cmp $0x103, %r11; jae
    exit` in `compress_inner`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

158. Optional `edge_const_sink` / `exit_const_sink` on x86-64
    (`PLIRON_X64_CONST_EDGE=1` opt-in for `edge_const_sink`,
    `PLIRON_X64_EXIT_CONST=1` opt-in for `exit_const_sink`; `src/context.rs`):
    allow sinking `br_table` arm-only constants onto shared target-arg edge
    blocks on x86-64 when opted in, while keeping default-off so jump-table
    byte parsers (`serde_json`) preserve direct MachBuffer jump aliasing and
    zero extra edge jumps.

159. Bidirectional flag-aware zero materialization on x86-64
    (`PLIRON_X64_ZERO_FLAGS=0` off; `src/machinst/{mod.rs,vcode.rs}`,
    `src/isa/x64/inst/{mod.rs,twoaddr.rs}`): during `VCode::emit`, convert
    flag-preserving `movl $0, %dst` (from `gen_zero` block/call args and zero
    remats) into compact zero-uop `xorl %dst, %dst` whenever the forward
    `cond_flag_effect` scan proves EFLAGS dead and no `PLIRON_FLAGDUP` compare
    ahead relies on `flag_state`; conversely, convert `Inst::GprZeros`
    (`xorl %dst, %dst`) to flag-preserving `movl $0, %dst` when an active
    `PLIRON_FLAGDUP` compare matches a duplicate compare ahead
    (`regex_syntax::try_is_word_character`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

160. Byte-granular store-to-load forwarding and byte-liveness dead-store
    elimination on non-escaping little-endian `ExplicitSlot`s
    (`PLIRON_SLOT_BYTEFWD=0` off; `src/context.rs`): before the compile-path
    egraph, propagate byte slices (`Const(u8)` and `ValByte { base, idx }`)
    across small (`<= 32` B) fixed-offset stack slots in RPO (including slots
    coalesced by `slotmerge` with unaliased `ArgumentPurpose::StructReturn`
    out-param calls, clobbering state across the `sret` call), reconstruct
    overlapping/shifted integer loads directly in registers, fold resulting
    constant-condition `brif`s after the egraph, and run backward `u32`
    byte-liveness DSE (removing the unaligned `Option<[u8; 4]>` `+0`/`+1`
    partial store-forwarding pipeline stalls and dead refill stores in
    `miniz_oxide::inflate::core::decompress_fast`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

161. Join-block precomputed projection parameter forwarding
    (`PLIRON_JOIN_PROJ=0` off, `=2` opt-in for 1->2 splitting, default `1`;
    `PLIRON_JOIN_PROJ_SUBMASK=0` off; `src/context.rs`): when a forward
    multi-predecessor join block `J` receives an integer parameter `p` whose
    only uses across `J`'s dominated region reduce to a single distinct
    mask/masked-difference projection (`band(p, mask)`, `band(isub(L, p),
    mask)`, or `band(isub(ireduce(L), ireduce(p)), mask)`, grouping
    rematerialized clones; up to 2 under `PLIRON_JOIN_PROJ=2`), or a two-projection
    pair `dist = (L - p) & (2^k - 1)` plus `idx = p & m_band` with `(m_band &
    !(2^k - 1)) == 0` and `L` strictly dominating `J` (recovered `1 -> 1` in `J`
    via `(L - dist) & m_band`), forward the precomputed projection as the sole
    block parameter so raw `arg` dies at its two-address `band` in each
    predecessor without expanding live parameter count across high-pressure loop
    bodies (`miniz_oxide` `compress_inner` hash-chain probes). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

162. Post-egraph cross-width 32-bit-mask `band` deduplication
    (`PLIRON_NARROW_BAND_CSE=0` off; `src/context.rs` `narrow_band_cse`): when
    `extends.isle` pushes `ireduce.i32` down through `band.i64(E, mask)` and
    `iadd.i64` (`0 < mask <= u32::MAX`), deduplicate dominated `band.i32` /
    `band.i64` pairs sharing the same canonical modulo-`2^32` linear key
    `(a64, b64, k32, mask32)` via zero-cost `ireduce.i32` / `uextend.i64` and
    prune the dead duplicate `iadd.i32`/`ireduce.i32` chain (eliminating
    duplicate `lea` + `and $0x7fff` pairs across all 10+ dictionary-insertion
    sites in `miniz_oxide::deflate::core::compress_inner`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

163. Post-egraph single-predecessor `Jump` block contraction
    (`PLIRON_MERGE_JMP_BLOCKS=0` off, `=2` opt-in acyclic-only; `src/context.rs`
    `merge_single_pred_jumps`): after egraph elaboration (preserving per-block
    `PLIRON_REMATCALL` / `PLIRON_REMAT_SADDR` rematerializations), contract
    reachable `A -> Jump(B)` chains when `B` (`!= A`, `!= entry`, matching
    `is_cold`) has `A`'s unconditional `Jump` as its sole incoming CFG edge and
    either block is a 1-instruction trampoline or both are call-free with `<=
    32` combined instructions, preserving `unlikely_arm` and PGO profile counts
    while exposing cross-trampoline load sinking (`cmpl %edi, 8(%rsi,%rcx,8)` in
    `regex_syntax::try_is_word_character`), addressing-mode folding, and in-loop
    hash-chain probe submask projection forwarding (`compress_inner`).
    Regression: `pliron-clif-opt/tests/carbon_x64_parity.rs`.

164. Post-egraph affine constant-`select` CSE
    (`PLIRON_AFFINE_SELECT=0` off; `src/context.rs` `affine_const_select_cse`):
    collapse sibling constant-arm integer `select(cond, K_t, K_f)` instructions
    in the same block (canonicalizing `icmp` conditions across
    `IntCC::complement`, `swap_args`, and `iconst` operands, and keeping `0` on
    the false `Gpr` arm of `base_sel`) into `(base_sel << sh) + offset` (`sh in
    0..=3`) of `base_sel = select(cond, A, 0)` and prune dead `iconst`/`icmp`
    instructions (eliminating 2 of the 3 root constant-pool `cmov`s + 16 B
    `.text` pool and unlocking root `cmpl %esi, 0xc70(%r9)` load sinking in
    `regex_syntax::try_is_word_character`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

165. Bounded single-predecessor boundary ALU deduplication
    (`PLIRON_DEDUP_ADJ_ALU=0` off; `src/context.rs` `dedup_single_pred_alu`):
    eliminate rematerialized integer ALU instructions (`iadd`, `isub`, `band`,
    `bor`, `bxor`, `bnot`) in the first 10 non-call instructions of a direct
    single-predecessor successor `S` when `P`'s last 10 non-call instructions
    already computed the identical operation (eliminating duplicate
    `lea -0x30(%rdi), %ecx` right after `lea -0x30(%rdi), %eax` in
    `regex_syntax::try_is_word_character` without stretching long live ranges).
    Regression: `pliron-clif-opt/tests/carbon_x64_parity.rs`.

166. Join-block `ishl`/`ushr` roundtrip unpack
    (`PLIRON_JOIN_SHIFT_UNPACK=0` off; `src/context.rs` `join_shift_unpack`):
    when a multi-predecessor join block `J` receives an `I32`/`I64` parameter
    `p` whose only uses are `ushr(p, K)` (`0 < K < W`), and every incoming edge
    passes `ishl(x_e, K)`, pass `x_e` directly (masking only when `x_e` is not
    already proven zero in its upper `K` bits) and prune the dead `ishl`/`ushr`
    pair (eliminating all `shl $0x20` + `shr $0x20` scalarized `Option<char>`
    roundtrips in `regex_automata` `LookMatcher::is_word_unicode_negate`).
    Regression: `pliron-clif-opt/tests/carbon_x64_parity.rs`.

167. Constant-arm join diamond jump-threading
    (`PLIRON_CONST_JOIN_THREAD=0` off; `src/context.rs` `const_join_thread`):
    jump-thread incoming edges passing constant block arguments across tiny pure
    1-block (`j1`) and 2-block (`j1 -> j2`) join diamonds when constant
    propagation plus strict-inequality dominator facts (`end != idx` -> `end -
    idx >= 1`) resolve the join branches to a single target `BlockCall`, and
    fold `j2`'s branch when all remaining incoming edges resolve `j2` to the
    opposite arm (collapsing all four ASCII UTF-8 decode diamonds in
    `regex_automata` `LookMatcher::is_word_unicode_negate`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

168. x64 constant-shift single-bit `test` (`PLIRON_X64_CONST_BITTEST=0` off)
    and `$I16` `0x66 cmpw $imm16` LCP-stall avoidance (`PLIRON_X64_CMPW_LCP=0`
    off; `src/isa/x64/inst.isle`, `src/isa/x64/lower/isle.rs`): lower `(k >>
    CONST) & 1` (and narrowed `ireduce` forms) above `pliron_bittab` to
    macro-fusable `testb $mask8` (`bit < 8`), `testl $mask32` (`8 <= bit < 32`),
    or immediate `btq $bit` (`32 <= bit < 64`) instead of materializing `CONST`
    into a scratch GPR for register-register `bt` (`miniz_oxide`
    `compress_block`); and widen register `$I16` immediate compares outside
    `simm8` (`-128..=127`) to 32-bit `cmpl $imm32` to avoid 6-cycle Intel
    `0x66 0x81` Length-Changing Prefix frontend decoder stalls (`cmp $0x200,
    %cx` in `compress_block`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

169. x64 unsigned ordered & RHS narrow memory-compare sinking on `uload{8,16,32}`
    (`PLIRON_X64_ZEXT_CMP_ORD=0` off; `src/isa/x64/inst.isle`,
    `src/isa/x64/lower/isle.rs`): extend `sinkable_zext_load_{8,16,32}` memory
    compares from equality-only LHS rules to all unsigned condition codes
    (`eq`, `ne`, `ult`, `ule`, `ugt`, `uge`) against in-range unsigned constants
    (`0..=255` for `$I8`, `0..=127` LCP-free `simm8` for `$I16`, `0..=u32::MAX`
    for `$I32`) and `pliron_zero_ext_at_most` registers in either LHS or RHS
    operand position (folding NFA byte-range checks `start <= b && b <= end` in
    `PikeVM::search_imp` directly into single-instruction `cmpb`s). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

170. x64 `SyntheticAmode::aligned` legacy-SSE `#GP` miscompile fix
    (`src/isa/x64/inst/args.rs`; bisection-only probe
    `PLIRON_UNSAFE_SLOT_ALIGNED=1`): stop claiming 16-byte alignment on
    `SyntheticAmode::{SlotOffset, SpillOffset, IncomingArg}` during ISLE
    lowering. `to_amode` folds arbitrary `stack_addr ss + off` (`off = 8`) into
    `SlotOffset` discarding `MemFlags::aligned()`, stack arguments are only
    8-byte aligned, and frameless leaf functions do not 16-byte align `%rsp`, so
    sinking a 128-bit `load` from `ss + 8` into a legacy-SSE `XmmMemAligned`
    ALU memory operand emitted `paddq 0x18(%rsp), %xmm0` and faulted with `#GP`
    in `<flate2::zio::mem::Decompress as Ops>::run`. Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

171. x64 `0x66 0x83` 16-bit `simm8` Group-1 ALU encoding (`PLIRON_X64_ALU16_SXB=0`
    off; `src/isa/x64/inst/emit.rs`) and 32-bit `$I8`/`$I16` immediate `ishl`
    dependency-breaking (`PLIRON_X64_WIDE_SHL=0` off; `src/isa/x64/lower.isle`,
    `src/isa/x64/inst.isle`, `src/isa/x64/lower/isle.rs`): shrink
    `{add,adc,sub,sbb,and,or,xor}w_mi` (and `lock_*w_mi`) with `-128..=127`
    immediates from `0x66 0x81 /r iw` (6-cycle Intel LCP frontend decoder stall
    on `addw $1, (%rcx,%rdi,2)` and `addw $1, 0x200(%rcx,%rdx,2)` in
    `miniz_oxide` `compress_inner`) to `0x66 0x83 /r ib`; and widen `$I8`/`$I16`
    constant `ishl` to 32-bit `shll` (matching `x64_{add,sub}_break_deps` to
    eliminate `0x66` prefixes and 16-bit -> 32-bit partial-register stalls on
    `shl $5, %r13w; xor %esi, %r13d` in `compress_inner`). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

172. Post-regalloc `OperandConstraint::Any` stack-to-register forwarding in
    `VCode::reload_cse` (`PLIRON_RELOADCSE_ANY=0` off; `src/machinst/vcode.rs`):
    on x64, `GprMem`/`XmmMem` uses carry `OperandConstraint::Any`, so regalloc2
    assigns `Allocation::stack(s)` directly in `ra.allocs` without emitting a
    `Reload` edit. Extend `reload_cse`'s `holds` (`PReg -> SpillSlot`) tracker to
    rewrite `Early` `Any`-stack use allocations to a live physical register of
    matching `RegClass` already holding `s` (preferring an operand register
    already read by the instruction so `test reg, [slot]` becomes macro-fusable
    `test reg, reg`, and tie-breaking deterministically by hardware encoding to
    favor non-REX registers `0..7`). Only the `PLIRON_X64_ANYMEM` whitelist
    carries `Any`, so register and memory forms are equivalent there. Measured
    on the 8-app bench (Linux x64): 164 fewer `(%rsp)` source operands and 52
    fewer instructions statically, executed instructions unchanged. Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`
    (`reload_cse_forwards_live_gpr_into_anymem_stack_use`, fails with the knob
    off).

173. x64 `ireduce.iN({u,s}loadN)` sinkability and symmetric RHS exact-width
    `emit_cmp` memory folding (`PLIRON_X64_SINK_REDUCE_LOAD=0` off;
    `src/machinst/lower.rs`, `src/isa/x64/lower/isle.rs`,
    `src/isa/x64/inst.isle`): resolve value aliases in
    `Lower::pure_single_use_chain_reaches`, look through unlowered
    single-direct-use `ireduce.i{8,16,32}` of sinkable `{u,s}load{8,16,32}` with
    matching in-memory access width in `sinkable_load_exact` (and 32-bit
    `sinkable_load`), and add symmetric RHS `sinkable_load_exact` and raw-width
    immediate rules to `emit_cmp` (collapsing `mov %r14, 0x10(%rsp); movzwl
    (%r11,%r15,1), %r14d; cmpw %r14w, %r12w; mov 0x10(%rsp), %r14` in
    `miniz_oxide` `compress_inner` into a single `cmpw (%r11,%r15,1), %r12w`).
    The raw-width immediate rules replace the old all-types `x64_cmp_mem` rule
    for `$I8`/`$I16`/`$I32` (which stays for `$I64`); the `simm8` forms take
    priority over the full-width ones, and a non-`simm8` `$I16` constant
    against memory is left to the `PLIRON_X64_CMPW_LCP` `cmpl $imm32` rules
    (`cmpw $imm16, mem` is `0x66 0x81`; the `imm16` memory rule fires only
    with that knob off). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

174. Post-threading stack-slot dead-store elimination (`PLIRON_SLOT_BYTEFWD_POST=0` off;
    `src/context.rs`): raise `stack_slot_byte_fwd`'s eligible slot cap from `32`
    to `128`, run dead-store elimination on all eligible non-escaping
    `ExplicitSlot`s with stores even when loads were already eliminated by
    earlier passes (`forwarded_any == false` / `forwarded_slot == false`), and
    re-run `stack_slot_byte_fwd` after `const_join_thread` +
    `merge_single_pred_jumps` in `Context::optimize` to remove enum/tuple stack
    stores orphaned by diamond jump-threading (`mov %r11d, 0x81(%rsp); movb $0,
    0x80(%rsp)` in `miniz_oxide` `decompress_fast`). Threading every edge but
    one out of a join and merging the rest leaves the join's `brif` testing
    that edge's constant, so `fold_const_brif` (now returning whether it
    folded) runs first and `merge_single_pred_jumps` again after a fold; the
    block behind the join then has one predecessor and its reload forwards.
    The per-slot `forwarded_slot` table is sized by the slot count (it was a
    32-entry array). Regression:
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

175. EDGEHOIST frequency gate (`PLIRON_EH_FREQ=1|2|3`; default `1` on all
    targets since 2026-12-20, x86-64 since 2026-12-14, `=0` off;
    `machinst/vcode.rs`): EDGEHOIST moves an edge block's moves ahead
    of the conditional branch, where they run on both ways out. `=1` leaves an
    edge alone when its block is explicitly cold (with a non-cold predecessor)
    or its static frequency is under half the branching block's (a loop exit
    whose edge block spills cold-call live ranges or reloads what the code
    after the loop wants). On ARM64 this fixed `PLIRON_IVSCALE`'s and
    `step_ptr_backedge`'s 3–5 cold-call `stp`/`stur` spills hoisted into
    `lz4_flex::count_same_bytes` (`b54 -> b86`), dropping `appbench-ext`
    `lz4_roundtrip` `1.187x -> 1.180x` ins (`1.031x` wall / `1.033x` cyc with
    `PLIRON_IVSCALE=1`), `petgraph_alloc` `1.148x -> 1.137x` ins,
    `pulldown-cmark` `0.988x` ins / `0.905x` cyc, `rust-html-rewriter`
    `0.993x` ins (10r), `rust-compression` `0.952x` wall / `0.955x` cyc,
    `regex` `0.980x` wall / `0.997x` ins, `rust-json` `0.956x` wall.
    Regressions: `pliron-clif-opt/tests/carbon_x64_parity.rs` and
    `pliron-clif-opt/tests/edgehoist_freq_arm64.rs`.
    (Earlier x86-64 note: with `PLIRON_RA2_HOLEVICT` those reloads otherwise
    land back inside the loop; `=2` only when the edge's moves touch the stack;
    `=3` as 2 and under an eighth.) Linux appbench, against LLVM, `=1` over the
    default: instructions syn_parse 1.0704x -> 1.0692x, serde_json 0.9953x ->
    0.9913x, toml_roundtrip 1.1227x -> 1.1168x, regex_search 1.0377x -> 1.0351x,
    flate2_deflate 1.0258x -> 1.0215x, tiny_skia_2d 0.8992x -> 0.8973x (611
    functions change), but regex_search cycles +1.2..1.4% in three interleaved
    runs (0.9857x -> 0.9987x, 0.9835x -> 0.9973x, 0.9846x -> 0.9962x; one
    profile has `try_is_word_character` at 22.7% of the cycles instead of
    19.6%, cause not looked into) and flate2 cycles unchanged (1.0653x,
    1.0647x). `=2` and `=3` change 302 and 284 functions and regex_search was
    no better in the one loaded run that timed them.

    Default `1` for an x86-64 build since 2026-12-14, and for all targets
    (including ARM64) since 2026-12-20 (`crate::pliron_x64_target` no longer
    keep 0). Re-measured after HOLEVICT, `EGSAFE_LIVE` and `MULHILO` landed:
    exact instructions against LLVM, default -> `=1`, two runs agreeing:
    syn_parse 1.0671x -> 1.0660x, serde_json 0.9953x -> 0.9913x,
    toml_roundtrip 1.1153x -> 1.1094x, regex_search 1.0377x -> 1.0351x,
    flate2_deflate 1.0258x -> 1.0215x, sha256 unchanged, tiny_skia_2d 0.8992x
    -> 0.8973x, hashbrown_100k 1.0079x -> 0.9919x / 0.9944x; geomean 1.0175x
    -> 1.0131x, no workload worse. Cycles (min of 7), geomean: 1.0087x ->
    1.0036x, 1.0036x -> 0.9963x, 1.0080x -> 1.0014x in three runs;
    regex_search, the earlier loss, 1.0122x -> 0.9978x in the last (its
    cycles follow placement on this host more than this knob). Windows
    (i7-12700K, wall time against LLVM, four tables of 11 trials, `=0` ->
    default): geomean 1.009x -> 1.015x, 1.005x -> 1.002x, 1.006x -> 1.008x,
    1.016x -> 1.017x; flate2_deflate 1.076x -> 1.067x, 1.083x -> 1.059x,
    1.066x -> 1.062x, 1.076x -> 1.064x; the other seven inside their noise.
    Test
    `edgehoist_leaves_the_moves_of_a_loop_exit_on_the_exit`
    (`pliron-clif-opt/tests/carbon_x64_parity.rs`).

176. `stack_slot_byte_fwd` tracks slot offsets exactly (2026-12-14, a fix, no
    knob; `src/context.rs`): the offset of `stack_addr +- iconst` was summed
    with saturating arithmetic and the bounds tests read `offset + width <=
    size`. An address `stack_addr + i64::MAX` therefore passed (the sum
    wrapped), the slot stayed a candidate, and the forwarding walk indexed the
    slot's byte table at `i64::MAX` (fuzz seed 202817: `range start index
    9223372036854775807 out of range for slice of length 32`, an ICE). A sum
    that saturated and came back was wrong without a crash: `((ss + 8) + MAX)
    - MAX` was tracked as `ss + 0`, so a load of the slot's second word could
    be forwarded from the store of its first. Now a sum that leaves `i64` is
    not tracked (the add is an ordinary use of the address and the slot drops
    out) and the bounds tests are `offset <= size - width`. Regression
    `stack_slot_byte_fwd_tracks_slot_offsets_exactly` in
    `pliron-clif-opt/tests/carbon_x64_parity.rs`.

177. Branches kept off 32-byte boundaries (`PLIRON_X64_JCCALIGN=1|2|3`, x86-64,
    opt-in, 2026-12-14; `machinst/buffer.rs`, `machinst/vcode.rs`). Intel's
    microcode fix for the jump-conditional-code erratum (Skylake through
    Cascade/Comet Lake) keeps a 32-byte window out of the decoded-uop cache
    when a `jcc`, a compare/test/ALU instruction fused with a `jcc`, or a
    `jmp` crosses the window's end or stops exactly on it; a loop with such a
    branch is decoded by the legacy decoders on every trip. On the i7-7700
    the Linux appbench runs on, flate2_deflate delivered 948M of its 1614M
    uops from the legacy decoders and regex_search 1905M of 3268M (LLVM's
    builds: 931M, 1656M); miniz_oxide's hash-chain probe loop has ten
    branches, four of ours and three of LLVM's on a boundary.
    The emitter marks where each `MachInst` starts (`pliron_mark_inst`) and
    the buffer records, for each relaxable branch, the unit to protect
    (`jcc_units`: the branch, or the pair when the instruction just before a
    `jcc` can fuse with it, `x64_fusible`). `relax_short_branches`, which
    already lays the function out again for 2-byte branches and resizes the
    loop alignment pads, takes one more event kind: a guard ahead of each
    unit, filled with the NOP bytes that move the unit to the start of the
    next window when it would cross or touch the window's end in the layout
    being computed (the unit's length follows its branch's short or long
    form). A function with a guard is aligned to 32 bytes, so its offsets
    are addresses modulo 32. `=1` guards blocks that are not cold, `=2` only
    blocks whose static frequency is above the entry's, `=3` every block.
    Calls, returns and indirect jumps are not padded (as LLVM's
    `-mbranches-within-32B-boundaries`). Functions the relaxation skips
    (an island already emitted) get no guards.
    Linux appbench against LLVM on the i7-7700 (perf stat, user mode, min of
    12), default -> `=1`: cycles syn_parse 1.0552x -> 1.0501x, serde_json
    0.9896x -> 0.9789x, toml_roundtrip 1.0956x -> 1.0929x, regex_search
    1.0045x -> 0.8760x, flate2_deflate 1.0830x -> 1.0206x, sha256 0.9738x ->
    0.9707x, tiny_skia_2d 0.8957x -> 0.8654x, hashbrown_100k 0.9954x ->
    0.9925x, geomean 1.0097x -> 0.9781x. Legacy-decoder uops flate2 948M ->
    20M, regex 1905M -> 66M; uop slots the front end did not deliver 588M ->
    105M and 1035M -> 91M. Instructions +2.3% (the NOPs), `.text` +2.6%
    (3,255,751 -> 3,340,951 bytes). `=2`: geomean 0.9887x (regex 0.9628x,
    flate2 1.0634x; min of 5), `.text` +0.6%.
    Windows on an i7-12700K (not affected), wall time, four runs: geomean
    unchanged (1.018x/1.024x/1.018x/1.008x -> 1.026x/1.021x/1.021x/1.006x),
    regex_search about -1%, tiny_skia_2d about +3% (also with
    `PLIRON_FNALIGN=32` and no padding: function placement). Hence opt-in;
    `docs/history/2026-12-14-x64-frontend-jcc.md`. With the knob off the
    appbench binary is byte-identical. Test
    `jcc_align_keeps_branches_off_32_byte_boundaries` in
    `pliron-clif-opt/tests/carbon_x64_parity.rs` (a child process per knob
    setting: 8 of 40 compare-and-branch pairs on a boundary without it, none
    with it).

178. `egraph_safe` counts only what the layout holds (`PLIRON_EGSAFE_LIVE`,
    2026-12-14, default on for x86-64 builds; extended to AArch64 on
    2026-12-20 via `pliron_set_aarch64_target` / `pliron_native_knob`, `=0`
    off, `=1` on for any target; `src/context.rs`, `src/lib.rs`). The test that keeps functions with
    a value wider than 64 bits away from the egraph (#19: the ISLE prelude's
    masks are `u64`) walked the whole value table, which keeps the results of
    instructions that have left the layout. A function whose `i128` multiply
    `wide128` split into `imul` + `umulhi` therefore still failed it and got
    no egraph step at all, neither the pipeline's nor the compile path's:
    every function that inlined foldhash's folded multiply, i.e. every
    hashbrown lookup and insert. `bench_hashbrown` reached lowering with the
    same `bitcast` in two blocks and four copies of the constant 0. With the
    knob a failing table is followed by a walk over block parameters and the
    results and operands of the instructions in the layout (what the egraph
    visits); a wide value there still fails. Found while checking why #179's
    rule did not fire in the function it was written for.
    Linux appbench, exact instructions against LLVM (min of 9):
    hashbrown_100k 1.0829x -> 1.0528x, syn_parse 1.0703x -> 1.0671x, the other
    six unchanged to four digits; 12 functions differ in the binary. Test
    `egraph_safe_counts_only_values_in_the_layout`.

179. A 16-lane mask needs no zero-extension (`PLIRON_MASKZX`, 2026-12-14,
    default on for an x86-64 build, `=0` off; `src/opts/pliron.isle`, `src/opts.rs`,
    `src/isa/x64/inst.isle`, `src/isa/x64/lower/isle.rs`). `vhigh_bits.i32`
    of a 128-bit vector has no bit above 15. stdarch's `_mm_movemask_epi8`
    returns `i32`, hashbrown keeps the group mask as `u16`, and each probe
    widened it again: `pmovmskb; movzwl; test` and `test %di, %di`. Egraph
    rules: `uextend.i32 (ireduce.i16 m)` is `m`, `uextend.i64 (ireduce.i16
    m)` is `uextend.i64 m`, and `eq`/`ne` of `ireduce.i16 m` with a constant
    compares `m` at 32 bits. x64 lowering: `vhigh_bits` joins
    `value32_zeros_upper32` (every form writes a clean 64-bit register), so
    `uextend.i64` of it emits nothing. No effect without #178 in the function
    it was written for (the egraph never saw it); with it hashbrown_100k
    1.0528x -> 1.0417x instructions.

180. One `mul` for both halves of a product (`PLIRON_X64_MULHILO`, x86-64,
    2026-12-14, default on, `=0` off; `src/context.rs`, `x64_mul_hilo`). `umulhi a, b` is a
    one-operand `mul` whose low half in `rax` is discarded, and the `imul a,
    b` next to it computes that half again (foldhash: `mov; mul; imul; xor`,
    LLVM `mul; xor`). After the compile path's egraph, an `imul` and a
    `umulhi` (or `smulhi`) of the same `i64` operands in one block become
    `isplit (imul.i128 (uextend a), (uextend b))` at the first of the two,
    which rule 5 of `imul.i128` lowers to the single `mul`/`imul`. With #178
    and #179: hashbrown_100k 1.0417x -> 1.0079x instructions (1.0829x before
    the three). Alone it made the same function 3.2% longer: without the
    egraph the function sits at the register limit, and the low half now
    live in `rax` moved three spills into its loops. Test
    `mul_hilo_and_mask_zx` (both knobs).

181. Per-target defaults for #178-#180 (`src/lib.rs`): the three knobs were
    measured on x86-64 only, and the first two also change aarch64 and wasm
    code. `pliron_set_x64_target(bool)` is called by the backend with the
    session's target (and by `clif-check` for an x86-64 replay);
    `pliron_x64_knob` reads `VAR=0`/`VAR=1` and otherwise that flag. The flag
    is not derived from an ISA: a wasm build keeps a host ISA for bookkeeping,
    and an x86-64 host would then compile wasm differently from an aarch64
    one. hashbrown_100k cycles, 150 interleaved runs (min / p10, M cycles):
    LLVM 51.0 / 53.2, before 51.4 / 53.3, #178 49.1 / 50.7, all three 50.5 /
    53.1; #179 changes no instruction once #178 is on, so the 3% between the
    last two is placement. Windows: no readable change.

182. `PLIRON_EGSAFE_DEBUG=1` (reporting only; `src/context.rs` `egsafe_debug`,
    name set in `pliron-clif-lower/src/lower.rs`): one `egsafe:` line per
    function the compile path's egraph skips: symbol, instruction count, how
    many wide values the layout holds and the first one with its opcode.
183. An address parameter goes back into the addressing mode
    (`PLIRON_X64_ADDRPARAM`, x86-64; default `1` for an x86-64 build since
    2026-12-14 through `pliron_x64_target`, `=0` off, `=2` opt-in;
    `src/context.rs` `Context::x64_addr_param`, called on the compile path
    after `x64_mul_hilo`). The pipeline's `paramsink` moves a block
    parameter's pure use chain onto the incoming edges, where an edge that
    passes a constant folds it, and it asks no target. When every edge
    still computes the chain and the chain is `base + index`, the move
    bought an `lea` per edge for an address the load forms for nothing as
    `(base, index, scale)`, on the dependency chain of the load:
    miniz_oxide's `compress_inner` walks `pos = next[pos]` three times a
    trip, and the latch computed `&next[pos]` for the header's load
    (`lea (%r8,%r11,2),%r11` ... `movzwl (%r11),%r11d`, LLVM `movzwl
    (%r8,%r13,2)`).

    For a parameter `p: i64` of a reachable, non-entry block `b` whose
    every use is the address of a load or store in `b`: each incoming
    `jump`/`brif` edge must pass an `iadd` with no other use, one operand
    of which is the same on all edges: one value defined outside `b` that
    dominates it, or the edge's argument for another parameter of `b`. The
    parameter is replaced by one that takes the other operand (`i` itself
    when all edges pass `iadd i, i` or `ishl i, k`, `k` in 1..=3, with one
    scale), `b` rebuilds the sum at its top, and `p` becomes an alias of it
    (`resolve_all_aliases` afterwards: lowering asserts real operands, which
    the debug-profile gate caught). An edge may come through a block that
    only hands one of its own parameters on (a split edge, a preheader; at
    most two deep, 16 edges): then that block's edges carry the sums and
    are the ones rewritten. Blocks with more than 1,024 edge arguments are
    skipped. `=2` also takes an `i8` parameter that every edge computes as
    one `icmp` with a shared operand or constant.

    Linux appbench, exact instructions against LLVM (min of 7): flate2_deflate
    1.0215x -> 1.0048x, the other seven unchanged; 17 functions differ,
    -86 instructions in all. With the pipeline's pass off instead
    (`PLIRON_PARAMSINK=0`) flate2 is 1.0022x. Cycles on the i7-7700 move
    with placement in the plain build (flate2 1.070x -> 1.059x, toml
    1.080x -> 1.101x with one instruction of toml's code changed); with
    `PLIRON_X64_JCCALIGN=1` on both sides flate2 1.011x -> 0.992x and
    1.014x -> 0.995x (a third run on a loaded host 1.007x -> 1.015x),
    geomean 0.968x -> 0.964x, 0.967x -> 0.965x, 0.963x -> 0.966x.
    serde_json reads 1..1.7% more cycles in those three runs with not one
    of its functions changed (callgrind: equal counts in every function of
    the workload): placement again.

    Windows (i7-12700K), wall time against LLVM, median of 11, four tables,
    default -> knob:

    | workload | 1 | 2 | 3 | 4 |
    |---|---|---|---|---|
    | flate2_deflate | 1.061 -> 1.013 | 1.063 -> 1.012 | 1.059 -> 1.012 | 1.051 -> 1.009 |
    | regex_search | 0.988 -> 0.987 | 0.990 -> 0.986 | 0.984 -> 0.982 | 0.990 -> 0.985 |
    | syn_parse | 0.989 -> 0.977 | 0.992 -> 0.986 | 0.990 -> 0.989 | 0.997 -> 0.984 |
    | toml_roundtrip | 1.048 -> 1.042 | 1.044 -> 1.035 | 1.044 -> 1.042 | 1.047 -> 1.049 |
    | serde_json | 1.019 -> 1.009 | 0.990 -> 1.010 | 0.979 -> 0.997 | 1.003 -> 1.007 |
    | geomean | 1.026 -> 0.998 | 1.010 -> 1.001 | 0.997 -> 0.998 | 1.007 -> 1.006 |

    serde_json (23 ms a run, none of its functions in the Linux diff) is
    the row that reads both ways; sha256, tiny_skia_2d and hashbrown_100k
    move within what they move between tables. 8/8 results equal on both
    hosts.

    The first version took sums with other uses as well (51 functions):
    the sum stays computed, the parameter's register is not saved and the
    base stays live into the block. regex-automata's `PikeVM::search_imp`
    changed allocation throughout (+96 instructions of code, -0.4%
    executed on Linux, regex_search +1.2..1.7% wall time on Windows in three
    tables). The single-use rule leaves that function alone.

    `=2` changes three more functions and no count for the better
    (toml 1.1094x -> 1.1099x): kept for measurement only.

    Test `addr_param_goes_back_into_the_addressing_mode`
    (`pliron-clif-opt/tests/carbon_x64_parity.rs`: a table walk whose
    header takes the address from the back edge and through a preheader;
    off one scaled `lea` in the loop and a plain load, on none and a scaled
    load). Linux gate with the knob set: the five failures of the plain
    tree and no other.

    The default flip, checked: on both hosts the default build is
    byte-identical to the one built with `=1` before it and `=0` to the
    build before the pass (Windows: 24 bytes, the PE timestamp); 8/8
    results equal; the parity tests; the Linux gate (the same five rows)
    and the Windows gate subset (`unit,simd_tf,memfastcmp,rusttailcc,
    sibcall,rafuzz,closurehint,inlinelean`: passed). One more Windows
    table, `=0` -> default: flate2_deflate 1.061x -> 1.008x, geomean
    0.997x -> 1.001x with hashbrown_100k reading 0.965x -> 1.042x (its
    hashing is seeded by addresses; it has read 0.96x..1.11x for one
    binary today).
184. No alignment pad in a function that only tail-calls
    (`PLIRON_X64_TAILLEAF`, x86-64, default on for an x86-64 build that
    does not target Windows since 2026-12-15, `=0` off;
    `src/isa/x64/abi.rs` `compute_frame_layout`, `pliron_x64_tailleaf`).
    Without a frame pointer (`PLIRON_OMIT_FP`) a function that calls carries
    the 8 bytes that make `%rsp` 16-aligned at its call sites; the pad was
    added for any `FunctionCalls` other than `None`. A `TailOnly` function
    has freed its frame when it jumps, so the callee starts on the stack
    this function was entered with, exactly as after a `jmp` in a leaf.
    With the knob a `TailOnly` function whose frame would hold nothing but
    the pad (no slots, no saves, no outgoing arguments) gets none, so it
    has no frame at all. One that has a frame keeps the pad: the clobber
    area stays where the comment above the code wants it, and dropping the
    pad there too changed no function of the appbench build.

    What it removes: `sub $8, %rsp` at entry and `add $8, %rsp` ahead of
    every exit of functions that only forward: the allocator shims
    (`__rust_alloc` -> `__rdl_alloc` and the other three, which
    `codegen_allocator` builds as functions and `sibcall` turns into tail
    calls; `src/asm.rs` `alloc_shim_jump` writes them as one branch for
    aarch64 only), `fmt` forwarders, drop glue that ends in a tail call.
    Executed pairs before: 0.51% of toml_roundtrip's instructions, 0.45%
    of serde_json's, about 0.8% of syn_parse's
    (`/root/appbench-carb-x64/prof/tailpad.py`).

    Linux appbench, exact instructions against LLVM (min of 7), default ->
    knob: syn_parse 1.0660x -> 1.0535x, toml_roundtrip 1.1094x -> 1.1027x,
    serde_json 0.9913x -> 0.9864x, regex_search 1.0351x -> 1.0350x,
    flate2_deflate, sha256 and tiny_skia_2d equal (hashbrown_100k's count
    follows the binary's layout, see the history note). 423 functions
    differ, 406 instructions of code fewer; adjacent `sub $8; add $8` pairs
    70 -> 1 (LLVM's binary: 1). Cycles on the i7-7700, geomean of five
    tables: 1.0001x -> 0.9960x, 1.0003x -> 0.9994x, 1.0001x -> 0.9979x,
    0.9994x -> 0.9983x, 0.9990x -> 0.9986x; with `PLIRON_X64_JCCALIGN=1` on
    both sides 0.9649x -> 0.9619x and 0.9628x -> 0.9622x. The pairs are
    stack-engine uops, so the cycle gain is smaller than the instruction
    gain, and single rows move with placement as in every table of this
    host (sha256, whose instruction count is the same to five digits,
    reads 0.970x -> 0.979x).

    Windows (i7-12700K, median of 11, ten tables on a quiet host, default
    -> knob): syn_parse better in all ten (0.981x -> 0.975x, 0.984x ->
    0.974x, 0.986x -> 0.979x, 0.980x -> 0.975x, 0.987x -> 0.980x, 0.990x
    -> 0.983x, 0.982x -> 0.975x, 0.992x -> 0.984x, 0.981x -> 0.975x,
    0.984x -> 0.972x); tiny_skia_2d slower in nine (0.951x -> 0.954x,
    0.945x -> 0.974x, 0.945x -> 0.977x, 0.949x -> 0.981x, 0.950x ->
    0.944x, 0.969x -> 0.982x, 0.947x -> 0.957x, 0.963x -> 0.979x, 0.934x
    -> 0.964x, 0.960x -> 0.984x); regex_search, which executes no pad,
    slower in ten by 0.1..1.1%; toml_roundtrip better in six; geomean
    equal (five tables better, five worse). A build that drops the pad
    only outside the internal `tail` convention reads tiny_skia_2d as the
    default does (0.968x, 0.939x, 0.960x against 0.963x, 0.934x, 0.960x),
    loses syn_parse's gain and reads regex_search 2.5% slower, with none
    of regex's code changed: single workloads move by that much with
    layout on this host too, and #185 moves tiny_skia_2d by as much
    without touching its code. Not a Windows default on this evidence;
    whether tiny-skia's stage functions are slower without the pad or
    only placed worse is open.

    Test `tail_only_function_has_no_alignment_pad`
    (`pliron-clif-opt/tests/carbon_x64_parity.rs`: a function that
    tail-calls on one path and returns on the other moves `%rsp` twice
    without the knob and not at all with it; one that also makes a regular
    call keeps its pad). Linux gate with the knob set: the five failures of
    the plain tree and no other.

185. The address of an access through `select c, 0, p` is `p`
    (`PLIRON_NULLSEL`, x86-64 compile path, default on for an x86-64 build
    since 2026-12-14, `=0` off;
    `src/context.rs` `null_select_addr`, called from `optimize` ahead of
    the compile-path egraph). A `notrap` load or store says it cannot
    fault; address 0 plus an offset inside the first page is never mapped;
    so where the access runs `c` did not pick the null arm. LLVM's
    instcombine has the rule for loads (`load (select c, null, p)`).

    Where it comes from: `unwrap_unchecked` on an `Option<&T>`. A slice
    iterator's `next` is `if ptr == end { None } else { Some(ptr) }`; the
    pipeline drops the unreachable `None` arm and the value stays `select
    (ptr == end), 0, ptr`. `str::chars` reads every continuation byte of a
    multi-byte character that way (`next_code_point`), so every function
    that iterates characters kept a zero register and the compare's
    operands live for `cmov`s that decide nothing. syn's `peek_punct`, a
    leaf, pushed six callee-saved registers (LLVM: two), 12 of its 39
    instructions a call; it pushes three with the knob. The pipeline has
    the same fold for wasm only (`PLIRON_UNREACH_PHI`, `pipeline.rs`
    `let phi = wasm && ..`, not timed on native).

    Rule: one scan collects `notrap` loads and stores with an offset in
    `0..4096` whose address is a select with an `iconst 0` arm; a second
    counts the other uses of those selects; the address becomes the other
    arm only when the select has no use left, so it and its compare are
    not lowered. A select that a branch still tests stays the address: the
    first version rewrote those too and the pointer became a second live
    value next to the select (toml_edit's `Map<Filter<indexmap::Iter>>::
    next` took a callee-saved register: toml_roundtrip and serde_json
    +0.03% instructions). Also measured and left out: deciding every
    other select on `c` that the access dominates (the iterator's `ptr =
    if ptr == end { ptr } else { ptr + 1 }`): 18 more functions, syn_parse
    1.0537x -> 1.0539x.

    Linux appbench, exact instructions against LLVM (min of 7), default ->
    knob: syn_parse 1.0660x -> 1.0537x, regex_search 1.0351x -> 1.0334x,
    serde_json, toml_roundtrip, flate2_deflate, sha256 and tiny_skia_2d
    equal. 70 functions differ (proc_macro2, syn, regex-automata's
    `is_word_*`), 764 instructions of code fewer, `cmov`s in the binary
    7626 -> 7302. 8/8 results equal to LLVM's. Windows (median of 11,
    seven tables): syn_parse 0.981x -> 0.983x, 0.984x -> 0.984x, 0.986x
    -> 0.982x, 0.980x -> 0.979x, 0.992x -> 0.989x, 0.981x -> 0.984x,
    0.984x -> 0.978x: the instructions that go are pushes, pops and
    `cmov`s off the critical path. tiny_skia_2d reads slower in six of
    the seven (0.951x -> 0.956x, 0.945x -> 0.986x, 0.945x -> 0.986x,
    0.949x -> 0.977x, 0.963x -> 0.963x, 0.934x -> 0.947x, 0.960x ->
    0.969x) although none of the 70 functions is tiny-skia's: the default
    build's layout is a good one for that workload on that host, and a
    change anywhere ahead of it loses it (#184 has the same row).

    Test `null_select_address_is_the_other_arm` (a load and a store
    through such selects lose both `cmov`s; an access that may trap, one
    8192 bytes past the pointer, a select without a null arm and a select
    with another use keep theirs). Linux gate with the knob set: the five
    failures of the plain tree and no other.

186. The shrink-wrap region returns its own copy of the `sret` pointer
    (`PLIRON_SW_SRET`, x86-64, default on for an x86-64 build since
    2026-12-14, `=0` off; `src/context.rs`
    `shrink_split`, `src/machinst/lower.rs` `gen_return`,
    `src/machinst/vcode.rs` `PLIRON_SPLIT_SRET`). x86-64 hands the
    struct-return pointer back in `%rax`. `Lower` took the register of the
    `sret` parameter once (`sret_reg`) and every `return` read it, so the
    parameter was live from the entry to every return, across every call
    of the function. `shrink_split` (#84) replaces the values live into
    the save block `S` by parameters of `S` so that nothing in an earlier
    block needs a callee-saved register; the `return`s were outside its
    reach, the `sret` parameter kept its callee-saved register from the
    entry on, and the saves stayed at the entry: no struct-returning
    function was shrink-wrapped.

    With the knob the `sret` parameter is one of `S`'s live-ins whenever
    the region contains a `return` (it counts against
    `PLIRON_SHRINKWRAP_MAXLIVEIN` like any other), `shrink_split` records
    `S`'s copy and the region's blocks in the thread-local, and
    `gen_return` uses the copy's register for a `return` in one of those
    blocks, after checking that the copy is still a block parameter.
    Returns outside the region read the parameter as before. The
    thread-local is cleared where `PLIRON_SPLIT_BLOCK` is.

    proc_macro2's `token_stream::IntoIter::next` (`match self { Compiler
    (..) => call.., Fallback(it) => it.next() }`, the second arm a copy of
    four words): `push` x5, `sub $0x20, %rsp` and their undo on the path
    without a call, 28 instructions a call -> 16, the path now `test; je;
    ..; mov %rdi, %rax; ret`. Linux appbench, exact instructions against
    LLVM (min of 7): syn_parse 1.0664x -> 1.0618x, toml_roundtrip 1.1094x
    -> 1.1091x, the rest equal; 19 functions differ, 121 instructions of
    code fewer. `PLIRON_SHRINKWRAP_MAXLIVEIN=4` with it: 52 more
    functions, flate2_deflate 1.0048x -> 1.0108x: stays 3. Windows: no
    effect, shrink-wrapping is off there (`UNWIND_INFO` wants one linear
    prologue).

    Test `shrink_wrap_region_returns_its_own_copy_of_the_sret_pointer`
    (frame instructions ahead of the first branch: at least one without
    the knob, none with it; the calling side still pushes). Linux gate
    with the three knobs of #184..#186 set: the five failures of the
    plain tree and no other.

    The default flips of #184..#186, checked. #185 and #186 read
    `pliron_x64_knob`; #184's default is an x86-64 build that does not
    target Windows (`PLIRON_TARGET_WINDOWS`, set by `Context::optimize`)
    since its Windows table did not resolve a win. Linux: the default
    build of the eight-program
    appbench with `PLIRON_X64_TAILLEAF=0` is syn_parse 1.0664x -> 1.0495x,
    toml_roundtrip 1.1094x -> 1.1091x, regex_search 1.0351x -> 1.0334x
    exact instructions against LLVM, the other four fixed-count workloads
    equal, 8/8 results equal to LLVM's; with `PLIRON_NULLSEL=0` as well it
    is byte-identical to the opt-in `PLIRON_SW_SRET=1` build, and with
    all three `=0` to the build before #184. Gate on the flipped tree: the
    five failures of the plain tree and no other.

## `PLIRON_ELABKEEP_LD` (opt-in `=1`): `readonly can_move` i8/i16 loads keep their hoist (2026-12-15)

`src/egraph/elaborate.rs` (`elab_keep_ld_on`, `keep_ld_inst`, a `keep_ld`
argument to `keep_out_of_loop`): a `readonly can_move notrap` `load`
whose result is i8 or i16 keeps the out-of-loop position the pipeline
gave it even when its address operand has other uses inside the loop —
the operand-use veto that `ELABKEEP` applies to rematerializable pure
insts. Regalloc cannot rematerialize a load, so sinking it under the
veto trades a hoisted flag for a per-iteration reload; a kept i8 result
spills to one stack byte and tests in the loop as a fused `testb
slot(%rsp)` — the same shape LLVM gives invariant flags (regex-automata
PikeVM `search_imp`'s per-position `input.get_earliest()` check: three
instructions — reload the `input` pointer, `testb 0x28(%reg)`, branch —
become LLVM's two). The i8/i16 bound is the trade: a wider kept value's
live-across-loop range spills *other* registers — the same function kept
a `v2+8` i64 field and paid +90 in-loop instructions for it. Linux
appbench exact instructions vs LLVM (min of 3-5): regex_search 1.0334x
unchanged (the flag shape fixed, net neutral — the saved reload is spent
on pressure elsewhere), the other fixed-count workloads unchanged,
8/8 results equal to LLVM's.

## `PLIRON_EMITCSE` (default on, `=0` off): emit-order redundant-reload CSE after EDGEHOIST (2026-12-17)

`src/machinst/vcode.rs` (`out_mirror`/`poison_entry`/`mirror_dead`, in the
emission loop): a deletion-only "which preg already mirrors which spill
slot" scan over each block's final `items` stream, in emission order.
The regalloc-level cleanup passes (`reload_cse`/SPILLCSE, ra2 POSTOPT)
see edits in CFG position — an edge move lives "inside" its edge block —
but EDGEHOIST splices a pure-move+jump edge block's moves ahead of the
shared conditional and retargets the branch at the edge's destination.
On the emitted stream those hoisted loads therefore run on BOTH exits of
the branch, which makes the fallthrough successor's own head reloads of
the same slots into the same pregs dead — a shape no earlier pass can
see because it only exists after the hoist. regex-automata `PikeVM::
search_imp`: `EH b902 e=Block(903) h=907` hoists `stack26->p2i,
stack31->p6i, stack32->p7i`; the fallthrough block b904's head reloads
the same three. A CFG-aware scanner over the disassembly counted 7 such
sites in `search_imp` with `PLIRON_EMITCSE=0`, 0 with `=1`.

Soundness: `mirror[preg] = slot` facts cross a block boundary only along
a proven sole entry — one CFG pred already emitted (a not-yet-emitted
pred has no `out_mirror`), no EDGEMERGE/BJALIAS label-alias entries
(`canon_dups`), no indirect-branch targets, not the stack-switch save
block, and not `poison_entry` — the set of blocks that may gain an
emitted in-edge the vcode CFG does not list: an EDGEHOIST retarget
destination (any eligible edge-block's jump target; the frequency veto
and bisects only shrink the set) or a successor of a TAILDUP-eligible
block (a spliced copy replays its terminator's edges). Within a block a
`slot -> preg` move whose preg already mirrors the slot is suppressed,
a `preg -> slot` store of identical content likewise; preg defs and
call clobbers kill a preg's fact, an `Any`-constraint stack def and a
store to a slot kill every mirror of that slot. The scan applies a
terminator's own defs/clobbers (they run on every out-edge) and stops —
the items after the first terminator are edge-specific moves or
TAILDUP-spliced tails and are not part of the exit state.

Measurements (Linux x86-64, `clif-check codegen`): regex_automata corpus
-406 insts / -21.5k weighted over 2812 fns (`search_imp` 3891 -> 3878),
no new compile failures. A multi-pred meet extension (seed a block entry
from the intersection of all emitted predecessors' exit mirrors) was
measured and rejected: on the x86-64 std corpus 132 multi-pred blocks
seeded (106 empty, 26 one-fact), 578 refused on an unemitted
predecessor, and zero additional suppressions — insts identical to
`=1`. The surviving facts describe pregs already holding the slot's
content on every in-edge, the state where the consumer reads the preg
and never re-reads the slot; verdict in
`docs/history/2026-12-15-emitcse-multipred-verdict.md`. The 8-program
appbench built once per side of
the knob: 8/8 result checksums identical, exact retired instructions
`regex_search` -5.49M, `hashbrown_100k` -0.76M (-0.77%), `syn_parse`
-0.63M, `toml_roundtrip` -0.51M, the other four smaller. aarch64
`histogram_combine` stack accesses 79 -> 75.

Also here: the `PLIRON_RA2_EDITS` dump in `src/machinst/compile.rs` no
longer indexes `inst_operands`/`inst_allocs` for an edit whose
`ProgPoint` sits past the last inst (edge-position edits at end of
function) — it was panic-prone instrumentation, now guarded.

---

`Layout` serde round-trips `unlikely`/`prof` (2026-12-18). The
hand-written `Serialize`/`Deserialize` for `Layout` carried block
order, cold flags and instructions but dropped the two PLIRON side
tables — the per-block `brif` unlikely-arm hint (`brhint`) and the
profile count — both read by block placement during emission. Any
consumer of a serialized `Function` (the pliron pipeline cache above
all) replayed a body byte-identical in every covered way yet missing
its branch hints, and the backend placed/inverted blocks differently:
a cache hit compiled the same CLIF to different machine code than a
fresh compile (observed on regex-syntax `grow_amortized`: 348 vs 372
bytes, inverted `cbz`/`cbnz`, merged vs duplicated epilogues). The
probe trail is worth keeping in mind: the loss was invisible to every
serde-covered hash exactly because serde skipped the fields — a
round-trip byte comparison proves nothing about fields serialization
never writes.

---

AArch64 `PLIRON_X16_MAXFRAME=256` and `PLIRON_SLOT_VECALIGN=1` (2026-12-19;
`=0` off for either). With `PLIRON_X16=1` alone, large frames with
unaligned or far `I8X16` stack accesses bracket every address computation
with `str x16, [sp, #-0x10]!` / `add x16, sp, #off` / `ldr q` /
`ldr x16, [sp], #0x10` (1,606 pairs in `syn`, 91.3% on `off % 16 == 8`;
818 in `regex-automata`, 85.0%). Two changes eliminate the bulk of them
while keeping `x16` allocatable on small frames:

- `regs::x16_reserved_for_frame(stackslots_size)` (`isa/aarch64/inst/regs.rs`,
  `abi.rs`, `inst/emit.rs`) reserves `x16` whenever `stackslots_size`
  exceeds `PLIRON_X16_MAXFRAME` (default `256`, `=0` off). Both
  `get_machine_env_calls` and `mem_finalize` consult the same predicate
  so they cannot disagree.
- `ABIMachineSpec::vec_align_slots()` (`machinst/abi.rs`, defaulted `false`,
  overridden only on `aarch64` via `regs::slot_vecalign_on()`) aligns
  sized stack slots >= 16 B to 16 B when `PLIRON_SLOT_VECALIGN` is not `0`
  (default on), so `I8X16` memcpy chunks hit scaled `ldr q`/`str q,
  [sp, #uimm12]` instead of scratch-register address computation.

Measured on AArch64 `ctime-v2` (release dylib, on top of
`PLIRON_LICM_PROMOTE_MAXEXITS=4`): `2,730,069 -> 2,705,465 B`
(`-24,604 B`, `-0.90%`), `kernels +0 B`, `syn -13,516 B (-1.28%)`,
`regex-automata -7,536 B`, `regex-syntax -2,288 B`, `aho-corasick
-1,072 B`, `gimli -192 B`; `harness/frames.py` `STK` `48,144 -> 48,592 B`
vs LLVM `49,312 B` (`0.985x`). Regression test:
`pliron-clif-opt/tests/x16_maxframe.rs`.

---

AArch64 `PLIRON_X16_BASECACHE` (2026-12-19; opt-in `=1`, then default on
`=0` off). Even with `PLIRON_X16_MAXFRAME=256` and `PLIRON_SLOT_VECALIGN=1`,
every `off % 16 == 8` `I8X16` stack access past `255` (e.g. enum payloads
after an 8-byte tag) still emitted `add x16, sp, #off; ldr/str q, [x16]`
(`1,464` in `syn`, `351` in `regex-automata`). When `x16` is reserved in a
function (`x16_reserved_for_frame`), `mem_finalize` now computes
`x16 = sp + rem` (`rem = off % access_ty.bytes()`, i.e. `sp + 8` for
`I8X16`), caches that base in `EmitState::x16_sp_base` across the block
(cleared on `on_new_block`, island emission, shared epilogue labels,
non-basecache `x16` writes in `mem_finalize`, and any instruction outside
`Inst::preserves_x16_sp()`), and indexes subsequent accesses via scaled
`[x16, #(off - rem)]`. `pair_amode` + `FpuLoadP128`/`FpuStoreP128` also
fuse adjacent `off % 16 == 8` `I8X16` stack pairs into `ldp`/`stp q,
[x16, #(off - 8)]` (emitting `add x16, sp, #8` lazily when uncached).
Hooks: `MachInstEmitState::on_inst_emitted` (`machinst/mod.rs`, `vcode.rs`).

Measured on AArch64 native objects (5 non-stub `ctime-v2` crates,
`-C codegen-units=1`, debug dylib): **`-10,480 B` (`-0.60%`)**, 0
regressions — `syn -8,000 B (-1.07%)` (`add x16, sp` `1,579 -> 556`,
`ldp/stp q,[x16]` `0 -> 981`), `regex-automata -1,584 B (-0.25%)`
(`396 -> 136`, `6 -> 152` pairs), `regex-syntax -896 B (-0.34%)`,
`kernels`/`gimli +0 B`. Verified by `crates.py --only
aho-corasick,regex-syntax,regex-automata` (`252/0`, `195/0`, `723/0`, 0
pliron-only) and `pliron-clif-opt/tests/x16_maxframe.rs`.

---

`PLIRON_VCONST_DEDUP` (2026-12-19; opt-in `=1`, then default on `=0` off;
all targets). `VCodeConstants::insert` (`machinst/vcode.rs`) deduplicated
`Pool`, `WellKnown`, and `U64` constants but pushed every
`VCodeConstantData::Generated` unconditionally (`vconst_from_immediate`,
`emit_u128_*_const`, x64 wide-vector masks). In `regex-automata`,
`PikeVM::search_imp` and `PikeVM::which_overlapping` each emitted 16
identical copies of the same 64-byte `ByteSet` literal inline in `__text`
(`2,640 B` -> `672 B` `<unknown>` bytes with dedup on). Adding
`generated_uses: HashMap<ConstantData, VCodeConstant>` keeps inserts O(1)
amortized and saves `-5,216 B` across the 5 non-stub native AArch64
`ctime-v2` crates (`-C codegen-units=1`, debug dylib, 0 regressions):
`regex-automata -2,848 B`, `syn -1,856 B`, `regex-syntax -512 B`,
`kernels`/`gimli +0 B`.

---

`PLIRON_PLACE_MERGE` (2026-12-19; opt-in `=1..5`, then default `5`, `=0`
off; all targets). In `machinst/placement.rs`, `better_pred` only deferred
a successor `s` when a single unplaced predecessor outweighed `tail -> s`
(`pw > w`). On multi-exit loops and switches (`write_toml_value`'s 12-way
escape merge `b21`, `miniz_oxide` `compress_inner`/`decompress_fast`), the
first exit grabbed `s` immediately and stranded the remaining sibling arms
after `s` with long backward jumps (`bwd` 34 vs LLVM 3 in `write_toml_value`,
50 vs 12 in `compress_inner`, 23 vs 10 in `decompress_fast`). Under
`PLIRON_PLACE_MERGE=5`:
- Defer `s` when the sum of its other unplaced non-back-edge in-region
  predecessors exceeds `w`, OR when any unplaced non-back-edge peer has
  weight `>= 0.25 * w` (`unplaced_max > 0.0`). Asymmetric 89/11 `if/else`
  diamonds (`0.11 < 0.2225`) remain un-deferred so the hot arm still falls
  through.
- In a single O(n) pass after `PLIRON_PLACEFIX`, when a contiguous run of
  non-empty, non-head single-successor blocks all jump to the immediately
  following merge `s`, swap the hottest non-fallen-into block into the last
  slot so it keeps the fallthrough edge.

Measured on x86-64 Linux (`big-vps`, `appbench`, 7 interleaved rounds vs
fresh LLVM, 8/8 exact checksums): geomean vs `01574690` (`m0`) **ins
`0.9987x`, cyc `0.9868x` (`-1.32%`), br `0.9932x`, bm `0.9504x`
(`-4.96%`), l1i `0.9985x`**, `text` segment **`4,761,138 -> 4,729,245 B`
(`-31,893 B`)**; geomean vs LLVM **ins `0.9935x`, cyc `0.9720x`, br
`1.0117x`, bm `0.9674x`** (`hashbrown_100k` `cyc 0.9957 -> 0.9553x`, `br
0.9972 -> 0.9474x`, `bm 1.1085 -> 0.9428x`; `flate2_deflate` `cyc 1.0590 ->
1.0388x`, `compress_inner` bwd `50 -> 18`; `write_toml_value` bwd `34 ->
12`; `decompress_fast` bwd `23 -> 7`; `regex_search` `ins 1.0294 ->
1.0279x`, `br 1.1077 -> 1.0994x`, `bm 1.0011 -> 0.9370x`, `cyc 0.9537 ->
0.9429x`). Regression: `pliron-clif-opt/tests/place_merge.rs`.

---

`mirror_dead` (`PLIRON_EMITCSE`) vs `dead_slots` / `PLIRON_DEADCONST` /
`PLIRON_XZRFOLD` (2026-12-19; unconditional correctness guard). In
`VCode::emit` (`machinst/vcode.rs`), `mirror_dead` recorded `mirror[r] = s`
for spill stores into `dead_slots` even though those stores are never
emitted (`vcode.rs:6718`). In `serde_json-1.0.154`'s
`BTreeMap::<Wrapper, i32>::deserialize`, `PLIRON_XZRFOLD` squashed an
intervening zero def of `x0` and rewrote its spill to `xzr -> stack1`,
allowing `mirror[x0] == stack4` to survive to a later rematerialized
reload `stack4 -> x0` (`mov x0, sp`), which `mirror_dead` dropped even
though `PLIRON_DEADCONST` had already squashed the original `mov x0, sp`
def (faulting at `0x1` in `IntoIter::next`). `mirror_dead` now ignores
`dead_slots` stores (`mirror.retain(|_, v| *v != s)`) and treats
`dead_slots` reloads as killing `r` (`mirror.remove(&r)`) without ever
suppressing them. Regression: `pliron-clif-opt/tests/repro_serde_json.rs`
(`tests/clif/serde_json_deadconst_xzrfold.clif`).

---

AArch64 vector lowering for `fmul` by element, `fmla` from
`splat(extractlane)`, and `f64x2` `insertlane` double-overwrite / swap
(2026-12-19; `fft_f64` parity):
- Added `Inst::VecFmulElem` (`FMUL (by element)`, `.2s`/`.4s`/`.2d`,
  non-destructive `rd = rn * rm[idx]`) and `lower_fmul` matching `splat`,
  `splat(extractlane)`, and single-lane broadcast `shuffle` (`inst.isle`,
  `inst/mod.rs`, `inst/emit.rs`, `lower.isle`).
- Extended `lower_fmla` to match `splat(extractlane(vec, n))` directly
  (`$F32X4`, `$F64X2`) so `fmla` reads `vec[n]` instead of `mov` + `vec[0]`.
- Added `insertlane` rules on `$F64X2`: swapping two extracted lanes
  (`v[1], v[0]`) lowers to a single `ext.16b v, v, #8`, and overwriting both
  lanes drops the initial zero-vector `mov.16b` copy and inserts directly into
  the lane-0 FP register (`mov.d v[1], v[0]`).
Regression: `pliron-clif-opt/tests/aarch64_vec_fft.rs`.

---

Placement empty-header `layout_cost` + `PLIRON_PLACE_IMPUTE=1`
(2026-12-19; `machinst/placement.rs`):
- In `layout_cost` (`PLIRON_PLACE_ROT=1`, opt-in), skip `empty[b]` blocks,
  compute fallthrough `next` as the first non-empty block in `order[i+1..]`,
  compare against `res[header]`, and skip rotations starting at an empty
  block so loops with jump-only headers (e.g. `pulldown-cmark`
  `scan_containers`) get accurate fallthrough credit.
- Added opt-in `PLIRON_PLACE_IMPUTE=1`: when `counts[b]` is known and exactly
  one successor lacks a count, impute it as `cap.saturating_sub(known)`
  instead of discarding all measured counts for the branch.
Regression: `pliron-clif-opt/tests/place_rot_empty.rs`.

---

AVX1-only 256-bit `ymm` lowering for float and bitwise/shuffle ops
(2026-12-19; x86-64 `fft_f64`):
- Lowered `fneg`/`fabs` on `$F32X8`/`$F64X4` to AVX1 `vxorps`/`vandps`/
  `vxorpd`/`vandpd` instead of AVX2 `vpxor`/`vpand` (`lower.isle`).
- Relaxed 256-bit `load`/`store` (`vmovups_ya`/`vmovups_yb`) from `use_avx2`
  to `has_avx`, matching the hardware encoding.
- Added lower-priority AVX1 fallbacks (keeping AVX2 rules higher priority)
  for 256-bit `band`/`bor`/`bxor`/`bitselect`/`select` (`vandpd`/`vorpd`/
  `vxorpd`/`vandnpd`), `x86_vperm2i128` (`vperm2f128_yi`), `splat` on
  `$F32X8`/`$F64X4`/`$I32X8`/`$I64X4` (`vpshufd` + `vinsertf128`), and
  gated `$I8X32`/`$I16X16` `splat` on `use_avx2`.
- Lowered `x86_vshufpd_imm` and `x86_vblendpd_imm` to AVX1 `vshufpd_yi` and
  `vblendpd_yi` (`external.rs` updated with the 8 float bitwise `_y` forms).
Regression: `pliron-clif-opt/tests/x64_avx1_ymm.rs`, `tests/simd_tf/main.rs`.

---

Guard `RELOADFOLD`/`TWOADDR` against `TAILDUP`-shared `InstIndex` aliasing
(2026-12-19; `machinst/vcode.rs`, `rust-compression` gzip miscompile):
- `PLIRON_TAILDUP` replays `td_items[T]`, which stores shared `InstIndex`es
  into `self.insts`, not cloned instructions. Added unconditional guards
  (`pos < td_copy_start && !block_is_td_source` in `PLIRON_X64_RELOADFOLD`,
  `k + 1 >= td_copy_start || block_is_td_source` in `PLIRON_X64_TWOADDR`) so
  neither spliced copies nor the source block mutate a shared `self.insts[ix]`
  in place.
- Adjusted `td_copy_start` when `RELOADFOLD` compacts folded edits at
  positions `< td_copy_start`.
Regression: `pliron-clif-opt/tests/x64_reloadfold_taildup.rs`.

---

Apply allocations to `TAILDUP`-spliced instructions unconditionally
(2026-12-19; `machinst/vcode.rs`, `pulldown-cmark` & `regex` aarch64 PGO miscompiles):
- Moving `apply_allocs` for `items[td_copy_start..]` unconditionally right
  after `PLIRON_TAILDUP` splices a copy (removing the duplicate loop that only
  ran inside `if I::SUPPORTS_RELOADFOLD && RELOADFOLD`, which is x86-64-only)
  ensures `preg_ops[ix.index()]` is populated before `PLIRON_EMITCSE` and
  `flags_dead_after` run. Previously, on `aarch64` (and on x86-64 with
  `PLIRON_X64_RELOADFOLD=0`), a `TAILDUP` source emitted later in `final_order`
  or skipped by `EDGEMERGE` left `preg_ops` empty, so `EMITCSE` kept stale
  `mirror[preg] = slot` entries across spliced writes and deleted live reloads
  or stores.
Regression: `pliron-clif-opt/tests/taildup_emitcse_allocs.rs`.

---

`PLIRON_EDGEMERGE_INST=1|2` (2026-12-19, default `2`, `0` = off; `machinst/mod.rs`,
`machinst/vcode.rs`, `isa/aarch64/inst/mod.rs`, `isa/x64/inst/mod.rs`):
- Extends `PLIRON_EDGEMERGE` from `Edit::Move`-only blocks to blocks of up to
  8 instructions whose non-branch ops are pure, side-effect-free insts keyed by
  `MachInst::pliron_edge_inst_key` (exact allocations + op fields + reloc
  target/offset/distance; no pretty-print hashing).
- AArch64: `LoadExtNameGot`, `LoadExtNameNear`, `MovWide`, `MovK`,
  `AluRRR(Orr, rn=zero_reg)`, `Nop0`/`Nop4`.
  x86-64: `LoadExtName`, `GprZeros`, `XmmZeros`, `movl_oi`, `movabsq_oi`.
- Mode `1` follows `PLIRON_EDGEMERGE` (`!in_loop` under `=3`); mode `2`
  additionally skips any block that breaks a fallthrough
  (`!prev_is_pred && next_is_not_succ && !in_loop`).
Regression: `pliron-clif-opt/tests/edgemerge_inst.rs`.

---

`PLIRON_EDGEMERGE` keys `Edit::Move` with its `PLIRON_REMAT` definition
(2026-12-20, unconditional correctness guard; `machinst/vcode.rs`):
- `EdgeItem::Move(from, to, remat_def)` now includes `Option<usize>` for the
  single-def instruction index that `PLIRON_REMAT` rematerializes at emission
  time via `Output::edit_vregs` (checking
  `self.insts[di].rematerialize(to).is_some()`, matching `remat_inst`).
- Previously `edge_merge_key` keyed edits only on `(from, to)`, allowing two
  edge blocks that both moved the same spill slot into the same register to
  share one canonical copy even when one edit was rematerialized to a
  different definition (or left as a plain reload). Emission then
  rematerialized the canonical block's `edit_vregs` entry for both paths,
  causing the `regex_search` miscompile (`regex-automata-0.4.19` `find_fwd`
  rematting `mov 0x30(%rsp), %r10` to `lea 0x180(%rsp), %r10` for an aliased
  edge block whose `stack6` held another value).
- See `docs/history/2026-12-20-edgemerge-remat.md`.

---

Accept 256-bit and 512-bit hex literals in `ConstantData::from_str`
(2026-12-19; `src/ir/constant.rs`):
- Raises the `cleaned.len()` cap in `ConstantData::from_str` from `32` (128-bit)
  to `128` (512-bit) so `clif-check` / `cranelift-reader` can round-trip 256-bit
  and 512-bit vector constants emitted by `ConstantData::fmt` (e.g. AVX
  `const0 = 0x<64 hex digits>` / `vconst.f64x4 const0` in `avx1_fma_f64_ops`).
Regression: `ir::constant::tests::parse_constant_data`,
`cranelift_reader::parser::tests::parse_wide_vector_constants`.

---

`PLIRON_X64_FMADDSUB` (2026-12-20, default on, `=0` = off; `isa/x64/inst.isle`,
`isa/x64/lower/isle.rs`, `isa/x64/lower.isle`):
- Lowers `x86_vblendpd_imm` over `bitcast(fma(a, b, c))` and
  `bitcast(fma(a, b, fneg(c)))` with imm `5` or `10` (under `has_avx && use_fma`)
  to `vfmaddsub213pd` / `vfmsubadd213pd` (cranelift-assembler-x64-meta patch 10).
- Cuts `vmovups; vfmadd213pd; vxorpd [rip]; vfmadd213pd; vblendpd` (5 insns)
  down to 1 instruction across all three `rustfft` AVX `f64` kernels
  (`fft_f64` 379.47M -> 337.33M insns, -11.1%).
Regression: `pliron-clif-opt/tests/x64_fmaddsub.rs`.

---

PGO-only default-on `PLIRON_PLACE_PIN` + `PLIRON_PLACE_ROT` and rotated-head
guard (2026-12-20; `src/machinst/placement.rs`):
- `PLIRON_PLACE_PIN`: default-on (`=0` disables); only activates when
  `counts.len() == n` (PGO builds only, zero non-PGO impact). Fixes the
  `1e-4` unpinned loop-scale explosion (`pulldown-cmark::parse::scan_containers`
  285M modelled blocks vs 26M pinned).
- `PLIRON_PLACE_ROT`: default-on when PGO counts are present (`=1` forces on
  non-PGO too, `=0` disables); non-PGO builds stay byte-identical (0/16 on
  `regex-automata` and `syn`).
- Rotation head guard: skips `rot[0]` when `has_counts && freq[rot[0]] < 0.5 * freq[h]`,
  preventing cold interior arms (e.g. `scan_containers` `b4`/`b12`) from being
  rotated ahead of the loop header.
- Verified on macOS 8-app heldout PGO (15 rounds): `pulldown-cmark`
  `pgo/pliron 0.920* -> 0.854*` (`-0.82%` ins), `rust-html-rewriter`
  `0.971* -> 0.961*` (`-1.18%` ins), geomean retired ins `0.9992x` vs off.

---

`PLIRON_PLACE_OPT` (2026-12-20, flipped default-on; `=0` off;
`src/machinst/placement.rs`):
- Changed `std::env::var("PLIRON_PLACE_OPT").as_deref() == Ok("1")` to
  `!= Ok("0")` (runs local search on finished placement order for functions
  with `<= MAX_OPT` (320) blocks, up to 3 passes).
- Removed dead `if !improved { break; }` immediately after `improved = true;`.
- Details and measurements: `docs/history/2026-12-20-ins-wall-paradox-attribution.md`.

---

`PLIRON_TBZ_SHL1` (2026-12-20, opt-in `=1`, default off;
`isa/aarch64/lower.isle`, `isa/aarch64/lower/isle.rs`):
- Lowers `brif ((x & (1 << b)) ==/!= 0)` on `i32`/`i64` (when the `band` has a
  single direct use) to `lsr x, b; tbz/tbnz #0` (2 insns, no pinned `#1`
  register) instead of `lsl #1, b; and; cbz/cbnz` (3 insns). Sound for all
  shift counts because `ishl` and `lsr` mask the shift count identically.
- Eliminates the `FixedBitSet` bit-test overhead in `petgraph`
  `dijkstra::with_dynamic_goal` and `toposort`.
Regression: `pliron-clif-opt/tests/tbz_shl1.rs`.

---

`PLIRON_UEXT32_CLEAN` (2026-12-20, opt-in `=1`, default off;
`isa/aarch64/lower.isle`, `isa/aarch64/lower/isle.rs`):
- Extends the coinductive `build_clean_blockparams` sweep to `i32` and adds
  `uextend_clean_i32` (for `uextend.i64` of `i32`): values produced by
  W-register-writing ops (`load.i32`, `uload8`/`uload16`/`uload32`,
  `iconst.i32` fitting `u32` or `-1`, `icmp`/`fcmp`, `uextend`, `black_box`,
  `band`/`bor`/`bxor`/`select` preserving cleanliness, `Uext` call returns,
  and clean blockparams) already have zero bits 32..63 and skip `mov w, w`.
  `ireduce.i32` is excluded (no-op leaves upper 32 bits dirty).
- Removes the redundant `mov w, w` at the top of `dijkstra::with_dynamic_goal`
  and the `mov w10, w24` before `cmp x10, x11` in `toposort`.
Regression: `pliron-clif-opt/tests/uext32_clean.rs`.

---

`DataFlowGraph::inst_values` fast path (2026-12-21, byte-identical;
`ir/dfg.rs`, `ir/instructions.rs`, `ir/exception_table.rs`):
- Replaces the 3-way nested `Chain<Copied<Iter>, FlatMap, FlatMap>` iterator
  (which triple-matched `InstructionData` across `inst_args`,
  `branch_destination`, and `exception_table` on every call) with a
  single-match `InstValues<'dfg>` iterator whose non-branching fast path
  yields `args` directly with zero branch/exception dispatch.
- Adds `BlockCall::raw_args` and `ExceptionTableData::items_slice` helpers.

---

`PLIRON_ALIGN_JMPFT` (2026-12-21, opt-in `=1`, default off;
`machinst/vcode.rs`, the loop-head alignment scan):
- The fallthrough skip that leaves a loop head unpadded when its layout
  predecessor branches conditionally into it from inside the loop also takes
  a predecessor whose only successor is the head (an in-loop latch placed
  right before it). Padding the head turned that fallthrough into a taken
  `b` on every trip; LLVM aligns a loop's first block in layout, not its
  header.
- `chars().filter(is_alphabetic).count()` (standalone, with
  `PLIRON_RANGEFOLD_EARLY=1`): 7.3M -> 4.9M cycles a run (LLVM 5.2M), two
  taken branches a letter -> one. Kernels (2 copies): instructions -0.6%
  (arrayvec, hashmap) to -1.8% (varint), but arrayvec +4.2% and hashmap
  +0.9% cycles: measured mixed, not a default.
- `=2` aligns that predecessor (the loop's first block in layout) instead
  of leaving the loop unaligned: standalone 4.7..4.9M cycles; kernels
  mostly placement, strwork +3.9% cycles. Also not a default.
Regression: `pliron-clif-opt/tests/align_jmpft.rs`.

Thread-local CFG/domtree/loop-analysis memo (2026-12-21, byte-identical;
`analysis_memo.rs`, `flowgraph.rs`, `dominator_tree.rs`,
`loop_analysis.rs`; off switch `PLIRON_ANMEMO=0`):
- `ControlFlowGraph::compute` keeps the raw edge list `(block, inst, dest)`
  in `visit_block_succs` order, with the block count and entry block, as
  the key of a per-thread memo of the last CFG, dominator tree and loop
  analysis built. A `compute` whose key equals the memo's (exact `Vec`
  equality, no hash) copies the memo's CFG; anything else rebuilds and
  replaces the memo. All three analyses are pure functions of this key.
- Each object carries the `tag` of the key generation it was built for
  (0: none, and `clear`/`recompute_block`/`compute_from_graph` reset it).
  `DominatorTree::compute` reuses only for a CFG tagged with the memo's
  generation and only after `edges_are(func, key)` holds for the function
  it is given (a CFG left stale by an edit is not trusted).
  `LoopAnalysis::compute` reuses only when the CFG and the tree both carry
  that generation and the block count matches.
- The CLIF pipeline's 63 step files build their own analyses (210
  `with_function` sites) and the compile path rebuilds them again; most of
  those builds see unchanged edges. regex-automata corpus `clif-check
  bench`: instructions -3.3%; std every 8th function -2.4%; whole
  regex-automata compile -1.6%. Objects of the 14 ctime inputs (92) and
  corpus vcode identical with the memo on and off. Test
  `pliron-clif-opt/tests/analysis_memo.rs` (memo against a fresh thread:
  hit, reordered `brif`, stale CFG, `recompute_block`).

i64 division by a constant kept on wasm (2026-12-21; `lib.rs`
`pliron_set_div64_keep`/`pliron_div64_keep`, `opts.rs`
`pliron_div64_magic_ok`, `opts/pliron.isle`, `opts/arithmetic.isle`;
knob `PLIRON_WASM_DIV64`, read by `pliron-clif-opt`):
- A per-thread flag the CLIF pipeline sets per function: on when the
  target has no one-instruction 64-bit multiply-high (`Target::mulhi64`
  false: wasm32) and the knob is on. While it is on, the general
  `udiv`/`sdiv`/`urem`/`srem` by an i64 constant rules of
  `arithmetic.isle` do not fire (the power-of-two and 32-bit rules do).
  `divconst` leaves the same divisions alone unless it can narrow them to
  i32.
- wasm has `i64.div_u`, and the magic multiply needs `umulhi.i64`, which
  the wasm emitter builds from four 32-bit products (about 60 ops a
  division). dragon's `format_exact` divides a bignum by 10^9 limb by
  limb, 113 steps a call (`div_2pow10`): strwork on wasm +8.2% -> +2.3%
  against LLVM (whose wasm backend keeps `i64.div_u` too), the other 15
  kernels unchanged. Test `pliron-clif-opt/tests/wasm_div64.rs`.

i32 division by a constant kept on wasm (2026-12-22; `lib.rs`
`pliron_set_div32_keep`/`pliron_div32_keep`, `opts.rs`
`pliron_div32_magic_ok`, `opts/pliron.isle`, `opts/arithmetic.isle`;
knob `PLIRON_WASM_DIV32`, read by `pliron-clif-opt`):
- The same per-thread flag for 32-bit and narrower types: while it is on,
  the six `apply_div_const_magic_u32`/`_s32` rules of `arithmetic.isle`
  (`udiv`/`sdiv`/`urem`/`srem` on `I32`, and the narrow `udiv`/`sdiv`)
  do not fire. The pipeline sets it on wasm only. wasm has
  `i32.div_u`/`i32.div_s` (one op; V8 reduces a constant divisor to the
  multiply itself); the expansion is about ten ops. Test
  `pliron-clif-opt/tests/wasm_div32.rs`.

x86-64 two-address float ops and `lea`-folded sums (2026-12-22; knobs
`PLIRON_X64_TWOADDR_F`, default on since 2026-12-22 (`=0` off), and
`PLIRON_X64_SUAMODE_LEA`, opt-in `=1`;
`isa/x64/lower.isle`, `isa/x64/lower/isle.rs`, `machinst/lower.rs`):
- `pliron_sse_unfolded_load`: the stock `(fmul $F64X2 (sinkable_load x)
  y) => (x64_mulpd y x)` swap (and its `fadd`/`F32X4` siblings) ties the
  destination to `y` so the load becomes the memory operand. Without AVX
  a 128-bit memory operand folds only when the load is `aligned`
  (`XmmMemAligned`), so an unaligned load is emitted as `movdqu` anyway
  and a `y` that lives on is copied first. A rule 3 keeps `x` tied when
  the load is not `aligned`, AVX is off and `y` is used again or defined
  in another block: appbench-ext `fft_f64`'s scaling loop
  `movdqu (p), a; movdqa c, t; mulpd a, t` -> `movdqu (p), a; mulpd c, a`.
- `pliron_tie_rhs`: rule 2 for `fadd`/`fmul` on `F32`/`F64`/`F32X4`/
  `F64X2` ties the destination to `y` when `y` is a non-constant value
  used only here and defined in this block and `x` lives on.
- `Lower::value_reg_use` / `has_reg_use`: `value_non_amode_use` less the
  uses as `iadd v, iconst` (`arg_is_lea_base`). `PLIRON_X64_SUAMODE`
  refuses to fold `v = a + b` into an access when `v` has a non-amode use;
  under `SUAMODE_LEA` the end test's `v + 8` does not count, because its
  own `lea 8(a, b)` folds `v`. num-bigint `montgomery`: one `lea` a limb
  fewer.
- `Lower::cur_inst_block`, `Lower::value_def_block`: helpers for the
  above.
Linux appbench exact instructions: `TWOADDR_F` fft_f64 -1.42%,
hashbrown_100k -0.63%, none worse, checksums equal; `SUAMODE_LEA`
bigint_modpow -3.53%, hashbrown_100k -0.77%, serde_json -0.28%,
regex_search +0.54% (PikeVM `search_imp`, not investigated).

`select` of a successor as a carry add on x86-64 (2026-12-22; knob
`PLIRON_X64_SELCARRY`, default on since 2026-12-22, `=0` off; `isa/x64/lower.isle`,
`isa/x64/lower/isle.rs` `pliron_succ`/`pliron_intcc_cf`):
- `select (icmp uCC a, b), x, y` with `y = x + 1` (`iadd x, 1`, or `x =
  b + k` and `y = b + (k + 1)`) lowers as `x + uextend(!c)`, and `select
  c, y, x` as `x + uextend(c)`, through the existing
  `iadd_uext_ucmp` `adc`/`sbb` rules (`ult`, `ugt`, `ule`, `uge` only:
  the codes `cmp` leaves in CF).
- `BinaryHeap::sift_down_to_bottom`'s `child += (data[child] <=
  data[child + 1]) as usize` reached lowering as `select (a <u b), 2i +
  1, 2i + 2`: three `lea`s and a `cmovb` against LLVM's `cmp; sbb $-1`.
  petgraph's dijkstra sift-down loop 13 -> 12 instructions. Linux
  appbench exact instructions: petgraph_alloc -0.74%, hashbrown_100k
  -0.57%, regex_search -0.16%, none worse, checksums equal.
- Test `pliron-clif-opt/tests/x64_selcarry.rs` (every unsigned code,
  both arm orders, `x`/`x + 1` and `b + 7`/`b + 8`, run on a value grid).

A loop step sinks to its first use where the egraph did not run
(2026-12-22; knob `PLIRON_STEPSINK=1`, opt-in; `context.rs`
`Context::step_sink`, after `lastuse_schedule`):
- In a block with parameter `p`, `s = p + k` (or `p - k`) that the block
  passes on an edge moves down to its first use when every read of `p`
  comes before that use. A read of `p` through `p * {1,2,4,8}`, `p <<
  {0..3}` or `base + p` counts at the last access that folds it into its
  addressing mode. `p` read past the block or handed on an edge: no move.
- The egraph's elaborator already places pure insts at their uses; a
  function `egraph_safe` refuses (a live `i128`: num-bigint's
  `mac_with_carry`, `u64 * u64 + u64 + u64` as `u128`) keeps rustc's
  order, `Range::next`'s `i + 1` at the top of the body. On x86-64 `i` is
  still read by the scaled accesses after it: `lea 1(%r), %r2` and a
  back-edge `mov %r2, %r`. Sunk, the step is in place.
- Test `pliron-clif-opt/tests/carbon_x64_parity.rs`
  `step_sink_moves_a_loop_step_below_its_folded_reads` (a reduced
  `add_mul_vvw` loop, 12 -> 11 instructions).

Function entry alignment only where a loop pad needs it (2026-12-22; knob
`PLIRON_FNALIGN_LOOPONLY=1`, opt-in, aarch64; `isa/aarch64/inst/mod.rs`
`function_alignment`, `machinst/vcode.rs` loop-head pad, `lib.rs`
`pliron_fnalign_looponly`):
- The preferred aarch64 function alignment is 4 instead of 16, and a
  16-byte loop-head pad asks for its alignment through the buffer's
  `min_alignment` (`require_alignment`), as wider pads already did. A
  function without a padded loop (or a constant pool, or the 64-byte line
  rule) starts wherever the previous one ended, as LLVM's aarch64 code
  does; one with a pad still starts on 16, so the pad still aligns.
- Default off: the default build is byte-identical (the pad's request
  equals the preferred 16).
- `__text` -25.0 KB on the eight sizgenus inputs (syn -10.4 KB,
  regex-automata -7.7 KB); speed in
  `docs/history/2026-12-22-native-siz-attack.md`. Stanza `fnalign`
  (every function holding a pad `nop` starts on 16; with the
  `require_alignment` change reverted, 8 padded functions of `tests/std`
  start off 16).

`egraph_safe` lets a scalar `i128` through (2026-12-22; knob
`PLIRON_EGSAFE_I128`, default on since 2026-12-22 together with
`PLIRON_MULHI_ONEUSE` and the pipeline's `POSTINC_NEZ`, `LOOPVERSION_UB`,
`RETEST_SEL`, `=0` off; `context.rs`; measurements in
`docs/history/2026-12-22-x64-appbench-ext-attrib.md` §12):
- The blanket skip (2026-10-14, after a panic in the stage2 build whose
  rule was never named) is conservatism, not a limit of the rules: the
  ISLE prelude's `ty_mask`/`ty_smin`/`ty_smax` panic above 64 bits, and
  every rule that uses them is guarded (`fits_in_64`, `ty_int`);
  `iconst` cannot be `i128`, so the `iconst_u ty` extractors never bind
  it. aarch64 std + clcg replay (`report --check`, `PLIRON_VERIFY=full`,
  41,140 functions): no panic, no mismatch.
- `ireduce` pushed through `iadd`/`isub`/`imul`/`ineg`/`bnot`/`band`/
  `bor`/`bxor` (`extends.isle`) takes a source wider than 64 bits only
  when the source has no other use (`pliron_reduce_push_ok`, `opts.rs`,
  unconditional). With an `i128` the narrow copy was extracted (it costs
  less than the wide op) while the wide value stayed live for its `isplit`
  high half: num-bigint's `montgomery` limb loop got an `imul` next to the
  `mulq` (+34% instructions). From 64 bits or less the narrow and wide ops
  cost the same and extraction keeps the shared one: no duplication there
  (checked on aarch64 and x86-64), so the rule is not a fix for 64-bit
  code. Byte-identical without the knob (no live `i128` reaches the
  egraph).
- Tests `pliron-clif-opt/tests/carbon_x64_parity.rs`
  `egsafe_i128_keeps_the_low_limb_on_the_wide_multiply` (fails without the
  guard) and `egsafe_i128_narrows_a_single_use_truncated_product` (fails
  with the guard at `fits_in_64` only).

The `a + k == b + k` cancels keep a loop test on a stepped register
(2026-12-22; knob `PLIRON_LFTR_KEEP`, default on for an x86-64 build
since 2026-12-22 through `pliron_x64_knob`, `=0` off, `=1` on any target; `opts/icmp.isle`,
`opts/cprop.isle`, `pliron_cmp_cancel_ok` in `opts.rs`):
- `eq`/`ne` of `a + k` and `b + k` (and `cprop`'s `x + K1 == y + K2`)
  is left alone when one side has another use and the other is used once
  and available in a block that strictly dominates the first's: the test
  `postinc_ne` puts on the stepped register against a hoisted `n + 1`.
  Cancelled, it saved only the hoisted add and kept `i` live next to
  `i + 1`: `lea 1(%i), %t; cmp %n, %i; mov %t, %i` on the back edge
  (aarch64 `add; cmp; mov`). Every function the egraph sees; montgomery
  met it once `PLIRON_EGSAFE_I128` let the egraph in.
- Test `pliron-clif-opt/tests/carbon_x64_parity.rs`
  `lftr_keep_leaves_the_loop_test_on_the_stepped_register` (one
  instruction fewer in the loop).

## `PLIRON_ARGREMAT` (default on for aarch64 and x86-64 since 2026-12-22, `=0` off, `=1` any target): rematerialize stack addresses and constants at each call

`Context::arg_remat` in `src/context.rs`, on the compile path after
`step_sink`. A call argument that is a `stack_addr` or a one-instruction
integer `iconst` with more than one use gets its own copy of the
defining instruction right before the call; an original left without
uses is removed. One shared `stack_addr` lived in a callee-saved
register across the calls in between and every call copied it into the
argument register (`add x20, sp, #K` once, `mov x8, x20` per call); LLVM
folds the frame index into each use (`add x8, sp, #K`). `=1` on any
target, `=0` off; unset, it is on for aarch64 and x86-64, where it was
measured. x86-64 Linux exact instructions (8-app + appbench-ext, `=1`
against the default): serde_json -0.441%, toml_roundtrip -0.199%,
syn_parse -0.134%, tiny_skia_2d -0.124%, lz4_roundtrip -0.077%,
hashbrown_100k +0.042% (accepted), `.text` -10.3 KB. Four genus crates -5,208 B
(regex-automata -3,744); held-out exact non-nop json -0.179%, html
-0.138%, blake3 -0.071%, compression +0.010%. Test
`pliron-clif-opt/tests/aarch64_argremat.rs`;
`docs/history/2026-12-22-siz-ra-moves.md`.

The open-coded `mulhi` rules take a single-use wide product only
(2026-12-22; knob `PLIRON_MULHI_ONEUSE`, default on since 2026-12-22,
`=0` off; `opts/arithmetic.isle`,
`pliron_mulhi_ok` in `opts.rs`):
- Upstream rewrites `ushr (imul (uextend x) (uextend y)), half` to
  `uextend (umulhi x y)` (and the `sshr`/`smulhi` form) whatever else reads
  the wide `imul`. When the same product's low half is read too (an
  `ireduce` or `ishl` of it: a `u64 x u64 -> u128` split), extraction
  keeps both the wide multiply and the new `umulhi`: two multiplies where
  there was one. Under `PLIRON_EGSAFE_I128` this cost wasm32's
  `__multi3` two `i64.mul` (6 -> 8) and aarch64's num-bigint-dig
  `montgomery` an `umulh` next to its `mul`/`umulh` pair.
- The rule now fires only when the `imul` eclass has one use
  (`pliron_eclass_single_use`, as `pliron_reduce_push_ok`).
- Test `pliron-clif-opt/tests/egraph_rules.rs`
  `mulhi_oneuse_keeps_a_shared_wide_product` (fails with the knob at 0).

## x64 wide `select` on a scalar condition (correctness, 2026-12-22)

(`src/isa/x64/lower.isle`, the 256-bit AVX/AVX2 and 512-bit `select`
rules next to `x64_fcmp_256`):
- These rules blend with a lane mask: `(c Xmm c)`, then `and`/`andn`/`or`.
  They matched every `select` of that width, so a scalar `i8` condition
  (a GPR) panicked "cannot construct Xmm from register vN with register
  class Int". clifpeep makes the shape out of `load (select c, p, q)`:
  `select c, (load p), (load q)` of `f32x8` in matrixmultiply 0.3.10's
  AVX/FMA sgemm kernels (nushell via polars, rapier via nalgebra).
- They now require the condition to be as wide as the result. A scalar
  condition goes to `lower_select`'s `XmmCmove`, whose `gen_move` already
  moves 256/512-bit registers whole (`vmovups`).
- Test `pliron-clif-opt/tests/x64_wide_select.rs` (x86-64 Linux host:
  runs the AVX1 and AVX2 code on all three condition values, compiles
  the 512-bit form). It fails without the change.

## aarch64 cryptographic extension ops (2026-12-22, `PLIRON_A64_CRYPTO`)

(`src/isa/aarch64/inst.isle` `VecCryptoOp`, `MInst.VecCrypto3`/`VecCrypto2`/
`VecCryptoPure`; `inst/mod.rs` operands, printing, `VecCryptoOp::base_word`;
`inst/emit.rs`; rules at the end of `lower.isle`):
- One instruction for each of the 19 `a64_*` CLIF ops (cranelift-codegen-meta):
  AESE/AESD/AESMC/AESIMC, SHA1C/P/M/H/SU0/SU1, SHA256H/H2/SU0/SU1,
  SHA512H/H2/SU0/SU1 and PMULL `Vd.1Q, Vn.1D, Vm.1D`. The destructive forms
  tie `rd` to their first operand (`reg_reuse_def`, as `VecRRRMod`); sha1c/p/m's
  scalar `e` and sha1h's operand go through `fmov s, w`.
- Before, `src/simd.rs` sent `llvm.aarch64.crypto.*` to `.word` stubs
  (`src/asm.rs`): a call per instruction, and stdarch's `sha2`/`sha3`
  wrappers never inlined (`OTHER` target feature). sha2's driver 5.83x ->
  1.51x LLVM's instructions, 2.45x -> 1.017x cycles.
- Test stanza `a64crypto` (every op against an ARM-pseudocode model, a
  SHA-256 compression loop; -O and -O0).

## aarch64 `bitselect` on 64-bit vectors (2026-12-22)

(`src/isa/aarch64/lower.isle`, next to the `ty_vec128` rule): `bsl Vd.8B`.
stdarch's `vtbx1_u8` is a `simd_select` on `uint8x8_t`; the backend had
no rule and failed with "should be implemented in ISLE". Stanza `a64tbl`.

## aarch64 `frinta` (2026-12-23, `PLIRON_A64_FRINTA`)

(`src/isa/aarch64/inst.isle` `FpuRoundMode.TiesAway32/64`; `inst/emit.rs`,
`inst/mod.rs` printing, `spec/fpu_round.isle` (rounding mode 4),
`inst/emit_tests.rs`; rules at the end of `lower.isle`): the `a64_frinta`
CLIF op (cranelift-codegen-meta) is one `frinta s/d`, C `round` (ties away
from zero). The backend called libm's `roundf`/`round` for `f32::round`
and `f64::round`, and the call spilled the caller's float registers
(image's `clamp_rgb_luma` and `horizontal_sample`). Stanza `frinta`.

`PLIRON_CINC` in loops (2026-12-23; item 117, `machinst/lower.rs`
`value_direct_use_count`): `iadd_cinc_for` tested the compare with
`value_has_multiple_uses`, the transitive use state, which marks every
producer under a multiply-used consumer. A loop counter `c += (a < b) as
usize` is passed on the back edge and read past the loop, so its compare
counted as multi-use and the rule never fired in a loop: that is why item
117 measured "no change". The test now counts the compare's direct uses.
core's `partition_lomuto_branchless_cyclic` (the `sort_unstable`
partition) gets `cinc` instead of `cset; add`: arrow exact 1.348x ->
1.321x, rayon 1.196x -> 1.139x, csv 1.102x -> 1.096x; held-out and the
other popular crates unchanged. Stanza `cinc` (1 `cinc` in its object
before, 20 after). Default on since 2026-12-23 (`PLIRON_CINC=0` off).

`PLIRON_BUMPHOIST_CURSOR=1` (2026-12-23, opt-in, measured mixed;
`context.rs`, `bump_cursor_steps`): `bump_hoist`'s phase 2 picks as the
kept value the first `iadd/isub p, k` in the header, even a plain address
(`p - 16` for `v[i - 1]`), and then rebuilds every later use of `p` as
`kept + 16`: two instructions a trip and no post-index fusion in core's
`partition_lomuto_branchless_cyclic`. Under the knob only a step that an
edge into the header passes back as an argument (the cursor's own bump)
qualifies. Sort repro (`(u32, i64)` by `.1`, 1<<20): 303.9M -> 286.9M
instructions (LLVM 254.9M); popular crates: httparse 1.4094x -> 1.4281x,
the other nine unchanged; held-out within noise. Not a default.

`PLIRON_EXITPOST` (2026-12-23, default on for an AArch64 build the same
day via `pliron_aarch64_knob`, `=0` off, `=1` on any target; `context.rs`, `exit_post`, last
of the post-egraph passes, after `amode_split`, which can sink a copy of
an in-loop value back into an exit block): a loop header parameter `p`
whose every back edge passes `a = p + c` (`c` constant, i32/i64), read in
a non-forwarder block outside the loop that `a`'s definition dominates,
is read there as `a - c`. Then `p` dies at the increment and shares
`a`'s register; before, the back edge paid a copy and the jump of its
split edge. rayon's `partition_in_blocks` swap loop was `b.ls exit; mov;
b top`, and LLVM rewrites exit values the same way. Dominance makes it
exact: from the last header visit, every path to the block passes `a`.
rayon 1.1388x -> 1.1179x; httparse 1.4094x -> 1.4187x, all of it
unconditional `b`s (a loop head moved onto a 64-byte line and the
preheader jumps over its pad; at `PLIRON_PLACE_PHASE` 36, 24 and 12 the
delta is +0.014% each, so placement), csv +0.05%. Held-out exact:
compression -0.32%, blind-sig -0.19%, html -0.07%, json -0.02%, none
worse. x86-64 was mixed (serde_json, petgraph +0.13%): opt-in there.

`PLIRON_NEGNOT` (2026-12-23, default on the same day, `=0` off; `opts/pliron.isle`): `-(x + 1)`
is `~x`, one `mvn` for `ptr.sub(i + 1)`'s scaled `-(i + 1)`. Upstream
has only the reverse rule. rayon 1.1388x -> 1.1129x (both knobs:
1.0918x); httparse, csv and the held-out programs unchanged, the wasm
bench module byte-identical. Test
`pliron-clif-opt/tests/aarch64_exitpost.rs`.

`scalar_to_vector` of a load, and `PLIRON_LDZEXT` (2026-12-23, default on the same day, `=0` off;
`isa/aarch64/lower.isle`, `inst.isle`, `lower/isle.rs` `ldzext_on`):
`scalar_to_vector.f32x4/f64x2/i16x8` of a sinkable little-endian
`load.f32/f64/i16` is `ldr s/d/h`, which zeroes the lanes above (was `ldr;
fmov`), for `slprec`'s row loads. Under `PLIRON_LDZEXT`,
`put_in_reg_zext32` of a plain `load.i8/i16` (lowered as `ldrb/ldrh`, which
zero-extend) is the loaded register, with no `uxtb/uxth`: the two-byte row
chunk was `ldrh; uxth; fmov`, because the egraph places the pure
`scalar_to_vector` after the row's other loads and a load cannot be sunk
past another load. Held-out flat (blind-sig +0.19%: its RNG/allocator
pattern), csv equal.

Spare egraph tables (2026-12-23, unconditional, output-neutral;
`scoped_hash_map.rs` `reset`/`spare`, `ctxhash.rs` `clear_reserve`,
`egraph/mod.rs` `GVN_SPARE`/`ELAB_SPARE`/`release_spares`,
`egraph/elaborate.rs`, `lib.rs` `pliron_release_spares`): the GVN map and
the elaborator's value map, each sized by the function's value count, come
from a per-thread spare and go back to it, so a function's egraph runs (the
pipeline's and the compile path's) reuse one table instead of faulting in
fresh pages each run (the backend's arenas purge freed extents at once).
The backend drops the spares at the end of each function job. Nothing
iterates either map, so the table's capacity cannot reach the output.
`docs/history/2026-12-23-table-reuse.md`.

`PLIRON_TSTMASK` (2026-12-23, default on for an AArch64 build the same day, `=0` off, `=1` any target; `opts/pliron.isle`, `opts.rs`
`pliron_tstmask`): `icmp eq|ne (ireduce.N (ushr x, k)), 0` is `icmp eq|ne
(band x, ((1 << N) - 1) << k), 0` when the shift and the truncation have no
other use, `x` is `i32`/`i64`, and on x86-64 the mask fits a sign-extended
imm32. httparse's unrolled `clz` tests each byte of a `u64`: `lsr; tst
#0xff; b.eq` becomes `and; cbnz` (LLVM: `tst #(0xff << 8k); b.ne`).
httparse exact 1.2510x -> 1.2195x; held-out html -0.046%, blind-sig
-0.03%, the rest within 450 instructions. Test
`pliron-clif-opt/tests/tstmask.rs`.

`PLIRON_VNOT` (2026-12-23, default on for an AArch64 build the same day, `=0` off, `=1` any target; `opts/pliron.isle`, `opts.rs`
`pliron_vnot_ones`): a 128-bit vector `x ^ vconst(all-ones)` is `bnot x`,
and `bnot (band a b)` is `bor (bnot a) (bnot b)`. Upstream turns only a
scalar `x ^ -1` into `bnot`. httparse's `vmvnq(vbicq(r, del))` then
extracts as `del | ~r`, one `orn`: five vector ops a 16-byte block as
LLVM's, was seven. httparse exact 1.2195x -> 1.1865x. Test
`pliron-clif-opt/tests/vnot.rs`.

Vector `a64_frinta` (2026-12-23; `inst.isle` `VecMisc2.Frinta`, `emit.rs`,
`mod.rs`, `lower.isle`): `frinta v.2s|4s|2d`, FRINTN's encoding with U set.
loopvec's lanes of C `round` under `PLIRON_VEC_NARROWLD` (image's luma
clamp). Encoding in `emit_tests.rs` (checked with llvm-mc).

## `BlockCall::args` with O(1) `nth` (2026-12-23, compile time, unconditional)

`ir/instructions.rs`: `args()` returns `BlockArgs`, a wrapper over the
argument slice iterator with `nth`/`nth_back`/`count`/`last` forwarded,
instead of `.iter().map(decode)`. std's `Map` has no `nth`, so the seventy
`bc.args(..).nth(k)` reads in pliron-clif-opt stepped through `k`
arguments (jumpthread's dead-param worklist was quadratic in a block's
parameter count). Same items, same order; test
`pliron-clif-opt/tests/blockargs_nth.rs`.

## aarch64 `movi` of a single-byte 32-bit lane: LSL before MSL (2026-12-23, unconditional)

`ASIMDMovModImm::maybe_from_u64` tried the shifting-ones (MSL) forms
first, so a 32-bit lane of `0x000000FF` (`splat 255`, a saturating
`f32 -> u8` clamp) became `movi v.4s, #0, msl #8`. Same value as
`movi v.4s, #0xff`, which LLVM emits, but valgrind's aarch64 decoder
raises SIGILL on it: image's vectorized luma loop could not be measured
under callgrind. A single non-zero byte now takes the LSL form; values
only MSL can encode (`0x0000MMFF`, `0x00MMFFFF` with `MM != 0`) still use it.

## `PLIRON_ELABKEEP_FC`: float constants keep their hoist (2026-12-23, default on since then, `=0` off)

`egraph/elaborate.rs`: `fconst_cost` prices an `f32const`/`f64const` on
aarch64 (1 for zero and `fmov` immediates, else the `movz`/`movk` chunks
plus the `fmov`), and `keep_c2` lets one of two or more instructions keep
the pipeline's out-of-loop placement under the knob, as `ELABKEEP_C2`
does for integer constants (`egraph/mod.rs` records its block). image's
per-pixel `clamp(t, 0.0, 255.0)` rebuilt 255.0 four times a pixel.

## aarch64 `uhadd` (2026-12-23, `PLIRON_A64_UHADD`, default on since then, `=0` off)

`inst.isle`/`emit.rs`/`mod.rs`: `VecALUOp::Uhadd` (`uhadd`, the halving
add with no rounding). `lower.isle`: `(a & b) + ((a ^ b) >> 1)` on a
128-bit vector of 8-, 16- or 32-bit lanes (either operand order of the
`iadd` and the `bxor`, priorities 90-93) is one `uhadd a, b`: the
overflow-free average `(a + b) / 2` that png's Avg filter writes as
`((a as u16 + b as u16) >> 1) as u8` and loopvec narrows to that form.
`a64_uhadd_on` reads `PLIRON_A64_UHADD != "0"` (lowering, not a step: not
in `stepcache::VENDOR_KNOBS`). Stanza `pngchunk` checks the instruction.

## aarch64 `ld3`/`ld4`/`st3`/`st4` (2026-12-23, `PLIRON_A64_LDN`, default on since then)

`inst.isle`: `VecLd3`/`VecLd4` (`rd1..rd4`, `rn`, `size`, `flags`, `base`)
and `VecSt3`/`VecSt4` (`rt1..rt4`, `rn`, `size`, `base`). `emit.rs`: the
multiple-structure encodings (`0x0C40_0000` load / `0x0C00_0000` store,
opcode `0b0100` for three registers and `0b0000` for four, `Q` = 1),
with a trap site for the load's flags. The registers must be consecutive,
which regalloc2 cannot ask for, so `get_operands` pins them:
`reg_fixed_def`/`reg_fixed_use` on `v{base}..v{base+n-1}`, `base` one of
16, 20, 24, 28 (caller-saved, no ABI argument). `lower/isle.rs`
`a64_ldn_base` ranks the structure op among those earlier in its block
(`16 + 4 * (k % 4)`), so neighbouring ops do not share a base and fight
over it; a store whose sources are consecutive results of one load, in
order (an RGBA -> RGB copy: `ld4` then `st3` of its first three), takes
that load's base and needs no move. Lowered by `a64_ld_n`/`a64_st_n`
(rules at the end of `lower.isle`) from the CLIF ops `a64_ld3` ..
`a64_st4`, which only pliron-clif-opt's late `ldn` step emits. The
alias analysis sees an op without the usual load/store format as a
fence, which is conservative.

## aarch64 vector `fcvtau` (2026-12-23, `PLIRON_A64_FCVTAU`, default on since then, `=0` off)

`VecMisc2::Fcvtau` (`fcvtau`, round to nearest with ties away from zero,
then convert unsigned with saturation). `lower.isle`: a vector
`fcvt_to_uint_sat` of a vector `a64_frinta` (32- or 64-bit lanes,
priority 2) is one `fcvtau` (`(x.round()) as u8` per lane in image's
luma conversion; NaN gives 0 either way). `a64_fcvtau_on` reads
`PLIRON_A64_FCVTAU != "0"` (lowering, not a step: not in
`stepcache::VENDOR_KNOBS`). Stanza `ldn` checks the instruction.

## aarch64 `uabd`/`sabd` (2026-12-24, `PLIRON_A64_UABD`, default on since then, `=0` off)

`inst.isle`/`emit.rs`/`mod.rs`: `VecALUOp::Uabd`/`Sabd` (three-same,
opcode `01110`, `U` = 1 / 0). `lower.isle`: on 128-bit vectors of 8-, 16-
or 32-bit lanes, `isub (umax a b) (umin a b)` (either operand order of the
`umin`; `smax`/`smin` for `sabd`, priorities 94-95) and the select form
`bitselect (a <u b | b >u a) (m - a) (m - b)` with `m = umax a b` (either
operand order, priorities 96-99: what loopvec emits for
`pa.max(pb) - pa.min(pb)` once the `min` became a select) are one
absolute difference. png's fpnge Paeth filter: 25 -> 15 instructions per
16 bytes, as LLVM's. `a64_uabd_on` reads `PLIRON_A64_UABD != "0"`
(lowering, not a step: not in `stepcache::VENDOR_KNOBS`). Stanza `uabd`.

## Canonical serialization of `MemFlagsSet` and `AliasRegionSet` (2026-12-25, unconditional)

`ir/memflags.rs`: both sets serialize as their ordered entity map alone
(`mem_flags`, `alias_regions`); `dedupe_map`, the reverse index, is rebuilt
on read (later entries replace earlier ones, as `insert` and `push` leave
it). It is a `std` `HashMap` (`RandomState`), and the derived `Serialize`
wrote it in iteration order, a different order in every process and for
every map. `Hash` and `PartialEq` already ignored it, but pliron-clif-opt's
step cache keys a function on its serialized stencil: a function with more
than one distinct `MemFlagsData` got a new pipe key on every compile and
missed the cache on every identical rebuild (ripgrep: about 125 of 2,767
functions a build, its largest generic copies, `-16.6G` instructions on a
warm rebuild with the fix). Not a knob: the serialized form is a cache
input, not a transform. Test `pliron-clif-opt/tests/memflags_canonical.rs`
(fails without the change). Upstream has the same order dependence in its
`incremental-cache` keys' serialized blobs.

## FASTCC set replay for the embedder's compile cache (2026-12-25, `PLIRON_CODECACHE`)

`machinst/abi.rs`: `PlironRegSet` derives `PartialEq`, `Eq`, `Hash` and,
under `enable-serde`, `Serialize`/`Deserialize` (regalloc2's `PRegSet`
already does). Three functions, exported from `lib.rs`:
`pliron_fastcc_written_peek` (the set the function compiled since
`pliron_fastcc_begin` recorded, without taking it), `pliron_fastcc_replay`
(record a set as `VCode::emit` would) and `pliron_fastcc_active` (whether
the thread is between `begin` and `end`). pliron-clif-opt's
`codecache` stores a compile's written set next to its code and replays
it on a hit, so the FASTCC phase sees the same sets whether a callee was
compiled or replayed. No change to what a compile does.

## aarch64 `pmull`/`pmull2` on vector lanes (2026-12-25, `PLIRON_A64_PMULL_LANE`, opt-in)

`isa/aarch64/lower.isle`, `inst.isle`, `inst/{mod,emit}.rs`,
`lower/isle.rs`: `VecCryptoOp::Pmull2_64` (`pmull2 vd.1q, vn.2d, vm.2d`,
base word `0x4ee0_e000`). Under the knob an `a64_pmull` whose operands are
`scalar_to_vector(extractlane(x, 0))` of 128-bit, 64-bit-lane vectors takes
`x` itself (`pmull` reads lane 0), and one whose operands are both lane-1
extracts is one `pmull2`. Without it `vmull_p64(vgetq_lane_u64(a, 1), ..)`
moved each lane to a general register and back (`fmov x, d; mov x, v.d[1];
fmov d, x`): crc32fast's fold step `pmull; pmull2; eor; eor` was 13
instructions. Test stanza `pmulllane` (clmul model, both lanes, mixed lanes,
scalar operands).

## aarch64 `uabdl`/`uabdl2` (2026-12-25, `PLIRON_A64_UABDL`, default on since then, `=0` off)

`isa/aarch64/lower.isle`, `inst.isle`, `inst/{mod,emit}.rs`,
`lower/isle.rs`: `VecRRRLongOp::Uabdl8/16/32` (three-different class,
opcode `0111`, U=1). Under the knob `iabs(isub(uwiden_low x, uwiden_low
y))` of `i16x8`/`i32x4`/`i64x2` is one `uabdl` from the narrow vectors, and
the `uwiden_high` pair one `uabdl2` (exact: the difference of two
zero-extended lanes and its magnitude fit the wide lane). png's Paeth
unfilter as `slprec` emits it computes `|a - c|` and `|b - c|` of widened
byte vectors, `ushll; ushll; sub; abs` each; with pliron-clif-opt's
`recassoc` the loop-carried chain goes from 8 dependent vector ops to 6.
`a64_uabdl_on` reads `PLIRON_A64_UABDL != "0"`. Test stanza `slprec`.

## aarch64 narrow add/sub reads an `ireduce`'s wide source (2026-12-25, `PLIRON_A64_NARROWADD`, default on since then, `=0` off)

`isa/aarch64/lower.isle` (`iadd_narrow_src`, `isub_narrow_src`, priority
25; `narrow_src`), `lower/isle.rs` (`a64_narrowadd_ok`): an `i8`/`i16`
`iadd`/`isub` with an `ireduce` operand of an `i32`/`i64` is a 32-bit
`add`/`sub` of the wide registers, not of the `uxtb`/`uxth` that the
`ireduce` rule materializes. The sum's low bits depend only on the
operands' low bits, and `wide_uext_clean` never calls an add clean, so a
reader of the narrow result extends it as before (a `uextend` folds into
the next add's `UXTB` operand). fdeflate's literal decode shifts its bit
buffer by `nbits + entry as u8` between dependent table lookups: `ldr;
uxtb; uxtb; add; lsr; and; ldr` per lookup, LLVM `ldr; add; lsr; and; ldr`.
Operands that are constants, shifts, multiplies or extensions keep their
own rules, and an `i8`/`i16` source is not read (png's `Avg`, `ireduce.i8
(ushr.i16 s, 1)`, is one `ubfx`; computing the `i16` shift alone costs
`uxth; lsr`). Test `pliron-clif-opt/tests/aarch64_narrowadd.rs`.

## Spill/reload runs sorted by slot (2026-12-25, `PLIRON_EDITPAIR_SORT`, default on since then, `=0` off)

`machinst/vcode.rs` (`pliron_epsort_runs`, called in emission ahead of
EMITCSE): `EDITPAIR` fuses only neighbouring spill or reload edits into
`stp`/`ldp`, and regalloc2 orders a call's spill group by its own
bookkeeping (ruzstd's `decode_sequences_without_rle`: `stur [sp, #0x50];
stur [sp, #0x30]; stur [sp, #0x60]; stur [sp, #0x20]; stur [sp, #0x58]`).
A run of consecutive spills to distinct slots, or of consecutive reloads
into distinct registers, has no dependence inside it, so it is sorted by
slot index and adjacent slots meet. Reg-reg moves, slot-to-slot moves and
instructions end a run; runs stop at `td_copy_start` and over 32 edits
stay. It must run before EMITCSE, whose `mirror_dead` holds item
positions (sorted after it, the wrong reload was dropped: regex and
brotli crashed). `pliron_epsort_selftest` (run by
`pliron-clif-opt/tests/editpair_sort.rs`) checks which runs move.

## FLAGDUP on aarch64 (2026-12-25, `PLIRON_A64_FLAGDUP`, default on since then, `=0` off)

`isa/aarch64/inst/mod.rs` (`flag_kind`): FLAGDUP, the emit-time elision of
a compare whose flags are still live (`machinst/vcode.rs`), was x64-only:
aarch64 kept the trait's default (`Other` for everything). A `cset` and a
`csel` on one `icmp`, or `icmp slt a, b` next to `icmp sge a, b`, are
lowered with a `cmp` each. driftsort's `bidirectional_merge` ran six
compares a trip where LLVM runs two (`cmp; cset; cmp; csel` per side).
`Cmp`: `cmp`/`cmn`/`tst` with register or immediate operand and the zero
register as destination, and `fcmp` (key: form, size, immediate encoding).
`Neutral`: what `nzcv_free` lists minus SP pre/post-indexed accesses
(prologue writebacks the stream's defs do not show), plus `csel`, `csinc`,
`csneg`, `cset`, `csetm`, `fcsel`. Everything else `Other`. The TAILDUP
pre-pass also reads `flag_kind` (a body with a `Cmp` is not copied).
`PLIRON_FLAGX` (the cross-block mode) was not measured on aarch64. Test
`pliron-clif-opt/tests/aarch64_flagdup.rs`.

## `x + (-y << k)` as `sub x, y, lsl k` (2026-12-25, `PLIRON_A64_NEGSHL`, default on since then, `=0` off)

`isa/aarch64/lower.isle` (`iadd_ineg_ishl_right`/`_left`, priorities
44/45), `lower/isle.rs` (`pliron_a64_negshl`): `p.wrapping_sub(b as usize)`
on 16-byte elements reaches the backend as `p + (-(uextend b) << 4)`:
`cset; neg; add lsl #4`, LLVM `cset; sub lsl #4` (or `csetm; add`). As an
egraph rule (`x + (-y << z) = x - (y << z)`, the mirror of upstream's) the
cheaper `isub` changed if-conversion: rayon's `partition_in_blocks` made
its block-end pointer steps branchless (+0.09%). Test
`pliron-clif-opt/tests/aarch64_negshl.rs`.

## The TLSDESC result in a free register (2026-12-25, `PLIRON_A64_TLSOUT`, default on since then, `=0` off)

`isa/aarch64/inst.isle` (`MInst.ElfTlsGetAddrOut`, a rule ahead of
`elf_tls_get_addr`), `inst/mod.rs` (operands: x0 a fixed def as before,
`out` a late def), `inst/emit.rs` (the last `add` writes `out`),
`lower/isle.rs` (`pliron_a64_tlsout`): the ELF TLSDESC sequence ended in
`add x0, x0, tmp`, its result fixed in x0, so a thread-local address
needed past a call took a `mov x20, x0` after it (tokio's `TaskIdGuard`,
coop budget and context accesses: 17 of its 40 sequences, 746k executions).
LLVM adds into the register it wants. Under the knob the `add` writes any
register but x0 and `tmp`; x0 stays the descriptor call's result (the
linker's TLSDESC relaxation only rewrites the first four instructions).
Test `pliron-clif-opt/tests/aarch64_tlsout.rs`.

## Shrink-wrapping the frame record (2026-12-25, `PLIRON_SHRINKWRAP_FRAME`, default `2` since then, `=0` off)

`machinst/vcode.rs` (`pliron_shrink_wrap` returns the split, emission at the
entry, the save block and the returns outside it), `machinst/abi.rs`
(`ABIMachineSpec::pliron_frame_setup_split`, `Callee::gen_return_bare`),
`isa/aarch64/abi.rs` (the split: everything ahead of `stp fp, lr, [sp,
#-16]!` stays at the entry). Shrink-wrapping (item 84) moved the callee
saves and the frame allocation to the save block but kept the frame record
at the entry, so an early return still ran `stp x29, x30; mov x29, sp ..
ldp x29, x30` (tokio's `<RestoreOnPending as Drop>::drop`, 560k calls,
440k of them return at once: LLVM's path is `ldrb; cbz; ret`). Under the
knob the frame record moves too, and a return outside the save block is a
bare `ret`. Every block the save block does not dominate is frame-free
already (it dominates each block that needs the frame); the split adds
that none of them may have fp or lr allocated (`PLIRON_X30`), no pointer
authentication (the entry signs lr), and no stack arguments (no callee pop
on the bare return). Unwind information is exact at every call, all under
the save block; as for the callee saves, a block laid out after the save
block that it does not dominate is described with the frame pushed (only
an asynchronous unwind there would read it). `=2` also takes functions
whose frame is the record alone (calls, no callee saves), which
`pliron_shrink_wrap` skipped as having nothing to move (`clobber_size == 0`
bail). Tests `pliron-clif-opt/tests/aarch64_swframe.rs` (`=1`),
`aarch64_swframe2.rs` (`=2`), stanza `shrinkwrap` (`unwind.rs`: a panic
below the save block).

## Shuffles without SSSE3 (2026-12-25, `PLIRON_X64_SSE2SHUF`, default on since then, `=0` off)

`isa/x64/lower.isle` (rules ahead of the generic `shuffle` lowering),
`lower/isle.rs` (`pliron_sse2shuf`, `pliron_rev_lhs/rhs/any`,
`pliron_rev_mask`): on x86-64 without SSSE3 (the baseline target) every
byte `shuffle` was two calls of the software `pshufb` helper
(`__cranelift_x86_pshufb`, 894 B) and a `por`, and each call clobbers
every vector register. A byte reverse of one source is now LLVM's SSE2
form (`punpcklbw`/`punpckhbw` with zero, `pshufd 0x4e; pshuflw 0x1b;
pshufhw 0x1b` per half, `packuswb`), a 16-bit lane reverse the three word
shuffles, and any other shuffle of one source (or one value twice) one
helper call. num-bigint .text -5.7 KB from the lowering (loopvec's
matching unroll rule another -6.2 KB). Test
`pliron-clif-opt/tests/x64_sse2shuf.rs` (JIT: no call, runs correctly).

## Constants out of line (2026-12-25, `PLIRON_X64_CONSTRO`, default on since then, `=0` off; x86-64 ELF)

`machinst/buffer.rs`, `lib.rs` (`pliron_set_consts_out`, set by the
backend for an x86-64 ELF target under the knob). `get_label_for_constant`
records the constant against a label it never binds and queues no island.
`should_apply_fixup` takes such a label at once. `handle_fixup` turns the
use into a `MachConstRef { offset, addend, constant }`, where the addend is
the label kind's own `patch` applied with label = use (for x64's
`JmpRel32` and its `-bytes_at_end` field). `finish` collects the distinct
constants into `const_pool` (bytes, alignment) in first-use order.
`MachBufferInner` serializes both fields, so the code cache replays them. The
consumer (vendored cranelift-object, `pliron_const_relocs`) places the pool
in `.rodata` and emits `R_X86_64_PC32`. `.text` -36.6 KB on the x86-64
8-app bench, with no instruction changed
(`docs/history/2026-12-25-x64-num-bigint.md` §10).

## `isb` inline (2026-12-25, `PLIRON_A64_ISB`)

`isa/aarch64/inst.isle` (`MInst.Isb`, `aarch64_isb`), `inst/emit.rs`
(`0xd5033fdf`), `inst/mod.rs` (no operands, `isb`), `lower.isle` (`(lower
(a64_isb))`), `alias_analysis.rs` (a memory fence, as the call it replaces
was). The CLIF op `a64_isb` is what pliron-clif-lower emits for
`llvm.aarch64.isb` (`core::hint::spin_loop`); it was a call to the
`__pliron_llvm_aarch64_isb` asm stub, so a function that might spin was a
non-leaf (tokio's `list::Rx::pop` saved ten registers on each of its 150k
calls for a spin it took 1.5k times).

## LL/SC loops in allocated registers (2026-12-25, `PLIRON_A64_ATOMFREE`)

`isa/aarch64/inst/mod.rs` (`aarch64_get_operands`, `pliron_a64_atomfree`),
`inst/emit.rs`. Without LSE (aarch64 Linux targets by default) an atomic RMW
or compare-exchange is the `AtomicRMWLoop`/`AtomicCASLoop` pseudo-instruction,
whose operands upstream pins to x24-x28 and whose emission hard-codes those
registers. All five are callee-saved, so any function with one atomic RMW
saved five registers and built a frame (tokio's `wake_by_val::DropRef` drop:
20 instructions for a `fetch_sub`, 9 without). Emission now reads the
allocated fields (x24-x28 themselves under the fixed constraints, so `=0`
emits the same bytes). Under the knob the operands are plain uses and early
defs: every def gets a register distinct from every use and from the other
defs, which is what the loop needs (`stlxr`'s status register must not be its
data or address register; the address and operand must survive a retry). The
128-bit loops keep their fixed registers (`casp` needs pairs). Stanza
`a64atomfree` (`-Ctarget-feature=-lse` on an aarch64 host).
Default on since 2026-12-25 (`PLIRON_A64_ATOMFREE=0` off): tokio exact
1.1737x -> 1.1113x, the other popular crates equal.

## Indexed frame bases stay hoisted (2026-12-25, `PLIRON_REMAT_SADDR_IDX`)

`src/egraph/elaborate.rs` (`remat_saddr_idx_on`, `maybe_remat_arg`'s new
`idx_add` argument, computed at the pure-instruction call site). A
`stack_addr` (rematerialized per use block by `PLIRON_REMAT_SADDR`) whose
consumer is an `iadd` of two computed values (`slot + (i << 3)`) is priced
like a two-instruction constant by the loop rules: it is not cloned into a
deeper loop even when that loop calls (`PLIRON_REMATCALL`'s exception). A
hoisted base lets the access add the index to a register; a clone costs the
frame `add` (two instructions past 4 KiB) every trip. zstd's
`compress_block` histogram loop (845k trips, a call in each) ran `mov x16,
#0x4080; add x2, sp, x16; add x0, x2, x0, lsl #3` per byte. Direct loads
and stores of a slot are untouched (they fold `[sp, #off]`). Test
`pliron-clif-opt/tests/aarch64_remat_saddr_idx.rs`. Default on for an AArch64
build since 2026-12-25 (`pliron_aarch64_knob`; `=0` off, `=1` any target):
zstd exact 1.1245x -> 1.1207x.

## x86-64 `and`/`blsr` ZF flag-fusion (2026-12-25, `PLIRON_X64_ANDZF`)

`isa/x64/inst.isle` (`x64_and_raw`, `x64_and_with_flags_paired`,
`x64_blsr_with_flags_paired`, `is_nonzero` rules 7–10),
`isa/x64/lower/isle.rs` (`pliron_x64_andzf_ok`). When a 32/64-bit `band`
(including BMI1 `blsr`, HD §2-1 / §5-2) is both tested against zero and used
again in the same block (e.g. `while (x &= x - 1) != 0`), emit `blsr` or
`and` directly as the ZF flag producer with
`produces_flags_opportunistic_def` so the separate value def is skipped and
no redundant `test` (or dead `lea -1`) is emitted. Narrow `i8`/`i16` forms
are excluded because widened `andl`/`blsrl` can reflect dirty upper bits in
ZF. Single-use `band` values stay on `is_nonzero_band` (`test`/`bt`). Test `pliron-clif-opt/tests/x64_andzf.rs`. Default on since 2026-12-25
(`PLIRON_X64_ANDZF=0` off): `hd_parity_loop`/`hd_popcnt_kernighan`
baseline 201.56 -> 145.69 (-55.87), x86-64-v3 173.63 -> 89.81 (-83.82);
`appbench-ext` `lz4_roundtrip` 1.062588x -> 1.062560x, `chacha_arx`
0.980048x -> 0.979965x; `std` corpus 5,427 fns 0 bad.

## AArch64 shifted-register folds for `orr`/`sub` with `ushr`/`sshr` (2026-12-26, `PLIRON_A64_SHIFTREG`)

`isa/aarch64/lower.isle` (`sub_rs_shift` dispatched from `isub_base_case`,
`bor_rs_shift` dispatched from `bor_fits_in_64`),
`isa/aarch64/lower/isle.rs` (`pliron_a64_shiftreg`). Folds constant `ushr`/`sshr`
operands into scalar `orr`/`sub` for `i32`/`i64` (HD §2-4, §2-5, §2-8, §3-2),
matching the existing `band_*_op` and `bxor_*_op` rules. Narrow `i8`/`i16`
types are excluded because they carry unspecified upper bits that `lsr`/`asr`
would shift into the result. Dispatching from the base cases guarantees
`bor_not`, `extr_32_or_64`, `bfi`, `ccmp`, `bor_lsr_op_narrow`, `isub_extend`,
`isub_imm12*`, `isub_narrow_src`, and `isub_ishl` keep priority. Test
`pliron-clif-opt/tests/aarch64_shiftreg.rs`. Default on since 2026-12-26
(`PLIRON_A64_SHIFTREG=0` off): `hd_prev_pow2_smear` 15 -> 8 (-7),
`hd_next_pow2_smear` 15 -> 9 (-6), `hd_abs_hack` 4 -> 3 (-1), `hd_sign_hack`
5 -> 4 (-1), `hd_avg_ceil_u64` 5 -> 4 (-1) — all 5 at LLVM parity;
`appbench-ext` `lz4_roundtrip` 1.087x -> 1.086x, `chacha_arx` 1.012x -> 1.012x.

## Branchless XOR-mask select (2026-12-26, `PLIRON_XORSEL`)

`opts/pliron.isle` (`pliron_bool_mask_cond`, 8 symmetric `bxor`/`band` rules),
`opts.rs` (`pliron_xorsel_on`). Folds HD §2-12's `y ^ ((x ^ y) & -cond)` to
`select(cond, x, y)` for scalar integer types (`i8..=i64`) when `cond` is a
0/1 `icmp` (`ineg(uextend(icmp))`, `ineg(icmp)` for `i8`, or `bmask(icmp)`).
Existing `selects.isle` rules then immediately collapse `hd_min_hack` and
`hd_max_hack_u64` to `smin`/`umax`. Keyed in `stepcache.rs::VENDOR_KNOBS`.
Test `pliron-clif-opt/tests/xorsel.rs`. Default on since 2026-12-26
(`PLIRON_XORSEL=0` off): `hd_min_hack` aarch64 7 -> 3 (-4), x86-64 10 -> 4
(-6); `hd_max_hack_u64` aarch64 7 -> 3 (-4), x86-64 9 -> 4 (-5) — all at
LLVM parity; `std` corpus 5,427 fns 0 bad; `appbench-ext` `lz4_roundtrip`
1.063x -> 1.063x, `chacha_arx` 0.980x -> 0.980x.

## Variable rotate recognition (2026-12-26, `PLIRON_ROTVAR`)

`opts/pliron.isle` (8 rules covering `isub k, s` / `ineg s`, commuted `bor`,
and `rotl`/`rotr`), `opts.rs` (`pliron_rotvar_on`, `pliron_rotvar_k_ok`). Folds
HD §2-11's `(x << s) | (x >>u (W - s))` (and `rotr` mirror) to `rotl`/`rotr`
for scalar integer types (`i8..=i64`); exact for all `s` including multiples
of `W`. Keyed in `stepcache.rs::VENDOR_KNOBS`. Test
`pliron-clif-opt/tests/rotvar.rs`. Default on since 2026-12-26
(`PLIRON_ROTVAR=0` off): `hd_rotl_var` aarch64 6 -> 3 (-3), x86-64 baseline
9 -> 4 (-5), x86-64-v3 6 -> 4 (-2) — all at LLVM parity; `std` corpus
5,427 fns 0 bad; `appbench-ext` flat.

### `PLIRON_ELABKEEP_EXACT`: `ELABKEEP`'s operand rule by loops, not blocks

`egraph/elaborate.rs` (`UseBlocks`, `elab_keep_exact_on`), `egraph/mod.rs`
(`remove_pure_and_optimize`). `ELABKEEP` keeps a pure instruction out of a
loop the incoming function had it outside of unless every operand is used in
that loop anyway. `UseBlocks` keeps three use blocks and then counts a value
as used everywhere, so a function argument read in four or more blocks
outside every loop was "used" in every loop: the late pipeline egraph and the
compile path sank licm's hoisted `load readonly can_move` of it, and sums of
it, back into the loop body. Under the knob each value also records the
headers of the innermost loops of its uses (up to four; blocks outside every
loop record nothing), and `none_in` answers from them, for an outermost loop
only (kept out of an inner loop a value runs once per outer trip: regex's
one-trip varint loop, `exec_byte` +6% with every loop). memchr's Rabin-Karp
search loop (`searcher_kind_neon`): 13 -> 10 instructions a byte, arrow exact
1.2984x -> 1.2667x; the other seven popular crates equal to the instruction,
held-out within 6k. Test `pliron-clif-opt/tests/aarch64_elabkeep_exact.rs`.
Default on for an AArch64 build since 2026-12-25 (`=0` off, `=1` any
target; x86-64 not measured).

## `PLIRON_AMODESHARE_ISHL`: share `iadd(base, ishl(i, k))` across offsets (2026-12-26)

`machinst/lower.rs` (`Lower::amode_share_ishl_ok`), `isa/aarch64/lower/isle.rs`
(`amode_share_ok_ty`), `isa/aarch64/inst.isle` (rules 9/10). When a multi-use
`iadd(base, ishl(i, k))` has a single-use shift whose scale `1 << k` does not
match the access width (e.g. a 16-byte struct element accessed at offsets 0, 4,
and 8), decomposing the offset-0 access emits a standalone `lsl` even though
the other accesses already materialized `base + (i << k)`. Test
`pliron-clif-opt/tests/aarch64_amodeshare_ishl.rs`. On `ripgrep` exact callgrind: `594.16M -> 584.94M` (`-9.22M`, `1.0586x -> 1.0422x`). Default on since 2026-12-26 (`PLIRON_AMODESHARE_ISHL=0` off).

## `PLIRON_A64_POPCNT_VEC`: keep `popcnt.i64` of vector lane-0 extract in NEON (2026-12-26)

`isa/aarch64/lower.isle` (rules 10–14 under `popcnt_64`),
`isa/aarch64/lower/isle.rs` (`pliron_a64_popcnt_vec`, `u64_repeating_byte_imm`).
Keeps `popcnt.i64` of a vector lane-0 extract (optionally masked by a uniform
repeating byte, including the `vshrn_n_u16(..., 4)` movemask form used by
`memchr`) inside NEON (`and v.8b; cnt; addv; umov`) instead of bouncing
`mov x, v.d[0]; and; fmov d, x; cnt; addv; umov`. Test
`pliron-clif-opt/tests/aarch64_popcnt_vec.rs`. On `ripgrep` exact callgrind:
`grep_searcher::lines::count` `9.95M -> 9.29M` (`-0.66M`). Default on since
2026-12-26 (`PLIRON_A64_POPCNT_VEC=0` off).

### `PLIRON_ELABKEEP_VCONST`: keep hoisted `vconst` out of call-free loops

`egraph/elaborate.rs` (`elab_keep_vconst_on`, `keep_vconst`,
`keep_out_of_loop`, `Elaborator::new`), `egraph/mod.rs`
(`remove_pure_and_optimize`). `vconst` has zero operands, so `ELABKEEP`'s
operand rule never applied to it and the egraph elaborator sank hoisted
`vconst`s (both splat `movi`s and non-splat constant-pool `ldr q`s) back
into SIMD scan loops whenever a loop exit block preceded the loop body in
the domtree preorder. Under `PLIRON_ELABKEEP_VCONST=1` (keyed in
`stepcache.rs::VENDOR_KNOBS`), `vconst` is recorded in `orig_block` and
keeps its out-of-loop placement across call-free loops (`!call_loops.contains(&l)`),
stopping at calling loops so 128-bit vector constants are never held live
across calls. Test `pliron-clif-opt/tests/elabkeep_vconst.rs`. Default on
since 2026-12-26 (`PLIRON_ELABKEEP_VCONST=0` off): httparse exact
1.1480x -> 1.0916x (-5.66M), 10/10 popular crates flat or better,
smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`.

### `PLIRON_BUMPHOIST_ADD`: fold constant-offset add/sub uses onto hoisted bump

`context.rs` (`bump_hoist`, `bump_try_fold_add`). When `bump_hoist` hoists
`q = p + k` next to a post-indexed access and rewrites later uses of `p`
via `bump_remat` (`p_loc = q - k`), a use `p + c` (or `p - c`) with a
constant offset `c` became `sub p_loc, q, #k; add r, p_loc, #c` (e.g.
`sub x0, x13, #1; add x21, x0, #2` in httparse's whitespace and value
scans). Under `PLIRON_BUMPHOIST_ADD=1` (keyed in `stepcache.rs::VENDOR_KNOBS`),
constant-offset `iadd`/`isub` uses of `p` rewrite directly to `q + (c - k)`
(or alias `q` when `c == k`) before `bump_remat`, dropping the `sub`
completely whenever no other use reads `p` itself. Test
`pliron-clif-opt/tests/bumphoist_add.rs`. Default on since 2026-12-26
(`PLIRON_BUMPHOIST_ADD=0` off): httparse exact 1.0916x -> 1.0725x (-1.92M),
10/10 popular crates flat or better, smoke+std 8,581 fns 0 bad under
`PLIRON_VERIFY=full`.

### `PLIRON_BAND_EQ_BIT`: single-bit `(x & m) ==/!= m` to `!= / == 0`

`opts/pliron.isle`, `opts.rs` (`pliron_band_eq_bit_const`,
`pliron_band_eq_bit_same`, keyed in `stepcache.rs::VENDOR_KNOBS`),
`isa/aarch64/lower.isle`, `isa/aarch64/lower/isle.rs`
(`pliron_band_eq_bit_a64`). Rewrites `(x & m) == m` to `(x & m) != 0` and
`(x & m) != m` to `(x & m) == 0` whenever `m` is a power-of-two constant or
`1 << b`, unlocking `tbz`/`tbnz`, `PLIRON_TBZ_SHL1`, `PLIRON_TBNZ_IREDUCE`,
and `tst`/`test`. Adds `tbnz` lowering for `icmp ne (band x, 2^k), 0` on
aarch64. Test `pliron-clif-opt/tests/band_eq_bit.rs`. Default on since
2026-12-26 (`PLIRON_BAND_EQ_BIT=0` off): tokio -3.65M alone.

### `PLIRON_A64_STZERO_Q`: all-zero 128-bit vector store as `stp xzr, xzr`

`isa/aarch64/lower.isle`, `isa/aarch64/lower/isle.rs`
(`pliron_a64_stzero_q`). Lowers `store` of an all-zero 128-bit `vconst` or
`splat(0)` to `aarch64_storep64 (pair_amode ...) flags xzr xzr`, eliminating
`movi v, #0`, GPR/SIMD crossings, and dead hoisted `movi`s. Test
`pliron-clif-opt/tests/aarch64_stzero_q.rs`. Default on since 2026-12-26
(`PLIRON_A64_STZERO_Q=0` off): tokio -1.89M alone.

### `PLIRON_A64_CAS_FLAGS`: `AtomicCASLoop` NZCV via `FlagKind::SetsCmp`

`machinst/mod.rs` (`FlagKind::SetsCmp`), `machinst/vcode.rs`,
`isa/aarch64/inst/mod.rs`. Records `AtomicCASLoop` (i32/i64) as leaving
NZCV equal to `cmp oldval, expected` on both exits without ever allowing
`FLAGDUP` to elide the CAS itself, dropping redundant post-loop `cmp`s. Test
`pliron-clif-opt/tests/aarch64_cas_flags.rs`. Default on since 2026-12-26
(`PLIRON_A64_CAS_FLAGS=0` off): tokio -0.60M alone.

### `PLIRON_ELABKEEP_ADDR`: keep hoisted `iadd`/`isub(base, iconst)` out of call-free loops

`egraph/elaborate.rs` (`elab_keep_addr_on`, `is_iconst_val`, `keep_addr_inst`,
`keep_out_of_loop`, `Elaborator::new`). Under `PLIRON_ELABPOP=1`, a loop whose
exit block precedes a body block in domtree preorder pops its loop stack entry
early. When the `iconst` operand of a pipeline-hoisted 64-bit `iadd`/`isub`
(such as struct-field table bases `v1 + 280` / `v1 + 354` in
`csv_core::reader::Reader::read_record`) is elaborated inside the body block,
`ELABKEEP`'s operand-in-loop rule sinks the `iadd`/`isub` back into the loop,
emitting per-iteration `add x20, x0, #0x118/0x162` before `[x20, x_idx]` loads.
Under `PLIRON_ELABKEEP_ADDR=1` (keyed in `stepcache.rs::VENDOR_KNOBS`), such
`iadd`/`isub` nodes exclude `iconst` operands from the operand-in-loop check in
call-free loops (`!call_loops.contains(&l)`), cloning any non-dominating
`iconst` into `e.hoist_block` (copying `value_to_best_value[nv]` and forcing
`remat_arg = true` so the egraph's original node is never overwritten in place).
Test `pliron-clif-opt/tests/elabkeep_addr.rs`. On `csv` exact callgrind:
`548.51M -> 542.86M` (`-5.65M`, `read_record` `208.48M -> 202.86M`);
`tokio -0.54M`, `zstd -0.03M`, `blake3 -0.02M`, `ripgrep +0.03M`,
`arrow +0.01M`, `image`/`httparse`/`rayon`/`sha2` `0.00M`. Default on on
aarch64 since 2026-12-26 (`pliron_aarch64_knob`; `PLIRON_ELABKEEP_ADDR=0` off,
`=1` on on any target).

### `PLIRON_A64_ADDLSL1`: fold `x +/- (y + y)` into `add/sub x, y, lsl #1`

`isa/aarch64/lower.isle` (`iadd_double_right`, `iadd_double_left`,
`isub_double_right`), `isa/aarch64/lower/isle.rs` (`pliron_a64_addlsl1`,
`pliron_same_value`, `pliron_is_iconst`). Cranelift's egraph canonicalizes
`ishl(y, 1)` into `iadd(y, y)`, so `x + (y << 1)` (e.g. memchr Rabin-Karp's
hash update `h = (h << 1) + b`) missed `iadd_ishl_*` / `isub_ishl` and
emitted `add tmp, y, y; add rd, tmp, x`. Non-constant `x +/- (y + y)` lowers
directly to `add/sub rd, x, y, lsl #1`, while constant `x` stays on
`iadd_imm12*`. Test `pliron-clif-opt/tests/aarch64_addlsl1.rs`. Default on
since 2026-12-26 (`PLIRON_A64_ADDLSL1=0` off): arrow exact
`1.0903x -> 1.0827x` (`-1.05M` in `searcher_kind_neon`), 9/9 popular crates
flat or better (`zstd`, `image`, `csv`, `ripgrep`, `rayon` all down),
checksums equal.

### `PLIRON_A64_BITBIF`: use `bit`/`bif` for vector `bitselect` accumulator & shared-mask updates

`isa/aarch64/inst.isle` (`VecALUModOp::{Bit,Bif}`, `bit_vec`, `bif_vec`),
`isa/aarch64/inst/emit.rs` (encodings `0b001_01110_10_1`/`11_1`),
`isa/aarch64/inst/mod.rs` (pretty-print), `machinst/lower.rs`
(`Lower::is_loop_param_update`), `isa/aarch64/lower/isle.rs`
(`pliron_a64_bitbif`, `pliron_is_loop_param_update`,
`pliron_multi_use_mask_single_arm`), `isa/aarch64/lower.isle`
(`lower_bitselect_vec`). Cranelift lowered all vector `bitselect` to `bsl`,
whose tied operand is the mask (`rd == c`), forcing a back-edge
`mov v_acc.16b, v_mask.16b` on every iteration of select-based vector
accumulators (and a mask copy when a mask drives multiple selects). Under
`PLIRON_A64_BITBIF=1`, `bitselect(c, x, y)` lowers to `bif(rd=x, rn=y, rm=c)`
or `bit(rd=y, rn=x, rm=c)` whenever an arm is a loop-carried block parameter
updated in place or a single-use arm with a multi-use mask. Test
`pliron-clif-opt/tests/aarch64_bitbif.rs`. Default on since 2026-12-26
(`PLIRON_A64_BITBIF=0` off): arrow exact `1.0827x -> 1.0709x` (`-1.65M`
across `Sum`/`Min`/`Max` nullable lanes), 9/9 popular crates flat or better,
checksums equal.

### `PLIRON_LATCH_EQ_INV`: shift pre-bump header equality compares against loop-invariant bounds

`context.rs` (`Context::latch_eq_inv`, called right after `latch_eq_shift`).
`latch_eq_shift` only shifted `icmp eq/ne(x, C)` when `C` was an `iconst` and
`x` had exactly 2 uses in the block. Pointer-scanning loops with a pre-bump
bound (e.g. `end = start + 31*16; ldr q, [p]; p_next = p + 16; ...; p != end`
in arrow's `aggregate_nullable_lanes`) have 3 uses of `p` (`ldr`, `iadd`,
`icmp`) and a loop-invariant `end` (either a dominating value outside the loop
or a loop-invariant header parameter), blocking AArch64 post-index fusion and
forcing a back-edge pointer `mov`. Under `PLIRON_LATCH_EQ_INV=1` (keyed in
`stepcache.rs::VENDOR_KNOBS`), when all other uses of `x` precede the bump and
compare and `x` is dead on exit, `icmp eq/ne(x, end)` rewrites to
`icmp eq/ne(x ± K, end ± K)` with `end ± K` computed outside the loop (folding
into existing `base + C` offsets when present). Test
`pliron-clif-opt/tests/latch_eq_inv.rs`. Default on since 2026-12-26
(`PLIRON_LATCH_EQ_INV=0` off): arrow exact `1.0709x -> 1.0469x` (`-3.35M`
across `Sum`/`Min`/`Max` nullable lanes, `Min`/`Max` now `-2.57M` below LLVM),
9/9 popular crates flat or better (`blake3` 0 changed fns, `ripgrep` 0 hot
regressions), checksums equal, smoke+std 8,581 fns 0 bad under
`PLIRON_VERIFY=full`.

### `PLIRON_BAND_NEGBOOL`: fold `x & -cond` into `select(cond, x, 0)`

`opts/pliron.isle` (`pliron_band_negbool_on` + 2 non-subsuming `band` rules
reusing `pliron_bool_mask_cond`), `opts.rs` (`pliron_band_negbool_on`).
Branchless zero-or-value masks `x & -(cond as T)` (e.g. bit-compress loops
like arrow's `filter_bits_compress`) lowered to `cmp; cset; neg; and` (4 insns)
instead of `cmp/tst; csel` (2 insns). Under `PLIRON_BAND_NEGBOOL=1` (keyed in
`stepcache.rs::VENDOR_KNOBS`), `band(x, m)` where `m` is `ineg(uextend(icmp))`,
`ineg(icmp)` (`i8`), or `bmask(icmp)` rewrites non-subsumingly to
`select(c, x, 0)` (preserving `PLIRON_XORSEL`'s `band` match in the eclass).
Test `pliron-clif-opt/tests/band_negbool.rs`. Default on since 2026-12-26
(`PLIRON_BAND_NEGBOOL=0` off): arrow exact `1.0347x -> 1.0325x` (`-0.31M` in
`filter_bits_compress`), 9/9 popular crates flat or better (`image`, `zstd`,
`csv`, `ripgrep` all down), checksums equal, smoke+std 8,581 fns 0 bad under
`PLIRON_VERIFY=full`.

### `PLIRON_A64_BIT_UBFX`: `icmp ne (band x, 2^k), 0` as `ubfx`

`isa/aarch64/lower.isle` (`match_icmp_band_bit_ubfx`, `uextend_icmp_band_bit`,
`icmp_band_bit`), `isa/aarch64/lower/isle.rs` (`pliron_a64_bit_ubfx`). Lowers
materialized `icmp ne (band x, 2^k), 0` (and its `uextend`) to a single
`ubfm` (`ubfx rd, rn, #k, #1`) instead of `and; cmp #0; cset`. Test
`pliron-clif-opt/tests/aarch64_bit_ubfx.rs`. Default on since 2026-12-26
(`PLIRON_A64_BIT_UBFX=0` off): tokio -0.36M alone.

### `PLIRON_A64_BIT_TST`: `is_nonzero (band x, imm_logic)` as `tst`

`isa/aarch64/inst.isle` (`is_nonzero` rules 16–19), `isa/aarch64/lower/isle.rs`
(`pliron_bit_tst_imm`). Lowers single-use `band x, k` under `is_nonzero`
(when `k` fits `ImmLogic`) directly to `tst` (`ands xzr`/`wzr`) instead of
`and; cmp #0`. Test `pliron-clif-opt/tests/aarch64_bit_tst.rs`. Default on
since 2026-12-26 (`PLIRON_A64_BIT_TST=0` off): tokio -0.41M alone (-0.60M
combined with `PLIRON_A64_BIT_UBFX`).

### `PLIRON_I128_CONST_SHIFT`: constant-fold `i128` shifts in egraph

`opts.rs` (`pliron_i128_const_shift_on`, `pliron_i128_shl_half`,
`pliron_i128_ushr_half`, `pliron_mask_ty_u64`), `opts/pliron.isle` (4 flat
`ishl`/`ushr` `$I128` rules for `uextend` and `iconcat` constant pairs).
Test `pliron-clif-opt/tests/i128_const_shift.rs`. Keyed in
`stepcache.rs::VENDOR_KNOBS`. Default on since 2026-12-26 (`=0` off):
httparse x86-64 -16.46M alone (drops 44-insn runtime `shl_i128` block and
all 6 `cmove`s).

### `PLIRON_I128_BAND_UEXT`: narrow zero-upper-64 `band.i128` and `eq`/`ne`

`opts.rs` (`pliron_i128_band_uext_on`), `opts/pliron.isle` (subsuming
`band.i128` rules for `uextend.i128` / `iconcat _, 0` and matching `eq`/`ne`
cancellations). Test `pliron-clif-opt/tests/i128_band_uext.rs`. Keyed in
`stepcache.rs::VENDOR_KNOBS`. Default on since 2026-12-26 (`=0` off):
httparse x86-64 -6.52M (eliminates `std::is_x86_feature_detected!` `i128`
constants live across `callq match_header_value_vectored`).

### `PLIRON_X64_VPBROADCAST_CONST`: memory-operand `vpbroadcastb` for constants

`isa/x64/lower.isle` (priority 7 `splat $I8X16`, priority 9 `splat $I8X32`),
`isa/x64/lower/isle.rs` (`pliron_x64_vpbroadcast_const_on`,
`pliron_x64_const_byte_amode`). Test
`pliron-clif-opt/tests/x64_vpbroadcast_const.rs`. Default on since
2026-12-26 (`=0` off): httparse x86-64 -3.70M alone (4 `vpbroadcastb (%rip)`
instead of 12 `mov; vmovq; vpbroadcastb` insns).

### `PLIRON_X64_VPANDN`: AVX2 256-bit `vpandn` for `band(bnot/bxor(-1), x)`

`isa/x64/lower.isle` (priorities 27–32), `isa/x64/lower/isle.rs`
(`pliron_x64_vpandn_on`, `pliron_vec_xor_all_ones` peeling `Bitcast`
`LoadNoOffset`). Test `pliron-clif-opt/tests/x64_vpandn.rs`. Default on since
2026-12-26 (`=0` off): httparse x86-64 -2.12M alone (eliminates `vpxor` and
the `0xff` broadcast in `avx2::match_header_value_vectored`).

### `PLIRON_X64_ZEXT_BITOPS`: omit `movl` after 32-bit bitops and `bswap`

`isa/x64/inst.isle` (`value32_zeros_upper32` for `ctz`, `ctz_nonzero`,
`clz`, `popcnt`, `bswap` `$I32`), `isa/x64/lower/isle.rs`
(`pliron_x64_zext_bitops`). Test `pliron-clif-opt/tests/x64_zext_bitops.rs`.
Default on since 2026-12-26 (`=0` off): httparse x86-64 -0.68M alone.

### `PLIRON_X64_CONST_EDGE` default-on, `PLIRON_REMATSINK` default-off

`context.rs`: `PLIRON_X64_CONST_EDGE` defaults on (`=0` off) and
`remat_sink` defaults off on x86-64 too (`PLIRON_REMATSINK=1` restores
sinking). Combined with `PLIRON_BUNROLL_REL` and the five rules above:
httparse x86-64 `170.54M -> 127.26M` (`1.3643x -> 1.0181x`, -43.28M),
9/10 popular crates flat or better (`csv` +0.04M = +0.008%).

- `a64_fminnm`/`a64_fmaxnm` (`PLIRON_A64_FMINMAXNM`, opt-in, 2026-12-26):
  aarch64 `FPUOp2::{MaxNm,MinNm}` and `VecALUOp::{Fmaxnm,Fminnm}` lowering
  `a64_fmaxnm`/`a64_fminnm` to single `fmaxnm`/`fminnm` instructions on scalar
  `f16`/`f32`/`f64` and 64/128-bit float vectors (`inst.isle`, `inst/mod.rs`,
  `inst/emit.rs`, `lower.isle`). Tested exhaustively in
  `pliron-clif-opt/tests/vecsel_native.rs`.
- `lower_fmla` splat rules (`isa/aarch64/lower.isle`, unconditional correctness
  fix, 2026-12-26): restrict `(lower_fmla op (splat _ x) y z size)` to
  `Size32x2`/`Size32x4`/`Size64x2` (matching `lower_fmul` and `emit.rs`'s
  `VecFmlaElem`), preventing an `unreachable!()` panic when lowering
  `fma.f16x8(splat.f16x8(x), y, z)`.
- `PLIRON_ELABKEEP_SIB` (`egraph/mod.rs`, `egraph/elaborate.rs`, opt-in,
  2026-12-26): keep multi-sibling pure subtrees (whose uses span incomparable
  domtree branches) in the highest valid open ancestor block between
  `orig_block` and `insert_block` inside the same loop so elaboration shares
  one computation instead of cloning the tree into every sibling arm.
  Tested in `pliron-clif-opt/tests/elabkeep_sib.rs`.

### `PLIRON_SUBSUME_USES`: preserve `orig_use_count` across egraph `subsume` and GVN merges

`egraph/mod.rs` (`pliron_subsume_uses_on`, `add_pure_enode`, `optimize_pure_enode`).
When a rule rewrites an e-node via `(subsume new_val)`, `new_val` replaces
`orig_value` without a `Union` link, leaving `orig_use_count[new_val] == 0`.
Likewise when a newly synthesized e-node GVN-deduplicates onto an existing
node, the new consumer was not reflected in `orig_use_count`. Multi-use
subsumed sums (such as SHA-512's round `t1` used in both `a' = t1 + t2` and
`e' = d + t1`, and message-schedule words `w[r]`) then passed
`pliron_eclass_single_use` (`0 <= 1`) and `PLIRON_ADD_REASSOC_DOM` duplicated
their entire addition sub-DAG into every consumer (+267 `add`s and +212 stack
spills/reloads per SHA-512 block). Under `PLIRON_SUBSUME_USES` (default on
since 2026-12-26, `=0` off; keyed in `stepcache.rs::VENDOR_KNOBS`), `subsume`
propagates `orig_use_count[orig_value]` onto `subsuming_value` and new-node
GVN hits bump `orig_use_count[orig_result]` to at least `2`. Test
`pliron-clif-opt/tests/subsume_uses.rs`. Validated: `sha2` exact
`1.2601x -> 1.0777x` (`-39.65M` insns), 9/9 popular crates flat or better
(`csv` `-0.55%`, `zstd` `-0.25%`), checksums equal, smoke+std 8,581 fns 0 bad
under `PLIRON_VERIFY=full`.

### `PLIRON_BITMUX`: fold bitwise mux `(c & x) ^ (~c & y)` / `(c & x) | (~c & y)`

`opts/pliron.isle` (`pliron_bitmux_on`, 16 scalar mux rules, 8 `ty_vec128`
`bxor`->`bitselect` rules, and 3 missing operand orders of `(z & x) ^ (z & y) -> z & (x ^ y)`),
`opts.rs` (`pliron_bitmux_on`). Upstream `bitops.isle:694` rewrites
`(~c & y) ^ z -> (c & y) ^ (z ^ y)` at equal egraph cost (12 vs 12), turning
3-insn bitwise muxes like SHA-256/SHA-512 `ch(e, f, g) = (e & f) ^ (~e & g)`
into 4 machine instructions (`and, and, eor, eor`) on 71/80 SHA-512 rounds.
Under `PLIRON_BITMUX` (default on since 2026-12-26, `=0` off; keyed in
`stepcache.rs::VENDOR_KNOBS`), scalar bitwise muxes and distributive
`(c & y) ^ ((c & x) ^ y)` trees fold non-subsumingly to `((x ^ y) & c) ^ y`
(3 ops, cost 9 < 12, 1 fewer live temp register on every target), and 128-bit
vector `bxor` muxes fold to `bitselect` (1 `bsl`). Test
`pliron-clif-opt/tests/bitmux.rs`. Validated: `sha2` exact `1.0777x -> 1.0528x`
(`-5.41M` insns, 80/80 SHA-512 rounds at exact arithmetic parity with LLVM),
8/8 popular crates flat or better, checksums equal, smoke+std 8,581 fns 0 bad
under `PLIRON_VERIFY=full`.

### `PLIRON_LOAD_INTERLEAVE`: intra-block pure-op interleaving across bunched loads

`context.rs` (`Context::load_interleave`, called right before
`lastuse_schedule`). Cranelift's egraph elaborator emits all side-effecting
skeleton ops (e.g., 80 `read_volatile` round-constant loads in unrolled
SHA-512) back-to-back ahead of pure computations that only feed trailing
stores, making dozens of load results live simultaneously across the entire
block and forcing heavy stack spilling. Under `PLIRON_LOAD_INTERLEAVE`
(default on since 2026-12-26, `=0` off; keyed in `stepcache.rs::VENDOR_KNOBS`),
in blocks with `>= 16` single-use loads where a load's first use sits past
`>= 8` other pinned ops, a strictly linear `O(N)` pass anchors pure consumers
within 3 hops of a pinned single-use load at their earliest ready epoch and
schedules all other pure ops ALAP (`min_use`) while keeping every pinned
instruction in its exact original order (multi-use loads like `blake3`'s
reused message words are left untouched so `ldp` pairing is preserved). Test
`pliron-clif-opt/tests/load_interleave.rs`. Validated: `sha2` exact
`1.0528x -> 0.9951x` (`-12.54M` insns; `sha512::soft::unroll::compress`
`-3.44M` below LLVM), 8/8 popular crates flat or better, checksums equal,
smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`.

### `PLIRON_BURR_SCHED`: bottom-up register-pressure scheduler for high-vector-pressure blocks

`context.rs` (`Context::burr_schedule`, called right after `load_interleave` and
ahead of `lastuse_schedule`). Cranelift's egraph elaborator emits multi-operand
pure DAGs in fixed left-to-right DFS order, which can emit an entire message
schedule (e.g. SHA-512 hardware crypto's 64 `sha512su0`/`sha512su1` ops) up
front before any `sha512h`/`sha512h2` round runs, leaving 40+ 128-bit vectors
live simultaneously and forcing dozens of stack spills and `mov.16b` copies.
Under `PLIRON_BURR_SCHED` (default on since 2026-12-26, `=0` off; keyed in
`stepcache.rs::VENDOR_KNOBS`),
call-free blocks whose peak in-block live FP/vector count reaches `>= 24` are
rescheduled in strictly linear `O(N)` bottom-up LIFO order (pushing deeper-
height predecessors first so shallow/leaf operands stay adjacent to their
consumers, keeping all pinned/side-effecting ops in exact original order, and
committing only when peak live vector pressure strictly drops). `lastuse_schedule`
skips blocks rescheduled by `burr_schedule` and refuses to relocate genuinely
destructive AArch64 `A64Sha256*`/`A64Sha512*` ops ahead of another reader of
their tied `arg0` on behalf of three-address `Iadd`/`Bxor`. Test
`pliron-clif-opt/tests/burr_sched.rs`.

### `PLIRON_X64_ATOMIC_ORDER` (`no_fence` memflag) and `PLIRON_X64_BT_SYM`

- `machinst/mod.rs`, `ir/memflags.rs`, `isa/x64/lower.isle`, `isa/x64/lower/isle.rs`,
  `isa/x64/inst.isle`: allocates unused bit 5 of `MachMemFlags` as `no_fence`
  (serialized/parsed in CLIF text as `no_fence`) so `pliron-clif-lower` can mark
  `Monotonic`/`Release` `AtomicStoreOp`s on x86-TSO while keeping
  `Opcode::AtomicStore` intact through every CLIF pass (preventing DSE/LICM/
  loadfwd reordering). On x86-64, `atomic_store` with `no_fence` lowers to
  `x64_movrm` without `mfence` (`SeqCst` keeps `mfence`).
- `isa/x64/inst.isle`, `isa/x64/lower/isle.rs`: adds the symmetric
  `(is_nonzero_band (ty_32_or_64 ty) (ishl _ (u64_from_iconst 1) b) a)` rule
  (priority 21) lowering `(1 << b) & a != 0` to `bt`, matching the existing
  `a & (1 << b)` rule. Keyed in `stepcache.rs::VENDOR_KNOBS` as
  `PLIRON_X64_BT_SYM`. Test `pliron-clif-opt/tests/x64_tokio_wave1.rs`.

### `PLIRON_SHIFT_NEG`: modulo-width shift-count negation in the egraph

`opts/pliron.isle`, `opts.rs` (`pliron_shift_neg_on`, `pliron_shift_neg_k_ok`;
default on since 2026-12-26, `=0` off, keyed in `stepcache.rs::VENDOR_KNOBS`). CLIF wrapping shifts and
rotates (`ishl`/`ushr`/`sshr`/`rotl`/`rotr`) on scalar integer type `ty` of
width `W <= 64` mask their shift amount mod `W`, and every scalar integer shift
amount type has modulus `2^aty.bits >= 256` divisible by `W`. For any non-zero
multiple `K` of `W`:
- `(K - y) mod W == (-y) mod W` (`isub K, y -> ineg y`),
- `((K - a) - b) mod W == (-(a + b)) mod W` (`isub (isub K, a), b -> ineg (iadd a, b)`),
- `((-a) - b) mod W == (-(a + b)) mod W` (`isub (ineg a), b -> ineg (iadd a, b)`),
- `(K + y) mod W == y mod W` (`iadd K, y -> y`).
Also adds the `ineg` mirror rules to `PLIRON_ROTVAR`'s `rotr` patterns so
variable rotates remain recognized when `W - s` folds to `-s`. Test
`pliron-clif-opt/tests/shift_neg.rs`.

### `PLIRON_UEXT32_ALU`: 32-bit W-register ALU ops are already zero-extended to `i64`

`isa/aarch64/lower/isle.rs` (`uext32_alu_enabled`, `i32_uext_clean`; default on
since 2026-12-26, `=0` off, keyed in `stepcache.rs::VENDOR_KNOBS`). Extends `PLIRON_UEXT32_CLEAN`
to the 12 audited 32-bit integer ALU opcodes whose AArch64 lowering rules
always write a 32-bit W-register (`Iadd`, `Isub`, `Ineg`, `Imul`, `Ishl`,
`Ushr`, `Sshr`, `Bnot`, `Udiv`, `Sdiv`, `Urem`, `Srem`), architecturally
zeroing bits 32..63 so a subsequent `uextend.i64` emits no redundant
`mov w, w`. Test `pliron-clif-opt/tests/uext32_alu.rs`.

### `PLIRON_A64_DIV_NONZERO`: elide redundant `cbz; udf` div-by-zero trap when guarded

`machinst/lower.rs` (`Lower::div_guarded_nonzero`), `isa/aarch64/lower.isle`
(`put_nonzero_in_reg`), `isa/aarch64/lower/isle.rs` (`pliron_a64_div_nonzero`;
default on since 2026-12-26, `=0` off, keyed in `stepcache.rs::VENDOR_KNOBS`). On AArch64, hardware
`udiv`/`sdiv` do not trap, so Cranelift inserts `cbz y, trap; udf` before every
non-constant division/remainder even when Rust already emitted a dominating
div-by-zero panic check. Walks up to 8 immediate dominators checking whether a
dominating single-predecessor `brif` proves `val != 0` along the unique incoming
edge; skips `trap_if_zero_divisor` when proven (`sdiv`/`srem` still keep their
`MIN / -1` overflow check). Test `pliron-clif-opt/tests/a64_div_nonzero.rs`.

### `PLIRON_PREIDX`: AArch64 pre-indexed writeback load/store fusion (`[rn, #simm9]!`)

`isa/aarch64/inst.isle`, `isa/aarch64/inst/mod.rs`, `isa/aarch64/inst/emit.rs`,
`isa/aarch64/lower.rs` (`try_postindex`, `postindex_mem`; default on since
2026-12-26, `=0` off, keyed in `stepcache.rs::VENDOR_KNOBS`). Extends `PLIRON_POSTIDX`'s lowering-time
writeback fusion to pre-indexed `[base + wb]` accesses paired with `base + wb`
(e.g. backward pointer scans `ldur w, [p, #-4]; sub p, p, #4` -> `ldr w, [p, #-4]!`),
encoding `0b11` instead of `0b01` in `enc_ldst_simm9`, while rejecting
`Store` when `data == base` (ARMv8 CONSTRAINED UNPREDICTABLE `rt == rn`).
Test `pliron-clif-opt/tests/a64_preidx.rs`.

### `PLIRON_X64_TLS_FS` (`%fs:[tpoff + off]` initial-exec TLS)

- `context.rs`, `machinst/lower.rs`, `isa/x64/inst.isle`, `isa/x64/lower.isle`,
  `isa/x64/lower/isle.rs`, `isa/x64/inst/mod.rs`, `isa/x64/inst/emit.rs`:
  adds `ElfTlsIeOff` (`mov sym@gottpoff(%rip), dst`, no `%fs:0x0` load) and
  `FsLoad`/`FsStore`/`FsStoreImm`/`FsCmpImm` (`%fs:[base + disp]` ops) for
  x86-64 ELF initial-exec (`isa.flags().tls_model() == TlsModel::ElfIe`)
  `tls_value` defs whose surviving uses are constant-offset non-volatile
  `notrap` loads/stores (cloning non-foldable non-terminator uses outside the
  home block into ordinary `ElfTlsIe`). Keyed in `stepcache.rs::VENDOR_KNOBS`
  as `PLIRON_X64_TLS_FS`; `=0` disables. Guarded against `ElfGd` so
  general-dynamic TLS never double-adds `%fs:`. Test
  `pliron-clif-opt/tests/x64_tokio_wave2.rs`.

### `PLIRON_A64_TST_SHIFT`: fold `is_nonzero` on shifted `band` into `tst x, #(k << s)`

`isa/aarch64/inst.isle` (`is_nonzero` rules 12–15, 23–30),
`isa/aarch64/lower/isle.rs` (`pliron_bit_tst_shift_imm`,
`pliron_bit_tst_direct_imm`; default on since 2026-12-26, `=0` off, keyed in
`stepcache.rs::VENDOR_KNOBS`). Folds `is_nonzero` on `band(ushr(x, s), k)` and
`band(ireduce(ushr(x, s)), k)` directly into `tst x, #((k & band_mask) << (s & (wide_bits - 1)))`
when the shifted mask fits AArch64 `ImmLogic`, and gates on
`value_single_direct_use` rather than transitive `ValueUseState::Multiple` so
single-use `band` conditions feeding multi-use `select` chains
(`acc = select(cond, acc + v, acc)`) still fuse into `tst` and drop dead
`lsr`/`and` instructions. Test `pliron-clif-opt/tests/a64_tst_shift.rs`.

### `PLIRON_X64_FCVT_UWIDEN`: `fcvt_from_uint.f32x4(uwiden_{low,high})` -> `cvtdq2ps`

`isa/x64/inst.isle`, `isa/x64/lower/isle.rs`, `isa/x64/lower.isle` (opt-in
`=1`, keyed in `stepcache.rs::VENDOR_KNOBS`). On x86-64 without AVX-512VL/F,
an `$I32X4` zero-extended from `$I16X8` via `uwiden_low` or `uwiden_high` has
every lane in `[0, 65535]` (sign bit 0), so `fcvt_from_uint.f32x4` equals
`fcvt_from_sint.f32x4` (`x64_cvtdq2ps`), replacing the 9-instruction SSE2
split-and-double sequence with a single instruction (the `$F32X4` twin of the
existing `$F64X2` `uwiden_low` rule). Test `pliron-clif-opt/tests/x64_image_fcvt.rs`.

### `PLIRON_X64_VROTR_PSHUFB`: byte-aligned 32-bit lane vector rotates -> `pshufb`/`vpshufb`

`isa/x64/inst.isle`, `isa/x64/lower/isle.rs`, `isa/x64/lower.isle` (opt-in
`=1`, keyed in `stepcache.rs::VENDOR_KNOBS`). Lowers `(x >>u r) | (x << l)` on
`i32x4` (SSSE3) / `i32x8` (AVX2) for `(r, l)` in `(8, 24)`, `(16, 16)`,
`(24, 8)` (through up to two `bitcast`s so `core_arch`'s `i64x2`/`i64x4` `bor`
matches directly) to a single `pshufb` / `vpshufb` with a constant-pool byte
permutation mask, replacing `movdqa + psrld + pslld + por`. Test
`pliron-clif-opt/tests/x64_vrotr_pshufb.rs`.
### `PLIRON_X64_POPCNT_SSSE3` and `PLIRON_REDUCE_PUSH_ONEUSE`

- `isa/x64/inst.isle`, `isa/x64/lower.isle`, `isa/x64/lower/isle.rs`:
  when `has_ssse3()` is enabled without native `POPCNT` (e.g.
  `#[target_feature(enable = "avx2")]`), lowers scalar `do_popcnt`
  (`$I32` / `$I64`) via Mula's `pshufb` nibble lookup + `psadbw` (9 insns,
  zero `imul`, using VEX `_or_avx` when AVX is enabled) instead of the
  18-insn SWAR sequence (`ripgrep` `count_raw::find_avx2` `-1.80M`).
  Keyed in `stepcache.rs::VENDOR_KNOBS`; `=0` off.
- `opts.rs` (`pliron_reduce_push_ok`): `PLIRON_REDUCE_PUSH_ONEUSE` (`=0` off,
  `=1` all ops, `=iadd` `Opcode::Iadd` only, `=uextadd` `uextend`-operand
  `Iadd` only). Blocks `opts/extends.isle` from duplicating a live `<=64`-bit
  `iadd` into a second `iadd.i32` copy (`csv` `read_record` `-6.04M`,
  `ripgrep` flat with `-1.5 KB` `.text`). Keyed in `stepcache.rs::VENDOR_KNOBS`.
  Test `pliron-clif-opt/tests/x64_rgcsv_wave1.rs`.

### `PLIRON_X64_FCVT_INRANGE`: guarded in-range `fcvt_to_uint_sat` -> `cvttss2si`/`cvttsd2si`

`machinst/lower.rs`, `isa/x64/inst.isle`, `isa/x64/lower/isle.rs`,
`isa/x64/lower.isle` (default on since 2026-12-26, `=0` off; keyed in
`stepcache.rs::VENDOR_KNOBS`).
Mirrors `div_guarded_nonzero`: walks up to 48 immediate dominators for unique-
predecessor `brif` edges proving `val` is strictly ordered in
`(-1.0, min(max_k + 1, 2^31))` (rejecting all `UnorderedOr*` bounds so NaN is
never accepted). When proven, lowers `fcvt_to_uint_sat.{i8,i16,i32}` and the
widened `ireduce.{i8,i16}(umin(umax(fcvt_to_uint_sat.i32 val, 0), max_k))`
forms directly to `x64_cvttss2si32`/`x64_cvttsd2si32` with no `maxss`/`minss`
clamp or overflow repair. Test `pliron-clif-opt/tests/x64_fcvt_inrange.rs`.

### `PLIRON_SHRINKWRAP_RETCALL`, `PLIRON_X30_NONPREF`, `PLIRON_TAILARGCOPY=2`

`machinst/mod.rs`, `machinst/vcode.rs`, `context.rs`, `isa/aarch64/inst/{mod,emit}.rs`,
`isa/x64/inst/{mod,emit}.rs`, `isa/aarch64/abi.rs`, `machinst/lower.rs`:
- `PLIRON_SHRINKWRAP_RETCALL`: extends shrink-wrapping (`pliron_shrink_wrap` and
  `shrink_split`) to functions with register-only `MachTerminator::RetCall`
  (`tail_args_size == 0`, aarch64 and x64), emitting frame-free or
  frame-record-only tail calls outside `S` and bailing out whenever a `RetCall`
  is reachable from `S` without dominance. Keyed in `stepcache.rs::VENDOR_KNOBS`.
- `PLIRON_X30_NONPREF`: puts `x30` (`lr`) in `non_preferred_regs_by_class[0]`
  instead of `preferred_regs_by_class[0]` on aarch64 so regalloc2 exhausts
  `x0..x18` before clobbering `lr` and preventing `PLIRON_SHRINKWRAP_FRAME=2`.
- `PLIRON_TAILARGCOPY=2`: skips `arg_detach` on pass-through entry parameters
  forwarded to a `return_call` at the exact same ABI argument position and
  prefix signature.
Test `pliron-clif-opt/tests/shrinkwrap_retcall.rs`.

### `PLIRON_X64_ALU_ZF_FLAGS` and `PLIRON_X64_SUAMODE_LEA` refinement

`machinst/mod.rs` (`FlagKind::SetsPartialCmp`, `MachInst::flag_reads_exact`,
`MachInst::flag_clobber_add_to_lea`), `machinst/vcode.rs` (`PLIRON_KEEP_LEA`,
`partial_flags_safe_after`, `has_matching_flagdup_cmp_ahead`),
`isa/x64/inst/{mod,emit}.rs`, `machinst/lower.rs` (`arg_is_lea_base`):
- `PLIRON_X64_ALU_ZF_FLAGS` (default on since 2026-12-26, `=0` off):
  classifies 32/64-bit register-dest x64 ALU ops
  (and `emit_lea`-shrunk self-base `lea`s) as `FlagKind::SetsPartialCmp`
  establishing `ZF | SF | PF` identically to `test r, r` (never `CF`/`OF`),
  verifies via `partial_flags_safe_after` that every reachable flag reader
  before `CF`/`OF` are overwritten reads only valid bits (blocking `jl`/`jg`/
  `jle`/`jb`/`ja`/`cmovl`/`adc`), and suppresses `emit_lea`'s shrink-to-`add`
  (via `PLIRON_KEEP_LEA`) on intervening add-shaped `lea`s (e.g. pointer
  increments) when preserving EFLAGS lets `FLAGDUP` elide a matching `test`
  ahead. Test `pliron-clif-opt/tests/x64_alu_zf_flags.rs`. Heldout-8 x86-64:
  `-2.27M` alone (`blind-sig 1.1012x -> 1.0342x`, `-2.09M`; `rust-compression`
  `-120k`); popular-8 x86-64: `image -515k`, `tokio -73k`, 0 regressions.
- `arg_is_lea_base` (`PLIRON_X64_SUAMODE_LEA`, default on since 2026-12-26,
  `=0` off): restricts the non-reg-use
  waiver for `iadd x, iconst` to `i64` two-register sums (`x = iadd a, b`,
  neither `iconst`) with an `i32`-fitting displacement, matching the exact
  shape x64 folds into `lea K(a, b)` without materializing an inner constant
  into a register. Test `pliron-clif-opt/tests/x64_suamode_lea.rs`. Together
  with `PLIRON_X64_ALU_ZF_FLAGS`: heldout-8 x86-64 `1.0320x -> 1.0113x`
  (`-7.38M`, `rust-json 1.0631x -> 0.9702x`, `-4.91M`; `pulldown-cmark -203k`);
  popular-8 x86-64 `zstd -3.34M` (`-0.55%`), `httparse -200k`, `ripgrep -18k`,
  8/8 checksums equal, 0 regressions.

### `PLIRON_X64_SELCARRY_MEM`: sink exact-width loads into `adc_of_cmp`/`sbb_of_cmp`

`isa/x64/lower.isle`, `isa/x64/lower/isle.rs` (default on since 2026-12-26,
`=0` off; keyed in `stepcache.rs::VENDOR_KNOBS`).
Adds `selcarry_cmp` so `adc_of_cmp` / `sbb_of_cmp` sink a `sinkable_load_exact`
on either side of an unsigned compare directly into `x64_cmp_mem_reg`
(`cmp %r, (%mem)`) or `x64_cmp` (`cmp (%mem), %r`), matching `emit_cmp` rules
13 and 32. Eliminates `movl (%p), %t; cmpl %piv, %t` in branchless partition
loops such as `rayon::slice::sort::recurse`. Test
`pliron-clif-opt/tests/x64_selcarry_mem.rs`.

### `PLIRON_X64_BOR_SHL_LEA`: multi-use `(x << s) | k` -> `lea k(r), dst`

`isa/x64/lower.isle`, `isa/x64/lower/isle.rs` (default on since 2026-12-26,
`=0` off; keyed in `stepcache.rs::VENDOR_KNOBS`).
Lowers `(bor ty (ishl _ _ s) k)` (and symmetric) for `ty` in `{i32, i64}` when
the shifted value is multi-use and `0 < k < (1 << (s & (bits - 1)))` fits in
positive `i32`, emitting non-destructive `lea k(r), dst` instead of `mov + or`.
Test `pliron-clif-opt/tests/x64_bor_shl_lea.rs`.

### `x86_pclmulqdq`: inline `pclmulqdq` / AVX `vpclmulqdq`

`cranelift-assembler-x64-meta` (`pclmulqdq` feature + `instructions/clmul.rs`),
`cranelift-codegen-meta` (`has_pclmulqdq`, `x86_pclmulqdq` `TernaryImm8`),
`isa/x64/{inst/mod.rs,inst.isle,lower.isle}`, `cranelift-interpreter/src/step.rs`.
Adds inline 128-bit carryless multiply (`pclmulqdq` / `vpclmulqdq`) routed from
`llvm.x86.pclmulqdq` under `PLIRON_X64_PCLMULQDQ` (default on since 2026-12-26,
`=0` off; `src/simd.rs`, `pliron-clif-lower/src/lower.rs`), replacing the
out-of-line `__pliron_pliron_clmul64` stack-alloca stub. Test
`pliron-clif-opt/tests/x64_pclmulqdq.rs`.

## 2026-12-26: x64 AVX 128-bit half concat/extract (`PLIRON_SIMD_VHALVES`)

`src/isa/x64/lower.isle`: lower `x86_vconcat128(lo, hi)` to `vinsertf128 $1`
(folding a 128-bit memory operand on `hi` via `put_in_xmm_mem_128`), and
`x86_vextract128(x, imm)` to a 0-instruction low-half alias (`imm == 0`) or
`vextractf128 $1` (`imm & 1 == 1`). Test `pliron-clif-opt/tests/x64_vhalves.rs`.

### `PLIRON_X64_TWOADDR_ACCUM`: keep loop accumulator params in tied SSE `dst`

`isa/x64/lower.isle`, `isa/x64/lower/isle.rs` (default on since 2026-12-26,
`=0` off; keyed in `stepcache.rs::VENDOR_KNOBS`).
Under non-AVX 2-address SSE, `pliron_tie_accum_rhs` (`rule 5` swap / `rule 4`
keep-lhs on `fadd`/`fmul`) puts a loop-header accumulator parameter in the tied
destination register when the current op's result feeds that parameter slot
along a short backedge path and no later/reachable use reads the param before
`hdr` redefines it. Eliminates the per-iteration `movdqa` accumulator copy in
reduction loops such as `image::horizontal_sample` and `resize`. Test
`pliron-clif-opt/tests/x64_twoaddr_accum.rs`.

### x64 `br_table` opt-in knobs (`PLIRON_X64_SWITCH_PRETEST`, `PLIRON_X64_JT_BRANCH`, `PLIRON_X64_ZEXT_UEXT32`)

`isa/x64/{inst.isle,inst/emit.rs,lower.isle,lower/isle.rs}`, all default-off,
keyed in `pliron-clif-opt/src/stepcache.rs::VENDOR_KNOBS`:
- `PLIRON_X64_ZEXT_UEXT32=1`: treat `uextend.i32` as zeroing bits 32..63 in
  `value32_zeros_upper32`, dropping the redundant `movl r32, r32` before
  `br_table`.
- `PLIRON_X64_SWITCH_PRETEST=1`: x64 port of aarch64's `PLIRON_SWITCH_PRETEST`
  (`x64_btsub_pre` / `x64_jt_pad_targets`, `PLIRON_SWITCH_PRETEST_PAD` default
  64), passing `$I32` to the fallback clamp so `s + n == W` cannot wrap.
- `PLIRON_X64_JT_BRANCH=1`: adds `branch_bound: bool` to `Inst::JmpTableSeq`;
  when true, emits `cmpq $n, idx; one_way_jmp(CC::NB, default_target)` (without
  `add_cond_branch`) and omits the trailing `default_target` table slot instead
  of the `mov; cmp; cmovb` clamp.

Test `pliron-clif-opt/tests/x64_switch_pretest.rs` (x86-64 only).

## 2026-12-26: tokio x86-64 Wave 3 atomics & shrink-wrap preheader

- `PLIRON_X64_CAS_FLAGS` (`machinst/{mod,vcode}.rs`, `isa/x64/inst/mod.rs`;
  keyed in `stepcache.rs::VENDOR_KNOBS`): track the expected value loaded into
  `rax` before `lock cmpxchg{b,w,l,q}` via `CasAccEffect`, record `flag_state`
  with `valid_mask = XF_ZF`, and elide a redundant following `cmp`/`test` when
  `partial_flags_safe_after` proves only `ZF` is read (signed/unsigned order
  branches keep their `cmp`).
- `PLIRON_X64_ATOMIC_SUB_IMM` (`isa/x64/{lower.isle,lower/isle.rs}`; keyed in
  `stepcache.rs::VENDOR_KNOBS`): lower constant `atomic_rmw Sub` via
  `x64_atomic_sub_rhs` / `pliron_ty_wrapping_neg` (masked to `ty.bits()`) to
  `(imm ty (-c))` + `lock xadd` instead of `mov $c; neg; lock xadd`.
- `PLIRON_X64_ATOMFREE` (`isa/x64/inst/mod.rs`; keyed in
  `stepcache.rs::VENDOR_KNOBS`): in `external_frame_free`, let single-insn
  `lock_*`/`xchg` (keeping `lock_cmpxchg16b_m` frame-required) fall through to
  `FrameFreeScan` so atomic fast paths can shrink-wrap.
- `PLIRON_X64_ATOMIC_AMODE` (`machinst/lower.rs`; keyed in
  `stepcache.rs::VENDOR_KNOBS`): treat `AtomicCas`/`AtomicRmw` address operand
  (`pos == 0`) as an amode use for `value_reg_use` (x86-64
  `PLIRON_X64_SUAMODE_LEA`, leaving aarch64 `value_non_amode_use` untouched),
  so `to_amode` folds `iadd(base, imm32)` into `lock cmpxchg`/`lock xadd`.
- `PLIRON_SHRINKWRAP_PREHEAD` (`context.rs`; keyed in
  `stepcache.rs::VENDOR_KNOBS`): in `shrink_split`, when the NCD `sb` of
  frame-needing blocks is a closed loop header avoided by a warm exit, split
  outside `Jump`/`Brif` entry edges into a dedicated preheader block outside
  the loop and exclude cloned constants from `max_livein`.
- Covered by `pliron-clif-opt/tests/x64_tokio_wave3.rs`.

### `PLIRON_X64_TWOADDR_DEFBLK`: tie integer commutative 2-addr ops to in-block dead rhs over loop-invariant lhs

`isa/x64/lower.isle`, `isa/x64/lower/isle.rs`, `machinst/lower.rs`
(`value_is_loop_invariant_in`, lazy `block_loop_depth`; keyed in
`stepcache.rs::VENDOR_KNOBS`). Extends `pliron_twoaddr_tie_rhs` for `band`,
`bor`, `bxor`, and `imul`: using direct use counts (`value_direct_uses`) so a
multi-use consumer does not transitively mark a dead operand `Multiple`, ties
the destination to single-direct-use in-block `y` when `x` is strictly loop-
invariant (`loop_depth(def_x) < loop_depth(cur)`). Eliminates the per-byte
`mov + imul` copy of `hash_mul` in `memchr::memmem::searcher::searcher_kind_avx2`
without disturbing same-loop accumulator coalescing. Test
`pliron-clif-opt/tests/x64_twoaddr_defblk.rs`.

### `PLIRON_EXIT_OFFPARAM`: drop dead in-loop constant-offset loop-exit params

`src/context.rs` (`Context::exit_offparam`, called right after `exit_post`;
keyed in `stepcache.rs::VENDOR_KNOBS`). At a loop-exit merge block `b` (non-
forwarder, `2..=16` params), if param `j` equals param `i` plus the same
constant `k` (mod 2^w) on every incoming edge and on at least one deeper-loop
predecessor `arg_j` is an in-loop `iadd`/`isub` whose only uses are on those
dropped exit edges, drops param `j`, materializes `p_j = p_i + k` once at entry
to `b`, and removes the now-dead in-loop `iadd`/`isub`. Eliminates dead midpoint
pointer arithmetic in 2x-unrolled loops such as `core::slice::sort::unstable::
quicksort` (`v_mid = cur + 16` alongside `v_next = cur + 32`). Test
`pliron-clif-opt/tests/exit_offparam.rs`.

### `PLIRON_PLACE_OPT_JMP`: charge missed fallthrough `jmp` in `PLIRON_PLACE_OPT`

`src/machinst/placement.rs` (default on `=2` since 2026-12-26; `=1` 1-succ only;
`=0` off).
`PLIRON_PLACE_OPT`'s local-search `cost` closure previously summed only taken
transfer weights (`edge_w`), omitting `freq[b] * COND_INST_COST` for blocks
that fail to fall through and emit an unconditional `jmp`, even though
`layout_cost` charges it. Under `PLIRON_PLACE_OPT_JMP=1`, `cost` charges
`freq[b] * COND_INST_COST` for 1-successor blocks missing fallthrough; under
`=2`, it charges both 1- and 2-distinct-successor blocks missing all
successors (full parity with `layout_cost`, zero-alloc inline distinct count).
Test `pliron-clif-opt/tests/place_opt_jmp.rs`. Measurements:
`docs/history/2026-12-26-x64-place-opt-jmp.md`.

### `PLIRON_DERIVED_LOOPPARAM`: drop loop-header derived scaled-pointer params

`src/context.rs` (`Context::derived_loopparam`, called right after
`exit_offparam`; keyed in `stepcache.rs::VENDOR_KNOBS`). At a loop header `h`,
if block parameter `p_j` equals `base + (p_i << shift)` (`shift` in `0..=4`,
`base` loop-invariant) on every incoming edge — including an entry edge passing
`arg_i = 0, arg_j = base` — and `p_j` is used only inside `h` as a load/store
address while at least one backedge computes `arg_j` inside the loop solely for
that backedge, drops `p_j`, materializes `base + (p_i << shift)` right before
`p_j`'s first use in `h`, and removes the dead backedge arithmetic. Eliminates
duplicate loop-carried scaled pointers in loops with non-constant branchless
index updates (e.g. `core::slice::sort::unstable::quicksort` `gap = base +
(num_lt << 4)` where `num_lt += is_lt`), enabling in-place `shl` + SIB
addressing and folded load-compares. Test
`pliron-clif-opt/tests/derived_loopparam.rs`.

### `PLIRON_X64_SELADD_IMM`: rewrite `iadd(p, select(cond, k, 0))` to `select(cond, iadd(p, k), p)`

`src/context.rs` (`Context::x64_seladd_imm`, called right after
`derived_loopparam`, x86-64 only; keyed in `stepcache.rs::VENDOR_KNOBS`).
Rewrites single-use `iadd(p, select(cond, k, 0))` (`k` nonzero `simm32`,
`i32`/`i64`, `select` in the same block) into `select(cond, iadd(p, k), p)`,
lowering to `lea k(p), tmp; cmov tmp, p` (2 register-only instructions) instead
of `mov $0, r; cmov [rip+const], r; add r, p` (constant-pool load + 3 insns).
Targets conditional pointer steps such as `small_sort_general` and
`sort8_stable`. Test `pliron-clif-opt/tests/x64_seladd_imm.rs`.

### `PLIRON_BOOL_NE_XOR`: rewrite materialized `icmp.i8 ne` of two `{0, 1}` booleans to `bxor.i8`

`src/context.rs` (`Context::bool_ne_xor`, called right after `x64_seladd_imm`;
keyed in `stepcache.rs::VENDOR_KNOBS`). Rewrites materialized `icmp.i8 ne a, b`
into `bxor.i8 a, b` when both operands are non-constant `{0, 1}` booleans
(defined by `icmp`/`fcmp`/`band(_, 1)`) and the result is not consumed
exclusively by `brif`/`select`. Turns `cmp; setne` (x86-64) or `cmp; cset`
(aarch64) into a single `xor`/`eor` (e.g. `BooleanArray::from_unary` negate
predicate). Test `pliron-clif-opt/tests/bool_ne_xor.rs`.

### x86-64 `sshr.i64x2(vec, 63)` 2-op SSE2 lowering

`src/isa/x64/lower.isle` (`lower_i64x2_sshr_imm`, rule 1 for `imm == 63`).
Broadcasts each 64-bit lane's sign bit into all 64 bits with `psrad $31;
pshufd $0xf5` (2 baseline SSE2 ops) instead of falling through to the
general `imm > 32` weave (7 ops with duplicate `psrad`/`pshufd` and
`punpckldq`). Combined with `PLIRON_SLP_ACC_SEL_CMP64=1`, cuts `popular-arrow`
x86-64 from `205.01M` (`+2.78M` vs scalar) to `196.38M` (`-5.85M` vs scalar,
`1.0035x` LLVM).

### `Context::egraph_changed` / `Context::egraph_effects`: separate mutation signal from "ran"

`src/context.rs` (`Context::egraph_changed` and `Context::egraph_effects`,
populated at the end of `Context::egraph_pass`). Splits mutating
`egraph::Stats` counters into `EGRAPH_EFF_CFG` (`cfg_maybe_changed`),
`EGRAPH_EFF_MEM` (`alias_analysis_removed_*`), `EGRAPH_EFF_SKEL`
(`skeleton_inst_simplified`, `skeleton_inst_gvn`), and `EGRAPH_EFF_PURE`
(`!renames.is_empty()`, `pure_inst_deduped`, `pure_inst_subsume`,
`pure_inst_insert_new`, `union`, `subsume`, `elaborate_remat`,
`elaborate_licm_hoist`, `elaborate_func_pre_insts != elaborate_func_post_insts`).
`egraph_changed` is `egraph_effects != 0`. Read-only counters such as `remat`
(eligibility) are excluded. Lets `pliron-clif-opt::pipeline::s_egraph` keep
returning `1` for `PLIRON_STATS` coverage denominators while reporting domain
effects separately via `Analysis::last_effects` for `PLIRON_LOADFWD3_GATE`
and `PLIRON_EFFECT_GATE`.
