# regex-automata CMP after the day's cuts, and a fresh profile (2026-12-21)

Measured at main `c95bd770`, release dylib (`main.dylib`). That includes:

- licm, unroll and dse rounds 1–2;
- the persistent `Demands` treap
  ([`2026-12-21-dse-persistent-demands.md`](2026-12-21-dse-persistent-demands.md));
- `PLIRON_CMPCANCEL_SUB` and `PLIRON_BUNROLL_UB`.

The session baseline is `de6227f7` (`base.dylib`).

## 1. End-to-end

### `ctime.py --v3 --runs 5` (the freeze protocol of `2026-12-21-final-ctime-v3-b475b154.md`)

Two runs back to back. Load was 16–31 for the first and 12–18 for the
second.

| input | run 1 | run 2 | freeze `b475b154` |
|---|---:|---:|---:|
| kernels | 1.16x | 1.21x | 1.18x |
| kernels-wasm | 0.75x | 0.73x | 0.78x |
| regex-syntax | 0.98x | 1.09x | 0.91x |
| regex-wasm | 0.92x | 0.85x | 0.84x |
| syn | 1.07x | 1.00x | 1.01x |
| aho-corasick | 1.04x | 1.29x | 1.04x |
| **regex-automata** | **1.24x** | **1.34x** | **1.45x** |
| gimli | 0.90x | 1.05x | 0.98x |
| serde-derive | 1.13x | 1.29x | 1.13x |
| serde-json | 1.12x | 1.05x | 1.05x |
| miniz-oxide | 0.92x | 0.89x | 0.98x |
| num-bigint | 1.17x | 1.10x | 1.12x |
| unicode-norm | 1.03x | 0.92x | 0.94x |
| futures-util | 0.98x | 0.93x | 0.99x |
| **v3 geomean** | **1.023x** | **1.039x** | **1.017x** |

Under this load wall ratios move ±10% per input from run to run: gimli
0.90 vs 1.05, aho-corasick 1.04 vs 1.29. The absolute times are 25–35%
above the freeze's. The v3 geomean is unchanged within that noise.

### Load-proof numbers for regex-automata

`/usr/bin/time -l`, 3 runs each:

| | LLVM | main | session start `de6227f7` |
|---|---:|---:|---:|
| retired instructions | 78.1G | 134.6G (**1.72x**) | 141.4G (1.81x) |
| user CPU | 8.1–8.4 s | 11.4–11.7 s (**~1.40x**) | 11.75–11.86 s |

The day's cuts removed 4.8% of the compile's instructions and about 1.5%
of its CPU.

Quiet-host wall, `ab.py`, 9 interleaved rounds at load 8–13:

| side | wall med | wall min | CPU med |
|---|---:|---:|---:|
| default | 2.400 s | 2.362 s | 11.67 s |
| `PLIRON_MTHELP_FN=1` | 2.384 | 2.345 | 11.65 |
| `PLIRON_CGU_INFLIGHT=0` | 2.383 | 2.302 | 11.69 |
| `PLIRON_CGU_INFLIGHT=12` | 2.396 | 2.308 | 11.73 |
| stock LLVM | 1.749 | 1.651 | 8.31 |

**regex-automata is about 1.37x LLVM's wall and 1.40x its CPU on a quiet
host.** The ctime runs read lower (1.24–1.34x) because load slows LLVM's
wider parallel phase more than ours.

The scheduling A/B is settled. Help granularity and the inflight cap are
worth at most 0.7% even quiet, so `MTHELP_FN` stays opt-in and nothing
else is left on that item.

### Did the treap reach other crates?

`PLIRON_TIMING_CPU` step CPU over the CGUs, pre-treap (`9d0d26d7`) against
treap (`fbf9fbf4`), 2 interleaved rounds per input. The wasm inputs print
no step lines.

| input | dse+dse2+dse3+unroll2 | saved, % of CLIF pipeline |
|---|---:|---:|
| regex-automata | 369 → 304 ms (-17.6%) | 1.11% |
| aho-corasick | 73 → 62 (-15.4%) | 0.74% |
| miniz-oxide | 29 → 25 (-13.7%) | 0.85% |
| serde-json | 27 → 24 (-10.3%) | 0.41% |
| num-bigint | 60 → 56 (-6.7%) | 0.25% |
| regex-syntax | 95 → 90 (-5.8%) | 0.24% |
| serde-derive | 154 → 147 (-4.5%) | 0.14% |
| syn | 222 → 216 (-2.6%) | 0.11% |
| kernels, gimli, unicode-norm, futures-util | flat | 0 |

It is suite-wide in direction, as predicted. It is large where functions
are large: the regex crates, miniz and serde-json. dse is a small slice of
most crates' pipelines.

## 2. Where regex-automata's compile goes now

samply at 4 kHz on the whole compile, 40,968 samples, load about 15.
Categories from `timeline.py`, CPU ms:

| phase | CPU | note |
|---|---:|---|
| CLIF pipeline | 3,910 | about 190 steps |
| IR-opt | 2,890 | |
| rustc front end | 1,184 | shared with LLVM |
| Cranelift compile | 868 | regalloc2 about 420, of which regionsplit flow about 105 |
| metadata | 596 | shared with LLVM |
| lowering (pliron → CLIF) | 303 | |
| MIR → pliron | 219 | |

Not counting what is shared with LLVM, our backend is about 8.2 s of CPU
against about 6.5 s for LLVM's.

### IR-opt, by pass

Inclusive samples ÷ 4 = ms.

| pass | ms | inside |
|---|---:|---|
| `inline::run` | ~890 | body cloning 310, `callee_info` 95, `cost_of_ref` 80, `callee_tags` 75 |
| `sroa` | ~300 | `run_fn` 230, `irunroll` 70 |
| `memcpyopt::run` | ~290 | **`try_forward_sret` ~277**: `dst_reader_scan` 93, `base_touches` 54 |
| `nocapture` | ~255 | `sroa::slot_loads_at` 75, mask fixpoint 30 |
| `guardelim` | ~200 | `facts_of`, `Dom::new` |
| `memcpyopt::run_srcfwd` | ~165 | |
| `phisimp` | ~95 | |
| `callgvn` | ~80 | |
| `lto_ir::encode_module_stream` | ~200 | in `finish_pre`; the embed-bitcode IR payload, of which deflate is 50 |

### CLIF pipeline, by step

`PLIRON_TIMING_CPU`, summed over CGUs; the timer inflates the total to
5,747 ms.

| step | ms | | step | ms |
|---|---:|---|---|---:|
| jumpthread | 488 | | egraph | 120 |
| loadfwd | 276 | | edgespec | 111 |
| ifconv2 | 260 | | unroll2 | 105 |
| scopedfwd | 218 | | slotmerge | 105 |
| clifpeep | 153 | | licm2 | 99 |
| licm | 139 | | tailmergep | 98 |
| mergechain | 138 | | dse | 87 |
| loadfwd2 | 131 | | sameargs | 86 |
| slp | 129 | | egraph2 | 85 |
| sameargs2 | 128 | | vrp_late | 81 |

Families:

- licm×3: 320 ms.
- vrp×5: 330 ms.
- sameargs×3: 250 ms.
- tailmerge×4: 230 ms.
- dse×3: 194 ms.

### Self time

The self-time profile is flat:

- The top self symbol is `memmove` at 2.3%.
- The allocator (malloc, free, zone, rtree) is about 5% together.
- Rebuilt analyses: `ControlFlowGraph::build` 1.0%, `Uses::new` 1.0%.

## 3. What the data says about this lane

- No single item is over 9% of the backend's CPU. The largest are:
  - `inline::run`, about 0.9 s, a third of it inherent cloning;
  - jumpthread, about 0.33 s real, an irreducible tail per the
    persistent-demands doc;
  - memcpyopt's `try_forward_sret`, about 0.28 s;
  - nocapture, about 0.26 s;
  - the LTO IR payload encode, about 0.2 s.
- Closing the 1.37x wall gap needs about 1.7 s of CPU out of about 8.2 s.
  That is about 20% of the backend, spread across about 200 passes and
  steps. Each pass-level cut today bought 1–2% of the compile.
- Two items are concentrated enough to look at next:
  - `try_forward_sret`, which is the whole of `memcpyopt::run`.
  - The embed-bitcode payload encode, about 0.2 s. rustc embeds bitcode in
    an rlib by default, and LLVM pays for writing its own bitcode there too,
    so only the part above LLVM's cost is gap.
- Beyond those, the remaining gap is structural: the pass count, and IR
  that re-derives its CFG and use lists per step.
