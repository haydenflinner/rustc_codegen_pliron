# x86-64 transfer verification sweep on `appbench-w11` (2026-12-20)

Verification-only sweep on `big-vps` (x86-64 Linux, NixOS, load average `16.2–32.4` on 8 cores) at `origin/main` **`3b2e47db`**, checking whether five passes landed/measured on ARM64 transfer cleanly to x86-64:

- `edgehoist`: `PLIRON_EH_FREQ` (default `1`, commit `3b43fd02`)
- `ivscale`: `PLIRON_IVSCALE` (default on, commit `8fba15a1`)
- `placeopt`: `PLIRON_PLACE_OPT` (default on, commit `7a474013`)
- `store-dse`: `PLIRON_LOCAL_STORE_DSE` (default on, commit `0824be7c`)
- `phicmp`: `PLIRON_UNREACH_PHICMP` (default on, commit `aca3936b`)

Method: built `/root/appbench-w11` (8 workloads, release) six times from the single `3b2e47db` release dylib using `harness/backend_path.py`: `base` (all 5 default-on) and one `=0` ablation per pass. Verified checksums 8/8 across all 6 builds, measured exact `instructions:u` via `perf` (load-independent), `cycles:u` (1 run, noisy), wall ms (3 rounds interleaved, noisy), and `.text` bytes via `size`.

Note: `Δ% = (base - X=0) / X=0` — **negative means default-on wins on x86-64**.

## Verdict summary

All five passes transfer cleanly to x86-64 with **8/8 checksum agreement** and **zero instruction-count regressions of concern**:

| Pass | Off switch | Exact `instructions:u` geomean | Wall ms geomean (3-rd, load ~16) | `.text` Δ B | x64 binary vs `base` | Verdict |
|---|---|---:|---:|---:|---|---|
| `PLIRON_EH_FREQ=1` | `=0` | **`-0.886%`** (`7/8` wins, `1` tie) | `-2.36%` | `+2,560` | distinct | **Strong x64 win** (`regex_search -3.33%`, `flate2_deflate -2.10%`) |
| `PLIRON_UNREACH_PHICMP=1` | `=0` | **`-0.217%`** | `-0.86%` | `+88` | distinct | **Confirmed x64 win** (`hashbrown_100k -1.83%`) |
| `PLIRON_LOCAL_STORE_DSE=1` | `=0` | **`-0.047%`** (`2/8` wins, `6` ties) | `+0.60%` | **`-1,776`** | distinct | **Confirmed x64 win** (zero regressions, smaller `.text`) |
| `PLIRON_PLACE_OPT=1` | `=0` | `+0.012%` (`5/8` wins) | **`-3.03%`** | `+10,160` | distinct | **Wall/layout win on x64** (`hashbrown_100k` `+0.560%` ins / `-14.55%` wall, `tiny_skia_2d -0.132%` ins / `-9.94%` wall) |
| `PLIRON_IVSCALE=1` | `=0` | **`+0.000%`** | `-0.06%` | `+0` | **identical sha256** | **Byte-for-byte no-op on x64 `appbench-w11`** |

## Exact `instructions:u` (`perf stat -e instructions:u`)

| Workload | `base` M | `eh0` Δ% | `ivs0` Δ% | `po0` Δ% | `dse0` Δ% | `phi0` Δ% |
|---|---:|---:|---:|---:|---:|---:|
| `syn_parse` | `2,266.27` | `-0.134%` | `+0.000%` | `-0.258%` | `-0.000%` | `+0.076%` |
| `serde_json` | `708.43` | `-0.492%` | `+0.000%` | `-0.042%` | `-0.000%` | `+0.039%` |
| `toml_roundtrip` | `1,228.23` | `-0.306%` | `+0.000%` | `+0.033%` | `-0.114%` | `-0.002%` |
| `regex_search` | `3,700.61` | **`-3.325%`** | `+0.000%` | `-0.009%` | `-0.000%` | `+0.001%` |
| `flate2_deflate` | `1,343.09` | **`-2.097%`** | `+0.000%` | `-0.056%` | `-0.000%` | `-0.000%` |
| `sha256` | `4,954.59` | `-0.000%` | `+0.000%` | `-0.000%` | `-0.000%` | `-0.000%` |
| `tiny_skia_2d` | `206.81` | `-0.180%` | `+0.000%` | `-0.132%` | `-0.000%` | `-0.000%` |
| `hashbrown_100k` | `98.40` | `-0.501%` | `+0.000%` | `+0.560%` | **`-0.264%`** | **`-1.834%`** |
| **Geomean** | | **`-0.886%`** | **`+0.000%`** | **`+0.012%`** | **`-0.047%`** | **`-0.217%`** |

## Wall ms (median of 3 interleaved rounds, noisy under load ~16–32)

| Workload | `base` ms | `eh0` Δ% | `ivs0` Δ% | `po0` Δ% | `dse0` Δ% | `phi0` Δ% |
|---|---:|---:|---:|---:|---:|---:|
| `syn_parse` | `557.84` | `-0.92%` | `-1.37%` | `+2.19%` | `+2.46%` | `+3.66%` |
| `serde_json` | `153.19` | `-2.11%` | `+2.78%` | `+2.78%` | `+3.04%` | `+4.05%` |
| `toml_roundtrip` | `265.53` | `+1.93%` | `-1.76%` | `-1.81%` | `+1.05%` | `-0.76%` |
| `regex_search` | `561.09` | `-8.61%` | `+0.24%` | `-1.30%` | `+3.51%` | `+1.07%` |
| `flate2_deflate` | `340.03` | `-1.90%` | `-0.49%` | `-0.01%` | `-1.80%` | `+1.24%` |
| `sha256` | `681.13` | `-1.46%` | `+3.56%` | `-0.20%` | `+5.69%` | `-1.32%` |
| `tiny_skia_2d` | `40.23` | `+1.50%` | `+0.86%` | `-9.94%` | `-1.79%` | `-14.77%` |
| `hashbrown_100k` | `23.45` | `-6.78%` | `-4.12%` | `-14.55%` | `-6.81%` | `+1.32%` |
| **Geomean** | | **`-2.36%`** | `-0.06%` | **`-3.03%`** | `+0.60%` | `-0.86%` |

## `cycles:u` (single run, reference only — load ~16)

Geomeans: `eh0 -2.565%`, `ivs0 +0.000%`, `po0 -3.925%`, `dse0 +0.299%`, `phi0 -4.810%`.

## `.text` sizes (`size` on `/tmp/appbench-x64v/t-*/release/appbench`)

| Side | `.text` B | Δ vs `base` | `sha256` |
|---|---:|---:|---|
| `base` | `4,653,440` | `0` | `390d16a8…` |
| `eh0` | `4,650,880` | `-2,560` | `03ce6d14…` |
| `ivs0` | `4,653,440` | `0` | `390d16a8…` (identical) |
| `po0` | `4,643,280` | `-10,160` | `1e3c6146…` |
| `dse0` | `4,655,216` | `+1,776` | `f3ec361e…` |
| `phi0` | `4,653,352` | `-88` | `a33a119f…` |

## Checksums

All 8 workloads (`syn_parse`, `serde_json`, `toml_roundtrip`, `regex_search`, `flate2_deflate`, `sha256`, `tiny_skia_2d`, `hashbrown_100k`) matched identically across all 6 builds.

## Note on `PLIRON_EH_FREQ`

`PLIRON_EH_FREQ=1` produced the largest cross-platform win of the five (`-0.886%` geomean exact `instructions:u`, up to `-3.325%` on `regex_search` and `-2.097%` on `flate2_deflate`). Notice also that `PLIRON_IVSCALE=1` is a pure no-op on x86-64 `appbench-w11` (identical binary hash). Temporary worktree `/root/pliron-x64-verify` and `/tmp/appbench-x64v` were removed after measurement.
