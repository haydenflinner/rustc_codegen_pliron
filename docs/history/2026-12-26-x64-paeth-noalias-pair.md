# x86-64 `png::filter::unfilter` (`paeth`) `uload8` `noalias` re-derivation

Date: 2026-12-26
Base: `99f546e1` (`origin/main`, with `SROA_CALLREAD`, `LOADPRE_DEPTH`, `LOADPRE_X64_NORMW`, and `PLIRON_PLACE_OPT_JMP=2` default-on; x86-64 `big-vps` release dylib, `callgrind` exact `Ir` counts)

## 1. Current-main state

The 3 redundant `movzbl` reloads of `prev[0..2]` in `png::filter::unfilter`'s
3-bpp `paeth` loop (`png-0.18.1/src/filter/paeth.rs`: `c_bpp = [p[0] as i16,
p[1] as i16, p[2] as i16]` after writing `c[0..2]`) are still present on
`f8d3aaf5`/`99f546e1` (`57,175,438` x2; `0x80265..0x80270`, `942,820` iters
each).

In `loadfwd` / `loadfwd2`, `block400` (3-bpp) uses plain `v4 + off` and
`v2 + off` (no `isub` at all in `block400`; `isub.i64 v2, v4` in sibling
8-bpp/4-bpp arms is introduced later at `vrp_late`, *after* `loadfwd2`):
- `noalias = {v4, v2}`, `deref = {v4: (0, true), v2: (0, false)}` (`v2` is
  `previous: &[u8]`, read-only and `noalias`).

## 2. Two prototypes tested (both negative on `image`)

### Prototype A: `PLIRON_LOADFWD_LOADADD_DYN=1` (rejected)

Extended `PLIRON_LOADFWD_LOADADD` by (a) sheltering `dyn_owner` children in
`kill()`/`kill_st()` from stores unrelated to isolated/nocapture `owner`, and
(b) allowing same-root `isub(a, b)` (like `(v2 + len) - v2`) while marking the
`isub` result bad.

- **`png::filter::unfilter`**: unchanged (`57,175,438 -> 57,175,438`). `V(v2)`
  still escaped at `v2781 = iadd.i64 v2, v2780; jump block1095(v2776, v2781,
  v3590)` in a sibling arm.
- **`csv`**: regressed **`+8,599,592` x1 / `+17,199,184` x2**
  (`csv-core-0.1.13/src/reader.rs:1155` `+6.03M`, `:675` `+2.81M`, `:668`
  `-1.46M`, `csv-1.4.0/src/writer.rs:1068` `-1.00M`).
- **`image`**: flat (`414,529,957 -> 414,532,192` x1).
- **`rayon`**: flat (`95,095,523 -> 95,095,524` x1).
- **`zstd`**: `-149k` x1 (`574,215,015 -> 574,065,706`).

### Prototype B: `PLIRON_LOADFWD_NOALIAS_PAIR=1` (fired cleanly, net regression from GPR spills)

O(n) memoized DFS mapping pointers derived solely through `iadd`/`param_src`
from a unique `noalias` entry param to `(base_param, is_readonly)`. In
`kill()`/`kill_st()`, sheltered loads from a `ReadOnly` `noalias` param against
stores through a distinct `noalias` param.

- **`csv`**: **0 delta** (`845,849,439 -> 845,849,439` x1,
  `1,343,432,347 -> 1,343,432,347` x2).
- **`zstd`**: **0 delta** (`574,215,015 -> 574,215,015` x1,
  `900,176,055 -> 900,176,055` x2).
- **`rayon`**: flat (`95,095,523 -> 95,095,523` x1, `+5,142` x2).
- **`image`**: **`+943,402` x1 / `+1,886,804` x2**
  (`414,529,957 -> 415,473,359` x1; `png::filter::unfilter`
  `57,175,438 -> 59,062,242` x2).

Exact `callgrind` line diff (`nap0.2` vs `nap1.2`):

| delta (`x2`) | `nap0` | `nap1` | site |
|---:|---:|---:|---|
| **`-2,832,000`** | `28,320,108` | `25,488,108` | `png-0.18.1/src/filter/mod.rs:278` (**all 3 `uload8` reloads eliminated: `-3 × 944,000`**) |
| **`+4,718,820`** | `3,791,340` | `8,510,160` | `png-0.18.1/src/filter/mod.rs:273` (**`+5` spill/reload/copy insns per pixel**) |

## 3. Conclusion

Both prototypes were reverted rather than leaving unused code on `RootSet`.
Forwarding the 3 `prev[0..2]` `uload8` reloads in `png::filter::unfilter` is
strictly worse on x86-64 because the 3-bpp `filter_paeth_stbi` loop already
exhausts all 15 GPRs: replacing 3 L1 `movzbl (%rdx, %r10)` reloads with
values carried across the entire loop body forces `+5` spill/reload/copy
instructions per pixel (`+1.89M` x2 net). The real remaining gap in
`paeth::unfilter` is bytes 1–2 `i16x8` vectorization (which also eliminates
the GPR pressure) or register-pressure-aware load forwarding / rematerialization.
