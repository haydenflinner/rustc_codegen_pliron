# 2026-12-06: xcgu/monomorph linkage audit, first finding

Starting point: the exact-count rapier2d/linux build linked only with
`--allow-multiple-definition`. That is a correctness finding in itself,
not a measurement detail.

Object-binding inspection of the existing pliron aarch64-linux-musl
archives shows the same trait method defined strongly and globally in
both crates:

```text
librapier2d ... rapier2d...cgu.13.rcgu.o:
  0000000000000000 0000000000000964 T
  _RNvXs_NtNtNtCs8ADrgPTM8bw_7parry2d5query5point14point_triangle...36project_local_point_and_get_location

libparry2d ... parry2d...cgu.00.rcgu.o:
  0000000000000000 0000000000000964 T
  _RNvXs_NtNtNtCs8ADrgPTM8bw_7parry2d5query5point14point_triangle...36project_local_point_and_get_location
```

`T` is a strong global text definition in both objects, not a weak/ODR
or local binding. The byte lengths are identical (0x964), consistent
with an xcgu copy of the same monomorph rather than divergent
specialization. This violates the intended rule in `src/context.rs`:
only a promoted item's home definition may become externally visible;
extra CGU copies should remain internal/local. Whether the bad copy is
produced with the wrong rustc linkage, promoted incorrectly by xcgu, or
dropped to strong during object emission is still open.

Next audit step: build a minimal two-crate reproduction (`trait impl in
dependency`, generic use through downstream crate), then inspect the
objects with `nm`/`readelf` and bisect `PLIRON_XCGU*` off/on. The fix
should be correctness-first: preserve ODR/weak or local binding as
rustc's linkage requires; any dedup size win is secondary.

## Link-only repro, same day

No rebuild was needed. Extracting the two already audited objects with
llvm-ar and linking them directly with rust-lld reproduces the failure:

```text
rust-lld: error: duplicate symbol:
<Triangle as PointQueryWithLocation>::project_local_point_and_get_location
>>> rapier ...cgu.13.rcgu.o
>>> parry  ...cgu.00.rcgu.o
```

So the exposure condition is real whenever both objects are linked, not
an artifact of the whole astdrv build. The objects and linker output are
under `target/linkaudit/` locally (not committed). This is the regression
oracle: a correct fix makes the same direct two-object link succeed
without `--allow-multiple-definition`.

## Binding fix, same day

LLVM's corresponding rapier object explains why stock rustc does not hit
the collision: its downstream copy is still hidden-global, but LLVM has
renamed it with a `.llvm.<number>` suffix. pliron's mono-home election
instead reused the dependency's unsuffixed symbol, so the upstream archive
and downstream archive each carried a strong hidden definition of it.
Hidden controls dynamic visibility only; at static archive-link time it is
still global.

The fix is in `inlined_home` election: concrete dependency `Item`
instances (`!def_id.is_local()` with empty generic args) are not eligible
to be elected as downstream homes. Their rustc CGU-private copies remain
internal/local, while crate-local CGU-private copies and dependency
instantiations the dependency cannot already export keep the existing
mono-home dedup semantics.

Validation:

- rapier2d rebuilt for aarch64-linux-musl with the fixed backend; no
  definition of the Triangle `project_local_point_and_get_location`
  remains in the rapier archive.
- Extracting the fixed rapier `cgu.13` object and linking it directly
  with the original parry `cgu.00` object succeeds in both orders without
  `--allow-multiple-definition` (the original pair failed both ways).
- New `xcgulink` test stanza: a small dependency crate elects a canonical
  hidden-external `bigcopy`, while a downstream crate exercises rustc's
  CGU-private copies. The stanza checks no downstream object defines the
  dependency symbol as global and then performs the direct relocatable
  object link. With a pre-fix backend the stanza fails with
  `xcgulink: downstream copy promoted to the dependency's global symbol`;
  with the fixed backend it passes.
