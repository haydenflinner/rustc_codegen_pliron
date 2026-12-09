# 2026-12-08 — scorecard refresh and fuzz/gate correctness fixes

Refreshed parity scorecards on macOS (`aarch64-apple-darwin`) and `big-vps`
(`x86_64-unknown-linux-gnu`), ran fresh tier-1 `crates.py` on both hosts, and
fixed five correctness issues discovered across the `big-vps` fuzz fleet and
parallel gate.

## Correctness fixes landed on `main` (`ae9869e8`..`c6d07c11`)

1. **`loadfwd` i64 offset overflow (`ae9869e8`, rustlantis native seed `202817`)**:
   unchecked `off + bytes` / `l.1 + width` addition in
   `pliron-clif-opt/src/loadfwd.rs` (`copy_src`, `narrow_src`, `in_deref`)
   panicked on near-`i64::MAX` offsets. Switched all three sites to checked
   arithmetic; added unit test `near_i64_max_offset_no_overflow` in
   `pliron-clif-opt/tests/loadfwd_srccopy.rs` and added `202817` to
   `FUZZ_REGRESS` in `harness/gate.py`.
2. **`clifpeep` signed-extension precedence typo (`672e7fe5`, wasm fuzz seed `4181` `k15`)**:
   `((k as u64 & mask) << (64 - w) as i64) >> (64 - w)` in
   `pliron-clif-opt/src/clifpeep.rs` (`minmax`) cast the shift amount instead
   of the shifted value, leaving `ks(-1)` as `u64::MAX` and folding
   `x <= C ? smin(x, -1) : C` to `smin(x, C)`. Parenthesized the cast with an
   explicit `-> i64` return type and rejected scalar `Bitselect` in `minmax`;
   added `minmax_nested_signed_negative_k2` unit test and verified
   `tests/wasm/fuzz.sh 4181 20`.
3. **regalloc2 greedy `forbid_sets` cleanup and `proof_recolor` (`c566e3f8`, `rafuzz` seed `37147028`)**:
   under `PLIRON_RA_ALGO=mcts PLIRON_RA_MCTS_TOPM=4 PLIRON_RA_PROOFCOLOR=1`,
   `color()`'s `forbid_sets.is_some()` interference cleanup in
   `vendor/regalloc2/src/greedy/mod.rs` ran a single pass (leaving heavier
   conflicting pairs unsplit) and `proof_recolor` did not check `forbid_sets`.
   Iterated the cleanup to a fixpoint and guarded `proof_recolor`; added seed
   `37147028` and the combo to `harness/rafuzz.py`.
4. **`unroll::trip` infinite loop on inner constant-folded cycles (`06723d4f`, rustlantis `eqedge` seed `308218`)**:
   the simulation loop in `pliron-clif-opt/src/unroll.rs::trip` only
   incremented `visits` on header re-entry and `insts` on non-folded ops, so an
   inner constant-folded cycle spun forever (`compile-timeout` >5 min pre-fix
   vs `pass` in 3.14s post-fix on `big-vps`). Bounded total simulation steps
   with `why("steps")`; added `inner_cycle_bails_without_hanging` and added
   `308218` to `FUZZ_REGRESS`.
5. **Parallel gate directory race between `xcgulink` and `repart` (`c6d07c11`)**:
   in `test.sh`, `t_repart` called `t_xcgulink` without overriding `$out`, so
   adjacent parallel gate jobs raced on `rm -rf "$out/xcgulink"`. Scoped the
   nested call to `out="$d" t_xcgulink`.

Gate verification on `big-vps`: **154/154 jobs passed** in 335.2s at `c6d07c11`
(`fuzzreg`, `rafuzz`, `unit`, parallel `xcgulink`/`repart` all green). All five
`big-vps` fuzz fleet services (`updater`, `native`, `eqedge`, `wasm`, `rafuzz`)
were resumed on `c6d07c11`.

## Scorecard measurements

### macOS (`aarch64-apple-darwin`, nightly-2026-10-22)

Two full `harness/parity.py` runs (~65–74% CPU idle) plus a fresh tier-1
`harness/crates.py --tier 1 --jobs 4` run:

- **Tier-1 `crates.py`**: **20/20 crates, 0 pliron-only failures** (`COR 100`, `1.000`).
- **Run 1 (`c566e3f8`)**: Overall **96** — SPD **108** (`0.896`: native `0.899`, wasm `0.892`), CMP **100** (`1.001`), MEM **72** (`1.481`), SIZ **70** (`1.514`, wasm module `1.57`), STK **98** (`1.022`), COR **100** (`1.000`).
- **Run 2 (`c6d07c11`)**: Overall **97** — SPD **109** (`0.883`: native `0.876`, wasm `0.891`), CMP **99** (`1.007`), MEM **72** (`1.481`), SIZ **70** (`1.514`, wasm module `1.57`), STK **98** (`1.022`), COR **100** (`1.000`).
- **Real movement since 2026-12-07**:
  - **MEM `1.523` (70) -> `1.481` (72)** across both runs, following `d3e5131a` (IR pool compaction enabled by default).
  - **COR** refreshed from 11-16 to 12-08 (20/20 tier-1 crates clean on both aarch64 macOS and x86-64 Linux).
  - Native (`0.876` run 2 / `0.899` run 1), wasm (`0.891` / `0.892`), CMP (`1.007` / `1.001`), SIZ (`1.514`), STK (`1.022`) are all consistent with the 2026-12-07 quiet window.

### `big-vps` (`x86_64-unknown-linux-gnu`, `c6d07c11`, 8-core VPS)

Measured with `native`/`wasm`/`eqedge` paused (only 1-core `rafuzz` active):

- **Tier-1 `crates.py` (`c566e3f8`)**: **20/20 crates, 0 pliron-only failures** (`COR 100`, `1.000`).
- **Parity card (`c6d07c11`)**: **Overall 91** — SPD **106** (`0.922`: native `0.965`, wasm `0.880`), CMP **84** (`1.255`: kernels `1.10`, kernels-wasm `1.19`, regex-syntax `1.48`, regex-wasm `1.20`, syn `1.34`), MEM **65** (`1.625`), SIZ **63** (`1.672`, wasm module `1.58` = 150 KiB vs 95 KiB), STK **94** (`1.079`, 334 shared fns), COR **100** (`1.000`).
- Native x86-64 outliers: `chars_ascii` `1.998` (2.953 ms vs 1.478 ms), `nbody` `1.108`, `sieve` `1.097`; strongest wins: `iterw` `0.421`, `eqbug` `0.803`, `chars_alpha` `0.806`, `contains_rng` `0.820`, `fib` `0.899`, `arrayvec` `0.911`.

### Windows (`x86_64-pc-windows-msvc`)

Not measured in this session: `desktop-e1abthn` (`100.94.92.123`) is online on
Tailscale and accepting SSH, but local SSH keys were rejected pending Windows
SSH username/key configuration.
