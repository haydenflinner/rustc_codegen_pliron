# 2026-12-25: the Linux edit cascade, attributed (the final close)

`2026-12-25-compile-time-close.md` reported a one-line release edit of
ripgrep's `rg` crate at 1.12x stock on Linux and 0.73x on macOS
(`-Cdebuginfo=0`; three `body` edits, `--seed 1`). It named the cause as
"facts cascading key-A hits into key-B misses". This note attributes every
missed CGU to its cause and checks whether any of it is conservative
overreach that an exact change could remove. The answer: Linux does not
cascade more. The cascade is partition churn, not facts. The overreach that
exists is worth a few percent at most.

## 1. The instrument

`PLIRON_CGUCACHE_PARTS=1` (observability) now also traces, per CGU on the
pool path:
- `cgucache-attrB`: the CGU's ordinal, key A and key B;
- `cgucache-attrQ`: for each adopt query, a hash of the merged facts it
  reads and the ordinals that published the key
  (`State::adopt_digest_parts`);
- `cgucache-attrOut`: a hash of its output (object, IR and assembly text),
  stored or fresh.

`harness/cgucache_attr.py BASE.log EDIT.log` diffs two builds' traces.
editsweep keeps both logs: `base.log`, and `eN.warm.log` for each edit. The
script classifies every CGU of the edited build:

| class | meaning |
|---|---|
| `A: ir` | its module bytes changed |
| `A: residue/cfg` | same module bytes, another key part moved (ELF: a rename, since the residue hashes the name) |
| `B: ord` | key A hit, but the ordinal moved |
| `B: facts` | key A hit, same ordinal, but adopted facts changed; the changed keys are listed with their publishers |
| `(same out)` | suffix on a B class: the output came out byte-identical anyway |
| `hit B (other entry)` | replayed an entry an earlier edit of the sweep stored |

## 2. Linux does not cascade more

Wider sample, same on both hosts:
- `editsweep --n 4 --seed 2 --kinds body,inline,literal,delstmt --no-ref`;
- 14 edits that compile (2 literal edits do not);
- release, `-Cdebuginfo=0`, defaults (CGU tier on);
- instructions of the crate's rustc (macOS `time -l`, Linux `perf`
  `instructions:u`).

| | macOS | Linux |
|---|---|---|
| stock cold | 120.30G | 67.60G |
| our cold | 231.08G | 173.88G |
| edit median (editsweep's) | 29.85G = **0.248x** stock | 29.26G = **0.433x** stock |
| edit mean | 69.03G = 0.574x | 47.26G = 0.699x |
| cascades (over 50G: 7 to 16 of 17 CGUs missed) | 6 of 14, mean 127.0G = 1.06x | 5 of 14, mean 93.9G = 1.39x |
| the other edits, median | 26.8G = 0.22x | 18.25G = 0.27x |

Per edit, warm G (`m` = macOS misses of 17, `l` = Linux):

| edit | macOS | Linux | m | l |
|---|---|---|---|---|
| e1 body `defs.rs` `doc_short` | 125.40 | 102.51 | 15 | 15 |
| e2 body `version.rs` `runtime_cpu_features` | 28.58 | 29.26 | 1 | 2 |
| e3 body `parse.rs` `fmt` | 29.85 | 39.15 | 2 | 5 |
| e4 body `logger.rs` `log` | **94.85** | 15.91 | 13 | 1 |
| e5 inline `lowargs.rs` `is_optional_flag` | 15.05 | 10.83 | 0 | 0 |
| e6 inline `messages.rs` `set_messages` | 24.54 | **80.32** | 1 | 12 |
| e7 inline `hiargs.rs` `haystack_builder` | 28.47 | 22.65 | 1 | 1 |
| e8 inline `config.rs` `args` | 173.42 | 119.24 | 16 | 16 |
| e9 literal `help.rs` | 29.03 | 18.25 | 1 | 1 |
| e12 literal `nushell.rs` | 25.16 | 23.29 | 1 | 1 |
| e13 delstmt `main.rs` `files` | **97.66** | 56.68 | 14 | 7 |
| e14 delstmt `man.rs` `generate` | 144.23 | 110.64 | 16 | 16 |
| e15 delstmt `bash.rs` `generate` | **126.39** | 16.55 | 15 | 1 |
| e16 delstmt `powershell.rs` `generate` | 23.82 | 16.33 | 1 (12 from e15's entries) | 1 |

**The 1.12x was the sample.** The closing note's three edits included two
cascades on both hosts. Over 14 edits Linux cascades less often than macOS:
5 against 6.

**Which edit cascades is chaotic per host.**
- e4 cascades on macOS only, and e6 on Linux only.
- e13 and e15 cascade on macOS; on Linux, e13 is partial and e15 does not
  cascade.
- The two partitions start from target-specific sizes (aarch64 against
  x86-64 code estimates), and a tiny difference decides whether the
  greedy unions cascade.

**The ratio gap is the denominator.** Edit/stock = cold/stock x edit/cold.
- Linux stock is relatively cheap: our cold build is 2.56x stock there
  against 1.91x on macOS.
- So each CGU we recompile costs more against stock on Linux.
- Measured as a fraction of our own cold build, the edits are close: median
  0.168 (Linux) against 0.129 (macOS).
- The earlier three edits: 0.438 against 0.382.

This part is inherent to the backend's per-CGU cost against LLVM on each
ISA. It is not invalidation.

## 3. The invalidation chain

Every missed CGU in the 14 edits on both hosts, by class. The stage-A and
stage-B costs below are estimates from edit differences: e2 against e3 on
Linux.

**`A: ir` (partition churn): the cascade.**
- In 9 of the 11 cascades, 9 to 15 CGUs changed module bytes. The other
  two are Linux e13 (3) and e6 (4); see the e6 paragraph below.
- A body edit touches one function. Its copies (xcgu, cut-edge) reach at
  most four other CGUs (`2026-12-25-cgu-tier.md` §4).
- The rest is the affinity repartitioner. The edit changes a few call edges
  (rustc's MIR inlining), their weights move, and the greedy unions under
  size caps regroup hundreds of roots. Module sizes in a cascade reshuffle
  by megabytes: macOS seed-1 e1 `cgu.11` 6.11 -> 3.43 MB, `cgu.14` 2.65 -> 6.42 MB.
- The IR differs for real. The partition is the unstable part, and §4 of
  the tier note already tried five stable placements: each cost code size
  or parallelism, or churned anyway.

**`B: facts`: churn seen through the adopt edge.**
- 1 to 4 CGUs a cascade on macOS, 0 to 5 on Linux.
- A CGU adopts facts only from lower ordinals. When churn moves an item
  between CGUs, the set of lower-ordinal publishers of its key changes, so
  the merged facts change.
- Linux seed-1 e3 `cgu.02`: one key of 535 changed. `StrSearcher::next_match`
  was published by ordinal 4 and, after the edit, by no ordinal below 5.
- Linux seed-1 e1 `cgu.01`: 54 keys of 426 changed. Their publishers went
  from `{2}` to none and the other way round.
- The adopt really sees different facts. It is a necessary dependence, not
  a stale key.

**`(same out)`: the information-level overreach.**
- Of those B misses, the output came out byte-identical in 12 CGU-builds on
  macOS and 5 on Linux, over the 14 edits.
- A CGU's output depended on the facts it read, but not on the ones that
  moved.
- A key B miss costs about a third of a CGU. Stage A is replayed, and the
  pipe tier replays most of the CLIF pipeline of unchanged functions.
  Linux seed-2 e3 against e2: two renamed CGUs and one B miss cost about
  10G.
- The ceiling is about 12 x 3G / 14 ≈ 2.6G an edit on macOS and about 1G
  on Linux: 1 to 3% of the mean edit.
- The exact tightening would be a third key taken after `iropt_tail` (post-
  adopt module bytes and State residue). `residue`'s exhaustive destructure
  would have to hold at that point too. At this ceiling it is not built.

**`B: ord` and the ELF rename: the one Linux-specific class.**
- rustc numbers CGUs by size. An edit that changes a size rank renames CGUs
  whose content did not change.
- ELF and COFF objects carry the CGU name as their file symbol, so key A
  hashes it; Mach-O objects do not. On Linux a renamed CGU therefore misses
  key A. Counts: seed 1, e1 1 and e3 2; seed 2, 9 CGU-builds over 14 edits.
- Tried: `PLIRON_CGUCACHE_RENAME=1`. Key A without the name. Entry B records
  its compile name, and a hit under another name overwrites the one
  occurrence in the object (same length, NUL-delimited). Two results:
  1. **The renamed CGUs hit key A and still missed key B (`B: ord`).** The
     ordinal follows the same size rank (zigzag: 9 -> 11, 10 -> 8, 12 -> 10),
     so a renamed CGU adopts from another set of publishers. That is again a
     real dependence. The rename saved stage A only: seed-1 e1 102.54 ->
     102.49G, e3 76.46 -> 76.41G, every object equal to the tier-off build.
  2. **The patch is unsound on ELF, and the oracle caught it.** A test leg
     (an aarch64-linux rlib under `PLIRON_REPART=0`, with an edit that makes
     one module the largest) got the renamed CGUs to replay
     (`renamed=4`). `PLIRON_CGUCACHE_CHECK=1` then panicked: the patched
     object differed from a fresh compile at equal size. The `object`
     crate sorts its string table by reversed suffix, for tail merging, so
     the file name's position, and with it other symbols' `st_name`
     offsets, depends on the name's bytes.
- **Linux e6 is where these classes count.** Its 12 misses were 4 `A: ir`,
  4 renames (their ordinals moved too) and 5 `B: facts`, 4 of them `same
  out`: 80.32G, against 24.54G on macOS, where the same edit cascades into
  nothing. A scheme that replayed renamed CGUs whatever their ordinal, and
  same-output CGUs, would have saved about 8 x 3G there. Over all 14 edits
  it adds up to about 14 x 3G / 14 ≈ 3G an edit on Linux, about 6% of the
  mean edit.
- A correct patch would rebuild the ELF string table and symbol table. Its
  payoff is the stage A of 1 to 4 CGUs on the edits that rename. With
  stable ordinals as well, the ceiling is about 9 x 3G / 14 ≈ 2G an edit on
  Linux. Both were dropped. The knob is not in the tree.

**Lines.** A body edit moves every later line of its file, and with it the
panic `Location` constants: real object changes (tier note §4).

## 4. Other levers measured

**`PLIRON_CODECACHE=1`** (per-function compile cache) on top, macOS, seed 1:
- edits 125.06 / 28.75 / 88.97G -> 123.66 / 25.69 / 86.14G (-1.1%,
  -10.6%, -3.2%);
- cold 230.58 -> 233.87G (+1.4%).
- Not a lever for the cascade.

## 5. Where the war ends

- **Warm identical rebuild:** 0.12x stock (macOS) and 0.15x (Linux).
- **One-line release edit, 14 edits of four kinds:**
  - median 0.25x stock (macOS) and 0.43x (Linux);
  - about one edit in three cascades (6 of 14 on macOS, 5 on Linux), at a
    mean 1.06x (macOS) and 1.39x (Linux) stock.
- **The cascade** is the affinity repartitioner regrouping CGUs under an
  edit. The facts and the ordinals mostly carry that churn on. The classes
  that are conservative and exactly removable (same-output facts, renamed
  CGUs) are worth about 6% of a Linux edit together. Removing them needs a
  post-adopt key and an ELF table rewrite, and neither was built.
- **The open item stays** a partitioner that is balanced, local and stable
  at once. rustc's own placement (`PLIRON_REPART=0`) is stable but costs rg
  `__text` +3.6% and cold +4%.
- **The Linux ratio gap** to macOS is mostly cold/stock. That is code
  generation speed, not invalidation.

No default changes. Objects are unchanged: the tracing is observability
only.
