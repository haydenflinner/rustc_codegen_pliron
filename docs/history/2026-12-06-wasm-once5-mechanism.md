# 2026-12-06: why once mode 5 missed the mesh

A code read of `pliron-ir-opt/src/inline.rs` answers the mechanism
question before another measurement iteration. Mode 5 does not interfere
with the merge mechanics: it is only an extra admission predicate in the
same free-inline decision as mode 4. Ordering, `free_used`, call-site
rewriting and the loop-free-site waiver are unchanged. If a callee is
admitted the merge is exactly mode 4's merge; if it is rejected nothing
is consumed or poisoned.

The filter itself explains the failure. Mode 5 requires the whole looped
callee to be large (`ci.n >= 800`) and globally warm-call-dense
(`nwarm * 100 >= nwarm_ops`). The ResolvedAdt/iterator mesh is instead a
chain of individually smaller looped adapter bodies; no single body has
to clear the 800-op bar for the chain to merge under mode 4. Thus the
mode-5 result is evidence that the size/global-density proxy filtered
out the target, not evidence that call-carrying structure is the wrong
distinction.

The cleaner semantic split is structural rather than size-based: iterator
glue is a loop whose body carries warm calls onward into the rest of the
adapter chain; allocator and arithmetic loops are leaf-ish inside their
loop even when the whole function contains calls elsewhere. A bounded
mode-6 experiment should therefore ask whether the looped callee has a
warm call inside one of its loop blocks, not whether the whole callee is
large or globally dense. That distinction needs loop-block-aware call
analysis in the inliner and a fresh dsa measurement; it is not justified
to infer success from mode 5's failure alone.
