# 2026-12-20: `PLIRON_INLINE_SINGLE_LIVE`, `PLIRON_LOOPIDIOM_NUW`, and ASCII-chunk unroll vs loopvec

Implementation round following [`2026-12-20-siz-callees-and-visit-map.md`](2026-12-20-siz-callees-and-visit-map.md) (`7d1e827f`). Both new fixes land **default-off** with regression tests, ready for a separate default-on flip once the full suite confirms zero runtime regressions.

---

## 1. `PLIRON_INLINE_SINGLE_LIVE=1` — stale `single` snapshot in `inline.rs`

**Actual root cause (corrected from the `PLIRON_REMARKS`-only hypothesis).** Running `PLIRON_TRACE=pliron::inline=debug` on `serde-json` (`cgu.6`) showed the exact decisions on `3map::visit_map -> ValueVisitor::deserialize_any`:

- **`def` (`growth=1280`):**
  `n=1861 calls=76 warm=37/1758 cost=3381 t=640: reject (score) [single=true local=true taken=false callers=4 rec=false used=false guard=loopeng size=968]`
  (`968 + 1861 = 2829 > 2500`, so `loopeng` blocked it.)
- **`g640` (`growth=640`):**
  `n=1332 calls=60 warm=34/1260 cost=1332 t=3840: accept [single=true local=true taken=false callers=4 rec=false used=true guard=- size=2300]`
  (`deserialize_any` itself shrank `1861 → 1332` under `g640`, so `968 + 1332 = 2300 <= 2500` slipped **under** `loopeng`.)

The bug is that `single` (`pliron-ir-opt/src/inline.rs:1874`) is computed **once at run start** as a static snapshot (`adj.callers(n) == Some(1)`), even though `adj` is dynamically updated as earlier inlines clone call sites into new callers. `inline.rs` checked `single.contains(cs)` without verifying that `adj.callers(cs) == Some(1)` still holds live — and `PLIRON_INLINE_ONCE1=1` only stops a *second* free inline, not the *first* one after extra callers already appeared. Once `deserialize_any` (`callers=4`) was pasted in for free (`grown += 0`), four more stale `single=true` callees with `callers=2` followed (`visit_borrowed_str` `n=391`, `end_seq` `n=334`, `5value::visit_map` `n=464`, `next_element_seed` `n=416`), exploding `3map::visit_map` to `5,392` ops (`6,880 B`).

**Fix (`pliron-ir-opt/src/inline.rs`).** Default-off `PLIRON_INLINE_SINGLE_LIVE=1` checks live `adj.callers(cs.as_str()) == Some(1)` via `single_is_live` (`free_guard = "stale-single"` when rejected). When `callers == 1` live (and local, non-address-taken), inlining really does kill the callee; when `callers >= 2`, the out-of-line copy survives and the callee must compete on `score` and `growth` normally. Unit test: `inline::coldkeep_tests::single_live_rejects_stale_callers`.

**`serde-json` result:**
| Config | Total `.text` | `3map::visit_map` |
|---|---:|---:|
| `def` (`growth=1280`) | `123,120 B` | `848 B` |
| `g640` (`growth=640`) | `130,468 B` (`+7,348`) | `6,880 B` |
| `slive` (`def` + `SINGLE_LIVE=1`) | **`122,904 B` (`−216`)** | inlined/dead |
| `g640 + slive` | **`123,508 B` (`−6,960` vs `g640`)** | inlined/dead |

`PLIRON_INLINE_SINGLE_LIVE=1` removes **94.7%** (`−6,960` of `+7,348 B`) of the `G640` regression on `serde-json`.

---

## 2. `PLIRON_LOOPIDIOM_NUW=1` — `gep nuw` provenance for `loopidiom::trips_ptr`

Rust lowers `slice::fill(0)` to `getelementptr inbounds nuw [2 x i8], ptr %self.0, i64 %self.1`, and `src/builder.rs:1057` (`inbounds_nuw_gep`) already preserves `GepNoWrapFlags::NUW` on `GetElementPtrOp`. `pliron-clif-lower/src/lower.rs:9473` already parsed `gep_nuw`, but only `dyn_index` recorded it — and only into `vfacts.nw` under default-off `PLIRON_VFACTS=1`.

**Fix (default-off `PLIRON_LOOPIDIOM_NUW=1`):**
- `pliron-clif-opt/src/vfacts.rs`: separate `pub gep_nuw: FxHashMap<Value, GepNuw>` (keeps `vrp`/`ranges`/`esplit`/`subxor` completely untouched when `PLIRON_VFACTS` is off), storing `args`, `const_off: Option<u64>`, and `scaled_off: Option<(Value, u64)>` so matching survives `egraph` deduplicating `iconst K` and strength-reducing `idx * 2` to `idx + idx` / `ishl idx, 1`.
- `pliron-clif-opt/src/pipeline.rs`: `p.vfacts.retarget_aliases(&p.clctx.func)` right before `egraph` resolves/tombstones `slotprom`/`loadfwd` alias chains (`v1 -> v116` became `None` in `try_resolve_aliases` post-egraph on `CompressorOxide::reset`).
- `pliron-clif-lower/src/lower.rs`: record `gep_nuw` in both `lower_gep` (positive non-overflowing constant offset) and `dyn_index`.
- `pliron-clif-opt/src/stepcache.rs` & `diffcheck.rs`: hash `vfacts.gep_nuw` and emit `vgepnuw=` only when non-empty (existing corpora stay unchanged).
- `pliron-clif-opt/src/loopidiom.rs`: `run_with`/`plan_with` drop `Pred::Cmp(UnsignedGreaterThanOrEqual, bound, iv0)` when `gep_nuw_iadd_args` matches `cnt.bound`, and also drop `Pred::Aligned(_, size)` when the offset is a constant/scaled multiple of `size` so `p.preds` is empty inside `loopidiom::apply` and no fallback loop survives.
- Integration test: `pliron-clif-opt/tests/loopidiom_gep_nuw.rs` (const GVN, dynamic `iadd(len, len)`, negative mismatched `const_off`).

**Note on `loopvec` fallback-skip probe (reverted):** we also prototyped `PLIRON_LOOPVEC_SKIP_FALLBACK=1` in `loopvec.rs`, but it left `CompressorOxide::reset` at `608 B` and grew `miniz-oxide` by `+48 B` (`68,147 → 68,195 B`). The fallback loop in `CompressorOxide::reset` was vectorized by **`punroll` + `slp2`**, not `loopvec`, so the speculative `loopvec` guard was removed.

**Measured sizes:**
- `reset_u16` (`[u16; 32768].fill(0)`): **`184 B → 28 B` (`−84.8%`)** — bare `mov w2, #0x10000; mov w1, wzr; bl memset; ret`.
- `fill_dyn` (`&mut [u16].fill(0)`): **`196 B → 32 B` (`−83.7%`)** — bare `add x2, x1, x1; mov w1, wzr; bl memset; ret`.
- `miniz-oxide` `CompressorOxide::reset`: **`608 B → 256 B` (`−352 B`, `−57.9%`)**.

---

## 3. `ctime-v3` sweep (14/14 inputs, native + wasm)

| Input | `def` | `SINGLE_LIVE=1` | `LOOPIDIOM_NUW=1` | Both |
|---|---:|---:|---:|---:|
| `kernels` | 53,309 | 53,309 (+0) | 53,309 (+0) | 53,309 (+0) |
| `kernels-wasm` | 50,299 | 50,299 (+0) | 50,299 (+0) | 50,299 (+0) |
| `regex-syntax` | 351,597 | 351,597 (+0) | 351,597 (+0) | 351,597 (+0) |
| `regex-wasm` | 457,285 | **456,637 (−648)** | 457,285 (+0) | **456,637 (−648)** |
| `syn` | 999,610 | **994,650 (−4,960)** | 999,610 (+0) | **994,650 (−4,960)** |
| `aho-corasick` | 215,163 | 215,163 (+0) | 215,163 (+0) | 215,163 (+0) |
| `regex-automata` | 905,443 | 905,443 (+0) | 905,443 (+0) | 905,443 (+0) |
| `gimli` | 108,675 | 108,675 (+0) | 108,675 (+0) | 108,675 (+0) |
| `serde-derive` | 2,539,520 | 2,539,520 (+0) | 2,539,520 (+0) | 2,539,520 (+0) |
| `serde-json` | 123,120 | **122,904 (−216)** | 123,120 (+0) | **122,904 (−216)** |
| `miniz-oxide` | 68,147 | 68,147 (+0) | **67,475 (−672)** | **67,475 (−672)** |
| `num-bigint` | 228,093 | 228,093 (+0) | 228,093 (+0) | 228,093 (+0) |
| `unicode-norm` | 158,524 | 158,524 (+0) | 158,524 (+0) | 158,524 (+0) |
| `futures-util` | 8,108 | 8,108 (+0) | 8,108 (+0) | 8,108 (+0) |
| **TOTAL (14/14)** | **6,266,893** | **6,261,069 (−5,824)** | **6,266,221 (−672)** | **6,260,397 (−6,496)** |

Also spot-checked `g640 + slive` on the earlier native crates: `kernels −1,648`, `regex-syntax −4,212`, `syn −16,808`, `aho-corasick −1,376`, `regex-automata −9,508`, `gimli +0`, `serde-derive +0`, `serde-json +388` (vs `+7,348` without `slive`), `miniz-oxide −6,424`, `num-bigint −4,868`.

---

## 4. Item 3 scoping: ASCII-chunk `unroll` vs `loopvec` vs `slp`

- Running our 3-line `eq_ci` (`a.eq_ignore_ascii_case(b)`) repro with `PLIRON_UNROLL=0` immediately drops it from **`2,304 B → 736 B` (`−1,568 B`, `3.13×`)**.
- `loopvec` did not fire on the un-unrolled loop yet (empty `pliron::loopvec` trace), though `loopvec.rs:5843` already recognizes `to_ascii_lowercase`'s `is_ascii_uppercase() as u8 * 32` idiom.
- `slp.rs` does **not** handle horizontal `band` reductions (only elementwise store packs and narrowing load packs); reverse-engineering 16 flattened `load.i8` + ASCII-fold + `icmp eq` + 15-way `band` trees post-hoc would be fragile and expensive.
- **Recommended path:** unroll restraint for fixed-trip byte-streaming loops (preserving the inner `0..16` loop past `unroll`), paired with `loopvec` `band`-all-equal reduction support for `i8x16`.

---

## 5. `inline.rs` run-start snapshot audit

- **`single` (`inline.rs:1880`):** **the** snapshot that allowed an unbounded optimization bypass (`free`) when the live call graph gained callers (`callers >= 2`). Fixed by `PLIRON_INLINE_SINGLE_LIVE`.
- **`adj.taken` (`inline.rs:1273`):** safe/conservative as a run-start snapshot — inlining cannot introduce a new address-taken function (it can only make existing address-taking dead).
- **`self_rec` (`inline.rs:2227`) & `scc` (`inline.rs:2237`):** also static run-start snapshots. Inlining `B` into `A` inside a mutual cycle can collapse `A -> B -> A` into a direct self-loop `A -> A` without updating `self_rec`; `scc` still contains both `A` and `B`, and `on_chain` blocks immediate re-inlining along the same chain, so the exposure is limited compared to `single`.

---

## 6. Flip evaluation (`appbench-ext`, `heldout`, `big-vps` corpus)

### `appbench-ext` (5/5 apps, macOS, 5 rounds, all checksums `OK`)

| Config | Geomean wall | Geomean ins | Geomean cyc | Notable |
|---|---:|---:|---:|---|
| `def` | 1.059× | 1.111× | 1.056× | `petgraph_alloc` cyc 1.142× |
| `SINGLE_LIVE=1` | 1.065× | 1.112× | **1.049×** | `petgraph_alloc` cyc **1.096×** |
| `LOOPIDIOM_NUW=1` | 1.064× | 1.111× | 1.058× | exact same `ins` on all 5/5 workloads |
| **Both** | **1.057×** | **1.110×** | **1.052×** | `bigint_modpow` `1.062×` ins / `1.007×` cyc |

### `heldout` (8/8 apps, macOS, 15 rounds, ratios vs `pliron`)

| App | `SINGLE_LIVE` id | `SINGLE_LIVE` (ms / ins / cyc) | `LOOPIDIOM_NUW` id | `LOOPIDIOM_NUW` (ms / ins / cyc) |
|---|---|---|---|---|
| `blake3-scalar` | IDENT | 0.999 / 1.001 / 0.999 | IDENT | 1.001 / 1.000 / 0.988 |
| `blind-sig` | IDENT | 0.998 / 1.001 / 0.999 | DIFF | 0.998 / 1.003 / 1.004 |
| `pulldown-cmark` | IDENT | 0.999 / 1.000 / 1.008 | IDENT | 1.001 / 1.001 / 1.005 |
| `regex` | DIFF | 0.999 / 1.000 / 0.993 | DIFF | 1.003 / 1.001 / 0.991 |
| `rust-compression` | IDENT | 1.012 / 1.001 / 1.007 | DIFF | **0.987 / 1.000 / 0.989** |
| `rust-html-rewriter` | DIFF (`−6,016 B` text) | 1.013 / 1.012 / 1.010 | **IDENT** | 1.008 / 1.005 / 1.001 |
| `rust-json` | DIFF | 1.006 / 1.001 / 1.004 | IDENT | 0.998 / 1.000 / 1.005 |
| `rust-protobuf` | IDENT | 1.019 / 1.001 / 1.006 | IDENT | 0.998 / 1.000 / 0.998 |

Note on `rust-html-rewriter`: `SINGLE_LIVE` only changed 7 symbols (`servo_arc::from_header_and_iter_alloc` `7,040 → 0 B`, `from_header_and_iter` `0 → 976 B`, `SelectorBuilder::build` `+48 B`, and 4 `±16 B` changes; `−6,016 B` total `.text`). On standalone `default.input` (5 runs each), `pliron` ran `15.60M–15.69M` (median `15.63M`), `slive` ran `15.70M–15.76M` (median `15.71M`), and **byte-identical** `nuw` ran `15.69M–15.87M` (median `15.73M`, `+0.62%`), confirming the `+0.5–1.2%` instruction drift on `rust-html-rewriter` is run-to-run noise.

### `big-vps` x64 `PLIRON_VERIFY=full` corpus replay (`PLIRON_LOOPIDIOM_NUW=1`)

- `corpus/smoke`: `4,329 fns` in `48.05s` — `3,949 ok`, `380 inconclusive`, **`0` fail**
- `corpus/std`: `310 fns` in `2.38s` — `265 ok`, `45 inconclusive`, **`0` fail**

### `DEFAULT_ON` flips

- `PLIRON_INLINE_SINGLE_LIVE`: flipped on in `pliron-cfg/src/lib.rs` (separate commit).
- `PLIRON_LOOPIDIOM_NUW`: flipped on in `pliron-cfg/src/lib.rs` (separate commit).

---

## 7. `loopvec` remarks & `band(acc, 1)` design note (Item 3 follow-up)

Checked `pliron-clif-opt/src/loopvec.rs` (`why!` macro at line 52 → `pliron_cfg::remark!("loopvec", ...)`):
- Running `PLIRON_UNROLL=0 PLIRON_REMARKS=...` on `eq_ci` yields:
  - `loopvec eq_ci loop non-linear param block68`
  - `loopvec eq_ci loop non-linear param block56`
  - `loopvec eq_ci loop no counting exit block9`
  - `loopvec eq_ci loop gather loop loop1`
- `loopvec.rs` **already** supports `Opcode::Band` in `Reduc` (lines 122, 4387) and `to_ascii_lowercase` (`line 5843`). It only bailed at `loopvec.rs:1575` (`non-linear param`, `extra use` at line 1525) because `eq_ignore_ascii_case_chunks::<16>` inserts `v188 = band.i8 v338, 1` between the accumulator `v338` and `v189 = band v188, eq`.
- Clean next build: teach `loopvec`'s `Reduc` matcher to see through `band(acc, 1)` for `Opcode::Band` (when `acc` is `{0, 1}`-masked), then let `unroll` query whether `loopvec` can handle a candidate loop before flattening it.
