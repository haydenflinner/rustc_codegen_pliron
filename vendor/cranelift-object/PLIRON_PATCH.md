# Why cranelift-object is vendored

Vendored from crates.io cranelift-object 0.136.7 for two changes, each marked
`PLIRON:` in `src/backend.rs`. Both serve patches described in
`vendor/cranelift-codegen/PLIRON_PATCH.md`:

- `Reloc::ElfX86_64GotTpOff` maps to `R_X86_64_GOTTPOFF`, for initial-exec
  ELF TLS (`tls_model = "elf_ie"`, item 3).
- `define_function_inner` raises each function symbol's alignment to the
  ISA's `function_alignment().preferred`, so buffer-relative loop-header
  alignment (item 16) holds in the final image.
- `define_function_inner` places a function `PLIRON_PLACE_PHASE` bytes
  past a 64-byte boundary behind a never-executed pad (measurement aid,
  default 0 = off; cranelift-codegen item 135).
- `define_data` applies the Mach-O `N_NO_DEAD_STRIP` mutation for
  `used` data only AFTER the symbol is placed in its section. object
  0.40's `symbol_flags_mut` freezes a concrete `n_type` computed from the
  symbol's current section into `symbol.flags` and the writer emits it
  verbatim (0.39 recomputed `n_type` from the final section at write
  time); mutating before placement froze `N_UNDF|N_EXT` while `n_sect`
  pointed at the real section — an nlist the linker reads as a common
  symbol, so every `#[used]` data object (e.g.
  `__rustc_proc_macro_decls`) lost its contents and relocations to dead
  stripping. Latent upstream in 0.136.7; unobserved there because
  wasmtime emits no `used` Mach-O data.
