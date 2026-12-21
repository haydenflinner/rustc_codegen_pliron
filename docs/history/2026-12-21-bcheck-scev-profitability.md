# 2026-12-21 — `PLIRON_BCHECK_SCEV` Profitability Attribution & `PLIRON_BCHECK_COLDEXIT`

Follow-up to `docs/history/2026-12-20-bcheck-scev.md`. Measured on `big-vps`
`x86-64` against `/root/appbench-w11` (release dylib
`/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`,
`sha256=ed2269d0b8cc8c12a31cfce3d476d7091ff80cdbd2bb38c7e491ed1dcb79820c` at
`1bf526be`).

## 1. Per-Loop `SCEV_PROF` Findings

Instrumenting `bcheck.rs` to print metrics for every loop matched by
`scev_counted` under `PLIRON_BCHECK_SCEV=1` surfaced **11** distinct loops:

| Function | `hdr` | `blks` | `binst` | `fninst` | `params` | `live` | `calls` | `chk/cold` | `bound_k` / `iv0k` |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `HuffmanOxide::start_dynamic_block` | `b657` | 3 | 11 | 1038 | 3 | 3 | 0 | **`1/0`** | `None` / `None` |
| `HuffmanOxide::start_dynamic_block` | `b665` | 3 | 11 | 1059 | 4 | 2 | 0 | **`1/0`** | `None` / `None` |
| `HuffmanOxide::start_dynamic_block` | `b673` | 3 | 11 | 1115 | 4 | 2 | 0 | **`1/0`** | `None` / `None` |
| `compress_block` (copy 1) | `b13` | 3 | 11 | 439 | 4 | 2 | 0 | **`1/0`** | `None` / `None` |
| `compress_block` (copy 2) | `b674` | 3 | 11 | 1129 | 3 | 3 | 0 | **`1/0`** | `None` / `None` |
| `compress_block` (copy 2) | `b682` | 3 | 11 | 1150 | 4 | 2 | 0 | **`1/0`** | `None` / `None` |
| `compress_block` (copy 2) | `b690` | 3 | 11 | 1206 | 4 | 2 | 0 | **`1/0`** | `None` / `None` |
| `compress_lz_codes` | `b76` | 3 | 11 | 391 | 4 | 2 | 0 | **`1/0`** | `None` / `None` |
| `compress_lz_codes` | `b90` | 3 | 11 | 367 | 4 | 2 | 0 | **`1/0`** | `None` / `None` |
| `png::decode_iso_8859_1` | `b45` | 9 | 35 | 99 | 2 | 3 | 0 | `1/1` | `None` / `Some(0)` |
| `ByteClassRepresentatives::next` | `b33` | 6 | 14 | 187 | 2 | 3 | 0 | **`1/0`** | `None` / `None` |

**Key discovery**:
1. Every single `miniz_oxide` loop (`9/9`) had **`chk=1/0`** (`total_checks == 0`,
   no cold panic/trap bounds check!) inside large functions (`fninst=367..1206`).
2. **`tiny_skia::pipeline::lowp::{store_tail,store_u8_tail,source_over_rgba_tail}`
   never appeared in `SCEV_PROF` at all** — the `tiny_skia_2d` win came from
   the 3-line `bound_test` cold-exit skip (`bcheck.rs:1742`), NOT `scev_counted`.

## 2. 5-Way `appbench-w11` Ablation (`big-vps` x86-64, median of 3 `instructions:u`)

| Variant | `.text` | `sha256` | `flate2_deflate` | `tiny_skia_2d` |
|---|---:|---|---:|---:|
| `base` (`BCHECK_SCEV=0`) | `4,690,990 B` | `a683b53023d7` | `1,340,418,206` (`+0`) | `294,690,161` (`+0`) |
| **`coldexit`** (`bcheck.rs:1742` only) | **`4,691,214 B`** (`+224 B`) | `591a89f8ce51` | **`1,340,418,252` (`+46`, flat)** | **`292,444,496` (`−2,245,665`, `−0.762%`)** |
| `scev_cold` (`total_checks > 0`) | `4,691,214 B` (`+224 B`) | `591a89f8ce51` | `1,340,418,768` (`+562`, flat) | `292,444,545` (`−2,245,616`, `−0.762%`) |
| `scev_fn250` (`fninst <= 250`) | `4,691,214 B` (`+224 B`) | `a57899a54d38` | `1,340,418,687` (`+481`, flat) | `292,433,758` (`−2,256,403`, `−0.766%`) |
| `scev_all` (`BCHECK_SCEV=1`) | `4,692,446 B` (`+1,456 B`) | `cf3d09ef22e3` | **`1,345,071,290` (`+4,653,084`, `+0.347%`)** | `292,444,454` (`−2,245,707`, `−0.762%`) |

`scev_cold` is **byte-identical** to `coldexit` (`591a89f8ce51`). Thus:
- **100% of `tiny_skia_2d`'s `−2.25M` (`−0.762%`) win** comes from
  `bound_test` skipping cold panic/trap exits (`PLIRON_BCHECK_COLDEXIT`).
- **100% of `flate2_deflate`'s `+4.65M` (`+0.347%`) regression** comes from
  `scev_counted` versioning `chk=1/0` loops in `miniz_oxide`.

## 3. Changes

- Split `bound_test`'s cold-exit skip out behind default-off
  **`PLIRON_BCHECK_COLDEXIT=1`** (`pliron-clif-opt/src/bcheck.rs`).
- Added the `total_checks == 0` profitability guard to `PLIRON_BCHECK_SCEV=1`
  (override: `PLIRON_BCHECK_SCEV_NONCOLD=1`).
- Next: verify `PLIRON_BCHECK_COLDEXIT=1` on `big-vps` 5,428-fn `std` corpus
  + full 8/8 `appbench-w11`, then flip default-on.
