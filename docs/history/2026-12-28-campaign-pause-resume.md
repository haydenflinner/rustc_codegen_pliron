# Campaign pause state — 2026-12-28 (resume here)

All five worker lanes wound down clean on 2026-12-28: no uncommitted
work, no unpushed commits, no scratch dirs. This note is the single
resumption point.

## Scorecard at pause

- Compile time: JIT/cached 3.6-4.1x faster than LLVM; cold-compile
  1.15-1.25x on fresh CI runners (Linux/Windows), ~1.03x macOS — the
  largest honest gap, now continuously CI-measured.
- aarch64 runtime: winning — popular-10 geomean 0.9788x, tourn N=64
  batch inference 0.94x LLVM (best-of-3), macOS cubecl card clean sweep.
- x86-64 runtime: mostly winning — ripgrep/rayon/sha2/gemm/reduce/pool
  faster; image 1.11x and tokio 1.06x remain, both fully attributed.
- wasm: ripgrep 0.878x, image 1.010x; httparse open (br_table/SWAR).
- Correctness: 4,433+4,435 burn tests zero-LLVM on two platforms; all 8
  harvested soundness bugs fixed with regression tests.
- Memory: lower everywhere measured. Binary size ~parity.

## Open hard-residue queue (priority order, with exact attributions)

1. Trunk conv egraph load-hoisting spill pressure — 46 NEON spills/iter
   in direct_conv2d_kernel_e_f32_acc_f32_nin_16_nout_16; design scoping:
   pin pure non-constant ops against sinking across intervening loop
   headers via open_scope_depth/dom_loops_entered in
   vendor/cranelift-codegen/src/egraph/{mod,elaborate}.rs, paired with
   opt-in PLIRON_A64_LOADSINK_POST (e963839a). Attribution:
   2026-12-28-tourn-n64-conv2d-attrib.md.
2. x86-64 image: filter_internal multi-slice countdown guards,
   lower_uwiden_low xmm_zero hoisting (lower.isle:5442-5444), popular-10
   verification of opt-in PLIRON_MINTRIP_STEP (1e9e26e4).
   Attribution: 2026-12-28-x64-twoaddr-accum-image-tokio-and-tourn-fixes.md.
3. tokio: Rx::pop hoisted pxor (v529) + duplicate [rbx+0x10] load,
   park_internal duplicate testq rcx. Same attribution doc.
4. PikeVM::search_imp bimodal CPU-SKU cliff (1.68-1.70x on some GitHub
   runner SKUs, 0.91-1.04x on others, platform-independent): SKU logging
   in parity-bench.yml, then A/B inline .text jump tables vs
   .rdata/.rodata + branch density (1.52x insns / 2.05x branches vs
   LLVM). Attribution: 2026-12-28-windows-ripgrep-attrib.md.
5. httparse wasm: small br_table chains + SWAR recovery.
6. Windows SIZ genus: 1,639 CoffTlsGetAddr gs:0x58 sites in cold pads of
   regex-automata (~42.6 KB).
7. Compile time: within-round idle in unroll/scopedfwd/vrp/dse/loadfwd3
   (helium-bigint's parked follow-ups; audit tables in
   2026-12-27-idle-pass-audit.md and 2026-12-27-residual-idle-audit.md),
   plus parked uninitcopy pair_slots optimization.
8. Known-pending env knobs: PLIRON_CARRYCMP, PLIRON_STEPSINK (documented
   in the env audit, 2026-12-28-env-audit-and-optin-sweeps.md).

## Infrastructure state

- GitHub Actions parity CI live on Linux x64 / Windows x64 / macOS
  arm64 (workflow_dispatch): .github/workflows/parity-bench.yml,
  docs/ci-benchmarking.md. No hardware PMUs on hosted VMs — big-vps
  remains authority for exact callgrind only.
- Env-gate audit is a permanent lint: pliron-cfg/tests/vendor_default_on.rs.
- Debug-invariance gate check (dbginv) permanent.
- Owner directives at pause: heavy compiles/benchmarks run remote-only
  (big-vps/Windows/CI), local Mac stays light; process de-emphasized,
  hard residue only.

## Burn upstream pitch

docs/cubecl-burn.md is the user-facing guide, verified across all 11
feature combinations; patches exported in docs/cubecl-burn/latest/.
Upstreaming the burn/cubecl/cubek patches is the natural next strategic
step — the position is strong (tourn inference 0.94x, JIT compile 3.6x+,
memory lower) but x86 image/tokio residue is still open.
