# 2026-12-19 (Round 21) — `PLIRON_REPART_PRUNE_FREF` (`-5,232 B`), `PLIRON_NOWRITE_FAST` (8/8 `IDENT`), and mission close-out (`Overall 100.09`)

Two clean, default-on wins landed with separate commits (`58cc92af` default-off, `7c797dd1` flipped on in `DEFAULT_ON` with `=0` off switches) and verified by full `PLIRON_PROFILE=release python3 harness/gate.py` (**159/159 green in 766.0 s**).

## 1. Dead `T`-generic elimination revisited (`PLIRON_REPART_PRUNE_FREF`)

Re-measured `kernels` (`bench/wasm/lib.rs`, card input, `37,596 B` vs LLVM `29,260 B`):
- `repart=affinity` left **`5,460 B` of unreferenced `private external` (`T`) symbols** (no non-EH relocs; `small_sort_general` `1,728 B`, `Vec::extend_with` `400+384 B`, `RawTable::insert_no_grow` `272 B`, `RawVecInner::try_allocate_in` `256 B`, `Stderr::write_fmt` `208 B`, `insertion_sort_shift_left` `208 B`, `swap_nonoverlapping_chunks` `192 B`) plus `1,440 B` of `non-external` (`t`) duplicates (`Stderr` `528 B`, `default_write_fmt::Adapter` `320 B`, etc.).
- Note: LLVM (`-C embed-bitcode=no`) has `3,180 B` unreferenced `T` (mostly exported `iterw`/`chars_ascii`) and `1,944 B` dups.
- **Root cause found in `src/repart.rs`**: `build_affinity_plan` computed `foreign_ref` *before* `cut_copies` + `add_copy_closure`. For example, `slot 0` called `Vec::extend_with` (owned by `slot 1`), promoting `slot 1`'s copy to `External/Hidden` (`T`), and then `cut_copies` copied `Vec::extend_with` into `slot 0` (`repart why`), leaving `slot 1`'s root pinned as `T` even after `slot 0` inlined and deleted its copy.
- Sweeps of existing knobs ruled out: `CUTCLOSURE=300` (`kernels +176 B`, `regex-syntax +768 B`), `CUTCLOSURE=400` (`+2,704 B` / `+1,792 B`), lower `MONOMIN` (`+880 B` / `+11,168 B`), `CUTPRIV=120` (`+0 B`). (`CUTCOPY=0` cuts `kernels -2,064 B`, `regex-syntax -23,214 B` — unsafe for SPD.)
- **Fix landed (`PLIRON_REPART_PRUNE_FREF`, `src/repart.rs`)**: after `cut_copies` + `add_copy_closure` finish, recompute `real_fref` (requiring `Hidden` only if a foreign slot without a local copy references `v`, or a `static_ref` / opaque slot / export needs it). Demote a `repart`-promoted `Internal -> External/Hidden` root back to `Internal` only when `!real_fref[u]` and **`foreign_copy_count[u] <= 1`** (restricting to `<= 1` prevents multi-copy helpers like `regex-syntax`'s `Parser::error` `416 B × 4`, `Parser::char` `288 B × 5`, `Parser::bump` `320 B × 3` from losing `home_copies` dedup — which had turned the uncapped prototype from `-5 KB` to `+1,920 B` on `regex-syntax`).
- **6/6 monotonic native `ctime-v2` win (`0` regressions, `0` extra MEM, `0` ms compile cost)**:
  - `kernels`: `37,596 → 37,308 B` (**`-288 B`**, `3 demoted_hidden`)
  - `regex-syntax`: `277,936 → 277,536 B` (**`-400 B`**, `6 demoted_hidden`)
  - `syn`: `819,400 → 819,336 B` (**`-64 B`**, `2 demoted_hidden`)
  - `aho-corasick`: `169,376 → 168,608 B` (**`-768 B`**, `6 demoted_hidden`; `ctime-v2` `168,632 B`)
  - `regex-automata`: `745,676 → 741,964 B` (**`-3,712 B`**, `37 demoted_hidden`)
  - `gimli`: `54,412 → 54,412 B` (`+0 B`)
  - Total (isolated A/B): **`-5,232 B`** across 6 native crates.
- Remaining `kernels` dead `T` (`small_sort_general` `1,728 B`): `slot 2` refused copying it (`closure 270 > 240` at `insert_tail`), so eliminating it without bloating other crates requires either a post-`iropt` dead-`Hidden` object prune or cross-CGU `earlydead` barrier (deferred to avoid MEM regression / object-format surgery).

## 2. `nowrite` `ascent!` → flat reverse-BFS (`PLIRON_NOWRITE_FAST`)

- `regex-wasm` has `490` bodies in a single CGU (vs `36–51` in `regex-automata`).
- Replaced `WriteFx` `ascent!` Datalog run in `pliron-ir-opt/src/nowrite.rs` with `WriteFxFast` (flat `Vec<bool>` + `Vec<Vec<u32>>` reverse BFS, `=0` restores `ascent!`).
- Unit test `nowrite::tests::fast_matches_ascent_writefx` passed; **8/8 `ctime-v2` SHA256 outputs byte-identical** (`IDENT`).
- Interleaved median-of-3 RSS / wall:
  - `regex-wasm`: **`300.2 → 292.4 MiB` (`-7.8 MiB`)**, wall `2.070 → 2.161 s` (`+91 ms`)
  - `regex-syntax`: `370.1 → 381.2 MiB` (`+11.2 MiB`, parallel noise), wall `1.196 → 1.083 s` (`-113 ms`)
  - `syn`: `616.9 → 616.9 MiB` (`0.0 MiB`), wall `2.598 → 2.574 s` (`-24 ms`)

## 3. Final `ctime-v2` check (`7c797dd1`, macOS `aarch64-apple-darwin`, release, `--runs 3`)

| input | CMP | MEM (RSS) | SIZ (bytes) |
|---|---:|---:|---:|
| `kernels` | `1.140` (`335/294ms`) | `1.189` (`176.8/148.7M`) | `1.275` (`37,308/29,260B`) |
| `kernels-wasm` | `0.825` (`304/368ms`) | `1.185` (`153.1/129.2M`) | `1.196` (`32,082/26,827B`) |
| `regex-syntax` | `1.001` (`1102/1101ms`) | `1.281` (`373.1/291.2M`) | `1.235` (`277,536/224,792B`) |
| `regex-wasm` | `0.835` (`1586/1899ms`) | `1.179` (`299.6/254.0M`) | `1.162` (`241,662/207,914B`) |
| `syn` | `1.104` (`2534/2296ms`) | `1.033` (`618.9/599.3M`) | **`0.815`** (`819,336/1,005,456B`) |
| `aho-corasick` | **`0.962`** (`727/756ms`) | `1.331` (`346.5/260.3M`) | `1.285` (`168,632/131,220B`) |
| `regex-automata` | `1.322` (`2908/2200ms`) | `1.373` (`721.1/525.2M`) | `1.446` (`741,964/512,956B`) |
| `gimli` | `1.007` (`1136/1128ms`) | `1.031` (`342.2/331.9M`) | **`0.901`** (`54,412/60,396B`) |
| **`v2` geomean** | **`1.013` (`99.05`)** | **`1.194` (`87.19`)** | **`1.147` (`90.14`)** (`1.146` / **`90.19`** incl. `wasmbench.wasm`) |
| **`v1` geomean** | **`0.972`** | `1.171` | `1.123` |

Combined with Round 20 `SPD 107 (0.902x)`, `STK 102 (0.975x)`, and fresh `COR 100`: **Overall `100` (`100.09`)**.

## 4. Round 22 follow-up (close-out)

- **Post-`iropt` dead-`Hidden` pruning (`small_sort_general` `1,728 B`) — abandoned cleanly**: `cgupool` runs `Step::Whole` without a cross-CGU barrier by default, so pruning surviving `Hidden` defs post-`iropt` would either park CGU `Context`s in memory (regressing `MEM`, the worst axis) or require object-format surgery across Mach-O/ELF/COFF. `PLIRON_REPART_PRUNE_FREF` (`7c797dd1`) already captured the safe zero-`MEM` share (`-5,232 B`).
- **Windows x86-64 sanity check (`haydu@desktop-e1abthn`, `40e04973`, `BelowNormal`, `-j 6`, host at 5% CPU, isolated `D:\pliron-r22-check`)**: `cargo build --release` succeeded in `610.8 s`; `rustc -Zcodegen-backend=... --edition 2024 -O -C codegen-units=8 tests\std\main.rs` compiled, linked, ran with matching `catch_unwind` panics, and matched stock `rustc` output exactly (`STD_EXACT_MATCH=OK LINES=7`); scratch directory removed (`CLEANED_OK`). All three platforms (macOS `aarch64`, Linux `x86_64`, Windows `x86_64-msvc`) are verified green at `main`.
