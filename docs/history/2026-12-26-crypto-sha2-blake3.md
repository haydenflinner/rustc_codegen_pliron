# Crypto (`sha2`, `blake3`) + `zstd`/`rayon` re-measurement and sub-1.0x `sha2` closure (2026-12-26)

## Summary

Starting from `d68e5a06`, we re-measured the four previously unattacked popular crates (`sha2`, `blake3`, `zstd`, `rayon`) via exact callgrind (`bench/popular/irdiff.py`, aarch64-linux-musl) and attacked crypto codegen on `sha2` and `blake3`. Five general, strictly linear compiler transforms landed (each opt-in with a verified bidirectional regression test, then flipped default-on in a separate commit after `smoke`+`std` 8,581-function corpus verification under `PLIRON_VERIFY=full` and a 9-crate popular flatness sweep):

- **`sha2` Linux exact callgrind** (`--iters 10 --sub`): **`1.2601x -> 0.9849x` LLVM** (`273.86M -> 214.04M` vs LLVM `217.33M`, **`-59.82M` instructions; `-3.29M` BELOW LLVM**). Both hot compression kernels now beat LLVM individually:
  - `sha2::sha512::soft::unroll::compress`: `250.22M -> 192.62M` vs LLVM `196.06M` (**`-3.44M` below LLVM**; `2,407` insns/block & `80` stack ops vs LLVM's `2,417` & `89`).
  - `sha2::sha256::aarch64_sha2::compress`: `21.59M -> 18.93M` vs LLVM `19.37M` (**`-0.44M` below LLVM**).
- **`sha2` macOS Apple Silicon** (`bench/popular/run.py --rounds 3`, hardware `sha512h`/`sha512h2`/`sha512su0`/`sha512su1` + `sha256*`): **`1.494x -> 1.0134x` instructions** (median `1.0099x`, `8.93M -> 6.06M` vs LLVM `5.98M`, **`-32.1%`**; wall time `0.970x` faster than LLVM; `compress512` `mov.16b` copies `54 -> 0`, `compress256` `mov.16b` copies `23 -> 17 == LLVM`).
- **`blake3` (`pure`)** exact callgrind (`--iters 2 --sub`): **`1.0114x` LLVM** (`179.20M` vs `177.18M`, `compress_in_place` at exact arithmetic parity `337 add / 232 eor / 220 ror`, `900` vs `899` insns; macOS `1.0097x` instr). Documented a key microarchitectural boundary below: prototyped 4-lane NEON DAG SLP (`PLIRON_SLP_ROTDAG`) which cut `compress_in_place` instructions by `-48%` (`900 -> 470` insns) with matching checksums, but regressed real Apple Silicon wall time **`2.20x`** (`59.3 ms -> 130.6 ms`) due to NEON's 2–4 cycle op latency across BLAKE3's 98-op serial dependency chain, so it was intentionally reverted.

## Re-measurement baseline on `d68e5a06`

| Crate | `irdiff.py` flags | LLVM exact | Pliron `d68e5a06` | Ratio | Gap |
|---|---|---:|---:|---:|---:|
| `sha2` | `--iters 10 --sub` | `217.33M` | `273.86M` | `1.2601x` | `+56.53M` |
| `blake3` | `--iters 2 --sub` | `177.18M` | `179.20M` | `1.0114x` | `+2.02M` |
| `zstd` | `--iters 1 --sub` | `291.70M` | `327.26M` | `1.1219x` | `+35.57M` |
| `rayon` | `--iters 1 --sub` | `68.66M` | `75.63M` | `1.1015x` | `+6.97M` |

## Genera landed (in order)

### 1. `PLIRON_SUBSUME_USES` — propagate `orig_use_count` across egraph `(subsume ...)` and GVN merges

- **Commits**: opt-in `e3c593d5`, default-on flip `e0d22849` (listed in `DEFAULT_ON` in `bab11f72`).
- **Files**: `vendor/cranelift-codegen/src/egraph/mod.rs`, `pliron-clif-opt/src/stepcache.rs`, `vendor/cranelift-codegen/PLIRON_PATCH.md`, `pliron-clif-opt/tests/subsume_uses.rs`.
- **Root cause**: When an ISLE rule emitted `(subsume ...)` replacing a multi-use value (like SHA-512's `t1` or `w[r]`), the subsuming value had `orig_use_count == 0`, fooling `PLIRON_ADD_REASSOC_DOM`'s `pliron_eclass_single_use` guard into duplicating entire addition sub-DAGs (+267 `add`s and +212 stack spills/reloads per SHA-512 block). Newly synthesized e-nodes that GVN-merged with existing e-nodes also failed to mark the shared e-node multi-use.
- **Fix**: Propagate `orig_use_count[orig_value]` onto `subsuming_value` on `(subsume ...)` and bump `orig_use_count` to `2` on newly-synthesized e-node GVN merge.
- **`sha2` exact**: `273.86M -> 234.21M` (**`1.2601x -> 1.0777x`, `-39.65M`**).
- **Flatness & verification**: `subsume_uses` passes default / fails `=0`; `stepcache_knobs` passes; 9/9 popular crates flat or better (`csv` `-0.55%`, `zstd` `-0.25%`); `smoke`+`std` 8,581 fns 0 bad under `PLIRON_VERIFY=full`.

### 2. `PLIRON_BITMUX` — fold scalar & vector bitwise muxes and distributive xor-and trees

- **Commits**: opt-in `f3d1afa4`, default-on flip `1bc6ad43` (listed in `DEFAULT_ON` in `bab11f72`).
- **Files**: `vendor/cranelift-codegen/src/opts/pliron.isle`, `vendor/cranelift-codegen/src/opts.rs`, `pliron-clif-opt/src/stepcache.rs`, `vendor/cranelift-codegen/PLIRON_PATCH.md`, `pliron-clif-opt/tests/bitmux.rs`.
- **Root cause**: Upstream `bitops.isle:694` rewrites `(~c & y) ^ z -> (c & y) ^ (z ^ y)` at equal egraph cost (12 vs 12), leaving 4-op `(c & y) ^ ((c & x) ^ y)` on 71/80 SHA-512 `ch(e, f, g)` rounds (`and, and, eor, eor`) instead of 3-op `((x ^ y) & c) ^ y`.
- **Fix**: Non-subsumingly fold scalar bitwise muxes `(c & x) ^ (~c & y)` / `(c & x) | (~c & y)` and the 16 operand orders of distributive `(c & y) ^ ((c & x) ^ y)` to `((x ^ y) & c) ^ y` (cost 9 < 12, 1 fewer live temp register on all targets); fold 128-bit vector `bxor` muxes to `bitselect` (1 `bsl`); add the 3 missing operand orders of `(z & x) ^ (z & y) -> z & (x ^ y)`.
- **`sha2` exact**: `234.21M -> 228.80M` (**`1.0777x -> 1.0528x`, `-5.41M`**; 80/80 SHA-512 rounds at exact `2,187 == 2,187` arithmetic parity with LLVM).
- **Flatness & verification**: `bitmux` passes default / fails `=0`; 8/8 popular crates flat or better (`rayon` `-0.55%`, `zstd` `-0.17%`, `image` `-0.12%`); `smoke`+`std` 8,581 fns 0 bad under `PLIRON_VERIFY=full`.

### 3. `PLIRON_LOAD_INTERLEAVE` — O(N) intra-block pure-op interleaving across bunched single-use loads

- **Commits**: opt-in `22cf9e80`, single-use guard + default-on flip `58397887` (listed in `DEFAULT_ON` in `bab11f72`).
- **Files**: `vendor/cranelift-codegen/src/context.rs` (`Context::load_interleave`), `pliron-clif-opt/src/stepcache.rs`, `vendor/cranelift-codegen/PLIRON_PATCH.md`, `pliron-clif-opt/tests/load_interleave.rs`.
- **Root cause**: Cranelift's egraph elaborator emits all side-effecting skeleton instructions (80 `read_volatile` `SHA512_RK[r]` loads + 16 block loads) back-to-back ahead of all 2,400 pure ops, spilling dozens of round constants to `[sp]`.
- **Fix**: In blocks with `>= 16` single-use loads where a load's first use sits past `>= 8` other pinned ops, anchor pure consumers with `load_hop == 1 || (load_hop <= 3 && min_use - earliest <= 6)` at their earliest ready epoch and schedule remaining pure ops ALAP while keeping every pinned/side-effecting op in exact original order. Restricting to single-use loads avoids breaking `ldp` pairing on multi-use message arrays (such as `blake3`'s 16 reused message words, which stayed 0.00% delta).
- **`sha2` exact**: `228.80M -> 216.26M` (**`1.0528x -> 0.9951x`, `-12.54M`**; `sha512::soft::unroll::compress` dropped to `192.62M` vs LLVM's `196.06M`, **`-3.44M` below LLVM**).
- **Flatness & verification**: `load_interleave` passes default / fails `=0`; 8/8 popular crates flat or better; `smoke`+`std` 8,581 fns 0 bad under `PLIRON_VERIFY=full`.

### 4. `PLIRON_UNROLL_LATE_FOLD` — zero-cost vector `bitcast` accounting and tiny bounds-check-folding loops in `unroll3`

- **Commits**: opt-in `ac88cb95`, default-on flip `bab11f72`.
- **Files**: `pliron-clif-opt/src/unroll.rs`, `pliron-cfg/src/lib.rs`, `pliron-clif-opt/tests/unroll_late_fold.rs`.
- **Root cause**: In `sha512::aarch64_sha3::compress` (macOS Apple Silicon), the 4-trip loop `for t in (16..80).step_by(16)` only had its trip count folded to a constant after `cparm` + `jtr`, reaching `unroll3` (`run_late`, hardcoded `LATE_INSTS = 256`). Over half of its CLIF instructions were zero-cost `i64x2 <-> i8x16` vector `bitcast`s around `shuffle`, pushing its count past 256 and leaving 64 slice bounds checks (`19 cmp + 16 b + 42 mov` per iteration) un-folded.
- **Fix**: Exclude zero-cost vector-to-vector `Opcode::Bitcast` from `unroll.rs`'s instruction budget, and in `run_late_probe` (`unroll3`) allow exceeding `LATE_INSTS` (up to `MAX_INSTS = 1024`) only for tiny pure loops (`visits <= 4`) where unrolling folds away `>= 2` interior `brif`s per iteration.
- **`sha2` macOS**: `8.93M -> 7.23M` (**`1.494x -> 1.210x`, `-1.70M`**).
- **Flatness & verification**: `unroll_late_fold` passes default / fails `=0`; 9/9 popular crates flat or better; `smoke`+`std` 8,581 fns 0 bad under `PLIRON_VERIFY=full`.

### 5. `PLIRON_BURR_SCHED` — O(N) bottom-up vector register-pressure scheduler + destructive crypto op protection

- **Commits**: opt-in `8c6b1fc0`, default-on flip `00b774c7`.
- **Files**: `vendor/cranelift-codegen/src/context.rs` (`Context::burr_schedule` + `lastuse_schedule` guard), `pliron-clif-opt/src/stepcache.rs`, `vendor/cranelift-codegen/PLIRON_PATCH.md`, `pliron-cfg/src/lib.rs`, `pliron-clif-opt/tests/burr_sched.rs`.
- **Root cause**: After unrolling `sha512::aarch64_sha3::compress`, Cranelift's left-to-right DFS egraph elaborator emitted all 64 `sha512su0`/`sha512su1` message-schedule ops ahead of all 80 `sha512h`/`sha512h2` round ops (40+ simultaneously live 128-bit vectors, heavy spilling and 72 `mov.16b` copies). Even after interleaving, `lastuse_schedule`'s x86-style two-address `Iadd` list pulled destructive AArch64 `sha512su0`/`sha512h2`/`sha256*` ops ahead of three-address `add.2d` readers of their tied `arg0`, manufacturing 54 `mov.16b` copies in `compress512` and 6 in `compress256`.
- **Fix**: For call-free blocks with peak in-block live FP/vector count `>= 24`, run an `O(N)` bottom-up LIFO schedule (pushing deeper-height predecessors first so shallow/leaf operands stay adjacent to their consumers, keeping all pinned ops in exact original order, committing only when peak live vector pressure strictly drops). In `lastuse_schedule`, skip blocks rescheduled by `burr_schedule` and never relocate genuinely destructive AArch64 `A64Sha256*`/`A64Sha512*` ops ahead of another reader of their tied `arg0`.
- **`sha2` macOS**: `7.23M -> 6.06M` (**`1.210x -> 1.0134x`**, median `1.0099x`, overall **`1.494x -> 1.0134x`, `-32.1%`**; wall time `0.970x` LLVM; `compress512` `mov.16b` copies `54 -> 0`, `compress256` `mov.16b` copies `23 -> 17 == LLVM`).
- **`sha2` Linux exact**: `216.26M -> 214.04M` (**`0.9951x -> 0.9849x` LLVM, `-3.29M` BELOW LLVM** — `sha256::aarch64_sha2::compress` dropped to `18.93M` vs LLVM `19.37M`, `-0.44M` below LLVM).
- **Flatness & verification**: `burr_sched` passes default / fails `=0`; `stepcache_knobs` passes; 9/9 popular crates flat or better; `smoke`+`std` 8,581 fns 0 bad under `PLIRON_VERIFY=full`.

## Final 9-crate popular flatness sweep (`PLIRON_UNROLL_LATE_FOLD=1, PLIRON_BURR_SCHED=1` vs `58397887` baseline, macOS `run.py --rounds 2`)

| Crate | LLVM instr | Baseline `58397887` | Final (`00b774c7`) | Delta vs baseline | Checksums |
|---|---:|---:|---:|---:|---|
| `sha2` | `5.98M` | `8.92M` (`1.4933x`) | **`6.06M` (`1.0141x`)** | **`-32.1%`** | equal |
| `blake3` | `89.61M` | `90.38M` (`1.0086x`) | `90.40M` (`1.0089x`) | `+0.02%` (flat) | equal |
| `zstd` | `284.34M` | `316.27M` (`1.1123x`) | `316.48M` (`1.1130x`) | `+0.07%` (flat) | equal |
| `rayon` | `68.48M` | `75.47M` (`1.1020x`) | `75.56M` (`1.1033x`, med `-0.27%`) | flat | equal |
| `csv` | `482.34M` | `494.78M` (`1.0258x`) | `493.71M` (`1.0236x`) | `-0.22%` | equal |
| `httparse` | `101.52M` | `101.85M` (`1.0033x`) | `101.90M` (`1.0038x`) | `+0.05%` (flat) | equal |
| `image` | `241.50M` | `229.83M` (`0.9517x`) | `229.53M` (`0.9504x`) | `-0.13%` | equal |
| `arrow` | `135.27M` | `143.95M` (`1.0642x`) | `143.47M` (`1.0606x`) | `-0.33%` | equal |
| `ripgrep` | `579.82M` | `553.06M` (`0.9539x`) | `552.82M` (`0.9534x`) | `-0.04%` | equal |

## Deliberately not shipped (boundary analysis)

1. **`blake3` single-block 4-lane NEON DAG SLP (`PLIRON_SLP_ROTDAG`, prototyped and reverted)**:
   - `blake3::portable::compress_in_place` is 96% of `blake3` (`pure`), already at exact arithmetic parity with LLVM (`337 add / 232 eor / 220 ror`, `900` vs `899` insns, `1.0114x` total exact callgrind, `59.34 ms` vs LLVM `59.29 ms` on Apple Silicon).
   - Prototyping DAG-memoized 4-lane `i32x4` SLP with constant lane rotates (`rev32.8h` for `rotr 16`, `tbl.16b` for `rotr 8`, `shl+ushr+orr` for `rotr 12/7`) and cyclic lane-rotation shuffles (`ext.16b`) vectorized all 7 rounds cleanly (`900 -> 470` instructions, `-48%`!) with exact checksums.
   - **However, real hardware wall time regressed `2.20x` (`59.3 ms -> 130.6 ms`)** because single-block BLAKE3 is 100% latency-bound along a 14-half-round serial dependency chain (`98` serial ops): scalar AArch64 executes 4 columns in parallel across 6 integer ALUs at 1 cycle/op with free register-renamed permutations (`~196` cycles/block), whereas 4-lane NEON pays 2 cycles for every `add.4s`/`eor.16b`/`rev32`/`tbl`/`ext` and 4 cycles for `shl+ushr+orr` (`~476` cycles/block, matching measured `130.6 ms` to within 1%). This explains why LLVM intentionally keeps single-block `compress_in_place` scalar and why hand-written NEON BLAKE3 hashes 4 independent chunks in parallel (`hash4`). Reverted cleanly so we never ship an instruction-count mirage that slows real execution.
2. **`PLIRON_REMAT_FPUCONST` (AArch64 `FpuLoad{32,64,128}` `AMode::Const` rematerialization, prototyped and reverted)**:
   - Eliminated 26 preheader instructions and all stack spill stores in `compress512`, but broke in-loop `ldp q, q, [sp]` pairing of constant reloads into separate `ldr q, [pc]` loads, making steady-state macOS `sha2` instructions `+0.3%` higher (`6.07M` vs `6.04M`). Reverted.
3. **`PLIRON_LASTUSE_A64RMW` (restricting `lastuse_schedule` `rmw` on AArch64 globally, prototyped and reverted)**:
   - Disabling `lastuse_schedule` on 3-address `Iadd`/`Bxor` globally on AArch64 regressed `blake3` (`+1.6%`) and `arrow` (`+3.9%`) where its live-range shrinking still helps regalloc. Replaced with the surgical `PLIRON_BURR_SCHED` guard (skipping `burr_schedule`-rescheduled blocks and protecting genuinely destructive `A64Sha256*`/`A64Sha512*` ops from relocation), keeping both `blake3` and `arrow` completely flat.
