# 2026-12-20: `bigint_modpow` Re-check and `num-bigint` / `selectors_vm` SIZ Attribution (`698a859d`)

## 1. `bigint_modpow` Re-check (macOS `aarch64`, `origin/main` `698a859d`)

Re-measured `bench/appbench-ext/run.py --only bigint_modpow --rounds 7` against `target/fast/librustc_codegen_pliron.dylib` (`3e787347` `PLIRON_CARRYCHAIN` is already in `DEFAULT_ON`):

| Workload | LLVM (ms) | Pliron (ms) | Wall | Retired ins | Cycles | Checksum |
|---|---:|---:|---:|---:|---:|---|
| `bigint_modpow` | `19.26` | `19.59` | **`1.017×`** | `1.065×` | `1.017×` | `OK` |

The `1.664×` number on the `f0dee821` reference line in `docs/PARITY.md` is stale (measured before `3e787347`). No bisection needed.

## 2. `num-bigint` SIZ Attribution (`159,175 B` LLVM `-C embed-bitcode=no` vs `235,209 B` pliron = `1.478×`, `+76,034 B`)

### Kill-switches (`llvm-size` over rlib `.o` members)

| Knob | `.text` (B) | Ratio vs LLVM | Delta vs default |
|---|---:|---:|---:|
| `PLIRON_INLINE_GROWTH=0` | `205,993` | **`1.294×`** | **`−29,216 B`** |
| `PLIRON_INLINE_HINT=1` | `207,677` | **`1.305×`** | **`−27,532 B`** |
| `PLIRON_MEMFAST=0` | `224,573` | `1.411×` | `−10,636 B` |
| `PLIRON_INLINE_HINT=2` | `227,573` | `1.430×` | `−7,636 B` |
| `PLIRON_INLINE_GROWTH=640` | `228,229` | `1.434×` | `−6,980 B` |
| `PLIRON_INLINE_GROWTH=640,HINT=2` | `228,581` | `1.436×` | `−6,628 B` |
| `PLIRON_JUMPTHREAD=0` | `228,673` | `1.437×` | `−6,536 B` |
| `PLIRON_INLINE_GROWTH=320` | `231,481` | `1.454×` | `−3,728 B` |
| `PLIRON_PUNROLL=0` | `230,761` | `1.450×` | `−4,448 B` |
| `PLIRON_MEMFAST_SMALLFN=0` | `232,665` | `1.462×` | `−2,544 B` |
| `PLIRON_LOOPROT=0` | `245,385` | `1.542×` | `+10,176 B` |
| `PLIRON_INLINE_ONCE=0` | `252,221` | `1.585×` | `+17,012 B` |
| `PLIRON_INLINE_MODEL=0` | `254,065` | `1.596×` | `+18,856 B` |
| `PLIRON_INLINE=0` | `263,205` | `1.654×` | `+27,996 B` |

### Top function deltas & exact mechanism

- `plain_modpow`: `3,408 B` vs `0` (`+3,408`)
- `BigUint::modinv`: `5,440 B` vs `2,476 B` (`+2,964`)
- 5× `BigUint::pow<u128/usize/u32/u16/u8>`: **`+11,624 B`** (`2,672–3,280 B` vs LLVM `752–760 B`, `u128` `2,736 B` vs `0`)
- `BigInt::bitor_assign`: `3,312 B` vs `948 B` (`+2,364`)
- `to_radix_le`: `6,256 B` vs `4,000 B` (`+2,256`)
- `BigInt::set_bit`: `2,352 B` vs `176 B` (`+2,176`)
- **`PLIRON_REMARKS` on `Pow<u8>::pow` / `Pow<u16>::pow`:** `Mul::mul` (`n=995`, `calls=27`, `warm=21/965`, `cost=1535`, **`t=1700`**) and `MulAssign::mul_assign` (`n=603`, `calls=18`, `warm=14/582`, `cost=963`, **`t=1740`**) are dense call-carrying dispatchers (`41–46 ops/call < COMBINATOR_OPS_PER_CALL=160`). They escape `combinator_shape_parts` (`pliron-ir-opt/src/inline.rs:261–263`) **solely because `!in_loop` is false inside the square-and-multiply loop**.

## 3. `selectors_vm` SIZ Attribution (`rust-html-rewriter`, macOS `aarch64`)

Baseline (`nm -n` sum over symbols): `llvm` `selectors_vm 84,836 B` (202 fns) / total `568,440 B`; `pliron` `selectors_vm 156,928 B` (255 fns) / total `715,580 B` (**`1.850×`**, `+72,092 B` in `selectors_vm`, `+147,140 B` total).

### Kill-switches (`nm -n` sum)

| Knob | `selectors_vm` (B) | Ratio vs LLVM | Delta | Total `.text` (B) | Total delta |
|---|---:|---:|---:|---:|---:|
| `PLIRON_INLINE_GROWTH=0` | `92,784` | **`1.094×`** | **`−64,144 B`** | `595,292` | **`−120,288 B`** |
| `PLIRON_INLINE=0` | `103,408` | `1.219×` | `−53,520 B` | `651,804` | `−63,776 B` |
| `PLIRON_INLINE_HINT=1` | `125,104` | `1.475×` | `−31,824 B` | `666,796` | `−48,784 B` |
| `PLIRON_JUMPTHREAD=0` | `134,208` | `1.582×` | `−22,720 B` | `683,964` | `−31,616 B` |
| `PLIRON_INLINE_ONCE=0` | `147,232` | `1.735×` | `−9,696 B` | `709,996` | `−5,584 B` |
| `PLIRON_MEMFAST=0` | `150,880` | `1.778×` | `−6,048 B` | `703,804` | `−11,776 B` |
| `PLIRON_MEMFAST_SMALLFN=0` | `155,616` | `1.834×` | `−1,312 B` | `710,716` | `−4,864 B` |
| `PLIRON_PUNROLL=0` | `156,480` | `1.844×` | `−448 B` | `713,340` | `−2,240 B` |
| `PLIRON_LOOPROT=0` | `157,440` | `1.856×` | `+512 B` | `719,868` | `+4,288 B` |

Top `selectors_vm` deltas: `servo_arc::Arc::from_header_and_iter_alloc` (`7,040 B` vs `0`), `parse_one_simple_selector` (`5,168 B` vs `0`), `parse_attribute_selector` (`5,568` vs `2,336 B`), `parse_qualified_name` (`3,856` vs `1,088 B`), `Stack::build_state` (`3,232` vs `568 B`), `TypedChildCounterMap::add_child` (`4,128` vs `1,568 B`), and cold `FnOnce::call_once` **vtable thunks** (`2,352–2,368 B` vs LLVM `72–76 B`).

### Speed vs size tradeoff (`rust-html-rewriter`, 7 interleaved rounds, `size -m` `__text`)

| Side | Wall (ms) | Ratio | Retired ins (M) | Cycles (M) | Total `__text` (B) | `selectors_vm` (B) |
|---|---:|---:|---:|---:|---:|---:|
| `llvm` | `4.870` | `1.000` | `103.75` | `23.09` | `587,120` | `93,300` |
| `pliron` (`GROWTH=1280, HINT=4`) | `5.076` | `1.042` | `110.53` | `24.04` | `738,096` | `166,080` |
| `PLIRON_INLINE_GROWTH=0` | `6.200` | `1.273` | `126.74` | `28.44` | `630,000` | `99,856` |
| **`PLIRON_INLINE_GROWTH=320`** | **`5.088`** | `1.045` | `112.72` | `24.16` | **`670,064`** (`−68.0 KB`) | **`121,280`** (`−44.8 KB`) |
| **`PLIRON_INLINE_GROWTH=640`** | **`5.027`** | **`1.032`** | `111.91` | `24.28` | **`694,576`** (`−43.5 KB`) | **`142,528`** (`−23.6 KB`) |
| **`PLIRON_INLINE_HINT=2`** | **`5.035`** | **`1.034`** | **`110.74`** | **`24.00`** | **`706,416`** (`−31.7 KB`) | **`147,616`** (`−18.5 KB`) |

## 4. Shared Root Cause & Recommended Next Step

Both `num-bigint` and `selectors_vm` point straight at the same inliner defaults (`GROWTH_MULT=4` = `1,280` ops and `PLIRON_INLINE_HINT=4`) plus two surgical gates:
1. **`PLIRON_INLINE_GROWTH=640` (or `320`) / `PLIRON_INLINE_HINT=2`:** sweep across `ctime-v3` + `appbench` / `appbench-ext` / `heldout` (on `rust-html-rewriter`, `GROWTH=320` cuts `−68.0 KB` total / `−44.8 KB` `selectors_vm` at flat speed, `GROWTH=640` cuts `−43.5 KB` and runs `−1.0%` faster, `HINT=2` cuts `−31.7 KB` and runs `−0.8%` faster; `GROWTH=0` is too blunt at `+22.1%` slower).
2. **Dense-call `#[inline]` shape in loops (`combinator_shape_parts`, `inline.rs:261–263`)** and **cold `call_once` vtable thunks** (`2.3 KB` vs `72 B`).
