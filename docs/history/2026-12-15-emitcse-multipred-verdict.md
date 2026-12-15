# 2026-12-15 — EMITCSE multi-pred meets: provable, inert (verdict)

Lane `carbon/flate2-regex-x64`. Follow-up to `PLIRON_EMITCSE`
(`fa2cde50`, default-on `8dfd36bc`): could the emit-order preg->slot
mirror seed block entries that have *multiple* predecessors, not just a
proven sole entry?

## The provable set

The safe extension is: seed `mirror` at B's entry from the *intersection*
of every predecessor's exit map, keeping a `preg -> slot` fact only when
**all** vcode preds were already emitted (an `out_mirror` entry) and all
their maps carry the fact identically. A not-yet-emitted pred is a
backward edge whose emitted in-edge arrives later with unknown state;
the existing entry poisons (EDGEMERGE/BJALIAS aliases, EDGEHOIST retarget
destinations, TAILDUP-copy successors, indirect-branch targets, the
stack-switch save block) stay required. Implemented as `EMITCSE=2` and
instrumented: `MEET` lines when a multi-pred seed ran, `MEETNP` when a
clean multi-pred entry was refused on an unemitted pred.

## Measured: meets exist, suppress nothing

`clif-check codegen` on the std corpus (5,427 fns, x86-64):

- 132 multi-pred blocks seeded under `=2` (106 empty, 26 carrying
  exactly one fact); 578 more refused on an unemitted predecessor.
- `insts 498830` / weighted `6272710` — **identical to `=1`**: the 26
  seeded facts suppressed zero moves.

The result is structural, not a bug: a fact that survives the meet
describes a preg that already holds the slot's content on *every*
in-edge — which is precisely the state where the block's param is
register-allocated into that preg, so the consumer reads the preg and
nothing re-reads the slot. The redundant fills EMITCSE removes are
created by EDGEHOIST's physical reordering of a *single* branch's own
edge block; at a real CFG join, ra2 already emits each pred's fills on
that pred's edge, and a preg filled on all edges is by construction the
alloc the block uses.

Two adjacent extensions were considered and rejected on the same data:
entering on facts that hold over *all but one* pred has no proof path
(the dissenting edge is exactly the emitted in-edge that could not be
checked); tracking "slot's value is live in *some* preg" to rewrite a
`slot->preg2` fill as a `preg->preg2` copy saves no instructions.

## Verdict

Keep the sole-entry restriction. The multi-pred class is provable but
empty at the consumer; if a future pass (a TAILDUP variant that
re-executes predecessor tails, say) manufactures the same physical
duplication, the `=2` machinery is the 30-line diff this note describes.
