# `regex_search` miscompile: `PLIRON_EDGEMERGE` ignored `PLIRON_REMAT`

Date: 2026-12-20

## Symptom

`appbench-w11` `regex_search` panicked at
`regex-automata-0.4.19/src/hybrid/regex.rs:497:14`:
`reverse search must match if forward search does`.

Minimal standalone reproducer (`/tmp/rx-repro` on `big-vps`, `regex 1.13.2` /
`regex-automata 0.4.19`): `pat 1`
(`r"(?m)^\s*(?:pub\s+)?(?:struct|enum|trait)\s+\w+"`) failed even on the
10-byte input `"enum Sym {"`. Stock `rustc` passed.

## Isolation

1. Knob bisection over the 42 `pliron-cfg` flips added since Dec 15 isolated
   `PLIRON_LICM_PROMOTE_MAXEXITS=4` (default) vs `=0` (pass). `PLIRON_LICM=0`
   still failed, showing slot promotion merely exposed a downstream bug.
2. Pass sweep under `PLIRON_LICM_PROMOTE_MAXEXITS=4` passed with
   `PLIRON_REMAT=0`, `PLIRON_RA2_SRCVREG=0`, `PLIRON_RA2_REGION=0`,
   `PLIRON_RA2_FREQ=0`, `PLIRON_RA2_MAXSPLITS=0`, `PLIRON_TAILDUP=0`,
   `PLIRON_JUMPTHREAD=0`, `PLIRON_SROA=0`, `PLIRON_INLINE=0`.
   `PLIRON_RELOADCSE=0`, `PLIRON_RELOADPRE=0`, `PLIRON_SPILLCSE=0`,
   `PLIRON_RELOADCSE_ANY=0`, `PLIRON_REMAT_STORE=0`, `PLIRON_EDITPAIR=0`,
   `PLIRON_RA2_POSTOPT=0`, `PLIRON_RA2_SPILLHOIST=0` all still failed.
3. Binary search on rematerialization count (`PLIRON_REMAT_CUT`, with
   `REMAT_STORE=0 EDITPAIR=0`) isolated a single instruction diff across the
   17 MB binary between `cut=220` (PASS) and `cut=221` (FAIL) in
   `regex_automata::hybrid::search::find_fwd`:
   - `rx-220`: `161006: mov 0x30(%rsp), %r10; jmp 1616e0` (PASS)
   - `rx-221`: `161006: lea 0x180(%rsp), %r10; jmp 1616e0` (FAIL)
   (`REMAT#220: ei=171 v=v3714 from=stack6 to=p10i di=86 def=leaq <offset:1>+0xa0(%rsp), %rdx`).
4. Dumping `b151`/`b152` and all `stack6` edits showed:
   - `b152` had `preds=[Block(151)] succs=[Block(110)]`, containing
     `E171: stack6 -> p10i (v3714)` and `jmp label110`.
   - `stack6` (`0x30(%rsp)`) was shared across multiple disjoint vregs
     (`v3755` = `0x1f8(%rsp)`, `v3714` = `0x180(%rsp)`, `v3180`, `v1094`, `v2686`).
   - In the emitted binary, `1616bb` (`1616d5: jne 161006`, a different block
     that is NOT `b151`) jumped to `b152` (`161006`) because `PLIRON_EDGEMERGE`
     aliased its edge block onto `b152`.
5. `PLIRON_EDGEMERGE=0` with `PLIRON_LICM_PROMOTE_MAXEXITS=4` passed cleanly
   (`pat 0: 2273`, `pat 1: 256`, `pat 2: 647`, `pat 3: 11131`).

## Root Cause

`VCode::edge_merge_key` (`vendor/cranelift-codegen/src/machinst/vcode.rs`)
keyed regalloc edits solely as `EdgeItem::Move(from, to)`, ignoring
`remat_def` / `Output::edit_vregs`. `b152` and the aliased edge block both
had `Move { from: stack6, to: p10i }; jmp label110`, so `EDGEMERGE` merged
them into `b152`. During emission, `remat_inst` replaced `b152`'s load with
`lea 0x180(%rsp), %r10` using `b152`'s `edit_vregs[171] = v3714`, corrupting
the aliased path where `stack6` held a different value.

## Fix

Unconditional correctness guard in `vendor/cranelift-codegen/src/machinst/vcode.rs`:
- Changed `EdgeItem::Move(Allocation, Allocation)` to
  `EdgeItem::Move(Allocation, Allocation, Option<usize>)`, recording the
  rematerialized single-def instruction index `di` whenever `PLIRON_REMAT`
  will replace the reload (matching `remat_inst`'s exact check:
  `from.is_stack()`, `to.as_reg()`, `edit_vregs[ei]`, `remat_def`, and
  `self.insts[di].rematerialize(Writable::from_reg(Reg::from(preg))).is_some()`).
- Passed `remat_def.as_ref()` into `VCode::edge_merge_key`.
- Two reloads now merge only if they emit the exact same rematerialization
  def (or are both plain reloads). When `PLIRON_REMAT=0`, the field is always
  `None` (unchanged behavior).

## Verification

- `rxrepro` (`big-vps`, default flags): **PASS** (`hits=2273/256/647/11131`).
- `appbench-w11 regex_search` (`big-vps`, default flags): **PASS**
  (`regex_search 214605 301.753`).
- Regression test note: standalone `vendor/cranelift-codegen/Cargo.toml` pulls
  upstream `regalloc2` (no `Output::edit_vregs`), and synthetic CLIF tests in
  `pliron-clif-opt/tests/` lowered `stack_addr` directly instead of forcing a
  shared spill slot in `block11`/`block21`, so no fake-green test was kept.
  The bug is verified FAIL-before / PASS-after on both `rxrepro` and
  `appbench-w11 regex_search`.
