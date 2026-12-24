# 2026-12-24: stepcache key hash, slp doomed pairs (polars_core compile cost)

Yardstick: polars_core, x86-64 Linux (big-vps, i7-7700). Exact insn:u
from `ab.sh stat`. Every run gets a fresh `PLIRON_CACHE_DIR`, so this is
the cold path: every lookup misses and every result is stored. The
output hash 5d67f82f33c9f157 is the same in every build below.

## Cache keys: xxh3 instead of SHA-256 (fc81617e)

The fc profile (2031.2G) had `stepcache::pipeline_lookup` at 35.6G:
- `state_hash` 26.3G;
- under it `stencil_hash` 23.7G: postcard serialization of the stencil
  8.5G, SHA-256 of the bytes 15.3G.

The i7-7700 has no SHA instructions, so `sha2` runs its software rounds,
about 20 instructions a byte. `pipeline_store` was 15.7G more, mostly
postcard serialization of the output for the disk write (10.4G).

The key hasher is now two xxh3-128 streams with different seeds, a
256-bit key. Collision resistance against an adversary is not needed,
because every hashed byte is the compiler's own function state.
Accidental collisions matter (a wrong hit is wrong code), so the key
stays 256 bits wide. Keys only decide hits, and a hit replays what a miss
computes, so the change cannot alter output. Existing on-disk entries
miss once.

| build | runs (G) |
|---|---|
| before (phisimp worklist) | 2024.48, 2023.56 |
| xxh3 keys | 2000.97, 2002.06 |

That is -22.5G (-1.1%). The SHA-256 rounds of every key write went, not
only the stencil's. Profile against fc:
- `pipeline_lookup` 35.6 -> 15.2G;
- `state_hash` 26.3 -> 10.0G, now 9.0G of serialization;
- `pipeline_store` 15.7 -> 14.2G;
- census "pipeline infra" 53.6 -> 26.6G.

On aarch64 macOS SHA-256 has hardware instructions, and the change is
within noise there (regex-syntax, 71.8-72.0G retired either way).
regex-syntax objects are identical between the two dylibs, cold and
warm, and a warm compile replays the same objects.

What is left is serde traversal. The lookup serializes the input stencil
to hash it (9.0G); the store serializes the output to write it (10.5G).
Hashing the stencil structurally, without serializing it, walks the same
fields. That was the scheme before cdc635f5, which moved to
serialize-then-hash because the `Hash` walk's small writes dominated. I
expect no large gain from going back.

## slp: doomed seed pairs

99.7% of the seed pairs xpack plans fail at `finish_plan`'s cost bound
(`2·kept + 5·heavy − emit_cost >= 1`). Building the plan before that
bound is `X::col`'s recursion, the `mem_range` checks of its load columns
and the `param_src`/`isolated` maps those need.

`col` adds a row only in its `Op` branch, which needs both values to be
results of insts of one vecable opcode. Its only cost-0 packs are `Vec`
(two `extractlane`s) and `Dup` (a repeat of an earlier column, so never
the first). `doomed_pair` checks the operands' defining opcodes. When no
column can become a row and the first column is not two `extractlane`s:
- `kept` is the seed row alone;
- `emit_cost` is at least 1 for the op plus 1 for the first column;
- so the bound fails, and the plan is not built.

`sqrt`/`fdiv` score 5 more and still get a plan. The skip is exact: the
plan is a pure function of the state, and the caller records the
failure the same way.

| build | runs (G) |
|---|---|
| xxh3 keys | 2000.97, 2002.06 |
| + doomed pairs (636c437d) | 1990.30, 1993.14 |

That is -9.8G. Profile: `s_slp` 41.0 -> 33.5G, `xpack_block` 21.7 ->
14.3G. std and clcg codegen hashes are identical to the base.

Since fc (2031.4G mean): licm, indvars, phisimp, the xxh3 keys and the
doomed pairs together give 1991.7G, -39.7G (-2.0%).

## Serialization: a faster postcard flavor (dropped)

After the xxh3 keys, the largest leaf under the stencil serialization was
`memmove` at 4.3G. Most of it is called directly from the serializers,
chiefly `ListPool`'s on the store path: `extend_from_slice` of each
varint, a few bytes at a time.

A postcard `Flavor` that pushed slices of up to 16 bytes one at a time
wrote the same bytes; a unit test compared it with `to_allocvec` and
`to_extend` on a parsed function. polars_core went 1990.30/1993.14 ->
1995.45/1997.60G, +4.8G. It was not committed. The cause was not
profiled; the ceiling there is about 3G.

## ISA flags text, once a thread

`fn_inputs` formatted the shared ISA flags into a string for every
function's key (`Flags as Display`, 0.37G). The text is now memoized per
thread, keyed on the flags' own 12 bytes (`PartialEq`), so the keys are
unchanged. Profile: `Flags::fmt` 0.37 -> 0G, `fn_inputs` 3.11 -> 2.98G.
The stat pair (1993.55, 1991.04G) is within noise of the doomed-pairs
pair.
