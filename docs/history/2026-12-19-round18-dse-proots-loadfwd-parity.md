# 2026-12-19 (Round 18) — Byte-identical `dse`, `proots::facts_cfg`, and `loadfwd` speedups (`CMP v2` `1.015x` / `99`), fresh `parity.py` checkpoint

Zero changes to `vendor/regalloc2`, `vendor/cranelift-codegen`, or `pliron-clif-lower/`. Only `pliron-clif-opt/src/{dse,proots,loadfwd}.rs` edited (`+81/-22` lines).

## 1. Cross-pass `CFG` / `DT` / `LA` recomputation (structural question)

`samply` (`2 kHz`, symbolicated via `.syms.json`) on `regex-automata` inside `run_pipeline`:
- **`533 / 7,639` samples = `7.0%` of `*pipeline*`, only `2.6%` of total compile**, spread thinly across 18+ callers (`jumpthread::run_rnn 48`, `taildup 28`, `slotmerge 24`, `proots::alias_map 23`, `edgefwd 21`, `cparm 20`, `stepcache 20`, `ifconv 20`, `nonnegative_ivs 18`, `sameargs 16`, `s_jtround 16`, `jumpthread::fnn 15`, `lcse_la 13`, ...).
- **Verdict**: no single dominant recomputation bottleneck — `pipeline::Analysis` already covers the hot shared sites, so no speculative cross-pass analysis rewrite is justified.

## 2. Per-pass optimization curve (all 8/8 `ctime-v2` SHA256 byte-identical)

Post-R17 profile order (`PLIRON_TIMING=1` on `regex-automata` / `syn`): `jumpthread` (`755/711 ms`, tuned in R17), `loadfwd+loadfwd2` (`571/612 ms`), `licm+licm2+licm3` (`716/~350 ms`), `dse+dse3` (`468/~200 ms`), `ifconv2` (`386/378 ms`, flat in `samply`), `mergechain` (`257/250 ms`), `scopedfwd` (`302/129 ms`).

| step | file | change | key median-of-3 delta vs prior step |
|---|---|---|---|
| **A** | `dse.rs` | `Demands::union`: single `entry(r)` lookup per root (not per `(x,w)`), `Vacant` fast-path (`v.clone()`), skip `dst == v`, linear sorted-set merge instead of `binary_search` + `Vec::insert` | `regex-automata`: `dse 286.4→198.9 ms` (**`-30.6%`**), `dse3 181.4→121.2 ms` (**`-33.2%`**, **`-147.7 ms`**); `syn`: `dse 134.9→117.1 ms` (`-13.2%`) |
| **B** | `proots.rs` | `facts_cfg`: `reach` `FxHashSet<Block>` → `SecondaryMap<Block, bool>`, scan `func.layout.last_inst(b)` instead of every inst in `block_insts(b)` (only terminators have `branch_destination`) | `regex-automata`: `licm 323.4→245.2 ms` (**`-24.2%`**), `licm3 223.8→190.6 ms` (`-14.8%`), `loadfwd2 200.0→168.2 ms` (`-15.9%`); `syn`: `licm 189.0→160.6 ms` (`-15.0%`), `loadfwd 425.3→394.9 ms` (`-7.1%`), `loadfwd2 186.9→163.6 ms` (`-12.5%`) |
| **C** | `loadfwd.rs` | `isolated_escapes_x` (98 samples across `loadfwd`/`dse`/`licm`): `reach` → `SecondaryMap<Block, bool>`, skip non-`int` / `< 32`-bit values before `rmemo`; `root_min`: guard empty `na`; `transfer`: guard empty `inv_insts`/`ofz` | `regex-automata`: `loadfwd 357.1→325.4 ms` (`-8.9%`), `loadfwd2 168.2→152.5 ms` (`-9.3%`), `licm3 190.6→176.0 ms` (`-7.7%`); `syn`: `dse 117.1→107.1 ms` (`-8.5%`), `dse3 74.4→62.2 ms` (`-16.4%`) |
| **stop** | `edgespec.rs` | Checked `W::cone(d)` (`13.1%` of `mergechain`): already memoized in `self.cones: RefCell<FxHashMap<Block, Cone>>`; `ifconv2` self-time is flat (`<=5.6%` each) | clean diminishing-returns plateau |

- **SHA256 byte-identity**: **8/8 `ctime-v2` outputs match R17 `160df8b4` bit-for-bit** (`kernels`, `kernels-wasm`, `regex-syntax`, `regex-wasm`, `syn`, `aho-corasick`, `regex-automata`, `gimli`).
- **Gate**: `PLIRON_PROFILE=release python3 harness/gate.py` **159/159 green in 766.8 s** (committed as `19689078`).

## 3. Fresh `parity.py` checkpoint (`19689078`, `aarch64-apple-darwin`, `ctime-v2`)

| category | weight | pliron/LLVM | rating | notes |
|---|---|---|---|---|
| SPD runtime speed | 30 | `0.916` | **`106`** | native `0.901` (19 kernels) · wasm `0.930` (16 kernels, single-layout) |
| CMP compile time | 15 | **`1.015`** | **`99`** | `v2` 8 inputs (`v1`: **`0.964`**, was R15 `1.039` / `97`, R17 `1.022` / `98`) |
| MEM compile memory | 10 | `1.199` | **`87`** | `v2` 8 inputs (`v1`: **`1.181`**) — worst axis |
| SIZ code size | 10 | `1.148` | **`90`** | `v2` `1.149` (`v1`: **`1.125`**) + `wasmbench.wasm` `110,958/97,403 B` (`1.139x`) |
| STK stack frames | 15 | `0.975` | **`102`** | `regex-syntax`, 339 shared fns (`48,096` vs `49,312 B`) |
| COR correctness | 20 | `1.000` | **`100`** | carried from 2026-12-08 20/20 `crates.py` |

Overall: **`100`** (`parity.py` without `COR`: `100`; incl. carried `COR 100`: `99.65`).

| input | CMP | MEM | SIZ |
|---|---:|---:|---:|
| `kernels` | `1.081` (`331/307ms`) | `1.188` (`176.9/148.9M`) | `1.285` (`37,596/29,260B`) |
| `kernels-wasm` | `0.833` (`311/374ms`) | `1.186` (`153.4/129.4M`) | `1.196` (`32,082/26,827B`) |
| `regex-syntax` | **`0.992`** (`1066/1075ms`) | `1.310` (`380.8/290.6M`) | `1.236` (`277,936/224,792B`) |
| `regex-wasm` | `0.856` (`1569/1833ms`) | `1.217` (`308.7/253.6M`) | `1.162` (`241,662/207,914B`) |
| `syn` | `1.092` (`2533/2320ms`) | **`1.023`** (`618.2/604.3M`) | **`0.815`** (`819,400/1,005,456B`) |
| `aho-corasick` | `1.009` (`738/732ms`) | `1.317` (`339.7/258.0M`) | `1.291` (`169,400/131,220B`) |
| `regex-automata` | `1.361` (`2944/2163ms`) | `1.370` (`730.4/533.1M`) | `1.454` (`745,740/512,956B`) |
| `gimli` | **`0.981`** (`1175/1198ms`) | **`1.028`** (`341.4/332.0M`) | **`0.901`** (`54,412/60,396B`) |
| **`v2` geomean** | **`1.015`** | `1.199` | `1.149` |
| **`v1` geomean** | **`0.964`** | `1.181` | `1.125` |

## 4. Endgame recommendation (~4 hours remaining)

With `CMP v2` at `1.015` (`99`, `v1 0.964`), `SIZ v2` at `1.148` (`90`, `gimli 0.901x`, `syn 0.815x`), `SPD` at `0.916` (`106`), `STK` at `0.975` (`102`), and `MEM v2` at `1.199` (`87`), the non-`vendor/` low-hanging fruit on macOS MEM/SIZ/CMP is largely harvested. Recommended use of the final ~4 hours:

1. **Verification hardening (highest value, currently carried since 2026-12-08!)**:
   - Re-run `harness/crates.py --tier 1` (and `--tier 2` if time allows) plus `harness/gate.py --full` (wasm sysroot leg) on `19689078` so `COR 100` is fresh on `HEAD`, not an 11-day-old carried number!
   - Re-run the `big-vps` x86-64 `ctime-v2` + 8-app PMU (`appbench`) check against `19689078` so both platforms have a synchronized post-R18 baseline (confirming R13–R18 `lutcorr`, `TLS_CLCTX`, `ranges`, `jumpthread`, `dse`, `proots`, `loadfwd` wins on Linux x64 too).
2. **Coordinate with carbon lanes on the one true remaining SIZ/SPD lever**: hand off the R15 `regex-automata` `PikeVM::search_imp` finding (`mov_reg +29%`, `ld_sp +20%`, `st_sp +17%` = `65.9%` of the 803-fn gap) as a `vendor/regalloc2` target.
3. **Only if time remains after verification**: check `pliron-ir-opt` `ascent!` Datalog passes (`nowrite` showed up next to `nocap` in R15) — replacing `nowrite`'s `ascent!` tables with a flat loop like `PLIRON_NOCAP_FAST` could shave part of the `+65–82 MiB` transient IR-opt footprint spike on `regex-automata`/`syn` without touching `vendor/`.
