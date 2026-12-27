# x86-64 Heldout + Popular Exact-Callgrind Sweep (2026-12-26)

Qualification sweep for the opt-in knobs from
[`2026-12-26-html-rewriter-x64-p2.md`](2026-12-26-html-rewriter-x64-p2.md)
(`PLIRON_SWITCHADAPT`, `PLIRON_X64_ZEXT_UEXT32`, `PLIRON_X64_SWITCH_PRETEST`,
`PLIRON_X64_JT_BRANCH`, `PLIRON_IVCMP_PEEL`) on `big-vps`
(`x86_64-unknown-linux-gnu`, i7-7700), release dylib at `d49ee77a`, exact
callgrind counts under `flock -s /tmp/pliron-bench.lock`. All 119 runs
(7/8 heldout + 10/10 popular × 7 sides) matched `def`'s stdout/stderr/checksum
(`ok=True`). `rust-protobuf` lacked `protoc` on `big-vps`.

## Heldout Board (delta vs `def`, exact `Ir` / `.text` B)

| Program | `def` `Ir` | `switchadapt` | `zext` | `pretest` | `jtbranch` | `ivcmp_peel` | `all` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `rust-html-rewriter` | `57,247,583` | **`-348,679`** (`-3,648`) | **`-57,638`** (`-80`) | **`-116,996`** (`+544`) | **`-208,182`** (`-320`) | **`-79,307`** (`+128`) | **`-428,001`** (`-3,552`) |
| `pulldown-cmark` | `52,049,132` | `-1` (`0`) | **`-87,509`** (`0`) | **`-48,739`** (`+480`) | **`-126,810`** (`-288`) | **`+249,090`** (`+96`) | `+10,958` (`+224`) |
| `regex` | `45,023,711` | `+263` (`0`) | `+41` (`-16`) | `+27` (`0`) | `-402` (`-32`) | `+201` (`+112`) | `+25` (`+64`) |
| `rust-json` | `49,861,588` | `-85` (`0`) | **`-17,924`** (`-32`) | `-546` (`+256`) | `+328` (`0`) | `+33` (`0`) | **`-17,552`** (`+224`) |
| `rust-compression` | `40,722,203` | `0` (`0`) | `0` (`0`) | `+1` (`0`) | `-96` (`-256`) | `0` (`0`) | `-97` (`-256`) |
| `blake3-scalar` | `8,208,958` | `0` (`0`) | `0` (`0`) | `+5` (`0`) | `0` (`0`) | `0` (`0`) | `0` (`0`) |
| `blind-sig` *(RNG)* | `33,970,032` | `+1,757` (`0`) | `-11,389` (`0`) | `+8,207` (`0`) | `+10,379` (`-48`) | `+1,682` (`0`) | `-12,063` (`-48`) |
| **Det. heldout net** | — | **`-348,502`** (`-3,648`) | **`-163,030`** (`-128`) | **`-166,253`** (`+1,280`) | **`-335,162`** (`-896`) | `+169,710` (`+336`) | **`-434,667`** (`-3,296`) |

## Popular Board (delta vs `def`, exact `Ir` / `.text` B)

| Crate | `def` `Ir` | `switchadapt` | `zext` | `pretest` | `jtbranch` | `ivcmp_peel` | `all` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `csv` (`visit_map`) | `847,527,454` | **`0`** (`0`) | **`0`** (`0`) | **`0`** (`0`) | **`0`** (`0`) | **`0`** (`0`) | **`0`** (`0`) |
| `httparse` | `253,223,428` | `0` (`0`) | `0` (`0`) | `0` (`0`) | `0` (`0`) | **`-279,999`** (`-16`) | **`-279,999`** (`-16`) |
| `ripgrep` | `652,877,514` | `-164` (`0`) | `-40` (`0`) | `-58` (`0`) | `-388` (`-128`) | `-337` (`-32`) | `-658` (`-160`) |
| `zstd` | `607,542,236` | `0` (`0`) | `0` (`0`) | `0` (`0`) | `-3` (`-32`) | `-3,832` (`+16`) | `-3,835` (`-16`) |
| `sha2` | `200,271,194` | `+1` (`0`) | `0` (`0`) | `+1` (`0`) | `+1` (`0`) | `0` (`0`) | `0` (`0`) |
| `blake3` | `106,027,379` | `0` (`0`) | `0` (`0`) | `0` (`0`) | `0` (`0`) | `0` (`0`) | `0` (`0`) |
| `rayon` | `95,713,328` | `+812` (`0`) | `0` (`0`) | `+1` (`0`) | `+815` (`-64`) | `+657` (`0`) | `+812` (`-64`) |
| `image` | `450,864,106` | `0` (`0`) | `-626` (`-32`) | `-16` (`-80`) | `-12` (`-160`) | `0` (`-16`) | `-644` (`-176`) |
| `tokio` | `277,783,008` | `0` (`0`) | `+1` (`0`) | `-2` (`0`) | `0` (`-64`) | `+1` (`0`) | `+1` (`-64`) |
| `arrow` | `561,151,600` | `0` (`-208`) | `-7` (`-560`) | `0` (`0`) | `-60` (`-1,280`) | `0` (`+128`) | `-67` (`-1,920`) |
| **Popular net** | — | `+649` (`-208`) | **`-672`** (`-592`) | **`-74`** (`-80`) | `+353` (`-1,728`) | **`-283,510`** (`+80`) | **`-283,790`** (`-2,336`) |

## Decisions & Branch-Predictor Notes

- **Flipped default-on** (`pliron-cfg/src/lib.rs::DEFAULT_ON`, `=0` off switch kept on every knob):
  - `PLIRON_X64_ZEXT_UEXT32`: `-163,030` det. heldout, `-672` popular, `-720 B` `.text`, zero branch-predictor or code-shape risk.
  - `PLIRON_X64_JT_BRANCH`: `-335,162` det. heldout, `-2,624 B` `.text` across both boards. **Wall-time verification candidate for `placement.py`**: replaces a branchless `cmovb` clamp with a conditional `cmpq; jae default` before `jmp *` — strongly predicted taken on HTML/Markdown ASCII letters, but worth confirming under `placement.py` on mixed in-range/out-of-range switches.
  - `PLIRON_X64_SWITCH_PRETEST`: `-166,253` det. heldout (`+1,280 B` table front padding), `-74` / `-80 B` popular.
  - `PLIRON_SWITCHADAPT`: `-348,502` det. heldout (`-3,648 B` `.text`), exact `0` on `csv` (`visit_map`), `-1` on `pulldown-cmark`, `-164` on `ripgrep`. **Wall-time verification candidate for `placement.py`**: replaces a 54-entry indirect jump table with a bounds check + hoisted `bt` bitmask + 2–3 direct compares (fewer indirect branches and smaller `.text`, worth confirming wall-time on `rust-html-rewriter`).
- **Kept default-off**:
  - `PLIRON_IVCMP_PEEL`: wins `-280.0k` on `httparse` and `-79.3k` on `rust-html-rewriter`, but **regresses `+249,090` (`+0.479%`) on `pulldown-cmark`**. Needs a follow-up attribution before considering default-on.

## Remaining `rust-html-rewriter` Genera (implemented default-off)

All three remaining genera were implemented as clean, default-off opt-in passes
with differential unit tests passing locally:
- `PLIRON_ALPHARANGE=1` (`pliron-clif-opt/src/alpharange.rs`, `tests/alpharange.rs` 2/2): folds paired single-bit-aligned unsigned range branch chains (`[lo, hi] U [lo|bit, hi|bit]`) into `((x & !bit) - lo) <=u (hi - lo)`.
- `PLIRON_DOM_STORE_DSE=1` (`pliron-clif-opt/src/domstore.rs`, `tests/domstore.rs` 3/3): eliminates redundant cross-block plain `notrap` stores along single-predecessor chains (same SSA value or matching LE load slices on provably disjoint stack slots or distinct entry params with at least one `noalias`).
- `PLIRON_SCALAR_UNROLL2=1` (`pliron-clif-opt/src/scalarunroll2.rs`, `tests/scalarunroll2.rs` 1/1): post-`ivcmp` single-compare (`lim = bound - 1`) 2x scalar tail unroll for small single-block counted loops.
