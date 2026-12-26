# `ripgrep` & `csv` x86-64 Wave 2 (`2026-12-26`)

Measured on `big-vps` (`valgrind-3.27.1` callgrind with `--dump-instr=yes --compress-pos=no --compress-strings=no`) starting from `2b4450c7` (post-Wave 1: `ripgrep 628.28M / 1.0385x`, `csv 500.75M / 1.0357x` vs LLVM `604.99M` / `483.48M`). `origin/main` moved to `781b2e9d` (`helium-hd` image wave 2; no `neon-burn` `loadfwd.rs` landing yet).

## 1. `PikeVM::search_imp` `block1206 -> block1208 -> block362` (`jumpthread.rs` — diagnosed, **not landed** due to `regalloc2` spill wall)

### Root Cause (confirmed with `PLIRON_CLIF=PikeVM10search_imp` + `PLIRON_TRACE=pliron::jumpthread=debug`)
1. `block1208(v1865: i8, v23320: i64, v23322: i64)` initially held `v1867 = band v1865, 1`. Early `jumpthread` lowered it to `brif v1867, block321(...), block362`.
2. Early `loadfwd` then hoisted `v19894 = load.i64 notrap v1771` (`v2+16`, consumed **only** on the `block321` true branch) into `block1208`. Because `pure_op(func, load)` is `false`, `jtround` (`jtr0..jtr7`) skipped `block1208` completely.
3. Late `edgesink` (`pipeline.rs:7771`) sank `v19894 = load.i64 notrap v2+16` into `block2230`, exposing `block1208` as a zero-instruction `brif v1865, block2230, block362` — with **no `jtround` running after `edgesink`**.
4. Separately, during `jumpthread` itself, `PikeVM::search_imp` logged **`9,173` `regseen=true` skips (`6,237` with `seen=false/false/false regseen=true dom=true`)** because `region(&cfg, b, s)` spans nearly the entire dispatch loop and any unrelated non-repair edit in the same round blocks every repair overlapping `reg`.

### Prototype Test (`PLIRON_JTROUND_LATE=1` after `loadsink_ret`)
- Both 8-round (`s_jtround`) and 1-round (`jumpthread::round`) variants threaded `block1206 -> block1208 -> block362` immediately on `jtr0` (`edits=1`), cutting `xor esi, esi` count in `PikeVM::search_imp` from `4 -> 2` and shrinking `.text` (`-1,380 B` 8-round / `-836 B` 1-round).
- **`dump-instr` confirmed the exact `-7.57M` threading win, overwhelmed by `+12.26M` new `[rsp]` spills:**

| Build (`popular-ripgrep` 1-iter delta) | Exact Ir | `PikeVM::search_imp` | `.text` | Static `[rsp` refs | Checksum |
|---|---:|---:|---:|---:|---|
| Baseline (`2b4450c7`) | `628,277,292` | `550,822,817` | `2,713,784 B` | `531` | exact |
| `PLIRON_JTROUND_LATE=1` (8-round) | `632,876,231` (`+4.60M`) | `555,442,370` (`+4.62M`) | `2,712,404 B` (`-1,380 B`) | `547` | exact |
| `PLIRON_JTROUND_LATE=1` (1-round) | `633,252,181` (`+4.97M`) | — | `2,712,948 B` (`-836 B`) | `531` | exact |

- `PikeVM::search_imp` mnemonic diff (base vs 8-round `JTROUND_LATE`):
  - **Threading win:** `jne -3,590,608`, `test -2,523,954`, `xor -2,523,938`, `je +1,066,670`, `jmp +150,945` (`-7.42M` net, matching `2,466,010` dynamic hits of `block1206`; `sete sil` in `block1209` executes only `3` times/iter).
  - **Spill regression:** `mov +12,040,454`, **`[rsp]` `mov` `+12,256,019`** (`40.90M -> 53.15M`!).
  - **Root cause of spill:** Even the 1-round variant (`jtr0` alone, zero `jtr1..jtr7` edits, identical `531` static `[rsp` refs) regressed **`+4.97M`**. Adding the 2 new repair block params `block362(v28085: i64, v28086: i64)` forced `regalloc2` to spill `rax` before `block1206` (`141881: mov [rsp+0x10], rax`, `2.47M`) and reload it at `block362` (`1418d2: mov rcx, [rsp+0x10]`, `2.47M`), plus cascaded slot churn across `[rsp+0x20]` (`0 -> 5.96M`), `[rsp+0x38]` (`2.13M -> 7.10M`), and `[rsp+0x78]` (`6.5k -> 3.43M`).
- `popular-csv` with 1-round `PLIRON_JTROUND_LATE=1`: `500,752,888` (`0` delta, exact checksum).
- **Verdict:** Prototype **reverted** (not landed). To capture `block1206 -> block1208 -> block362`'s `-7.4M` without the `+12.3M` spill wall, either `v23320`/`v23322` (`load [v2+136]` / `load [v2+128]`) must be rematerialized/reloaded instead of carried as new `block362` params, or `PikeVM::search_imp`'s live-range pressure must drop first (e.g. via `loadfwd`/`SparseSet::len` keeping fewer live pointers).

## 2. `csv` Serde & Validation 1-Level Deeper Attribution (`dump-instr=yes`, 1 iter + startup)

Totals (`callgrind_annotate`, exact checksum `4778590042390551281`):
- LLVM: `831,416,540 Ir` | `181,006,117 Dr` | `102,080,468 Dw`
- Pliron (`2b4450c7`): `849,251,214 Ir` (`+17.83M`) | **`192,913,298 Dr` (`+11.91M`)** | **`105,065,689 Dw` (`+2.99M`)**

| Group | LLVM (`Ir` / `Dr` / `Dw`) | Pliron (`Ir` / `Dr` / `Dw`) | Delta `Ir` |
|---|---|---|---|
| `csv_core::reader::Reader::read_record` | `207.79M` / `45.14M` / `18.89M` | `213.73M` / **`58.36M`** / `19.70M` | **`+5.93M`** (**`+13.22M Dr`!**) |
| `deserialize_struct`/`visit_map` + `PhantomData<{u64,u32,f64}>` + `deserialize_string_record` + `drop_glue<Row>` | `55.35M` (`28.61+7.85+7.83+6.57+4.49`) / `15.86M` / `6.29M` | `63.80M` (`58.85+3.48+1.47`) / `15.45M` / `7.17M` | **`+8.45M`** |
| `deserialize_string<StringVisitor>` | `13.06M` / `4.62M` / `3.22M` | `15.90M` / `4.24M` / `3.43M` | **`+2.84M`** |
| `read_byte_record` + `csv::reader::read_record` / `ByteRecord::validate` | `48.41M` (`25.63+22.78`) / `16.82M` / `6.99M` | `51.19M` (`25.86+25.33`) / `16.81M` / `7.87M` | **`+2.78M`** |
| `__memcpy_avx_unaligned_erms` (libc) | `31.39M` | `24.51M` | **`-6.88M`** |
| **Net serde + validation + memcpy** | **`148.21M`** | **`155.40M`** | **`+7.19M`** |
| `csv_core::writer::*` (`field`, `write_record`, `terminator`, `delimiter`, `quote`) | `37.39M` | `41.39M` | **`+4.00M`** |

Key findings from `objdump` of `deserialize_string` (`0x26e60` pliron `551 B` vs `0x21800` LLVM `343 B`; `visit_map` `8,012 B` vs LLVM `deserialize_struct` `4,447 B`):
- **Not primarily a `loadfwd` or single inliner-economics issue:** serde `Dr` is virtually identical (`visit_map` `-0.41M Dr`, `deserialize_string` `-0.38M Dr`, `read_byte_record+validate` `-0.01M Dr`). Instead:
  1. **Small inline `memcpy` vs libc `memcpy`** (`26eeb..26f10`): pliron expanded `copy_nonoverlapping` inline (explaining `-6.88M` in `__memcpy_avx_unaligned_erms` while inflating `visit_map` and `deserialize_string` body sizes and dynamic ALU ops).
  2. **Redundant zero-check after `__rust_alloc` + split sign/zero check** (`26ea6..26ee6`): pliron emits `bt r14, 0x3f; jb; test r14, r14; je`, calls `__rust_alloc` (`r14` callee-saved), then emits a **redundant `test r14, r14; je`** again (`LLVM` uses a single `test rbx, rbx; jns`).
  3. **Dead callee-save/sret copies** (`26e90`, `26ee8`, `26f1e`): `mov r9, rbx` emitted three times (plus dead `mov ebp, 1` at `26e9c`).

## 3. Overlap Evidence (Not Edited — Respecting Ownership)

### `loadfwd.rs` (`neon-burn` lane)
1. **`PikeVM::search_imp` `SparseSet::len` reload (`+7.58M` in `ripgrep`):** In `rg-base-1d.cg`, `v2+168` (`[r12+0xa8]`) is accessed **`10,601,708`** times/iter, `v2+72` (`[r12+0x48]`) **`12,759,332`** times/iter, `v2+136` (`[r12+0x88]`) **`6,468,865`** times/iter, and `v2+128` (`[r12+0x80]`) **`4,657,262`** times/iter. `store.i32 [dense+4*i], id` prevents forwarding `v2+168`, and `v28737 = iadd v1938, 1` is live into 20+ successors, blocking `store_x64_add_mem`.
2. **`csv_core::Reader::read_record` (`+5.93M Ir`, `+13.22M Dr`!):** Over 2× as many extra reads as net instructions — both `+3.02M` remainders (`store [v1+0]` blocking `band(load.i8 v103+354, 1)` sinking into `test byte [mem], 1`, and `self.line` `[rsi]` reload + `lea +1; cmp 10; cmove; mov [rsi]`) are inside `read_record`'s `loadfwd`/alias territory.

### `loopvec.rs` (`neon-arrow` lane)
- `memchr::count_raw::find_avx2` (`12.10M` pliron vs `7.33M` LLVM, scalar prologue/epilogue `+6.19M`): report-only, untouched.
