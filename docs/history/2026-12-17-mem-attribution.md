# 2026-12-17 — MEM attribution: syn 2.27x on big-vps (regression confirmed, inliner-phase transient)

The 12-15 x86-64 card reported MEM 1.679 geomean with syn peak RSS 2.27x
LLVM, up from the 12-09 card's 1.544 geomean. This run re-measures at
`350e858c` (HEAD, includes the alloc-churn wave) and bisects.

## Re-measure (single rustc -O, wait4 ru_maxrss, big-vps nix rustc)

| input | LLVM | pliron | ratio |
|---|---:|---:|---:|
| kernels | 160.8 | 237.3 | 1.48 |
| kernels-wasm | 142.4 | 189.7 | 1.33 |
| regex-syntax | 262.6 | 534.5 | 2.04 |
| regex-wasm | 258.5 | 386.9 | 1.50 |
| syn | 389 | 904 | 2.30 |

Geomean ≈ 1.69 — reproduces the card. The alloc-churn wave
(-8.4GB/corpus) did NOT move peak RSS, as expected: churn volume ≠ live
set. regex-wasm improved to 1.50 (was 1.759 on 12-06).

## The regression is real: +220 MiB in-window

`1c21e5bf` (12-09 card commit) rebuilt and measured identically: syn
pliron **684 MiB** vs HEAD **904** → +220 MiB over the ~102-merge
window (LLVM baseline ~389 unchanged — same rustc).

What did NOT grow:
- Post-inline op totals at publish: 752,570 vs 720,001 (+4.5%).
- Ops in bodies (fnmem): 462,994 vs 461,896 (+0.2%).
- Per-CGU ctxmem publish sizes stay in the 16-45 MB band (12-06 range).
- CGU count unchanged (16), second-wave overlap structure unchanged.

So generated code is the same; the +220 is transient/retention, not a
bigger live IR inventory per CGU.

## Localization

`PLIRON_INLINE=0` on HEAD: **660 MiB ≈ old-rev level** — the +220 is
inside the inliner phase (transient run-scope structures + jemalloc
decay lag), not in parked post-inline contexts.

Knob sweeps recover nothing: SPECREF/SPECREF_LEAN/LEAN_DISC/
LOOPENG_LEAF_X64/FASTPATH_X64/SHAPE=0 → 883; IRUNROLL/PARTINLINE_MULTI/
MEMWIDE/MEMCPYOPT_*/VRP_LATE/LICM_EXTLOAD=0 → 901; all remaining new
DEFAULT_ON names =0 → 983 (passes shrink IR when on — disabling grows
memory). `PLIRON_MEMCACHE=0` → 902 (no-op for peak, unchanged verdict).
`PLIRON_INLINE_SPECMEM=0` → 920. `PLIRON_REPART=0` → 1041 (repart saves
~140 MiB vs legacy xcgu — a mitigation, not a cause).
`PLIRON_CGU_INFLIGHT=4` → 719 (-185 MiB — inventory lever unchanged in
magnitude).

## Host finding: jemalloc controls are inert on nix rustc

nix rustc statically links jemalloc with hidden symbols — no
`_rjem_mallctl` (the string exists in librustc_driver but the symbol is
not exported). Consequences:

- `PLIRON_JEARENA` silently does nothing on big-vps (no arenas.create).
- `mallinfo2().uordblks` reads ~0 — allocations bypass glibc malloc —
  so the new `allocated_bytes()`/mark `live=` probe reports nothing on
  this host (16 MiB sanity floor now treats that as "unavailable").
- `MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0` (process-wide decay
  kill, same effect JEARENA buys per-arena): syn pliron 904 → **746**
  (-152 MiB / 17%), LLVM 389 → 365 (-33). Roughly a fifth to a sixth of
  the pliron peak on this host is decay lag, which macOS builds do not
  pay because `_rjem_mallctl` resolves there and JEARENA binds decay=0
  arenas.
- `footprint_mib()` now returns real VmRSS on Linux (this commit), so
  the opt-in `PLIRON_CGU_MEMCAP` throttle can work here for the first
  time.

## Bisect (dylib per merge, same measurement)

| rev | syn pliron RSS | note |
|---|---:|---|
| `1c21e5bf` | ~684 | old baseline |
| `24ab5d52` | ~703-731 | still near baseline |
| `fa7144f8` | ~791-828 | ~+95 in lower half |
| `528e4045` | ~799-845 | ≈ fa7144f8 |
| `ca35648b` | ~880-892 | inliner wave **exonerated** |
| HEAD | ~897-906 | |

`PLIRON_CGU_INFLIGHT=1` (serial): HEAD 513 vs old rev 522 — **per-job
footprint is identical**. The delta is concurrency × per-job transient,
not retained structures.

## Attribution: the repart cross-CGU copy closure

`PLIRON_TRACE=pliron::stats` prints the repart plan:

| rev/knob | cut copies | total copies | non-owner copies | RSS |
|---|---:|---:|---:|---:|
| `1c21e5bf` | 2152 | 2309 | 4303 | ~684 |
| HEAD | 4443 | 4607 | 5707 | ~900 |
| HEAD `REPART_INLFREE=0` | 2443 | 2607 | 4385 | ~820-836 |
| HEAD `REPART_CUTCOPY=0` | 0 | 164 | 2736 | **~663-700** |

Copies roughly doubled and track the entire +220 MiB. `CUTCOPY=0`
recovers the full regression — better than old-rev because the 164
residual copies are fewer than old's 2309. `CUTCOPY=40` changes
NOTHING (still 4443): the `cut_limit` only gates the `inline==1`
branch and the closure budget; the expansion admits copies through
`xcgu::profitable_copy` (`size_limit`/leaf-100), which the budget never
sees.

Two merges grew the closure, both in the lower half, and they split
cleanly under the existing off switches:

- `858c6ca1` (`d04fcb41`, "upstream-inlined deps ride free in cut-copy
  closure budgets", `REPART_INLFREE` default-on) — **~2000 of the
  ~2300 new copies**, ~70-80 MiB measured. Its commit message records
  the motivation: winnow's take_while scan chain needed the chain
  copies to reach CGU=1 codegen (2.6x LLVM instrs → parity on that
  microbench).
- `39647d15` (`ce5a98bc`, "close cross-CGU copies through compact
  helpers") — ~300 net copies: moved `add_copy_closure` ahead of the
  cut-copy loop, dropped `is_concrete_nonlocal_dep`, swapped the ≤20
  `tiny_linkable` test for `profitable_copy` (leaf-100 / size-limit).

Each copy is a real body the owning CGU defines, runs IR/CLIF passes
on, lowers and emits — ~50-60 KB marginal RSS per copy × ~2300 extra.
This is memory buying ThinLTO-style cross-CGU inlining (the merges were
runtime-perf motivated); the compile-time cost shows too — syn wall
~13 s → ~9.3 s under `CUTCOPY=0` on the loaded box.

Secondary terms, both much smaller than the copies:

- LEAN inline cluster (`INLINE_LEAN_DISC/LEAN_X64/LOOPENG_LEAF_X64=0`):
  ~840 vs ~900 at HEAD (~60 MiB, does not stack under `CUTCOPY=0`).
  `SPECREF/SPECREF_LEAN=0` → ~980: the specref memoization SAVES ~80
  MiB — do not cut it for memory.
- jemalloc decay: ~150 MiB of peak on this host (above), ~50 more than
  old rev pays — a platform term, not a merge.

Every other probed flip (FASTPATH_X64, NN_KOFF, UNREACH_PHI_X64,
VRP_LATE+NICHE_DISCR, MEMWIDE+AVX2_YMM, `-C target-feature=-avx2`) is
neutral ±noise (RSS run-to-run spread is ±40-50 MiB — peak depends on
job-wave overlap timing).

## What this means / options

The regression is an honest memory-for-codegen trade whose dial was
widened twice in one week, not a leak: copies are needed bodies, freed
with their CGU. Existing levers, measured on syn:

| knob | copies | RSS | what it gives up |
|---|---:|---:|---|
| `PLIRON_REPART_INLFREE=0` | 2607 | ~828 | deps charged to budget again — some chains lose copies (the winnow case) |
| `PLIRON_REPART_CUTCOPY=0` | 164 | ~675 | all cut-edge copies — maximal memory win, real codegen loss |
| `PLIRON_CGU_INFLIGHT=4` | 4607 | ~719 | overlap depth only; compile slower |

Nothing caps how many slots duplicate a popular helper or how large a
closure chain gets — a per-callee copy cap or a total-copies budget
would bound memory while keeping the wins a profile proves. Any change
needs a runtime-parity check first (INLFREE's motivation is recorded;
reverting it trades measured wins for MEM), so this is a policy call
for the coordinator, not a fix to land from this lane.

## Instrumentation added

`PLIRON_MEM_MARK=1` marks now carry `live=<MiB>` (jemalloc
`stats.allocated`, glibc `mallinfo2` fallback with a 16 MiB floor) and
`footprint_mib()` reports VmRSS on Linux (`PLIRON_CGU_MEMCAP` becomes
usable off-macOS). JEARENA now warns once via tracing when the flag is
on but no mallctl symbol resolves.
