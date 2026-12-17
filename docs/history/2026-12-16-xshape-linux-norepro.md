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
