# 2026-12-06: warm-leaf fan-in for rapier2d fixed-matrix constructors

The fixed-trip `core::array::from_fn` matrix constructor in rapier2d's
`SoftFemSystem::assemble_operator` was still an early-IR call. The decisive
`NeverShortCircuit::wrap_mut_1` closure scored `n=847 calls=13 warm=0/773
fp=9 cost=847 t=512`: all 13 calls are cold panic/bounds scaffolding, but
small wasm mode's loop bonus required at most two total calls. Waffle inlined
the helper too late for the caller's scalarization passes, so the fixed
matrices still crossed memory at the helper boundary.

`PLIRON_INLINE_HOTWARM=<m>` is the opt-in waiver. In small mode, a loop-site
callee whose warm calls fit the leafish rule and whose warm ops fit the
existing loop-bonus budget may use the hot threshold when `size * distinct
caller functions <= m * base threshold`. Counting distinct caller functions,
not every constructor site, keeps one hot FEM caller from being priced as if
its fixed-size constructor closures were shared module-wide glue; the caller
cap still bounds the local paste. At `m=8` the wrapper inlines.

Driver evidence (`target/astdrv`, checksums identical, placement medians):

- baseline: module 3,363,153 B, `assemble_operator` 11,804 B, 5,876 ops,
  656 memory ops (418 f32 / 123 i64), 19 calls; 56.188 ms
  (55.84..56.33), 1.182x LLVM's 47.534 ms;
- `PLIRON_INLINE_HOTWARM=8`: module 3,320,006 B (-43,147 B),
  `assemble_operator` 10,071 B, 5,001 ops, 518 memory ops (282 f32 /
  144 i64), 15 calls; 55.825 ms (55.74..56.61), 1.174x LLVM.

The gain is small but repeatable across the evening's interleaved runs; the
larger `PLIRON_INLINE_LEANCOST_PCT=35` probe remains faster (~54.6-54.9 ms),
so this does not close the residual memory-shuffle gap. Exploratory broader
waivers were rejected: an FP-only unrestricted warm waiver added about 145 KB
of module collateral, and `PLIRON_MEMCPYOPT2` after phisimp did not change
`assemble_operator` while adding module size. The hotwarm knob is therefore
opt-in; before any default flip, build and measure the wasm kernels with the
usual no-kernel-loses rule.
