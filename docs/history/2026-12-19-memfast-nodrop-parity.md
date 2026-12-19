# 2026-12-19 — `PLIRON_MEMFAST_NODROP`, `jumpthread` & `Operation` audits, and full parity run

## Summary

- Landed `PLIRON_MEMFAST_NODROP` (`bcc0e776` default-off, `93db402c` default-on):
  skips `self.small_fn` runtime-size `memcpy`/`memmove` expansion inside
  `drop_glue` (`crate::inline::is_drop_glue_sym(&s)`) and `4Drop4drop` bodies
  while keeping `self.cycles` expansion on (`pliron-clif-lower/src/lower.rs`).
- Verified `PLIRON_PROFILE=release python3 harness/gate.py` on `93db402c`:
  **159/159 passed (`771.6s`)**.
- Ran a fresh full-board `python3 harness/parity.py` on `93db402c`
  (`aarch64-apple-darwin`, 15m12s, exit 0): **Overall 100** (vs `98` on
  2026-12-08 `1c21e5bf`), with **MEM 76 → 82** (`1.400x → 1.276x`),
  **SIZ 79 → 89** (`1.337x → 1.157x`), **CMP 100 → 105** (`0.997x → 0.934x`),
  **STK 98 → 102** (`1.022x → 0.976x`), and **SPD 106** (`0.919x`; native
  `0.904`, wasm `0.935`, single-layout run on load).

## Lever 1: `PLIRON_MEMFAST_NODROP` and `jumpthread` attribution

- **`PLIRON_MEMFAST_SMALLFN=0` attribution (`regex-syntax`)**:
  almost all remaining `small_fn` bytes (`6,016 B` after `PLIRON_MEMFAST_NOCOLD`)
  were monomorphized `drop_glue::<vec::drain::Drain<T>>` /
  `<vec::drain::Drain<T> as Drop>::drop` (`-288..-352 B` each), plus
  `String::write_str` (`-704 B`), `ClassBytes::symmetric_difference` (`-336 B`),
  and `ClassUnicode::symmetric_difference` (`-336 B`).
- **`PLIRON_MEMFAST_NODROP=1` impact** (off switch: `PLIRON_MEMFAST_NODROP=0`):
  - `regex-syntax`: `369,116 -> 365,868 B` (**`-3,248 B`**, 54% of the remaining
    `MEMFAST_SMALLFN` delta)
  - `kernels`: `52,861 B` (`+0 B`)
  - `syn`: `1,068,571 B` (`+0 B`)
  - `kernels-wasm`: `51,391 B` (`+0 B`)
  - `regex-wasm`: `453,121 B` (`+0 B`)
- **`PLIRON_JUMPTHREAD=0` `nm` attribution (not cold-gatable)**:
  - `kernels` (`-1,144 B` total): top movers are `nbody::advance` (`-1,072 B`,
    `1696 -> 624`), `k_sortw` (`-688 B`), `ipnsort` (`-672 B`),
    `small_sort_general` (`-496 B`), `k_contains_rng` (`-272 B`), `k_iterw`
    (`-240 B`), `repeat` (`-192 B`), `k_matmul_prep` (`-176 B`), and `sieve`
    (`-160 B`) — all hot loops.
  - `regex-syntax` (`-4,608 B` total): top movers are `hir::class_chars`
    (`-2,016 B`, `3584 -> 1568`), `Translator::visit_*` (`-1,008 B`),
    `Seq::optimize_by_preference` (`-608 B`), `Parser::pop_group` (`-608 B`),
    `HeapVisitor::visit` (`-544 B`), and `Seq::cross_forward` (`-528 B`) — all
    hot parser/HIR functions, not cold blocks.

## Lever 2: `vendor/pliron` `Operation` layout audit (deferred)

- `vendor/pliron/src/operation.rs::Operation` holds `self_ptr` (`16 B`),
  `concrete_op` (`ConcreteOpInfo`, `24 B`, duplicated in `ctx.op_kind`),
  4×`OpSpan` (`results`, `operands`, `successors`, `regions`: `32 B`),
  `block_links` (`16 B`), `attributes: AttributeDict` (`SmallMap<Identifier,
  AttrInstId, 1>`, ~`48 B` because `Identifier(Cow<'static, str>)` is `24 B`),
  and `loc: CompactLoc` (`16 B`) — ~`168–176 B`/slot.
- Interning `Identifier` as `u32` and removing duplicated `concrete_op` could
  cut `Operation` ~`168 -> ~104 B` (`-38%`), saving roughly `15–25 MiB` across
  8 in-flight CGUs on `regex-syntax`/`syn`.
- With `syn` already at `1.150x` (`688.0` vs `598.1 MiB`), this cross-repo
  `vendor/pliron` refactor is deferred to its own dedicated task.
- On 16-CGU `syn` with `PLIRON_LTO_Z=2`, peak footprint (`603 MiB`) occurs
  inside IR-opt (`t=3107ms`), not native `lower_clif` phase B.

## Full-board `harness/parity.py` — 2026-12-19, `93db402c`, `aarch64-apple-darwin`

**Parity card: 100 overall** (COR carried from 2026-12-08 20/20 `crates.py` =
`100`; weighted mean with COR is `(30*106+15*105+10*82+10*89+15*102+20*100)/100
= 99.95`, without COR `7995/80 = 99.94`).

| category | weight | pliron/LLVM | rating | from |
|---|---:|---:|---:|---|
| SPD runtime speed | 30 | 0.919 | 106 | native 0.904 · wasm 0.935 |
| CMP compile time | 15 | 0.934 | 105 | 5 inputs |
| MEM compile memory | 10 | 1.276 | 82 | peak RSS, 5 inputs |
| SIZ code size | 10 | 1.157 | 89 | machine code, 5 inputs + wasm module 1.27 |
| STK stack frames | 15 | 0.976 | 102 | regex-syntax, 339 shared fns |
| COR correctness | 20 | 1.000 | 100 | carried from 2026-12-08 20/20 `crates.py` |

### `ctime.py` (release, median of 3)

| input | LLVM (s / MiB / B) | pliron (s / MiB / B) | ratio (CMP / MEM / SIZ) |
|---|---|---|---|
| `kernels` | 0.350 / 149.5 / 29,260 | 0.376 / 189.7 / 37,884 | 1.077 / 1.269 / 1.295 |
| `kernels-wasm` | 0.438 / 129.3 / 26,827 | 0.339 / 164.2 / 33,125 | 0.774 / 1.269 / 1.235 |
| `regex-syntax` | 1.162 / 289.2 / 224,792 | 1.147 / 403.3 / 278,528 | 0.987 / 1.394 / 1.239 |
| `regex-wasm` | 2.099 / 253.7 / 207,914 | 1.652 / 332.5 / 243,061 | 0.787 / 1.311 / 1.169 |
| `syn` | 2.644 / 598.1 / 1,005,456 | 2.900 / 688.0 / 820,984 | 1.097 / 1.150 / 0.817 |

Wasm bench module size: `1.27` (`120 KiB` vs `95 KiB` LLVM, down from `1.57`).
Stack frames (`regex-syntax`, 339 shared fns): `48,112 B` vs `49,312 B` LLVM
(`0.976x`).

### Native runtime (19 kernels, geomean `0.904`)

| kernel | LLVM | pliron | pliron/LLVM |
|---|---:|---:|---|
| arrayvec | 3.950 ms | 3.710 ms | 0.939 ◄ faster |
| chars_alpha | 1.468 ms | 1.958 ms | 1.333 ▲ slower |
| chars_ascii | 1.559 ms | 0.841 ms | 0.539 ◄ faster |
| chars_mixed | 10.963 ms | 11.479 ms | 1.047 ▲ slower |
| contains_rng | 1.550 ms | 1.198 ms | 0.773 ◄ faster |
| eqbug | 0.080 ms | 0.093 ms | 1.158 ▲ slower |
| fib | 10.292 ms | 9.145 ms | 0.888 ◄ faster |
| hashmap | 38.632 ms | 40.355 ms | 1.045 ▲ slower |
| hmget | 8.227 ms | 7.172 ms | 0.872 ◄ faster |
| iterw | 14.142 ms | 8.522 ms | 0.603 ◄ faster |
| matmul | 6.080 ms | 6.124 ms | 1.007 |
| nbody | 82.270 ms | 69.338 ms | 0.843 ◄ faster |
| parse_only | 260.911 ms | 285.880 ms | 1.096 ▲ slower |
| sieve | 8.573 ms | 8.488 ms | 0.990 |
| sortw | 4.886 ms | 5.182 ms | 1.060 ▲ slower |
| strwork | 10.109 ms | 10.233 ms | 1.012 |
| tokenize | 4.157 ms | 3.230 ms | 0.777 ◄ faster |
| varint | 4.576 ms | 4.467 ms | 0.976 |
| varint_postcard | 4.166 ms | 2.622 ms | 0.629 ◄ faster |

### Wasm runtime (16 kernels, geomean `0.935`)

| kernel | LLVM | pliron | pliron/LLVM |
|---|---:|---:|---|
| chars_alpha | 3.682 ms | 3.810 ms | 1.067 ▲ slower |
| chars_ascii | 1.672 ms | 1.676 ms | 1.000 |
| chars_mixed | 13.294 ms | 13.369 ms | 1.005 |
| contains_rng | 3.517 ms | 3.988 ms | 1.136 ▲ slower |
| eqbug | 0.099 ms | 0.097 ms | 0.991 |
| fib | 6.764 ms | 6.271 ms | 0.931 ◄ faster |
| hashmap | 48.108 ms | 49.581 ms | 1.037 ▲ slower |
| hmget | 8.194 ms | 8.212 ms | 0.989 |
| iterw | 46.965 ms | 36.443 ms | 0.775 ◄ faster |
| matmul | 21.759 ms | 10.379 ms | 0.478 ◄ faster |
| nbody | 60.133 ms | 60.462 ms | 1.006 |
| parse_only | 272.311 ms | 260.658 ms | 0.962 ◄ faster |
| sieve | 9.943 ms | 10.510 ms | 1.054 ▲ slower |
| sortw | 4.367 ms | 4.234 ms | 0.971 |
| strwork | 12.623 ms | 14.930 ms | 1.183 ▲ slower |
| tokenize | 5.476 ms | 3.715 ms | 0.679 ◄ faster |

Note: `parity.py`'s wasm run is single-layout `bench/wasm/run.sh` (without
`--perturb`), and the native run executes alongside host background load.
Earlier Round 1 (`--perturb=4`) and Round 2 (`--perturb=8`) runs verified no
kernel regression from `CONSTINTER`, `WASM_NOREALIGN`, or `WASM_STKORDER`.
