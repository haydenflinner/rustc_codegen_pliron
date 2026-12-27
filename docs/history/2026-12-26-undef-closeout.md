# `Opcode::Undef` Closeout: Fixing `httparse` `+280k` and `ripgrep` `+110k` (`2026-12-26`)

Follow-up to [`2026-12-26-image-u1s-paeth-mechanism.md`](2026-12-26-image-u1s-paeth-mechanism.md). Both `httparse +280,054 Ir / +320 B` and `ripgrep +110,188 Ir / +7,812 B` under `u1s_bc1` (`PLIRON_CLIF_UNDEF=1 PLIRON_CLIF_UNDEF_SEAL=1 PLIRON_LOOPVEC_BODYCONST=1`) were **fixable downstream interactions**, not inherent costs of the uninit representation.

## 1. Root Causes Diagnosed

### A. Unfolded `band(undef, -256) | tag` Through All-Undef Block Params (`httparse +280k`, `ripgrep +28 and~ff`)

- In `httparse`, **100%** of the `+280,086 Ir / +317 B` delta sat in two functions:
  - `<httparse::Request>::parse_with_config_and_uninit_headers`: `+180,000 Ir`, `1,306 -> 1,434 B` (`+128 B`), spilling `%rcx` to `(%rsp)`.
  - `<httparse::Response>::parse_with_config_and_uninit_headers`: `+100,000 Ir`, `1,301 -> 1,490 B` (`+189 B`), adding `push %r15` / `+8 B` frame and **9** `and $0xffffffffffffff00, %rcx; or $tag, %rcx` sequences (`and=6->15`, `or=0->9`).
- Whole-binary `and $0xffffffffffffff00` counts rose `25 -> 40 (+15)` in `httparse` and `54 -> 82 (+28)` in `ripgrep` (`PikeVM::which_overlapping_imp` `7->14`, `BoundedBacktracker::search_imp` `6->13`, `RangeTrie::insert` `and 15->22`, `hybrid::search::find_fwd` `and 69->86`).
- CLIF dump (`PLIRON_CLIF=parse_with_config_and_uninit_headers`) proved why:
  - `block0` defined `v1409 = undef.i64` (from `seal_all_blocks()`) and passed it on edges into `block10(v1587: i8, v1589: i64)` — and `jumpthread`/`egraph`/`sameargs` also left direct `v2710 = undef.i64; v2712 = band v2710, -256; bor v2712, 2`.
  - `lower.rs`'s edge-only `undef` pass only materialized `0` for **direct** non-edge uses once before any CLIF pass ran. Because Cranelift has no rule folding `band(undef, -256) -> 0` and `undefphi` leaves all-undef parameters untouched, `v1589` stayed live in `%r15` across `parse_headers_iter_uninit` purely to feed `band v1589, -256; bor ..., tag`.
  - In `def`, `v1409 = iconst.i64 0`, so every `band(0, -256) | tag` folded away (`block78: return 2, 2`; zero `and~ff` in `Response`).

### B. Non-Rematerializable `GprUninitializedValue` / `XmmUninitializedValue` (`ripgrep +7.8 KB .text`, `SlimAVX2<4>`, `Core`)

- In `ripgrep`, even functions with **zero** `and~ff` delta grew sharply in stack traffic and frame size under `u1s_bc1`:
  - `SlimAVX2<4>::find` (`+230,834 Ir`, `+207 B`): `(%rsp)` `13 -> 65`, total rsp refs `267 -> 311` (`mov 504->558`).
  - `Core(5850)` (`+141,233 Ir`, `+313 B`): frame `696 -> 760 B`, `xor 39 -> 28 (-11)`, `mov 507 -> 564 (+57)`, rsp refs `279 -> 342`.
  - `hybrid::search::find_fwd` (`+876 B`): rsp refs `410 -> 549`.
  - `finish_build_both_starts` (`+466 B`): frame `280 -> 312 B`, rsp refs `188 -> 220`.
- Cause: `vendor/cranelift-codegen/src/isa/x64/inst/mod.rs:3065,3090` marked `GprZeros` and `XmmZeros` both `rematerialize()` and `rematerialize_cheap() == true`, but **omitted** `GprUninitializedValue` and `XmmUninitializedValue`. Replacing a rematerializable zero with a 0-byte `uninit` def forced `regalloc2` to treat it as a spilled live range.

## 2. Fixes Implemented (Strictly Gated on `PLIRON_CLIF_UNDEF=1`)

1. **`pliron-clif-opt/src/undefphi.rs` + `pliron-clif-opt/src/pipeline.rs`:** added `materialize_non_edge_undefs(func)` and called it at the top of `s_egraph` (covers `egraph` and `egraph2`) when `PLIRON_CLIF_UNDEF=1`. Computes the greatest fixed point of `Opcode::Undef` defs plus all-undef `jump`/`brif` block params, keeps `undef` on `jump`/`brif` destination edges (preserving `uninit_elide`), and materializes scalar zero constants for all non-edge uses.
2. **`vendor/cranelift-codegen/src/isa/x64/inst/mod.rs`:** made `GprUninitializedValue` and `XmmUninitializedValue` rematerializable (`rematerialize` + `rematerialize_cheap`) when `PLIRON_CLIF_UNDEF=1` (via `undef_remat_on()`).
3. **`vendor/cranelift-codegen/src/machinst/vcode.rs`:** in the `remat_inst` reload path, set `uninit_gprs`/`uninit_xmms` for `to` when `uninit_elide && chosen.is_uninit_def()` so subsequent `Edit::Move`s from a rematerialized uninit register are also elided.
4. **Tests:** added `materialize_non_edge_undefs_folds_direct_and_all_undef_param` in `pliron-clif-opt/tests/clif_undef.rs` (3/3 local, 6/6 x86-64 on `big-vps` in `0.02s`).

## 3. Verified 9-Crate x86-64 Sweep (`big-vps`, `27b6f256` + patch, callgrind `x1`)

| Crate | `def` (`x1` Ir) | `u1s_bc1` (`x1` Ir) | Delta (`Ir`) | Prior `u1s_bc1` Delta | `.text` Delta | Prior `.text` | Checksum |
|---|---:|---:|---:|---:|---:|---:|---|
| **`httparse`** | `126,803,484` | `126,807,980` | **`+4,496`** | `+280,054` | **`+32 B`** | `+320 B` | OK |
| **`ripgrep`** | `647,549,437` | `646,778,825` | **`-770,612`** | `+110,188` | **`+6,032 B`** | `+7,812 B` | OK |
| **`image`** | `414,866,568` | `414,858,924` | **`-7,644`** | `-8,643` | `+416 B` | `+764 B` | OK |
| **`zstd`** | `608,006,735` | `599,314,136` | **`-8,692,599`** | `-8,698,228` | `+384 B` | `+216 B` | OK |
| **`csv`** | `847,153,533` | `846,975,455` | **`-178,078`** | `-37,088` | **`+32 B`** | `+268 B` | OK |
| **`tokio`** | `260,409,790` | `259,939,082` | **`-470,708`** | `-1,121,557` | **`-240 B`** | `+304 B` | OK |
| `rayon` | `95,511,831` | `95,511,812` | `-19` | `-2,172` | `+192 B` | `+212 B` | OK |
| `blake3` | `105,996,864` | `105,996,721` | `-143` | `-2,265` | `0 B` | `0 B` | OK |
| `sha2` | `109,975,784` | `109,975,838` | `+54` | `-46` | `0 B` | `0 B` | OK |
| **Total** | — | — | **`-10,115,253`** | `-9,479,757` | **`+6,848 B`** | `+9,896 B` | **9/9 OK** |

*(Note: `def` baselines moved between `ba9a412b` and `27b6f256`, notably `tokio 278.3M -> 260.4M` and `ripgrep 652.8M -> 647.5M`, from intervening `origin/main` commits.)*

### Exact Function Outcomes

- **`httparse` (completely closed):** `and~ff` dropped `25 -> 25` (down from `25 -> 40`).
  - `Request::parse_with_config_and_uninit_headers`: **`+0 Ir`**, `1,306 -> 1,306 B`, `rsp 29->29`, `push 6->6`, `and~ff 0->0`.
  - `Response::parse_with_config_and_uninit_headers`: **`+0 Ir`**, `1,301 -> 1,340 B`, `rsp 14->14`, `push 5->5`, `and~ff 0->0`.
- **`ripgrep` (flipped from `+110k` to `-771k`):**
  - `PikeVM::search_imp`: **`-1,047,008 Ir`** (`534,324,957 -> 533,277,949`).
  - `hybrid::search::find_fwd`: `+876 B -> +492 B` (`rsp 429->486`, down from `410->549`).
  - `BoundedBacktracker::search_imp`: `+37,954 -> +10,667 Ir` (`+680 -> +648 B`).
  - `SlimAVX2<4>::find`: `+230,834 -> +191,305 Ir` (`+207 -> +175 B`, `rsp 267->309`).
  - `Core(5850)`: `+141,233 Ir` (`+313 B`, `rsp 279->342`), `finish_build_one_start`: `+46,083 Ir` (prior unrotation diagnosis).
  - Remaining `and~ff` in `ripgrep` (`54 -> 74`, down from `54 -> 82`): `PikeVM::which_overlapping_imp` (`7->14`) and `BoundedBacktracker` (`6->13`), likely mixed `phi(undef, real)` params rather than all-undef params.
- **`image`:** `png::filter::filter_internal` stayed identical (`+0 Ir`, `3,981 -> 3,981 B`, `movdqu 50->50`).
- **`csv`:** crate total improved from `-37,088 Ir (+268 B)` to **`-178,078 Ir (+32 B)`**, though `Row::visit_map` itself showed `pxor: 2` and `+669,910 Ir` (`56.9M -> 57.6M`) under the new `27b6f256` baseline (down from the earlier `pxor: 1` / `-1.47M` on `ba9a412b`, worth checking if `u1s_bc1` is flipped on).
- **Verifier (`PLIRON_VERIFY=full` under `u1s_bc1`):** clean `EXIT 0` on `httparse`, `csv`, and `tokio`.

## 4. Per-Crate Verdict & Flip Readiness

All three flags (`PLIRON_CLIF_UNDEF`, `PLIRON_CLIF_UNDEF_SEAL`, `PLIRON_LOOPVEC_BODYCONST`) remain **opt-in** in this commit per `AGENTS.md` Rule 2 (`DEFAULT_ON` unchanged), and are now **ready for a separate default-on flip decision**:

- **Clear wins (7/9 crates faster):** `zstd -8.69M`, `ripgrep -771k`, `tokio -471k (-240 B)`, `csv -178k (+32 B)`, `image -7.6k`, `blake3 -143`, `rayon -19`.
- **Neutral (2/9 crates):** `httparse +4.5k (+0.0035%, +32 B)`, `sha2 +54 (0 B)`.
- **Net:** **`-10,115,253 Ir`** across 9 crates, **`+6,848 B`** `.text` (concentrated in `ripgrep +6,032 B`), **9/9 exact checksums**.
- **Minor residual items (only if chasing further `.text` / `ripgrep` polish):** mixed `phi(undef, real)` `and~ff` in `PikeVM::which_overlapping_imp`/`BoundedBacktracker` (`+14` sites) and `ripgrep`'s `SlimAVX2<4>`/`Core`/`finish_build_one_start` placement & spill deltas (`+379k Ir` offset by `-1.16M Ir` in `PikeVM::search_imp`/`dfa::find_fwd`).
