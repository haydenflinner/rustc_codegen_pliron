# 2026-12-20: `PLIRON_LOOPVEC_BAND1` + `PLIRON_UNROLL_KEEP_VEC` (default-off)

Two opt-in default-off mechanisms that collapse Rust's fixed-trip-16
`eq_ignore_ascii_case_chunks::<16>` scalar-unroll bloat into 128-bit SIMD:

1. **`PLIRON_LOOPVEC_BAND1=1`** (`pliron-clif-opt/src/loopvec.rs`):
   - `Reduc::post_mask: Option<i64>` lets `upd_decomp` see through
     `band(acc, K)` masking on `Opcode::Band` reductions (`acc &= cond` on
     Rust `bool`). By bitwise independence and associativity,
     `((init & K) & d0) & K & d1 ... == (init & d0 & d1 & ...) & K`. The inner
     masked value is rejected if it escapes to any other instruction inside or
     outside the loop body; the mask applies once in the scalar reduction
     epilogue.
   - For `r.op == Opcode::Band && r.post_mask == Some(1)`, the reduction delta
     check accepts `masks.contains(&d)` (an `icmp` producing `{0, 0xFF}`), which
     is sound because `0xFF & 1 == 1` and `0x00 & 1 == 0`.
   - `plan_with_band1` retries `plan(..., 1)` when `plan(..., UNROLL)` returns
     `None`, keeping the plan only when a `post_mask == Some(1)` reduction
     exists. The `unroll == 1` branch skips both the
     `rem: early exit or reduction` bail and the aarch64 half-width downshift
     for `band1_full` loops (keeping full 128-bit `i8x16`).
   - Fixed a latent omission in `exit_bare`'s `ok_arg` check (gated on
     `PLIRON_LOOPVEC_BAND1=1`): values defined inside `xb` itself (`db == xb`)
     were rejected by `!dt.block_dominates(db, entry_blk)` even though
     `apply()` already clones `xb_local` (`cmap`) and the forward-cone check
     already handles `db == t`. Allowing `db == xb` lets post-tested exact-16
     loops use `full_floor = true` (`iters >= 16`, `nmv = iters & -16`,
     exit-skip when `rem == 0`).
   - Made `loopvec::plan` take `&Function` (moving `dfg.immediates.push(rev_mask)`
     from `plan` to `run` via `Plan::has_rev`) so read-only capability queries
     do not mutate constant pools.

2. **`PLIRON_UNROLL_KEEP_VEC=1`** (`pliron-clif-opt/src/{loopvec,unroll,pipeline}.rs`):
   - Public query interface on `loopvec`:
     - `VecProbe<'a>` (holds `noalias`, `fname`, `cmp64`, `x64`, `wc`,
       `defer_pre_egraph`).
     - `loopvec::wants_loop(func, cfg, dt, header, probe) -> bool` — exact
       read-only wrapper over `plan_with_band1`, shared with `loopvec::run`.
     - `loopvec::may_vectorize(func, body) -> bool` — conservative pre-`egraph`
       deferral predicate for `s_unroll` (small call-free, non-atomic, `notrap`
       loops with at least one non-stack-slot scalar load/store ≤ 64 bits and
       no stack-slot stores, preserving early unrolling for fixed-size stack
       arrays like `md5`'s `[u32; 16]`).
   - Added `unroll::run_opts_probe` and `unroll::run_late_probe` (preserving
     existing `run`/`run_with`/`run_opts`/`run_late` signatures).
   - Wired through `pipeline.rs` (`s_unroll` sets `defer_pre_egraph: true`;
     `s_unroll2` and `s_unroll3` query exact `wants_loop` only).

## Why `defer_pre_egraph` is needed at `s_unroll`

On `eq_ci`, `s_unroll` runs right after `jumpthread`/`constbr` — 12 passes
before `s_loopvec`. At that point the inner loop has:

- single-pred block params on `block54(v138, v285)`, `block61(v160)`, and
  `block64(v177)` (so `loopidiom::param_kinds` sees `Param::Other` instead of
  `Step(1)`),
- `imul v337, 1` and `imul v162, 32` (not yet folded by `clifpeep`/`egraph`),
- `select(icmp uge x, 65, icmp ule x, 90, 0)` (not yet range-folded by
  `egraph`).

`may_vectorize` defers those loops at `s_unroll` without duplicating `clifpeep`
or `egraph` inside `loopvec`, while `s_unroll2`/`s_unroll3` use exact
`wants_loop`.

## Measurements (macOS aarch64, `target/fast`)

### Standalone `eq_ci(a: &[u8], b: &[u8]) -> bool`

| Side | Bytes | Insns | NEON ops |
|---|---:|---:|---:|
| LLVM | 300 B | 75 | 26 |
| `pliron` default | 2,308 B | 577 | 0 |
| `PLIRON_LOOPVEC_BAND1=1 PLIRON_UNROLL_KEEP_VEC=1` | **480 B** | **120** | **44** |

`-1,828 B` (`-79.2%`, `4.81×` smaller). Both `block56` and `block68` vectorize
to `16xi8` (`sub.16b`/`cmhi.16b`/`and.16b`/`orr.16b`/`cmeq.16b`). Runtime test
passed across lengths `0..100`, mismatch at every byte offset (including exact
16-byte inputs), and non-ASCII boundary bytes (`0x00`, `0x40`, `0x41`, `0x5A`,
`0x5B`, `0x60`, `0x61`, `0x7A`, `0x7B`, `0x80`, `0xC0`, `0xE0`, `0xFF`).

### `rust-html-rewriter` (`OnTagNameExpr`, 5 interleaved rounds via `ab.py`)

| Metric | `pliron` default | `BAND1=1 KEEP_VEC=1` | Delta |
|---|---:|---:|---:|
| 4-copy `OnTagNameExpr` | 9,376 B (`2368+2352+2336+2320`) | **2,432 B** (`624+624+608+576`) | **−6,944 B (−74.1%, 3.86×)** |
| All 30 `OnTagNameExpr` syms | 12,400 B | **5,408 B** | **−6,992 B (−56.4%)** |
| Binary `__TEXT` | 1,048,576 B | **1,032,192 B** | **−16,384 B (1 page)** |
| Retired instructions | 111.61 M | **110.18 M** | **−1.43 M (0.987×)** |
| Wall median / min | 5.197 / 5.174 ms | 5.241 / 4.987 ms | 1.009× / 0.964× |
| Cycles / IPC | 25.67 M / 4.35 | 25.78 M / 4.27 | 1.004× |

For reference, LLVM's 4-copy `OnTagNameExpr` cluster was measured earlier at
2,588 B (`docs/history/2026-12-20-siz-callees-and-visit-map.md`).

## Verification

- Added `pliron-clif-opt/tests/loopvec_band1.rs` (4 tests, including
  `diffcheck::check` equivalence on exact-16 `band(band(acc, 1), icmp eq)`,
  escaped mask rejection, non-1 mask rejection, and `may_vectorize` acceptance/
  rejection): all passed alongside `loopvec_zip` and
  `no_hardcoded_pointer_type` (8/8).
- `big-vps` `PLIRON_VERIFY=full PLIRON_LOOPVEC_BAND1=1 PLIRON_UNROLL_KEEP_VEC=1`
  corpus replay: `smoke` 3,949 ok / 380 inconclusive / 0 fail (`4,329 fns`),
  `std` 265 ok / 45 inconclusive / 0 fail (`310 fns`).
- Local `PLIRON_PROFILE=fast python3 harness/gate.py --only unit,unit:waffle,wasm_smoke,loopvec,unroll`:
  `passed — 6 jobs in 174.1s` (`unit:waffle`, `unroll`, `loopvec`, `wasm_smoke`, `unit`).
- Both knobs remain **default-off** per repo policy.
- Follow-ups before flipping `PLIRON_UNROLL_KEEP_VEC` to `DEFAULT_ON`: see
  flip-evaluation sweep below. Also note `eq_ci` emits a 4-step
  `ext.16b`+`and.16b` horizontal reduction (480 B vs LLVM's 300 B); `uminv.16b`
  would tighten that further.

---

## Flip-evaluation sweep (`msg_729a0a47862c`)

Verdict: **flip `PLIRON_LOOPVEC_BAND1` into `DEFAULT_ON`; HOLD
`PLIRON_UNROLL_KEEP_VEC` default-off.**

### 1. `ctime-v3` (14/14 inputs, native + wasm, `target/fast`, `--runs 1`)

| Input | `def B` | `BAND1=1` | `KEEP_VEC=1` | Both |
|---|---:|---:|---:|---:|
| `kernels` | 37,660 | −128 | **−1,008** | −1,136 |
| `kernels-wasm` | 32,457 | +0 | +0 | +0 |
| `regex-syntax` | 263,072 | +96 | +0 | +96 |
| `regex-wasm` | 243,978 | +0 | +0 | +0 |
| `syn` | 754,044 | +0 | +0 | +0 |
| `aho-corasick` | 161,840 | +656 | +0 | +656 |
| `regex-automata` | 693,710 | +204 | **−576** | −372 |
| `gimli` | 53,012 | +0 | +0 | +0 |
| `serde-derive` | 1,830,512 | +0 | +0 | +0 |
| `serde-json` | 89,408 | +0 | +0 | +0 |
| `miniz-oxide` | 56,512 | +0 | +0 | +0 |
| `num-bigint` | 175,072 | +128 | +0 | +128 |
| `unicode-norm` | 4,612 | +0 | +0 | +0 |
| `futures-util` | 4,492 | +0 | +0 | +0 |
| **TOTAL (14/14)** | **4,400,381** | **+956** | **−1,584** | **−628** |

`aho-corasick` `+656 B` attribution: 8 changed symbols, dominated by
`SlimNeon<1..4>` (`+144`, `+128`, `+176`, `+128 B` = `+576 B`), plus two
`quicksort` instantiations (`+32 B` each), `RabinKarp::find_at` (`+16 B`), and
`AhoCorasick::min_pattern_len` (`−16 B`). Those are existing vectorized loops
gaining `exit_bare` fast-exit clones from the `db == xb` fix (not `band1`
reductions).

### 2. `appbench-ext` (5/5 apps, macOS, 5 rounds, all checksums `OK`)

| Config | Geomean wall | Geomean ins | Geomean cyc | `chacha_arx` ins |
|---|---:|---:|---:|---:|
| `def` | 1.071× | 1.111× | 1.054× | 1.012× |
| `BAND1=1` | **1.052×** | 1.111× | **1.050×** | 1.012× |
| `KEEP_VEC=1` | 1.062× | 1.111× | 1.051× | 1.012× |
| Both | 1.064× | 1.111× | 1.054× | 1.012× |

### 3. `heldout` (8/8 apps, macOS, 7 rounds, ratios vs `pliron`)

| App | `BAND1=1` id (ms / ins / cyc) | `KEEP_VEC=1` id (ms / ins / cyc) | Both id (ms / ins / cyc) |
|---|---|---|---|
| `blake3-scalar` | IDENT (0.997 / 1.001 / 1.025) | IDENT (1.000 / 1.001 / 1.020) | IDENT (1.000 / 1.004 / 1.017) |
| `blind-sig` | DIFF (0.992 / 1.001 / 0.984) | DIFF (0.997 / 1.002 / 0.991) | DIFF (0.989 / 1.002 / 1.037) |
| `pulldown-cmark` | DIFF (1.004 / 1.001 / 1.006) | DIFF (1.002 / 1.001 / 1.015) | DIFF (0.999 / 1.001 / 1.021) |
| `regex` | DIFF (0.992 / 1.000 / 0.999) | DIFF (0.988 / 0.998 / 1.022) | DIFF (0.987 / 0.999 / 1.010) |
| `rust-compression` | DIFF (1.013 / 1.000 / 1.005) | DIFF (1.016 / 1.000 / 1.014) | DIFF (0.996 / 1.001 / 1.025) |
| `rust-html-rewriter` | DIFF (1.005 / 1.000 / 1.001) | DIFF (0.992 / 0.997 / 1.009) | DIFF (1.000 / 1.005 / 1.004) |
| `rust-json` | DIFF (1.004 / 1.002 / 1.050) | IDENT (1.008 / 1.003 / 1.051) | DIFF (1.001 / 1.002 / 1.019) |
| `rust-protobuf` | IDENT (1.006 / 1.001 / 0.985) | IDENT (0.993 / 1.001 / 0.983) | IDENT (0.991 / 1.001 / 0.972) |

### 4. Unroll-sensitive kernels (`nbody`, `sieve`, `md5` shape)

- `md5` `[u32; 16]` stack-array load+rotate loop: **preserved** under
  `KEEP_VEC=1` (`1,184 B → 1,184 B`, `0` conditional branches).
- `bench/wasm/lib.rs` `kernels` symbol diff under `KEEP_VEC=1`:
  `lib::nbody::advance` **`1,568 → 592 B` (`−976 B`)** and `_k_sieve`
  `240 → 192 B` (`−48 B`).
- Standalone runtime benchmark (7 interleaved rounds, macOS):

| Kernel | `def` | `BAND1=1` | `KEEP_VEC=1` | Both |
|---|---:|---:|---:|---:|
| `nbody` (2 reps) | 133.94 ms (1.000×) | 134.56 ms (1.005×) | **148.02 ms (1.105×)** | **148.05 ms (1.105×)** |
| `sieve` (5 reps) | 44.95 ms (1.000×) | 45.22 ms (1.006×) | 44.66 ms (0.993×) | 44.70 ms (0.994×) |

**Blocker for `PLIRON_UNROLL_KEEP_VEC`:** `nbody::advance` is a triangular
nested loop over `&mut [Body; 5]` with `f64` `div`/`sqrt` and 56-byte struct
stride. Because `may_vectorize` only checked `no calls/atomics/traps/stack-stores`,
it deferred `nbody::advance` at `s_unroll`, `loopvec` could not vectorize it,
and there is no post-`loopvec` fallback unroll — losing **+10.5% wall time**
(`min 133.84 → 147.94 ms`).

### 5. Corpus deferral-miss rate (`big-vps`, `smoke` 4,329 fns & `std` 310 fns)

- `std`: `0` exact skips, `0` defer skips (`loopvec` conversions `5`).
- `smoke`:
  - `BAND1=1, KEEP_VEC=0`: `loopvec` conversions **`73`**.
  - `BAND1=1, KEEP_VEC=1`: `exact_skips = 13`, `defer_skips = 66`, `loopvec`
    conversions **`71` (`−2` net)**.
  - Only **9 / 4,329** functions changed `insts_after` (all 9 shrank: `cmp3`
    `run_total{m,l,c,n,o,x,y}`, `o0std::small_sort_general`, `mcrdwrap::main`).
  - Individual `clif-check pipeline` attribution on all 9 changed functions:
    **`exact hit=0 miss=0 | defer hit=0 miss=17`** (100% deferral-miss rate;
    bail reasons: `gather loop`, `early exit needs no stores`, `non-linear param`,
    `elem type i128`, `addr load.i64`).

### Next step to unblock `PLIRON_UNROLL_KEEP_VEC`

Tighten `may_vectorize` (reject nested loops, `fdiv`/`fsqrt`, `i128`, non-unit
pointer stride, and non-`i8`/non-reduction shapes) and/or add a post-`loopvec`
unroll fallback for loops that `s_unroll` deferred and `loopvec` did not convert,
then re-measure `nbody`, the `smoke` deferral-miss rate, and `rust-html-rewriter`
`OnTagNameExpr`.

### Gate verification for `PLIRON_LOOPVEC_BAND1` `DEFAULT_ON` (`91e3e6aa`)

- macOS full gate (`PLIRON_PROFILE=fast python3 harness/gate.py`):
  `passed — 159 jobs in 782.0s (91e3e6aa)`.
- `big-vps` x64 full gate (`PLIRON_PROFILE=fast python3 harness/gate.py`):
  `passed — 161 jobs in 796.0s` (including `corpus:std 10.1s`,
  `corpus:smoke 187.7s`, `fuzzreg 279.1s`, `unit 672.2s`).

---

## Tightening `may_vectorize` + `harness/defer_miss.py` (`msg_0147410c77e0`)

Added permanent corpus tool `harness/defer_miss.py` (diffs `PLIRON_UNROLL_KEEP_VEC=0`
vs `=1` with `PLIRON_LOOPVEC_BAND1=1` and attributes exact/defer hits, misses,
and bail reasons).

Tightened `loopvec::may_vectorize(func, dt, header, body)`:

1. Reject nested loops (any backedge `(b -> s)` inside `body` with `s != header`
   and `dt.block_dominates(s, b)`).
2. Reject `fdiv`, `sqrt`, `sdiv`, `udiv`, `srem`, `urem`, and any `i128` arg or
   result inside `body`.
3. Reject indirect/gather load-or-store addresses (address depending on an
   in-body load) and non-unit-stride `imul(idx, C)` / `ishl(idx, sh)` scaling
   (`C != 1 && C != elem_bytes`). Allow in-body `iconst` leaves so `eq_ci`'s
   pre-`egraph` `v151 = iconst.i64 1; v152 = imul v337, v151` passes.
4. Reject interior block params used as load/store addresses (`pb != header &&
   body.contains(&pb)`).
5. Reject multi-exit loops that contain stores (`stores > 0 && exits > 1`).

### Results (macOS aarch64 `target/fast`, `PLIRON_LOOPVEC_BAND1` now `DEFAULT_ON`)

- **`nbody` (7 rounds):** `131.24 → 127.63 ms` (**`0.973×`, `min 130.73 → 127.39 ms`**,
  `nbody::advance` `1,568 → 1,856 B`, 86 NEON `fsub.2d`/`fmul.2d`/`fadd.2d` ops,
  exact checksum match `932.13042909160219551`). The `+10.5%` regression is closed
  and turned into a `−2.7%` speedup.
- **`sieve` (7 rounds):** `43.83 → 44.13 ms` (`1.007×`).
- **Standalone `eq_ci`:** **`480 B`** (`120` insns, `44` NEON ops; vs `2,308 B`
  default and `300 B` LLVM).
- **`rust-html-rewriter` (7 interleaved rounds):**
  - Wall: `5.174 → 5.093 ms` (**`0.984×`, `min 4.935 → 4.832 ms`**)
  - Retired instructions: `112.42M → 109.59M` (**`0.975×`, `−2.83M`**)
  - Cycles: `24.86M → 24.52M` (**`0.986×`**)
  - All 30 `OnTagNameExpr` symbols: `12,368 → 5,408 B` (**`−6,960 B`, `−56.3%`**)
  - Binary `__TEXT`: `1,048,576 → 1,032,192 B` (**`−16 KB` page**)
- **`ctime-v3` (14/14):** `4,391,499 → 4,391,179 B` (**`−320 B`**); 12/14 inputs
  literally `+0 B`, `regex-automata −592 B`, `kernels +272 B` (the faster
  `nbody::advance`).
- **Unit tests:** `pliron-clif-opt/tests/loopvec_band1.rs` extended with
  in-body `iconst` stride-1 slice loop (accept), stride-56 `fdiv` loop (reject),
  indirect gather loop (reject), and nested loop (reject): 4/4 passed.
- **Local targeted gate** (`unit:waffle,unroll,loopvec,wasm_smoke,cmp3,mcrdwrap`):
  `passed — 7 jobs in 13.0s`.
- **`big-vps` `PLIRON_VERIFY=full PLIRON_UNROLL_KEEP_VEC=1` corpus replay:**
  `smoke` 3,949 ok / 380 inconclusive / 0 fail (`4,329 fns`), `std` 265 ok /
  45 inconclusive / 0 fail (`310 fns`).

### Corpus deferral-miss rate (`harness/defer_miss.py`, `big-vps`)

- `std` (`310 fns`): `exact=0, defer=0`, `loopvec` `5 → 5`, `0` changed fns.
- `smoke` (`4,329 fns`):
  - Before tightening (`5a7ed5b8`): `exact=13, defer=66`, `loopvec` **`73 → 71 (−2)`**,
    changed fns `9`, attribution `exact hit=0 miss=0 | defer hit=0 miss=17`.
  - After tightening: `exact=17, defer=60`, `loopvec` **`73 → 73 (+0)`**,
    changed fns **`8`** (`o0std::small_sort_general` eliminated), attribution
    `exact hit=0 miss=0 | defer hit=0 miss=15`.
  - All 8 remaining changed functions shrank (`cmp3` `run_total{c,l,m,n,o,x,y}`
    `−1` to `−103` insts, `mcrdwrap::main` `−4` insts). In `cmp3`, `jumpthread`
    merges single-pred `block1969(v46, v47)` (`ptr::swap`) before `s_unroll`, so
    the interior-param guard no longer sees it; `cmp3` is a `ptr::swap` loop.

### Fallback unroll verdict

A post-`loopvec` fallback unroll is **not needed** now: tightening `may_vectorize`
alone closed the `nbody` `+10.5%` regression (`→ −2.7%`) and eliminated the
`smoke` `loopvec` drop (`73 → 71` → `73 → 73`), while every remaining `smoke`
miss shrank in size without adding a second `unroll` pass to compile time.
`PLIRON_UNROLL_KEEP_VEC` remains **default-off** in this commit, ready for flip
review.

---

## Final flip evaluation & `DEFAULT_ON` flip (`msg_b51a4aef199a`)

### 1. `appbench-ext` (5/5 apps, macOS, 5 rounds, all checksums `OK`)

| Config | Geomean wall | Geomean ins | Geomean cyc | Notable |
|---|---:|---:|---:|---|
| `def` (`BAND1` on) | 1.066× | 1.111× | 1.060× | `petgraph_alloc` 1.176× ins / 1.168× cyc |
| `KEEP_VEC=1` | **1.066×** | **1.111×** | **1.055×** | `petgraph_alloc` **1.173× ins / 1.135× cyc** |

`lz4_roundtrip` (`1.252×`), `fft_f64` (`1.071×`), `bigint_modpow` (`1.062×`),
and `chacha_arx` (`1.012×`) had identical `ins` on both sides.

### 2. `sortw` watcher kernel (7 interleaved rounds, macOS)

- `def`: `28.52 ms` (`min 28.41 ms`, `__TEXT 311,296 B`)
- `KEEP_VEC=1`: **`28.34 ms` (`0.994×`, `min 28.28 ms`, `__TEXT 311,296 B`)**

### 3. `heldout` (8/8 non-PGO + 2/2 PGO spot-check, macOS, 7 rounds)

| App | id | wall | min | ins | cyc |
|---|---|---|---|---|---|
| `blake3-scalar` | `IDENT` | 0.991× | 0.999× | 1.001× | 1.000× |
| `blind-sig` | `DIFF` | 0.997× | 1.000× | 1.002× | 1.022× |
| `pulldown-cmark` | `DIFF` | 0.995× | 0.998× | 1.002× | 0.986× |
| `regex` | `DIFF` | **0.987×** | 0.981× | **0.997×** | 1.004× |
| `rust-compression` | `DIFF` | 1.003× | 1.001× | 1.000× | 1.001× |
| `rust-html-rewriter` | `DIFF` | **0.977×** | 0.975× | **0.973×** | **0.984×** |
| `rust-json` | `IDENT` | 1.018× | 1.038× | 1.002× | 0.998× |
| `rust-protobuf` | `IDENT` | 0.983× | 0.999× | 1.002× | 0.989× |

Wall geomean across 8/8: **`0.994×`** (3/8 `IDENT`). PGO spot-check (7 rounds):

- `rust-html-rewriter` PGO: `ins 109.49M → 109.11M` (**`0.997×`**), `cyc 24.20M → 24.19M` (`0.999×`), wall `4.892 → 4.957 ms` (`1.013×`).
- `pulldown-cmark` PGO: `ins 61.83M → 61.91M` (`1.001×`), `cyc 19.37M → 19.52M` (`1.008×`), wall `3.374 → 3.383 ms` (`1.003×`, `min 3.243 → 3.220 ms`).

Residual watch item: the 15 `cmp3`/`mcrdwrap` deferral misses on `smoke`
remain documented as `jumpthread`-merge artifacts (`ptr::swap` loops where
`jumpthread` merges single-pred interior blocks before `s_unroll`); all 8
changed functions shrank and zero `loopvec` conversions were lost (`73 → 73`).

### Generalizable pass-cooperation pattern

Extracting a **read-only capability query** (`&Function`, no constant-pool or
IR mutation, sharing `plan_with_band1` with `run`) lets an earlier aggressive
pass ask a later specialized pass *"could you fire here?"* instead of
duplicating heuristics or guessing from surface syntax. Pairing that exact
probe with a conservative pre-normalization deferral predicate — **measured by
a permanent corpus miss-rate script (`harness/defer_miss.py`)** — keeps
pass ordering decoupled and catches over-eager deferral before it lands. The
same pattern applies directly to other pass pairs where early rewriting can
destroy a later pass's input shape: `jumpthread` / `licm` (avoiding threading
through loop latches `licm` still needs structured), `egraph` / `unroll2` or
`loopidiom` (querying idiom recognition before algebraic rewrites obscure it),
and `punroll` / `loopvec` (avoiding partial unrolling of loops `loopvec` is
about to widen).

### Gate verification for `PLIRON_UNROLL_KEEP_VEC` `DEFAULT_ON` (`74d6dc20`)

- macOS full gate (`PLIRON_PROFILE=fast python3 harness/gate.py`):
  `passed — 159 jobs in 788.6s (74d6dc20)`.
- `big-vps` x64 full gate (`PLIRON_PROFILE=fast python3 harness/gate.py`):
  `passed — 161 jobs in 627.4s` (including `corpus:std 7.6s`,
  `corpus:smoke 121.7s`, `fuzzreg 183.9s`, `unit 561.7s`).
