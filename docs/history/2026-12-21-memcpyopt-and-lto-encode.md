# regex-automata: memcpyopt forward checks and the embedded IR encode (2026-12-21)

The last two concentrated items from the regex-automata profile
(`2026-12-21-regex-automata-cmp-reprofile.md`): `memcpyopt::run` at
0.28 s, nearly all of it `try_forward_sret`, and the embedded LTO IR
encode (`lto_ir::encode_module_stream`) at about 0.2 s. Both cuts are
byte-identical. All 92 objects of the 14 `ctime-v3` inputs are equal,
the embedded payload included. Together: regex-automata retired
instructions **134.9 G → 133.0 G (−1.4%)**, `c95bd770` against
`d87c2081`, three runs each in one session (134.92, 134.95, 135.04
against 132.97, 132.99, 133.26). Host: aarch64-apple-darwin, load 5
to 11.

## 1. `memcpyopt::try_forward_sret`

### Why it cost 0.28 s

The cause is volume. The scan is not quadratic and does not repeat
lookups. Counters on one regex-automata compile (all CGUs):

| what | count |
|---|---|
| copies reaching `tmp_flow` (candidates) | 11,631 |
| of those forwarded | 8,712 |
| `dst_reader_scan` calls | 9,120 |
| their op steps | 1.94 M (213 per call; 81 calls over 4,096; none over the 32,768 budget) |
| block visits / distinct blocks | 325 k / 280 k (1.16 visits per block) |
| IR ops in the functions at the time | 593 k |
| `base_touches` walks | 25,576 (2.8 per candidate) |
| of which escaped (whole-function wild scan) | 774, scanning 877 k ops |

Most candidates are forwarded, and each forward proves its safety with
several backward scans over `dst`'s cone. Across the crate the reader
scans step through about 3.3 times the IR. A per-copy bound on the
whole function would be 34 M steps, so the cone limit is working, and
no scan reaches its budget. The cost was the constant per op: about
47 ns per step. Each step did two hash lookups (`wmap`, `touch`), and
each block also took a forward pass for `first_reader`. `add_ranges`
cloned its interval set to answer "grew?". `base_touches` repeated the
same use-cone walk (and the same whole-function wild scan) for up to
five byte ranges of one `dst`.

### What changed (`fd1cc61a`)

- `base_touches` is split into `base_walk` (the use-cone walk and the
  wild classification, which do not depend on the range) and
  `BaseWalk::touches(off, len)`, which replays the recorded accesses in
  walk order, then the wild ops in region order. The map, and its
  iteration order, is the one a direct walk builds: `dst_reader_scan`
  seeds its worklist from that order, and its step budget depends on
  it. `try_forward_sret` keeps one walk per candidate
  (`base_touches_in`). The IR does not change until the forward commits.
- `dst_reader_scan` does one lookup per op (writer ranges and `dst`
  touch together). It finds `first_reader` only when the break test
  first asks for it.
- `add_ranges` answers "grew?" without a clone: a range inside one
  interval of the normalized set adds nothing, and any other range
  grows it. `range_insert` merges in place. Test
  `range_ops_match_sort_and_merge` checks 20,000 random sequences of
  inserts, unions and subtractions against the sort-and-merge versions.
  It fails if a touching interval is not merged.
- The coverage route scan and the `dst` marker scan do one lookup per
  op and reuse their op buffer.
- Reporting only: `PLIRON_TIMING_CPU=1` now also makes the IR pass
  timer (`pt!`, written to `PLIRON_TRACE_FILE`) report thread CPU time,
  as the CLIF steps already did.

### Result

memcpyopt thread CPU summed over CGUs (`PLIRON_TIMING_CPU=1
PLIRON_TRACE_FILE`), three interleaved runs each:

| | memcpyopt ms |
|---|---|
| `c95bd770` + timer | 268, 265, 276 |
| `base_touches` walk shared, one lookup per op | 242, 222, 231 |
| + `add_ranges`/`range_insert` without allocation | 205, 209, 211 |
| + merged lookups in the route scans | 203, 213, 209 |

**269 → 208 ms (−23%)**. `srcfwd` (about 135 ms, a separate entry
point) is unchanged. What remains is the per-op walk itself. pliron
blocks have no O(1) length, so the step budget needs the walk. Block
revisits are rare (1.16x), so a per-scan block cache would not help.
Sharing scans across candidates would need invalidation after each of
the 8,712 forwards, because a forward erases `m`, the temporary and its
markers, and inserts rebased GEPs. That costs more than it saves.

## 2. The embedded IR encode, against LLVM's bitcode

This was measured only. Whether the payload is embedded is not
changed. The same compile was run with `-C embed-bitcode=no` on each
side; the difference is what each backend pays for the IR it embeds.
Retired instructions, median of three, one session:

| | embed (default) | `-C embed-bitcode=no` | cost of the payload | payload in the rlib |
|---|---|---|---|---|
| LLVM | 78.27 G | 77.58 G | **0.69 G** (0.9% of its compile) | 3.94 MB bitcode, not compressed |
| pliron `fd1cc61a` | 133.76 G | 130.16 G | **3.60 G** (2.7%) | 2.45 MB, deflate level 2 |
| pliron `d87c2081` | 133.21 G | 130.16 G | **3.05 G** (2.3%) | 2.45 MB, byte-identical |

The encode is disproportionately expensive. It costs 4.4 times
LLVM's for a payload that is smaller once compressed. The reason is
the size of the format before compression. With `PLIRON_LTO_Z=0` the
payload is **22.5 MB**, 5.7 times LLVM's bitcode. Every `SerOp`
carries its op name as a string (`llvm.add` on every add) and every
attribute key as a string, and every op is a struct of four `Vec`s.
Deflate brings it down to 2.45 MB. Without deflate the compile retires
the same instructions (133.3 G), because writing and archiving
22.5 MB costs what deflating it saves. Inside the encode
(`d87c2081` profile): `encode_body` building the records is 50%,
deflate 28%, dropping the records 11%, postcard 7%.

The byte-identical cut (`d87c2081`): `encode_body` formatted every
op's `OpId` into a new `String` through `Display` (10% of the encode).
The op name now comes from a static table keyed by the op's concrete
`TypeId`, as a `Cow<'static, str>`. postcard writes a `&str` exactly as
it writes a `String`. Attribute keys are copied with
`as_ref().to_owned()` instead of being formatted. Result: −0.55 G
retired instructions (−15% of the encode, −0.4% of the compile).

What remains (about 2.4 G above LLVM, 4% of regex-automata's 55 G gap
to LLVM) is the format. Interning op names and attribute keys into
per-module tables, and writing ops directly instead of materializing
`SerOp` records, would shrink the raw stream and the work. That changes
the payload bytes and the LTO reader, so it is a format decision and is
not done here. A streaming serializer that writes the current bytes
without the records would keep the bytes. It would save the
build-and-drop part (about 60% of what is left) for a hand-written
mirror of postcard's encoding of `SerFunc`.
