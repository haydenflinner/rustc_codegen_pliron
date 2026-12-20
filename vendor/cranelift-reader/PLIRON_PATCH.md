# Vendored cranelift-reader 0.138.0

Local changes vs the crates.io release, all marked `PLIRON:`:

- `src/parser.rs`: a `Scatter` instruction-format arm for the `vscatter`
  CLIF opcode (`vscatter flags x, p, idx+off` — three SSA values plus an
  offset32). The parser matches exhaustively on `InstructionFormat`, so
  the new variant added for `vscatter`/`vgather` in
  `vendor/cranelift-codegen-meta` (patch 3) needs this crate patched.
- `src/parser.rs`: in `match_uimm128`, return a parse error when a hex
  literal exceeds `expected_size` bytes instead of panicking in
  `ConstantData::expand_to`, now that `ConstantData::from_str` accepts
  256/512-bit literals (`parse_wide_vector_constants`).

Drop this copy once the opcodes are upstream or no longer vendored.
