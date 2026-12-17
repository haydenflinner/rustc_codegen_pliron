## 2026-12-16 late — cross-shape crash hunt: Linux cannot reproduce

The instrumented dylib (cb81d6a1) built on big-vps. Exhaustive Linux repro
attempts of the Windows 1-CGU-prime / multi-CGU-consume crash, all clean
and byte-identical:

- plain cross-shape (binary crate, 3+ rcgu objects confirmed — rlib leaf
  crates do NOT partition even under stock LLVM: rustc's CGU merger folds
  small CGUs; early repros were same-shape without knowing it)
- cross-edit + cross-shape (850 pipe-hits fire across both)
- TLS references (direct `#[thread_local]` static reads), atomics, statics
- both directions and mixed populations

Key decomposition (`PLIRON_CACHE_KEYDBG=1`) shows positional rebinds of
namespace-1 opaque entries DO fire cross-shape on Linux and rebind
correctly: `beta`/`gamma` carry `u1:N=opaque` entries, `cur` matches across
shapes, output byte-identical. Input tables for these functions are
use-order deterministic across shapes.

The one structural divergence found: std glue shims (lang_start closures)
have input tables that DIFFER in length and entry kinds between shapes —
they are protected because `cur` never matches. A hit on such a function
would misalign positionally, but keying prevents it as long as every
divergence is key-visible.

Windows-only candidates remaining: the emulated-EH shape (every function
references the `__pliron_eh` TLS import; insertion position varies with
nounwind IPO facts which may differ per shape) and COFF/.pdata/.xdata
emission. Neither exists on ELF and the pinned toolchain has no windows
target — reproduction requires the Windows host.

xcgu copies are MIR-level and lowered fresh per CGU — no table-reindexing
hazard there (theory eliminated).

## Stencil decomposition — why cross-shape hits are rare (and correctly so)

With `stencildbg` (component-wise stencil hash decomposition, 97ce4494)
on the windows-msvc-target harness running on big-vps (std cross-built
through the backend with `-Zbuild-std`; no Windows host needed, `link.exe`
absence is irrelevant since only codegen matters):

    shared fns=2014, moves cross-shape:
      sig=1495  dfg=1631  layout=1512  gv=238  srclocs=1  sizedslots=2

The inputs genuinely DIFFER per shape for most functions — this is not a
keying artifact. Mechanism chain: multi-CGU partitioning makes cross-CGU
callees external; externally-visible functions get ABI-lowered signatures
(`windows_fastcall` vs internal `tail`); IPO facts for external callees
are conservative; references carry linkage-dependent `colocated` bits
(`colocated = decl.linkage.is_final()` in cranelift-module
`declare_*_in_func`). All of that lands in the lowered clif, so the pipe
inputs of the same logical function differ per shape — cross-shape hits
are rare because the inputs ARE different, which is semantically correct.

Consequences:

1. The cross-shape crash surface is narrow: only functions whose inputs
   are genuinely shape-stable can hit across shapes. That is the correct
   hit population. The rebind must still be sound for it — the Windows
   crash says it sometimes is not — but most cross-shape contamination
   scenarios simply cannot produce hits, crash or otherwise.
2. Cross-edit same-shape caching (the actual dev-loop use case) is
   unaffected by all of this: shapes don't change between edit cycles.
   The stepcache value proposition stands on same-shape reuse.
3. Cross-CRATE reuse (the Krabby scenario) is likewise unaffected:
   different crates hit the content-keyed entries for identical bodies —
   shape is a property of the compile, and two projects building the same
   dep use the same cargo default shape.
4. The Windows crash mechanism is still open. Everything about the
   windows-target repro environment on big-vps is now in place
   (/tmp/xwin_repro.py, keydbg/stencildbg instrumentation in-tree), but
   the hit population there is small and the crash has not reproduced on
   Linux-hosted compiles in any shape yet. Next step when resumed: force
   the eh-reference shape harder (functions with calls at varying
   positions so the `__pliron_eh` insertion order diverges) and/or
   obtain the original Windows evidence again.

## Final experiment set (2026-12-16 late) — the cache is correct in its design case

Windows-msvc-target harness on big-vps (repro preserved as
`harness/xshape_repro.py`):

- **same-shape cross-edit (the dev-loop case): 2011/2015 hits, no crash** —
  the design case works on the windows shape exactly as intended; only the
  edited function and its dependents miss.
- cross-shape (1-CGU prime, 16-CGU consume): 7/2408 hits — correctly rare,
  inputs genuinely differ per shape; no crash.
- mixed-population (1200-fn prime, 2400-fn superset consume): 7 hits, no crash.
- every Linux-native variation: clean, byte-identical.

The original Windows-host crash remains irreproducible in every constructed
environment. Given that (a) the disk tier is opt-in, (b) the memcache tier
is intra-process only and cannot cross-compile-contaminate, and (c) the
instrumentation now in-tree (`uen-fail-ns` guards refuse kind-mismatched
positional rebinds; cranelift-object reports the wild index and namespace
verbatim) will capture exact evidence if the crash ever recurs, the
investigation is parked here: the merge question is now a judgment call
rather than a blocked-on-data one.
