# Vendored cranelift-assembler-x64 0.138.0

Runtime assembler crate — no source changes of its own. Vendored only so its
build-dep `cranelift-assembler-x64-meta` resolves to the vendored copy (see
`vendor/cranelift-assembler-x64-meta/PLIRON_PATCH.md` for the `psadbw`
encoding addition).

Update 2026-12-12: `src/api.rs` now has a default no-op
`RegisterVisitor::start_instruction(&'static str)` hook. The generated
per-instruction visitor announces its unique table name through this hook so
the x64 backend can make exact instruction-aware register-operand decisions
(`PLIRON_X64_ANYMEM`); shape alone cannot distinguish forms such as `test`
and `bt`.
