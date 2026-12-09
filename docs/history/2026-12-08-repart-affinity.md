# Backend-owned call-graph CGU repartitioning (`PLIRON_REPART=affinity`)

**Date**: 2026-12-08  
**Branch / commit**: `repart-affinity` (`1c21e5bf`), defaulted on in `pliron-cfg/src/lib.rs` (`DEFAULT_VALUES`)

## Why

The previous cross-CGU optimization model (`src/xcgu.rs`, `PLIRON_XCGU_HOME=mono`, `PLIRON_XCGU_PROMOTE=copyable`) worked *against* rustc's CGU partitioner: rustc split coupled callers and callees across 16 CGUs, then `xcgu` duplicated callees across every calling CGU, promoted homes to hidden-external (preventing dead-fn erasure and intra-CGU optimization), and tried to clean up surviving copies afterward. On native multi-CGU crates that left `SIZ` at `1.514x` LLVM on aarch64 (`1.672x` on x86-64) and inflated compile time and peak RSS (`syn` peak RSS `2.07x` LLVM on x86-64).

Backend-owned CGU repartitioning (`src/repart.rs`, `PLIRON_REPART=affinity`) replaces `xcgu` on non-incremental, optimized (`-O`), native multi-CGU builds (with `PLIRON_REPART=0` or `=off` as the clean off-switch restoring legacy `xcgu`):

1. **Transitive call-graph & shared-helper clustering**: builds the crate's direct-call and `used` dependency graph transitively through rustc's `inlined: true` wrappers, pins non-movable roots and roots referencing local `Internal` statics/global-asm to their upstream slots, and agglomeratively clusters coupled callers/callees under a balanced per-slot size cap (`PLIRON_REPART_MINCAP`, default `1200`). Single-caller non-exported private roots (`direct_in_deg == 1 && used_in_deg <= 1`) get top merge priority (`w = 4000`, `1.6x` cap).
2. **Backend-owned internalization**: using `tcx.exported_non_generic_symbols(LOCAL_CRATE)` and `tcx.exported_generic_symbols(LOCAL_CRATE)` as the authoritative export set, any non-exported movable `External` root whose references all land in its assigned slot (`!foreign_ref[u]`) is internalized back to `Linkage::Internal` (`PLIRON_REPART_INTERNALIZE=0` disables), recovering `cgu=1`-style `dead_fns` erasure and intra-CGU optimization across parallel CGUs.
3. **Orphan drop + targeted direct-call copies**: drops orphaned upstream `inlined` copies, restores `was_upstream_inlined` helpers on direct-call edges into callers' reassigned slots (skipping address/vtable-only references when a linkable root exists), and adds bounded cut-edge micro-copies (`PLIRON_REPART_CUTCOPY`, default `80` MIR stmts) restricted to `#[inline(always)]`, `#[inline]` within limit, tiny wrappers (`<= 20` stmts), or `xcgu::leaf_copyable` (`PLIRON_XCGU_LEAF`, `128`), skipping `#[cold]` and non-leaf recursive helpers.
4. **Plan-owned single hidden-external ownership**: `apply_ownership` elects at most one hidden-external home per shared copy and marks non-owner copies in `home_copies` so surviving copies erase back to imports before ABI-rewriting passes.
5. **Foreign-crate safety**: items absent from all CGUs in `parts` are recognized as already externally defined in upstream crates rather than causing copy-closure fallbacks or spurious local copies.

## Measured results (`c6d07c11` -> `1c21e5bf`)

### macOS `aarch64-apple-darwin` (`harness/parity.py`, release dylib)

| category | weight | before (`c6d07c11`) | after (`1c21e5bf`) | delta |
|---|---:|---|---|---|
| **Overall** | 100 | **97** | **98** | **+1** |
| **SPD** runtime | 30 | `0.883` (109) | `0.886` (109) | flat (native `0.881`, wasm `0.891`) |
| **CMP** compile time | 15 | `1.007` (99) | **`0.997` (100)** | **+1 (at LLVM parity)** |
| **MEM** compile memory | 10 | `1.481` (72) | **`1.400` (76)** | **+4 (-5.5% RSS)** |
| **SIZ** code size | 10 | `1.514` (70) | **`1.337` (79)** | **+9 (-11.7% overall; -22% native)** |
| **STK** stack frames | 15 | `1.022` (98) | `1.022` (98) | flat |
| **COR** correctness | 20 | `1.000` (100) | `1.000` (100) | 20/20 tier-1 crates clean |

Per-input `ctime.py` native `.text` bytes & peak RSS on macOS:
- `kernels`: `55,756 B` (`1.906x`) -> **`37,180 B` (`1.271x` LLVM, `-33.3%`, within `744 B` of `cgu=1`)**; wall `0.95x` LLVM
- `regex-syntax`: `362,012 B` (`1.610x`) -> **`308,408 B` (`1.372x` LLVM, `-14.8%`)**
- `syn`: `1,088,420 B` (`1.083x`) -> **`907,680 B` (`0.903x` LLVM — 9.7% smaller than LLVM)**; peak RSS `827 MB` -> **`735 MB` (`1.165x` LLVM)**; wall `1.01x` LLVM
- Native 3-input SIZ geomean dropped from `1.492x` to **`1.163x` LLVM**. The remaining gap to `1.0x` on `kernels` (`37.2 KB` vs `36.4 KB` at `cgu=1`) and `regex-syntax` (`308 KB` vs `291 KB` at `cgu=1`) is single-CGU codegen/inlining, not CGU partitioning.
- The 3 wasm SIZ inputs (`kernels-wasm 1.50x`, `regex-wasm 1.54x`, wasm bench module `1.57x`) are untouched because `repart::active` returns false on wasm.

### Held-out 8 real-world programs (`bench/heldout/run.py`, macOS)

- Linked binary `.text` shrank on 7/8 programs (`pulldown-cmark -4.5%`, `rust-protobuf -3.7%`, `rust-html-rewriter -3.6%`), geomean `1.215x -> 1.191x` LLVM.
- Interleaved runtime vs legacy `PLIRON_REPART=0` (`--rounds 5`): `rust-protobuf` improved by ~5% (`0.989x` LLVM vs legacy `1.050x` pliron); all other 7 programs had CIs spanning `1.000`.
- 19-kernel native A/B vs legacy `xcgu`: `0.971–0.978x` faster than legacy `xcgu` (`tokenize 0.79x`, `varint_postcard 0.88x`, `sieve 0.91x`).

### Linux `x86_64-unknown-linux-gnu` (`big-vps`, `1c21e5bf`)

- **Gate**: **152/152 green** (151/152 in initial parallel run with one contention `compile-timeout` on `fuzzreg` `seed3938` at `-Ccodegen-units=1`; `gate.py --only fuzzreg` passed 41/41 on retry).
- **Tier-1 crates (`crates.py --tier 1 --profile release`)**: **20/20 crates, 0 pliron-only problems** (`CRATES_RC=0`).
- **SIZ**: `1.672` (63) -> **`1.506` (70)** (**+7 rating points**):
  - `kernels`: `68,672 B` (`2.211x`) -> **`48,099 B` (`1.548x`, `-30.0%`)**
  - `regex-syntax`: `497,153 B` (`1.955x`) -> **`443,353 B` (`1.744x`, `-10.8%`)**
  - `syn`: `1,528,370 B` (`1.388x`) -> **`1,308,820 B` (`1.189x`, `-14.4%`, `-219.5 KB`)**
- **MEM**: `1.625` (65) -> **`1.544` (69)** (**+4 rating points**; `syn` peak RSS `939 MB` -> **`747 MB`**, `-20.5%`).
- **syn CMP**: `1.337x` -> **`1.068x`** (`-20.1%`). (Overall `big-vps` parity run ran under background `rafuzz` load, so host-wide wall ratios were noisier than deterministic `SIZ`/`MEM`.)
- **STK**: `1.079` (94) unchanged.

## Verification & regression tests

- `t_repart` in `test.sh` exercises both default `affinity` mode (asserting root movement, private-root internalization, zero duplicate strong object bindings, `sroa` multi-CGU ABI rewrites, and `t_xcgulink` relocatable archive linking) and legacy `PLIRON_REPART=1`.
- `t_xcguhome` explicitly passes `PLIRON_REPART=0` to keep testing the legacy `PLIRON_XCGU_HOME` deduplication pass.
- `harness/repart_size.py` and `harness/repart_inputs.py` explicitly pass `PLIRON_REPART=0` for `mode == "off"`.
- `cargo test -p pliron-cfg` (4/4) passes with `("PLIRON_REPART", "affinity")` in `DEFAULT_VALUES`.
