# 2026-12-20: `OnTagNameExpr`, `miniz-oxide` `slice::fill(0)`, and `serde-json` `visit_map` under `G640`

Follow-up attribution to [`2026-12-20-inline-loopcomb.md`](2026-12-20-inline-loopcomb.md) (`5174be3e`, clean `origin/main`). No compiler code changed in this round — all three items were attributed (two with 3-line standalone repros) to determine the exact fix shape before cutting code.

---

## 1. `OnTagNameExpr::compile_expr` callee-side bloat (`selectors_vm`, `rust-html-rewriter`)

Across all `OnTagNameExpr` symbols in `target/heldout/*/rust-html-rewriter/release/benchmark`:
- **pliron:** **`12,400 B`** (30 symbols)
- **LLVM:** **`2,588 B`** (20 symbols)
- **Delta:** **`+9,812 B` (`4.79×`)**

**What the bloated code actually is.** Not a vtable-shim growth issue (which refuted in the prior round) — **95.6% (`9,376 B`) of the delta is four separate copies of `core::slice::ascii::[u8]::eq_ignore_ascii_case_chunks::<16>`**, each `2,320–2,368 B`:

| Symbol (abbreviated) | pliron | LLVM |
|---|---|---|
| `compile_expr::compiles0_0::call_once6vtable` | **2,368 B** | **76 B** (`bl compiles0_0` + dealloc + `eor w0, w0, #1`) |
| `Compilable::compiles0_0::call_once6vtable` | **2,352 B** | **72 B** (`bl compiles0_0` + dealloc) |
| `compile_expr::compiles0_0` | **2,336 B** | folded / absent |
| `Compilable::compiles0_0` | **2,320 B** | **356 B** (NEON 16B/iter loop) |
| `Compilable::compile` | 1,232 B | 920 B |

**Why each copy is `~2,320 B` (`6.5×` LLVM's `356 B`).** Reproduced in a 3-line standalone function `pub fn eq_ci(a: &[u8], b: &[u8]) -> bool { a.eq_ignore_ascii_case(b) }` (`_eq_ci` = **`2,304 B`**):
1. Right at the start of the CLIF pipeline (`jumpthread` → `unroll`), **`unroll` expands the fixed-trip-16 inner loop** of `eq_ignore_ascii_case_chunks::<16>` from **48 blocks / 315 insts** into **32 blocks / 1,176 insts** of straight-line scalar byte comparisons (`load.i8`, `iadd -65`, `icmp ult 26`, `ishl 5`, `bor`, ...).
2. Neither `slp` nor `slp2` packs those 16 scalar ASCII-fold + compare lanes into `i8x16`, and `loopvec` never sees a loop because `unroll` already flattened it.
3. The backend emits **32 scalar `ldrb` + 16× scalar ASCII-fold + spills** (`0xb0–0xc0 B` stack frame, 10 callee-saved registers) — **four times** across the two closures and two vtable shims.

By contrast, LLVM vectorizes `eq_ignore_ascii_case_chunks::<16>` into a tight NEON loop (`movi.16b`, `add.16b`, `cmhi.16b`, `and.16b`, `orr.16b`, `cmeq.16b`, `356 B` total in `Compilable::compiles0_0`) and keeps both vtable thunks out-of-line calling `bl 0x10002a408` (`72–76 B`).

**Fix shape (not yet implemented):**
- Primary lever (~8 KB on `OnTagNameExpr` alone, plus a runtime win on case-insensitive ASCII comparisons): stop `unroll` from destroying fixed-trip byte loops before `loopvec` (or teach `loopvec`/`slp` to vectorize `eq_ignore_ascii_case_chunks::<16>` directly to `i8x16`).
- Secondary lever (~1 KB once vectorized, larger if still unvectorized): share the `eq_ignore_ascii_case_chunks` body out-of-line across the closure/vtable wrappers instead of cloning it 4×.

---

## 2. `miniz-oxide` `CompressorOxide::reset` (`slice::fill(0)` wraparound guard)

Checked `origin/main` (`5174be3e`) first: **no** in-flight `slice::fill` or `loopidiom` work exists on `origin/main` (unclaimed).

In `miniz-oxide`, `CompressorOxide::reset` is **`608 B` pliron vs `180 B` LLVM (`+428 B`, `3.38×`)**. Disassembly shows:
- Two identical `ptr + 0x10000 < ptr` wraparound guards (`0x970..0xa14`, `0xa1c..0xab0`: `add x1, x30, #0x10, lsl #12; cmp x1, x30; b.lo`), each branching to a **vectorized + scalar `strh wzr` fallback fill loop**.
- A **3× duplicated epilogue** (`0xab0..0xb18`, `108 B`).

**Standalone repro.** `pub fn reset_u16(buf: &mut [u16; 32768]) { buf.fill(0); }` reproduces the exact `180 B` sequence (`_reset_u16`):
1. Lowering emits a pointer-equality loop with a wrapping `iadd`:
   ```
   v9 = iadd v0, 0x0001_0000
   block4(v10): brif (icmp eq v10, v9), block6, block5
   block5: store.i16 notrap 0, v10; v17 = iadd v10, 2; jump block4(v17)
   ```
2. `lower.rs` does not carry `inbounds`/`nuw` into `loopidiom` (`PLIRON_VFACTS` at `pliron-clif-lower/src/lower.rs:545` is default-off and not consulted by `loopidiom.rs`).
3. **`loopidiom::trips_ptr`** (`pliron-clif-opt/src/loopidiom.rs:1843-1853`, `(IntCC::NotEqual, false, false)`) therefore unconditionally emits `Pred::Cmp(IntCC::UnsignedGreaterThanOrEqual, v9, v0)` alongside `Pred::Aligned(v9 - v0, 2)` (which constant-folds to true for `0x10000`). The `uge` check survives as `add x30, x0, #0x10000; cmp x30, x0; b.hs` and forces the original loop to stay as a fallback.
4. **`loopvec` then runs after `loopidiom`** and vectorizes the **unreachable fallback loop** (`movi.16b v26, #0; str q26, [x11]`) plus a scalar `strh wzr` tail, inflating every fixed-size `slice::fill(0)` loop.

**Fix shape (not yet implemented):**
- Soundness-preserving primary fix: propagate `nuw`/`inbounds` provenance from LLVM/pliron GEP (or `vfacts`) onto `v9 = iadd v0, const` so `trips_ptr` can drop `Pred::Cmp(UnsignedGreaterThanOrEqual, end, p0)` when `end` cannot wrap. For `[u16; 32768]`, that collapses the guard + vectorized fallback + scalar tail to a bare `memset(ptr, 0, 0x10000)`.
- Orthogonal size guard: keep `loopvec` from vectorizing fallback loops already guarded by a `loopidiom` fast path (where the fallback can only run on wraparound/misalignment).

---

## 3. `serde-json` `visit_map` `848 → 6,880 B` under `PLIRON_INLINE_GROWTH=640` (timeboxed root cause)

Under `PLIRON_INLINE_GROWTH=640`, `serde-json` `.text` jumped `123,120 → 130,468 B` (`+7,348 B`), driven by `3map::visit_map` exploding **`848 → 6,880 B` (`+6,032 B`)**.

`PLIRON_REMARKS` comparison of `3map::visit_map` as caller and callee:

| Run | `3map::visit_map` size trace (ops) | `grown` trace | Key remark |
|---|---|---|---|
| `def` (`growth=1280`) | `465 → 968 → 997` | `18 → 0` | Rejects `ValueVisitor::deserialize_any` (`n=1861, cost=3381, t=640`) by `score`; as callee in `deserialize_map`, rejected (`n=997, cost=1617, t=745`) |
| `g640` (`growth=640`) | `465 → 2300 → 2663 → 3388 → 4015 → 4852 → 5392` | `18 → 381 → 544 → 0` | `ValueVisitor::deserialize_any` disappears from rejection list; `visit_str` rejected by `growth` at `size=2663, grown=381`; `inline2` enters at `4852` (`grown=0`) and exits at `5392` |

**Mechanism.** Look at the jumps where `grown` does **not** move:
- `465 → 2300` (**`+1,835` ops**, `grown` unchanged at `18`) — matches `ValueVisitor::deserialize_any` (**`n=1,861`** ops under `def`, which was rejected by `score` under `def` but inlined under `g640`).
- `2663 → 3388` (**`+725` ops**, `grown` unchanged at `381`).
- `4015 → 4852` and `4852 → 5392` (`inline2`, `grown=0`).

At **`pliron-ir-opt/src/inline.rs:3473-3501`** (and `3525-3529` for `grown += grow`), the `growth` cap and `grown` accounting are bypassed when **`free` (`single`-caller), `lean`, or `always_inline`** holds. (Similarly `score` is bypassed for `free`.) When tighter `growth=640` prevents another caller from inlining a large callee (`ValueVisitor::deserialize_any`), it can leave that callee with a single remaining caller (`3map::visit_map`), flipping it to `free` — which bypasses both `score` and `growth` and dumps ~1,861 ops straight into `3map::visit_map` with `grown=0`, leaving its remaining budget intact to absorb still more code (reaching `5,392` ops / `6,880 B`).

**Takeaway:** Tightening `PLIRON_INLINE_GROWTH` globally is unsafe while `free` single-caller promotion can dump an unbounded callee rejected elsewhere into the last surviving caller with zero `grown` charge. (`PLIRON_INLINE_GROWTH` remains at `1280`.) Note: `inline_remarks` only logs rejections, so confirming `free` vs `lean` vs `always_inline` on the exact accepted `deserialize_any` call requires a targeted `PLIRON_TRACE=pliron::inline` run if someone implements a guard (e.g., capping `free` absorption when a callee exceeds a size floor or charging `grown` on `free` inlines of callers that already have other hot sites).
