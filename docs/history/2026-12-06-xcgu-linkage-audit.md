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
