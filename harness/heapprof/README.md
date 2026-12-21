# heapprof: where a rustc process's memory is (macOS)

rustc's bundled jemalloc is built without stats (`config.stats` is false),
so `mallctl("stats.*")` reads 0 and Instruments sees no allocations. These
tools interpose the malloc family with `DYLD_INSERT_LIBRARIES` instead.
They work for both backends, so the stock-vs-pliron difference of one
crate can be taken apart. The first use:
`docs/history/2026-12-21-compile-mem-attrib.md`.

```sh
mkdir -p target/heapprof
clang -O2 -dynamiclib -o target/heapprof/libhprof.dylib harness/heapprof/hprof.c
clang -O2 -dynamiclib -o target/heapprof/liblive.dylib  harness/heapprof/live.c
H=$PWD/target/heapprof
```

- `memprobe.py CRATES "V1;V2;.." [--runs N] [--json OUT]`: peak RSS
  (`wait4`) of `harness/ctime.py` inputs, run exactly as `ctime.py`
  runs them (its per-input env included).
  - Variants:
    - `L`: stock rustc.
    - `P`: the release dylib (`DYLIB=` overrides it).
    - `Lmeta`/`Pmeta`: `--emit=metadata`, the frontend floor.
    - `NAME:K=V+K2=V2`: adds env vars. The separator is `+`, because
      jemalloc's conf has commas.
  - Example: `python3 harness/heapprof/memprobe.py kernels,gimli
    "L;P;P1:PLIRON_CGU_INFLIGHT=1+PLIRON_CGU_ACAP=1"`.
  - Each run also records user+sys CPU and minor faults (the summary
    prints `rss/wall/cpu/flt` medians). This is the CPU-cost check for an
    allocator knob, such as `PLIRON_JEDECAY`
    (`docs/history/2026-12-21-compile-mem-fix.md`).
- `sameout.py CRATES "ENV1;ENV2;.."`: compiles each input once per env
  and hashes the outputs. It prints `SAME` or `DIFF` per crate and exits
  nonzero on a `DIFF`. Run it on a scheduling or allocator knob before
  it lands: output must not depend on admission order. For example,
  `";PLIRON_CGU_IOPS=60000;PLIRON_CGU_INFLIGHT=1+PLIRON_CGU_ACAP=1"`.
- **Allocator decomposition**: set `_RJEM_MALLOC_CONF` in a variant.
  - `dirty_decay_ms:0,muzzy_decay_ms:0` turns off retention.
  - `narenas:1` gives one arena (default here: 56).
  - `tcache:false` turns off the thread caches.
  - The gap that survives all three is working set.
- `liblive.dylib` (`JESAMPLE_OUT=<prefix>`) gives an exact live
  `malloc_size` total, footprint and RSS every 5 ms. The last line of
  `<prefix>.<pid>` reads `MAX live= footprint= rss= live_at_fp= nalloc=`.
  - "live" counts reserved but untouched capacity in full:
    `Context::reserve_ir` makes it exceed the footprint.
- `libhprof.dylib` (`HPROF_OUT=<prefix>`) is a sampled heap profiler.
  - It takes about one backtrace per 64 KiB allocated; large blocks are
    weighed by resident pages (`mincore`).
  - It writes the per-stack snapshot with the most resident heap to
    `<prefix>.<pid>.prof`, and `ms sampled_MiB footprint_MiB` lines to
    `.ts`.
  - Then run `python3 harness/heapprof/hpsym.py <prefix>.<pid>.prof
    [--top N] [--outer]`. It symbolizes with `atos`, demangles with
    `dm/` (built into `target/heapprof` on first use) and attributes
    bytes to a subsystem.
    - Default: the innermost non-allocator frame (`glue`, `ir-opt`,
      `clif-opt`, `cranelift`, `regalloc2`, `rustc`, `LLVM`, ...).
    - `--outer`: the outermost backend frame, i.e. which phase holds the
      bytes.
  - Example: `python3 harness/heapprof/memprobe.py regex-syntax
    "P:DYLD_INSERT_LIBRARIES=$H/libhprof.dylib+HPROF_OUT=$H/rs"`.
- `vmmap -wide <pid>` taken from inside the process at exit gives the
  region table.
  - jemalloc's mappings show as "CoreMedia Capture Data" (their VM tag).
  - Text pages show per image (`librustc_codegen_pliron` vs `libLLVM`).

The profiler costs about 20 MiB of footprint of its own and slows the
compile about 2x. Compare runs that were all taken under the profiler,
never one with it against one without.
