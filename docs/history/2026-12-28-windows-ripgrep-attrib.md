# `ripgrep` Windows `1.688x` CI Attribution (`2026-12-28`)

## Summary

The `windows-latest` CI `ripgrep` result (**`1.6882x`** on run `52425071404` / `40607225`, **`1.6884x`** on run `52419352564` / `1f4e2ca3`, **`1.6787x`** on run `52437646806` / `325bb80d`) is **not** a Windows ABI, calling-convention, CRT-free, or SEH/EH bug, and **not** timer noise. It is a **CPU-microarchitecture-specific `~1.68–1.70x` cliff** that reproduced identically on **Linux** on CI run `52430323272` (`86786433`), which had **zero** default-on x86-64 codegen changes from `40607225`, while Windows itself dropped to **`1.0398x`** on that same run:

| CI Run | Commit | OS / Runner | LLVM ms | pliron ms | Ratio | Spread |
|---|---|---|---:|---:|---:|---:|
| `52419352564` | `1f4e2ca3` | Linux (`ubuntu-26.04`) | `49.98` | `46.02` | **`0.9208x`** | `0.3%` |
| `52425071404` | `40607225` | Linux (`ubuntu-26.04`) | `50.30` | `47.41` | **`0.9425x`** | `8.9%` |
| **`52430323272`** | **`86786433`** | **Linux (`ubuntu-26.04`)** | **`41.94`** | **`71.46`** | **`1.7041x`** | **`3.6%`** |
| `52437646806` | `325bb80d` | Linux (`ubuntu-26.04`) | `34.99` | `32.00` | **`0.9146x`** | `6.4%` |
| `52419352564` | `1f4e2ca3` | Windows (`windows-2025-vs2026`) | `57.12` | `96.45` | **`1.6884x`** | `2.0%` |
| `52425071404` | `40607225` | Windows (`windows-2025-vs2026`) | `56.90` | `96.05` | **`1.6882x`** | `0.7%` |
| **`52430323272`** | **`86786433`** | **Windows (`windows-2025-vs2026`)** | **`38.19`** | **`39.71`** | **`1.0398x`** | **`5.9%`** |
| `52437646806` | `325bb80d` | Windows (`windows-2025-vs2026`) | `56.68` | `95.16` | **`1.6787x`** | `1.3%` |
| Local (`big-vps`) | `293c6353` | Linux (Intel i7-7700) | `101.11` | `97.26` | **`0.9620x`** | — |

Between Linux runs `52425071404` (`40607225`) and `52430323272` (`86786433`), `git log 40607225..86786433` contains only opt-in `PLIRON_*=1` flags, docs, and CI workflow changes (all 14/14 `ctime-v3` `SIZ` ratios are identical to 2 decimal places), yet LLVM's wall times shifted sharply across crates — indicating a different Azure runner CPU SKU:
- `ripgrep`: LLVM `50.30 -> 41.94 ms` (`-17%`), pliron `47.41 -> 71.46 ms` (`+51%`, **`0.9425x -> 1.7041x`**)
- `httparse`: LLVM `9.03 -> 6.89 ms` (`-24%`), pliron `8.79 -> 7.06 ms`
- `rayon`: LLVM `7.31 -> 6.68 ms` (`-9%`), pliron `8.77 -> 8.48 ms`
- `tokio`: LLVM `22.76 -> 31.20 ms` (`+37%`), pliron `27.09 -> 32.87 ms` (`1.1901x -> 1.0537x`)
- `arrow`: LLVM `27.35 -> 25.24 ms` (`-8%`), pliron `25.90 -> 21.51 ms` (`0.9471x -> 0.8523x`)

## Original Hypotheses Checked

1. **CI timer noise — ruled out.** Raw Windows rounds on `52425071404`: LLVM `56.83, 56.90, 57.06 ms` (`0.4%` spread), pliron `95.85, 96.05, 96.48 ms` (`0.7%` spread). Two independent Windows runs agree to 4 significant digits (`1.6882x`, `1.6884x`), and Linux `52430323272` reproduced `1.7041x` with `3.6%` spread (`73.89, 71.35, 71.46 ms` vs `41.99, 41.90, 41.94 ms`).
2. **CRT-free shims — ruled out.** `.github/workflows/parity-bench.yml` does not set `PLIRON_CRTFREE` during `popular-10 (Windows)`; it builds and links against stock `x86_64-pc-windows-msvc` and `link.exe`.
3. **Windows calling convention (`xmm6-15` saves, shadow space) — ruled out for `ripgrep`.**
   - Callgrind (`--dump-instr=yes`, `ITERS=1`, `647,069,245` total self `Ir`) on `pliron-lin` shows `<regex_automata::nfa::thompson::pikevm::PikeVM>::search_imp` is **`82.49%` (`533,782,078` self `Ir`)** of `popular-ripgrep`. Next largest: `dfa::search::find_fwd` (`4.21%`), `corpus` (`3.32%`), `count_raw::find_avx2` (`1.61%`), `Core::search_slice` (`1.18%`), `SlimAVX2<4>::find` (`1.16%`), `from_utf8` (`0.80%`), `determinize::next` (`0.61%`), `memchr_raw::find_avx2` (`0.39%`).
   - Inside `PikeVM::search_imp`, `call` instructions are **`0.00%` (`13,786` of `533.78M` `Ir`)**; the weighted mix is `heap_load_store` (`34.07%`), `alu_other` (`19.22%`), `cond_branch` (`17.34%`), `cmp_test` (`15.81%`), `stack_mem` (`11.05%`), `uncond_jmp` (`1.79%`), `indirect_jmp` (`0.72%`). `movdqu` is `29.13M` (`5.46%`).
   - Cross-emitting `popular-ripgrep` for `x86_64-pc-windows-msvc` (`-Zbuild-std=core,alloc,std,panic_unwind`) and comparing against `x86_64-unknown-linux-gnu` (`pliron-lin`) and LLVM (`llvm-win`):

| Function | `pliron-win` | `pliron-lin` | `llvm-win` | Notes |
|---|---:|---:|---:|---|
| `PikeVM::search_imp` (body) | `3,164` insns | `3,202` insns | `2,079` insns | `gs:0x58=0`, `eh_reloc=0`, `xmm6-15=0` on both; `rsp_load` `297` win / `370` lin / `288` llvm; `rsp_store` `132` win / `152` lin / `85` llvm |
| `dfa::search::find_fwd` | `2,385` insns | `2,466` insns | `1,643` insns | `gs:0x58=0`, `xmm6-15=0` |
| `hybrid::search::find_fwd` | `2,997` insns | `3,088` insns | `2,391` insns | `gs:0x58=0` |
| `SlimAVX2<4>::find` | `2,208` insns | `2,165` insns | `1,373` insns | `gs:0x58=0`; `vzeroupper` present before exit |
| `count_raw::find_avx2` | `318` insns | `287` insns | `537` insns | `gs:0x58=0`; `vzeroupper` present before exit |
| `memchr_raw::find_avx2` | `202` insns | `192` insns | `166` insns | `gs:0x58=0`; `vzeroupper` present before all exits |
| `memrchr_raw::find_avx2` | `178` insns | — | — | `vzeroupper` present before all 5 `retq`s |
| `LookMatcher::is_word_unicode_negate` | `298` insns | `301` insns | `292` insns | `gs:0x58=0` |
| `try_is_word_character` | `58` insns | `52` insns | — | `gs:0x58=0` |

   - `pliron-win` and `pliron-lin` emit structurally identical `PikeVM::search_imp` bodies (Windows is slightly smaller with fewer stack accesses), and both differ from `llvm-win` in the exact same way (`1.52x` insns, `2.05x` branches, `2.12x` `jmp`, `2.78x` `leaq`, `0` vs `4` `tzcntl`, and **8 inline `.text` jump tables** vs LLVM's `.rdata` jump tables).
   - Undefined-symbol diff between `pliron-win` and `llvm-win` on `popular_ripgrep.o` and `libregex_automata` shows only expected EH/TLS symbols (`__pliron_eh`, `__pliron_seh_personality`, `_CxxThrowException`, `rust_eh_personality`, `_tls_index`).

## Side Findings (Real Windows Codegen Issues, Not the `1.688x` Cause)

1. **`__pliron_eh` / `CoffTlsGetAddr` bloat under default-on `PLIRON_SEH` (explains Windows `ctime-v3` `SIZ` gap `+9` to `+28` pts):**
   - `pliron-clif-lower/src/lower.rs:6434-6439` emits `eh_tls_addr()` (`movl _tls_index(%rip), %eax; movq %gs:0x58, %rcx; movq (%rcx,%rax,8), %rax; leaq __pliron_eh(%rax), %rax` — 26 B, 2 relocs) in `block0` whenever `eh_data.is_some()`, and `pliron.eh.exn` (`lower.rs:13064`) rematerializes it across landing pads even when `PLIRON_SEH` is on:
     - `libregex_automata`: `1,639` sites (`~42.6 KB`, ~`21%` of the `+200 KB` COFF `.text` gap vs `llvm-win`; `920,978 B` vs `720,999 B`, `1.277x`)
     - `libregex_syntax`: `815` sites (`~21.2 KB`)
     - `libgrep_regex`: `331` sites (`~8.6 KB`)
     - `libaho_corasick`: `267` sites (`~6.9 KB`; `264,989 B` vs `207,896 B`, `1.275x`)
     - `popular_ripgrep.o`: `85` sites (`~2.2 KB`; `Core::search_slice` has `5`, `main` has `9`)
     - `libmemchr`: `0` sites (still `28,195 B` vs `21,894 B`, `1.288x`)
   - None of the hot `ripgrep` inner loops (`PikeVM::search_imp`, `dfa::search::find_fwd`, `hybrid::search::find_fwd`, `SlimAVX2`, `memchr`, `LookMatcher`, `try_is_word_character`) contain `%gs:0x58`.
2. **Legacy-SSE `movdqu` for Win64 `xmm6..15` callee saves in AVX2 functions:**
   - `SlimAVX2<4>::find`, `count_raw::find_avx2`, `memchr_raw::find_avx2`, and `memrchr_raw::find_avx2` save/restore `xmm6..15` with non-VEX `movdqu` instead of `vmovdqa` (LLVM uses `vmovdqa`). Every exit path checked emits `vzeroupper` before `movdqu` and `retq`, so this does not cause dirty-upper-YMM penalties in `PikeVM::search_imp`.

## Recommended Next Steps

1. **Log runner CPU SKU in `.github/workflows/parity-bench.yml`** (`lscpu` on Linux, `Get-CimInstance Win32_Processor` on Windows) so CI runs identify which CPU SKU hits the `~1.70x` `ripgrep` cliff vs `0.92–0.94x`.
2. **Test the two `PikeVM::search_imp` hypotheses on the `1.70x` CPU SKU** (can be A/B'd directly on a Linux CI run or matching local CPU):
   - Moving Cranelift x64 jump tables out of `.text` into `.rodata`/`.rdata` (`vendor/cranelift-codegen/src/isa/x64/inst/emit.rs:888-909` currently always calls `sink.defer_jump_table(...)`; `PLIRON_X64_CONSTRO` only moves constant pools on ELF).
   - Reducing `PikeVM::search_imp` branch/code bloat (`3,164` vs `2,079` insns, `790` vs `386` branches, `261` vs `123` `jmp`, `353` vs `127` `leaq`), which may exceed μop-cache/BTB capacity on the `1.70x` SKU.
3. **Separate Windows `SIZ` follow-up:** investigate why `pliron.eh.exn` / `CoffTlsGetAddr` emits `1,639` `%gs:0x58` sequences in `regex-automata` (and similar cold-pad bloat across `futures-util` `0.94x -> 1.22x`, `serde-derive` `0.83x -> 1.03x`, `aho-corasick` `1.11x -> 1.27x`).
