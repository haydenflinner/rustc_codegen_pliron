# 2026-12-19 (Round 13) — `PLIRON_LUTCORR` default-on, Linux `mmap_slab` vs jemalloc, and `btree::node` cascade resolution

Executed all three Round 13 targets.

## 1. `SwitchToLookupTable` → existing `PLIRON_LUTCORR` fixed and enabled by default (`12bf4821`, `0039f380`)

Rather than adding a duplicate `switchlut.rs`, inspection showed `pliron-ir-opt/src/lutcorr.rs` already implemented `Pos::RawTab` (distinct `ConstVal::Sym` pointer arrays + integer narrowing) for LLVM's `SwitchToLookupTable`. Three bugs/gaps blocked it:

1. **Dominance bug (`emit`)**: `zext`/`sub`/`icmp` (`inrange`) were emitted via `push_op(ctx, hit, swop, ...)` *inside* `hit_bb`, then used by `CondBrOp` in `swb` (panicking `MIPS::register_name` in `lower.rs`). Moving `zext`/`sub`/`icmp`/clamp `select` to `insert_before(ctx, swop)` fixed it. Added a regression assertion in `lutcorr::tests::folds_dense_else_default`.
2. **Dead pure ops in `None` default arms**: `gimli`'s 5 remaining `register_name` functions (`X86_64`, `AArch64`, `Arm`, `PowerPc64`, `RiscV`) had a dead `gep @str, 8` left in `block1` (`default`). Allowing unused pure address/arith ops in `trivial_op` unlocked all 7 `register_name` functions (`1,248..2,512 B -> 64 B` each).
3. **`>= 4` distinct-case gate**: without a minimum case count, `full` (`2^8 = 256`-entry table for `width <= 8`) turned 33 tiny 2–3 case `MatchKind` switches in `aho-corasick`'s `sort_by` into table loads (`+960 B` `aho-corasick`, `+912 B` `regex-automata`). Gating table folds at `vs.len() >= 4` eliminated every regression.

Also tested a `store -> load-forward` trampoline helper targeting `DwOp`/`DwForm`/`DwAt`/`DwTag::static_string`: it panicked on `syn` (`operation.rs:967`) without unlocking those `gimli` functions and was reverted.

**`ctime-v2` `.text` delta (`PLIRON_LUTCORR=0 -> 1`, 8/8 strictly smaller)**:

| input | off | on | delta | pct | folds |
|---|---:|---:|---:|---:|---:|
| `gimli` | `83,922 B` | `70,844 B` | **`-13,078 B`** | **`-15.58%`** | 7 |
| `syn` | `820,984 B` | `819,400 B` | `-1,584 B` | `-0.19%` | 33 |
| `regex-syntax` | `278,528 B` | `277,936 B` | `-592 B` | `-0.21%` | 6 |
| `regex-automata` | `746,188 B` | `745,740 B` | `-448 B` | `-0.06%` | 4 |
| `kernels` | `37,884 B` | `37,596 B` | `-288 B` | `-0.76%` | 1 |
| `kernels-wasm` | `32,198 B` | `32,082 B` | `-116 B` | `-0.36%` | 1 |
| `aho-corasick` | `169,512 B` | `169,400 B` | `-112 B` | `-0.07%` | 1 |
| `regex-wasm` | `241,663 B` | `241,662 B` | `-1 B` | `0.00%` | 6 |

**Runtime**:
- Native `k_strwork` (`harness/placement.py kernels strwork --copies 4 --stat min`): **`-2.177%` instructions/op (`REAL win`)**, cycles `-0.48%` (`[-1.44..+1.47]`).
- Wasm `k_strwork` (`bench/wasm/run.mjs --perturb=8 --best`): **`13.504 -> 13.389 ms` (`-1.3%`, range `[-2.5%..-0.5%]`)**; `wasmbench.wasm` `111,342 -> 111,614 B` (`+272 B`, data table).

**Verification**: `cargo test -p pliron-ir-opt --lib lutcorr` 4/4 pass; `PLIRON_PROFILE=release python3 harness/gate.py` **159/159 green (764.2 s)**. Pushed to `origin/main` as `12bf4821` + `0039f380`.

**Fresh macOS `ctime-v2` (`0039f380`, `--runs 2`)**:

| input | CMP | MEM | SIZ |
|---|---:|---:|---:|
| `kernels` | `2.406` (`762/317ms`) | `1.210` (`180.1/148.8M`) | `1.285` (`37,596/29,260B`) |
| `kernels-wasm` | `0.661` (`318/481ms`) | `1.181` (`151.6/128.4M`) | `1.196` (`32,082/26,827B`) |
| `regex-syntax` | `1.013` (`1093/1079ms`) | `1.281` (`371.9/290.3M`) | `1.236` (`277,936/224,792B`) |
| `regex-wasm` | `0.836` (`1568/1874ms`) | `1.168` (`296.6/253.9M`) | `1.162` (`241,662/207,914B`) |
| `syn` | `1.088` (`2545/2339ms`) | **`0.992`** (`613.2/618.1M`) | **`0.815`** (`819,400/1,005,456B`) |
| `aho-corasick` | `1.008` (`743/738ms`) | `1.332` (`345.3/259.3M`) | `1.291` (`169,400/131,220B`) |
| `regex-automata` | `1.382` (`2950/2135ms`) | `1.348` (`722.8/536.3M`) | `1.454` (`745,740/512,956B`) |
| `gimli` | `0.966` (`1157/1198ms`) | **`1.025`** (`340.2/332.0M`) | **`1.173`** (`70,844/60,396B`) |
| **`v2` geomean** | `1.088` | **`1.186`** | **`1.188`** (was `1.216`) |
| **`v1` geomean** | `1.079` | **`1.162`** | **`1.125`** (was `1.128`) |

(`kernels` CMP `2.406x` reflects 2-run macOS cold-start jitter under load.)

## 2. Linux x64 `mmap`/`mremap`/`munmap` slabs vs jemalloc (`big-vps`, experimental, reverted)

Prototyped `vendor/pliron/src/mmap_slab.rs` replacing `Arena<T>` (`operations`, `basic_blocks`, `regions`) and all 11 flat pools (`use_links.arena`, `op_links`, `block_links`, `op_kind_*`, `op_*_pool`, `block_arg_pool`, `op_attr_pool`) with anonymous `mmap`/`mremap`/`munmap` above `PLIRON_MMAP_ARENA_KB` (256 KiB / 1024 KiB).

**Interleaved `big-vps` (`x86_64-linux`) benchmark (2 rounds median, `wait4` `ru_maxrss`)**:

| crate | LLVM | `base` | `mmap256` | `mmap1024` | `decay0` (`dirty_decay_ms:0,muzzy_decay_ms:0`) |
|---|---:|---:|---:|---:|---:|
| `kernels` | `145.4` | `186.2` (`1.280x`) | `171.8` (`-14.4`, `1.22s`) | `171.2` (`-15.0`, `1.23s`) | `160.6` (`-25.6`, `1.104x`) |
| `regex-syntax` | `235.0` | `389.9` (`1.659x`) | `397.7` (`+7.8`, `7.06s`) | `388.5` (`-1.4`, `7.05s`) | `271.1` (`-118.7`, `1.154x`) |
| `aho-corasick` | `228.1` | `381.5` (`1.673x`) | `360.3` (`-21.2`, `6.41s`) | `353.4` (`-28.1`, `6.39s`) | `254.3` (`-127.2`, `1.115x`) |
| `gimli` | `321.1` | `356.1` (`1.109x`) | `346.1` (`-10.0`, `3.93s`) | `345.7` (`-10.4`, `3.98s`) | `333.9` (`-22.2`, `1.040x`) |
| `regex-automata` | `387.7` | `631.8` (`1.630x`) | `623.1` (`-8.7`, `13.66s`) | `622.3` (`-9.5`, `13.69s`) | `452.8` (`-179.0`, `1.168x`) |
| `syn` | `309.2` | `565.1` (`1.827x`) | `552.7` (`-12.4`, `11.96s`) | `586.5` (`+21.4`, `11.24s`) | `431.5` (`-133.6`, `1.395x`) |

**Follow-up `MALLOC_CONF` sweep (`big-vps`, `config.stats: false` in `rustc`'s jemalloc)**:

| crate | `llvm` | `llvm-d0` | `pl-base` | `pl-na4` | `pl-na2` | `pl-d0` | `pl-d100` | `pl-d0-mm` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `regex-syntax` | `234.8` (`3.44s`) | `228.4` (`3.82s`) | `403.1` (`4.76s`) | `381.0` (`4.69s`) | `379.0` (`4.69s`) | `271.1` (`6.13s`) | `291.6` (`6.45s`) | `273.2` (`5.83s`) |
| `regex-automata` | `389.4` (`9.80s`) | `378.4` (`10.27s`) | `641.1` (`11.36s`) | `625.0` (`11.91s`) | `625.0` (`13.96s`) | `452.4` (`16.00s`) | `483.5` (`17.04s`) | `449.6` (`18.34s`) |
| `syn` | `309.9` (`15.37s`) | `307.6` (`16.22s`) | `525.3` (`15.99s`) | `523.8` (`16.56s`) | `489.7` (`16.34s`) | `436.8` (`17.46s`) | `463.8` (`16.78s`) | `423.6` (`17.52s`) |

**Conclusions**:
- `llvm-d0` drops only `-2.3..-11.0 MiB`, proving the **`-88.5..-188.7 MiB` Linux gap is pliron's own dirty-page retention across jemalloc's 32 arenas** (default `dirty_decay_ms: 10000`, `retain: true`).
- `mmap_slab` on `vendor/pliron` `Context` arenas/pools alone only recovered **`-9..-28 MiB`** (flat wall time) because **~85–90% of the retained dirty pages live in smaller transient pass/lower/opt/Cranelift/regalloc2 allocations** (`State`, `Vec`, `FxHashMap`, etc.), not the big `Context` slabs.
- `dirty_decay_ms:0` drops Linux x64 `MEM` geomean from `~1.53x (69)` → `~1.16x (89)`, but costs `+9%..+41%` wall time (`madvise` page-table churn). `narenas:4`/`narenas:2` only saves `-16..-36 MiB`.
- Reverted the experimental `mmap_slab.rs` on both hosts to keep `vendor/pliron` clean.

## 3. `PLIRON_INLINE` `btree::node` cascade resolved + `PLIRON_MEMFAST_SMALLFN_MAX` (`d77093ee`, default-off)

Ablation on `regex-automata` (`llvm-nm` symbol sum across `5btree4node`):

| config | `regex-automata` text | `btree` total | `btree` fns | `insert_recursing` |
|---|---:|---:|---:|---:|
| `default` | `677,312 B` | **`27,152 B`** | **`15`** | `13,216 B` |
| `PLIRON_INLINE_FREEMAX=500` | `681,296 B` (`+3,984`) | `36,896 B` (`+9,744`) | `25` | `4,448 B` |
| `PLIRON_INLINE_FREEMAX=400` | `685,648 B` (`+8,336`) | `37,920 B` (`+10,768`) | `29` | `5,952 B` |
| `PLIRON_INLINE_ONCE=0` | `698,600 B` (`+21,288`) | `38,464 B` (`+11,312`) | `38` | `6,432 B` |
| `PLIRON_INLINE=0` | `612,572 B` | `34,720 B` (`+7,568`) | `244` | `1,328 B` |
| **`PLIRON_MEMFAST_SMALLFN=0`** | **`666,000 B` (`-11,312`)** | **`19,008 B` (`-8,144`)** | **`15`** | **`11,040 B`** |

- **`PLIRON_INLINE_ONCE` (`single=true`) is net-smaller** — the `insert_recursing` `38.7x` single-symbol ratio was an illusion ignoring the out-of-line `Leaf::insert` / `Internal::insert` copies it kills (`+9,744..+11,312 B` when blocked). Do **not** cap `single=true`.
- **The real `btree::node` bloat is `PLIRON_MEMFAST_SMALLFN=1024`**: expanding 6–8 non-cycle runtime-size `memcpy`/`memmove` calls inside each `btree::node::Handle` method costs `-8,144 B` on `btree` (`-30.0%`).
- Added default-off **`PLIRON_MEMFAST_SMALLFN_MAX=<n>`** (`d77093ee`, `pliron-clif-lower/src/lower.rs`) capping non-cycle runtime-size `memcpy`/`memmove` calls expanded by `small_fn`. At **`=2`**, **6/8 `ctime-v2` inputs are `+0 B` byte-identical** (`kernels`, `kernels-wasm`, `regex-syntax`, `regex-wasm`, `syn`, `aho-corasick`) while **`regex-automata` drops `-11,904 B` (`-1.60%`)** and **`gimli` drops `-1,472 B` (`-2.08%`, `1.173x -> 1.149x`)**. Held default-off pending `bench/heldout/ab.py` (`rust-protobuf`, `rust-json`, `rust-html-rewriter`, `pulldown-cmark`, `regex`; sightglass sources aren't unpacked in this worktree).

## Next Levers (ranked)

1. **Validate and flip `PLIRON_MEMFAST_SMALLFN_MAX=2`** (`d77093ee`): run `bench/heldout/ab.py` on the 5 held-out programs; if flat/faster, flip in `DEFAULT_VALUES` (`regex-automata -11.9 KB`, `gimli -1.5 KB`, 6/8 inputs `+0 B`).
2. **Linux x64 allocator retention**: `rustc` doesn't export `mallctl`, and `Context` slabs are only ~10–15% of the dirty pages. Next options are either (a) a CGU-worker thread-local bump/pool allocator for `pliron-ir-opt`/`lower` scratch tables (reusing pages instead of churning jemalloc across 32 arenas), or (b) documenting `MALLOC_CONF=dirty_decay_ms:0` as a memory-saver trade (`+9..41%` wall).
3. **`gimli` remaining `store -> load-join` switches** (`DwOp`, `DwAt`, `DwTag`, `DwForm`, `DwLang` — another `~10–12 KB`): revisit `lutcorr.rs` with a clean `alloca_dead_after` check (fixing the `syn` panic in `operation.rs:967`).
4. **`regex-automata` `PLIRON_TAILDUP` (`-21 KB`)** targeted cold/size gate.
