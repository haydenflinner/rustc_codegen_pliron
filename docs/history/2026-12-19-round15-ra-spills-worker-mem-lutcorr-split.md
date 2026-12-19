# 2026-12-19 (Round 15) — `regex-automata` spill/move attribution, per-worker MEM composition + `TLS_CLCTX`, `PLIRON_LUTCORR_SPLIT` (`gimli` `0.901x`), fresh `parity.py` board

## 1. `regex-automata` matched-function `PikeVM`/`dfa`/`hybrid` gap (`1.454x`) — Attributed

Across **803 matched functions** in `regex-automata`: pliron `111,207` insns (`444,828 B`) vs LLVM `89,175` insns (`356,700 B`), ratio **`1.247x`** (`+22,032` insns / `+88,128 B`).

**Instruction-class breakdown** (% of `+22,032`-insn matched gap):

| class | pliron | LLVM | delta | share | ratio |
|---|---:|---:|---:|---:|---:|
| **`mov_reg`** | `14,201` | `7,807` | **`+6,394`** | **`+29.0%`** | **`1.82x`** |
| **`ld_sp`** | `11,689` | `7,280` | **`+4,409`** | **`+20.0%`** | **`1.61x`** |
| **`st_sp`** | `10,136` | `6,423` | **`+3,713`** | **`+16.9%`** | **`1.58x`** |
| `ld_mem` | `12,511` | `9,555` | `+2,956` | `+13.4%` | `1.31x` |
| `jmp` | `11,655` | `9,393` | `+2,262` | `+10.3%` | `1.24x` |
| `cmp` | `7,455` | `6,075` | `+1,380` | `+6.3%` | `1.23x` |
| `alu` | `15,936` | `16,912` | `-976` | `-4.4%` | `0.94x` |
| `call` | `4,280` | `5,238` | `-958` | `-4.3%` | `0.82x` |
| `mov_imm` | `5,362` | `6,137` | `-775` | `-3.5%` | `0.87x` |
| `ret` | `1,444` | `735` | `+709` | `+3.2%` | `1.96x` |
| `nop` | `776` | `208` | `+568` | `+2.6%` | `3.73x` |
| `st_mem` | `5,229` | `4,688` | `+541` | `+2.5%` | `1.12x` |
| `csel` | `1,392` | `901` | `+491` | `+2.2%` | `1.54x` |
| `trap` | `570` | `115` | `+455` | `+2.1%` | `4.96x` |
| `simd` | `774` | `320` | `+454` | `+2.1%` | `2.42x` |
| `ext` | `426` | `75` | `+351` | `+1.6%` | `5.68x` |

**`mov_reg` + `ld_sp` + `st_sp` = `65.9%` of the entire matched-function gap.** Two distinct mechanisms drive the top offenders:

1. **Inliner live-range pressure + `regalloc2` spill density** (state-machine cores):
   - `PikeVM::search_imp`: pliron **`5,040` insns** (`sub sp, #0x2c0`, `st=539/50u`, `ld=807/48u`, `mov=588`; top slot `0x218` accessed **91×**, `0x290` read-only **67×**) vs LLVM **`2,100` insns** (`sub sp, #0x1d0`, `st=62/25u`, `ld=157/22u`, `mov=135`). With `PLIRON_INLINE=0`, pliron drops to `2,726` insns (`st=173/41u`, `ld=307/37u`) — still **2.8× stores / 2.0× loads** vs LLVM.
   - `PikeVM::which_overlapping_imp`: `4,723` vs `1,950` insns (`st=397/43u`, `ld=767/42u` vs `52/25u`, `125/20u`). `INLINE=0` drops to `2,636`.
   - `dense::DFA::from_bytes_unchecked`: `1,244` vs `639` insns (`st=183`, `ld=157` vs `20`, `44`).
   - `BoundedBacktracker::search_imp`: `2,153` vs `1,330` insns (`st=164`, `ld=180` vs `48`, `64`).
2. **`PLIRON_MEMFAST_SMALL=loop` on inlined `btree::node::Handle::remove_kv`** (`+15,316 B` across top 2):
   - `base`: `2,475` / `1,874` / `1,193` insns vs LLVM `298` / `277` / `243` insns.
   - `PLIRON_MEMFAST_SMALLFN=0` and `PLIRON_MEMFAST_SMALLFN_MAX=2`: **unchanged** (`2,475` / `1,874`).
   - `PLIRON_MEMFAST=0`: `751` / `668` / `510` insns (`-14,452 B`), because the copies sit inside a CFG cycle (`self.cycles.contains(&b)` in `lower.rs:10544`), not `small_fn`. `PLIRON_INLINE=0` cuts them to `169` / `116` insns.

Neither has a zero-SPD-cost quick fix without regalloc2 improvements (copy coalescing / rematerialization / spill placement) or giving up hot inlining/loop-memcpy expansion.

## 2. MEM worst-axis endgame composition (macOS) + `TLS_CLCTX` (`024ff506`)

Measured `wait4` `ru_maxrss` across 1-CGU (`--emit=obj`) ablations:

| crate | `llvm` | `base` | `fnpool1` | `par1` | `par1-inf1` | `inf4` | `inf1` | `nocache` | `noinproc` | `noclone` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `regex-syntax` | `262.4` | `343.3` | **`316.7` (`-26.6`)** | `317.0` | `316.9` | `345.2` | `339.5` | `344.1` | `343.6` | `349.3` |
| `aho-corasick` | `229.0` | `297.1` | **`267.5` (`-29.7`)** | `267.5` | `267.5` | `295.8` | `298.7` | `297.0` | `301.5` | `295.7` |
| `regex-automata` | `465.1` | `671.2` | **`638.4` (`-32.7`)** | `638.4` | `638.4` | `681.5` | `678.5` | `680.8` | `679.4` | `677.3` |
| `syn` (1-CGU) | `474.7` | `575.1` | **`529.1` (`-46.0`)** | `536.3` | `536.1` | `577.5` | `569.2` | `579.7` | `570.1` | `575.2` |

`vmmap -summary` on a live 16-CGU `regex-automata` `rlib` compile (`535.5 MiB` live footprint / `607.5 MiB` peak):
- **Heap (jemalloc/anon mmap, 2,050 regions)**: **`523.0 MiB` dirty (`97.7%` of footprint)**.
- **Thread stacks (21 threads)**: `213.6 MiB` virtual, **`3.8 MiB` resident (`~186 KB/thread`)**.
- **System malloc zones**: **`1.0 MiB` resident**.
- **Mapped files (dylibs/rlibs)**: `43.3 MiB` clean resident (in `ru_maxrss`, not `phys_footprint`).
- **`stepcache` / `pipecache` / `xcgu_share` / `CGU_INFLIGHT`**: `~0 MiB` (within `±10 MiB` noise).

`PLIRON_MEM_MARK=1` phase footprint (1-CGU `--emit=obj`):
- `regex-syntax`: `define+ 115` → `submit 152` → `inline 220` → `nocap peak 246` (`ctxmem ~60 MB`) → `doneB peak 261 MiB`.
- `regex-automata`: `define+ 241` → `submit 335` → `inline 488` → `nocap peak 572` (`ctxmem ~156 MB`) → `doneB peak 602 MiB`.
- `syn` (1-CGU): `define+ 193` → `submit 266` → `inline 400` → `nocap peak 476` (`ctxmem ~145 MB`) → `doneB peak 505 MiB`.

`PLIRON_FNPOOL_CAP` curve on actual 16-CGU `rlib`s:
- `regex-syntax`: `llvm 283.6`, `cap6 372.6`, `cap4 359.0 (-13.6, +0.02s)`, `cap1 365.8 (+0.23s)`.
- `aho-corasick`: `llvm 257.3`, `cap6 333.2`, `cap3 322.9 (-10.3, +0.04s)`, `cap1 329.2 (+0.21s)`.
- `regex-automata`: `llvm 524.6`, `cap6 716.5`, `cap4 706.3 (-10.2, +0.02s)`, `cap2 694.1 (-22.4, +0.13s)`, `cap1 683.9 (-32.6, +0.67s)`.
- `syn`: `llvm 596.1`, `cap6 622.8`, `cap4 613.6 (-9.2, +0.02s)`, `cap2 596.2 (-26.6, +0.12s)`.

**Fix landed (`024ff506`)**: `pliron-clif-lower/src/lower.rs` previously held **two** separate persistent `cranelift_codegen::Context`s per CGU thread (`STEAL_CTX` TLS in `steal_fnjob` + `let mut wcl = Context::new()` in `Pending::Pool`). Replaced both with a single swap-out `TLS_CLCTX` (`with_tls_clctx`, panic- and re-entrancy-safe; nested `cgu_steal()` uses a temporary `Context` dropped on return). `Context::clear()` retains high-water `regalloc_ctx`/`cfg`/`domtree`/`func` capacities, so unifying eliminates up to 8 duplicate high-water contexts at zero compile-time cost. Byte-identical across all 8 `ctime-v2` inputs.

## 3. `PLIRON_LUTCORR_SPLIT` + unique LUT global naming fix (`024ff506`, `6806f92c`)

Added `try_split_dense_cluster` in `pliron-ir-opt/src/lutcorr.rs`: when a constant-sink `llvm.switch` spans `> MAX_N` (4096) due to sparse vendor discriminants, peels off the largest dense cluster (`len >= 8`, `span <= MAX_N`, `density >= 25%`, gap threshold 64) behind an unsigned `icmp ule (x - c_min), (c_max - c_min)` guard and folds it with the existing `analyze`/`emit` path (omitting the duplicate inner range check when `default_else.is_none()`).

**Pre-existing bug caught & fixed during exhaustive verification**: `lutcorr.rs` previously named emitted LUT globals `__pliron_lut.{fname}.{tabs}` with `tabs` resetting to `0` per `emit()` call. When two switches folded in the same function, the second overwrote the first in `st.globals` (`DwTag(0xb)` read a length byte `0x4d` as a string pointer and segfaulted). Switched both `emit_tab` and `Pos::RawTab` to `st.counter += 1`.

**`gimli` impact (`-11,488 B`, `-17.45%` on top of R13+R14; `-29,574 B` / `-35.24%` from R12 `83,922 B`):**
- `DwAt::static_string`: `6,192 -> 552 B` (`-5,640 B`)
- `DwTag::static_string`: `2,772 -> 800 B` (`-1,972 B`)
- `DwForm::Display::fmt`: `1,440 -> 352 B` (`-1,088 B`)
- `DwLang::Display::fmt`: `1,584 -> 544 B` (`-1,040 B`)
- `DwForm::static_string`: `976 -> 104 B` (`-872 B`)
- `DwLang::static_string`: `1,136 -> 272 B` (`-864 B`)

All 7 other `ctime-v2` inputs: byte-identical (`+0 B`).
- Exhaustive `gimli` oracle (all `65,536` `u16` inputs for `DwAt`/`DwTag`/`DwForm`/`DwLang` `static_string` + `Display::fmt` and all `256` `u8` for `DwOp`/`DwAte`/`DwEhPe`/`DwCfa` `Display::fmt`): exact hash match `500 d2c7650b3ef0d74c` vs LLVM.
- Unit tests: 7/7 `lutcorr` tests pass (incl. `splits_sparse_i16_cluster` and `unique_lut_global_names_in_one_func`).
- Gate: `024ff506` default-off **159/159 in 770.5 s**; `6806f92c` `PLIRON_LUTCORR_SPLIT` default-on **159/159 in 766.6 s**.

## 4. Fresh full `parity.py` sweep (`6806f92c`, `aarch64-apple-darwin`, `ctime-v2`)

| category | weight | pliron/LLVM | rating | notes |
|---|---|---|---|---|
| SPD runtime speed | 30 | `0.913` | **`107`** | native `0.897` (19 kernels) · wasm `0.930` (16 kernels, single-layout) |
| CMP compile time | 15 | `1.039` | **`97`** | `v2` 8 inputs (`v1`: **`0.991`**) |
| MEM compile memory | 10 | `1.194` | **`87`** | `v2` 8 inputs (`v1`: **`1.170`**) — worst axis |
| SIZ code size | 10 | `1.148` | **`90`** | `v2` `1.149` (`v1`: **`1.125`**) + `wasmbench.wasm` `110,958/97,403 B` (`1.139x`) |
| STK stack frames | 15 | `0.975` | **`102`** | `regex-syntax`, 339 shared fns (`48,096` vs `49,312 B`) |
| COR correctness | 20 | `1.000` | **`100`** | carried from 2026-12-08 20/20 `crates.py` |

Overall (incl. carried `COR 100`): **`100`** (`99.65`; `parity.py` without `COR`: `99`).

| input | CMP | MEM | SIZ |
|---|---:|---:|---:|
| `kernels` | `1.153` (`361/313ms`) | `1.209` (`179.9/148.9M`) | `1.285` (`37,596/29,260B`) |
| `kernels-wasm` | `0.847` (`330/390ms`) | `1.171` (`151.5/129.3M`) | `1.196` (`32,082/26,827B`) |
| `regex-syntax` | `1.077` (`1233/1145ms`) | `1.267` (`370.6/292.5M`) | `1.236` (`277,936/224,792B`) |
| `regex-wasm` | `0.847` (`1669/1972ms`) | `1.184` (`300.3/253.7M`) | `1.162` (`241,662/207,914B`) |
| `syn` | `1.076` (`2781/2586ms`) | **`1.034`** (`611.8/591.5M`) | **`0.815`** (`819,400/1,005,456B`) |
| `aho-corasick` | `1.048` (`823/785ms`) | `1.315` (`337.3/256.4M`) | `1.291` (`169,400/131,220B`) |
| `regex-automata` | `1.316` (`3239/2462ms`) | `1.391` (`723.5/520.2M`) | `1.454` (`745,740/512,956B`) |
| `gimli` | `1.024` (`1206/1178ms`) | **`1.031`** (`342.2/332.1M`) | **`0.901`** (`54,412/60,396B`) |
| **`v2` geomean** | `1.039` | `1.194` | **`1.149`** (was `1.216` R11, `1.188` R13, `1.177` R14) |
| **`v1` geomean** | `0.991` | `1.170` | **`1.125`** |
