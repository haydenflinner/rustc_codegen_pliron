# 2026-12-06: wasm drop-glue cap

`PLIRON_INLINE_DROPLIM_WASM=16` is now the wasm drop-glue call-site
threshold. The general `PLIRON_INLINE_DROPLIM=64` still applies off wasm;
the wasm override exists because V8 can inline a hot callee of at most 500
wasm body bytes, so keeping recursive drop glue out of line does not leave
a permanent call there. Once the glue mesh is inlined statically, both the
callee and its callers are past that cutoff and V8 cannot undo it.

Evidence before the flip:

- wasm kernel module `target/v8prof/drop16.wasm` was byte-identical to the
  default FP-shaped build (`153,294` bytes, same sha256), so no kernel can
  lose.
- regex-syntax wasm object: code bytes `323,485 -> 319,795` (-3,690);
  largest drop glue `2,701 -> 323` bytes, no drop glue over 500 bytes.
  An object built with the new `PLIRON_INLINE_DROPLIM_WASM=16` override was
  byte-identical to the experimental `PLIRON_INLINE_DROPLIM=16` object.
- dsa `literate-wasm`, features `eval,squish,cad`, same dsa HEAD
  `fcdee4d8c6a5`: package `41,825,900 -> 40,247,567` bytes (-1,578,333,
  -3.8%); code bytes `35,047,245 -> 33,336,494` (-1,710,751). Functions at
  most 500 bytes `14,001 -> 14,752`; functions over 500 `11,919 -> 11,856`.
  The hot `IdVec<DecId, ResolvedDecl>` drop glue went from one 12,232-byte
  body to 571/579-byte copies, with several other IdVec glue bodies at
  196-408 bytes.
- dsa timing, all results equal. First 9-row run, best-round geomean:
  default pliron/LLVM `1.117`, drop16 `1.103`. Focused 11-round run:
  best-round geomean `1.104 -> 1.078`; `crdt_edits` `1.031 -> 0.937`,
  `game_tetris` `1.075 -> 1.068`, `game_asteroids` `1.182 -> 1.182`,
  `ink_strokes` `1.065 -> 1.049`, `dims_page` neutral at about `1.17`.

The earlier `PLIRON_WASM_HOTCAP=128` experiment was not flipped: it saved
about 1.08 MB of package but was runtime-neutral to slightly worse in the
same nine-row comparison and did not bring the hot glue/visitor callees
under V8's cutoff.

Remaining item-4 work: `dims_page` itself did not move. Its large hot
visitors and `ResolvedAdt::new` remain far over V8's inline cutoff; the
next lever is the non-glue inlining/size cause in that mesh.
