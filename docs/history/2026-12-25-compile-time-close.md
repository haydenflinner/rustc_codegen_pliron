# 2026-12-25: compile time, the closing numbers

The rebuild caches as they stand on main at `68d14203`:
- the CGU tier (`PLIRON_CGUCACHE`);
- the pipe tier at `opt` (`PLIRON_PIPECACHE`) with srclocs and `-Cdebuginfo=2`
  labels keyed by rank (`PLIRON_PIPECACHE_SLRANK`, `_LABRANK`);
- the `c2c022c2` chunk ordinals, with the `iropt_tail` adopt fix of
  `109bce32`.

One matrix on both hosts, for the closing documentation.

**What is measured.** ripgrep 16's `rg` crate. Each figure is the
instructions retired by that crate's one rustc (`harness/census/capture.py`
replay; dependencies are not counted).
- macOS: aarch64, `/usr/bin/time -l` instructions.
- Linux: big-vps, x86-64 i7-7700, `perf` `instructions:u`.

| column | what it is |
|---|---|
| stock | stock rustc, cold |
| no caches | ours with `PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=0 PLIRON_MEMCACHE=0` |
| cold | ours, defaults, empty cache |
| warm | ours, the same source again |
| edit | ours after a one-line edit: median (min..max) |

How the edit column was made:
- `harness/editsweep.py --n 3 --seed 1 --kinds body`: three
  `black_box` statements inserted at the top of a function body (`doc_short`
  in `flags/defs.rs`, `into_bytes` in `flags/lowargs.rs`,
  `quit_after_match` in `flags/hiargs.rs`).
- Each insertion moves every later line of its file, panic `Location`s
  included. That is the realistic edit, and the expensive one; `--same-line`
  rows are in `2026-12-25-cgu-tier.md` §8.
- Each no-caches build hashes equal to the cached cold build's objects.
- At `-O3` stock has no incremental mode, so a stock edit costs a stock
  cold build.

**Release** (rg's profile, 16 CGUs, `-O3`):

| host | debuginfo | stock | no caches | cold | warm | edit |
|---|---|---|---|---|---|---|
| macOS | 0 | 120.30G | 214.66G | 229.31G | 13.92G | 87.68G (27.59..123.50) |
| macOS | 1 | 128.95G | 221.52G | 238.67G | 16.22G | 94.89G (56.50..132.28) |
| macOS | 2 | 156.05G | 226.17G | 247.51G | 18.37G | 92.23G (90.15..93.50) |
| Linux | 0 | 67.60G | 171.04G | 173.11G | 10.06G | 75.80G (22.13..101.91) |
| Linux | 1 | 73.80G | 177.11G | 179.79G | 11.98G | 88.93G (40.14..108.69) |
| Linux | 2 | 91.52G | 184.35G | 190.20G | 13.81G | 122.64G (79.17..142.94) |

As ratios to stock:

| host | debuginfo | cold | warm | edit median |
|---|---|---|---|---|
| macOS | 0 | 1.91x | 0.116x | 0.73x |
| macOS | 1 | 1.85x | 0.126x | 0.74x |
| macOS | 2 | 1.59x | 0.118x | 0.59x |
| Linux | 0 | 2.56x | 0.149x | 1.12x |
| Linux | 1 | 2.44x | 0.162x | 1.21x |
| Linux | 2 | 2.08x | 0.151x | 1.34x |

The wider sample: macOS rg at `-Cdebuginfo=2`, CGU tier on, 14 edits of
seven kinds (`2026-12-25-cgu-tier-g.md` §10). Median 61.66G, 0.40x stock.

**Dev** (`-Copt-level=0 -Cdebuginfo=2 -Ccodegen-units=256
-Cdebug-assertions=on -Coverflow-checks=on`, cargo's dev profile):

| host | incremental | side | cold | warm | edit |
|---|---|---|---|---|---|
| macOS | no | stock | 25.73G | 25.69G | 25.78G |
| macOS | no | ours | 33.65G (no caches 29.68G) | 13.65G | 14.87G (14.59..15.05) |
| macOS | yes | stock | 28.79G | 4.37G | 7.61G (5.49..7.74) |
| macOS | yes | ours | 36.38G | 4.40G | 7.82G (7.21..8.29) |
| Linux | no | stock | 15.04G | 15.03G | 15.03G |
| Linux | no | ours | 15.28G (no caches 13.01G) | 9.52G | 9.70G (9.70..9.72) |
| Linux | yes | stock | 16.58G | 1.99G | 3.89G (2.64..4.08) |
| Linux | yes | ours | 16.83G | 1.96G | 3.70G (3.49..3.85) |

**Where it stands.**
- **Warm identical rebuild.** About 0.12x stock on macOS and 0.15x on
  Linux, at every debuginfo level.
- **A one-line release edit.**
  - macOS: below stock's rebuild (0.59-0.74x here, 0.40x over 14 edits).
  - Linux: not below it (1.12-1.34x). LLVM's x86-64 cold build is cheap
    (67.6G against 120.3G for aarch64 on macOS), and our cold build is
    2.1-2.6x it.
  - An edit that moves lines in a file used everywhere still misses most
    CGUs. Part of that is the facts cascade: after the `doc_short` edit at
    `-Cdebuginfo=0`, 6 CGUs hit key A and only 2 hit key B, because the
    edited CGU's published facts changed what its successors adopt.
- **Cold.** 1.6-1.9x stock on macOS, 2.1-2.6x on Linux. The caches
  (keying and storing) add over no caches:
  - in release, +7..9% on macOS and +1..3% on Linux;
  - at `-O0`, +13% and +17%. Our no-caches `-O0` build on Linux (13.01G)
    is below stock's (15.04G).
- **Dev with incremental.**
  - Linux: at parity with stock (cold 1.02x, warm 0.98x, edit 0.95x).
  - macOS: warm and edit at parity (1.01x, 1.03x), cold 1.26x.
  - rustc's incremental reuse does the work there. The CGU tier sees only
    the CGUs rustc sends (`hitsB=1`: the allocator shim).
- **Dev without incremental.** The CGU tier gives warm 0.53x (macOS) and
  0.63x (Linux) of stock, and edits 0.58x and 0.65x.

**Two harness fixes made for this matrix.**
- `editsweep.py --backend stock` times stock rustc itself. The flag was
  turned into an absolute path, and rustc failed to find a backend
  folder.
- `capture.measure` gives an incremental build (`-Cincremental=DIR` among
  the extra arguments) one out-dir for every build, `DIR.out`, as cargo
  does.
  - With a fresh out-dir per build, stock rustc reused no CGU of a
    `-Cdebuginfo=2` build. Linux rg `-O0`: warm 14.42G, and 1.99G with the
    stable dir. At `-Cdebuginfo=0` it reused either way.
  - Our backend got the reuse in both cases, so the first dev table
    flattered us by 7x. These are the corrected numbers.
- On macOS a `-g` incremental build's kept objects do not hash equal
  between cold and warm, for stock as for ours, so editsweep prints
  `MISMATCH` there. The linker wrapper keeps the objects the linker reads,
  and under incremental some come from the session directory. The Linux
  rows compare the binary and match.
