# 2026-12-19 — `LICM_PROMOTE_MAXEXITS=4` and AArch64 `X16_MAXFRAME=256` + `SLOT_VECALIGN=1`

Two more layers of the `regex-automata` / `syn` size and codegen decomposition
(follow-up to [`2026-12-19-ra2-fixdetach4-and-regex-decomp.md`](2026-12-19-ra2-fixdetach4-and-regex-decomp.md))
landed default-on with `gate.py` 159/159 green (`a541ffdb`).

## 1. `PLIRON_LICM_PROMOTE_MAXEXITS=4` (`891be6e9`, `4bbb1d4a`; `=0` off)

- **Cause**: `licm.rs::promote_loc` flushed promoted stack slots onto every
  loop exit edge. In `regex-automata`'s `PikeVM::search_imp`, 8 promoted slots
  were flushed across 35–37 cold/panic exits (`st_sp 516 -> 114` on x86-64
  and `4,610 -> 3,520` insns on AArch64 under `PROMOTE=0`).
- **Fix**: cap `promote_loc` at `PLIRON_LICM_PROMOTE_MAXEXITS` unique exit
  blocks (default `4` in `pliron-cfg/src/lib.rs`, `=0` off).
- **Test**: `licm::tests::promote_respects_maxexits_cap` (`cap=0` -> 0 loop
  stores, `cap=4` -> 1 loop store).
- **Rejected alternative**: `PLIRON_LICM_PROMOTE_DEADEXIT=1` only saved
  `-104 B` on `regex-automata` and `-480 B` on `aho-corasick`.
- **Measurements**:
  - `ctime-v2` (all 8 crates, native AArch64 + wasm, macOS): **`-18,019 B`**,
    0 regressions (`regex-automata 946,829 -> 930,637 B / -16,192 B / -1.71%`,
    `regex-wasm -1,075 B`, `aho-corasick -624 B`, `regex-syntax -128 B`,
    `kernels`/`kernels-wasm`/`syn`/`gimli` `+0 B`).
  - `big-vps` x86-64 `appbench` PMU (5 interleaved rounds vs LLVM on
    `38c5d89a`, 8/8 checksums OK): `.text 3,248,023 -> 3,229,767 B`
    (`-18,256 B`), geomean cycles **`0.9767x -> 0.9680x` (`-0.89%`, 7/8
    improved)**, geomean insns `0.9894x -> 0.9896x` (`+0.02%`).

## 2. AArch64 `PLIRON_X16_MAXFRAME=256` + `PLIRON_SLOT_VECALIGN=1` (`24bfedd9`, `a541ffdb`; `=0` off)

- **Cause**: under `PLIRON_X16=1`, large frames with far or `off % 16 == 8`
  `I8X16` stack accesses bracket every address computation with
  `str x16, [sp, #-0x10]!` / `add x16, sp, #off` / `ldr q` /
  `ldr x16, [sp], #0x10` (`1,606` pairs in `syn`, `91.3%` on `off % 16 == 8`;
  `818` in `regex-automata`, `85.0%`; `248` in `regex-syntax`; `101` in
  `aho-corasick`).
- **Fix**:
  - Single predicate `x16_reserved_for_frame(stackslots_size)` shared by
    `get_machine_env_calls` and `mem_finalize` reserves `x16` when
    `stackslots_size > PLIRON_X16_MAXFRAME` (default `256`, `=0` off); small
    frames keep `x16` allocatable.
  - `ABIMachineSpec::vec_align_slots()` (default `false`, overridden only on
    `aarch64` via `PLIRON_SLOT_VECALIGN`, default on) aligns sized stack slots
    `>= 16 B` to `16 B` so `I8X16` memcpy chunks hit scaled `ldr q`/`str q,
    [sp, #uimm12]`.
  - Pinned `PLIRON_X16_MAXFRAME=0` on `tests/x16/clif/far.clif` in `test.sh`
    so the borrowed-scratch `SlotOffset` bump regression test continues to
    exercise that path.
- **Test**: `pliron-clif-opt/tests/x16_maxframe.rs`
  (`(0,0): saves=1 adds=1; (256,0): saves=0 adds=1; (256,1): saves=0 adds=0; default: saves=0 adds=0`).
- **Rejected alternative**: `PLIRON_SLOT_VECALIGN=2` (sorting 16 B-multiple
  slots first) regressed `syn` (`scr 1,607 -> 1,691`, `+308 B`) because the
  remaining hits are `slot+8` inside structs, not `slot+0`.
- **Measurements** (macOS AArch64, release dylib on top of `4bbb1d4a`):
  - `ctime-v2` native: **`2,730,069 -> 2,705,465 B` (`-24,604 B`, `-0.90%`)**,
    strictly beating `PLIRON_X16=0` on every crate: `kernels +0 B` (`52,155`),
    `syn -13,516 B (-1.28%)`, `regex-automata -7,536 B`,
    `regex-syntax -2,288 B`, `aho-corasick -1,072 B`, `gimli -192 B`.
  - `harness/frames.py` `STK` (`VA=1`): `48,144 -> 48,592 B` vs LLVM
    `49,312 B` (`0.976x -> 0.985x`, still `-720 B` below LLVM).
  - `placement.py kernels all --copies 8 --stat min` (run under load ~46-50 on
    14 CPUs): `max8`, `x16_0`, and `va1` were all placement-level on
    `instructions/op`; disassembly confirmed `va1` only changed 3 function
    lengths in `kernels` (two `main` closures and `fib`), not `varint_postcard`
    or `chars_ascii`.

## Combined native AArch64 `ctime-v2` progress (`7c797dd1` -> `a541ffdb`)

`2,772,817 -> 2,705,465 B` (**`-67,352 B`, `-2.43%`** across all 6 native
crates: `regex-automata -33,256 B / -3.48%`, `syn -23,688 B / -2.22%`,
`regex-syntax -5,076 B`, `aho-corasick -3,516 B`, `gimli -1,600 B`,
`kernels -216 B`).

## Verification

- `cargo test -j 4 -p pliron-clif-opt --test x16_maxframe`: passed.
- `harness/gate.py` at `a541ffdb`: **159/159 passed** in `786.3s`
  (incl. `x16`, `licm`, `slotpromlt`, `wasm_smoke`, `fuzzreg`, `rafuzz`,
  `unit`, `debuginfo`).
- `harness/gate.py --only wasm` at `a541ffdb`: **2/2 passed** in `26.8s`.
