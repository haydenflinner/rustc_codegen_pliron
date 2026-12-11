# Vendored cranelift-assembler-x64 0.138.0

Runtime assembler crate. Vendored so its build-dep
`cranelift-assembler-x64-meta` resolves to the vendored copy, plus one
PLIRON custom encoder: `src/custom.rs::vzeroupper_zo` emits the fixed
zero-operand VEX encoding `C5 F8 77` that the table DSL cannot express.
