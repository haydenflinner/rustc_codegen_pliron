# `dijkstra` probe-loop `stur x2, [sp, #0xe0]` attribution & `PLIRON_RA2_STORESINK` (`2026-12-20`)

Rebased onto `173ee187` (cancelled duplicate x64 sweep after trout's
[`2026-12-20-x64-transfer-verification.md`](2026-12-20-x64-transfer-verification.md)
confirmed all five ARM64-measured passes transfer cleanly to x86-64:
`PLIRON_EH_FREQ -0.886%` ins / `-2.36%` wall, `PLIRON_UNREACH_PHICMP -0.217%`
ins, `PLIRON_LOCAL_STORE_DSE -0.047%` ins / `-1,776 B`, `PLIRON_PLACE_OPT
-3.03%` wall, `PLIRON_IVSCALE` byte-identical no-op).

## 1. Root cause of `dijkstra::with_dynamic_goal`'s `10005dc50: stur x2, [sp, #0xe0]`

Disassembly and `PLIRON_RA_EXPLAIN=with_dynamic_goal` attributed the
unconditional `stur x2, [sp, #0xe0]` inside the second `hashbrown` probe loop
(`Block 81`, `10005dc40..10005dc58`) to **`edgehoist`**, not `regalloc2`:

- **`regalloc2` already placed `stur x2, [sp, #0xe0]` in `Block 83` (match-hit
  edge block, outside the probe-miss loop).**
- **`edgehoist` (`vendor/cranelift-codegen/src/machinst/vcode.rs:4493`,
  `PLIRON_EH_FREQ=1`) hoisted it back up into `Block 81` (`Before(cbnz)`).**
- **`PLIRON_RA2_REGION=0`** cut `sp, #0xe0` occurrences from `8 → 2` but
  regressed `petgraph_alloc` to `1.194x` ins (`1.443x` wall) — `regionsplit` is
  a large net win in `with_dynamic_goal`.
- **`PLIRON_EDGEHOIST=0`** keeps `stur x2, [sp, #0xe0]` solely in `Block 83`
  outside the probe loop, verified in disassembly (`10005de4c: cbz x5,
  0x10005de90; 10005de50: stur x2, [sp, #0xe0]`).
- **`PLIRON_EH_FREQ=2` and `=3`** both still leave `stur x2, [sp, #0xe0]` in
  `Block 81`.

## 2. `edgehoist` A/B on `appbench-ext` (macOS ARM64, interleaved)

### `PLIRON_EDGEHOIST=0` vs default (20 rounds)

| Workload | `wall` | `ins` | `cyc` |
|---|---:|---:|---:|
| `petgraph_alloc` | `1.0089x` (`+0.07 ms`) | `0.9997x` (`-24k`) | `1.0085x` (`+280k`) |
| `lz4_roundtrip` | **`1.0580x`** (`+1.38 ms`) | **`1.0028x`** (`+1.53M`) | **`1.0495x`** (`+4.60M`) |
| `fft_f64` | `1.0004x` | `1.0005x` (`+282k`) | `0.9948x` (`-587k`) |
| `bigint_modpow` | `1.0059x` | `1.0019x` (`+1.03M`) | `0.9973x` (`-214k`) |
| `chacha_arx` | `0.9990x` | `1.0000x` (`-21k`) | `1.0053x` (`+584k`) |

### `PLIRON_EH_FREQ=2` / `=3` vs default (`=1`, 10 rounds)

| Workload | `EH_FREQ=2` (wall / ins / cyc) | `EH_FREQ=3` (wall / ins / cyc) |
|---|---|---|
| `petgraph_alloc` | `1.0036x / 1.0029x (+250k) / 1.0085x` | `0.9984x / 0.9999x (-6k) / 1.0095x` |
| `lz4_roundtrip` | **`1.0369x / 1.0038x (+2.06M) / 1.0178x`** | **`1.0155x / 1.0037x (+2.00M) / 1.0212x`** |
| `bigint_modpow` | `1.0004x / 1.0009x (+488k) / 0.9984x` | `1.0001x / 1.0019x (+1.04M) / 1.0016x` |

**Verdict on `dijkstra`'s `10005dc50`:** keep `PLIRON_EH_FREQ=1`. The store sits
in the rare second `hashbrown` probe loop, so even eliminating it entirely
with `PLIRON_EDGEHOIST=0` saves only `-24k` insns (`-0.03%`) on
`petgraph_alloc` while regressing `lz4_roundtrip` `+5.80%` wall / `+1.53M` ins
and `bigint_modpow` `+1.03M` ins.

## 3. Default-off `PLIRON_RA2_STORESINK=1` (`vendor/regalloc2`)

Added `sink_stores` to `vendor/regalloc2/src/ion/postopt.rs` behind opt-in
`PLIRON_RA2_STORESINK=1` (with unit test
`storesink_moves_branch_spill_into_unique_live_succ`): sinks a spill store at
`Before(branch)` into the head of its unique live single-predecessor successor
when every other successor is dead for that slot (zero code-size growth).

### `appbench-ext` verification (macOS ARM64, release dylib, `PLIRON_RA_CHECK=1`)

- Sunk **10 stores across 8 functions** (`ra2post: storesink 1,1,1,3,1,1,1,1`),
  all `PLIRON_RA_CHECK=1` clean, all 5 checksums OK.
- Linked binary diff (`59` diff lines, `changed fns non-nop: 0, net +0`):
  - `rustfft::array_utils::factor_transpose::{2,3}`: sunk `stur x1, [sp, #0x30/#0x48]` past `cbz`.
  - `lz4_flex::block::decompress_safe::decompress`: sunk 3 stores (`[sp, #0x70]`, `[sp, #0x18]`, `[sp, #0x18]`) past `b.hi`/`b.lo` cold checks.
  - `with_dynamic_goal` and `num_bigint`: **byte-identical code**.
- Direct 20-round interleaved A/B (`ab_ss_on` vs `ab_ss_off`):
  - `petgraph_alloc`: `0.9920x` wall / `1.0001x` ins (`+8k`) / `0.9923x` cyc (`-264k`)
  - `lz4_roundtrip`: `1.0020x` wall / `1.0001x` ins (`+59k`) / `1.0001x` cyc (`+13k`)
  - `fft_f64`: `0.9994x` wall / `1.0000x` ins (`-24k`) / `1.0040x` cyc (`+445k`)
  - `bigint_modpow`: `1.0110x` wall / `1.0023x` ins (`+1.23M` — code byte-identical, runtime noise) / `1.0036x` cyc
  - `chacha_arx`: `1.0045x` wall / `0.9999x` ins (`-33k`) / `0.9984x` cyc (`-180k`)

**Verdict:** keep `PLIRON_RA2_STORESINK` **default-off** (opt-in `=1`) — sound,
zero-size-cost, `RA_CHECK`-clean, but neutral within noise on `appbench-ext` and
does not target `edgehoist`-driven branch hoisting.
