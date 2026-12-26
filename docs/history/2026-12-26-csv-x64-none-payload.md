# Dead `Option::None`-Payload Zero-Init Investigation & `PLIRON_UNDEFPHI` Sweep (`2026-12-26`)

Measured on `big-vps` (`valgrind-3.27.1` callgrind, exact 1-iter deltas, 9/9 exact checksums) at `a06bd8dc`.

## 1. Verdict: Codegen-Level (`IMPLICIT_DEF`), Not IR-Level SROA/`deadp`

**LLVM does NOT eliminate the 10 `Option::None` payload phis in `Row::visit_map` at IR level.**
In `popular_csv.ll` (emitted with `--emit=llvm-ir --release`, lines 4977–4992), LLVM's SROA splits `Option<u64>`, `Option<f64>`, `Option<f64>`, `Option<u32>`, and `Option<String>`×3 into 7 discriminant phis (`0`/`-1` on `%lr.ph`) and **10 payload phis** carrying `undef` on the loop-entry edge:

```llvm
%__field0.sroa.4.0896.i.i.i.i.i  = phi i64    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field0.sroa.4.1...,  %bb49... ]
%__field3.sroa.4.0894.i.i.i.i.i  = phi double [ undef, %bb3.i.i.i.lr.ph... ], [ %__field3.sroa.4.1...,  %bb49... ]
%__field4.sroa.4.0892.i.i.i.i.i  = phi double [ undef, %bb3.i.i.i.lr.ph... ], [ %__field4.sroa.4.1...,  %bb49... ]
%__field5.sroa.4.0890.i.i.i.i.i  = phi i32    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field5.sroa.4.1...,  %bb49... ]
%__field1.sroa.14.0888.i.i.i.i.i = phi ptr    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field1.sroa.14.1..., %bb49... ]
%__field1.sroa.17.0887.i.i.i.i.i = phi i64    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field1.sroa.17.1..., %bb49... ]
%__field2.sroa.14.0885.i.i.i.i.i = phi ptr    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field2.sroa.14.1..., %bb49... ]
%__field2.sroa.17.0884.i.i.i.i.i = phi i64    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field2.sroa.17.1..., %bb49... ]
%__field6.sroa.14.0882.i.i.i.i.i = phi ptr    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field6.sroa.14.1..., %bb49... ]
%__field6.sroa.17.0881.i.i.i.i.i = phi i64    [ undef, %bb3.i.i.i.lr.ph... ], [ %__field6.sroa.17.1..., %bb49... ]
```

LLVM eliminates the 10 prologue zero-inits (`21984..219b0`: 7 discriminant-only stores) and the `pxor xmm0, xmm0` only in **codegen** (`IMPLICIT_DEF`): an `undef` incoming edge to a phi emits zero moves or stores.

## 2. Where Pliron's Dead Params Originate & Why Neither `deadp` Nor `undefphi` Kills Them

In initial `visit_map.clif` (line 506, before any CLIF pass):

- `v5042..v5082` (the 6 `String` `(ptr, len)` payload params for `name`, `city`, `note`): 6 fresh `iconst.i64 0`s created by `pliron-clif-lower`'s `seal_all_blocks()` (`lower.rs:6370`, uninitialized variable reads).
- `v127` (`iconst.i64 0`), `v132` (`f64const 0.0`), `v138` (`iconst.i32 0`): `id.1`, `lat.1`, `lon.1`, `pop.1` payloads emitted by `ConstVal::Undef` / `UndefOp` / `PoisonOp` (`lower.rs:7811, 9595`).
- All 4 lowering sites (`6370, 7811, 9595, 12482`) already record into `self.undef`, which is dropped after optional `PLIRON_UNDEFPHI=1`.
- **Crucial CSE trap:** `v127` (`iconst.i64 0`) is **shared** on the `jump block1` edge between the `id` discriminant (`0`) and `id`'s payload (`undef`). A side table of `iconst 0` `Value` IDs cannot survive CSE/egraph; real `undef` requires a **distinct CLIF op** never folded/CSE'd with `iconst 0`.
- **Why `deadp` does not kill them:** they are genuinely live on the `Some` path at loop exit (constructing `Row`), not dead.
- **Why `undefphi` does not kill them:** `undefphi.rs` only folds `[undef, dominating_invariant]`; it cannot fold `[undef, loop_updated_val]`. Its `-125k` on `csv` comes from non-loop joins.

## 3. 9-Crate x86-64 Sweep of `PLIRON_UNDEFPHI` (`a06bd8dc`, 9/9 exact checksums)

| Crate | `def` (`a06bd8dc`) | `up` (`UNDEFPHI=1`) | `up_st` (`+STORED=1`) | `up_all_st` (`+HDR+LOOPS+STORED=1`) |
|---|---:|---:|---:|---:|
| **`csv`** | `499,388,447` | `-125,340 (-0.03%, -384 B)` | `-125,340 (-416 B)` | **`-1,591,451 (-0.32%, -624 B)`** |
| **`ripgrep`** | `625,960,030` | `-388,265 (-0.06%, -1,264 B)` | `-388,485 (-1,296 B)` | **`+8,102,455 (+1.29%, -352 B)`** |
| **`tokio`** | `286,180,716` | `+128,606 (+0.04%, +284 B)` | `+128,611 (+284 B)` | `+1,256,555 (+0.44%, +1,980 B)` |
| `httparse` | `126,420,012` | `0` | `0` | **`+6,860,000 (+5.43%, +144 B)`** |
| **`image`** | `439,829,430` | `-18 (+96 B)` | `-18 (+80 B)` | **`+28,410,013 (+6.46%, -164 B)`** |
| `rayon` | `65,937,644` | `+141 (+48 B)` | `-359 (+48 B)` | `-563,535 (-0.85%, +1,776 B)` |
| `blake3` | `30,221,691` | `0` | `0` | `+10,460 (+0.03%, +132 B)` |
| **`zstd`** | `343,260,296` | `-176,176 (-0.05%, +192 B)` | `-177,365 (+192 B)` | **`+25,782,541 (+7.51%, +796 B)`** |
| `sha2` | `102,732,088` | `0` | `0` | `0 (-16 B)` |
| **Total (9 crates)** | — | **`-561,052` (`-1,172 B`)** | **`-562,956` (`-1,236 B`)** | **`+68,267,038`** |

- **`up_all_st` is catastrophic** outside `csv`/`rayon` (`image +6.46%`, `zstd +7.51%`, `httparse +5.43%`, `ripgrep +1.29%`) — confirms `undefphi.rs`'s warning about folding `undef` on loop headers/in-loop joins.
- **`up` (`UNDEFPHI=1` alone)** is net **`-561,052 Ir` / `-1,172 B`** across 9 crates, not flipped yet because `tokio` regresses `+128,606 (+0.04%)` and should be diagnosed first.

## 4. `PhantomData` Inlining Comparison (`popular_csv.ll`)

| Function | LLVM IR insns | LLVM Placement | Pliron Placement |
|---|---:|---|---|
| `PhantomData<String>::deserialize` | `94` | Out-of-line | Out-of-line (`deserialize_string`, ties LLVM `-0.04M`) |
| `PhantomData<f64>::deserialize` | `97` | Out-of-line | Inlined into `visit_map` |
| `PhantomData<u64>::deserialize` | `224` | Out-of-line | Inlined into `visit_map` |
| `PhantomData<u32>::deserialize` | `296` | Out-of-line | Inlined into `visit_map` |

Inlining `PhantomData<f64/u64/u32>` into one `8,012 B` `visit_map` keeps all 7 `Option<T>` locals live across the integer/float parsers (amplifying the `[rsp]` spill gap: `7.90M` vs LLVM `5.09M`, `+2.81M`).

## 5. Recommended Next Steps (Design Scope)

1. **Real `undef` / `IMPLICIT_DEF` in Cranelift (structural, multi-target):** introduce a distinct non-CSE'd `undef` op (replacing `iconst 0` / `f64const 0.0` at `lower.rs:6370, 7811, 9595, 12482` only when legal) and treat it as a zero-copy edge arg in `machinst::lower` / `regalloc2` (omitting `xor`/`pxor`/`mov [rsp+off], reg` on preheader edges into loop headers). This matches LLVM directly across every derived `Deserialize` / `Option` / `Result` loop in Rust.
2. **Small local follow-on (`x64` prologue `xor` reuse):** even for real zeros, `visit_map`'s prologue (`23c3c..23c7d`) emits 5 redundant `xor eax/ecx, eax/ecx` instructions (`~335k` Ir) with no intervening writes; tracking a zeroed-GPR bitmask alongside `mcp` in `vcode.rs` (when flags are dead) drops those directly.
3. **Separate `tokio` diagnosis** if evaluating `PLIRON_UNDEFPHI` default-on (`-561k` / `-1,172 B` net vs `tokio +128.6k`).
