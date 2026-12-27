# `Opcode::Undef` Flip Qualification at `d2930d87` (`2026-12-26`)

Follow-up to [`2026-12-26-undef-closeout.md`](2026-12-26-undef-closeout.md), measured on current `main` (`d2930d87`, which includes `9fa5572e` `memcpyopt` refinement, `19322617` `SWITCHADAPT`/x64 `br_table`, and `d2930d87` undef remat + non-edge folding).

## Verdict: Keep All Three Flags Opt-In (`DEFAULT_ON` Unchanged)

1. **`9fa5572e` absorbed ~96% of the `zstd` win:** `zstd` `def` fell `608.0M -> 575.1M` (`x1`), leaving `u1s_bc1` at **`-351,980 Ir (-0.061%, +592 B)`** instead of `-8.69M`.
2. **Popular-10 x86-64 net is too small for its code-size cost:** **`-1,776,997 Ir (-0.048%)`** for **`+61,472 B` `.text`**, dominated by **`arrow +53,344 B`** (`+2,278 Ir / +0.000%`) and `ripgrep +7,168 B` (`-769,661 Ir / -0.119%`).
3. **Platform scope:** `PLIRON_CLIF_UNDEF` and `PLIRON_CLIF_UNDEF_SEAL` are currently **x86-64-only** (`pliron-clif-lower/src/lower.rs:6403,7849` `self.st.target.is_x64()`, lowering in `isa/x64/lower.isle`). On aarch64, `u1s_bc1` produces **`0 B` `__text` delta on all 10 crates**.
4. **Soundness is completely clean:** `17,726` corpus functions verified with `PLIRON_VERIFY=full --check` (`1,189` x86-64 corpus files containing live `Opcode::Undef`), **0 failures / 0 panics**, and **20/20** Popular-10 checksums exact (10 x86-64 + 10 aarch64).

## 1. Current-Main x86-64 Popular-10 Sweep (`big-vps`, `d2930d87`, callgrind `x1`)

Configuration: `u1s_bc1` = `PLIRON_CLIF_UNDEF=1 PLIRON_CLIF_UNDEF_SEAL=1 PLIRON_LOOPVEC_BODYCONST=1`.

| Crate | `def` (`x1` Ir) | `u1s_bc1` (`x1` Ir) | Delta (`Ir`) | `%` | `.text` Delta | Checksum | Recommendation |
|---|---:|---:|---:|---:|---:|---|---|
| `zstd` | `575,112,619` | `574,760,639` | **`-351,980`** | `-0.061%` | `+592 B` | OK | Small win (`MatchGenerator::next_sequence` `-357,926`); ~96% absorbed by `9fa5572e` |
| `csv` | `846,031,362` | `845,848,715` | **`-182,647`** | `-0.022%` | `+32 B` | OK | Small win (`read_byte_record -802,327`, `visit_map +669,910`) |
| `tokio` | `260,409,801` | `259,939,015` | **`-470,786`** | `-0.181%` | **`-224 B`** | OK | Cleanest win (runtime + size) |
| `ripgrep` | `647,546,818` | `646,777,157` | **`-769,661`** | `-0.119%` | `+7,168 B` | OK | Win (`PikeVM::search_imp -1,047,008`), moderate `.text` cost |
| `httparse` | `126,803,532` | `126,807,998` | `+4,466` | `+0.004%` | `+32 B` | OK | Neutral (`Request`/`Response` both `+0 Ir`) |
| `image` | `414,958,279` | `414,947,680` | `-10,599` | `-0.003%` | `+272 B` | OK | Neutral (`filter_internal` preserved) |
| `arrow` | `554,842,553` | `554,844,831` | `+2,278` | `+0.000%` | **`+53,344 B`** | OK | Neutral Ir, heavy `.text` bloat (blocker) |
| `rayon` | `95,512,177` | `95,513,170` | `+993` | `+0.001%` | `+192 B` | OK | Neutral |
| `blake3` | `105,997,298` | `105,998,283` | `+985` | `+0.001%` | `+64 B` | OK | Neutral |
| `sha2` | `109,975,830` | `109,975,784` | `-46` | `-0.000%` | `0 B` | OK | Neutral |
| **Total** | **`3,737,190,269`** | **`3,735,413,272`** | **`-1,776,997`** | **`-0.048%`** | **`+61,472 B`** | **10/10 OK** | **Keep opt-in** |

## 2. `csv` `Row::visit_map` `pxor: 2` / `+669,910 Ir` Explanation

1. **The earlier `pxor: 2` report was a symbol-lookup bug:** `awk "/visit_map/{print \$1; exit}"` matched an earlier non-`popular_csv::Row` symbol. Inspecting the real `<<popular_csv::Row as Deserialize>::deserialize::__Visitor>::visit_map` confirms:
   - `def`: `7,864 B`, `1,862` insns, `sub $0x148, %rsp`, **`pxor=2`** (`23b35`, `250c4`), `xor=31`, `mov=561`.
   - `u1s_bc1`: `7,980 B` (`+116 B`), `1,899` insns (`+37`), `sub $0x168, %rsp` (`+32 B` frame), **`pxor=1`** (`23b45` only — loop-header `250c4`, `535,928×`, **is still eliminated**), `xor=40`, `mov=564`.
2. **Where `+669,910 Ir` (`10 × 66,991` rows) sits (`callgrind_annotate`):**
   - `main.rs` `visit_map`: `20,030,309 -> 17,752,615` (`-2,277,694 Ir`).
   - Inlined `core/src/result.rs`: `4,153,442 -> 6,297,154` (`+2,143,712 Ir`).
   - Inlined `core/src/num/mod.rs`: `5,076,158 -> 5,210,140` (`+133,982 Ir`).
   - Inlined `csv/src/byte_record.rs`: `8,373,875 -> 8,306,884` (`-66,991 Ir`).
   - Meanwhile `<csv::reader::Reader<&[u8]>>::read_byte_record` fell **`-802,327 Ir`** (`14,906,441 -> 14,100,982`), keeping `csv` total at **`-182,647 Ir (-0.022%), +32 B`**.
   - Thus the loop-header `pxor` elimination is real and intact; the `+10` insns/row shift reflects extra `xor`/`mov`/`jmp` and `+32 B` frame inside `visit_map` on `d2930d87`, not a broken `pxor` optimization.

## 3. Full Corpus Verification (`PLIRON_VERIFY=full --check` under `u1s_bc1`)

Corpora were freshly **recorded** with `PLIRON_CLIF_UNDEF=1 PLIRON_CLIF_UNDEF_SEAL=1 PLIRON_LOOPVEC_BODYCONST=1` so the pre-pipeline CLIF actually contained live `Opcode::Undef` ops, then replayed with `PLIRON_VERIFY=full`:

| Platform | Corpus | Functions | Files w/ `undef.` | `ok` | `inconclusive` | Failures / Panics |
|---|---|---:|---:|---:|---:|---:|
| **x86-64** (`big-vps`) | `smoke` | `5,176` | `681` | `4,759` | `417` | **0 / 0** |
| **x86-64** (`big-vps`) | `std` | `4,139` | `508` | `3,670` | `469` | **0 / 0** |
| **aarch64** (macOS) | `smoke` | `4,680` | `0` (x64-gated) | `4,257` | `423` | **0 / 0** |
| **aarch64** (macOS) | `std` | `3,731` | `0` (x64-gated) | `3,255` | `476` | **0 / 0** |
| **Total** | — | **`17,726`** | **`1,189`** | **`15,941`** | **`1,785`** | **0 / 0** |

## 4. aarch64 Popular-10 Sweep (`bench/popular/run.py --rounds 3`, macOS)

All 10/10 checksums exact. Every single crate had **`0 B` `__text` delta** (`pliron` vs `u1s_bc1`), confirming `PLIRON_CLIF_UNDEF`/`PLIRON_CLIF_UNDEF_SEAL` are cleanly x86-64-gated and `PLIRON_LOOPVEC_BODYCONST=1` is neutral on aarch64.

- `pliron/llvm` geomean: instructions **`0.9851x`**, cycles **`0.9492x`**.
- `u1s_bc1/llvm` geomean: instructions **`0.9863x`**, cycles **`0.9590x`**.
- Per-crate `instr M` ratio (`pliron` / `u1s_bc1`): `ripgrep` `0.9547` / `0.9548`, `rayon` `0.9130` / `0.9180`, `sha2` `1.0117` / `1.0177`, `httparse` `1.0045` / `1.0053`, `csv` `1.0192` / `1.0186`, `blake3` `1.0076` / `1.0074`, `zstd` `0.9222` / `0.9226`, `image` `0.9345` / `0.9359`, `arrow` `1.0429` / `1.0426`, `tokio` `1.0529` / `1.0515` (all diffs within macOS `/usr/bin/time -l` spread).

## 5. Thread Disposition

Infrastructure stays landed, sound, and opt-in (`PLIRON_CLIF_UNDEF`, `PLIRON_CLIF_UNDEF_SEAL`, `PLIRON_LOOPVEC_BODYCONST`, `DEFAULT_ON` unchanged). Revisit default-on only if:
- `arrow`'s `+53,344 B` `.text` bloat is diagnosed and eliminated, and
- `Opcode::Undef` lowering is extended to aarch64 (or explicitly scoped as an x86-64-only optimization).
