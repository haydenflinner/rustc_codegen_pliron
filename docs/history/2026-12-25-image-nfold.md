# 2026-12-25: image's tap loop (nfold0, ivptr through a param, bcheck nested)

Runtime polish lane: image's `resize` + `horizontal_sample`, the largest
item left after the image arc (+5.1M exact against LLVM at 1.0453x).

## What the gap was

On macOS LLVM's 8-wide `ld4` tap loop never runs on this workload (the
taps per pixel are fewer than 8). The real difference was our tap loop:
`Enumerate<slice::Iter<f32>>`'s `Option` test stayed a niche
(`select c, 0, p == 0`), so the loop was not counted and the header kept
a join. `PLIRON_NFOLD_EARLY=1` (step `nfold0`, opt-in since 2026-12-23)
already folded it; it had been held back for blind-sig +0.19%.
bcheck does not version image's tap loop, so the win is all `nfold0`'s.

## The three things default on needed

1. **blind-sig `mac::long` (+0.19%).** With the early fold `jtr0`
   threaded the outer `enumerate` loop and left the inner loop's base as
   a parameter of a block with one predecessor; `ivptr`'s linear walk
   stopped there and the index loop stayed index-addressed. `ivptr` now
   resolves a single-predecessor block parameter to its edge argument (up
   to 8 hops) before the `iadd`/`isub`/`imul`/`ishl` walk
   (`ivptr::single_pred_params`, `lin_sp`; `PLIRON_IVPTR_PARAM`). Repro:
   684.8M default -> 651.4M with both (LLVM 635.9M). Test
   `pliron-clif-opt/tests/ivptr_param.rs` (a two-edge parameter is still
   refused).
2. **regex `Utf8Sequences::next` (+9%, regex +0.20%).** The early step
   ran the whole niche fold, discriminant form included
   (`PLIRON_NICHE_DISCR`: both select arms constant). It decided
   `&start[..n]` with `n = select c, 3, 4` against 5 before `jtr` could
   copy `encode_utf8`'s stores per length. `nfold0` now folds pointer
   niches only (`niche::run_with_niche_discr(.., false, false)`); the
   discriminant form waits for `vrp` as before. Image unchanged by the
   restriction (1.034x vs 1.035x macOS instructions). A first theory
   (constant branches `nfold0` leaves) was measured and was not it.
3. **core bignum `mul_digits`.** With the fold, bcheck versioned the
   inner limb loop for its single check: a 12-instruction guard per outer
   trip, +1.8% instructions and +12% cycles on a repro (1156M/156M ->
   1177M/176M). bcheck now refuses a loop nested in another when it would
   version for fewer than two real checks (`PLIRON_BCHECK_NESTONE`):
   1118M/141M, better than the default before any of this. Test
   `pliron-clif-opt/tests/bcheck_nestone.rs` (fails without the knob).
   Alone it is static weighted std -0.52% (7 better, 0 worse), clcg
   -0.11% (36 better, 1 worse).

`PLIRON_NFOLD_EARLY_A64` and `PLIRON_IVPTR_PARAM_A64` are read on aarch64
only, where this was measured (`=1` of the plain names on any target,
`=0` of the plain names off everywhere); `PLIRON_BCHECK_NESTONE` is
target-free.

## Numbers (all three on)

image:

| | before | after |
|---|---:|---:|
| exact (callgrind) | 1.0453x | **1.0259x** |
| macOS instructions | 1.1069x | 1.0330x |
| macOS cycles | 1.1778x | 1.0711x (another run 1.053x; loaded machine) |

`resize` + `horizontal_sample` exact 140.29M against LLVM's 140.92M
(was +5.1M).

Held-out exact (callgrind):

| program | before | after | |
|---|---:|---:|---:|
| blake3 | 46,972,380 | 46,972,380 | identical |
| pulldown | 46,577,808 | 46,577,795 | flat |
| regex | 45,064,027 | 45,048,205 | -0.035% |
| compression | 38,492,060 | 38,508,106 | **+0.042%** |
| html | 92,741,627 | 92,596,755 | -0.157% |
| json | 46,279,277 | 46,279,569 | flat |
| protobuf | 59,795,900 | 59,796,825 | flat |
| blind-sig | 30.770-30.772M | 30,772,630 | within noise (±30k) |

**Accepted:** compression +0.042% is `BrotliPopulationCost` +11k, from
`nfold0` (a niche folded early changes which loop `jtr` threads). Not
chased: html's -77k (`exec_without_attrs`) and -74k (`serialize_self`)
are larger than it.

Popular crates (macOS, 3 rounds, instructions against LLVM): ripgrep,
rayon, sha2, blake3 flat; httparse -0.2%; csv +0.05%, arrow 1.3509x ->
1.3523x (+0.1%; cycles 0.994x -> 1.009x on a loaded machine, and with
`nfold0` alone arrow was 1.3503x -> 1.3504x);
tokio 1.2213x -> 1.2208x; zstd +0.2% on macOS but exact 331.56M ->
331.47M (-0.03%). wasm bench module 99,981 -> 99,974 B, geomean 0.872 ->
0.873 (noise).

Corpora: `clif-check report --check` std 3661 ok / 468 inconclusive (as
the base), clcg every 4th 8422 ok / 844 inconclusive, no failure. Static
weighted with all three: std -0.009% (22 better, 5 worse; the worst is
`mul_digits` 185 -> 258, punroll's copies, which the repro shows faster:
the weighting counts each copy), clcg -0.104%.

## What is left in image (+6.26M exact)

fdeflate `write_bits` + `write_data` +4.9M (the caller's growth budget),
png `filter_internal` + `filter` +4.4M (`chunks_exact`: three length
tests a trip), `read_compressed`/`read` +1.1M net, `crc32fast` pmull
+1.0M, the 1-D blur filters +0.9M; Paeth unfilter -5.2M in our favour.
On macOS cycles `horizontal_sample`'s per-pixel tail still branches on
`t < 0` per channel and reloads about six spilled values a pixel (the
255.0/256.0 vectors, buffer pointers): register pressure in the big
function; a standalone copy of it beats LLVM. Paeth unfilter samples
2181 against LLVM's 1678 with fewer exact instructions.

## Next: fdeflate `write_bits` and the two-pass score's small slots

`write_bits` (`Compressor<Cursor<Vec<u8>>>`, instantiated in the driver
crate) has five sites in `write_data` (all end up inlined) and five in
`write_run`; `write_run`'s three tail sites were `reject (score)`, cost
222 against t = 170 (the two-pass threshold, `170/320` of a base limit
of 320). LLVM inlines all of them (`write_run` 1,172 bytes with five
copies, about 50 instructions each; ours out of line is 100).

Two probes first:

- `PLIRON_INLINE_PROBE` did nothing whenever the two-pass score applied:
  it zeroed `cost` and the two-pass/lean rules then set `cost` again.
  `probed` now also exempts the score test (measurement probe; default
  output unchanged). With it, `PLIRON_INLINE_PROBE=write_bits`: image
  exact 1.0259x -> 1.0150x (`write_bits` -3.03M, `write_run` +0.41M).
- `PLIRON_INLINE_COSTTRACE=<symbol>` now lists every op the walk counts
  (`costtrace-op`, `pliron::inline_cost=debug`) and says which walk it
  was (`lean=`, `skip_slotmem=`). `write_bits`' 229 counted ops
  (202 after the dead-op pass): 55 `gep`, 53 `load`, 50 `store`, 26
  `icmp`. The two-pass walk keeps slot memory counted
  (`PLIRON_INLINE_TWOPASS_SLOTMEM`, for SHA and bigint state buffers),
  so the `io::Result<usize>` temporaries the `?` chain threads through
  8- and 16-byte slots count in full, and the constant `gep`s that only
  address a skipped slot access stayed counted in every lean walk (the
  dead-op pass did not know their users were free).

`PLIRON_INLINE_SMALLSLOT=<bytes>` (opt-in): in a lean walk, loads and
stores of a non-escaping slot of at most that many bytes are free even
where slot memory is kept, and ops whose users are all skipped accesses
are dead. `write_bits` lean 202 -> 95 (cost 115), all three sites taken.
`PLIRON_INLINE_SMALLSLOT_LEAF=1` limits it to the two-pass walk of a
callee with no warm call.

| | `=16` | `=16` + `_LEAF` |
|---|---:|---:|
| image exact | 1.0259x -> **0.9918x** | 1.0259x -> 1.0148x |
| held-out exact | html -0.80%, json -0.87%, blind-sig -0.42%, pulldown -0.13%, compression -0.13%, regex -0.03%, **protobuf +0.27%** | **protobuf -0.68%**, json +0.085%, blind-sig -0.05%, rest within 0.02% |
| ripgrep | Linux exact -1.9% (PikeVM `search_imp` -11.3M); **macOS instructions +0.65%** | not measured |
| popular (macOS instr) | image 1.034x -> 1.000x, tokio -0.3%, arrow -0.2%, rest flat | not measured |
| ctime SIZ (14 inputs) | 1.063x -> **1.095x** (regex-syntax 1.11 -> 1.24, syn 0.65 -> 0.75) | 1.063x -> **1.078x** (miniz 1.17 -> 1.23, regex-syntax 1.11 -> 1.14) |
| held-out `.text` | +0.7% .. +4.7% (json), ripgrep +4.9% | json +0.5%, protobuf +0.6% |

The image gain beyond `write_bits` under `=16` is `ImageBuffer::new`
(807 raw ops, 16 warm calls: cost 262 -> 155) inlined into
`horizontal_sample`, `vertical_sample` and `resize`: the output buffer's
fields become SSA values in the pixel loops (`horizontal_sample`
-4.45M; `vertical_sample` grows and stays out of `resize`, -1.1M).
`resize` + both samplers 134.7M against LLVM's 140.9M.

Both forms buy speed with code size on an axis PARITY records as closed
(SIZ 1.068x, score 95), so both stay opt-in pending that call. CMP was
not measured cleanly (single runs on a loaded machine, one of them
during a dylib rebuild).

### Flip (`=16` default, coordinator decision)

Precondition: ripgrep's macOS +0.65% against Linux's -1.9% exact.
Placement check by hand (`bench/popular/run.py ripgrep`, 5 rounds, each
side at `PLIRON_PLACE_PHASE` 0, 36, 24, 12), macOS instructions per
iteration:

| phase | default | `=16` |
|---:|---:|---:|
| 0 | 599.24M | 602.60M |
| 36 | 605.02M | 604.75M |
| 24 | 605.10M | 604.85M |
| 12 | 605.05M | 604.78M |

The default's phase-0 build is the outlier (5.8M under its own other
three phases); paired by phase `=16` is -0.27M (-0.045%) at every other
phase. Placement, not code: flipped. A samply profile of the two phase-0
binaries also has `search_imp` at 1,469 against 1,754 cycle samples.
SIZ: 1.063x -> 1.095x on the single-run ctime, accepted by the
coordinator as the price of image below LLVM and the four held-out
gains; protobuf +0.27% accepted with it.

Gate fallout of the flip: `PLIRON_INLINE_SMALLSLOT` also lowers plain
lean counts (ops that only address skipped slot accesses are dead), so
the opt-in `PLIRON_INLINE_V8CAP` calibration (4.4 B per lean op, from
rapier2d) now reads low: the `inlinev8cap` stanza's `mix` is 15 lean ops,
was 30 (cap resized 30 -> 20). Recalibrate before using V8CAP. The
`inline_specref_lean` test registers its callee's own slot at 32 bytes so
the two-pass baseline it tests still counts the slot traffic.
