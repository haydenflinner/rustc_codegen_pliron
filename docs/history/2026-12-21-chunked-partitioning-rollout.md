# Chunked Partitioning Rollout Verification (`2026-12-21`)

Covers the four rollout gates from coordinator `msg_286dcf61fee4` following
[`2026-12-21-chunked-partitioning-results.md`](2026-12-21-chunked-partitioning-results.md):
(1) `syn cgu-1` (and `regex_automata cgu-1`), (2) generated-code runtime effect
and `cc=80` vs `cc=0`, (3) correctness breadth (`crates.py --tier 1` +
`appbench-w11` + `dsa` + `harness/gate.py`), and (4) the `ld -r --unique`
`--gc-sections` fix found during rollout.

## 1. Backend Dylib Provenance

- **Local macOS ARM64 release dylib (`e141abab`):**
  - `/Users/wow/orca/workspaces/rustc_codegen_pliron/mem-siz/target/release/librustc_codegen_pliron.dylib`
  - SHA256: `0d7f76514da62f9fc1d4ae965b9bd053e2983d9856ab8791737a30e1990925cc`
- **`big-vps` x86-64 release dylib (pre-`--unique`, `16e92396` + `fae889dc`):**
  - `/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`
  - Built: `2026-12-21 09:57:47 UTC` (`74,552,848` bytes)
  - SHA256: `0031c1ca769ea72d422c0ef091e9da628c4b0c67a89b7504237990321aa1a0a1`
- **`big-vps` x86-64 release dylib (with `ld -r --unique`, `4bdb44f3` + `d1008192`):**
  - `/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`
  - Built: `2026-12-21 10:32:56 UTC` (`74,413,864` bytes)
  - SHA256: `a5dc9589e794a0f4481ed4d6e5e5662d9599256eb6f7ef7e663c6d49dac8a07d`

## 2. Step 1 — `syn` & `regex_automata` `cgu-1` (macOS ARM64)

Plain `rustc --crate-type rlib` defaults to `-C embed-bitcode=yes`, which sets
`bitcode_needed = true` and intentionally disables `PLIRON_CHUNK` (so LTO
bitcode consumers are never silently stripped). With `-C embed-bitcode=no`:

| crate (`cgu-1`) | variant | wall | peak RSS | `__text` (`llvm-size -A`) | chunk stats |
|---|---|---:|---:|---:|---|
| `syn` (`2.x`, `full`) | `stock` | `7.6s` | `491.1 MB` | `652,808` | — |
| `syn` (`2.x`, `full`) | `pliron-base` | `9.1s` | `489.4 MB` | `645,228` | — |
| `syn` (`2.x`, `full`) | `chunk-cc80` (natural `>=4096`) | `9.1s` | `493.9 MB` | `645,228` | did not trigger (`3,915` movable roots) |
| `syn` (`2.x`, `full`) | `chunk-f80` (`min=1`) | `7.6s` | `488.7 MB` | `640,092` (`−5.1 KB`) | `k=2`, `moved=1,931/3,915`, `copies=767`, `homes=332`, `localize=352` |
| `regex_automata` | `stock` | `8.9s` | `464.3 MB` | `396,056` | — |
| `regex_automata` | `pliron-base` | `6.2s` | `566.5 MB` | `588,584` | — |
| `regex_automata` | `chunk-cc80` (natural `>=4096`) | `7.2s` | `551.7 MB` (`−14.8 MB`) | `595,196` (`+1.1%`) | `k=3`, `moved=3,087/4,307`, `copies=783`, `homes=159`, `localize=379` |
| `regex_automata` | `chunk-cc0` (`min=4096`) | `7.8s` | `516.7 MB` | `548,680` | `k=3`, `moved=3,087/4,307`, `copies=0`, `localize=470` |

Mach-O `ld64 -r` preserves `MH_SUBSECTIONS_VIA_SYMBOLS` (`0x2000`) automatically
(`otool -h` checked on `regex_automata` base vs `chunk-cc80`).

## 3. Step 2 — Runtime Effect & `cc=80` vs `cc=0`

### 3.1 `bench/appbench-ext` (`cgu-1`, macOS ARM64, 7 interleaved rounds, `/usr/bin/time -l`)

All 5 workloads matched checksums identically. Forced `min=1` chunked all 16
crates (`__text`: `base=901,120`, `chunk80f=917,504` `+1.8%`, `chunk0f=1,130,496`
`+25.5%`).

| workload | `base` (ins) | `chunk80f` (`cc=80`) | `chunk0f` (`cc=0`) | wall (`80f` / `0f`) | cyc (`80f` / `0f`) |
|---|---:|---:|---:|---:|---:|
| `lz4_roundtrip` | `556,533,456` | `1.0334×` (`+18.6M`) | `1.3072×` (`+171.0M`) | `1.126×` / `1.242×` | `1.128×` / `1.237×` |
| `fft_f64` | `567,669,968` | **`1.0000×`** (`+21.7k`) | **`2.9427×` (`+1,102.8M`)** | `0.998×` / **`3.523×`** | `1.000×` / **`3.367×`** |
| `petgraph_alloc` | `85,689,044` | **`1.0005×`** (`+44.5k`) | `1.0285×` (`+2.4M`) | `0.998×` / `1.105×` | `0.995×` / `1.088×` |
| `bigint_modpow` | `574,627,266` | **`0.8684×`** (`−75.6M`) | `0.9199×` (`−46.0M`) | `1.031×` / `1.074×` | `1.037×` / `1.071×` |
| `chacha_arx` | `442,530,357` | **`1.0000×`** (`+13.8k`) | `1.0000×` (`+8.5k`) | `1.000×` / `1.008×` | `0.993×` / `0.998×` |

### 3.2 `appbench-w11` copy (`/tmp/appbench-chunk`, `debug=0`, `cgu-1`, x86-64, 5 interleaved rounds)

All 8/8 workloads matched checksums identically. With natural `>=4096`
threshold, only `syn` chunked (`k=3`, `moved=3,047/4,867`, `copies=1,215`,
`homes=530`, `home_copies=694`, `localize=618`). With `min=1`, all 47 crates
chunked cleanly.

Pre-`--unique` (`0031c1ca...`) vs post-`--unique` (`a5dc9589...`) wall ratios:

| workload | `chunk80` (pre / post) | `chunk80f` (pre / post) | `chunk0f` (pre / post) |
|---|---:|---:|---:|
| `syn_parse` | `1.007×` / `0.963×` | `1.001×` / `0.986×` | `1.124×` / `1.065×` |
| `serde_json` | `0.992×` / `0.978×` | `0.975×` / `1.004×` | `1.267×` / `1.241×` |
| `toml_roundtrip` | `0.994×` / `0.949×` | `1.007×` / `1.079×` | `1.285×` / `0.748×` |
| `regex_search` | `1.000×` / `1.003×` | `1.071×` / `1.008×` | `1.040×` / `1.067×` |
| `flate2_deflate` | `1.023×` / `1.015×` | `1.023×` / `1.036×` | `1.040×` / `1.043×` |
| `sha256` | `0.989×` / `0.988×` | `1.008×` / `1.009×` | `1.144×` / `1.190×` |
| `tiny_skia_2d` | `0.994×` / `1.001×` | `0.847×` / `0.852×` | `1.032×` / `1.039×` |
| `hashbrown_100k` | `1.039×` / `1.104×` | `1.034×` / `0.984×` | `1.175×` / `1.176×` |

**Decision on `cc=0` vs `cc=80`:** `cc=0` is decisively disqualified (up to
`2.94×` ins / `3.52×` wall on `fft_f64`, `+24–29%` on `serde_json` /
`toml_roundtrip`). Default `cc=80` stays.

## 4. Rollout Bug Found & Fixed — `ld -r --unique` (`d1008192`)

Before `d1008192`, ELF `ld -r` collapsed all `2,511` `.text.subsection`
sections of `libsyn.rlib` into `1` monolithic `.text` section, defeating
`-Wl,--gc-sections` and pulling `1,978` unused `syn` functions into
`appbench-w11` (`+559 KB` on `syn` alone, `+2.05 MB / +51.6%` on `chunk80f`).

Both `ld.bfd -r --unique` and `rust-lld -flavor gnu -r --unique` preserve all
`2,511` `.text.subsection`, `958` `.rodata.subsection`, and `585`
`.data.rel.ro.subsection` sections while still merging `.eh_frame` cleanly.

After passing `--unique` (via `-Wl,--unique` for `Cc::Yes` GNU/Unix flavors,
`--unique` for `Cc::No`) in `lto::partial_link_cmd(sess, true)` (leaving
`lto::fat` unchanged at `false`), plus an ELF `t_chunk` assertion checking
`>1` `.text.subsection` sections in `uw1.o`:

| target | `base` `.text` | pre-`--unique` | post-`--unique` | delta vs `base` | RSS / tests |
|---|---:|---:|---:|---:|---|
| `appbench-w11` `chunk80` (`syn` `k=3`) | `3,940,322` | `4,524,930` | **`4,018,238`** (`−506.7 KB`) | `+2.0%` | 8/8 checksums |
| `appbench-w11` `chunk80f` (47 crates) | `3,940,322` | `6,012,901` | **`4,133,218`** (`−1.88 MB`) | `+4.9%` | 8/8 checksums |
| `appbench-w11` `chunk0f` (47 crates) | `3,940,322` | `5,810,001` | **`4,140,074`** (`−1.67 MB`) | `+5.1%` | 8/8 checksums |
| `literate-eval-gen` (`tight`, `cc=80`) | `80,436,032` | `83,011,677` | **`80,942,708`** (`−2.07 MB`) | **`+0.63%`** | **`2,106.3 MB` (`0.972×` stock)**, `117.1s` warm |
| `literate-seal` (`tight`, `cc=80`) | `4,388,139` | `4,577,895` | **`4,488,067`** (`−89.8 KB`) | **`+2.28%`** | **`613.7 MB`**, `81/81` |
| `literate-mls` (`tight`, `cc=80`) | `3,649,688` | `3,851,284` | **`3,727,196`** (`−124.1 KB`) | **`+2.12%`** | `612.6 MB` (cold deps), `5/5` |

## 5. Step 3 — Correctness Breadth

- **`harness/crates.py --tier 1 --deps stock`** with
  `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 PLIRON_CHUNK=1 PLIRON_CHUNK_MIN_ITEMS=1`
  (forced chunking across every crate, macOS ARM64 release dylib `0d7f7651...`):
  **`24/24` crates, `0` pliron-only problems** (`ryu` 50/0, `itoa` 13/0,
  `lexical-core` 35/0, `memchr` 136/0, `aho-corasick` 252/0, `regex-syntax`
  195/0, `regex-automata` 723/0, `regex` 319/0, `hashbrown` 388/0, `indexmap`
  224/0, `smallvec` 77/0, `bytes` 1303/0, `num-traits` 245/0, `num-bigint`
  202/0, `libm` 115/1 matching stock, `sha2` 16/0, `blake3` 50/0, `crc32fast`
  17/0, `miniz_oxide` 31/0, `png` 77/14 matching stock,
  `unicode-normalization` 14/0, `lz4_flex` 29/0, `rustfft` 143/0, `serde_json`
  241/0).
- **ELF `test.sh --only=chunk,lto`**: passed on `big-vps` (`a5dc9589...`).
- **`dsa` unit tests**: `literate-seal` `81/81`, `literate-mls` `5/5`.
- **`harness/gate.py` (`d1008192`)**: **`160/160` passed** (`862.3s`).
- **Pre-flip x64 `std` corpus replay (`d13b2f6b`, `/root/pliron-fuzz/target/corpus/std`, `PLIRON_VERIFY=full --check`)**: `5,428` fns in `32.10s` — `4,798 ok, 630 inconclusive, 0 bad, 0 panic` (`rebase-verify` 310 fns: `265 ok, 45 inconclusive`).
- **Pre-flip `ctime-v3` `cgu-1` CMP/RSS (`-C embed-bitcode=no`, macOS ARM64, med/3)**:
  - `regex-automata` (`4,395` roots, only `ctime-v3` crate above `4,096`): `5.2s / 590 MB` (`chunk0`) → **`4.4s / 533 MB` (`chunk1`, `−15.4%` wall, `−9.7%` RSS; faster than `stock` `5.2s / 477 MB`)**.
  - All smaller crates (`syn` `3,780r`, `regex-syntax` `1,860r`, `aho-corasick` `1,249r`, `num-bigint` `634r`, `miniz-oxide` `374r`, `gimli` `239r`, `futures-util` `125r`, `unicode-norm` `78r`): below threshold, zero delta.
  - Note: `finish_module_chunk` runs chunks sequentially (each chunk parallelizes its functions inside `cgupool`) to cap live IR at `1/K`.
- **Default-on flip landed (`f083a857` on `origin/main`)**: `harness/gate.py` passed **`160/160` (`834.2s` on `c3f59c8a`)**.
- **Definitive post-flip `dsa` trio (`big-vps`, no `PLIRON_CHUNK` env var, dylib `e2e0d88cea501bef1dbb139a32b43b77a6864c5a2761d6a001e9ae12f29cac09`, `2026-12-21 11:01:20 UTC`, `74,375,696` B, key `b054a45e5e050274`)**:

| crate (`cgu-1`) | `stock` (`d0=1`) | `base` (`d0=1` / `d0=0`) | final (`d0=1` warm) | final (`d0=0` warm) | warm wall (`d0=1` / `d0=0`) | `.text` vs `base` | tests |
|---|---:|---:|---:|---:|---:|---:|---|
| `literate-eval-gen` | `2,166.7 MB` | `3,901.2 MB` / — | **`2,107.1 MB`** (`0.972×` stock, `−46.0%`) | **`2,215.8 MB`** | `120.3s` / `108.5s` | `80,942,412` (`+0.63%`) | `rc=0` |
| `literate-seal` | `435.4 MB` | `967.8 MB` / `1,105.8 MB` | **`608.3 MB`** (`1.397×` stock, `−37.1%`) | **`696.3 MB`** (`−37.0%`) | `24.1s` / `20.9s` | `4,488,067` (`+2.28%`) | `81/81` |
| `literate-mls` | `362.3 MB` | `778.2 MB` / `849.6 MB` | **`505.4 MB`** (`1.395×` stock, `−35.1%`) | **`563.4 MB`** (`−33.7%`) | `18.7s` / `17.0s` | `3,727,996` (`+2.15%`) | `5/5` |

  *(Auto-chunking triggered cleanly with no env var: `literate-seal` `k=5`, `literate-mls` `k=5`, `literate-page` `k=3`, `literate-eval-gen` `k=16`.)*
- **Post-flip `crates.py --only-tier 2 --deps stock` (`f083a857`, default-on `PLIRON_CHUNK`, `cgu-1`, macOS ARM64)**:
  **`10/10` crates, `0` pliron-only problems** (`crossbeam-utils` 221/0,
  `crossbeam-epoch` 93/0, `crossbeam-deque` 72/0, `crossbeam-queue` 42/0,
  `crossbeam-channel` 463/0, `parking_lot` 116/0, `rayon-core` 137/0,
  `rayon` 578/0, `tokio` 2310/0, `toml` 17/0). Combined with tier-1 (`24/24`
  forced `min=1`), **`34/34` crates passed with `0` pliron-only failures**.

## 6. Final Tuning Chapter — `K`-Sweep & `.text` Decomposition (`msg_9f71f250dcbc`)

Measured on `big-vps` using the final `f083a857` release dylib
(`e2e0d88cea501bef1dbb139a32b43b77a6864c5a2761d6a001e9ae12f29cac09`, key
`b054a45e5e050274`, `d0=1`, warm deps):

### 6.1 The `1.39×` residual on `seal`/`mls` is tunable (`K` too small), not inherent

| crate | `K` | RSS (`d0=1`) | vs stock | wall | `.text` (B) | peak ops | `copies` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `literate-seal` (`stock` `435.4 MB`) | `base` | `877.2 MB` | `2.015×` | `30.8s` | `4,374,147` | — | `0` |
| `literate-seal` | `2` | `830.3 MB` | `1.907×` | `28.6s` | `4,447,395` | `234,550` | `1,000` |
| `literate-seal` | `4` | `655.8 MB` | `1.506×` | `28.6s` | `4,465,767` | `127,270` | `1,402` |
| `literate-seal` | `5` (default) | `609.5 MB` | `1.400×` | `24.5s` | `4,488,067` | `103,825` | `1,404` |
| `literate-seal` | `8` | `551.9 MB` | `1.268×` | `26.6s` | `4,462,583` | `66,910` | `2,139` |
| `literate-seal` | `12` | `533.2 MB` | `1.225×` | `27.6s` | `4,476,047` | `49,819` | `2,263` |
| `literate-seal` | `16` | `502.9 MB` | `1.155×` | `26.2s` | `4,475,523` | `36,857` | `2,925` |
| `literate-seal` | `24` | **`483.6 MB`** | **`1.111×`** | **`24.1s`** | **`4,447,707`** | `28,785` | `3,207` |
| `literate-mls` (`stock` `362.3 MB`) | `base` | `703.8 MB` | `1.943×` | `34.4s` | `3,631,300` | — | `0` |
| `literate-mls` | `2` | `699.6 MB` | `1.931×` | `23.7s` | `3,670,376` | `292,007` | `1,147` |
| `literate-mls` | `4` | `534.6 MB` | `1.476×` | `29.8s` | `3,659,892` | `169,906` | `1,930` |
| `literate-mls` | `5` (default) | `502.7 MB` | `1.388×` | `34.9s` | `3,727,196` | `143,876` | `2,406` |
| `literate-mls` | `8` | `477.7 MB` | `1.319×` | `40.8s` | `3,757,476` | `97,857` | `3,098` |
| `literate-mls` | `12` | `439.8 MB` | `1.214×` | `42.3s` | `3,847,720` | `71,849` | `3,888` |
| `literate-mls` | `16` | `432.3 MB` | `1.193×` | `41.9s` | `3,763,996` | `55,616` | `3,999` |
| `literate-mls` | `24` | **`400.7 MB`** | **`1.106×`** | `41.0s` | `3,807,720` | `48,634` | `5,010` |
| `literate-eval-gen` (`stock` `2,166.7 MB`) | `16` (default) | `2,107.1 MB` | `0.972×` | `120.3s` | `80,942,412` | `299,433` | `16,044` |
| `literate-eval-gen` | `24` | **`2,011.4 MB`** | **`0.928×`** | `181.1s` | **`80,894,768`** | `200,656` | `18,302` |
| `literate-eval-gen` | `32` | **`1,977.1 MB`** | **`0.912×`** | `145.1s` | `81,012,312` | `146,672` | `19,423` |

*(Note: `eval-gen` `k=16` `d0=1` cold run in the sweep reported `2,374.4 MB`,
the same workspace-dep peak seen earlier; `2,107.1 MB` is the warm `final-w`
measurement from the same binary.)*

RSS scales cleanly with `1/K` toward each crate's fixed baseline; raising
`nitems.div_ceil(2048)` to `div_ceil(1024)` (with `max_k = 24` or `32`) is a
clean follow-up that would bring `seal` and `mls` from `~1.40×` to
`1.11–1.22×` stock and `eval-gen` to `0.912×` stock.

### 6.2 `.text` cost decomposition (`llvm-nm --defined-only -S`, `base` vs `k=5` `cc=80`)

| bucket | `literate-seal` (`+113,920 B` / `+2.60%`) | `literate-mls` (`+95,896 B` / `+2.64%`) |
|---|---:|---:|
| Duplicate copies (surviving `cut_copies`) | `+10,642 B` (`61` syms, `9.3%`) | `+47,775 B` (`262` syms, `49.8%`) |
| Extra unique symbols | `+107,476 B` (`141` syms) | `+159,561 B` (`208` syms) |
| Removed unique symbols | `−68,015 B` (`59` syms) | `−130,272 B` (`87` syms) |
| Net unique churn | `+39,461 B` (`34.6%`) | `+29,289 B` (`30.5%`) |
| Shared symbols resized | `+27,003 B` (`385` syms, `23.7%`) | `−33,302 B` (`723` syms, `−34.7%`) |
| Alignment / padding / merge residual | `+36,814 B` (`32.3%`) | `+52,134 B` (`54.4%`) |

*(Control `k=5 cc=0`: `seal` symbol bytes `−139,203 B`, `dup_copies` `7` syms /
`+1,332 B`; `mls` symbol bytes `−96,187 B`, `dup_copies` `3` syms / `+658 B`.)*

## 7. Noon Retune — `div_ceil(1024), max_k=24` (`ae6f1aef`, `msg_8d2a35caaedb`)

### 7.1 Interleaved wall / CPU / RSS resolution (`task-11288` & `task-11289`)

The earlier `eval-gen` `K=24` `181.1s` spike was host contention. In 3
interleaved rounds on `big-vps` (`load1=2.1–3.2` during `eval-gen` `r1/r2`),
higher `K` was flat-to-faster on both wall and CPU (`utime+stime`) while
cutting RSS substantially:

- **`literate-eval-gen`**: `K=16` `116.03s / 179.32s cpu / 2,105.4 MB` →
  `K=24` **`116.93s (1.008×) / 173.69s cpu (0.969×) / 2,008.6 MB`** →
  `K=32` `116.27s (1.002×) / 175.03s cpu (0.976×) / 1,974.1 MB`.
- **`literate-seal`**: `K=5` `33.98s / 41.10s cpu / 609.4 MB` →
  `K=9` `32.54s / 41.21s cpu / 556.7 MB` →
  `K=16` `29.05s / 36.50s cpu / 504.4 MB` →
  `K=24` **`24.12s (0.710×) / 32.62s cpu (0.794×) / 477.2 MB` (`1.096×` stock)**.
- **`literate-mls`**: `K=5` `23.46s / 30.71s cpu / 500.7 MB` →
  `K=10` `20.82s / 31.40s cpu / 452.5 MB` →
  `K=16` `20.79s / 30.22s cpu / 423.6 MB` →
  `K=24` **`21.32s (0.909×) / 29.89s cpu (0.973×) / 398.4 MB` (`1.100×` stock)**.
- **`regex-automata` (`cgu-1`, macOS ARM64, `stock` `5.2s / 477 MB`)**:
  `K=3` `4.87s / 532.2 MB` → `K=5` **`4.17s / 496.3 MB`** →
  `K=8` **`4.12s / 457.6 MB`** (below `stock` on both wall and RSS).

### 7.2 Landed config & final definitive `dsa` trio (`ae6f1aef`)

Retuned `src/lib.rs` to `nitems.div_ceil(1024).clamp(2, max_k)` with
`max_k = 24`; `harness/gate.py` passed **`160/160` (`831.6s` on `584c62d9`)**
and pushed as `ae6f1aef`.

Measured with NO `PLIRON_CHUNK` env var (`big-vps`, release dylib
`7c6f950bdd5e58584372bbaa36ceb4c835e1bb35dace73fdaa816a7af5b867f8`,
`2026-12-21 12:47:19 UTC`, `74,391,544` B, key `a0baa5be431bd99e`;
`literate-page` auto-chunked `k=6`):

| crate (`cgu-1`) | auto `K` | `stock` (`d0=1`) | `base` (`d0=1` / `d0=0`) | final (`d0=1` warm) | final (`d0=0` warm) | warm wall (`d0=1` / `d0=0`) | `.text` vs `base` | tests |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `literate-eval-gen` | `24` | `2,166.7 MB` | `3,901.2 MB` / — | **`2,015.2 MB`** (`0.930×`, `−48.3%`) | **`2,126.7 MB`** | `114.3s` / `105.1s` | `80,904,392` (`+0.58%`) | `rc=0` |
| `literate-seal` | `9` | `435.4 MB` | `967.8 MB` / `1,105.8 MB` | **`557.5 MB`** (`1.280×`, `−42.4%`) | **`646.0 MB`** (`−41.6%`) | `21.8s` / `19.5s` | `4,476,279` (`+2.01%`) | `81/81` |
| `literate-mls` | `10` | `362.3 MB` | `778.2 MB` / `849.6 MB` | **`455.0 MB`** (`1.256×`, `−41.5%`) | **`519.5 MB`** (`−38.9%`) | `19.2s` / `17.8s` | `3,767,672` (`+3.23%`) | `5/5` |

*(Optional future note: lowering `div_ceil(1024)` to `div_ceil(512)` with
`max_k=24` would move `seal` and `mls` from `1.26–1.28×` down to `1.10×`
stock with equal or lower wall time.)*
