# Opt-in Edge-Only CLIF `Opcode::Undef` v1 (`PLIRON_CLIF_UNDEF=1`, `2026-12-26`)

Implements the edge-only v1 blueprint from [`2026-12-26-x64-zero-reuse-and-undef-design.md`](2026-12-26-x64-zero-reuse-and-undef-design.md). **Opt-in only** (`PLIRON_CLIF_UNDEF=1`); `DEFAULT_ON` is unchanged.

## 1. Implementation

| File | Change |
|---|---|
| `vendor/cranelift-codegen-meta/src/shared/instructions.rs` | Appended nullary polymorphic `undef` opcode after `x86_vextract128` (no existing opcode numbers shifted). |
| `vendor/cranelift-codegen-meta/PLIRON_PATCH.md` | Documented `undef`. |
| `vendor/cranelift-codegen/src/isa/x64/lower.isle` | Lower `(undef _)` to zero-byte `gpr_uninit_value` / `xmm_uninit_value` (distinct priorities `0..6` for `fits_in_64`, `F16`, `F32`, `F64`, `F128`, `multi_lane`, `I128`). |
| `vendor/cranelift-codegen/src/machinst/mod.rs` | Added `MachInst::is_uninit_def(&self) -> bool { false }`. |
| `vendor/cranelift-codegen/src/isa/x64/inst/mod.rs` | Implemented `is_uninit_def` matching `Inst::GprUninitializedValue \| Inst::XmmUninitializedValue`. |
| `vendor/cranelift-codegen/src/machinst/vcode.rs` | Gated on `PLIRON_CLIF_UNDEF=1` (`UNINIT_ELIDE`), tracks `uninit_gprs`/`uninit_xmms`/`uninit_slots` per basic block (reset on entry/call/term/`args`), and skips `Edit::Move` whose source is uninitialized (propagating uninit to destination reg or spill slot). Does **not** rely on `regalloc2::edit_vregs` (which holds the successor param, not the incoming `undef` source). |
| `vendor/cranelift-interpreter/src/step.rs` | `Opcode::Undef` evaluates to deterministic zero (`DataValue::read_from_slice_le(&[0u8; 16][..n], ty)`). |
| `pliron-clif-opt/src/diffcheck.rs` | Extends the existing `Facts::undef` replay hook: when `data.opcode() == Opcode::Undef && s.stack_fill != 0`, flips the result to `s.stack_fill` (`0xa5`). `before` runs with `0` and replays with `0xa5` on mismatch, so refining `Opcode::Undef` to any value reports inconclusive (no false positive) while a mismatch in any determined value still fails (no blind spot). |
| `pliron-clif-lower/src/lower.rs` | `FnLower::undef_any` emits `self.b.ins().undef(t)` only when `x64 && PLIRON_CLIF_UNDEF=1` for `I8|I16|I32|I64|F32|F64`, strictly at `ConstVal::Undef` (`7973`) and `UndefOp\|PoisonOp` (`9761`) — **`seal_all_blocks()` (`6375`) and `PLIRON_LTUNDEF` (`12727`) are excluded.** A post-`seal_all_blocks()` edge-only pass keeps `Opcode::Undef` exclusively on `jump`/`brif` destination `BlockArg::Value` slots, materializes `0` for all non-edge uses (including `brif`'s condition and all `inst_args`), and removes unused `Opcode::Undef` defs. |
| `pliron-clif-opt/tests/clif_undef.rs` | 4 unit tests: reader round-trip + `dgvn`/`lcse` opacity, `diffcheck` flip-on-replay (both `i64`/`f64` refinement and real-bug detection), x64 zero-byte lowering (`0` `gpr_zero`/`xmm_zero` for `undef` vs `>=2` for `0`), and x64 `Edit::Move` elision. |

## 2. Verification

- Local (macOS aarch64): `cargo build` clean; `cargo test -p pliron-clif-opt --test clif_undef` 2/2 passed.
- `big-vps` (x86-64 Linux): `cargo test -p pliron-clif-opt --test clif_undef` **4/4 passed** (including both x64 codegen tests); `cargo build --release` clean.
- **`PLIRON_VERIFY=full` with `PLIRON_CLIF_UNDEF=1`:** clean `EXIT 0` on `popular-csv`, `popular-tokio`, and `popular-rayon`.
- Checksums: **6/6 exact matches** across all 6 crates containing `Opcode::Undef`.

## 3. `Opcode::Undef` Census & 9-Crate x86-64 Sweep (`4048238a` + patch)

Measured with `PLIRON_CLIF_UNDEF=1` vs default release dylib under callgrind (`x1`, `nice -n 10`, contention-immune exact counts):

| Crate | CLIF files | Files w/ `undef` | Total `undef` ops | `def` (`x1` Ir) | `u1` (`x1` Ir) | Delta (`Ir`) | `.text` | Checksum |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **`tokio`** | 828 | 12 | 20 | `278,256,000` | `278,136,002` | **`-119,998 (-0.04%)`** | **`-88 B`** | OK |
| **`image`** | 4,525 | 16 | 25 | `417,182,446` | `417,181,518` | `-928` | `+464 B` | OK |
| **`zstd`** | 397 | 1 | 1 | `597,176,313` | `597,176,311` | `-2` | `0 B` | OK |
| **`csv`** | 539 | 1 | 1 | `846,339,035` | `846,338,955` | `-80` (`sub: 0`) | `0 B` | OK |
| **`rayon`** | 603 | 5 | 10 | `95,716,404` | `95,717,349` | `+945` | `+216 B` | OK |
| **`ripgrep`** | 3,630 | 34 | 42 | `660,839,752` | `660,886,251` | `+46,499` | `+352 B` | OK |
| `httparse` | 43 | 0 | 0 | — | — | `0` | — | — |
| `blake3` | 305 | 0 | 0 | — | — | `0` | — | — |
| `sha2` | 325 | 0 | 0 | — | — | `0` | — | — |
| **Total** | **11,195** | **69** | **99** | — | — | **`-74,464 Ir`** | **`+944 B`** | **6/6 OK** |

Top resolved self-Ir deltas:
- **`tokio`:** `<tokio::sync::oneshot::Receiver<u64> as Future>::poll` **`-120,000 Ir`** (`2,680,000 -> 2,560,000`, `-4.48%`, size `0x2f8 -> 0x2e0` `-24 B`).
- **`ripgrep`:** `<aho_corasick::dfa::Builder>::finish_build_one_start` `+46,675 Ir` (`173,229 -> 219,904`, one-time DFA build; size actually shrank `0xa0a -> 0x981` `-137 B`).
- **`image`:** `fdeflate::huffman::build_table` `-1,230 Ir`; `<CicpRgb>::cast_pixels_by_layout` `+3,747 Ir`.

## 4. Why `csv` `Row::visit_map` Did Not Move (Key Finding for v2)

`popular-csv` sub-iter exact count was unchanged at `497,838,924 Ir` (`visit_map` self `114,125,032 Ir`, `7,876 B`, `23c25: pxor xmm0, xmm0` `66,991×` and `251c4: pxor xmm0, xmm0` `535,928×` both unchanged).

**Root cause:** across all 539 CLIF files in `popular-csv`, `ConstVal::Undef` + `UndefOp` + `PoisonOp` emitted **only 1** `Opcode::Undef` (`serde_c_2add4add.15.clif:2914`, `block83 -> block90`). `Row::visit_map` contained **0** `Opcode::Undef` ops:
- `v4894..v4922`, `v5042..v5082`, `v5705..v22529` are zero-initialized in `block0` by Cranelift's SSA builder / `seal_all_blocks()` (`lower.rs:6375`, intentionally excluded from v1).
- `v127 = iconst.i64 0`, `v132 = f64const 0.0`, `v138 = iconst.i32 0` (lines `491-502` of `visit_map.clif`, shared across `jump block1`'s `id`, `lat`, `lon`, `pop` discriminant and payload args) are lowered as `ConstVal::Zero` / `ConstVal::Bits(0)` before `seal_all_blocks()`.

**Generalization to other derived-`Deserialize` consumers:** `serde_derive`'s generated `Visitor::visit_map` follows the identical pattern (`let mut field_i: Option<T> = None;` loop with discriminant+payload phis on `block1`) across `csv`, `serde_json`, and `toml`, so `v1` alone hits only the rare `ConstVal::Undef`/`UndefOp` edges (`99` across `11,195` functions, notably winning `-120k Ir` on `tokio`'s `oneshot::Receiver::poll` state machine). Reaching `visit_map`'s `pxor xmm0, xmm0` (`535,928×`) requires **v2**:
1. Auditing `seal_all_blocks()` (`lower.rs:6375`) to prove which undefined-variable fills are strictly dead-on-edge payload paths.
2. Emitting `UndefOp` instead of `ConstVal::Zero` for uninitialized `Option::None` enum payloads in `pliron-ir-opt` / `src/consts.rs`.
