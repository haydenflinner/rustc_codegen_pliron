# `rust-html-rewriter` x86-64 Inliner-Economics Investigation (2026-12-26)

Follow-up to [`2026-12-26-heldout-x64.md`](2026-12-26-heldout-x64.md) (`+4.90M`,
`1.0899x`) on `big-vps` (`x86_64-unknown-linux-gnu`, i7-7700).

## Verdict

**Documented negative for inliner-knob tuning on x86-64.** No existing inliner
knob recovers a meaningful fraction of the `+4.73M` (`1.0897x`) gap on
`c04e4cf9`, and loosening the core gates (`TWOPASS_WARMCALL=1`,
`TWOPASS_FANIN=0`, `TWOPASS=0`, or combining them) makes `rust-html-rewriter`
**+461k to +807k slower** and **+20 to +42 KB larger**. Even doubling
`PLIRON_INLINE_TWOPASS_T` from `170` to `350` recovers only **`-339,903`
(`7.2%`)** at **`+68,584 B` (`+7.0%`)** `.text`. Total non-runtime dynamic
calls differ by only **`+62,805`** (`1,145,918` → `1,208,723`, `+5.5%`), so
the bulk of the remaining gap is **inlining-independent codegen and scalar-loop
overhead** (`stack.rs`, `state_body.rs:58`, `raw_vec/mod.rs`, un-unrolled
scalar `to_ascii_lowercase`, `encoding_rs`), not inliner thresholds.

Side finding: **pliron miscompiles `cssparser-macros`** under four looser
inliner settings (`compiler/fallback mismatch L522` / `use-after-free in
proc_macro handle`); see §4.

## 1. Method

- **Host / baseline**: `big-vps`, isolated checkout `/root/pliron-helium` at
  `c04e4cf9`, release dylib (`cargo build --release`).
- **Build flags**: `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`,
  `CARGO_PROFILE_RELEASE_STRIP=none`, `RUSTC_WRAPPER=""`,
  `-C codegen-units=1 -C opt-level=3` (for both LLVM and pliron).
- **Exact counts**: Valgrind 3.27.1 callgrind under
  `flock /tmp/pliron-bench.lock`, `--dump-instr=yes --dump-line=yes
  --compress-strings=no --compress-pos=no`. Every run produced the exact
  expected stderr (`output size: 883063 bytes, size change: +133079 bytes`).
- **Symbol attribution**: true ELF address lookup (`llvm-nm -n`), not
  callgrind `fn=` context.

Note: on the earlier `c3a1b5f6` binary in `/root/pliron-neon-heldout`,
`StartTag::serialize_self` called an out-of-line 5-instruction (`0x11` B)
`<&mut dyn FnMut<(&[u8],)> as FnMut>::call_mut` thunk (`62,794`× =
`+313,970` insns). On **`c04e4cf9` (`build-def`), `call_mut` is already
inlined** into `StartTag::serialize_self` (`callq *0x20(%rax/%rbx)`), though
LLVM additionally hoists the vtable slot load into `%rbp` (`callq *%rbp`).

## 2. Complete x86-64 Exact-Callgrind Inliner Sweep

| Variant | Knobs | Exact `Ir` | `vs_def` | `ratio_L` | `.text` B | `vs_def` B |
|---|---|---:|---:|---:|---:|---:|
| `llvm` | stock rustc | `52,727,966` | `-` | `1.0000x` | `915,302` | `-` |
| `def` | defaults (`c04e4cf9`) | `57,457,188` | `0` | `1.0897x` | `986,469` | `0` |
| `def_tgt` | defaults (`--target x86_64-...`) | `57,457,209` | `+21` | `1.0897x` | `986,533` | `+64` |
| `tp_t350` | `TWOPASS_T=350` (`--target`) | `57,117,285` | **`-339,903`** | `1.0832x` | `1,055,053` | **`+68,584`** |
| `nosave0` | `TWOPASS_NOSAVE=0` | `57,418,349` | `-38,839` | `1.0890x` | `991,213` | `+4,744` |
| `noopcall` | `NOOPCALL=1` | `57,457,192` | `+4` | `1.0897x` | `986,449` | `-20` |
| `capsave` | `CAPSAVE=1` | `57,457,192` | `+4` | `1.0897x` | `986,945` | `+476` |
| `leantp3` | `LEAN_TP=3` | `57,457,192` | `+4` | `1.0897x` | `986,469` | `0` |
| `growth4k` | `GROWTH=4000` | `57,457,206` | `+18` | `1.0897x` | `986,469` | `0` |
| `tp_t220` | `TWOPASS_T=220` | `57,465,384` | `+8,196` | `1.0898x` | `1,009,993` | `+23,524` |
| `warmcall` | `TWOPASS_WARMCALL=1` | `57,917,811` | **`+460,623`** | `1.0984x` | `1,012,853` | `+26,384` |
| `twopass0` | `TWOPASS=0` (`--target`) | `57,925,955` | **`+468,767`** | `1.0986x` | `1,007,049` | `+20,580` |
| `fanin0` | `TWOPASS_FANIN=0` | `58,003,145` | **`+545,957`** | `1.1000x` | `1,006,073` | `+19,604` |
| `combo` | `WARMCALL=1+NOOPCALL=1+FANIN=0` (`--target`) | `58,264,585` | **`+807,397`** | `1.1050x` | `1,028,785` | `+42,316` |

Key observations from the `PLIRON_REMARKS` dump (`156,051` inline remarks on
`def`) and per-variant ELF-symbol diffs:

- **Why `warmcall` regressed (`+460,623`)**: it inlined `OnceCell::get_or_try_init`
  (`-259k`), `Stack::push_item` (`-394k`), and `Delegate::token_produced`
  (`-370k`), but displaced/bloated `TagScanner::tag_open_state` (`+465k`),
  `end_tag_open_state` (`+1,011k` vs `-1,260k` `tag_name_state`),
  `SelectorMatchingVm::exec_without_attrs` (`+449k`), and
  `LexemeSink::handle_tag` (`+405k`).
- **Why `fanin0` regressed (`+545,957`)**: disabling `TWOPASS_FANIN` let small
  helpers consume budgets and pushed `TagScanner::emit_tag_hint` (`+1,277k`),
  `LexemeSink::handle_tag` (`+405k`), and `StartTag::into_bytes` (`+279k`)
  out-of-line.
- **Why `tp_t350` only won `-339,903`**: it successfully inlined
  `from_iter(to_ascii_lowercase)` (`-786k`), `BytesCow::as_lowercase_string`
  (`-457k`), `StackItem::into_owned` (`-487k`), `Stack::push_item` (`-394k`),
  `drop_glue::<Drain>` (`-290k`), `OnceCell::get_or_try_init` (`-259k`), and
  `attribute_value_double_quoted_state` (`-896k`), but blew up
  `TagScanner::tag_open_state` (`+1,384k`), `SelectorMatchingVm::exec_without_attrs`
  (`+699k`), and moved `IterMut<Attribute>` (`+1,324k`) and `exec_for_start_tag`
  (`+1,125k`).
- **Why `noopcall` / `capsave` / `leantp3` were flat (`+4`)**: none of them
  moved the rejected thresholds in `lol_html` (`from_iter` stayed at `260 > 170`
  even after the `-80` alloc-shim waiver).
- **Previous global rulings remain intact**: `TWOPASS_WARMCALL=1` (`+3.5%` on
  `appbench-w11`), `TWOPASS_FANIN=0` (`+66 KB` `ctime-v3`), and `CAPSAVE=1`
  (`csv +0.33%` vs `tokio -1.35%`) stay at their current defaults.

## 3. Where the `+4.73M` Gap Actually Lives (`def` vs `llvm`)

By object:
- App binary: `41,640,575` (LLVM) vs `47,473,558` (pliron), **`+5,832,983`**
- `libc.so.6`: `10,772,772` (LLVM) vs `9,665,687` (pliron), **`-1,107,085`**
  (`MEMFAST` inline copy pyramid offsets `core/src/ptr/mod.rs` `+1,204,301`,
  net **`+97,216`**).

Dynamic call edges:
- Total dynamic calls: `1,542,868` (LLVM) vs `1,493,652` (pliron), `-49,216`.
- Non-RT calls (excluding `mem*` / `__rust_*alloc` / `no_alloc_shim`):
  `1,145,918` (LLVM) vs `1,208,723` (pliron), **`+62,805` (`+5.5%`)**.

Top **inlining-independent** source-file deltas (`def - llvm`):
- `lol_html/src/selectors_vm/stack.rs`: **`+800,925`** (`491,623` → `1,292,548`,
  `2.63x`; `StackItem::into_owned` lines `183–205` `+438k`, `pop_up_to`
  `:279/:297` `+207k`).
- `lol_html/src/parser/state_machine/syntax_dsl/state_body.rs:58`:
  **`+774,550`** (`379,887` → `1,154,437`; `match $ch` state-machine dispatch,
  alongside `state.rs` `+353k` and `tag_scanner/actions.rs` `+337k`).
- `alloc/src/raw_vec/mod.rs`: **`+565,257`** (`:635` `+308k`, `:911` `+252k`).
- `alloc/src/vec/spec_from_iter_nested.rs`: **`+449,955`** (`33,036` →
  `482,991`). Exact PC count of the `to_ascii_lowercase` loop in `from_iter`
  (`102,088` bytes, avg **`7.5 B/call`**):
  - **Pliron**: `1,122,968` insns (**`11` insns/byte**, un-unrolled scalar loop
    with redundant `leaq 1(%rcx,%r12), %rax`, rejected by `loopvec` with
    `no counting exit block105`).
  - **LLVM**: `658,432` insns (**`6.45` insns/byte**, 2× unrolled scalar tail).
    **LLVM's 32 B and 8 B SSE2 loops executed 0 times.**
- `core/src/ptr/{const_ptr,mut_ptr}.rs`: **`+699,715`** (`+382k` + `+318k`).
- `encoding_rs`: `fast.rs` `+214k`, `utf_8.rs` `+170k` (`utf8_valid_up_to`
  `+227k`, ASCII loop `0xaf498..0xaf4aa` runs `124,529`× at 6 insns/byte).

Actionable follow-ups (outside inliner thresholds):
1. Scalar `2×` unroll / redundant-IV cleanup for short `< 8 B` `to_ascii_lowercase`
   and `utf8_valid_up_to` loops (~`465k` in `from_iter` alone).
2. `state_body.rs:58` `match $ch` lowering in `TagScanner`/`Lexer` (`+775k`).
3. `StackItem::into_owned` / `Stack::push_item` sret/copy codegen (`+801k`).

## 4. Side Finding: `cssparser-macros` Miscompile Under Looser Inlining

When `cargo build --release` compiled host proc-macros through pliron
(`c04e4cf9`, no `--target`), **four** inliner variants failed while compiling
`cssparser v0.35.0` (`match_byte!` macro in `cssparser-macros`):

- `PLIRON_INLINE_TWOPASS=0`: `proc macro panicked: compiler/fallback mismatch L522`
  (`serializer.rs:228`, 8 errors)
- `PLIRON_INLINE_TWOPASS_T=260`: `proc macro panicked: use-after-free in proc_macro handle`
  (`tokenizer.rs:1385`, 11 errors)
- `PLIRON_INLINE_TWOPASS_T=350`: `proc macro panicked: use-after-free in proc_macro handle`
  (`serializer.rs:257`, 2/2 runs)
- `PLIRON_INLINE_TWOPASS_WARMCALL=1 PLIRON_INLINE_NOOPCALL=1 PLIRON_INLINE_TWOPASS_FANIN=0`:
  `proc macro panicked: compiler/fallback mismatch L522` (`serializer.rs:228`, 16 errors)

Passing `--target x86_64-unknown-linux-gnu` (so cargo builds `cssparser-macros`
with host LLVM) eliminated all four failures. Needs a separate miscompile triage.
