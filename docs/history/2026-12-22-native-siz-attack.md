# Native SIZ: the attack plan from the genus table (2026-12-22)

The plan comes from `2026-12-22-native-siz-genus.md`. Its items, in order:
same-CGU identical bodies (LLVM's `MergeFunctions`), entry alignment, dead
internalized globals. The deep projects (the memcpy expansion genus, the
regalloc move census) are scoped at the end.

Sizes are `__text` bytes of the eight sizgenus inputs (release dylib,
`PLIRON_STEPCACHE=0`, `harness/sizgenus/b.py`), on macOS aarch64.

## 1. `PLIRON_MERGEFN`: MergeFunctions at emission

**What LLVM does for rustc.** `rustc_codegen_llvm` declares every
function `unnamed_addr` (`declare.rs`: "Function addresses in Rust are
never significant, allowing functions to be merged"). It runs LLVM's
`MergeFunctions` pass with `-mergefunc-use-aliases` when
`sess.merge_functions()` is `Aliases` (the target default, `-Zmerge-functions`)
and the objective is speed or size (opt-levels 2, 3, s, z; not 0 or 1:
`rustc_codegen_ssa::back::write::ModuleConfig::merge_functions`). With
`unnamed_addr` and aliases enabled, LLVM aliases any merged function, its
address taken or not, exported or not. In the LLVM objects of the genus
study: regex-automata 119 aliases, syn 131, serde-json 24, all at one
address as `external` (`T`) symbols (`key_must_be_a_string` in
`serde_json::ser` and in `serde_json::value::ser`, for example).

So the address-taken question has the same answer as in stock rustc: two
Rust functions may share an address (`std::ptr::fn_addr_eq` documents
it), and a program comparing function pointers already sees merged
functions under stock rustc. Restricting merging to functions whose
address is never taken would have kept 0.95 KB of the 30.7 KB (regex-automata
160 B of 16.8 KB): the duplicates are exported (`T`, regex-automata 12.9 KB)
or reached through vtables and function pointers (3.6 KB).

**What we do.** `lower.rs`, phase (C), before any body goes into the
object: `merge_plan` keys each compiled function by everything that reaches
the object (`merge_key`):

- the bytes;
- the alignment;
- every relocation: offset, kind, target and addend;
- the unwind instructions and frame layout;
- the call-site table (return addresses and exception handlers), from
  which `eh::add_function` builds the FDE and the LSDA.

Equal keys merge. The first function in emission order keeps its body, and
the others become alias symbols on it
(`ObjectModule::define_function_alias`, a new vendored cranelift-object
API: same section, value and size; applied in `lower_to_object` before
`finish`). An alias keeps no FDE and no DWARF subprogram. Its addresses are
the target's, so the unwinder finds the target's FDE, as with LLVM's alias.

As in LLVM's `FunctionComparator`, a relocation to the function itself is
written `SELF`, and a relocation to a function already merged is written as
its target. The plan is a fixpoint: callers of merged functions merge in
the next round (`wrap_a`/`wrap_b` in the test), and so do recursive
functions that differ only in calling themselves (`fib_a`/`fib_b`). Each
round is one linear pass over the CGU's code. The merged set only grows,
and the loop stops at the first round that adds nothing (at most 6
rounds).

Restrictions:

- Only `Local`, `Hidden` and `Export` symbols merge, on both sides. A
  preemptible (weak) or COMDAT body can be dropped at link time, and an
  alias into it would go with it.
- ELF and Mach-O only (COFF untested).
- Not with hot-reload thunks (`PLIRON_HOT`, one thunk per function).
- Only when `State::merge_fns` (rustc's setting) is true:
  `-Zmerge-functions=disabled` turns it off, and so does `-O1`.

**Test.** Stanza `mergefn` (`tests/mergefn/main.rs`). Output is pinned by
stock rustc with the knob off, on, on with 4 CGUs, and on with
`-Zmerge-functions=disabled`. In the 1-CGU object, these pairs must share an
address:

- two trait impls, called directly and through vtables;
- two functions with a landing pad (unwinding through either still runs
  the guard);
- two `#[no_mangle]` exports;
- `fib_a`/`fib_b`;
- two wrappers around two merged leaves.

`call_a`/`call_b` (the same code calling different functions) must not
share an address, and no pair may under `-Zmerge-functions=disabled`. With
the relocation target left out of the key, the stanza fails: `call_b`
returns `call_a`'s values. An aarch64-linux-musl build (ELF, rust-lld)
runs in docker with the same output, and its symbols share addresses the
same way.

**Size** (`__text` bytes):

| input | base | MERGEFN | delta |
|---|---:|---:|---:|
| regex-automata | 656,578 | 635,018 | -21,560 (-3.3%) |
| syn | 699,144 | 679,364 | -19,780 (-2.8%) |
| serde-json | 81,900 | 75,212 | -6,688 (-8.2%) |
| regex-syntax | 248,414 | 245,734 | -2,680 |
| num-bigint | 172,952 | 171,564 | -1,388 |
| aho-corasick | 154,152 | 153,096 | -1,056 |
| miniz-oxide | 44,844 | 44,764 | -80 |
| gimli | 50,312 | 50,312 | 0 |
| total | | | **-53,252** |

That is more than the genus table's 30.7 KB. Part of the difference is the
entry pad ahead of each dropped body. Most of it is that `icf.py`
undercounts: it compares disassembly text, and objdump labels a body's own
branch targets with the body's name, so two identical serde-json
`serialize_str` instances (502 lines each, identical byte for byte) read
as different there. The fixpoint adds syn -1,440 and serde-json -528 over
the single pass.

**Speed.** Identical code is folded, so only placement can move. Exact
callgrind counts, `harness/placement.py heldout` (2 placement copies):
html-rewriter -61, regex -15, pulldown-cmark -3, rust-json -528
instructions (`memcmp` and the allocator); nop counts are unchanged and
every delta is inside the placement spread.

**Validation.** `harness/gate.py` with `PLIRON_MERGEFN=1`: 162 jobs pass
(both the single-pass version and the fixpoint). `harness/crates.py --tier 2`
with `PLIRON_MERGEFN=1` (the fixpoint): 34 crates, no pliron-only failure.
