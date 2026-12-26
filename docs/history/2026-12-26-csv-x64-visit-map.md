# `csv` x86-64 `Row::visit_map` Deep-Dive & `PLIRON_SELORD_BSWAP` / `PLIRON_ICMPK_KEEP_SHARED` (`2026-12-26`)

Measured on `big-vps` (`valgrind-3.27.1` callgrind with `--dump-instr=yes`, exact 1-iter deltas, all checksums exact) at `4f1f5dc0` (LLVM `popular-csv`: `483,476,152 Ir`, `.text 422,815 B`; pliron `popular-csv`: `501,331,186 Ir`, `1.0369x`, `.text 444,784 B`).

## 1. `Row::visit_map` Breakdown (`59.25M` vs LLVM `deserialize_struct + 3 PhantomData = 50.85M`, `+8.40M`)

| Component | Exact Cost in `visit_map` | Root Cause / Status |
|---|---:|---|
| **Duplicate `memcmpk` `bswap` + 3-way `Ord::cmp` (`block225`, `block231`)** | **`~1.54M` Ir** (actual win **`-1.81M`**) | `memcmpk` saw `v377` enter `block227(v377)` so emitted `exact = true` (`bswap` + `ult/ugt` + `uext` + `isub`). After `egraph` rewrote `isub` to `select(lt, uext(gt)-1, uext(gt))`, `clifpeep::eval_cmp` lacked `iadd(bool01, K)` and `selord_icmp` lacked `icmp eq/ne (bswap x), K`. **Fixed by `PLIRON_SELORD_BSWAP`.** |
| **Unshared `lea [rsi - K]; cmp rdi` length checks (`25207..25220`)** | **`~0.60M` Ir** (actual win **`-0.27M`**, **`-0.13M`** incremental) | `clifpeep::icmpk` rewrote multi-use `v251 = isub v225, v189` (tested against `2`, `4`, `3`) into three separate `iadd(v225, -K) == v189` in `post_sweep`. **Fixed by `PLIRON_ICMPK_KEEP_SHARED`.** |
| **10 dead `Option::None` payload block params (`23c19..23ca8`, `251a4`)** | **`~1.2-1.5M` prologue + `535,928` loop `pxor`** | `block0 -> block1118` passes 17 loop-carried params: 7 discriminants (`id=0, name=-1, city=-1, lat=0, lon=0, pop=0, note=-1`) and 10 dead `None` payloads (`id.1=0, lat.1=0.0, lon.1=0.0, pop.1=0, name/city/note.{1,2}=0`). LLVM treats `None` payloads as `poison`/`undef` and emits only 7 discriminant stores (`21984..219b0`); pliron emits 12 separate `xor reg, reg`, 2× `mov reg, -1`, `pxor xmm0, xmm0` + 2× `movdqu`, and rematerializes `pxor xmm0, xmm0` (`251a4`, `535,928`×) in the loop header for `v132 = f64const 0.0`. Also drives a large share of the `+2.81M` `[rsp]` spills (`sub rsp, 0x148`). Open (`undef` payload / guarded block-param elimination). |
| **Self-copy across stack slot (`23cba`/`23cc2`)** | **`535,928` Ir** (`267,964`×) | `mov rbx, [rsp+0xa8]; mov [rsp+0xa8], rbx` on loop back-edges. Open (regalloc2 / spilled block-param coalescing). |
| **Jump table field dispatch (`2533b..2534b`)** | **`~1.4M` Ir** (`468,937`×) | `mov ecx, edi; lea rdi, [rip+0x79c]; movsxd rcx, [rdi+rcx*4]; add rdi, rcx; jmp rdi` vs LLVM's direct branch from each length/prefix check to the field arm. Open (switch/jumpthread). |
| **Inlined `PhantomData<u64/u32/f64>`** | Part of `+2.81M` `[rsp]` | All 3 scalar `DeserializeSeed` impls inlined into one `8,012 B` function vs LLVM's out-of-line `PhantomData`s. Open (inliner economics). |

## 2. Landed Fixes (opt-in commit, then default-on commit, `=0` off)

- **`PLIRON_SELORD_BSWAP`** (`pliron-clif-opt/src/clifpeep.rs`):
  - `eval_cmp` evaluates `iadd(b, c)` / `isub(b, c)` / `isub(c, b)` for `0/1` bool `b`, collapsing `select(lt, uext(gt)-1, uext(gt)) == 0` to `x == y`.
  - `selord_icmp` unwraps `bswap` under `icmp eq/ne` (`bswap(x) == K` -> `x == K.swap_bytes()`, `bswap(x) == bswap(y)` -> `x == y`, widths 16/32/64; relational `ult` untouched).
  - `CmpReuse::eq_k` aliases `x == K` directly to a dominating compare with equal constant bits (different `iconst` `Value` ID), enabling `edgeknown::retests` to delete both `block225` and `block231`.
- **`PLIRON_ICMPK_KEEP_SHARED`** (`pliron-clif-opt/src/clifpeep.rs`):
  - In `post_sweep`, skips `icmpk` rewriting `icmp eq/ne (isub a, b), c` when `c != 0` and the `isub` has `>= 2` total uses (keeping `c == 0` and single-use `isub` rewrites).
- Tests: `pliron-clif-opt/tests/selord_bswap_icmpk.rs` (3/3 passing, verifying both `=1`/`=0` gates and relational `ult` exclusion).

## 3. 9-Crate x86-64 Sweep (`4f1f5dc0`, exact 1-iter deltas, 9/9 exact checksums)

| Crate | `def` (`4f1f5dc0`) | `bswap` | `keep_sub` | `both` | `.text` (`both`) |
|---|---:|---:|---:|---:|---:|
| **`csv`** | `501,331,186` | **`-1,808,757 (-0.36%)`** | **`-267,964 (-0.05%)`** | **`-1,942,739 (-0.39%)`** | **`-64 B`** |
| `ripgrep` | `627,641,514` | `+519` | `-1,137` | `+735` | `-400 B` |
| `tokio` | `286,180,711` | `-7` | `-8` | `-8` | `0 B` |
| `httparse` | `126,420,012` | `0` | `0` | `0` | `0 B` |
| `image` | `445,903,536` | `+8` | `-8` | `-8` | `-32 B` |
| `rayon` | `76,451,786` | `+1,634` | `-160` | `+1,623` | `0 B` |
| `blake3` | `30,221,691` | `0` | `0` | `0` | `0 B` |
| `zstd` | `343,272,099` | `0` | `-1,595` | `-398` | `-112 B` |
| `sha2` | `102,732,088` | `0` | `0` | `0` | `0 B` |
| **Total (9 crates)** | — | **`-1,806,603`** (`-256 B`) | **`-270,872`** (`-336 B`) | **`-1,940,795`** | **`-608 B`** |

`csv` x86-64 moves from `501,331,186` (`1.0369x`) to **`499,388,447` (`1.0329x` vs LLVM `483,476,152`)** — and `-608 B` `.text` across the 9 crates.
