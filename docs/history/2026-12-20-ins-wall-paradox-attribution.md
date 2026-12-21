# 2026-12-20: Ins-wall paradox attribution (`regex`, `pulldown-cmark`, `rust-compression`)

Task: `task_0c650c322451` (attribution only; no code changes made).
Backend: **`c981f57d`**, macOS `aarch64-apple-darwin`, `nightly-2026-12-19`,
release dylib, `SIGHTGLASS_BENCHMARKS=/Users/wow/code/purerust/are-we-fast-yet/sightglass/benchmarks`.
Docker was not running locally, so exact callgrind `nop`/class splits were
replaced by `/usr/bin/time -l` retired instructions + cycles + IPC, `samply`
profiles (`ab.py --prof`), and `llvm-objdump` static inspection.

## 1. Headline verdict

The ins-wall paradox (`regex` `0.983x` ins / `1.086x` wall at `1fab892e`;
`pulldown-cmark` `1.021x` ins / `1.141x` wall) has **two parts**:

1. **Measurement inflation in the `1fab892e` 5-round snapshot**: on a quiet host
   (load `3.0–4.2` on 14 cores) with 15 interleaved rounds (`ab.py`), the gaps
   are much smaller:
   - `regex`: **`1.002x–1.008x` wall / `0.987x` ins / `1.008x–1.013x` cyc**
     (IPC `4.04–4.14` vs LLVM `4.15–4.23`).
   - `pulldown-cmark`: **`1.044x–1.048x` wall / `1.020x–1.021x` ins /
     `1.010x–1.033x` cyc** (IPC `3.27–3.51` vs LLVM `3.28–3.55`).
   - `rust-compression`: **`1.044x` wall / `0.995x` ins / `1.025x` cyc**
     (IPC `4.21` vs LLVM `4.33`).
2. **A real, systematic layout / taken-transfer IPC penalty across all three
   paradox programs**: the greedy chain walk in
   `vendor/cranelift-codegen/src/machinst/placement.rs` leaves hot edges with
   taken transfers (breaking Apple-core fetch/decode groups). The existing
   opt-in local search **`PLIRON_PLACE_OPT=1`** (`placement.rs:1128`, moves a
   block's hottest successor fallthrough run directly behind it whenever
   expected taken-transfer mass drops) **repairs all three paradox programs
   simultaneously** — even while slightly *increasing* retired instructions:
   - `regex`: **`1.008x → 0.986x` wall (−2.2%)**, `1.008x → 0.999x` cyc,
     IPC `4.14 → 4.20` (vs LLVM `4.23`), **beats LLVM on both wall and cycles**.
   - `pulldown-cmark`: **`1.044x → 1.013x` wall (−3.0%)**,
     `1.033x → 1.011x` cyc (−2.1%), IPC `3.51 → 3.59` (**> LLVM `3.55`**).
   - `rust-compression`: **`1.044x → 1.031x` wall (−1.2%)**,
     `1.025x → 1.011x` cyc (−1.4%), IPC `4.21 → 4.28` (vs LLVM `4.33`).

## 2. 8-copy placement variance (`harness/placement.py --copies 8 --no-exact`)

Phases `[0, 36, 24, 12, 48, 20, 56, 44]` + random function order `i` (load
`4.2` on 14 cores; note battery power / Low Power Mode warning from `run.py`):

- **`regex`**: copy-0 `14.9M` cycles, range **`[-0.44% .. +4.54%]`**;
  instructions range `[-0.15% .. +0.47%]`.
- **`pulldown-cmark`**: copy-0 `20.6M` cycles, range **`[-2.35% .. +2.58%]`**;
  instructions range `[-0.26% .. +0.37%]`.

Direct 15-round interleaved comparison of LLVM and all 8 placement copies:

### `regex` (15 rounds, interleaved)

| side | ms | ins M | cyc M | cyc/L | min_c M | max_c M | IPC |
|---|---:|---:|---:|---:|---:|---:|---:|
| `llvm` | `3.711` | `62.73` | `14.90` | `1.0000` | `14.58` | `15.78` | **`4.210`** |
| `p0` | `3.726` | `61.87` | `15.10` | `1.0134` | `14.75` | `16.87` | `4.097` |
| `p36` | `3.829` | `62.09` | `15.61` | `1.0480` | `15.11` | `18.47` | `3.976` |
| `p24` | `3.759` | `62.07` | `15.57` | `1.0450` | `15.06` | `18.49` | `3.987` |
| `p12` | `3.819` | `62.04` | `15.53` | `1.0426` | `15.07` | `19.22` | `3.994` |
| `p48` | `3.769` | `62.05` | `15.66` | `1.0512` | `14.98` | `19.65` | `3.962` |
| `p20` | `3.778` | `62.13` | `15.44` | `1.0360` | `14.79` | `18.22` | `4.025` |
| `p56` | `3.758` | `62.13` | `15.06` | `1.0110` | `14.86` | `18.48` | `4.124` |
| `p44` | `3.761` | `62.12` | `15.32` | `1.0282` | `14.70` | `19.33` | `4.055` |

**Verdict on `regex`**: **0/8** copies reach LLVM's `14.90M` cycles or `4.210`
IPC despite every single copy executing `0.60M–0.86M` fewer instructions. The
placement swing is `~4.0%` (`15.06M..15.66M`), and on top of that sits a real
`~1.1–1.3%` cycle / `~2.0–2.7%` IPC floor gap. (An initial 7-round dip at
`mod 16 == 4` did not hold up at 15 interleaved rounds.)

### `pulldown-cmark` (15 rounds, interleaved)

| side | ms | ins M | cyc M | cyc/L | min_c M | max_c M | IPC |
|---|---:|---:|---:|---:|---:|---:|---:|
| `llvm` | `5.016` | `67.65` | `20.30` | `1.0000` | `19.05` | `21.42` | `3.332` |
| `p0` | `5.252` | `69.05` | `20.90` | `1.0295` | `19.54` | `21.84` | `3.304` |
| `p36` | `5.314` | `69.39` | `20.46` | `1.0081` | `19.77` | `23.07` | `3.391` |
| `p24` | `5.310` | `69.37` | `20.84` | `1.0267` | `19.96` | `22.33` | `3.328` |
| `p12` | `5.281` | `69.40` | `20.50` | `1.0101` | `19.76` | `22.28` | `3.385` |
| `p48` | `5.279` | `69.12` | `20.84` | `1.0267` | `19.85` | `22.44` | `3.316` |
| `p20` | `5.308` | `69.34` | `21.11` | `1.0401` | `19.78` | `22.51` | `3.284` |
| `p56` | `5.351` | `69.37` | `21.20` | `1.0444` | `19.97` | `22.53` | `3.272` |
| `p44` | `5.251` | `69.38` | `19.99` | `0.9848` | `19.60` | `23.67` | `3.471` |

**Verdict on `pulldown-cmark`**: whole-process cycles span `19.99M..21.20M`
(straddling LLVM's `20.30M`), while the timed `heldout-ns` region stays
`5.25–5.35 ms` vs LLVM `5.016 ms` (`+4.7%..+6.7%`) on every copy.

## 3. Existing layout knob sweep (`ab.py`, 15 interleaved rounds)

| Side | `regex` wall / ins / cyc / IPC | `pulldown-cmark` wall / ins / cyc / IPC |
|---|---|---|
| `llvm` | `1.000 / 1.000 / 1.000 / 4.10` | `1.000 / 1.000 / 1.000 / 3.39` |
| `pliron` (default) | `1.007 / 0.986 / 1.008 / 4.00` | `1.044 / 1.021 / 1.020 / 3.40` |
| `PLIRON_TBZ_SHL1=0,...` | `1.004 / 0.988 / 0.995 / 4.07` | `1.049 / 1.023 / 1.043 / 3.33` |
| `PLIRON_PLACE=0` | `1.044 / 0.991 / 1.031 / 3.94` | `1.041 / 1.027 / 1.052 / 3.31` |
| `PLIRON_PLACE_MERGE=0` | `0.997 / 0.990 / 1.024 / 3.96` | `1.012 / 1.031 / 1.027 / 3.41` |
| `PLIRON_CLOSELATCH=0` | `1.002 / 0.986 / 1.005 / 4.02` | `1.046 / 1.022 / 1.028 / 3.38` |
| **`PLIRON_PLACE_OPT=1`** | **`0.988 / 0.993 / 0.992 / 4.10`** | **`1.020 / 1.022 / 1.024 / 3.39`** |
| `PLIRON_PLACE_ROT=1` | `1.018 / 0.997 / 1.011 / 4.04` | `1.019 / 1.022 / 1.009 / 3.44` |
| `PLIRON_LOOPALIGN=0` *(separate run)* | `0.995 / 0.987 / 1.010 / 4.01` | `1.048 / 1.023 / 1.036 / 3.29` |
| `PLIRON_X16=0` | `0.997 / 0.986 / 1.002 / 4.03` | `1.049 / 1.022 / 1.046 / 3.31` |

## 4. `PLIRON_PLACE_OPT=1` across all 8 held-out programs (15 rounds)

| Program | default `wall / ins / cyc / IPC` | `PLACE_OPT=1` `wall / ins / cyc / IPC` | Δ `wall` / Δ `cyc` |
|---|---|---|---|
| `pulldown-cmark` | `1.044 / 1.021 / 1.033 / 3.51` | **`1.013 / 1.023 / 1.011 / 3.59`** | **`-3.0% / -2.1%`** |
| `regex` | `1.008 / 0.987 / 1.008 / 4.14` | **`0.986 / 0.993 / 0.999 / 4.20`** | **`-2.2% / -0.9%`** |
| `rust-compression` | `1.044 / 0.995 / 1.025 / 4.21` | **`1.031 / 1.000 / 1.011 / 4.28`** | **`-1.2% / -1.4%`** |
| `rust-protobuf` | `0.908 / 0.979 / 0.952 / 3.63` | **`0.901 / 0.979 / 0.947 / 3.65`** | **`-0.8% / -0.6%`** |
| `blind-sig` | `0.986 / 0.998 / 1.000 / 4.73` | `0.983 / 0.998 / 1.007 / 4.70` | `-0.3% / +0.7%` |
| `blake3-scalar` | `1.038 / 1.004 / 1.024 / 3.83` | `1.038 / 1.005 / 1.022 / 3.84` | `0.0% / -0.2%` |
| `rust-json` | `0.978 / 1.004 / 0.990 / 4.10` | `0.981 / 1.003 / 0.990 / 4.09` | `+0.3% / 0.0%` |
| `rust-html-rewriter` | `1.017 / 1.044 / 1.010 / 4.67` | `1.029 / 1.056 / 1.021 / 4.67` | `+1.2% / +1.1%` |

## 5. Mechanism evidence

1. **Loop-head alignment mod 16 is NOT the cause.** LLVM leaves **74.1%–75.3%**
   of short backward-branch targets misaligned mod 16 across all 4 checked
   programs (uniform 1-in-4), and emits far fewer `nop`s than pliron:
   `regex` `382` vs `971`, `pulldown-cmark` `71` vs `544`,
   `rust-compression` `427` vs `1,461`, `rust-html-rewriter` `263` vs `767`.
   `PLIRON_PLACE_OPT=1` reduces `nop`s in all four (`971→811`, `544→446`,
   `1,461→1,317`, `767→706`) and reduces unconditional `b`s in `regex`
   (`8,044→8,028`), `pulldown-cmark` (`5,354→5,307`), and `rust-html-rewriter`
   (`8,826→8,640`).
2. **What `PLIRON_PLACE_OPT=1` actually changes** (`placement.rs:1128`): up to
   3 passes of local search (for functions `<= 320` blocks) moving a block's
   hottest successor fallthrough run right behind it whenever total expected
   taken-transfer mass drops. In `regex`, it rearranges `cached_state` (`431→442`
   insns, loop head `0x10002a4fc → 0x10002a3f0`) and `exec_byte` (`588→587`,
   `uncond b 33→31`), leaving `follow_epsilons` untouched (`176` insns).
3. **Secondary codegen findings (separate from layout)**:
   - `regex::dfa::Fsm::exec_byte` vs LLVM `next_state`: `sp_ld 33 vs 10` (3.3x),
     `sp_st 40 vs 11` (3.6x), `uncond b 33 vs 19` (+74%); `cached_state`
     `ld 81 vs 66` (+23%). `PLIRON_X16` fires only once in those three functions.
   - `pulldown-cmark`: `FirstPass::parse_line` did **not** inline
     `parse_line::{closure#0}` — on every special byte (`0x10001630c..0x10001635c`)
     it spills 7 caller-saved registers, calls the closure, reloads a 40-byte
     return struct from `[sp+0x80]`, and reloads all 7 registers (LLVM inlines
     the jump table directly inside `parse_line`).

## 6. Recommended next steps (not implemented here)

1. Audit **`rust-html-rewriter`'s `+1.27M` insns (`+1.2%` wall / `+1.1%` cyc)**
   under `PLIRON_PLACE_OPT=1` and check **`ctime-v3`** compile-time impact
   (quadratic up to `MAX_OPT = 320` blocks) and **x64 `appbench` PMU**
   before deciding whether to flip `PLIRON_PLACE_OPT=1` default-on or tighten
   its cost/block guard.
2. In a separate task, check why `pulldown-cmark` failed to inline
   `FirstPass::parse_line::{closure#0}` (likely a high-impact pure win on
   `pulldown-cmark`'s remaining `+1.3%` gap even after `PLACE_OPT=1`).
3. Refresh `docs/PARITY.md` held-out numbers on AC power with 15 rounds so the
   `1fab892e` 5-round Battery/noise spikes (`1.086x` / `1.141x`) stop
   overstating the paradox.

## 7. `PLIRON_PLACE_OPT` flip evaluation and default-on landing (`task_f2dc16098688`)

### 7.1 `rust-html-rewriter` regression audit

1. **8-copy paired placement check** (`harness/placement.py heldout rust-html-rewriter --cand popt1:PLIRON_PLACE_OPT=1 --copies 8 --no-exact --rounds 7`, `target/placement/rust-html-rewriter.base-popt1.json`):
   - **Paired cycles**: **`+0.799%`** (95% CI `[+0.430%..+1.770%]`, `p=0.0156`, `n=8`, MDE `0.720%`) — a small, statistically real regression (copy-0 `24.74M -> 25.18M`, median `+0.836%`).
   - **Paired instructions**: **`-0.066%`** (95% CI `[-0.557%..+2.495%]`, `p=0.2891`, `n=8`, MDE `1.490%`) — zero instruction regression.
2. **Runtime `RandomState` variance explains the apparent `+1.27M` ins jump**:
   5 consecutive runs of the **exact same `ab-pliron` binary** inside `target/heldout/src/rust-html-rewriter` retired `112.33M`, `111.83M`, `108.79M`, `108.86M`, and `108.25M` instructions (`4.08M` / `3.77%` spread).
3. **`PLIRON_LOOPALIGN=0` ruled out**: with `LOOPALIGN=0`, `popt_la0` vs `la0` still moved `6.973 -> 7.069 ms` (`+1.4%`), `23.68M -> 23.84M` cycles (`+0.7%`), `110.24M -> 111.01M` insns (`+0.7%`).
4. **Static diff** (`ab-pliron` vs `ab-popt1`): 247/1,487 functions changed, net **`-230` insns, `-174` unconditional `b`s, `-66` `nop`s**.
5. **Follow-up correction (`task_673466b223a0`)**: the `x28` vs `x27` split seen in `SelectorMatcher::exec_without_attrs` (`ab-pliron`, `ab-plbase_p0_`, `ab-plbase_p12_`, `ab-plbase_p36_`, `ab-plpopt1_p12_` chose `x28`; `ab-plpopt1_p0_` / `ab-popt1` / `ab-plpopt1_p48_` chose `x27`) is **not** `regalloc2` nondeterminism — it is a deterministic `PLIRON_PLACE_PHASE % 16` leak through `PLIRON_COST_NOPAD` (`PLIRON_PADJUMP=2` / `PLIRON_ALIGNFT=2` jump covers omitted from `pad_cum` in `vcode.rs`) into `PLIRON_IVSR=2`'s `ivsr::pick`. Full trace: `docs/history/2026-12-20-exec-without-attrs-determinism.md`.

### 7.2 `ctime-v3` compile-time, RSS, and code-size audit

The initial full 14-input `base` run hit background host load (e.g. `kernels` round 1 `6.21 s`, `b_spr%` `1083%`, `llvm_s` ~2x slower on `syn`/`aho-corasick`); a clean back-to-back check on the 5 largest crates isolates `PLIRON_PLACE_OPT=1` cleanly:

| crate | `b_llvm` (s) | `p_llvm` (s) | `b_pl` (s) | `p_pl` (s) | `p/b_pl` | `b_spr%` | `p_spr%` | `p/b_sz` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `regex-syntax` | `1.386` | `1.384` | `1.170` | `1.167` | `0.997` | `5.5` | `4.0` | `0.9986` |
| `syn` | `3.169` | `3.064` | `2.904` | `2.761` | `0.951` | `0.8` | `1.5` | `0.9989` |
| `aho-corasick` | `0.835` | `0.850` | `0.850` | `0.765` | `0.900` | `81.5` | `3.5` | `0.9970` |
| `regex-automata` | `2.489` | `2.536` | `3.485` | `3.444` | `0.988` | `4.4` | `4.4` | `0.9983` |
| `serde-derive` | `2.561` | `2.622` | `2.453` | `2.461` | `1.003` | `4.4` | `4.8` | `0.9986` |

- **5-crate geomeans**: `CMP 1.011x -> 0.973x`, `MEM 1.063x -> 1.065x`, `SIZ 1.099x -> 1.097x` (smaller on 5/5 big crates, `-0.11%..-0.30%`).
- **Full 14-crate geomeans**: `MEM 1.088x -> 1.088x`, `SIZ 1.189x -> 1.188x` (10 smaller, 2 wasm byte-identical: `kernels-wasm` `32,411 B`, `regex-wasm` `242,875 B`).
- **Verdict**: flip `PLIRON_PLACE_OPT` default-on (`=0` off switch). Zero compile-time penalty on low-spread inputs (`0.997x–1.003x`), smaller code size across big crates, and large wins on `pulldown-cmark` (`-3.0%` wall / `-2.1%` cyc), `regex` (`-2.2%` / `-0.9%`), `rust-compression` (`-1.2%` / `-1.4%`), and `rust-protobuf` (`-0.8%` / `-0.6%`) outweigh `rust-html-rewriter`'s `+0.80%` paired cycle loss.

### 7.3 Changes and dual-platform gate verification

- Flipped `PLIRON_PLACE_OPT` default-on in `pliron-cfg/src/lib.rs` (`DEFAULT_ON`) and `vendor/cranelift-codegen/src/machinst/placement.rs` (`!= Ok("0")`), removed the dead `if !improved { break; }` after `improved = true;`, and recorded the patch in `vendor/cranelift-codegen/PLIRON_PATCH.md`.
- **Two test expectations updated** (identical failures on both platforms, zero miscompiles):
  - `pliron-clif-opt/tests/place_merge.rs`: `PLIRON_PLACE_OPT` moves `[b8, b10]` behind `b4` (`freq 0.375 > 0.250`), strictly cutting expected taken transfers (`0.750 -> 0.625`) while overriding `PLIRON_PLACE_MERGE=5`'s isolated chain-walk ordering. Pinned `PLIRON_PLACE_OPT=0` for the isolated `PLACE_MERGE` assertions and added assertions covering default `PLIRON_PLACE_OPT` behavior (`ord[pos(8)-1] == 4`, `ord[pos(8)+1] == 10`).
  - `test.sh` (`t_slotpromlt`): pinned `PLIRON_PLACE_OPT=0` in `_ra_off`. On ARM64, `PLIRON_SPILLCSE=1` still drops `stur x1, [sp, #0x50]` (`-1`) in `walk`, but the `-4 B` shift exposes an unreachable `b 0xc30` after `b 0xc5c` before `0xc2c: nop; 0xc30: ldp` (`+1`), cancelling the global non-`nop` count (`1289 -> 1289` vs `1287 -> 1284` pinned off; x64 `1536 -> 1538`).
- **Dual-platform `harness/gate.py`**:
  - macOS ARM64 (`26e68216-dirty`): `159/161` ok, `corpus:std` `3,632 ok / 443 inconclusive / 0 fail`, `corpus:smoke` `3,802 ok / 353 inconclusive / 0 fail`; only failures were `place_merge` and `slotpromlt`, both passing after the test updates.
  - Linux x64 (`big-vps`, `26e68216-dirty`): `159/161` ok, `corpus:std` `4,798 ok / 629 inconclusive / 0 fail`; exact same 2 failures, both passing after the test updates. `/tmp/flip-gate` removed.
- **Left queued (not implemented here)**: `regex::dfa::Fsm::exec_byte` 3.3x reloads, `pulldown-cmark` `FirstPass::parse_line::{closure#0}` inlining, and the unreachable `b` emitted before loop-align `nop` observed in `slotprom_lt::walk`.
