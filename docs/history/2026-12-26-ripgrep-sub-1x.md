# ripgrep below 1.0x LLVM (2026-12-26)

Baseline on `main` (`024fffab`), exact callgrind (`aarch64-unknown-linux-musl`,
`bench/popular/irdiff.py ripgrep --iters 1 --sub`): LLVM `561.27M`, pliron
`594.16M` (**`1.0586x`**, `+32.88M`).

## 1. Attribution

`<regex_automata::nfa::thompson::pikevm::PikeVM>::search_imp` (net of LLVM's
`25.34M` in `memcpy`) accounted for **`+26.80M` (`81.5%`)** of the gap
(`466.18M + 25.34M = 491.53M` vs `518.33M`). `grep_searcher::lines::count`
accounted for **`+2.27M` (`6.9%`)**.

Instruction-class breakdown inside `PikeVM::search_imp` (excluding LLVM's
`memcpy`):

| class | LLVM | pliron | delta |
|---|---:|---:|---:|
| `branch` | 107.35M | 124.35M | +17.00M |
| `add/sub` | 33.03M | 49.43M | +16.40M |
| `mov` | 4.14M | 19.88M | +15.74M |
| `shift` | 3.03M | 12.41M | +9.38M |
| `mem_st` | 39.10M | 46.83M | +7.73M |
| `mul/madd` | 10.50M | 17.17M | +6.67M |
| `cmp/flags` | 83.18M | 89.64M | +6.46M |
| `mem_ld` | 137.74M | 128.25M | -9.49M |
| `stack_ld` | 27.56M | 12.69M | -14.86M |

### Reference anatomy (`~/code/blood/apps/bgrep`)

- `bgrep` (`search.blood:53`) uses `(u8x32.load(data, base) == NL).bitmask()`
  + `pm != 0` + `leading_zeros` and `count_byte_avx2`.
- `grep_searcher::lines::count` (memchr NEON `count_byte`): LLVM takes
  26 insns/64 B (`4× ldp/cmeq` + `2× shrn; shrn2; and; cnt; uaddlp` +
  `uaddlp; uadalp; addp; fmov; add`). pliron took 40 insns/64 B, bouncing each
  16 B mask NEON → GPR → `and 0x8888...` → NEON → `cnt; addv` → GPR four times
  (`+2.05M`).
- `memchr::memmem::searcher::searcher_kind_neon` kept its
  `cmeq; and; shrn; mov; and; cbnz` fast-path probe tight, losing only 253k to
  two unhoisted `ldrb` index loads inside the 16 B loop.

## 2. General fixes landed

All fixes are general compiler improvements (none touch `loopvec`/`slp`,
`clifpeep.rs`, or `loadfwd.rs`; the unhoisted-load/add genus in `nexts`/sparse
and `searcher_kind_neon` is left for `helium-hd`'s `memoff_nest` work):

1. **`PLIRON_VRP_ULE`** (`pliron-clif-opt/src/ranges.rs`, test
   `pliron-clif-opt/tests/vrp_ule.rs`): `uextend(ireduce(x)) <=u x` and
   `band(x, k) <=u x` in `Ranges::implied`. Eliminates both redundant
   `StateID::new_unchecked(i) < dense.len()` bounds checks in
   `SparseSet::insert` after `assert!(i < self.capacity())`.
   `ripgrep` alone: `594.16M -> 586.65M` (**`-7.51M`**).
2. **`PLIRON_AMODESHARE_ISHL`** (`vendor/cranelift-codegen/src/machinst/lower.rs`,
   `isa/aarch64/{inst.isle,lower/isle.rs}`, test
   `pliron-clif-opt/tests/aarch64_amodeshare_ishl.rs`): keep a multi-use
   `iadd(base, ishl(i, k))` whole when the shift has one use and `1 << k` does
   not match the access width, avoiding a standalone `lsl` beside
   `add x, base, i, lsl #k` (e.g. `FollowEpsilon` 16 B struct array).
   `ripgrep` alone: `594.16M -> 584.94M` (**`-9.22M`**).
3. **`PLIRON_A64_POPCNT_VEC`** (`vendor/cranelift-codegen/src/isa/aarch64/{lower.isle,lower/isle.rs}`,
   test `pliron-clif-opt/tests/aarch64_popcnt_vec.rs`): keep `popcnt.i64` of a
   vector lane-0 extract (optionally masked by a uniform repeating byte,
   including the `vshrn_n_u16(..., 4)` movemask form) in NEON.
   `ripgrep` alone: `lines::count` `9.95M -> 9.29M` (**`-0.66M`**; `movi`
   hoisting leaves ~`0.58M` further).
4. **`PLIRON_COLDSTORE_EARLY`** (`pliron-clif-opt/src/pipeline.rs`): run the
   existing `guardsink::cold_stores` (`coldstore0`) before `slotmerge` merges
   disjoint panic-formatting slots. Sinks `SparseSet::insert`'s `i` panic-arg
   stores (`stur x, [sp, #0x20]`).
   `ripgrep` alone: `594.16M -> 586.93M` (**`-7.23M`**).
5. **`PLIRON_ALIGNFT=1`** (`vendor/cranelift-codegen/src/machinst/vcode.rs`,
   default changed from `2` to `1`): drop raised loop-head alignment when the
   fallthrough entry is inside an enclosing loop instead of executing a `b head`
   jump over an alignment pad on every outer iteration (`PikeVM::search_imp`'s
   `nexts` loop paid `3.00M + 1.65M + 1.07M + ...`).

Rejected:
- `PLIRON_A64_UMADDL_CONST` (`+0.77M` alone, `+1.86M` with the stack; removed).
- `PLIRON_COLDSTORE_DOM` (`0.00M` on `ripgrep`; reverted).

## 3. Results

### Ablation on `ripgrep` (exact callgrind, LLVM `561.27M`)

| variant | exact | vs LLVM | delta vs `024fffab` |
|---|---:|---:|---:|
| `024fffab` | `594.16M` | `1.0586x` | — |
| `PLIRON_VRP_ULE=1` | `586.65M` | `1.0452x` | `-7.51M` |
| `PLIRON_AMODESHARE_ISHL=1` | `584.94M` | `1.0422x` | `-9.22M` |
| `PLIRON_A64_POPCNT_VEC=1` | `593.50M` | `1.0574x` | `-0.66M` |
| `PLIRON_COLDSTORE_EARLY=1` | `586.93M` | `1.0457x` | `-7.23M` |
| `ALL3` (`1+2+3`) | `570.53M` | `1.0165x` | `-23.63M` |
| `STACK` (`1+2+3+4`) | `565.09M` | `1.0068x` | `-29.07M` |
| **`STACK + ALIGNFT=1`** | **`557.40M`** | **`0.9931x`** | **`-36.76M`** |

### macOS `bench/popular/run.py ripgrep` (5 rounds, ITERS=4)

| side | instr M | x LLVM | cycles M | x LLVM |
|---|---:|---:|---:|---:|
| `llvm` | `579.92` | `1.0000x` | `119.84` | `1.0000x` |
| `pliron` (`024fffab`) | `594.05` | `1.0244x` | `125.74` | `1.0492x` |
| `STACK` | `566.28` | `0.9765x` | `140.52` | `1.1725x` |
| **`STACK + ALIGNFT=1`** | **`558.18`** | **`0.9625x`** | **`118.06`** | **`0.9851x`** |

### All 10 popular crates (exact callgrind)

| crate | LLVM | `BASE` | `STACK` | `STACK + ALIGNFT=1` |
|---|---:|---:|---:|---:|
| `ripgrep` | `561.27M` | `594.16M (1.0586x)` | `565.09M (1.0068x)` | **`557.40M (0.9931x)`** |
| `image` | `242.02M` | `230.03M (0.9504x)` | `229.77M (0.9494x)` | **`228.81M (0.9454x)`** |
| `httparse` | `100.40M` | `119.62M (1.1914x)` | `119.62M (1.1914x)` | **`118.28M (1.1781x)`** |
| `tokio` | `275.05M` | `296.15M (1.0767x)` | **`295.33M (1.0737x)`** | `295.60M (1.0747x)` |
| `csv` | `521.05M` | `572.22M (1.0982x)` | `572.22M (1.0982x)` | **`572.09M (1.0980x)`** |
| `arrow` | `139.27M` | `175.78M (1.2622x)` | `175.78M (1.2621x)` | **`175.69M (1.2615x)`** |
| `blake3` | `88.59M` | `89.62M (1.0116x)` | **`89.60M (1.0114x)`** | **`89.60M (1.0114x)`** |
| `rayon` | `68.66M` | `75.72M (1.1027x)` | `75.71M (1.1026x)` | **`75.69M (1.1023x)`** |
| `zstd` | `291.70M` | `327.74M (1.1236x)` | `327.72M (1.1235x)` | **`327.72M (1.1235x)`** |
| `sha2` | `21.73M` | `27.16M (1.2496x)` | `27.16M (1.2496x)` | `27.16M (1.2496x)` |

### `bench/appbench-ext` (macOS, 3 interleaved rounds, 5/5 checksums OK)

| variant | wall | ins | cyc |
|---|---:|---:|---:|
| `BASE` | `1.049x` | `1.065x` | `1.036x` |
| `STACK` | `1.048x` | `1.060x` | `1.052x` |
| **`STACK + ALIGNFT=1`** | `1.098x` | **`1.057x`** | **`1.028x`** |

All 5 workloads improved in instructions under `STACK + ALIGNFT=1`
(`lz4_roundtrip 1.084x -> 1.080x`, `fft_f64 1.037x -> 1.036x`,
`petgraph_alloc 1.129x -> 1.100x`, `bigint_modpow 1.064x -> 1.060x`,
`chacha_arx 1.012x -> 1.011x`).
