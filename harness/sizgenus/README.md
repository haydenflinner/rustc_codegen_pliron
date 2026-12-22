# sizgenus: native `.text` excess over LLVM by genus (aarch64 Mach-O)

Mirrors the wasm op-genus method (`docs/history/2026-12-22-wasm-op-genus.md`)
for the card's `ctime-v3` inputs. Results and reading:
`docs/history/2026-12-22-native-siz-genus.md`.

- `b.py NAME llvm|pliron TAG [K=V..]`: one pinned `ctime.py` input, release
  dylib, `PLIRON_STEPCACHE=0`, into `target/sizgenus/NAME-TAG` (objects
  extracted from the rlib). `SIZGENUS_OUT` moves the output.
- `genus.sh NAME`: LLVM, default, and the genus ablations (copy passes off,
  `MEMFAST=0`, `FNALIGN=4`+`ALIGN=0`, `INLINE_WARMCALLS=0`, all of them),
  then the residual class table and move contexts.
- `abl.py NAME TAG:K=V,.. ..`: any ablation, class deltas against `-base`.
- `an.py A B [N]`: class table (moves, stack, branches, padding, data islands,
  ...) and the functions that differ most; `mv.py A B`: register moves by
  context (call arguments, before a jump/return, ...).
- `icf.py DIR..`: symbol aliases (LLVM MergeFunctions) and identical bodies
  (same CGU and across CGUs).
- `dup.py DIR..`: machine-outlining potential (greedy repeated sequences,
  LLVM-outliner-like legality: no LR/FP/SP writes), all code and cold only.
- `sites.py NAME`: functions only we emit, by linkage and call sites.
- `pat.py`, `epi.py`, `cgudup.py`: peephole shapes, epilogues, same-symbol
  copies across CGUs.
