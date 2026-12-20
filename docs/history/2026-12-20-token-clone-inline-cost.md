# `Token::clone` inline cost-model diagnosis (`selectors_vm` residual)

Date: 2026-12-20
Base: `f4dc252a` (following [`2026-12-20-selectors-vm-residual.md`](2026-12-20-selectors-vm-residual.md))

Investigation-only report (no `inline.rs` change yet) answering why
`<cssparser::tokenizer::Token as Clone>::clone` (a 33-variant `CowRcStr` enum,
`#[inline]`-derived/attributed) is inlined at almost every callsite under
pliron (`bl Token::clone = 2` in `rust-html-rewriter`) while stock LLVM keeps
`24` calls (`~35-45 KB` across `cssparser`/`selectors`).

## TL;DR — exact mechanism

It is **neither** `PLIRON_INLINE_PAIR` **nor** pure `PLIRON_INLINE_HINT=4`
**nor** missing type-size multiplication. It is a **two-step bottom-up
self-blinding bug in `PLIRON_INLINE_SHAPE` + unbounded `MEM_USE`**:

1. **Before `CowRcStr::clone` is inlined into `Token::clone`**,
   `Token::clone` is `n=290, calls=10, warm=10/290` (`nwarm=10, nwarm_ops=290`).
   `combinator_shape_parts` (`pliron-ir-opt/src/inline.rs:265-282`) returns
   `true` (`nwarm=10 >= 6`, `290 < 10 * 160`), so:
   - `shape_hint` caps the `#[inline]` multiplier `4x -> 2x` (`t_base = 640`),
   - `shape_cap` caps `MEM_USE` via `capped_use_save` (`<= 4 * 20` per arg,
     `limit / 2 = 160` max), yielding **`t = 720`**.
2. **Bottom-up inlining expands 11 copies of `CowRcStr::clone`**
   (`#[inline]`, `n=66, calls=0, warm=0/66, t=1280`) **into `Token::clone`**,
   growing it **`290 -> 950` ops** (`3.28x`) and reducing `nwarm` from
   **`10 -> 0`** (`calls=0, warm=0/950`, where `warm={nwarm}/{nwarm_ops}` at
   `inline.rs:3614`).
3. **Dropping `nwarm` to `0` flips `combinator_shape_parts` from `true` to
   `false`** (`let dense_calls = nwarm > 0 && ...`), turning **both**
   `shape_hint` and `shape_cap` **OFF**:
   - `hint_mul` jumps `2x -> 4x`: `640 -> 1,280` (**`+640`**).
   - `MEM_USE` (`20` per load/store reachable from `sret`/`self` through
     GEP/bitcast chains, `param_uses` BFS budget `64` per arg at
     `inline.rs:763-811`) becomes **unbounded** across all 33 mutually-exclusive
     enum arms: `67 * 20 =` **`+1,340`** (up from `80`, a **`16.75x`** jump!).
   - **`t` jumps `720 -> 2,620` (`3.64x`)** at every callsite (`callers=2..6`)
     — even **`cost = 950 <= 1,280 + 1,340 = 2,620`**, easily accepting the
     950-op body everywhere!
4. **`single=true` (`free_mul=12`) then pulls in the 2nd copy** in callers that
   had 2 sites (`parse_attribute_flags`, `parse_nth`, `parse_tokens`): inlining
   site 1 drops CGU-local `callers` from `2 -> 1`; site 2 first hits
   `reject (growth)` (`1,433 > 1,280`), then re-enters on the next round with
   `single=true` and **`t = 3,840 + 1,340 = 5,180`** (bypassing `growth`).

Because `MEM_USE` alone contributes **`+1,340`** (already larger than the
entire `cost = 950` body!), lowering `PLIRON_INLINE_HINT` from `4` to `2`
(`t = 640 + 1,340 = 1,980`) **does not stop `Token::clone` from inlining**.
Even `PLIRON_INLINE_HINT=0` (`320 + 1,340 = 1,660 >= 950`) would still accept
it.

## Evidence from `PLIRON_TRACE=pliron::inline=debug`

From `/tmp/tok_inline.log` (`cssparser` and `selectors` builds):

```text
# 1. Before CowRcStr::clone is inlined into Token::clone (selectors-cgu.3):
check_for_parent -> Token::clone:
  n=290 calls=10 warm=10/290 cost=490 t=720: accept
  [lean=-1 single=false local=true taken=false callers=3 rec=false used=false guard=- size=629]

# 2. Bottom-up inlining expands 11x CowRcStr::clone into Token::clone (cssparser-cgu.2):
Token::clone -> CowRcStr::clone:
  n=66 calls=0 warm=0/66 cost=66 t=1280: accept [callers=11 ... size=290 -> 950]

# 3. After CowRcStr::clone is inlined, BOTH shape_hint and shape_cap turn OFF:
cssparser-cgu.2: expect_ident_matching -> Token::clone:
  n=950 calls=0 warm=0/950 cost=950 t=2620: accept [callers=5 ... size=1100]
cssparser-cgu.2: parse_tokens -> Token::clone:
  n=950 calls=0 warm=0/950 cost=950 t=2620: accept [callers=4 ... size=1255]
  n=950 calls=0 warm=0/950 cost=950 t=2620: reject (growth) [callers=4 ... size=1464]
  n=950 calls=0 warm=0/950 cost=950 t=5180: accept [single=true callers=1 ... size=2463]
cssparser-cgu.1: expect_colon -> Token::clone:
  n=950 calls=0 warm=0/950 cost=950 t=2620: accept [callers=6 ... size=1034]
cssparser-cgu.1: parse_nth -> Token::clone:
  n=950 calls=0 warm=0/950 cost=950 t=2620: accept [callers=2 ... size=2210]
  n=950 calls=0 warm=0/950 cost=950 t=2620: reject (growth) [callers=2 ... size=2673]
  n=950 calls=0 warm=0/950 cost=950 t=5180: accept [single=true callers=1 ... size=4057]
selectors-cgu.3: parse_attribute_flags -> Token::clone:
  n=950 calls=0 warm=0/950 cost=950 t=2620: accept [callers=2 ... size=1157]
  n=950 calls=0 warm=0/950 cost=950 t=2620: reject (growth) [callers=2 ... size=1433]
  n=950 calls=0 warm=0/950 cost=950 t=5180: accept [single=true callers=1 ... size=2383]
```

Exact threshold arithmetic:
- Normal callsite (`callers=2..6`): `320 * 4 + 67 * 20 = 1,280 + 1,340 = 2,620`.
- `single=true` callsite (`free_mul=12`): `320 * 12 + 67 * 20 = 3,840 + 1,340 = 5,180`.
- Notice `callers=5` and `callers=6` both got `t=2,620`, proving `PLIRON_INLINE_PAIR`
  (which only applies when `callers <= 2` and defaults to `0` at `inline.rs:1874`)
  is completely uninvolved.

Total across the traced `cssparser`/`selectors` units: `14` accepts, `3`
growth rejects (each of those 3 later accepted under `single=true`).

## `rust-html-rewriter` A/B confirmation

`bench/heldout/ab.py rust-html-rewriter llvm pliron nopair:PLIRON_INLINE_PAIR=0 hint2:PLIRON_INLINE_HINT=2 h2np:PLIRON_INLINE_HINT=2,PLIRON_INLINE_PAIR=0 --backend target/fast/librustc_codegen_pliron.dylib --rounds 5` (`target/heldout` removed afterward):

| side | ms | × llvm | min | instr M | × llvm | cycles M | × llvm | ipc | `__text` | `selectors_vm` | `bl Token::clone` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `llvm` | 4.760 | 1.000 | 4.668 | 102.40 | 1.000 | 23.64 | 1.000 | 4.33 | 587,120 B | 93,300 B | **24** |
| `pliron` | 5.053 | 1.062 | 4.904 | 109.59 | 1.070 | 24.63 | 1.042 | 4.45 | 716,336 B | 148,448 B | **2** |
| `nopair` (`PAIR=0`) | 5.005 | 1.052 | 4.857 | 109.32 | 1.068 | 24.29 | 1.027 | 4.50 | 716,336 B | 148,448 B | **2** |
| `hint2` (`HINT=2`) | 5.090 | 1.069 | 4.985 | 112.17 | 1.095 | 24.84 | 1.051 | 4.52 | 689,904 B | 135,120 B | **2** |
| `h2np` (`HINT=2,PAIR=0`) | 5.184 | 1.089 | 5.037 | 112.63 | 1.100 | 25.66 | 1.085 | 4.39 | 689,904 B | 135,120 B | **2** |

Takeaways:
- `nopair` is byte-identical to `pliron` (`716,336 B`, `selectors_vm = 148,448 B`, `bl Token::clone = 2`), confirming `PLIRON_INLINE_PAIR` is innocent.
- `hint2` shrank `__text` by `-26.4 KB` (`selectors_vm -13.3 KB`) by cutting *other* `#[inline]` helpers, left `bl Token::clone = 2` completely untouched (because `640 + 1,340 = 1,980 >= 950`), and regressed instructions `+2.58 M` (`+2.4%`).

## Answering the (a) / (b) / (c) question & PGO interaction

- **(a) Cold/mutually-exclusive discriminator arms — YES, primary cause (via `MEM_USE`)**:
  In a 33-arm `match`, only **one** arm runs per call, yet `param_uses` credits
  `+20` to **all** loads/stores across all 33 arms simultaneously (`+1,340`
  threshold credit from mutually-exclusive `sret`/`self` writes/reads!). That
  is directly analogous to LLVM refusing to sum mutually-exclusive switch-arm
  bonuses (and works without profile counts).
- **(b) Type-size multiplication — NO**: `Token::clone` isn't a single wide
  memcpy; it's a `SwitchOp` dispatching 33 arms whose 11 `CowRcStr::clone` calls
  were expanded inline first.
- **(c) Simple cost budget (`#[inline]` hint multiplier) — PARTIAL, secondary**:
  `HINT=4` alone (`1,280`) still passes `cost = 950`, even with `shape_cap`
  (`1,280 + 160 = 1,440 >= 950`). **Both** `shape_cap` (`<= 160`) **and**
  `shape_hint` (`4x -> 2x = 640`) are required together: `640 + 160 = 800 < 950`.
  (And once callsite 1 is rejected, CGU-local `callers` never drops to `1`, so
  the `single=true` `t = 5,180` escalation never fires either!)
- **Interaction with PGO**: With profile counts, cold enum arms can be weighted
  down or skipped, and hot callers could still justify inlining a truly hot
  clone. Even without counts, the static fix below stops the `MEM_USE` +
  bottom-up self-blinding bug everywhere.

## Recommended fix shape (not yet implemented)

Because `inline.rs:3080-3087` notes that unconditionally capping
`MEM_USE`/`FOLD_USE` regressed leaf-heavy crates (`tiny-skia`, `hashbrown`,
`miniz::transfer`), keep the fix surgical on the two exact failure modes:

1. **Cap `MEM_USE`/`FOLD_USE` on mutually-exclusive `SwitchOp` dispatchers (or
   via `capped_use_save` whenever a callee has a large `SwitchOp` / many arms)**
   — a single `sret` pointer written in 33 mutually-exclusive arms must not
   accumulate `+1,340` credit as if all 33 arms ran on every call. (Alternative:
   weight `param_uses` inside `SwitchOp` arms by `max` across arms instead of
   `sum`, which models a single executed arm directly and leaves straight-line
   leaf/loop bodies like `miniz::transfer` and `rehash` untouched!)
2. **Preserve `combinator_shape` across bottom-up inlining (sticky flag or
   multi-arm `SwitchOp` check in `shaped_hint_mul`)** — when bottom-up inlining
   turns a `nwarm=10, n=290` combinator/enum-clone into `nwarm=0, n=950`, it
   must not suddenly earn a *higher* `#[inline]` multiplier (`2x -> 4x`) and
   *uncapped* `MEM_USE` (`80 -> 1,340`).

On `Token::clone` (`cost=950`), combining (1) and (2) gives
`t = 320 * 2 + <= 160 = <= 800 < 950`, rejecting all 14 post-inline accepts and
preventing the 3 `single=true` second-copy explosions — without lowering
`PLIRON_INLINE_HINT` globally or regressing hot `#[inline]` helpers.

(Also check the pre-inline `check_for_parent` site where `n=290, cost=490 <=
t=720`; that is a single callsite.)

## Queued follow-up items

1. Implement & sweep the default-off fix above (`PLIRON_INLINE_SWITCHUSE` or
   sticky combinator shape + `SwitchOp` arm `max` in `param_uses`), measuring
   `rust-html-rewriter` (`__text`, `selectors_vm`, `bl Token::clone`, runtime),
   `ctime-v3`, `appbench-ext`, and 8-app `heldout` (including `tiny-skia`,
   `hashbrown`, `miniz`).
2. `OnAttributesExpr::compile_expr` closure duplication of vectorized
   `eq_ignore_ascii_case` (`20 syms, ~14.9 KB vs LLVM ~2.4 KB`).
3. Minor codegen quality item: `eq_ci` uses `ext.16b + and.16b` reduction where
   LLVM uses `uminv.16b` (file separately).
