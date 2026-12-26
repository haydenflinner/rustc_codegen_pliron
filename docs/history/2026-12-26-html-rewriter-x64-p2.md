# `rust-html-rewriter` x86-64 Priority 2 Investigation & Opt-in Wins (2026-12-26)

Follow-up to [`2026-12-26-html-rewriter-x64-inliner.md`](2026-12-26-html-rewriter-x64-inliner.md)
on `big-vps` (`x86_64-unknown-linux-gnu`, i7-7700), rebased on `e17bdf02`
(includes `11969548` `memcpyopt` fix and `e17bdf02` `slotmerge::stale_markers`
hardening).

## Summary

Four new **default-off** opt-in knobs were implemented, unit-tested, and
measured with exact callgrind instruction counts (`-C codegen-units=1 -C
opt-level=3 --target x86_64-unknown-linux-gnu`, release dylib), alongside
existing `PLIRON_SWITCHADAPT=1`. Every run verified `output size: 883063 bytes`
and `size change: +133079 bytes`.

| Variant | Knobs | Exact `Ir` | `vs_def` | `ratio_L` | `.text` B | `vs_def` B |
|---|---|---:|---:|---:|---:|---:|
| `llvm` | stock rustc | `52,757,821` | `-` | `1.0000x` | `582,758` | `-` |
| `def` | defaults (`e17bdf02`) | `57,248,113` | `0` | `1.0851x` | `651,638` | `0` |
| `zext` | `PLIRON_X64_ZEXT_UEXT32=1` | `57,190,551` | **`-57,562`** | `1.0840x` | `651,558` | **`-80`** |
| `pretest` | `PLIRON_X64_SWITCH_PRETEST=1` | `57,131,135` | **`-116,978`** | `1.0829x` | `652,182` | `+544` |
| `jtbranch` | `PLIRON_X64_JT_BRANCH=1` | `57,039,944` | **`-208,169`** | `1.0812x` | `651,318` | **`-320`** |
| `jt_all` | `zext + pretest + jtbranch` | `56,926,401` | **`-321,712`** | `1.0790x` | `651,894` | `+256` |
| `switchadapt` | `PLIRON_SWITCHADAPT=1` (existing) | `56,899,509` | **`-348,604`** | `1.0785x` | `647,990` | **`-3,648`** |
| `ivcmp_peel` | `PLIRON_IVCMP_PEEL=1` | `57,168,918` | **`-79,195`** | `1.0836x` | `651,766` | `+128` |
| `short2` | `PLIRON_PUNROLL_COUNTED_SHORT=2` (reverted) | `57,451,683` | `+203,570` | `1.0890x` | `652,790` | `+1,152` |
| `iv_short2` | `ivcmp_peel + short2` (reverted) | `57,576,616` | `+328,503` | `1.0913x` | `652,966` | `+1,328` |
| `sw_iv` | `switchadapt + zext + ivcmp_peel` | `56,820,177` | **`-427,936`** | **`1.0770x`** | `648,118` | **`-3,520`** |
| `sw_jt_iv` | `switchadapt + jt_all + ivcmp_peel` | `56,820,130` | **`-427,983`** | **`1.0770x`** | `648,086` | **`-3,552`** |

Net best combination: **`-427,983` exact instructions (`1.0851x -> 1.0770x`)**
and **`-3,552 B` `.text`**.

## Genus-by-Genus Findings

### Genus 1: `from_iter` / `to_ascii_lowercase` loop (`spec_from_iter_nested.rs`)

- **Why the redundant `lea 0x1(%rcx,%r12,1), %rax` survived**:
  `PLIRON_IVPTR_X64IDX` (default-on on x86-64) rewrote `src_ptr` and `dst_ptr`
  to `src + i` and `dst + i`, turning the exit test into
  `icmp ne (iadd (iadd src, i), 1), end`. `ivcmp.rs` only matched a bare loop
  `Param` inside the outer `iadd`.
- **`PLIRON_IVCMP_PEEL=1` (`pliron-clif-opt/src/ivcmp.rs`)**: peels one constant
  `iadd` from `(p + c) + base` or `(p + base) + c`, reusing an existing `p + c`
  step in the block (else folding `- c` into the preheader bound). Confirmed in
  `bin-ivcmp_peel` (`8d68c: sub %r12,%r13` hoisted; loop now ends with
  `add $1,%rcx; cmp %r13,%rcx; jne`). Exact win: **`-79,195`**.
- **Documented negative — `PLIRON_PUNROLL_COUNTED_SHORT=2` (reverted)**:
  unrolling small pure counted loops in `s_punroll` (line 7332, *before*
  `ivcmp` at line 7700) saw the pre-`ivcmp` `PLIRON_PUNROLL_BASEINV` compare
  and emitted a 2-exit unrolled loop (`lea 2; cmp; je; lea 3; cmp; jb`) plus a
  6-instruction prologue guard, regressing **`+203,570`** (`+328,503` with
  `ivcmp_peel`). A viable `2x` scalar tail must run *after* `ivcmp_peel` and
  emit a single `lim = len - 1` compare per 2 bytes.

### Genus 2: `state_body.rs:58` match lowering (`Lexer` / `TagScanner`)

- **`attribute_name_state`**: stock x86-64 Cranelift emitted a 10-instruction
  Spectre-clamped jump table (`add $-9; movzbl; mov $0x36; mov %r9d,%r9d; cmp;
  cmovb; lea; movslq; add; jmp *`) for every byte including ASCII letters.
  - `PLIRON_X64_ZEXT_UEXT32=1`: drops the redundant `movl r32, r32`
    (**`-57,562`**, **`-80 B` `.text`**, zero symbol losses).
  - `PLIRON_X64_SWITCH_PRETEST=1`: x64 port of aarch64's
    `PLIRON_SWITCH_PRETEST` (`-116,978`, `+544 B` `.text`, zero symbol losses).
  - `PLIRON_X64_JT_BRANCH=1`: emits `cmpq $n, idx; jae default` inside
    `JmpTableSeq` via `one_way_jmp` (no `add_cond_branch`), omitting the
    trailing table slot (**`-208,169`**, **`-320 B` `.text`**).
  - Combined `jt_all`: **`-321,712`** (`+256 B` `.text`).
  - Existing **`PLIRON_SWITCHADAPT=1`**: turned `attribute_name_state` into a
    7-instruction ASCII fast-loop with a hoisted `bt` bitmask (`-348,604`,
    **`-3,648 B` `.text`**, zero symbol losses across the whole program).
    `sw_jt_iv` vs `sw_iv` differs by only `47` instructions, showing
    `switchadapt` already handles all hot `lol_html` byte switches.
- **`tag_name_state` (open)**: `def` keeps `movabs $0x100003600, %rax` inside
  the `< 0x3f` cold path, emits a 3-branch ASCII alpha test
  (`cmp 0x61; jb; cmp 0x7a; jbe; ...; cmp 0x41; jb; cmp 0x5a; jbe`) instead of
  `and 0xdf; add 0xbf; cmp 0x19; jbe`, and emits `mov $0x1f; mov $0x5; shl; and;
  movzbl; add; or` instead of 4 instructions (`shl; and $0x1f; add $5; or`).
  A general paired-range branch fold (`[lo, hi] U [lo|bit, hi|bit]` ->
  `((x & !bit) - lo) <=u (hi - lo)`) is the clean follow-up.

### Genus 3: `StackItem::into_owned` sret copy (`stack.rs`, open)

- `def` keeps `StackItem::into_owned` out-of-line (144-byte sret copy;
  `TWOPASS_T=170` rejects it).
- Entry block `0x65231..0x65242` unconditionally stores `self.local_name`
  (`0x70..0x88`) to `sret`, then re-loads `0x70` (`0x65249`) and `0x78`
  (`0x6525a`) because `loadfwd` does not extract `i64` halves from an `i128`
  load across the `sret` store.
- On the `BytesCow::Owned` arm (`0x652dd..0x652e5`), it stores the exact same
  24 bytes to `sret+0x70..0x88` a second time; `dse` keeps the entry store
  (live on `LocalName::Hash`), and `local_redundant_stores` is block-local so
  it cannot eliminate the cross-block duplicate.

## Next Steps

1. Run popular-crate + heldout x86-64 sweep on `PLIRON_SWITCHADAPT=1`,
   `PLIRON_X64_ZEXT_UEXT32=1`, `PLIRON_X64_SWITCH_PRETEST=1`,
   `PLIRON_X64_JT_BRANCH=1`, and `PLIRON_IVCMP_PEEL=1` to decide which to flip
   default-on (especially `PLIRON_SWITCHADAPT=1`: `-348.6k` and `-3.6 KB`).
2. Follow up on `tag_name_state` paired-range alpha fold, `StackItem::into_owned`
   cross-block redundant store / `i128`-half load forwarding, and a post-`ivcmp`
   single-compare `2x` scalar tail for `from_iter`.
