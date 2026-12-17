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

## Suspect under test

`ca35648b` inliner compile-time wave (call-site worklist +
cost-setup memoization + specref caches): it added unconditional
run-scope maps — `refsetups` (per-callee block/pred/alias/escape sets),
`tagcache`, `specref_images` (decoded const images), `spec_cache`,
`specref_lean_cache` — concurrent ×8 workers, freed at `run()` end but
resident ~10-20 s under default jemalloc decay. Dylib at `ca35648b`
queued on the build-lock; if it reproduces ~880-900 the wave is
exonerated and the bisect continues earlier/later; if ~690 the wave is
the dominant term.

## Instrumentation added

`PLIRON_MEM_MARK=1` marks now carry `live=<MiB>` (jemalloc
`stats.allocated`, glibc `mallinfo2` fallback with a 16 MiB floor) and
`footprint_mib()` reports VmRSS on Linux (`PLIRON_CGU_MEMCAP` becomes
usable off-macOS). JEARENA now warns once via tracing when the flag is
on but no mallctl symbol resolves.
