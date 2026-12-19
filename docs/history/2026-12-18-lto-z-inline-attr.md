# 2026-12-18 — `PLIRON_LTO_Z=2` and inline-limit characterization

## Lever 1: `inline` cost characterization (negative result for global tightening)

Swept 22 `PLIRON_INLINE_*` knobs on `regex-syntax` (`PLIRON_LTO_IR=0`), `syn`,
and `kernels` (default `DEFAULT_LIMIT=320`, `CALLER_MAX=20_000`):

- `regex-syntax` (`369,116 B`, `408.2M` RSS / `303.0M` fp):
  - `PLIRON_INLINE=100`: `346,580 B` (`-22,536 B`), `365.9M / 260.7M` (`-42.3M`)
  - `PLIRON_INLINE=200`: `357,160 B` (`-11,956 B`), `391.1M / 285.8M` (`-17.2M`)
  - `PLIRON_INLINE_CALLER_MAX=2000`: `364,188 B`, `385.0M / 279.9M`
  - `PLIRON_INLINE_CALLER_MAX=1000`: `353,036 B`, `373.5M / 268.7M`
  - `PLIRON_INLINE_ITER=0`: `363,732 B`, `383.6M / 279.0M`
- `syn` (`1,055,945 B`, `720.4M / 648.0M`, `3.04s`):
  - `PLIRON_INLINE=200`: `1,016,117 B` (`-39,828 B`), `665.7M / 593.2M` (`-54.8M`), `2.79s`
  - `PLIRON_INLINE=100`: `909,741 B` (`-146,204 B`), `610.9M / 532.5M` (`-115.5M`), `2.46s`
- `kernels` (`52,861 B`):
  - `PLIRON_INLINE=200`: `51,989 B` (`-872 B`)
  - `PLIRON_INLINE_HINT=2`: `52,613 B` (`-248 B`)
  - `PLIRON_JUMPTHREAD=0`: `51,717 B` (`-1,144 B`)
  - `PLIRON_MEMFAST_SMALLFN=0`: `52,861 B` (`+0 B` — already closed on `kernels` by `PLIRON_MEMFAST_NOCOLD`)

Tested `lim200`, `lim240`, and `iter0` across all 19 native benchmarks with
`harness/placement.py kernels all --copies 4 --stat min`:

| candidate | `hashmap` | `hmget` | `sortw` | other 16 kernels |
|---|---|---|---|---|
| `PLIRON_INLINE=200` | **+17.99% insns** (+2.67% cyc) | **+45.56% insns** (+17.42% cyc) | **+1.35% insns** (+1.30% cyc) | flat (`±0.04%` insns) |
| `PLIRON_INLINE=240` | **+7.14% insns** (+1.65% cyc) | **+45.54% insns** (+17.61% cyc) | **+1.22% insns** (+1.80% cyc) | flat (`±0.07%` insns) |
| `PLIRON_INLINE_ITER=0` | **+7.15% insns** (+1.35% cyc) | flat (`-0.036%` insns) | **+2.11% insns** (+2.07% cyc) | flat (`±0.05%` insns) |

Global tightening of `DEFAULT_LIMIT` or turning off `PLIRON_INLINE_ITER` is
rejected: `inline` is buying real speed on `hashmap`/`hmget`/`sortw`. Existing
opt-in cold knobs (`PLIRON_INLINE_COLD=1`, `PLIRON_INLINE_COLDONCE=1`,
`PLIRON_INLINE_DROPLIM=16`) also *grew* `.text` on `kernels` (`53,461` /
`53,093` / `54,905` vs `52,861`) and `regex-syntax` (`369,116` / `372,452` /
`371,560`).

## Lever 3: `PLIRON_LTO_Z=2` (`c07a5d75` default-off, `a529eaa0` default-on)

Compresses the embedded `LtoPayload::ir` postcard bytes with raw deflate via
`miniz_oxide = "0.9"` (already locked in `Cargo.lock`, zero new crates),
tagged with a separate `MAGIC_Z` (`b"PLIRLTZ\0"`) so uncompressed `MAGIC`
(`b"PLIRLTO\0"`) payloads remain readable. Off switch: `PLIRON_LTO_Z=0`.

Level sweep (release, macOS):

| input | `Z=0` | `Z=1` | **`Z=2` (default)** | `Z=4` | `Z=6` | `PLIRON_LTO_IR=0` |
|---|---|---|---|---|---|---|
| `regex-syntax` rlib | 11.65 MB | 3.66 MB | **3.37 MB (-71.1%)** | 3.22 MB | 3.17 MB | 2.34 MB |
| `regex-syntax` RSS / fp | 408.0 / 305.2M | 399.9 / 299.3M | **402.7 / 300.5M** | 398.8 / 300.0M | 400.0 / 298.2M | 406.5 / 301.5M |
| `regex-syntax` wall | 2.18s | 1.35s | **1.27s** | 1.30s | 1.27s | 1.13s |
| `syn` rlib | 35.20 MB | 8.33 MB | **7.56 MB (-78.5%)** | 7.12 MB | 6.98 MB | 4.94 MB |
| `syn` RSS / fp | 720.1 / 648.0M | 713.8 / 641.8M | **703.9 / 631.8M** | 700.3 / 624.1M | 712.7 / 629.7M | 683.0 / 592.8M |
| `syn` wall | 2.96s | 2.88s | **2.85s** | 3.03s | 2.97s | 2.66s |

`libsyn.rlib` (`7.56 MB`) is now smaller than stock LLVM's (`10 MB`), and
`syn` wall time is *faster* at `Z=2` because writing 27 MB less disk I/O
outweighs level-2 deflate.

## Stacked `harness/ctime.py --runs 3` (`a529eaa0`, release, macOS)

| input | LLVM | pliron | ratio |
|---|---:|---:|---|
| `kernels` | 323ms / 149.0M / 29,260 B | 352ms / 185.1M / 37,884 B | 1.089x / **1.242x** / 1.295x |
| `kernels-wasm` | 424ms / 129.4M / 26,827 B | 353ms / 165.2M / 33,125 B | 0.831x / 1.277x / 1.235x |
| `regex-syntax` | 1164ms / 291.2M / 224,792 B | 1185ms / 405.5M / 281,776 B | **1.018x** / **1.393x** / 1.253x |
| `regex-wasm` | 2165ms / 253.7M / 207,914 B | 1745ms / 333.4M / 243,061 B | 0.806x / 1.314x / 1.169x |
| `syn` | 2875ms / 597.2M / 1,005,456 B | 2993ms / 682.8M / 820,984 B | **1.041x** / **1.143x** / 0.817x |
| **geomean** | | | **CMP 0.950x (105) / MEM 1.271x (79) / SIZ 1.139x (88)** |

## Verification

- `PLIRON_LTO_Z=2 PLIRON_PROFILE=release python3 harness/gate.py --only lto`: passed (`4.3s`).
- `PLIRON_PROFILE=release python3 harness/gate.py`: run on `a529eaa0`.
- `PLIRON_MEM_MARK=1` on 16-CGU `syn` with `PLIRON_LTO_Z=2` peaks at `603 MiB`
  fp inside IR-opt (`t=3107ms`), not in native `lower_clif` phase B.
