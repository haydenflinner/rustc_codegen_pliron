# `image` `u1s` `+61.82M` Mechanism: `v5457 = iconst.i64 0` Kills `Paeth` `exit_bare` (`2026-12-26`)

Follow-up to [`2026-12-26-clif-undef-v2-seal-audit.md`](2026-12-26-clif-undef-v2-seal-audit.md). Measured on `big-vps` at `ba9a412b` (exact callgrind `x1`, `PLIRON_CLIF=filter_internal`, `PLIRON_REMARKS`).

## 1. Exact Mechanism (Fully Characterized)

**Hypothesis (a) confirmed — `png::filter::filter_internal` scalarized its 32-lane `Paeth` loop (`+61,828,182 Ir`):**

| Metric | `def` | `u1s` (`UNDEF=1 UNDEF_SEAL=1`) |
|---|---:|---:|
| `popular-image` total (`x1` Ir) | `416,058,320` | `477,880,155` (`+61,821,835`, checksum exact) |
| `png::filter::filter_internal` self | `11,242,950` | `73,071,132` (`+61,828,182`) |
| `filter_internal` size | `3,948 B` | `3,101 B` (`-847 B`) |
| `movdqu` / `pmaxub` / `pminub` | `50` / `8` / `14` | `40` / `0` / `0` |
| `paddb`/`psubb`/`pavgb` | `22` | `12` |
| Hot `Paeth` loop iters | `45,066` (`movdqu xmm2`, `82ea8`) | `1,420,800` (`44,400 × 32`, scalar `movzx`, `83263`) |
| `load.i8x16` (`dump 16` → `dump 17`) | `42` → `42` (`block1320` kept) | `34` → `26` (`block1320` deleted!) |

### Exact 4-Step IR Domino Chain (`dbg_d.log` vs `dbg_s.log`)

1. **`dump 12` (`after mintrip`) → `dump 13` (`after cparm`):** under `u1s`, `block137`'s 3rd param (`v3050`) receives `v4247 = undef.i64` on entry (instead of `entry`'s `v5284 = iconst.i64 0`). `cparm` drops `v3050`'s inner-loop copy from `block162` (the `Paeth` loop) and materializes **`v5457 = iconst.i64 0` at the head of `block162`**, passing `v5457` out via `block161: jump block137(v157, v4783, v5457, ...)`.
2. **`dump 15` (`after bcheck`) → `dump 16` (`after slp` / `loopvec`):** `loopvec.rs:3405-3411`'s `ok_arg` checks `if info.body.contains(&db) { latch_args.contains(&a) }` for `exit_bare` (cloning `xb = block161` for the `rem == 0` exit). Because `v5457` is a pure `iconst.i64 0` placed inside `block162` (`info.body`) and not in `block162`'s own `latch_args`, `ok_arg(v5457)` returns **`false`**, so `exit_bare` becomes **`None`**.
3. **`loopvec.rs:5732-5735`:** `full_floor = (!p.post_tested || p.exit_bare.is_some()) && !p.keep_last` becomes **`false`**, raising `need = p.vf * unroll + i64::from(!full_floor)` from **`32` to `33`**. `block1322` therefore emits `icmp uge 32, 33` (always false, vs `icmp uge 32, 32` in `def`).
4. **`dump 16` → `dump 17` (`after licm (before indvars2)`):** `icmp uge 32, 33` folds to `0`, deleting the entire 32-lane vectorized `Paeth` loop (`block1318`, `block1319`, `block1320`), leaving `block162` to run `1,420,800` scalar byte iterations.

(A secondary `loopvec` diff also skipped `block1360` — `d` `dump 16` had `42` `load.i8x16` vs `s` `34` — not pursued inside the timebox.)

## 2. Quick Test of `PLIRON_WM_ENTRYCONST=1` (Negative Result)

Tested an opt-in 3-line patch in `clifpeep.rs:6598` hoisting `Key::K(..)` in `webmerge_ctx` to `entry_block()` (reverted locally and on `big-vps`, clean at `ba9a412b`):

| Crate | `def` (`x1`) | `wme` | `dwme` | `u1s_wme` | `dsw` | `.text` (`u1s_wme`) | Checksum |
|---|---:|---:|---:|---:|---:|---:|---|
| `image` | `416,058,294` | `416,060,537` | `+2,243` | `477,877,748` | `+61,819,454` | — | OK |
| `zstd` | `608,010,609` | `608,010,543` | `-66` | `599,317,793` | **`-8,692,816`** | `+248 B` | OK |
| `csv` | `847,328,180` | `847,328,180` | `0` | `847,290,881` | `-37,299` | `+268 B` | OK |
| `tokio` | `278,256,248` | `278,256,249` | `+1` | `277,134,725` | **`-1,121,523`** | `+320 B` | OK |
| `ripgrep` | `652,797,747` | `652,796,483` | `-1,264` | `652,909,511` | `+111,764` | `+8,144 B` | OK |
| `rayon` | `95,714,956` | `95,715,935` | `+979` | `95,713,631` | `-1,325` | `+260 B` | OK |
| `httparse` | `126,805,689` | `126,805,689` | `0` | `127,085,657` | `+279,968` | `+320 B` | OK |
| `blake3` | `106,000,406` | `106,000,406` | `0` | `105,999,460` | `-946` | `0 B` | OK |
| `sha2` | `109,981,200` | `109,981,200` | `0` | `109,981,062` | `-138` | `0 B` | OK |

`PLIRON_CLIF=filter_internal` confirmed `v5457 = iconst.i64 0` still remained at `block162`'s head in `dump 13` (`after cparm`), so `PLIRON_WM_ENTRYCONST=1` did not move it (non-`Key::K` path or another `cparm` emission).

## 3. Fix Landed: Opt-In `PLIRON_LOOPVEC_BODYCONST=1` (`pliron-clif-opt/src/loopvec.rs`)

Implemented `is_pure_const_def` (`Opcode::Iconst | F32const | F64const` only) + `remat_pure_const` in `pliron-clif-opt/src/loopvec.rs`:
- `ok_arg` (`loopvec.rs:3405-3411`) accepts pure constant defs inside `info.body` when `PLIRON_LOOPVEC_BODYCONST=1`.
- `exit_bare` emission (`loopvec.rs:6228+`) rematerializes any such constant right before `vx` (dominating `vx`) so the cloned exit block never references the scalar loop body.
- Regression test: `pliron-clif-opt/tests/loopvec_bodyconst.rs` (2/2 passing locally: `=0` emits `iconst.i64 33`, `=1` emits `iconst.i64 32` with clean verifier and `diffcheck`).

### Verified 9-Crate x86-64 Sweep (`big-vps`, callgrind `x1`, 9/9 Exact Checksums)

| Crate | `def` (`x1` Ir) | `bc1` (`BODYCONST=1`) | `dbc1` | `u1s_bc1` (`+UNDEF+SEAL`) | `dsb` | `.text` (`bc1`) | `.text` (`u1s_bc1`) | Checksum |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **`image`** | `416,058,232` | `416,060,477` | `+2,245` | `416,049,589` | **`-8,643`** | `0 B` | `+764 B` | OK |
| **`zstd`** | `608,010,557` | `608,010,557` | `0` | `599,312,329` | **`-8,698,228`** | `0 B` | `+216 B` | OK |
| **`csv`** | `847,328,010` | `847,328,010` | `0` | `847,290,922` | **`-37,088`** | `0 B` | `+268 B` | OK |
| **`tokio`** | `278,256,287` | `278,256,291` | `+4` | `277,134,730` | **`-1,121,557`** | `0 B` | `+304 B` | OK |
| **`ripgrep`** | `652,797,336` | `652,797,321` | `-15` | `652,907,524` | `+110,188` | `0 B` | `+7,812 B` | OK |
| `rayon` | `95,714,997` | `95,715,809` | `+812` | `95,712,825` | `-2,172` | `0 B` | `+212 B` | OK |
| `httparse` | `126,805,611` | `126,805,611` | `0` | `127,085,665` | `+280,054` | `0 B` | `+320 B` | OK |
| `blake3` | `106,001,647` | `106,001,647` | `0` | `105,999,382` | `-2,265` | `0 B` | `0 B` | OK |
| `sha2` | `109,981,148` | `109,981,148` | `0` | `109,981,102` | `-46` | `0 B` | `0 B` | OK |
| **Total** | — | — | **`+3,046`** | — | **`-9,479,757`** | **`0 B`** | **`+9,896 B`** | **9/9 OK** |

- **`image` `png::filter::filter_internal` recovered 100%:** `def` `3,948 B`, `movdqu=50`, `pmaxub=8`, `pminub=14`, `1,535,142 Ir`; `u1s_bc1` `3,948 B`, `movdqu=50`, `pmaxub=8`, `pminub=14`, `1,535,142 Ir`.
- **`csv` `Row::visit_map` kept its win:** `def` `7,876 B`, `pxor=2`, `44,847,201 Ir`; `u1s_bc1` `7,956 B`, `pxor=1`, `43,373,399 Ir` (`-1,473,802 Ir`, `-3.29%`).
- **`bc1` alone (without `undef`) is neutral:** `+3,046 Ir` across 9 crates, `0 B` `.text` delta on every crate, 9/9 exact checksums.
- **Ready for separate flip-qualification:** `PLIRON_LOOPVEC_BODYCONST`, `PLIRON_CLIF_UNDEF`, and `PLIRON_CLIF_UNDEF_SEAL` remain opt-in (`DEFAULT_ON` unchanged) pending review of `httparse +280k` and `ripgrep +110k / +7,812 B` (`.text` total `+9,896 B`).
