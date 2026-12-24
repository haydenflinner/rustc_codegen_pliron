# 2026-12-23: invoke tags, JT_DIRTY, and the census again

This note follows `2026-12-23-clone-jt-cost.md` (the cloning, jumpthread
and IR helper commits). It covers three items:

1. the `st.invokes` probe: an output-neutral fix, committed;
2. jumpthread dirty regions: a measured opt-in, not flipped;
3. a new compile-cost census on the resulting tree, and the ratios against
   stock rustc.

Host: big-vps, x86-64 Linux, `nightly-2026-12-19`. The backend was built
with `-C force-frame-pointers=yes`. Each crate ran as one rustc from its
captured cargo command line, with a cold step cache. Exact `perf stat -e
instructions:u`. The object hash is the sha256 over the rlib's members, or
over the binary for rg.

The command lines were captured again for this round. polars_core's
baseline therefore reads 2113.03G, not the 2111.04G of the earlier
capture. All numbers below come from the new capture.

## 1. Per-block invoke tags (output-neutral)

`st.invokes` maps each invoke-like call op to its landing pad. It was
probed once per op in every block walk that builds successors or looks
for EH: `domcheck::succs`, `inline::bsuccs` (under
`loop_blocks`/`doomed_blocks`), `inline::callee_info`, and two of
memcpyopt's walks (`reached_after`, the byval scan). The census named it
the top self symbol (`ColMap::get`, 25.3G inclusive). The map is dense
already; each probe is one cache miss on the index column.

The fix is in vendored pliron (`PLIRON_PATCH.md`, "Tagged ops and
per-block tag counts"):
- An op can be tagged. Each block keeps a count of the tagged ops linked
  in it.
- The count follows the op through new `LinkedList` hooks
  (`on_link`/`on_unlink`). All six container changes in `linked_list.rs`
  call these hooks.
- `state::Invokes` wraps the map. Its `insert` needs the `Context` and
  tags the key.
- The walks probe only where `Invokes::may_be_in(ctx, b)` is true.

Why the count is exact enough:
- An insert always tags its key.
- A removed key stays tagged, so the count is an upper bound.
- A tag stores the op's full pointer, so a reused arena slot is not
  tagged.
- On an underflow the count goes sticky ("may hold").

`PLIRON_CHECK_DOM` adds a check that no invoke sits in a block whose count
says it has none. Test: `cleanup::invoke_tags_follow_the_op_between_blocks`.

| crate | before (`e29852a4`) | after | objects |
|---|---|---|---|
| polars_core | 2113.03G | 2090.75G (-22.3G, -1.05%) | identical (`550c42eb`) |
| rg | 210.56G | 208.96G / 209.33G (-0.6..-0.8%) | identical (`f8ef1151`) |

## 2. `PLIRON_JT_DIRTY=1`: measured, left opt-in

After the first round, jumpthread's `round` scans only the blocks near
an edit made since its last call: the set D plus its predecessors and
successors. D holds blocks that:
- lost params (trivp, deadp);
- folded a dominated compare;
- were bypass-retargeted;
- were round-evicted.

An ifconv conversion forces a full scan. This cannot be byte-identical: a
fold elsewhere can open a thread the restricted scan does not see. So the
question was empirical.

Corpora (local `clif-check codegen`, per-function `code` hash):

| corpus | functions changed | instructions | weighted |
|---|---|---|---|
| std | 31 / 4,129 | 300,053 -> 300,064 | 4,976,753 -> 4,997,134 (+0.41%) |
| clcg | 88 / 37,011 | 2,013,764 -> 2,014,108 | 99,439,169 -> 99,574,207 (+0.14%) |

- The worst functions: regalloc2's greedy colouring (990k -> 1,047k
  weighted) and std's `Command` (2,616 -> 16,812). A few functions improve.
- clcg `clif-check bench` jumpthread time: 3.9 s against 3.7 to 3.9 s,
  which is noise.
- polars_core insn:u: 2090.75G -> 2087.27G (-3.5G, -0.17%).

The saving is small because the later rounds do not spend their time in
the block scan. It goes to domcond, ifconv, deadp, bypass and the
`NonNull` build (section 3's breakdown). Output changes and gets slightly
worse, so the knob stays off. It is in the AGENTS.md knob list next to
`PLIRON_JT_ROUNDS`.

## 3. Census after the fixes

Recorded with the invoke-tag backend at 8M (polars_core) and 2M (rg),
then `harness/census/census.py` and `areas.py`.

### Against stock (whole rustc, insn:u)

| crate | pliron | stock | ratio | on the census tree `306b4904` |
|---|---|---|---|---|
| polars_core | 2090.75G | 975.83G | **2.14x** | 2.34x |
| rg | 208.96G | 73.81G | **2.83x** | 2.98x |

Backend only, estimated: the frontend is 135.2G for polars_core and
11.2G for rg (census `frontend` phase), with stock's frontend taken at the
earlier 1.05x / 1.14x. That gives polars_core about 1955G against 847G,
**2.31x** (was 2.55x), and rg about 198G against 64G, **3.1x** (was
3.29x).

The 2.13x the coordinator quoted is close to this tree. Here 2.14x, with
the previous capture's baseline 2.165x.

### By area (`areas.py`)

| area | polars_core then | now | rg then | now |
|---|---|---|---|---|
| inliner | 426.3G | **303.9G** | 27.8G | 22.1G |
| memory fwd/dse/aa | 378.1G | 362.5G | 35.5G | 34.4G |
| CFG restructuring | 365.9G | 357.1G | 43.3G | 41.7G |
| loops/vec | 156.9G | 156.7G | 15.3G | 15.3G |
| peephole | 143.5G | 142.0G | 15.9G | 15.7G |
| SROA/slots | 135.6G | **116.5G** | 10.4G | 9.5G |
| isel/emit | 100.4G | 99.7G | 9.7G | 9.8G |
| lowering | 92.1G | 91.4G | 9.8G | 9.7G |
| regalloc | 82.4G | 82.0G | 7.5G | 7.3G |
| pipeline infra | 49.1G | 48.3G | 10.1G | 10.1G |

The inliner is no longer the top area. Memory forwarding and CFG
restructuring now lead, at about 360G each on polars_core. For rg, CFG
restructuring leads at 21% of the backend.

### Top buckets (polars_core, inclusive)

| bucket | G | inside |
|---|---|---|
| ir-opt `inline` | 288.1 | `inline_call_impl` 90.7 (cloning 53.9), `callee_info` 28.2, `cost_of_ref_cap` 24.2, `erase_body` 18.5, `clean_cost_ref_with` 16.2, **`callee_tags` 15.4 (13.5 self)**, `ptr_base_memo` 13.6, `ref_setup` 12.2, `param_uses` 11.4, `loop_blocks` 10.5 |
| clif `loadfwd` + `loadfwd2` | 102.7 | `transfer` 36.4, `pre` 27.5, `isolated_escapes_x` 13.4, **`HashMap::retain` 12.1 (10.5 self)**, `root_min` 10.4, `proots::bounds` 7.0, `kill_inner` 6.4, knob reads 2.7 |
| clif `jumpthread` | 94.3 | `round_reuse` 24.5, `DominatorTree::compute` 13.7, ifconv inside it 12.7, `new_ext` 9.1, `remove_trivial_params_inc` 8.8, `fnn_keep` 7.5, dominated conds 7.1 |
| ir-opt `memcpyopt` | 76.8 | `try_forward_sret` 32.3, `srcfwd_one` 26.4, `reached_after` 10.4, `base_touches_in` 9.7, `memset_fwd_fn_inner` 9.3, **string formatting 4-5** (`may_write_nonlocal`) |
| clif `ifconv2` | 59.6 | `clifpeep::cparm` 54.7, of which `webmerge_ctx` 45.3; `indvars::diff_b_h` 10.7 |
| ir-opt `sroa` | 58.7 (52.5 under `run`) | `split` 26.2, `forward_single_store_d` 10.1, `accesses` 8.0, `irunroll` 7.4 |

### Diffuse costs that cut across passes

Each item below is output-neutral by construction (no decision changes),
so each fits the byte-identical method:

- **Knob reads: 18.5G** in polars_core.
  - `pliron_cfg::{env_is, env_get, record, pass_enabled}` are called
    inside per-instruction loops.
  - Callers: `loadfwd::transfer` 1.6G (`env_is` per transfer), the
    pipeline's gate checks (`Gate::ok` in a `Vec` collect, 1.3G), `sroa`
    `split`/`mk_const`/`slices` 1.4G, `slp::lin_add` 0.4G,
    `clifpeep::un_not_chain` 0.4G, `vrp::collect` 0.3G, lowering 0.7G,
    `constload` 0.3G.
  - This breaks the AGENTS.md rule "read `PLIRON_*` config once per pass".
  - A memoized value must stay visible to the step cache (`EnvMemo`).
- **String formatting: 27.5G.**
  - `lower_module` 7.3G (formatting it calls directly; not yet attributed further).
  - `tailmerge`/`tailmergep` build their merge keys by `Display` of CLIF
    instructions (`write_operands`): about 5.5G.
  - `nocapture::alloc_shim` 1.9G.
  - memcpyopt `may_write_nonlocal` 1.2G (`to_string` in a may-write
    test).
  - `stepcache::file_path` 0.5G.
- **`inline::callee_tags` 15.4G**, almost all self time, called from
  `inline::run`. It recomputes per-callee tags each round.

## What to take next

By fresh measurement, cheapest first, all output-neutral:
1. Knob reads out of the loops (18.5G) and string keys out of
   `tailmerge(p)`, `nocapture::alloc_shim` and memcpyopt (about 9G).
2. `inline::callee_tags` (15.4G self), and `loadfwd`'s `HashMap::retain`
   (12.1G: the kill walks retain over the whole available map).
3. `clifpeep::cparm`/`webmerge_ctx` inside `ifconv2` (45G), and
   jumpthread's dominator rebuilds (13.7G).
