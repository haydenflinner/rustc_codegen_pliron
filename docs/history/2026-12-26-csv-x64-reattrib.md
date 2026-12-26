# `csv` x86-64 Re-attribution & `PLIRON_CMPPARAM_RECONST` (`2026-12-26`)

Measured on `big-vps` (`valgrind-3.27.1` callgrind with `--dump-instr=yes --compress-pos=no --compress-strings=no`, exact 1-iter deltas, all checksums exact) at `ee3396f8` (includes `c3a1b5f6` `LOADFWD3`/`LOADFWD_TERMCALL`/`SHRINKWRAP_RETCALL`/`TAILARGCOPY=2`).

## 1. Headline Baselines (`ee3396f8`)
- **LLVM `popular-csv`:** `483,476,152 Ir`, `.text 422,815 B`.
- **Pliron `popular-csv` (`d3283609`, pre-`c3a1b5f6`):** `500,752,888 Ir` (`1.0357x`, `+17.28M`, `.text 444,864 B`).
- **Pliron `popular-csv` (`ee3396f8`, post-`c3a1b5f6`):** `501,632,501 Ir` (`1.0375x`, `+18.16M`, `.text 444,816 B`).

### Bisect of `+879,613` Regression (`d3283609 -> ee3396f8`)
| Flag | Exact Ir | vs `ee3396f8` |
|---|---:|---:|
| **`PLIRON_LOADFWD3=0`** | **`500,752,888`** | **`-879,613`** (`visit_map +402k`, `writer::delimiter +410k`, `write_record +67k`) |
| `PLIRON_SHRINKWRAP_RETCALL=0` | `501,632,493` | `-8` |
| `PLIRON_TAILARGCOPY=1` | `501,632,493` | `-8` |
| `PLIRON_LOADFWD_TERMCALL=0` | `501,632,501` | `0` |

`LOADFWD3` (post-`egraph2` load forwarding) hoisted `load.i64 [v0+256]` into `block0` of `Writer::delimiter` (breaking `store_x64_add_mem` `inc [rdi+0x100]`) and increased register pressure in `visit_map`. Flagged for `neon-burn` / coordinator (did not edit `loadfwd.rs`).

## 2. True `csv` x86-64 Attribution (Per-Caller `__memcpy_avx_unaligned_erms` Included)

Per-caller `memcpy` totals (1 iter + startup):
- **LLVM:** `1,981,474` calls / `31,385,910 Ir` (`write_str 20.37M`, `Writer::field 3.14M / 217,950 calls`, `deserialize_string 2.88M / 200,973 calls`, `main 1.84M`, `read_byte_record 1.22M`).
- **Pliron:** `1,503,832` calls / `24,506,882 Ir` (`write_str 20.37M`, `read_byte_record 1.22M`, `corpus 0.98M`, `Writer::field 0`, `deserialize_string 0`).

| Function Group (`self` + its own `memcpy` calls) | LLVM | Pliron (`ee3396f8`) | **True Delta** | Owner / Status |
|---|---:|---:|---:|---|
| **`<csv_core::writer::Writer>::field`** | `20.71M + 3.14M = 23.84M` | `21.47M` | **`-2.37M`** | **Beats LLVM** |
| **`deserialize_string<StringVisitor>`** | `13.06M + 2.88M = 15.94M` | `15.90M` | **`-0.04M`** | **Ties LLVM** |
| **`Row::visit_map` vs `deserialize_struct` + all 3 `PhantomData` + `deserialize_string_record` + `drop_glue<Row>`** | `55.35M` (`28.61+7.85+7.83+6.57+4.49`) | `64.20M` (`59.25+3.48+1.47`) | **`+8.85M`** | Ours — see breakdown below |
| **`<csv_core::reader::Reader>::read_record`** | `207.79M` | `213.73M` | **`+5.93M`** (`+13.22M Dr`) | `loadfwd.rs` (`neon-burn`) |
| **`writer::write_record` + `delimiter` + `terminator` + `quote`** | `16.68M` (`13.41+1.80+1.47`) | `20.39M` (`14.01+2.37+2.24+1.77`) | **`+3.71M`** | Ours (`CMPPARAM_RECONST` wins `-284.5k` in `delimiter`) |
| **`read_byte_record` + `ByteRecord::validate`/`csv::reader::read_record`** | `48.41M` (`25.63+22.78`) | `51.19M` (`25.86+25.33`) | **`+2.78M`** | Inline boundary + `+0.88M Dw` |
| `popular_csv::main` + `corpus` | `26.65M` (`24.81+1.84`) | `23.96M` (`11.59+11.39+0.98`) | `-2.69M` | LLVM inlined `corpus` into `main` |

### `visit_map` (`59.25M` vs `deserialize_struct 28.61M + all 3 PhantomData 22.25M = 50.85M`, `+8.40M`)
- `[rsp]` spills: `7.90M` vs `5.09M` (**`+2.81M`**) — one `8,012 B` function (`sub rsp, 0x148`) vs LLVM's split `deserialize_struct` + out-of-line `PhantomData`s.
- `lea`: `5.97M` vs `2.04M` (**`+3.93M`**, offset by `inc -1.33M`):
  - `end - K == start` length checks (`lea [rsi-2/4/3]; cmp rdi; je`: `1.07M` vs single `sub rsi, rdi; cmp K`),
  - `mul10` (`lea [r+r*4]; lea [r+r*2]`: `0.65M`),
  - jump table dispatch (`lea [rip+0x79c]; movsxd; add; jmp`: `0.47M` × 3).
- Prologue zero-init (`23c2f..23c7d`, `66,991` calls): 13× `xor reg, reg` + `pxor xmm0` (`+603k`) + `movdqu` (`+670k`).

### `Writer::delimiter` (`+569k`) & `Writer::terminator` (`+770k`)
- Both lifted `rem == written` (`icmp eq v2, 0` / `icmp eq v2, 1`) and `rem < written + 2` onto `i8` block params (`v181`, `v366`, `v367`), emitting `sete`/`setb` in predecessors and forcing `push rbx; push r14; sub rsp, 8` in `terminator`.
- **`PLIRON_CMPPARAM_RECONST`** catches `Writer::delimiter` (`-284,544 Ir`, `-16 B`) cleanly.
- `Writer::terminator`'s `block12` merges `block11` (`v229=0` on `block0`, `v229=2` on `block9`) with `block16` (`v115=v229+1=1` along the `v251&1==1` branch from `block0`), so `reconst_cmp_params` rightly refuses `block12` (the `block9 -> block11 -> block12` path passes `v229=2` with `v431 = v212 < 2`, not `v212 < 4`).

## 3. Landed: `PLIRON_CMPPARAM_RECONST` (opt-in, then default-on, `=0` off)

Added `edgeknown::reconst_cmp_params` (`pliron-clif-opt/src/edgeknown.rs`, wired after `loadfwd3` in `pipeline.rs`, `tests/cmpparam_reconst.rs` 2/2 passing including mismatched-offset soundness guard).

### 9-Crate `x86-64` Sweep (`ee3396f8`, all checksums exact)

| Crate | `def` (`ee3396f8`) | `PLIRON_CMPPARAM_RECONST=1` | Delta | `.text` |
|---|---:|---:|---:|---:|
| **`csv`** | `501,632,493` | **`501,347,949`** | **`-284,544 (-0.06%)`** | **`-16 B`** |
| `ripgrep` | `627,651,550` | `627,651,442` | `-108` | `0 B` |
| `tokio` | `286,253,513` | `286,253,503` | `-10` | `0 B` |
| `httparse` | `126,620,012` | `126,620,012` | `0` | `0 B` |
| `image` | `446,421,719` | `446,421,719` | `0` | `0 B` |
| `rayon` | `76,759,369` | `76,759,353` | `-16` | `0 B` |
| `blake3` | `30,237,482` | `30,237,483` | `+1` | `0 B` |
| `zstd` | `344,940,892` | `344,940,892` | `0` | `0 B` |
| `sha2` | `102,733,163` | `102,733,163` | `0` | `0 B` |
| **Total (9 crates)** | — | — | **`-284,677 Ir`** | **`-16 B`** |

Combined with `PLIRON_LOADFWD3=0` on `csv`: **`500,602,334` (`-1,030,159`, `1.0354x` vs LLVM `483.48M`, `.text +16 B`)**.
Note: `image` dropped `-16.74M` (`463.16M -> 446.42M`) and `ripgrep` dropped `-625k` (`628.28M -> 627.65M`) at `ee3396f8` (while `zstd` rose `342.72M -> 344.94M`).
