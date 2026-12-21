# Scoped `TIGHT_REGION` Spill Attribution, `Error::io_error_kind` & `PLIRON_EQTREE_SWITCHMAP` (2026-12-21)

Follow-up to [`2026-12-21-tight-region-eval-and-serde-json-siz.md`](2026-12-21-tight-region-eval-and-serde-json-siz.md).

## 1. Scoped `PLIRON_BCHECK_TIGHT_REGION` (`run_loop` only) — still HOLD

Restored `unswitch_loop` (`pliron-clif-opt/src/bcheck.rs:3048`) to `closed_region_opt(func, cfg, &body, false)` so `PLIRON_BCHECK_TIGHT_REGION=1` only affects `run_loop`.
- `appbench-ext` changed functions dropped from **`17 -> 3`** (all 14 spurious `rustfft`/`hashbrown`/`num_bigint` unswitch diffs disappeared).
- **However**, `lz4_flex::block::decompress_safe::decompress` **still** grew **`3,872 -> 4,368 B` (`+496 B`)**, and `lz4_roundtrip` **still** regressed **`1.155x -> 1.180x` instructions (`+2.2%`, `1.002x -> 1.012x` wall, `1.000x -> 1.013x` cycles)**.
- Disassembly diff (`tight=0: 968 insns` vs `tight=1: 1,092 insns`) shows a **regalloc spill explosion**:
  - `stur`: `42 -> 87` (**`+45`**)
  - `ldur`: `66 -> 95` (**`+29`**)
  - `ldp`: `10 -> 34` (**`+24`**)
  - `mov`: `177 -> 198` (`+21`)
- Both `bcheck` and `unswitch` traces for `decompress` are identical — leaving an exit block shared in `run_loop` extends live ranges across the loop body enough to trigger heavy spilling. Keep `PLIRON_BCHECK_TIGHT_REGION` default-off.

## 2. `Error::io_error_kind` (`116 -> 624 B`, `+508 B`): pipeline-order miss, NOT inline cost

`PLIRON_REMARKS` + `PLIRON_CLIF=13io_error_kind` confirmed `get_os_functions` is **not** inlined (`reject (external (no body in this CGU))`). Instead:
- `switchmap` runs at `pipeline.rs:6373`, **before** `eqtree` (`pipeline.rs:6673`).
- `eqtree` collapses the 42-case `ErrorKind` decoder (`Repr::Simple`) into:
  ```clif
  v607 = isub.i32 v435, 1
  br_table v607, block114, [block23(1), block23(2), ..., block23(42)]
  ```
- Because `switchmap` never runs again after `eqtree`, Cranelift lowers that linear identity switch as 42 `iconst`s + a 43-entry jump table + indirect `br x1`.
- LLVM folds the same switch to a direct shift/compare (`lsr x0, x8, #32; ret`).

## 3. Fix: default-off `PLIRON_EQTREE_SWITCHMAP=1` (`pipeline.rs::s_eqtree`)

When `eqtree` fires (`k > 0`) and `PLIRON_EQTREE_SWITCHMAP=1`, run `crate::switchmap::run(&mut p.clctx.func)` immediately after `eqtree` (zero overhead when `eqtree` does not fire).

| Metric | HEAD (`184d9b3b`) | `PLIRON_EQTREE_SWITCHMAP=1` | Δ |
|---|---:|---:|---:|
| `Error::io_error_kind` | `624 B` (160 insns, jump table + `br x1`) | **`224 B`** (56 insns, direct `ubfx`/`cmp`/`b.lo`) | **`-400 B`** (`-64%`) |
| `serde-json` `__text` | `83,484 B` (`1.3903x`) | **`83,100 B`** (`1.3839x`) | **`-384 B`** |
| Other 13 `ctime-v3` crates | unchanged | unchanged | `+0 B` |
| `ctime-v3` total | `4,254,385 B` (`0.9957x`) | **`4,254,001 B`** (`0.9956x`) | **`-384 B`** |
| `ctime-v3` `SIZ` geomean | `1.1364x` | `1.1360x` | `-0.0004x` |
| `heldout` 7/7 binaries | unchanged | unchanged | `+0 B` (7/7) |

## 4. `docs/pgo.md`

Added the cycle-local `MEMFAST` finding (`15` runtime-size `memmove`/`memcpy` sites in `btree::node::Handle::insert_recursing`, `-6,052 B` non-`SMALLFN`, `PLIRON_MEMFAST_OUTLINE=2/3` `-8,512..-8,944 B`) to the count-aware `small_copy_or_call` outlining bullet so the PGO project inherits it.

## 5. Verification

- Added unit test `switchmap::tests::folds_eqtree_linear_offset_table` (`pliron-clif-opt/src/switchmap.rs`) — passed on both macOS ARM64 and Linux x86-64 (`big-vps`).
- Local macOS `PLIRON_EQTREE_SWITCHMAP=1 PLIRON_VERIFY=full` build of `serde-json`: clean, zero verifier errors.
- **macOS ARM64 gate (`--skip debuginfo`)**: `gate: passed — 158 jobs in 281.6s` (`184d9b3b-dirty`).
- **`big-vps` Linux x86-64 `PLIRON_EQTREE_SWITCHMAP=1 PLIRON_VERIFY=full` corpus replays**:
  - `corpus:smoke`: `4,170 fns in 56.67s — {"inconclusive": 280, "ok": 3890}` (0 failures/panics/verifier errors).
  - `corpus:std`: `5,427 fns in 60.04s — {"inconclusive": 629, "ok": 4798}` (0 failures/panics/verifier errors).
- `PLIRON_EQTREE_SWITCHMAP` lands default-off per `AGENTS.md` rule 2; ready to flip default-on in a separate commit.

