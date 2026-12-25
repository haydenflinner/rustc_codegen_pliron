# Why cranelift-object is vendored

Vendored from crates.io cranelift-object 0.138.0 for four changes, each
marked `PLIRON:` in `src/backend.rs`. They serve patches described in
`vendor/cranelift-codegen/PLIRON_PATCH.md`:

- `Reloc::ElfX86_64GotTpOff` maps to `R_X86_64_GOTTPOFF`, for initial-exec
  ELF TLS (`tls_model = "elf_ie"`, item 3).
- `define_function_inner` raises each function symbol's alignment to the
  ISA's `function_alignment().preferred` (now 16 on x64; wider only when
  the function buffer requests it, for example a `PLIRON_LOOPALIGN=32`
  loop or explicit function alignment), so buffer-relative loop-header
  alignment (item 16) holds in the final image.
- `define_function_inner` places a function `PLIRON_PLACE_PHASE` bytes
  past a 64-byte boundary behind a never-executed pad (measurement aid,
  default 0 = off; cranelift-codegen item 135).
- `ObjectModule::define_function_alias(func, target)` defines `func` as a
  second symbol on `target`'s body (same section, offset and size), for
  `PLIRON_MERGEFN` (MergeFunctions at emission, `pliron-clif-lower`
  `lower.rs` `merge_plan`; `docs/history/2026-12-22-native-siz-attack.md`).

- `PLIRON_X64_CONSTRO`: `define_function_with_control_plane` and
  `define_function_bytes` (the latter through `pliron_stash_consts`, a
  thread-local the lowering sets around the call) place a function's
  out-of-line constants (`MachBuffer::const_refs`/`const_pool`) in
  `.rodata`, each distinct `(bytes, align)` once per object
  (`ObjectModule::const_pool`), and emit an `R_X86_64_PC32` relocation
  against the section symbol for each use (`pliron_const_relocs`; ELF only).
  `define_function_inner` returns the function's offset too.

0.138.0 sync note: the 0.136.7 local Mach-O `N_NO_DEAD_STRIP` ordering fix is
dropped as upstreamed. Upstream now applies the mutation after
`add_symbol_data`/`add_symbol_bss`, avoiding object 0.40's frozen
`N_UNDF|N_EXT` type for `#[used]` data (the proc_macro dylib failure fixed
locally in the 0.136.7 cycle).
