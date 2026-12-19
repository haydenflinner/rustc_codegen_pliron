# 2026-12-19 (Round 12) — `regex-automata`, `gimli` `SwitchToLookupTable`, and Linux `rustc` allocator identity

Measurement and attribution round (no code changes) resolving the three Round 12 targets.

## 1. `regex-automata` Attribution (`1.344x` wall, `1.381x` RSS `+203M`, `1.455x` text `+233 KB`)

- **NOT dead `T`-generics or duplicates** (macOS `aarch64`, `6c4ac872`):
  - `unref_libT`: pliron `45,680 B` vs LLVM `45,792 B` (identical)
  - cross-CGU `dups`: pliron `26,048 B` (140 syms) vs LLVM `30,592 B` (92 syms) — *fewer* than LLVM
  - `unref_t`: `1,224 B` vs `0 B`
  - **Matched (`1,117` syms)**: `569,344` vs `449,000 B` (**`+120,344 B`, `1.268x`**)
  - `pliron-only` (`485` syms): `+176,844 B`; `llvm-only` (`346` syms): `-63,956 B`
- **Memory profile (`PLIRON_MEM_MARK=1`)**: `CGUs=16`, `submit_ops=317,143`, `define+=242M`, `peak=594M`.
  - Top peak-raising events: `define+` `+242M`, `earlydead-free` `+77M`, `submit` `+45M`, `inline-always` `+32M`, `inline` `+23M`, `sroa` `+23M`, `memcpyopt` `+22M`, `doneB` `+11M`.
- **Knob sweep on `regex-automata`** (baseline: `2.98s`, `724.2M` RSS, `607.0M` fp, `746,188 B` `__text`):
  - `PLIRON_INLINE=0`: **`2.38s` (`-0.60s`), `612.4M` (`-111.8M`), `495.8M` fp (`-111.2M`), `716,176 B` (`-30,012 B`)**
  - `PLIRON_TAILDUP=0`: `3.15s`, `723.6M`, **`725,160 B` (`-21,028 B`)**
  - `PLIRON_MEMFAST_SMALLFN=0`: `3.08s`, `718.1M`, **`727,868 B` (`-18,320 B`)** (each `btree::node::Handle` method has 6–8 `_memmove`/`_memcpy` calls)
  - `PLIRON_JUMPTHREAD=0`: `740,163 B` (`-6,025 B`)
  - `PLIRON_PUNROLL=0`: `740,508 B` (`-5,680 B`)
  - `PLIRON_LOOPROT=0`: `762,092 B` (`+15,904 B`)
  - `PLIRON_PARTINLINE=0`: `745,340 B` (`-848 B`)
  - `PLIRON_SPEC=0`: `747,212 B` (`+1,024 B`)
  - `PLIRON_PEEL=0`: `746,204 B` (`+16 B`); `PLIRON_LOOPVEC=0`: `+0 B`
  - `INLINE=0 + TAILDUP=0 + MEMFAST_SMALLFN=0`: `685,704 B` (`-60,484 B`, still `+172,748 B` above LLVM `512,956 B`)
- **Massive `PLIRON_INLINE` cascade caught in `btree::node` & `PikeVM`**:
  - `btree::node::Handle::insert_recursing`: **`9,904 B` -> `256 B` (`38.7x`!)** with `PLIRON_INLINE=0` (LLVM: `1,036 B`)
  - `btree::node::Handle::remove_leaf_kv`: **`7,488 B` -> `416 B` (`18.0x`!)** with `PLIRON_INLINE=0` (LLVM: `936 B`)
  - `PikeVM::which_overlapping_imp`: **`18,288 B` -> `10,592 B` (`-7,696 B`)** with `PLIRON_INLINE=0` (LLVM: `8,144 B`)
  - `PLIRON_INLINE_ALWAYS=0` on top of `PLIRON_INLINE=0` gave identical `716,176 B`, isolating the cascade to the regular `inline` pass (not `inline-always`).
  - Top remaining matched gaps: `PikeVM::search_imp` (`+9,484 B`, `2.06x`), `dfa::search::find_fwd` (`+4,628 B`), `hybrid::search::find_fwd` (`+3,920 B`), `BoundedBacktracker::search_imp` (`+3,420 B`), `hybrid::search::find_rev` (`+3,412 B`), `alloc::str::join_generic_copy` (`+3,216 B`, `4.41x`).

## 2. Linux `rustc` Allocator Identity (`big-vps`, `x86_64-unknown-linux-gnu`)

Verified directly against `rustc 1.101.0-nightly (1a2c4797e 2026-10-21)`:
- **Allocator**: **`tikv_jemalloc_sys` (`jemalloc 5.3.0-1-ge13ca993e8ccb9ba9847cc330696e02839f328f7`), unprefixed, statically linked inside `bin/rustc`**.
  - `MALLOC_CONF=stats_print:true rustc --version` prints full jemalloc stats (`opt.narenas: 32`, `opt.retain: true`, `config.malloc_conf: ""`).
  - `_RJEM_MALLOC_CONF=stats_print:true` prints nothing (ignored).
- **Why `pliron-cfg/src/jearena.rs` is a 100% silent no-op on Linux**:
  - `nm $(rustc --print sysroot)/bin/rustc` shows `0000000000074be0 T mallctl` in the **static `.symtab`**, NOT `.dynsym`.
  - `ctypes.CDLL(None)` (`RTLD_DEFAULT`) confirms: `_rjem_mallctl: False`, `je_mallctl: False`, `mallctl: False`, `jemalloc_stats: False`, `malloc_trim: True` (glibc's `malloc_trim` does not touch jemalloc).
- **Implications for fixing x64 `MEM 74` (`-133 MiB syn`, `-79 MiB regex-syntax`)**:
  - Link-time `malloc_conf` global inside `rustc_codegen_pliron.so` will NOT fire (jemalloc's constructor lives in `bin/rustc` and runs before the backend dylib loads).
  - `dlsym` cannot reach `mallctl` because `bin/rustc` doesn't export it dynamically.
  - **Clean real fix**: allocate large `vendor/pliron` IR arena backing slabs (`ops`, `blocks`, `use_links`, `op_links`, `op_attr_pool`, etc.) via `mmap`/`munmap` on Linux (or `madvise(MADV_DONTNEED)` on `Context::drop`), bypassing jemalloc's 10s `dirty_decay_ms` across all 32 arenas with zero slowdown on `rustc`'s own threads.

## 3. `gimli` `1.390x` SIZ (`83,922` vs `60,396 B`, `+23,526 B`)

- **Matched (`89` syms)**: `76,626` vs `59,940 B` (**`+16,686 B`, `1.278x`**); `pliron-only` (`9` syms, mostly `btree::node`): `+7,296 B`; `dups`: `0 B` vs `0 B`.
- **`19,174 B` (`81.5%` of the entire gap!) is 10 `match`→`&'static str` functions missing LLVM's `SwitchToLookupTable`**:

| function | pliron | LLVM | ratio | delta |
|---|---:|---:|---:|---:|
| `DwOp::static_string` | `3,440 B` | `36 B` | **`95.56x`** | `+3,404 B` |
| `Arm::register_name` | `2,512 B` | `52 B` | **`48.31x`** | `+2,460 B` |
| `AArch64::register_name` | `2,272 B` | `52 B` | **`43.69x`** | `+2,220 B` |
| `X86_64::register_name` | `2,160 B` | `52 B` | **`41.54x`** | `+2,108 B` |
| `PowerPc64::register_name` | `2,064 B` | `52 B` | **`39.69x`** | `+2,012 B` |
| `RiscV::register_name` | `1,858 B` | `52 B` | **`35.73x`** | `+1,806 B` |
| `DwLang::fmt` | `1,600 B` | `188 B` | `8.51x` | `+1,412 B` |
| `DwAt::static_string` | `6,192 B` | `4,784 B` | `1.29x` | `+1,408 B` |
| `LoongArch::register_name` | `1,360 B` | `52 B` | **`26.15x`** | `+1,308 B` |
| `DwForm::fmt` | `1,440 B` | `188 B` | `7.66x` | `+1,252 B` |
| `MIPS::register_name` | `1,248 B` | `52 B` | **`24.00x`** | `+1,196 B` |

- LLVM lowers `AArch64::register_name` to **13 instructions (`52 B`)**: bounds check `w8 <= 0x7f`, `ldrb` from a 1-byte length table, `ldr` from an 8-byte ptr table (null = `None`). Implementing `SwitchToLookupTable` in `pliron-ir-opt` (where `State::globals` holds `ConstVal::Sym` + `Bits` + `Agg`) will close ~80% of `gimli` (`1.390x -> ~1.07x`) and help every Rust enum `as_str`/`Display`/`Debug` function.

## Ranked Next Levers (Round 13+)

1. **`SwitchToLookupTable` in `pliron-ir-opt`** (default-off -> flip): targets `gimli` (`-19 KB`, `1.390x -> ~1.07x`) and enum `static_string`/`Display` across all crates.
2. **Linux `mmap`/`munmap` (or `madvise`) for large `vendor/pliron` IR slabs**: bypasses jemalloc's unexportable `mallctl` and 10s `dirty_decay_ms` on `x86_64-linux` (`-80..-133 MiB`, x64 `MEM 74 -> ~85+`).
3. **`PLIRON_INLINE` cascade fix for `btree::node` / `PikeVM`**: stop the 38.7x blow-up in `insert_recursing` (`256 -> 9,904 B`) and 18x in `remove_leaf_kv` (`416 -> 7,488 B`) without hurting hot kernels (`placement.py` / `hmget` guard!).
4. **`regex-automata` `PLIRON_TAILDUP` (`-21 KB`) / `PLIRON_MEMFAST_SMALLFN` (`-18 KB`)** targeted cold/size gates.
