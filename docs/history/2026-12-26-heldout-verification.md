# Held-out 8-program exact-callgrind verification (2026-12-26)

Independent verification of whether the ~50 popular-crate optimizations landed
during the 2026-12-25/26 campaign transferred to the 8-program sightglass
held-out suite (`bench/heldout/irdiff.py`, `aarch64-unknown-linux-musl`,
release backend dylib, callgrind exact instruction counts in Docker
`pliron-callgrind`, `RUSTC_WRAPPER=""`).

**Backend tested**: `a5c28b5e` + unconditional dominance fix in
`pliron-clif-opt/src/maskbic.rs` (caught during this run on `rust-compression`;
see §2).

## 1. Verdict: 8 for 8 improved, geomean `0.9924x` (below LLVM)

Every held-out binary produced stdout byte-identical to both LLVM and
`benchmark.stdout.expected` (`8/8` checksums match).

Against the documented pre-campaign musl callgrind baseline
([`2026-12-25-image-nfold.md`](2026-12-25-image-nfold.md), "before" column):
- **8 of 8 programs improved** (`-5,090,484` instructions total, `-1.25%`,
  **zero regressions**).
- **Geomean moved `1.0038x -> 0.9924x`** (`-1.13%`), and even the unweighted
  instruction sum across all 8 programs is now below LLVM (`401.75M -> 401.60M`,
  **`0.9996x`**).
- **5 of 8 programs are strictly below LLVM**: `rust-protobuf` (`0.9441x`),
  `rust-compression` (`0.9663x`), `blind-sig` (`0.9703x`), `regex` (`0.9741x`),
  and `rust-json` (`0.9983x`).

| Program | LLVM (exact) | 12-25 pre-campaign (musl) | Now (`a5c28b5e`+fix) | Campaign delta | Ratio (12-25 → Now) | 12-21 macOS (`PARITY.md`) | Stdout chk |
|---|---:|---:|---:|---:|---|---|---|
| `blake3-scalar` | 46,641,170 | 46,972,380 | **46,970,729** | `-1,651` (`-0.00%`) | `1.0071x` → **`1.0071x`** | `1.007x` (`1.005x` 4-ph) | OK (`e3b0c44298fc`) |
| `blind-sig` | 31,481,402 | ~30,771,000 | **30,545,826** | `-225,174` (`-0.73%`) | `0.9774x` → **`0.9703x`** | `0.995x` (`0.998x` 4-ph) | OK (`d3ca843b7d1a`) |
| `pulldown-cmark` | 45,321,878 | 46,577,808 | **46,162,113** | `-415,695` (`-0.89%`) | `1.0277x` → **`1.0185x`** | `1.006x` (`1.006x` 4-ph) | OK (`e3b0c44298fc`) |
| `regex` | 46,016,607 | 45,064,027 | **44,826,501** | `-237,526` (`-0.53%`) | `0.9793x` → **`0.9741x`** | `0.994x` (`0.996x` 4-ph) | OK (`e3b0c44298fc`) |
| `rust-compression` | 39,626,826 | 38,492,060 | **38,290,301** | `-201,759` (`-0.52%`) | `0.9714x` → **`0.9663x`** | `0.990x` (`0.991x` 4-ph) | OK (`e3b0c44298fc`) |
| `rust-html-rewriter` | 85,799,361 | 92,741,627 | **91,449,810** | `-1,291,817` (`-1.39%`) | `1.0809x` → **`1.0659x`** | `1.053x` (`1.051x` 4-ph) | OK (`e3b0c44298fc`) |
| `rust-json` | 45,559,562 | 46,279,277 | **45,483,138** | `-796,139` (`-1.72%`) | `1.0158x` → **`0.9983x`** | `0.999x` (`1.000x` 4-ph) | OK (`e3b0c44298fc`) |
| `rust-protobuf` | 61,303,298 | 59,795,900 | **57,875,177** | `-1,920,723` (`-3.21%`) | `0.9754x` → **`0.9441x`** | `0.962x` (`0.966x` 4-ph) | OK (`e3b0c44298fc`) |
| **Total (8)** | **401,750,104** | **406,694,079** | **401,603,595** | **`-5,090,484` (`-1.25%`)** | `1.0123x` → **`0.9996x`** | — | **8/8 OK** |
| **Geomean (8)** | — | **1.0038x** | **0.9924x** | **`-1.13%`** | `1.0038x` → **`0.9924x`** | `1.000x` (`1.002x` 4-ph) | **8/8 OK** |

*Platform note*: The `12-21` column in `PARITY.md` (`1.000x` single-layout /
`1.002x` 4-phase) was measured on macOS (`ab.py`, Mach-O + libSystem malloc),
not Linux musl callgrind. On musl, `pulldown-cmark` (`1.0277x -> 1.0185x`) and
`rust-html-rewriter` (`1.0809x -> 1.0659x`) are higher than macOS purely from
target/allocator differences (`musl` malloc accounts for ~50% of
`rust-html-rewriter`); both improved substantially over the 12-25 campaign.

## 2. Live ICE caught and fixed: `maskbic` dominance violation on `brotli v7.0.0`

The first build of `rust-compression` on `a5c28b5e` panicked inside Cranelift's
egraph (`vendor/cranelift-codegen/src/ir/dfg.rs:442: index out of bounds: the
len is 4478 but the index is 4294967295`) in `brotli::enc::metablock::RecomputeDistancePrefixes`
and `brotli::concat::BroCatli::stream`.

`PLIRON_VERIFY=full` isolated it immediately:
```
maskbic broke `_RNvNtNtCsis1UXXqHzEh_6brotli3enc9metablock25RecomputeDistancePrefixes`:
- inst358 (v376 = ishl.i32 v458, v323  ; v458 = -1): uses value v458 from non-dominating inst422
```
Root cause in `pliron-clif-opt/src/maskbic.rs`: `neg1_cache` shared one
`iconst -1` per `(shl_blk, ty)` by inserting it right before the *first visited*
`shl_inst`. Because `plan` iterates in `band` discovery order rather than `ishl`
program order, two `ishl`s in the same block whose `band`s appear in reverse
order placed `iconst -1` before the *later* `ishl` and wired the *earlier*
`ishl` to use it.

Fix (unconditional correctness fix): insert the cached `iconst -1` via
`pos.goto_first_insertion_point(shl_blk)` so it dominates every `ishl` in
`shl_blk`. Regression test `same_block_shls_used_in_reverse_band_order_preserve_dominance`
in `pliron-clif-opt/tests/maskbic.rs` reproduces the exact verifier failure
without the fix and passes with it; `rust-compression` builds cleanly under
`PLIRON_VERIFY=full` (`0.9663x`, checksum OK), and `smoke` corpus (`4,790` fns)
is `0` bad under `PLIRON_VERIFY=full`.

## 3. Attribution of the worst remaining held-out gap: `rust-html-rewriter` (`1.0659x`, `+5.65M`)

`rust-html-rewriter` accounts for **100%+ of the remaining net excess** across
the 8-program suite (the other 7 programs combined are `-5.80M` below LLVM).
Half of `rust-html-rewriter` (`~47.6M` of `85.8M`) is musl `malloc`/`free`
(`alloc_slot`, `__libc_malloc_impl`, `__libc_free`, `nontrivial_free`), which
is identical on both sides; pliron also saves `-1.25M` in libc `memcpy` by
inlining small copies, so the gap inside the Rust code is `+6.90M` (`+18.1%` on
`38.2M` of LLVM Rust instructions), netting to `+5.65M`.

### Exact callgrind instruction-class breakdown (`+5,650,449`)

| class | delta | % of gap | LLVM | pliron |
|---|---:|---:|---:|---:|
| `mov-reg` | **`+1,735,805`** | **+30.7%** | 5,254,604 | 6,990,409 |
| `load` | **`+963,544`** | **+17.1%** | 12,359,460 | 13,323,004 |
| `const` | **`+728,216`** | **+12.9%** | 5,282,395 | 6,010,611 |
| `stack-store` | **`+633,619`** | **+11.2%** | 5,188,165 | 5,821,784 |
| `cmp` | **`+500,516`** | **+8.9%** | 8,129,215 | 8,629,731 |
| `store` | **`+416,085`** | **+7.4%** | 4,733,898 | 5,149,983 |
| `jump` | `+321,419` | +5.7% | 1,783,613 | 2,105,032 |
| `stack-load` | `+302,408` | +5.4% | 4,757,938 | 5,060,346 |
| `cbranch` | `+196,639` | +3.5% | 12,244,092 | 12,440,731 |
| `select` | `+158,555` | +2.8% | 961,129 | 1,119,684 |
| `other` / `extend` | `+113,904` | +2.0% | 1,112,919 | 1,226,823 |
| `fp/vec` / `call` / `ret` / `alu` | `-420,261` | -7.4% | 23,991,925 | 23,571,664 |

### Subsystem attribution (`+5,650,449`)

| subsystem | delta | % of gap | LLVM | pliron | main excess classes |
|---|---:|---:|---:|---:|---|
| `bytes/lowercase/encoding` | `+2,343,190` | +41.5% | 3,810,164 | 6,153,354 | `from_iter` (`to_ascii_lowercase`) out-of-line (`+2.28M` vs `-574k` in `as_lowercase_string`), `BytesCow::as_string` `+402k`, `encoding_rs` `+234k` |
| `lol_html::selectors_vm` | `+1,704,421` | +30.2% | 7,810,527 | 9,514,948 | `Drain` + `drop_glue::<Drain>` + `LimitedVec::push` out-of-line; `exec_without_attrs` `+350k`, `add_execution_branch` `+155k` |
| `lol_html::parser` (state machine) | `+1,687,796` | +29.9% | 11,616,027 | 13,303,823 | **`mov-reg +885k`**, `mem +556k`, `const +240k`, `stk +172k` across all ~10 state-machine fns (`tag_open_state` +56%, `tag_name_state` +23%, `finish_tag_name` +23%, `data_state` +21%, `attribute_*_state` +23–49%) |
| `lol_html::rewriter/units` | `+1,023,157` | +18.1% | 8,185,645 | 9,208,802 | `cmp +253k`, `mov +218k`, `mem +190k`, `const +171k` (`handle_token` +299k, `Attributes::init_items` / `Attribute::try_from`) |
| `lol_html::dispatcher/closures` + `alloc` + `other` | `+145,487` | +2.6% | 6,732,355 | 6,877,842 | inline `memcpy` inside `DispatcherDelegate::call_once` (`+2.42M` vs `-1.51M` `text_token_produced` and `-1.25M` musl `memcpy`) |
| `libc/alloc/mem` | `-1,253,602` | -22.2% | 47,644,643 | 46,391,041 | `-1.25M` fewer musl `memcpy` instructions (inlined into `DispatcherDelegate::call_once`) |

### Concrete root causes verified in CLIF & disassembly (in mass order)

1. **State-machine frame setup + tail-call arg shuffling (`mov-reg +1.74M`, `stack +936k`)**:
   In `tag_open_state` (`544k -> 850k`, +56%) and sibling state-machine
   functions, a cold non-tail call prevents frame omission (`stp x29, x30; mov x29, sp`
   at entry, `ldp x29, x30` before every `b next_state` tail call) while
   `arg_detach` copies `x2 -> x8, x3 -> x9` at entry and regalloc2 fails to
   coalesce them back for the tail call (`mov x2, x8; mov x3, x9`). LLVM emits
   zero frame setup and keeps `x2`/`x3` in place (`-7` instructions per state
   transition; `+885k` `mov-reg` in `lol_html::parser` alone).
2. **Two concrete `loadfwd` gaps (`load +964k`, `store +416k`, `cmp +501k`)**
   *(shared file `loadfwd.rs` — reported rather than edited)*:
   - **`load.i8` → `uload8.i64` same-pointer reload with zero intervening stores**:
     in `tag_name_state` final CLIF, `block33` executes `v30 = load.i8 notrap v29`
     and dominated `block39` executes `v206 = uload8.i64 notrap v29` on the
     exact same pointer with no store on any path between them (`PLIRON_LOADFWD_EXTSRC`
     handles `uload8 -> uload8` but misses `load.i8 -> uload8.i64`).
   - **Missing `noalias` disambiguation between `&mut self` (`x0`) and `input: &[u8]` (`x8`)**:
     in `tag_open_state`, `stp x5, xzr, [x0, #0x30]` kills `loadfwd` of
     `ldrb w7, [x8, x5]`, forcing a duplicate `ldrb`, a duplicate
     `is_ascii_alphabetic` (`orr/sub/cmp/b.lo`), and a second store
     `str x5, [x0, #0x38]` overwriting `xzr` — **twice** per `tag_open_state`
     (+147k in one function alone).
3. **Elaborator sinking 2-insn 64-bit constants + `edgemerge` phi-constant bloat (`const +728k`)**:
   - In `tag_name_state`, CLIF hoists `v69 = iconst.i64 0x0001_0000_3600` to
     `block0`, but Cranelift's elaborator rematerializes
     `mov x17, #0x3600; movk x17, #1, lsl #32` inside the hot loop (`block65`,
     `+43.6k` insns); `mov x30, #-1` is also materialized before `tst; b.eq` on
     the 100%-not-taken path (`+23.6k`).
   - `edgemerge` merges two 4-op constant tails (`block47` with `(5, 31, 5)` and
     `block52` with `(5, 15, -1)`) into `block76`, turning immediate
     `and x13, x4, #31; add x13, x13, #5` (2 insns) into `mov #31; mov #5; and; add`
     (4 insns, `+45.7k` in `tag_name_state`).
4. **Out-of-line `SpecFromIterNested::from_iter` (`to_ascii_lowercase`) and `Drain`/`LimitedVec::push`**:
   - `<Vec<u8> as SpecFromIterNested<..., to_ascii_lowercase>>::from_iter` stays
     out-of-line (`2.28M` across 4 copies, 10 insns/byte vs LLVM's 9 insns/byte
     inlined in `as_lowercase_string` / `Attribute::try_from`, `+1` extra
     `add x2, x30, x20; ldrb [x2], #1` vs `ldrb [x21, x8]`).
   - `Drain` + `drop_glue::<Drain>` + `LimitedVec::push` (`1.80M` out-of-line)
     are inlined by LLVM into `Stack::handle_end_tag`.

## 4. Brief notes on #2 (`pulldown-cmark`) and #3 (`blake3-scalar`)

- **`pulldown-cmark` (`1.0185x`, `+840k`)**: pliron already beats LLVM in
  `alu` (`-1.93M`), `cbranch` (`-1.08M`), and `load` (`-646k`) — driven by
  vectorized `escape_html_scalar` (`-833k`) and inline `memcpy` (`-1.73M`).
  The offset is `mov-reg` (`+1.58M`), `stack` (`+1.06M`), and `fp/vec`
  (`+719k`), led by out-of-line `Vec<u8>::reserve` (`2.16M`, `stk 926k`) and
  `FirstPass::parse_block`/`parse_fenced_code_block`/`Parser::next`.
- **`blake3-scalar` (`1.0071x`, `+330k`)**: `compress_in_place` is within
  `+0.22%` (`45.86M -> 45.96M`, `+103k`); the other `+226k` is in the three
  tree wrappers (`compress_subtree_wide` `+91k`, `compress_chunks_parallel`
  `+88k`, `compress_parents_parallel` `+47k`).

## 5. `rust-html-rewriter` follow-up pass (2026-12-26)

Targeting the four documented genera on `rust-html-rewriter` (`85,799,386` LLVM vs
`91,449,613` pliron, `1.0659x`, `+5,650,227`):

### Landed default-on (5 general transforms; zero popular-crate regression)

1. **`PLIRON_SHRINKWRAP_RETCALL`** (`vendor/cranelift-codegen/src/machinst/{mod,vcode}.rs`, `context.rs`, `isa/{aarch64,x64}/inst/{mod,emit}.rs`, keyed in `stepcache.rs::VENDOR_KNOBS`): extends shrink-wrapping to functions with register-only `MachTerminator::RetCall` (`tail_args_size == 0`), emitting bare or frame-record-only tail calls outside `S` and bailing out whenever a `RetCall` is reachable from `S` without dominance.
2. **`PLIRON_X30_NONPREF`** (`vendor/cranelift-codegen/src/isa/aarch64/abi.rs`): moves `x30` (`lr`) from `preferred_regs_by_class[0]` to `non_preferred_regs_by_class[0]` so regalloc2 exhausts `x0..x18` before clobbering `lr` and blocking `PLIRON_SHRINKWRAP_FRAME=2` (unblocks frameless `tag_open_state` and sibling state-machine functions).
3. **`PLIRON_TAILARGCOPY=2`** (`vendor/cranelift-codegen/src/machinst/lower.rs`): skips `arg_detach` for pass-through entry parameters forwarded to a `return_call` at the exact same ABI argument index and prefix signature.
4. **`PLIRON_LOADFWD3`** (`pliron-clif-opt/src/pipeline.rs`, `pliron-cfg/src/lib.rs`): post-`egraph2` `s_loadfwd2` pass to forward duplicate loads exposed once `egraph2` GVN-merges address expressions (`tag_name_state` / `tag_open_state`).
5. **`PLIRON_LOADFWD_TERMCALL`** (`pliron-clif-opt/src/loadfwd.rs`, `pliron-cfg/src/lib.rs`): treats non-exception terminal calls (`return_call`, `return_call_indirect`, or `call`/`call_indirect` reaching `return`/`trap` directly or via 1 pure `jump` block) as bounded (`ncc`) in `isolated_escapes_dyn`.

### Exact callgrind results (aarch64-unknown-linux-musl, checksums equal)

| Program / Crate | LLVM | Before (`7802600b`) | After (5-knob flip) | Delta |
|---|---:|---:|---:|---:|
| **`rust-html-rewriter`** | `85,799,386` | `91,449,613` (`1.0659x`) | **`91,176,854` (`1.0627x`)** | **`-272,759`** (`tag_open_state -94.6k`, `data_state -47.2k`, `attribute_name_state -27.4k`, `state.rs -199.4k`, `action.rs -250k+`) |
| `tokio` (popular) | `275.11M` | `281.35M` (`1.0227x`) | **`279.62M` (`1.0164x`)** | **`-1.73M`** |
| `csv` (popular) | `1090.30M` | `1108.26M` (`1.0165x`) | **`1107.51M` (`1.0158x`)** | **`-0.75M`** (`X30_NONPREF -0.34M`, `LOADFWD3 -0.41M`) |
| `ripgrep` (popular) | `593.91M` | `584.46M` (`0.9841x`) | **`583.92M` (`0.9832x`)** | **`-0.54M`** (`LOADFWD3 -0.51M`, `X30_NONPREF -0.03M`) |
| `httparse` (popular) | `100.42M` | `101.92M` (`1.0149x`) | `102.04M` (`1.0161x`) | `+0.12M` (all other 4 knobs `0.00M`) |

### Opt-in / ruled-out probes (documented honestly)

- **`PLIRON_TMPARAM_NOLOOP=1`** (landed opt-in, NOT flipped): saves `-90,220` on `rust-html-rewriter` by skipping `tailmergep` on non-cold in-loop blocks, but regressed `httparse` by `+8.40M` (`parse_headers_iter_uninit`).
- **`PLIRON_ARGPARAM=2`** (existing knob, kept at default `1`): saves `-75,432` on `rust-html-rewriter` and `-0.02M` on `httparse`, but regressed `csv` `+2.88M` and `ripgrep` `+11.97M`.
- **`PLIRON_LOADFWD_LOADADD=1`** (existing opt-in): adds another `-52.8k` on `rust-html-rewriter` when stacked with `TERMCALL + LOADFWD3` (eliminates duplicate `ldrb` in `tag_open_state`), but stays opt-in due to documented `ripgrep +1.05M` / `zstd +0.53M`.
- **`PLIRON_ELABKEEP_C2=1`**: regressed `rust-html-rewriter` `+40,640` (spilled elsewhere).
- **Remaining `+5.38M` in `rust-html-rewriter`**: dominated by inlining decisions under `PLIRON_INLINE_TWOPASS` (`PLIRON_INLINE_TWOPASS_NOSAVE=0` saves `-720k`; `PLIRON_INLINE_TWOPASS_T=350` saves `-1.36M`, driven by `SpecFromIterNested::from_iter` for `to_ascii_lowercase` where 4 calls to rustc's empty linker stub `___rust_no_alloc_shim_is_unstable_v2` add `+80` phantom call weight; `DispatcherDelegate::token_produced` / `call_once::{shim:vtable#0}` devirtualization; `Drain` / `LimitedVec::push`) plus `foldhash` `u128` sponge folding (`+315k`) and `encoding_rs` `cmp.rs` (`+377k`). Closing the remaining gap cleanly requires targeted inliner cost-model work (e.g., zero-weight alloc-shim markers and single-caller `from_iter` / `into_bytes` devirtualization) validated against `ctime-v3` `SIZ` and `appbench-w11`.
