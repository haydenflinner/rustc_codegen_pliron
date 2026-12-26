# CLIF `Opcode::Undef` v2: `seal_all_blocks()` Audit, `alt_zero` Fix, and 9-Crate Sweep (`2026-12-26`)

Follow-up to [`2026-12-26-clif-undef-v1.md`](2026-12-26-clif-undef-v1.md). **Flip decision: keep both `PLIRON_CLIF_UNDEF` and `PLIRON_CLIF_UNDEF_SEAL` opt-in** (`DEFAULT_ON` unchanged).

## 1. Severity Check: Default `main` Is Clean

The `vcode.rs` `alt_zero` / `uninit_elide` bug found during `u1s` testing **cannot happen on default `main`**:
- `uninit_elide` is strictly gated on opt-in `PLIRON_CLIF_UNDEF=1` (`vendor/cranelift-codegen/src/machinst/vcode.rs:3107`).
- The dropped `Edit::Move` store exists solely inside `if uninit_elide` (`vcode.rs:7120`).
- Default-on `PLIRON_X64_ZERO_REUSE` (`vcode.rs:3117`) never skips `Edit::Move` stores and already clears/updates `zero_gprs`/`zero_xmms` inside `if let Some(ref z) = alt_zero` (`vcode.rs:6961`).

No default-pipeline binaries or exact-count measurements are affected.

## 2. Exhaustive `seal_all_blocks()` Soundness Audit (`lower.rs:6375`)

`pliron-clif-lower/src/lower.rs` declares only two kinds of Cranelift `Variable`:
1. **`exn` (`lower.rs:6253`):** unconditionally initialized to `0` at entry `pb == pblocks[0]` (`lower.rs:6359`) and overwritten at catch pads (`lower.rs:11140`). Never triggers `seal_all_blocks()` zero insertion on any reachable path.
2. **`self.vars[&alloca]` (`lower.rs:6255-6263`):** populated exclusively from `self.st.promoted` (`sroa.rs:1571, 2433`, `inline.rs:7296`, `irunroll.rs:1614`). `sroa::validate` (`sroa.rs:2743-2764`) guarantees every use is strictly a `LoadOp`, a `StoreOp` at operand 1 (matching leaf layout), or `llvm.lifetime.{start,end}` — zero escapes, zero `memcpy`, zero `memset`, zero partial stores.

`cranelift-frontend-0.138.0/src/ssa.rs:71-74, 148-182` confirms `seal_all_blocks()` calls `emit_zero` solely for variables read on paths with no dominating `def_var`. Therefore every `seal_all_blocks()` zero is genuinely uninitialized stack memory (`undef`) in LLVM/MIR semantics.

### Correction to `2026-12-26-csv-x64-none-payload.md`

Inspecting `; diffcheck-undef:` (note: the corpus header key is `; diffcheck-undef:`, not `undef=`) in `Row::visit_map`'s `.clif` showed **199** `seal_all_blocks()` entries, including **93 of 107** `jump block1(...)` args (`v4894..v4922`, `v5042..v5082`, `v5705..v22529`). `v127` (`iconst.i64 0`), `v132` (`f64const 0.0`), and `v138` (`iconst.i32 0`) are **not** in `; diffcheck-undef:` (they are `ConstVal::Zero` / `Bits(0)`).

## 3. Changes Made

1. **`pliron-clif-lower/src/lower.rs`:**
   - Added opt-in `PLIRON_CLIF_UNDEF_SEAL=1` (requires `PLIRON_CLIF_UNDEF=1`): replaces `seal_all_blocks()`-emitted `Iconst | F32const | F64const` (`I8|I16|I32|I64|F32|F64`) in-place with `InstructionData::NullAry { opcode: ir::Opcode::Undef }`, then runs the existing edge-only pass.
   - Pushed replacement zeros materialized for non-edge uses (`new_undef_zeros`) back into `self.undef`.
2. **`vendor/cranelift-codegen/src/machinst/vcode.rs` (opt-in `uninit_elide` bugfix):**
   - Inside `if let Some(ref z) = alt_zero` (lines `6950-6959`), added `if uninit_elide` to clear `uninit_gprs`/`uninit_xmms` for `preg_ops[iix.index()].1` even when `skip_az` elides the zero.
   - **Root cause it fixed:** on `popular-csv` with `u1s`, `Row::visit_map` panicked on record 2 with `duplicate field 'lat'` (even with `UNDEFPHI=0` and `ZERO_REUSE=0`). `249d0` tested `[rsp+0x58]` (`lat.disc`, initialized from `v127 = 0`), which was never stored in the prologue because `zero_flags` rewrote `movl eax, 0` into `alt_zero = Some(xor eax, eax)` at `23d1b` without clearing `rax`'s stale `uninit` bit, causing `Edit::Move { from: rax, to: [rsp+0x58] }` to be silently dropped.

## 4. `ripgrep` `finish_build_one_start` Diagnosis (`+46,675 Ir`)

- `finish_build_one_start.305.clif` has **0** `undef.` ops after lowering (and 38 entries in `; diffcheck-undef:`).
- Pushing `new_undef_zeros` back into `self.undef` did **not** change it (`def=214,908` vs `u1=261,805`, `+46,897 Ir` in both runs; `+46,675 Ir` on the final sweep).
- Disassembly shows the hot byte loop (`13,636×`) un-rotated under `u1` (`add r10, 1; cmp r10, 0x100; jb` in `def` vs `cmp r10, 0x100; jae ... lea rcx, [r10+1]; xor r8d, r8d; mov r10, rcx; jmp` in `u1`), while function size shrank (`2,524 B -> 2,466 B`, `-58 B`).

## 5. Verification & 9-Crate x86-64 Sweep (`big-vps`, callgrind `x1`, 9/9 Exact Checksums)

- `PLIRON_VERIFY=full` with `PLIRON_CLIF_UNDEF=1 PLIRON_CLIF_UNDEF_SEAL=1`: **EXIT 0** on `csv`, `tokio`, and `rayon`.
- `PLIRON_DIFFCHECK=step` on `popular-csv` with `u1s` reported only 3 pre-existing `clif_constload` diffs (`ryu::pretty::format{32,64}` and `csv::error::Error::type_id`), zero `undef`-related diffs.

| Crate | `def` (`x1` Ir) | `u1` (`UNDEF=1`) | `du1` | `u1s` (`+UNDEF_SEAL=1`) | `du1s` | `.text` (`u1`) | `.text` (`u1s`) | Checksum |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **`csv`** | `847,328,180` | `847,328,186` | `+6` | `847,290,928` | **`-37,252`** | `0 B` | `+268 B` | OK |
| **`tokio`** | `278,256,248` | `278,136,229` | **`-120,019`** | `277,134,775` | **`-1,121,473`** | `-88 B` | `+304 B` | OK |
| **`ripgrep`** | `652,797,383` | `652,843,358` | `+45,975` | `652,907,551` | `+110,168` | `+128 B` | `+7,812 B` | OK |
| **`image`** | `416,058,232` | `416,057,295` | `-937` | `477,880,063` | **`+61,821,831`** | `+464 B` | `-68 B` | OK |
| `rayon` | `95,715,926` | `95,715,102` | `-824` | `95,712,857` | `-3,069` | `+216 B` | `+244 B` | OK |
| `httparse` | `126,805,689` | `126,805,598` | `-91` | `127,085,689` | `+280,000` | `0 B` | `+320 B` | OK |
| `blake3` | `106,000,407` | `106,000,434` | `+27` | `105,999,383` | `-1,024` | `0 B` | `0 B` | OK |
| **`zstd`** | `608,010,609` | `608,010,567` | `-42` | `599,312,427` | **`-8,698,182`** | `0 B` | `+216 B` | OK |
| `sha2` | `109,981,200` | `109,981,158` | `-42` | `109,981,201` | `+1` | `0 B` | `0 B` | OK |
| **Total** | — | — | **`-75,947`** | — | **`+52,351,000`** | **`+720 B`** | **`+9,096 B`** | **9/9 OK** |

### Key Function Deltas Under `u1s`

- **`csv` `Row::visit_map`:** **`44,847,201 -> 43,373,399` (`-1,473,802 Ir`, `-3.29%`)** — loop-header `252a4: pxor xmm0, xmm0` **eliminated** (`pxor 2 -> 1`, only prologue `23d01` remains; `xor 33 -> 40`, `7,876 -> 7,956 B`), `core::ptr::drop_glue::<Row>` **`-535,928 Ir`**, `Reader::read_byte_record` **`-202,527 Ir`**.
- **`zstd`:** `<MatchGenerator>::next_sequence` **`-4,191,270 Ir`** (`196.6M -> 192.4M`).
- **`tokio`:** `<mpsc::list::Rx<u64>>::pop` **`-1,499,973 Ir`** (`7.32M -> 5.82M`, `-20.5%`).
- **`image` (blocker against flipping `u1s`):** `png::filter::filter_internal` **`1,535,142 -> 29,670,396` (`+28,135,254 Ir`, 19.3×)** — checksum stays exact, so an `undef` path likely degrades adaptive PNG filter selection or prevents loop/SIMD optimization there.

## 6. Verdict

Keep both `PLIRON_CLIF_UNDEF` and `PLIRON_CLIF_UNDEF_SEAL` **opt-in**:
- `u1` alone is nearly neutral overall (`-75,947 Ir`, `+720 B`, `tokio -120k`, `ripgrep +46k`).
- `u1s` proves the `seal_all_blocks()` `undef` hypothesis **works as designed** (`csv` `visit_map` loop-header `pxor` eliminated, `-1.47M`; `zstd -8.70M`; `tokio -1.12M`), but `image` `png::filter::filter_internal` `+28.14M` (`image +61.82M` total) makes flipping `u1s` unacceptable until that single function is diagnosed.
