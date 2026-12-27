# Wasm32 `panicstub` / `tailmergep` Check & `PLIRON_LOADPRE_MAXMISS` (`2026-12-27`)

Follow-up to [`2026-12-27-lf-dedupphi-x64-and-mov-taxonomy.md`](2026-12-27-lf-dedupphi-x64-and-mov-taxonomy.md) (`83b32f2a`, rebased past `aa9d2c63` which fixed `f31c5631`'s `slp.rs` early-exit).

## 1. `PLIRON_PANICSTUB=0` / `PLIRON_TMPARAM=0` Experiment (`ripgrep`, `wasm32`)

Measured on `83b32f2a` (defaults now include `DUPTEE`, wasm32 `XCGU_CAP_FLOOR=256`, `LF_DEDUPPHI`), warm V8 TurboFan ARM64 (`k_setup()` + `k_run(2) x 4`), checksum `-2588656195158065852` exact across all sides:

| Variant | `.wasm` (B) | WAT `L`/`loc`/`get`/`set`/`call`/`br` | `TF ins` | `TF mov` | `sp_ld`/`sp_st` | `x16` | `edge_b` (`back`/`cold`/`fwd`) | `k_run(4)` med (`vs_llvm`) |
|---|---:|---|---:|---:|---|---:|---|---|
| `llvm` | `1,750,526` | `4,625`/`32`/`1,292`/`174`/`101`/`126` | `5,466` | `408` | `1,253`/`436` | `14` | `0`/`1`/`66` | `425.73 ms` (`1.000x`) |
| `def` | `1,931,301` | `5,746`/`76`/`1,550`/`639`/`53`/`236` | `6,074` | `726` | `1,592`/`686` | `36` | `89`/`75`/`67` | `463.42 ms` (`1.089x`) |
| `PLIRON_PANICSTUB=0` | `1,931,301` | *(byte-identical to `def`)* | `6,074` | `726` | `1,592`/`686` | `36` | `89`/`75`/`67` | `451.43 ms` (`1.060x`) |
| `PANICSTUB=0 TMPARAM=0` | **`1,923,105`** (`-8,196`) | `5,771`/`78`/`1,628`/`562`/`104`/`167` | **`6,468`** (`+394`) | **`790`** (`+64`) | `1,614`/`685` | **`52`** | **`137`**/`3`/`54` | `472.54 ms` (`1.110x`) |

**Verdict:** `panicstub` did not fire on `PikeVM::search_imp` on wasm32 — `tailmergep` (`PLIRON_TMPARAM`) created block `@9` (`edge_b cold = 75`). Disabling `tailmergep` globally cut `-8,196 B` and `cold 75 -> 3`, but hurt `PikeVM::search_imp` badly (`TF ins +394`, `mov +64`, `back 89 -> 137`, `x16 36 -> 52`, `k_run +2.0%`). **Keep both unchanged.**

## 2. Hot-Loop Reload Root Cause & `PLIRON_LOADPRE_MAXMISS=<N>` (Opt-In)

Inspecting `PikeVM::search_imp` final CLIF showed **`48× load.i32 v2+84`** (vs 5 stores) and **`19× load.i32 v2+36`** (vs 3 stores). Comparing `def` vs `PLIRON_LOADPRE=0` (`lp0`) and `PLIRON_LOADPRE_UP=0` (`up0`) proved that **`loadfwd::pre()` itself was causing the reload explosion**: climbing up to 11–24-predecessor merges (`block534/421/308/195`, `block453/340/227/114`, `block463/350/237/124`) turned **`7` loads of `v2+84` into `48` (`+41`)** and **`4` loads of `v2+36` into `19` (`+15`)**, inflating `wpop_ripgrep.wasm` by **`+41,387 B`**, `TF ins` by **`+244`**, and `TF mov` by **`+76`**.

*(Note: `PLIRON_LOADPRE_NW=1` — passing real `nw`/`nocap`/`wclean`/`eh` into `pre()` — was also tested first and left `84:48 / 36:19` unchanged in `PikeVM::search_imp`, so it was reverted to keep this patch minimal.)*

### Fix: `PLIRON_LOADPRE_MAXMISS=<N>` (`pliron-clif-opt/src/loadfwd.rs`, default-off)
Checks the already-computed compensating-load count `real = carried.iter().filter(|c| c.is_none()).count()` inside `edge_pre` and skips hoisting when `real > N` (unset = unlimited, preserving default behavior).

### Measured Impact (`ripgrep`, `wasm32-unknown-unknown`, checksum `-2588656195158065852` exact)
| Variant | Whole `.wasm` | WAT `L`/`loc`/`get`/`set` | **`i32.load` (`84`/`36`)** | **`TF ins`** | **`TF mov`** | `sp_ld`/`sp_st` | **`x16`** | `edge_b` (`back`/`cold`/`fwd`) | `k_run(4)` med (`vs_llvm`) |
|---|---:|---|---:|---:|---:|---|---:|---|---|
| `llvm` | `1,750,526 B` | `4,625`/`32`/`1,292`/`174` | `277` | `5,466` | **`408`** | `1,253`/`436` | `14` | `0`/`1`/`66` | `505.40 ms` (`1.000x`) |
| `def` *(pre-`LF_DEDUPPHI`)* | `1,934,408 B` | `6,146`/`77`/`1,747`/`837` | `319` | `6,316` | **`939`** | `1,623`/`690` | — | — | — |
| `def` *(`83b32f2a`)* | `1,931,301 B` | `5,746`/`76`/`1,550`/`639` | `319` (`48`/`19`) | `6,074` | **`726`** | `1,592`/`686` | `36` | `89`/`75`/`67` | `494.03 ms` (`0.978x`) |
| **`MAXMISS=1` / `2`** | **`1,929,892 B`** (`-1,409`) | **`5,419`/`75`/`1,445`/`534`** | **`263` (`7`/`4`, `-56`!)** | **`5,708` (`-366`!)** | **`610` (`-116`!)** | **`1,535`/`632`** | **`18` (`-50%`!)** | `93`/`89`/`75` | **`443.94 ms` (`0.878x`, `0.899x` vs `def`)** |
| `MAXMISS=4` | `1,929,080 B` | `5,491`/`77`/`1,476`/`565` | `271` (`13`/`6`) | `6,092` (`+18`) | `822` (`+96`) | `1,593`/`703` | `80` (`+44`) | **`175`**/`88`/`100` | `615.47 ms` (`1.218x`) |
| `LOADPRE=0` | `1,889,914 B` | `5,405`/`75`/`1,438`/`527` | `271` (`7`/`4`) | `5,830` | `650` | `1,571`/`644` | `58` | `100`/`90`/`77` | `433.23 ms` (`0.857x`) |

Combined with `LF_DEDUPPHI` (`83b32f2a`), `PikeVM::search_imp` has closed **`71.5%` (`6,316 -> 5,708` vs `5,466`)** of the TurboFan ARM64 instruction gap, **`62.0%` (`939 -> 610` vs `408`)** of the `mov` gap, and **`x16` cycle-breakers dropped to `18` vs LLVM's `14`**.

### Wasm32 Size Sweep (`MAXMISS=1` / `2` vs `def`, 5/5 pure wins)
| Crate | `def` (B) | `m1` (ΔB) | **`m2` (ΔB)** |
|---|---:|---:|---:|
| `ripgrep` | `1,931,301` | `1,929,983` (`-1,318`) | **`1,929,892` (`-1,409`)** |
| `image` | `410,488` | `409,161` (`-1,327`) | **`407,955` (`-2,533`)** |
| `zstd` | `213,413` | `213,147` (`-266`) | **`213,094` (`-319`)** |
| `csv` | `162,039` | `161,710` (`-329`) | **`161,749` (`-290`)** |
| `httparse` | `36,656` | `36,579` (`-77`) | **`36,579` (`-77`)** |

## 3. Verification & Next Step
- `pliron-clif-opt/tests/loadpre_maxmiss.rs`: **3/3 passed** (`0.02s`; `skips_three_miss_under_cap_two`, `keeps_one_miss_under_cap_two`, `unset_keeps_three_miss`; `diffcheck` + verifier clean).
- `PLIRON_LOADPRE_MAXMISS=2 bash tests/wasm/smoke.sh`: **PASS**.
- **Next step:** sweep `PLIRON_LOADPRE_MAXMISS=1/2` on native x86-64 (`big-vps`, Popular-9/10 exact callgrind counts + compile time) to qualify flipping it default-on (wasm32-only or general).
