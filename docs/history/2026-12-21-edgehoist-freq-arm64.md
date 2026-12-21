# 2026-12-21: Critical-edge spill bug root cause (`PLIRON_EH_FREQ` default `0` on ARM64)

Base: `6a6a57aa` (macOS aarch64, release dylib).

## 1. Root cause

Not `regalloc2`, not Cranelift's block placement, and not degenerate empty
blocks from `step_ptr_backedge` or `ivscale` — it was **`PLIRON_EDGEHOIST`**
(`vendor/cranelift-codegen/src/machinst/vcode.rs:4360`).

`PLIRON_EDGEHOIST` (default-on) splices a move-only edge block's regalloc
edits ahead of its predecessor's conditional branch so they run on **both**
ways out. Commit `0d2c79e7` (2026-12-14) gated that hoist on `PLIRON_EH_FREQ=1`
(skip when the edge's static frequency is under half the branching block's)
**only for x86-64** (`crate::pliron_x64_target() as u8`), leaving **ARM64 at
`PLIRON_EH_FREQ=0`** with no `is_cold(e)` guard either.

Whenever a transform removed the last instruction from a cold exit edge block
(such as `PLIRON_IVSCALE=1` or `PLIRON_STEP_PTR_BACKEDGE=1` emptying
`block454` on `lz4_flex::count_same_bytes`), `EDGEHOIST` immediately hoisted
that cold exit's spill stores straight into the hot loop latch. Exact
`PLIRON_EH_TRACE=1` line on `HashTable4KKb0` with `PLIRON_IVSCALE=1`:

```text
EH b54 e=Block(86) h=MachLabel(87) inv=true n=5 local=1 :: b.lo label55 ; b label86 | ["p3i->stack7", "p11i->stack6", "p1i->stack8", "p16i->stack4", "p15i->stack5"]
```

All 5 cold-call spill stores (`stp x0, x3, [sp, #0x18]; stur x1, [sp, #0x10];
stp x14, x15, [sp, #0x28]`) landed inside hot `b54` before `b.hs 0x1000681d0`.

## 2. Fix

In `vendor/cranelift-codegen/src/machinst/vcode.rs` (item 175 in
`PLIRON_PATCH.md`):
- Default `PLIRON_EH_FREQ` to `1` on **all** targets (`=0` still restores the
  old behavior for bisection).
- Also treat `self.block_order.is_cold(e) && !self.block_order.is_cold(block)`
  as cold even if `block_freq` is absent.

Regression test: `pliron-clif-opt/tests/edgehoist_freq_arm64.rs` (fails with
`PLIRON_EH_FREQ=0` hoisting the exit moves into `block1`, passes with default
`1` keeping `; block1->block3`).

## 3. Measurements (macOS aarch64, release dylib)

### `appbench-ext` 5/5 (`--offline --rounds 5`)

| Workload | `EH_FREQ=0` (old ARM64) | **`EH_FREQ=1` (new default)** | `EH_FREQ=2` | `EH_FREQ=3` |
|---|---|---|---|---|
| `lz4_roundtrip` | `1.063x / 1.187x / 1.055x` | **`1.053x / 1.180x / 1.054x`** | `1.052x / 1.184x / 1.051x` | `1.068x / 1.185x / 1.071x` |
| `fft_f64` | `1.086x / 1.063x / 1.073x` | **`1.088x / 1.061x / 1.086x`** | `1.089x / 1.063x / 1.085x` | `1.070x / 1.063x / 1.067x` |
| `petgraph_alloc` | `1.097x / 1.148x / 1.077x` | **`1.094x / 1.137x / 1.074x`** | `1.101x / 1.143x / 1.098x` | `1.078x / 1.136x / 1.056x` |
| `bigint_modpow` (5r / 10r) | `1.005x / 1.062x / 1.001x` (`537.08M / 80.29M`) | `1.013x / 1.065x / 1.013x` (`537.15M / 80.07M`) | `1.005x / 1.062x / 1.008x` | `1.014x / 1.063x / 1.019x` |
| `chacha_arx` | `0.989x / 1.012x / 0.992x` | `0.988x / 1.012x / 0.991x` | `0.990x / 1.012x / 0.989x` | `0.987x / 1.012x / 0.989x` |
| **GEOMEAN (5)** | `1.047x / 1.093x / 1.039x` | **`1.046x / 1.090x / 1.043x`** | `1.046x / 1.091x / 1.045x` | `1.043x / 1.090x / 1.040x` |

With `PLIRON_IVSCALE=1` + `PLIRON_EH_FREQ=1`, all 3 cold-call spills vanish
from `count_same_bytes`, `lsl x19, x10, #3` is gone, and `lz4_roundtrip` drops
to **`1.031x` wall / `1.180x` ins / `1.033x` cyc** (vs `1.048x / 1.268x /
1.045x` under `EH_FREQ=0`).

### `heldout` 8/8 (`ab.py`, 5 rounds; `rust-html-rewriter` 10-round follow-up)

| Program | `EH_FREQ=1` wall | `EH_FREQ=1` ins | `EH_FREQ=1` cyc | `EH_FREQ=3` ins |
|---|---:|---:|---:|---:|
| `blake3-scalar` | `0.998x` | `1.002x` | `0.982x` | `1.002x` |
| `blind-sig` | `0.993x` | `1.000x` | `1.001x` | `1.001x` |
| **`pulldown-cmark`** | `0.999x` | **`0.988x` (`-0.84M`)** | **`0.905x`** | `0.992x` |
| **`regex`** | **`0.980x`** | **`0.997x`** | `1.006x` | `0.998x` |
| **`rust-compression`** | **`0.952x`** | **`0.999x`** | **`0.955x`** | `1.000x` |
| **`rust-html-rewriter` (5r / 10r)** | `1.019x` / `1.008x` | `1.008x` / **`0.993x` (`-0.81M`)** | `1.004x` / `1.010x` | `1.012x` |
| **`rust-json`** | **`0.956x`** | `1.000x` | `0.992x` | `1.001x` |
| `rust-protobuf` | `1.011x` | `1.000x` | `1.006x` | `1.002x` |

`PLIRON_EH_FREQ=1` beats `=3` on `pulldown-cmark`, `regex`,
`rust-compression`, `rust-html-rewriter`, `rust-json`, `rust-protobuf`, and
`lz4_roundtrip`, and matches x86-64's existing default.

## 4. Pattern ledger: target-asymmetric knob defaults

This bug was not in any algorithm — it lived in a config table
(`pliron_mode("PLIRON_EH_FREQ", crate::pliron_x64_target() as u8)`), leaving
x86-64 at `1` and ARM64 silently at `0`. Same bug genus as `EDGEMERGE`'s
merge-key soundness omission (`be3445d4`): state that should be uniform
silently varying.

**Audit of remaining target-conditional knob defaults in `vendor/cranelift-codegen/src/` (completed 2026-12-20 at `70589a7d`):**

| Site | Knob / Guard | What it does / origin | ARM64 status |
|---|---|---|---|
| `machinst/vcode.rs:4489` | `PLIRON_EH_FREQ` (fixed in `3b43fd02`) | Edge-hoist cold-edge frequency gating | **Was wrong-untested** (ARM64 defaulted to `0`, hoisting cold spills into hot loops); now `1` on all targets |
| `context.rs:494` | `PLIRON_X64_ADDRPARAM` (`pliron_x64_target() as u8`) | Undoes `paramsink` when every incoming edge computes `base + (index << k)` solely for load/store addresses (`bba44739`, patch #183; `flate2_deflate` `1.0215x -> 1.0048x` ins on Linux, `1.061x -> 1.013x` wall on Windows) | **Safe / redundant guard** — call site `context.rs:333` is inside `Architecture::X86_64`, so ARM64 never executes it (passing `=1` on ARM64 is a no-op). Missed *perf* evaluation opportunity on ARM64 (`[base, index, lsl #scale]`), not a correctness bug |
| `isa/x64/abi.rs:1595` | `PLIRON_X64_TAILLEAF` (`pliron_x64_target() && !PLIRON_TARGET_WINDOWS`) | Skips 8-byte alignment pad on frameless `TailOnly` functions with `total == 0` (`78c216e7` / `3d82c25d`, patch #184; Linux `syn_parse` `1.0664x -> 1.0495x` ins; excluded on Windows where 10 tables never resolved a win) | **Strictly x64-only ABI file** — ARM64 uses `isa/aarch64/abi.rs` (16-byte SP, no pushed return address on entry). Real asymmetry is Linux x64 vs Windows x64, explicitly measured; `PLIRON_TARGET_WINDOWS` is reset unconditionally per call in `Context::optimize` (`context.rs:297`) |
| `opts.rs:400` | `PLIRON_MASKZX` (`pliron_x64_knob`) | Zero-extend mask fold in egraph (`lib.rs:120` notes it applies to ARM64 and wasm too) | **Measurement-scope asymmetry** (not a bug): runs on all targets, default on only for x64 |
| `context.rs:219, 332, 8344` | `PLIRON_NULLSEL`, `PLIRON_X64_MULHILO`, `PLIRON_SW_SRET` (`pliron_x64_knob`) | x64-measured rewrites / shrink-wrap sret | **Safe / guarded** — all three call sites are explicitly guarded by `Architecture::X86_64` |

No other target-asymmetric correctness bug like `PLIRON_EH_FREQ` was found in `vendor/cranelift-codegen/src/`.

## 5. `PLIRON_IVSCALE=1` re-evaluation (post-`0082d849`)

With `PLIRON_EH_FREQ=1` on ARM64, `PLIRON_IVSCALE=1` cleanly eliminates
`lsl x19, x10, #3` from `lz4_flex::count_same_bytes` with zero loop spills
(superseding `step_ptr_backedge`, which only existed to let `exit_sink` sink
that same shift and fought `ivrefold`):

- **`appbench-ext` 5/5:** `lz4_roundtrip` **`1.016x / 1.180x / 1.018x` ->
  `0.996x / 1.178x / 0.995x`** (beats LLVM on both wall clock and cycles!);
  geomean `1.024x / 1.089x / 1.031x` -> `1.027x / 1.089x / 1.030x`. Only
  `HashTable4K` (`478 -> 478` insns) and `HashTable4KU16` (`496 -> 494` insns)
  changed.
- **`heldout` 8/8:** `7/8` exact disasm `SAME`; `rust-compression`
  (`brotli::enc`) changed `6` functions (`FindAllMatchesH10` `591 -> 589`
  insns), `56.22 -> 56.26M` ins, **`15.99 -> 15.91M` (`0.995x`) cyc** in 10r.
- **`big-vps` `std` corpus (`PLIRON_VERIFY=full`):** `5,427 fns in 23.45s` —
  **`4,798 ok, 629 inconclusive, 0 bad, 0 panic`**.

Flipped `PLIRON_IVSCALE` into `DEFAULT_ON` in `pliron-cfg/src/lib.rs`.
Remaining `lz4_flex` gaps (G4-G6 + `count_same_bytes`'s `add x8, x6, x21` and
pre-increment `cmp x21, x7; b.hs; mov x21, x9` = 9 vs LLVM 7 insns/iter):
`MAX_DISTANCE` `ccmp` fusion, `backtrack_match` double bounds check, and
small literal copy.

## 6. Cross-lane check: `regex::dfa::Fsm::exec_byte` reloads (`task_33a364302f47`)

Checked at `0645558d` whether `PLIRON_EH_FREQ=1` (`3b43fd02`) resolved the
`exec_byte` `sp_ld=32 / sp_st=22` gap noted in
`docs/history/2026-12-20-ins-wall-paradox-attribution.md`: it did **not**.
`exec_byte` (`586` insns, `sp_ld=32`, `sp_st=22`), `cached_state` (`440`
insns), and `follow_epsilons` (`176` insns) are identical under `EH_FREQ=1`
and `EH_FREQ=0` (12 of the `+22` `sp_ld` gap are 2 extra tail-duplicated
epilogues, 4 `sp_ld` + 14 byte/half stores are an un-SROA'd 6-byte local at
`[sp]..[sp+0x14]`, and ~10 vs 4 are real `regalloc2` spills). `EH_FREQ=1`'s
`pulldown-cmark` (`-0.86M` ins, `1.040x -> 1.017x` wall) and `regex`
(`-0.09M` ins, `0.982x -> 0.975x` wall) gains come from other functions. Full
re-verification: Section 8 of
`docs/history/2026-12-20-ins-wall-paradox-attribution.md`.
