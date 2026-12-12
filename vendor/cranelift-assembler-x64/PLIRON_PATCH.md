# Vendored cranelift-assembler-x64 0.138.0

Runtime assembler crate. Vendored so its build-dep
`cranelift-assembler-x64-meta` resolves to the vendored copy (see
`vendor/cranelift-assembler-x64-meta/PLIRON_PATCH.md` for encoding additions),
plus:
- `src/custom.rs::vzeroupper_zo` emits the fixed zero-operand VEX encoding
  `C5 F8 77` that the table DSL cannot express.
- `src/api.rs` adds a default no-op `RegisterVisitor::start_instruction(&'static str)`
  hook so the generated per-instruction visitor announces its unique table name
  for exact instruction-aware register-operand decisions (`PLIRON_X64_ANYMEM`);
  shape alone cannot distinguish forms such as `test` and `bt`.
