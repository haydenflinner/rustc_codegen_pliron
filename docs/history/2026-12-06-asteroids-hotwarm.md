# 2026-12-06: warm-leaf fan-in for rapier2d fixed-matrix constructors

The fixed-trip `core::array::from_fn` matrix constructor in rapier2d's
`SoftFemSystem::assemble_operator` was still an early-IR call. The decisive
`NeverShortCircuit::wrap_mut_1` closure scored `n=847 calls=13 warm=0/773
fp=9 cost=847 t=512`: all 13 calls are cold panic/bounds scaffolding, but
small wasm mode's loop bonus required at most two total calls. Waffle inlined
the helper too late for the caller's scalarization passes, so the fixed
matrices still crossed memory at the helper boundary.

`PLIRON_INLINE_HOTWARM=<m>` is the warm-leaf waiver. In small mode, a
loop-site callee may use the hot threshold when its warm calls fit the
leafish rule, its warm ops fit the existing loop-bonus budget, it carries at
least four floating-point arithmetic ops, and `size * distinct caller
functions <= m * base threshold`. Counting distinct caller functions, not
every constructor site, keeps one hot FEM caller from being priced as if its
fixed-size constructor closures were shared module-wide glue; the caller cap
still bounds the local paste.

The shape and fan-in bounds are evidence-driven, not decoration:

- the first unshaped `m=8` probe inlined the wrapper and reduced
  `assemble_operator`, but in the wasm kernel module it changed only
  `tokenize` (920 -> 714 bytes) and `--perturb=4 --best` timed that kernel
  4.245 -> 5.266 ms (+24.6%, range +24.0..+24.6; geomean 1.015). Requiring
  four floating-point arithmetic ops keeps the rapier constructor (`fp=9`)
  and excludes that parser glue;
- with the FP shape but loose `m=8`, the driver improved further while the
  module grew by about 60 KB through shared numeric helper collateral;
- tightening to `m=2` keeps the wrapper admission and essentially all of the
  driver win while the module is instead smaller than baseline.

Final driver evidence (`target/astdrv`, checksums identical, placement
medians):

- baseline: module 3,363,153 B, `assemble_operator` 11,804 B, 5,876 ops,
  656 memory ops (418 f32 / 123 i64), 19 calls; 56.129 ms
  (56.03..57.23), 1.189x LLVM's 47.206 ms;
- `PLIRON_INLINE_HOTWARM=2`: module 3,351,782 B (-11,371 B),
  `assemble_operator` 10,136 B, 5,048 ops, 523 memory ops (290 f32 /
  138 i64), 15 calls; 54.906 ms (54.58..54.95), 1.163x LLVM.

The wasm kernel module at `PLIRON_INLINE_HOTWARM=2` is byte-identical both
to the pre-flip reference and to a same-backend `PLIRON_INLINE_HOTWARM=0`
build (`153,223` bytes, sha256 `476361db77c48fafae192f84a51cef4f25bcd246
ef10bcfce7875d6b18f59aa3`), so no kernel can lose. The flip is therefore
default-on. This closes item 2 only as a partial: the driver is still about
1.16x LLVM, and the remaining `i64` memory traffic/control overhead says the
small matrices are not yet fully register-resident. The equal-shaped but
slightly faster `LEANCOST_PCT=35` probe remains a follow-on cost-model clue,
not a separate landed waiver.

Follow-on probe: `PLIRON_INLINE_LEANCOST_PCT=35` on top of the flipped
hotwarm waiver was not a further win. The combination kept
`assemble_operator` at 10,136 B and changed only 20 functions for +3,603 B of
net function-size churn and +2,587 B of total module growth
(3,351,782 -> 3,354,369 B); placement timing was 54.710 ms
against 54.630 ms for hotwarm alone in the same run, with LLVM 47.158 ms.
The older pct35-only artifact only looked faster because it independently
admitted the same `wrap_mut` constructor. Relaxing the lean/raw ratio from
30% to 35% is therefore rejected as redundant collateral, not flipped.
