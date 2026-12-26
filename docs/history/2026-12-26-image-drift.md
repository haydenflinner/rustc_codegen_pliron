# `image` drift bisect & `PLIRON_INLINE_LEAN_WARM_DROP` (2026-12-26)

`image` exact (aarch64 callgrind, `bench/popular/irdiff.py image --iters 1 --sub`,
LLVM `242.02M`) had drifted from `0.9420x` (`227.99M`,
[`2026-12-25-symrow-rotation.md`](2026-12-25-symrow-rotation.md)) to `0.9511x`
(`230.20M`, accepted cost of `PLIRON_INLINE_SLOTFLOW`, `8226830f`) and then
silently to `0.9626x` (`232.97M`) at lane close.

## Methodology: knob-off sweep before commit bisect

Instead of commit-bisecting across ~50 commits between `8226830f` and `90dddb9c`
(hours), we first ran a **single-build-dir 14-knob-off sweep on current `main`**
(`90dddb9c`, ~3.5 minutes total): reusing one `ir-pliron-sweep` directory and
clearing stale `target/backends/*` entries between probes kept disk under 200 MB
and turned every default-on flip since `8226830f` into a ~15-second A/B test.

Use this pattern first for any future silent drift hunt: commit-bisect only
what survives the knob-off sweep.

### 14-knob-off sweep results (`image`, baseline `232.97M` = `0.9626x`)

| Knob off | Total (`M`) | Ratio | Knob cost vs default |
|---|---:|---:|---:|
| `PLIRON_INLINE_LEAN=0` | **`230.20M`** | **`0.9511x`** | **`+2.78M`** (`hs +2.78M`) |
| `PLIRON_INLINE_LEAN_WARM=0` | **`230.03M`** | **`0.9504x`** | **`+2.95M`** (`hs +2.76M`, `gb +0.15M`, `rs +0.04M`) |
| `PLIRON_INLINE_SLOTFLOW=0` | **`228.44M`** | **`0.9439x`** | **`+4.53M`** (accepted) |
| `PLIRON_IDIOM_PASSTHRU=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_INLINE_LEAN_TP=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_XDEDUP=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_PARTINLINE_SLOT=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_PARTINLINE_SLOTGEP=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_REMAT_SADDR_IDX=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_A64_ATOMFREE=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_A64_ISB=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_A64_TLSOUT=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_SHRINKWRAP_FRAME=0` | `232.97M` | `0.9626x` | `0.00M` |
| `PLIRON_ELABKEEP_EXACT=0` | `232.97M` | `0.9626x` | `0.00M` |

*(The Hacker's Delight campaign commits `PLIRON_X64_ANDZF`, `PLIRON_POPCNT_LOOP`,
`PLIRON_POPCNT_SWAR`, `PLIRON_A64_SHIFTREG`, `PLIRON_XORSEL` landed after
`74ed0ab8` and also moved `image` by `0.00M`.)*

### 2×2 interaction table (`SLOTFLOW × LEAN_A64 × LEAN_WARM_A64`)

| `SLOTFLOW` | `LEAN_A64` | `LEAN_WARM_A64` | `image` exact | Ratio | Notes |
|---:|---:|---:|---:|---:|---|
| 0 | 0 | — | **`227.99M`** | **`0.9420x`** | Exact pre-SLOTFLOW baseline |
| 0 | 16 | 1 | `228.44M` | `0.9439x` | `+0.45M` |
| 1 | 0 | — | **`230.20M`** | **`0.9511x`** | Exact post-SLOTFLOW baseline (`+2.21M`, incl. `raw_vec/mod.rs:635` `+0.696M`) |
| 1 | 16 | 0 | **`230.03M`** | **`0.9504x`** | `LEAN=16` without `WARM` beats `LEAN=0` by `0.17M` |
| 1 | 16 | 1 | **`232.97M`** | **`0.9626x`** | Default at `90dddb9c` (`+2.95M` from `WARM`) |

`raw_vec/mod.rs:635` (`vec![0; n]` zeroing moved out of `calloc`) was **`0.000M`**
under `LEAN=0` alone and **`+0.696M`** under `SLOTFLOW=0` alone — it belongs to
the accepted `PLIRON_INLINE_SLOTFLOW` (`8226830f`) commit, not the unattributed drift.

## Root cause in `horizontal_sample`

`PLIRON_INLINE_LEAN_WARM_A64` (`628ca727`) withheld the lean waiver at call
sites in blocks that cannot reach a `return` (unwind/panic pads). In
`image::imageops::sample::horizontal_sample::<Rgba<u8>, u8>`, that left outer
`drop_glue::<ImageBuffer<...>>` out-of-line on the unwind edges while
`drop_glue::<RawVec<f32>>` still inlined to `__rust_dealloc` on the normal exit
(under `LEAN=0`, both edges called `drop_glue::<RawVec<...>>`).

The frame grew from `0x1a0` to `0x1b0` and spilled **5 values inside the
556,800-iteration pixel loop** (`5 × 556,800 = +2.78M`):

1. `ldur q1, [sp, #0xa0]` (`255.0f`, `image-0.25.10/src/utils/mod.rs:134`)
2. extra `b` around the spilled reload (`image-0.25.10/src/utils/mod.rs:134`)
3. `ldur q2, [sp, #0x90]` (`256.0f`, `num-traits-0.2.19/src/cast.rs:328`)
4. `ldur x7, [sp, #0xd8]` (`outx`, `image-0.25.10/src/images/buffer.rs:833`)
5. extra `ldr x6, [sp, #0x140]` + `ldr x6, [sp, #0x138]` (`out.len`/`out.ptr` vs one `ldur x23`, `buffer.rs:833`)

## Fix: `PLIRON_INLINE_LEAN_WARM_DROP`

Exempt `is_drop_glue(cs)` (`core::ptr::drop_glue` / `drop_in_place`) from
`lean_warm` blocking in `pliron-ir-opt/src/inline.rs` (both the primary lean
check and the `PLIRON_INLINE_LEAN_TP` check). Non-drop cold calls stay blocked
by `lean_warm`.

### Verification (`=0` vs `=1`, exact callgrind per iteration, all checksums OK)

| Crate / Workload | LLVM | `WARM_DROP=0` | `WARM_DROP=1` (default) | Delta |
|---|---:|---:|---:|---:|
| **`image`** | `242.02M` | `232.97M` (`0.9626x`) | **`230.03M` (`0.9504x`)** | **`-2.95M`** (`hs 78.67->75.91`, `gb 5.76->5.61`, `rs 55.52->55.47`) |
| **`zstd`** (`compress_block`) | `291.70M` | `327.71M` (`1.1235x`, `cb 109.50M`) | **`327.74M` (`1.1236x`, `cb 109.52M`)** | **`+0.03M`** (`+0.009%`, flat) |
| **`tokio`** | `275.05M` | `297.72M` (`1.0824x`) | **`296.12M` (`1.0766x`)** | **`-1.61M`** (`-0.54%`) |
| **`arrow`** | `139.27M` | `176.42M` (`1.2667x`) | **`175.78M` (`1.2621x`)** | **`-0.64M`** (`-0.36%`) |
| `csv` | `521.05M` | `571.36M` (`1.0966x`) | `572.22M` (`1.0982x`) | `+0.87M` (`+0.15%`) |
| `ripgrep` | `561.28M` | `594.11M` (`1.0585x`) | `594.16M` (`1.0586x`) | `+0.05M` |
| `httparse` | `100.40M` | `119.62M` (`1.1914x`) | `119.62M` (`1.1914x`) | `0.00M` |
| `blake3` | `88.59M` | `89.62M` (`1.0116x`) | `89.62M` (`1.0116x`) | `0.00M` |
| `rayon` | `68.66M` | `75.71M` (`1.1026x`) | `75.72M` (`1.1027x`) | `+0.01M` |
| `sha2` | `21.73M` | `27.16M` (`1.2496x`) | `27.16M` (`1.2496x`) | `0.00M` |
| `appbench-ext` geomean (5) | — | `ins 1.064x` (`cyc 1.052x`) | **`ins 1.064x` (`cyc 1.037x`)** | `0.000%` ins (`wall 1.056x->1.038x`) |

*(Note: `zstd` `compress_block` was re-measured because it originally motivated
`PLIRON_INLINE_LEAN_WARM_A64`; on current `main`, `WARM=0` itself is only
`+0.03M` on `zstd` and `WARM_DROP=1` leaves `compress_block` flat at
`109.50M -> 109.52M`. Held-out sightglass sources are not checked out in this
worktree, so all 5 `appbench-ext` workloads and all 10 popular crates were
checked instead. Off switch: `PLIRON_INLINE_LEAN_WARM_DROP=0`.)*
