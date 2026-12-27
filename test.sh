#!/usr/bin/env bash
# Usage: ./test.sh [--sysroot] [--mold] [--only a,b,c]
# Builds the backend, then compiles and runs tests/{nostd,std,asm} with it.
# --sysroot additionally rebuilds core/alloc/std with the backend (-Zbuild-std).
# --mold additionally cross-links the std test to *-linux-musl with a pure-Rust
# linker — wild (PATH, cargo install wild-linker) or mold (PATH or a sibling
# `mold` checkout) — and runs it via docker/qemu.
# Links with the pure-Rust `wild` linker when it is on PATH (cargo install wild-linker).
# --only runs only the comma-listed test names:
#   nostd std unwind asm unroll licm loadpre pairfuse zext128 shani atomic128 edgespec cparm celim
#   punroll icmpfold coldargs coldcopy fastcc scopedna neonpair pmull rshrn pmulhrsw bcheck unswitch slotmerge bittab polsw tailrec
#   sroa spills slotpromlt byvalhome inlinecm inlinelean closurehint inlinev8cap maskelimloop wasmv128 retattr facts loopalign commute xpack loopvec proc_macro lto wasm pgo
#   o0std mcrdwrap sretnosync shrinkwrap sibcall mergefn fnalign x18 halfclob vecfma regionsplit evictspan bigtmp fragcopyout bbnn booltrunc
#   partinline solecopy srcfwd rustfacts nopcopy pwritecut smallmem repart memstride copyleaf undefmemset partslot
#   partslotgep leantp
#   asmcfi asmextern debuginfo dbgnested dbgextpath nocapfields stackmove xfactsall
#   wasm_smoke — wasm emit smoke, no sysroot build (~1 s)
#   (sysroot/mold still need their flags)
# r[verify model.abi]
# r[verify verify.stanza.layout]
# r[verify verify.stanza.oracle]
# r[verify verify.oracle.llvm-tools]
set -euo pipefail
cd "$(dirname "$0")"

only=; sysroot=; mold=
for a in "$@"; do
  case "$a" in
    --only=*) only="${a#--only=}" ;;
    --sysroot) sysroot=1 ;;
    --mold) mold=1 ;;
    *) echo "test.sh: unknown flag '$a' (want --sysroot|--mold|--only=a,b,c)" >&2; exit 2 ;;
  esac
done
# r[impl verify.stanza.layout]
want() { [[ -z "$only" ]] || [[ ",$only," == *",$1,"* ]]; }

# TEST_NOBUILD=1: the caller (harness/gate.py) already built the backend.
# PLIRON_PROFILE=<cargo profile> (default debug) tests that profile's dylib,
# e.g. `fast` (docs/dev-loop.md).
PROF=${PLIRON_PROFILE:-debug}
if [[ -z "${TEST_NOBUILD:-}" ]]; then
  if [[ "$PROF" == debug ]]; then cargo build; else cargo build --profile "$PROF"; fi
fi
export RUSTC_ICE=${RUSTC_ICE:-$PWD/target/ices}
case "$(uname -s)" in
  Darwin)              lib=librustc_codegen_pliron.dylib; exe= ;;
  MINGW*|MSYS*|CYGWIN*) lib=rustc_codegen_pliron.dll;     exe=.exe ;;
  *)                   lib=librustc_codegen_pliron.so;    exe= ;;
esac
BE="-Zcodegen-backend=$PWD/target/$PROF/$lib"
# The stanza scripts under tests/ take the dylib from these.
[[ "$PROF" == debug ]] || export BACKEND="$PWD/target/$PROF/$lib" PLIRON_BACKEND="$PWD/target/$PROF/$lib"
# Extra rustc flags for every stanza (experiments, e.g. -Zmir-move-elimination).
BE="$BE ${PLIRON_TEST_RUSTFLAGS:-}"
if [[ "$(uname -s)" == Linux ]] && command -v wild >/dev/null; then
  # gcc 11 has no --ld-path, so point its -B search dir at an `ld` that is wild.
  # ELF-only: wild must never be picked up for a native Mach-O link on macOS.
  mkdir -p target/wild-ld && ln -sf "$(command -v wild)" target/wild-ld/ld
  BE="$BE -Clinker-features=-lld -Clink-self-contained=-linker -Zunstable-options -Clink-arg=-B$PWD/target/wild-ld"
fi
# TEST_OUT: a separate output dir, so a variant run (gate.py's poison:*
# jobs) can run a stanza concurrently with its plain run.
out=${TEST_OUT:-target/tests}; mkdir -p $out
llvmbin="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/host: //p')/bin"
# r[impl verify.oracle.llvm-tools]
llvmod="$llvmbin/llvm-objdump$exe"
# llvm-ar/nm/objcopy behave identically on every platform; the system
# tools (BSD ar/nm on macOS, none on Windows) don't.
llvmar="$llvmbin/llvm-ar$exe"; llvmnm="$llvmbin/llvm-nm$exe"; llvmoc="$llvmbin/llvm-objcopy$exe"
# Windows python is `python` or the `py` launcher; `python3` can be the
# Store-alias stub that only prints "Python was not found". Verify by
# running it, not by resolving the name.
py=
for c in python3 python py; do
  if command -v $c >/dev/null 2>&1 && $c -c pass >/dev/null 2>&1; then py=$c; break; fi
done
so=${lib##*.}
# On Windows the unwind machinery only interoperates when std is also built by
# us: against the stock LLVM std, panics are real SEH throws our emulated-EH
# invoke path can't intercept. The unwind test still runs under --sysroot —
# and on Windows under PLIRON_SEH=1, where the real-SEH personality handles
# stock throws.
seh=; [[ -n "$exe" && "${PLIRON_SEH:-0}" != "0" ]] && seh=1
stockcfg=; [[ -n "$exe" && -z "$seh" ]] && stockcfg="--cfg pliron_stock_seh"

t_nostd() {
  # nostd links libc directly on unix; on Windows msvcrt ships with the toolchain.
  local lc=-lc; [[ -n "$exe" ]] && lc=
  # ELF hosts link the prebuilt core's unwind personality reference even with
  # -Cpanic=abort. When stock rustc cannot link this direct-rustc nostd shape
  # (x86_64-unknown-linux-gnu is one), there is no meaningful backend leg.
  if ! rustc --edition 2024 -Cpanic=abort ${lc:+-Clink-arg=$lc} tests/nostd/main.rs -o $out/nostd-stock$exe 2> $out/nostd-stock.err; then
    echo "nostd: skipped (stock rustc cannot link this host's prebuilt core)"
    return 0
  fi
  rustc $BE --edition 2024 -Cpanic=abort ${lc:+-Clink-arg=$lc} tests/nostd/main.rs -o $out/nostd$exe && $out/nostd$exe
}

# r[verify front.entry]
# r[verify native.obj.writer]
# r[verify native.link.rustc]
# r[verify native.link.wild]
t_std() { rustc $BE $stockcfg --edition 2024 tests/std/main.rs -o $out/std$exe && $out/std$exe; }
# r[verify model.unwind]
# r[verify front.eh.invoke]
# r[verify front.eh.catch-unwind]
# r[verify clif.lower.invoke]
# r[verify native.eh.frames]
# r[verify native.eh.try-call]
# r[verify native.eh.lsda]
# r[verify native.eh.personality]
t_unwind() { rustc $BE $stockcfg --edition 2024 tests/unwind/main.rs -o $out/unwind$exe && $out/unwind$exe; }
# r[verify front.intrinsic.llvm]
# r[verify front.asm.wrapper]
# r[verify native.asm.inproc]
# r[verify native.asm.wrapper]
t_asm() {
  rustc $BE --edition 2024 tests/asm/main.rs -o $out/asm$exe && $out/asm$exe || return 1
  # Regression for tokio-1.54.1 SIGILL: push_stub must align stubs (.p2align 2)
  # even when preceded by odd-length inline bytes in __TEXT,__text.
  rustc $BE -O --edition 2021 tests/asm/stub_align.rs -o $out/stub_align$exe && $out/stub_align$exe || return 1
  # Regression for rapier SIGILL: push_stub must implement llvm.x86.sse.{st,ld}mxcsr
  # instead of falling through to `ud2` (no-op outside x86/x86_64).
  rustc $BE -O --edition 2021 tests/asm/x86_mxcsr.rs -o $out/x86_mxcsr$exe && $out/x86_mxcsr$exe
}

# r[verify clif.vendor.x64-shani]
t_shani() {
  # The checksum alone cannot distinguish hardware SHA-NI from the scalar
  # expansion (they are semantically identical), so inspect the object for
  # all three hardware encodings as well as running the stdarch vectors.
  rustc $BE --edition 2021 -O -C codegen-units=1 --emit obj tests/shani/main.rs -o $out/shani.o || return 1
  case "$(rustc -vV | sed -n 's/host: //p')" in
    x86_64-*)
      "$llvmod" -d --no-show-raw-insn $out/shani.o > $out/shani.dis 2>/dev/null || return 1
      grep -q 'sha256rnds2' $out/shani.dis && grep -q 'sha256msg1' $out/shani.dis && grep -q 'sha256msg2' $out/shani.dis || {
        echo "shani: hardware sha256 instructions missing" >&2; return 1;
      }
      ;;
  esac
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/shani/main.rs -o $out/shani$exe && $out/shani$exe
}

t_unroll() {
  # -O passes (full unroll of constant-trip loops): output must match stock LLVM rustc's
  rustc $BE --edition 2021 -O tests/unroll/main.rs -o $out/unroll$exe && $out/unroll$exe | diff --strip-trailing-cr - tests/unroll/expected.out
}

t_licm() {
  # LICM must not speculate enum-payload derefs past the discriminant guard.
  rustc $BE --edition 2021 -O tests/licm/main.rs -o $out/licm$exe && $out/licm$exe || return 1
  # `scan`'s `Option<&Pre>` is dereferenceable_or_null: its loads must not
  # be `can_move` (frozen) — that let them run above the null check.
  if PLIRON_CLIF=4scan rustc $BE --edition 2021 -O tests/licm/main.rs -o $out/licm2$exe 2>&1 >/dev/null \
      | awk '/4scan final/,0' | grep -q "can_move"; then
    echo "nullable Option<&T> param treated as dereferenceable (can_move load)"; return 1
  fi
}

t_loadpre() {
  # loadpre's edge insertion must feed the post-store/post-call value across
  # join edges — a compensating load on a missing arm reads end-of-pred
  # memory, so an aliasing store or writing call there must not go stale.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/loadpre/main.rs -o $out/loadpre$exe && $out/loadpre$exe
}

# r[verify clif.vendor.isel]
t_pairfuse() {
  # Post-alloc pair fusion must not pair a load with a load that uses its
  # result as an address (pointer-chase + closure-env dependent loads).
  rustc $BE --edition 2021 -O tests/pairfuse/main.rs -o $out/pairfuse$exe && $out/pairfuse$exe
}

t_zext128() {
  # The i128 add/sub rules fused with a uextend operand must zero-extend
  # the narrow value — a raw W register can carry shl/eor/mul garbage in
  # bits 16..32 (rustlantis seed 24 miscompiled -65535 as -5439487).
  rustc $BE --edition 2021 -O tests/zext128/main.rs -o $out/zext128$exe && $out/zext128$exe
}

t_atomic128() {
  # i128 atomics must lower natively (aarch64 ldaxp/stlxp loops or LSE
  # casp; x64 cmpxchg16b), preserve both limbs, and stay correct under
  # contended fetch_add. AtomicU128 is still a nightly feature and std only
  # exposes it on targets whose baseline has 128-bit atomics (not x86_64
  # Linux). Probe stock rustc rather than keying the skip to one target name.
  if ! rustc --edition 2021 -O tests/atomic128/main.rs -o $out/atomic128-stock$exe 2> $out/atomic128-stock.err; then
    echo "atomic128: skipped (stock std has no 128-bit atomics on this host)"
    return 0
  fi
  rustc $BE --edition 2021 -O tests/atomic128/main.rs -o $out/atomic128$exe && \
    $out/atomic128$exe | diff --strip-trailing-cr - <(echo atomic128 ok) || return 1
  # LSE-capable aarch64 hosts otherwise exercise only the casp fast path for
  # CAS. Force it off too so the fixed-register ldaxp/stlxp baseline loop is
  # covered end-to-end (x64 already has its own cmpxchg16b implementation).
  if [[ "$(rustc -vV | sed -n 's/host: //p')" == aarch64-* ]]; then
    rustc $BE --edition 2021 -O -Ctarget-feature=-lse tests/atomic128/main.rs -o $out/atomic128-nolse$exe && \
      $out/atomic128-nolse$exe | diff --strip-trailing-cr - <(echo atomic128 ok)
  fi
}

t_edgespec() {
  # edgespec must not thread an edge past a dispatch block whose params it
  # leaves stale — SplitWhitespace::next's cursor rebind was skipped and the
  # iterator spun forever. It must also see through enum tag+payload merges:
  # parse() exit blocks re-pack a Result whose tag is per-edge constant, so
  # the join's tag test and the packed word itself must both fold away.
  PLIRON_STEPCACHE=0 PLIRON_STATS=1 rustc $BE --edition 2021 -O tests/edgespec/main.rs -o $out/edgespec$exe 2> $out/edgespec.stats && $out/edgespec$exe
  grep -Eq 'edgespec [1-9]' $out/edgespec.stats || { echo "edgespec did not fire" >&2; exit 1; }
}

t_cparm() {
  # cparm must materialize carried-chain constants in each carried param's
  # home block — one const in the join block leaves non-dominating uses on
  # sibling arms (Vec::into_boxed_slice / try_call edges hit the verifier).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/cparm/main.rs -o $out/cparm$exe && $out/cparm$exe
}

t_celim() {
  # celim's unpeeled retry must range the retry's own operands — a stale
  # peeled base turned `depth != 0` into `depth-1 != 0` and broke
  # BTreeMap's drop walk (build-script SIGSEGV compiling blake3).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/celim/main.rs -o $out/celim$exe && $out/celim$exe
}

t_punroll() {
  # punroll's peeled side-exit clones must not reach ambient uses of body
  # values through un-cloned shared continuations (sequential loops with
  # converging exits — Lint::parse_rust_version hit the verifier/EntryLivein).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/punroll/main.rs -o $out/punroll$exe && $out/punroll$exe
}

t_icmpfold() {
  # icmp_eqfold's eq/ne add-shift is i64-only: shifting the i8 whitespace
  # switch in strwork miscompiled through an untraced downstream path.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/icmpfold/main.rs -o $out/icmpfold$exe && $out/icmpfold$exe
}

t_rangefold() {
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/rangefold/main.rs -o $out/rangefold$exe && $out/rangefold$exe
}

t_coldargs() {
  # coldargs' i128 arg rebind must build the zero via iconcat — iconst has
  # no i128 form (verifier unreachable; jiff overflow_add_duration hit it).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/coldargs/main.rs -o $out/coldargs$exe && $out/coldargs$exe
}

t_coldcopy() {
  # PLIRON_COLDCOPY=1: coldargs' rebinds lower to register copies (aarch64
  # `iadd x, (umulhi 0, 1)` -> mov). Cold calls with every int width,
  # boundary constants, zeros, pointers and stack args: output matches
  # stock rustc's.
  rustc --edition 2021 -O tests/coldcopy/main.rs -o $out/coldcopy-stock$exe || return 1
  PLIRON_COLDCOPY=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/coldcopy/main.rs -o $out/coldcopy$exe || return 1
  [[ -n "$exe" ]] && return 0
  diff <($out/coldcopy-stock$exe) <($out/coldcopy$exe)
}

t_fastcc() {
  # PLIRON_FASTCC (aarch64): a direct call to a function compiled in the same
  # object clobbers only what that function's code writes. Callers keep
  # sixteen values live across calls to a leaf, a chain, recursion, fn
  # pointers and `dyn`, std, multi-register and stack returns, and a callee
  # whose cold path panics (caught above the narrowed call); the output
  # matches stock rustc's with one and with several codegen units, and with
  # the noreturn-path rule off. On aarch64 the caller of the leaf must come
  # out shorter than with PLIRON_FASTCC=0, and no function may write a
  # register outside its recorded set (harness/fastcc_check.py).
  rustc --edition 2021 -O tests/fastcc/main.rs -o $out/fastcc-stock$exe || return 1
  local v i=0
  for v in "PLIRON_FASTCC=1 CGU=1" "PLIRON_FASTCC=1 CGU=4" "PLIRON_FASTCC=1 PLIRON_FASTCC_NORET=0 CGU=1" "PLIRON_FASTCC=1 PLIRON_FASTCC_HIDDEN=0 CGU=4"; do
    i=$((i + 1))
    env ${v% CGU=*} rustc $BE --edition 2021 -O -C codegen-units=${v##*CGU=} tests/fastcc/main.rs -o $out/fastcc$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/fastcc-stock$exe) <($out/fastcc$i$exe) || { echo "fastcc: output differs ($v)" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_FASTCC=0 rustc $BE --edition 2021 -O -C codegen-units=1 --emit=obj tests/fastcc/main.rs -o $out/fastcc-off.o || return 1
  PLIRON_FASTCC=1 PLIRON_FASTCC_NORET=0 PLIRON_TRACE=pliron::fastcc=debug rustc $BE --edition 2021 -O -C codegen-units=1 \
    --emit=obj tests/fastcc/main.rs -o $out/fastcc-on.o 2> $out/fastcc-on.log || return 1
  local n0 n1
  n0=$("$llvmod" -d --no-show-raw-insn $out/fastcc-off.o | awk '/across_leaf>:$/{f=1;next} /^$/{f=0} f' | wc -l)
  n1=$("$llvmod" -d --no-show-raw-insn $out/fastcc-on.o | awk '/across_leaf>:$/{f=1;next} /^$/{f=0} f' | wc -l)
  (( n0 > 0 && n1 < n0 )) || { echo "fastcc: across_leaf $n0 -> $n1 instructions, nothing narrowed" >&2; return 1; }
  harness/fastcc_check.py $out/fastcc-on.log $out/fastcc-on.o
}

t_neonpair() {
  # NEON pairwise ops (`vpmaxq_u8` ...) and lane narrowing (`vshrn_n_u16`,
  # `vmovn_*`) are lowered inline on aarch64 (PLIRON_NEON_PAIRWISE,
  # PLIRON_VTRUNC_UZP): the program checks every op against a scalar model
  # and its output matches stock rustc's, with the lowerings on and off; with
  # them on no call to a `__pliron_llvm_aarch64_neon_*` stub is left.
  # `PLIRON_RA_CHECK=1` pins the 2026-11-18 spillhoist fix: with SRCVREG,
  # spillhoist must not delete block-parameter edge stores labelled with
  # the branch argument (smoke `neonpair` `main` failed the checker).
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc --edition 2021 -O tests/neonpair/main.rs -o $out/neonpair-stock$exe || return 1
  PLIRON_VTRUNC_UZP=1 PLIRON_RA_CHECK=1 rustc $BE --edition 2021 -O tests/neonpair/main.rs -o $out/neonpair$exe || return 1
  PLIRON_NEON_PAIRWISE=0 PLIRON_VTRUNC_UZP=0 rustc $BE --edition 2021 -O tests/neonpair/main.rs -o $out/neonpair-off$exe || return 1
  diff <($out/neonpair-stock$exe) <($out/neonpair$exe) || { echo "neonpair: output differs" >&2; return 1; }
  diff <($out/neonpair-stock$exe) <($out/neonpair-off$exe) || { echo "neonpair: output differs (lowerings off)" >&2; return 1; }
  if $out/neonpair$exe | grep -qv "mismatches 0 "; then echo "neonpair: differs from the scalar model" >&2; return 1; fi
  local n
  n=$("$llvmod" -d --no-show-raw-insn $out/neonpair$exe | grep -c 'bl.*__pliron_llvm_aarch64_neon' || true)
  (( n == 0 )) || { echo "neonpair: $n stub calls left" >&2; return 1; }
}

t_pmull() {
  # `vmull_p64` and `vmull_p8` (`llvm.aarch64.neon.pmull64`,
  # `pmull.v8i16`) against a scalar carry-less multiply, and the output
  # equals stock rustc's. Their stubs were `brk #1` until 2026-12-22:
  # crc32fast 1.5.6's PMULL path trapped (image's PNG encoder).
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc --edition 2021 -O tests/pmull/main.rs -o $out/pmull-stock$exe || return 1
  rustc $BE --edition 2021 -O tests/pmull/main.rs -o $out/pmull$exe || return 1
  diff <($out/pmull-stock$exe) <($out/pmull$exe) || { echo "pmull: output differs" >&2; return 1; }
  if $out/pmull$exe | grep -qv "mismatches 0 \|no pmull"; then echo "pmull: differs from the scalar model" >&2; return 1; fi
}

t_rshrn() {
  # `vrshrn_n_*` (`llvm.aarch64.neon.rshrn.*`) against a scalar rounding
  # shift-narrow, and the output equals stock rustc's. Its stub was
  # `brk #1` until 2026-12-22: zune-jpeg's NEON IDCT trapped (image).
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc --edition 2021 -O tests/rshrn/main.rs -o $out/rshrn-stock$exe || return 1
  rustc $BE --edition 2021 -O tests/rshrn/main.rs -o $out/rshrn$exe || return 1
  diff <($out/rshrn-stock$exe) <($out/rshrn$exe) || { echo "rshrn: output differs" >&2; return 1; }
  $out/rshrn$exe | grep -q "mismatches 0$" || { echo "rshrn: differs from the scalar model" >&2; return 1; }
}

t_pmulhrsw() {
  # `_mm_mulhrs_epi16` / `_mm256_mulhrs_epi16` against a scalar model, and
  # the output equals stock rustc's. Both were `ud2` stubs until 2026-12-23:
  # zune-jpeg's AVX2 IDCT died with SIGILL (image on x86-64).
  case "$(rustc -vV | sed -n 's/host: //p')" in x86_64-*) ;; *) return 0 ;; esac
  rustc --edition 2021 -O tests/pmulhrsw/main.rs -o $out/pmulhrsw-stock$exe || return 1
  rustc $BE --edition 2021 -O tests/pmulhrsw/main.rs -o $out/pmulhrsw$exe || return 1
  diff <($out/pmulhrsw-stock$exe) <($out/pmulhrsw$exe) || { echo "pmulhrsw: output differs" >&2; return 1; }
  $out/pmulhrsw$exe | grep -q "mismatches 0$" || { echo "pmulhrsw: differs from the scalar model" >&2; return 1; }
}

t_trapwarn() {
  # An intrinsic with no lowering compiles to a trapping stub with a
  # compile-time warning naming it (once), and fails the compile under
  # PLIRON_INTRINSIC_FATAL=1. Until 2026-12-22 nothing was said: users met
  # the `brk #1` as a SIGTRAP.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  local log=$out/trapwarn.log
  rustc $BE --edition 2021 -O tests/trapwarn/main.rs -o $out/trapwarn$exe 2> $log || { cat $log >&2; return 1; }
  [[ $(grep -c 'no lowering for the intrinsic `llvm.aarch64.neon.uhsub.v16i8`' $log) == 1 ]] || { echo "trapwarn: no (or repeated) warning" >&2; cat $log >&2; return 1; }
  [[ "$($out/trapwarn$exe)" == ok ]] || return 1
  if PLIRON_INTRINSIC_FATAL=1 rustc $BE --edition 2021 -O tests/trapwarn/main.rs -o $out/trapwarn2$exe 2> $log; then
    echo "trapwarn: PLIRON_INTRINSIC_FATAL=1 did not fail the compile" >&2; return 1
  fi
}

t_a64crypto() {
  # The aarch64 crypto intrinsics (AES, SHA-1, SHA-256, SHA-512, PMULL,
  # SHA3's eor3/bcax/rax1/xar) against an ARM-pseudocode model and a SHA-256 compression loop; output
  # equals stock rustc's with PLIRON_A64_CRYPTO off (`.word` stub calls) and
  # on (one `a64_*` CLIF op each), at -O and -O0. On, no stub is left.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc --edition 2021 -O tests/a64crypto/main.rs -o $out/a64crypto-stock$exe || return 1
  local k o
  for k in 0 1; do
    for o in "-O" "-Copt-level=0"; do
      PLIRON_A64_CRYPTO=$k rustc $BE --edition 2021 $o tests/a64crypto/main.rs -o $out/a64crypto$k$exe 2> $out/a64crypto.log || { cat $out/a64crypto.log >&2; return 1; }
      # Off, the SHA3 ops are still `brk #1`: leave them out of that run.
      local nosha3=; [[ $k == 0 ]] && nosha3=1
      diff <(env ${nosha3:+A64CRYPTO_NO_SHA3=1} $out/a64crypto-stock$exe) <(env ${nosha3:+A64CRYPTO_NO_SHA3=1} $out/a64crypto$k$exe) || { echo "a64crypto: PLIRON_A64_CRYPTO=$k $o differs from stock" >&2; return 1; }
      if env ${nosha3:+A64CRYPTO_NO_SHA3=1} $out/a64crypto$k$exe | grep -q "^mismatches [1-9]"; then echo "a64crypto: differs from the model" >&2; return 1; fi
      if [[ $k == 1 ]] && nm $out/a64crypto$k$exe | grep -q pliron_llvm_aarch64_crypto; then
        echo "a64crypto: PLIRON_A64_CRYPTO=1 $o left a stub call" >&2; return 1
      fi
    done
  done
}

t_a64tbl() {
  # vqtbl{1..4}[q]_u8, vqtbx{1..4}[q]_u8, vtbl2_u8 and vtbx1_u8 against a
  # scalar model; output equals stock rustc's at -O and -O0, with no stub
  # left (the 8-byte forms were `brk #1`). PLIRON_A64_TBL=1 lowers them to
  # CLIF `swizzle`; vtbx1_u8 also needs aarch64's 64-bit `bitselect`.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc --edition 2021 -O tests/a64tbl/main.rs -o $out/a64tbl-stock$exe || return 1
  local o
  for o in "-O" "-Copt-level=0"; do
    PLIRON_A64_TBL=1 rustc $BE --edition 2021 $o tests/a64tbl/main.rs -o $out/a64tbl$exe || return 1
    diff <($out/a64tbl-stock$exe) <($out/a64tbl$exe) || { echo "a64tbl: $o differs from stock" >&2; return 1; }
    if $out/a64tbl$exe | grep -q "^mismatches [1-9]"; then echo "a64tbl: differs from the model" >&2; return 1; fi
    if nm $out/a64tbl$exe | grep -q pliron_llvm_aarch64_neon_tb; then echo "a64tbl: $o left a stub call" >&2; return 1; fi
  done
}

t_pngfilt() {
  # png's `filter_internal` loops: zipped `chunks_exact(32)` with a fixed
  # inner loop. PLIRON_SELKNOWN_IMPL=1 folds the chunk length out of zip's
  # if-converted `Option` selects (and the bounds checks it decided);
  # PLIRON_VEC_SHORTUNROLL=1 + PLIRON_VEC_XARGS=1 vectorize the 32-trip
  # loop (an exit-skip into the outer loop's header); all three default on
  # since 2026-12-22. Output equals stock
  # rustc's and the model's under each knob set, and on aarch64 `up` and
  # `sub` are vector code with all three (scalar without them). png 0.18's
  # real `avg`, `paeth` and `sum_buffer` too: PLIRON_VEC_MASKCMP takes
  # Paeth's `(a < c) == (c < b)` mask compare, PLIRON_IFCONV_TRI +
  # PLIRON_VEC_IABS + PLIRON_VEC_TRIPLIN `sum_buffer`'s `unsigned_abs`
  # widening sum (default on since 2026-12-23; the knob sets below turn
  # them off); on aarch64 both are vector code with them.
  rustc --edition 2021 -O tests/pngfilt/main.rs -o $out/pngfilt-stock$exe || return 1
  local o e k
  for e in "PLIRON_SELKNOWN_IMPL=1" "PLIRON_SELKNOWN_IMPL=1 PLIRON_VEC_SHORTUNROLL=1 PLIRON_VEC_XARGS=1" \
           "PLIRON_VEC_SHORTUNROLL=1 PLIRON_VEC_XARGS=1" "PLIRON_VEC_MASKCMP=0" \
           "PLIRON_IFCONV_TRI=0" "PLIRON_VEC_IABS=0 PLIRON_VEC_TRIPLIN=0" \
           "PLIRON_VEC_MASKCMP=0 PLIRON_IFCONV_TRI=0 PLIRON_VEC_IABS=0 PLIRON_VEC_TRIPLIN=0"; do
    for o in "-O" "-Copt-level=0"; do
      env $e rustc $BE --edition 2021 $o tests/pngfilt/main.rs -o $out/pngfilt$exe || return 1
      diff <($out/pngfilt-stock$exe) <($out/pngfilt$exe) || { echo "pngfilt: [$e] $o differs from stock" >&2; return 1; }
      if $out/pngfilt$exe | grep -q "^mismatches [1-9]"; then echo "pngfilt: [$e] differs from the model" >&2; return 1; fi
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_SELKNOWN_IMPL=1 PLIRON_VEC_SHORTUNROLL=1 PLIRON_VEC_XARGS=1 \
    rustc $BE --edition 2021 -O --emit=obj tests/pngfilt/main.rs -o $out/pngfilt.o || return 1
  for k in 2up 3sub; do
    objdump -d --no-show-raw-insn $out/pngfilt.o | awk -v k="4main$k>:" '$2 ~ k {f=1; next} /^[0-9a-f]+ </{f=0} f' \
      | grep 'sub\.16b' >/dev/null || { echo "pngfilt: ${k#?} is not vector code" >&2; return 1; }
  done
  PLIRON_VEC_MASKCMP=1 PLIRON_IFCONV_TRI=1 PLIRON_VEC_IABS=1 PLIRON_VEC_TRIPLIN=1 \
    rustc $BE --edition 2021 -O --emit=obj tests/pngfilt/main.rs -o $out/pngfilt2.o || return 1
  local fk
  for fk in "5paeth:cm[a-z]*\.16b" "10sum_buffer:abs\.16b"; do
    objdump -d --no-show-raw-insn $out/pngfilt2.o | awk -v k="4main${fk%%:*}>:" '$2 ~ k {f=1; next} /^[0-9a-f]+ </{f=0} f' \
      | grep "${fk#*:}" >/dev/null || { echo "pngfilt: ${fk%%:*} is not vector code" >&2; return 1; }
  done
}

t_frinta() {
  # PLIRON_A64_FRINTA (default on since 2026-12-23, aarch64): `f32::round` and
  # `f64::round` (ties away from zero) are one `frinta` (CLIF `a64_frinta`)
  # instead of a libm call. Output equals stock rustc's and a `trunc`-built
  # model over a sweep of f32 bit patterns, f64 edge cases and a
  # round-and-clamp byte loop; on aarch64 the object has `frinta` and no
  # `round`/`roundf` call with the knob. Elsewhere the knob changes nothing.
  rustc --edition 2021 -O tests/frinta/main.rs -o $out/frinta-stock$exe || return 1
  local o e
  for e in "PLIRON_A64_FRINTA=0" "PLIRON_A64_FRINTA=1"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/frinta/main.rs -o $out/frinta$exe || return 1
      diff <($out/frinta-stock$exe) <($out/frinta$exe) || { echo "frinta: [$e] $o differs from stock" >&2; return 1; }
      if $out/frinta$exe | grep -q "^mismatches [1-9]"; then echo "frinta: [$e] differs from the model" >&2; return 1; fi
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_A64_FRINTA=1 rustc $BE --edition 2021 -O --emit=obj tests/frinta/main.rs -o $out/frinta.o || return 1
  objdump -d --no-show-raw-insn $out/frinta.o | grep -E "[[:space:]]frinta[[:space:]]" >/dev/null || { echo "frinta: no frinta" >&2; return 1; }
  if objdump -dr --no-show-raw-insn $out/frinta.o | grep -E "_?roundf?$" >/dev/null; then echo "frinta: still calls round" >&2; return 1; fi
}

t_a64atomfree() {
  # PLIRON_A64_ATOMFREE (aarch64, vendored): the LL/SC atomic loops (no
  # LSE) take allocated registers instead of the fixed callee-saved
  # x24-x28, so a leaf with one `fetch_sub` saves nothing. Every RMW op and
  # width, compare-exchange, four threads: output equals stock rustc's with
  # the knob off and on, LSE on and off. On aarch64 `drop_ref` (built
  # without LSE) saves no x24-x28 with the knob.
  rustc --edition 2021 -O tests/a64atomfree/main.rs -o $out/a64atomfree-stock$exe || return 1
  local f e fl
  fl=""
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) fl="-Ctarget-feature=-lse" ;; esac
  for e in "PLIRON_A64_ATOMFREE=0" "PLIRON_A64_ATOMFREE=1"; do
    for f in "" $fl; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 -O $f tests/a64atomfree/main.rs -o $out/a64atomfree$exe || return 1
      diff <($out/a64atomfree-stock$exe) <($out/a64atomfree$exe) || { echo "a64atomfree: [$e] $f differs from stock" >&2; return 1; }
    done
  done
  [ -n "$fl" ] || return 0
  PLIRON_A64_ATOMFREE=1 rustc $BE --edition 2021 -O $fl --emit=obj tests/a64atomfree/main.rs -o $out/a64atomfree.o || return 1
  local d
  d=$(objdump -d --no-show-raw-insn $out/a64atomfree.o | awk '/drop_ref.*>:$/{p=1;next} p&&/^$/{p=0} p')
  echo "$d" | grep -E "ldaxr" >/dev/null || { echo "a64atomfree: no LL/SC loop in drop_ref" >&2; return 1; }
  if echo "$d" | grep -E "x2[4-8]" >/dev/null; then echo "a64atomfree: drop_ref still uses x24-x28" >&2; return 1; fi
}

t_a64isb() {
  # PLIRON_A64_ISB (aarch64): `core::hint::spin_loop` is one `isb` (CLIF
  # `a64_isb`) instead of a call to the `__pliron_llvm_aarch64_isb` stub,
  # which made every spinning function a non-leaf. Output equals stock
  # rustc's with the knob off and on; on aarch64 the object has `isb` and
  # `spin_n` makes no call with the knob.
  rustc --edition 2021 -O tests/a64isb/main.rs -o $out/a64isb-stock$exe || return 1
  local o e
  for e in "PLIRON_A64_ISB=0" "PLIRON_A64_ISB=1"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/a64isb/main.rs -o $out/a64isb$exe || return 1
      diff <($out/a64isb-stock$exe) <($out/a64isb$exe) || { echo "a64isb: [$e] $o differs from stock" >&2; return 1; }
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_A64_ISB=1 rustc $BE --edition 2021 -O --emit=obj tests/a64isb/main.rs -o $out/a64isb.o || return 1
  local d
  d=$(objdump -d --no-show-raw-insn $out/a64isb.o | awk '/spin_n.*>:$/{p=1;next} p&&/^$/{p=0} p')
  echo "$d" | grep -E "[[:space:]]isb([[:space:]]|$)" >/dev/null || { echo "a64isb: no isb in spin_n" >&2; return 1; }
  if echo "$d" | grep -E "[[:space:]]bl[[:space:]]" >/dev/null; then echo "a64isb: spin_n still calls" >&2; return 1; fi
}

t_undefmemset() {
  # PLIRON_UNDEFMEMSET: rustc writes an all-uninit repeat
  # (`[MaybeUninit::uninit(); N]`, tokio's `WakeList::new()`) as a memset
  # of `undef`; lowering made it a real fill (512 bytes zeroed on every
  # `add_permits_locked`). With the knob the bytes stay as they were. Output
  # equals stock rustc's at -O and opt-level 0; on aarch64 `List::new` is
  # its length store alone (eight `stp q` without the knob).
  rustc --edition 2021 -O tests/undefmemset/main.rs -o $out/undefmemset-stock$exe || return 1
  local o e
  for e in "PLIRON_UNDEFMEMSET=0" "PLIRON_UNDEFMEMSET=1"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/undefmemset/main.rs -o $out/undefmemset$exe || return 1
      diff <($out/undefmemset-stock$exe) <($out/undefmemset$exe) || { echo "undefmemset: [$e] $o differs from stock" >&2; return 1; }
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_UNDEFMEMSET=1 rustc $BE --edition 2021 -O --emit=obj tests/undefmemset/main.rs -o $out/undefmemset.o || return 1
  local n
  n=$(objdump -d --no-show-raw-insn $out/undefmemset.o | awk '/List3new.*>:/{f=1;next} /^$/{f=0} f' | grep -cE "stp|str[[:space:]]+q|memset" || true)
  [ "$n" = 0 ] || { echo "undefmemset: List::new still fills its buffer ($n stores)" >&2; return 1; }
}

t_cinc() {
  # PLIRON_CINC (aarch64): `x + (a cc b) as usize` is `cmp; cinc` instead of
  # `cmp; cset; add`, also for a loop counter the back edge passes and the
  # exit returns. The rule tested the compare's transitive use state, which
  # a two-use counter sets, so it never fired in a loop (core's
  # `partition_lomuto_branchless_cyclic`). Output equals stock rustc's and a
  # branchy model for every predicate; on aarch64 the counting loops have a
  # `cinc` with the knob (1 before the fix, 20 after).
  rustc --edition 2021 -O tests/cinc/main.rs -o $out/cinc-stock$exe || return 1
  local o e
  for e in "PLIRON_CINC=0" "PLIRON_CINC=1"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/cinc/main.rs -o $out/cinc$exe || return 1
      diff <($out/cinc-stock$exe) <($out/cinc$exe) || { echo "cinc: [$e] $o differs from stock" >&2; return 1; }
      if $out/cinc$exe | grep -q "^mismatches [1-9]"; then echo "cinc: [$e] differs from the model" >&2; return 1; fi
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_CINC=1 rustc $BE --edition 2021 -O --emit=obj tests/cinc/main.rs -o $out/cinc.o || return 1
  local n
  n=$(objdump -d --no-show-raw-insn $out/cinc.o | grep -cE "[[:space:]]cinc[[:space:]]")
  [ "$n" -ge 8 ] || { echo "cinc: only $n cinc" >&2; return 1; }
}

t_sortfnptr() {
  # PLIRON_REPART_FNPTR / PLIRON_LICM_FROZEN_LOOP: core's quicksort calls
  # its lomuto partition through a constant fn pointer; the repartitioner's
  # cut-edge copies did not see the call, so every sort whose partition sat
  # in another CGU called it (LLVM inlines it). Inlined, the pivot key (a
  # `&T` into the slice being permuted) needs the frozen-region proof to
  # leave the loop. Output equals stock rustc's under each knob; with
  # FNPTR no lomuto symbol is left at 16 CGUs, without it some are.
  rustc --edition 2021 -O tests/sortfnptr/main.rs -o $out/sortfnptr-stock$exe || return 1
  local e n
  # Both default on since 2026-12-23; each leg turns one or both off.
  for e in "PLIRON_REPART_FNPTR=0 PLIRON_LICM_FROZEN_LOOP=0" "PLIRON_LICM_FROZEN_LOOP=0" "PLIRON_REPART_FNPTR=0" "X=0"; do
    env $e PLIRON_VERIFY=full rustc $BE --edition 2021 -O -Ccodegen-units=16 tests/sortfnptr/main.rs -o $out/sortfnptr$exe || return 1
    diff <($out/sortfnptr-stock$exe) <($out/sortfnptr$exe) || { echo "sortfnptr: [$e] differs from stock" >&2; return 1; }
    n=$(nm $out/sortfnptr$exe | grep -c partition_lomuto || true)
    case "$e" in
      *FNPTR=0*) [ "$n" -gt 0 ] || { echo "sortfnptr: [$e] no lomuto symbol: the stanza tests nothing" >&2; return 1; } ;;
      *) [ "$n" -eq 0 ] || { echo "sortfnptr: [$e] $n lomuto symbols left" >&2; return 1; } ;;
    esac
  done
}

t_slpacc() {
  # PLIRON_SLP_ACC (default on since 2026-12-23): loop-carried lane accumulators
  # (`t.0 += p[0] * w; .. t.3 += p[3] * w`, image's `horizontal_sample`
  # and `filter_symmetric_row/column`) become one vector accumulator in the
  # loop header, read lane by lane past the loop. `col16` has four groups
  # in one loop: the second takes params the first re-created (outside
  # uses through an alias were left on a detached param before the fix).
  # Output equals stock rustc's and the model's, bit for bit (the lanes
  # add in their own order), under the verifier; on aarch64 the kernels'
  # loops are `fmul.4s`/`fadd.4s` (`.2d` for `cdot`) with the knob.
  rustc --edition 2021 -O tests/slpacc/main.rs -o $out/slpacc-stock$exe || return 1
  local o e k
  # PLIRON_A64_STMERGE / PLIRON_SLP_ACC_INIT: the group's initial vector is
  # a vector load times a splat and the lanes are stored back as one vector
  # (`symrow`: no lane moves left).
  for e in "PLIRON_SLP_ACC=0" "PLIRON_SLP_ACC=1" "PLIRON_A64_STMERGE=0 PLIRON_SLP_ACC_INIT=0" "PLIRON_A64_STMERGE=1 PLIRON_SLP_ACC_INIT=1"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/slpacc/main.rs -o $out/slpacc$exe || return 1
      diff <($out/slpacc-stock$exe) <($out/slpacc$exe) || { echo "slpacc: [$e] $o differs from stock" >&2; return 1; }
      if $out/slpacc$exe | grep -q "^mismatches [1-9]"; then echo "slpacc: [$e] differs from the model" >&2; return 1; fi
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_SLP_ACC=1 rustc $BE --edition 2021 -O --emit=obj tests/slpacc/main.rs -o $out/slpacc.o || return 1
  for k in "7hsample:fadd\.4s" "6symrow:fadd\.4s|fmla\.4s" "5col16:fadd\.4s" "4cdot:fadd\.2d"; do
    objdump -d --no-show-raw-insn $out/slpacc.o | awk -v k="4main${k%%:*}>:" '$2 ~ k {f=1; next} /^[0-9a-f]+ </{f=0} f' \
      | grep -E "${k#*:}" >/dev/null || { echo "slpacc: ${k%%:*} is not vector code" >&2; return 1; }
  done
  PLIRON_A64_STMERGE=1 PLIRON_SLP_ACC_INIT=1 rustc $BE --edition 2021 -O --emit=obj tests/slpacc/main.rs -o $out/slpacc2.o || return 1
  local mv
  mv=$(objdump -d --no-show-raw-insn $out/slpacc2.o | awk '$2 ~ /4main6symrow.*>:/ {f=1; next} /^[0-9a-f]+ </{f=0} f' \
    | grep -cE "mov\.s|mov[[:space:]]+s[0-9]+, v" || true)
  [ "$mv" = 0 ] || { echo "slpacc: symrow still moves $mv lanes" >&2; return 1; }
}

t_pngchunk() {
  # png 0.18's encoder filters (`chunks_exact(32)`, a 32-iteration inner
  # loop per chunk). PLIRON_SELKNOWN_PARAM gives the chunk its constant
  # length through zip's `Option` join and folds its bounds checks ahead of
  # `mintrip`, so loopvec sees a 32-trip loop; PLIRON_VEC_PHIROOT proves the
  # output chunk (an outer loop's pointer into the `&mut [u8]`) disjoint from
  # the inputs; PLIRON_VEC_ONETRIP drops the vector loop that runs once;
  # PLIRON_A64_UHADD makes the Avg filter's floor average `uhadd`. Output
  # equals stock rustc's and the model's (every bpp, every remainder, all
  # 65536 Avg byte pairs) under the verifier with the knobs off and on; on
  # aarch64 `avg`'s chunk loop is `uhadd` code without a runtime overlap test.
  rustc --edition 2021 -O tests/pngchunk/main.rs -o $out/pngchunk-stock$exe || return 1
  local e o
  local on="PLIRON_SELKNOWN_PARAM=1 PLIRON_VEC_PHIROOT=1 PLIRON_VEC_ONETRIP=1 PLIRON_A64_UHADD=1"
  for e in "X=0" "$on"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/pngchunk/main.rs -o $out/pngchunk$exe || return 1
      diff <($out/pngchunk-stock$exe) <($out/pngchunk$exe) || { echo "pngchunk: [$e] $o differs from stock" >&2; return 1; }
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  env $on rustc $BE --edition 2021 -O --emit=obj tests/pngchunk/main.rs -o $out/pngchunk.o || return 1
  local body
  body=$(objdump -d --no-show-raw-insn $out/pngchunk.o | awk '$2 ~ /4main3avg>:/ {f=1; next} /^[0-9a-f]+ </{f=0} f')
  echo "$body" | grep -q uhadd || { echo "pngchunk: avg has no uhadd" >&2; return 1; }
  # The chunk loop comes first; the remainder loop after it may keep its own.
  if echo "$body" | sed '/uhadd/q' | grep -q ccmp; then echo "pngchunk: avg's chunk loop keeps a runtime overlap test" >&2; return 1; fi
}

t_pngzip() {
  # png 0.18's encoder `filter_internal` (tests/pngzip): `chunks_exact(32)`
  # zips of two to five streams. PLIRON_REJOIN_MULTI splits each stream's
  # `Option` join (its re-test reads the end test negated, every `None`
  # goes to the one remainder block), PLIRON_TZCMP makes `len >= 32` on a
  # length that stays a multiple of 32 a zero test, PLIRON_EDGESINK_NOBACK
  # keeps the cursor steps out of a back-edge block and PLIRON_TOPPAGE_LATE
  # folds the out cursor's `p + 32 == 0` after its stores (default on for
  # aarch64). Output equals stock rustc's under the verifier by default,
  # with the knobs on and off; on aarch64 no chunk test compares against 32
  # by default.
  rustc --edition 2021 -O tests/pngzip/main.rs -o $out/pngzip-stock$exe || return 1
  local e o
  local on="PLIRON_REJOIN_MULTI=1 PLIRON_TZCMP=1 PLIRON_EDGESINK_NOBACK=1 PLIRON_TOPPAGE_LATE=1"
  local off="PLIRON_REJOIN_MULTI=0 PLIRON_TZCMP=0 PLIRON_EDGESINK_NOBACK=0 PLIRON_TOPPAGE_LATE=0"
  for e in "X=0" "$on" "$off"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/pngzip/main.rs -o $out/pngzip$exe || return 1
      diff <($out/pngzip-stock$exe) <($out/pngzip$exe) || { echo "pngzip: [$e] $o differs from stock" >&2; return 1; }
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc $BE --edition 2021 -O --emit=obj tests/pngzip/main.rs -o $out/pngzip.o || return 1
  local n
  n=$(objdump -d --no-show-raw-insn $out/pngzip.o | awk '$2 ~ /15filter_internal>:/ {f=1; next} /^[0-9a-f]+ </{f=0} f' \
    | grep -cE "cmp[[:space:]]+x[0-9]+, #0x20$" || true)
  [ "$n" = 0 ] || { echo "pngzip: $n chunk tests still compare against 32" >&2; return 1; }
}

t_pmulllane() {
  # `vmull_p64` of vector lanes (crc32fast's PMULL folds). PLIRON_BITCAST_CHAIN
  # folds the `i64x2 -> i8x16 -> i128 -> i64x2` casts around each multiply
  # (`p128`, a GPR pair), PLIRON_A64_PMULL_LANE takes `pmull`/`pmull2` on the
  # vectors the lanes came from (both default on since 2026-12-25). Output
  # equals stock rustc's and a carry-less model (lo/lo, hi/hi, mixed lanes,
  # one scalar operand) under the verifier with the knobs on and off; by
  # default `fold` is `pmull; pmull2` with no `fmov`.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc --edition 2021 -O tests/pmulllane/main.rs -o $out/pmulllane-stock$exe || return 1
  local e o
  local off="PLIRON_BITCAST_CHAIN=0 PLIRON_A64_PMULL_LANE=0"
  for e in "X=0" "$off"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/pmulllane/main.rs -o $out/pmulllane$exe || return 1
      diff <($out/pmulllane-stock$exe) <($out/pmulllane$exe) || { echo "pmulllane: [$e] $o differs from stock" >&2; return 1; }
      $out/pmulllane$exe | grep -q "^mismatches 0$" || { echo "pmulllane: [$e] $o differs from the model" >&2; return 1; }
    done
  done
  rustc $BE --edition 2021 -O --emit=obj tests/pmulllane/main.rs -o $out/pmulllane.o || return 1
  local body
  body=$(objdump -d --no-show-raw-insn $out/pmulllane.o | awk '$2 ~ /4fold.*>:/ {f=1; next} /^[0-9a-f]+ </{f=0} f')
  echo "$body" | grep -q pmull2 || { echo "pmulllane: fold has no pmull2" >&2; return 1; }
  if echo "$body" | grep -q fmov; then echo "pmulllane: fold still moves lanes through a general register" >&2; return 1; fi
  # crc32fast's `calculate_pmull` (fold.rs): with the unroll knobs as well
  # (PLIRON_UNROLL_SYMSEL_A64, PLIRON_UNROLL_GUARD_A64, PLIRON_UNROLL_LOOPS_A64,
  # default on/32 since 2026-12-25) the 16-stream loop is unrolled and its
  # `v[16]` stays in registers.
  local alloff="$off PLIRON_UNROLL_SYMSEL=0 PLIRON_UNROLL_GUARD=0 PLIRON_UNROLL_LOOPS=8"
  rustc --edition 2021 -O tests/pmulllane/fold.rs -o $out/crcfold-stock$exe || return 1
  for e in "X=0" "$alloff"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/pmulllane/fold.rs -o $out/crcfold$exe || return 1
      diff <($out/crcfold-stock$exe) <($out/crcfold$exe) || { echo "pmulllane: fold.rs [$e] $o differs from stock" >&2; return 1; }
    done
  done
  local cp nsp
  for e in "X=0" "$alloff"; do
    env $e rustc $BE --edition 2021 -O --emit=obj tests/pmulllane/fold.rs -o $out/crcfold.o || return 1
    # The 16-stream body is `calculate_pmull`'s own, or `fold_streams::<16>`
    # (`Kj10_`) when the inliner keeps it out of line (PLIRON_INLINE_SLOTFLOW
    # prices it fairly: 2026-12-25).
    cp=$(objdump -d --no-show-raw-insn $out/crcfold.o | awk '/^[0-9a-f]+ </{fn=$2} fn ~ /calculate_pmull|fold_streamsKj10_/')
    nsp=$(echo "$cp" | grep -cE "(ldr|str|ldur|stur|ldp|stp)[[:space:]]+q.*\[sp" || true)
    if [ "$e" = "X=0" ]; then
      echo "$cp" | grep -q pmull2 || { echo "pmulllane: calculate_pmull has no pmull2" >&2; return 1; }
      [ "$nsp" -le 12 ] || { echo "pmulllane: calculate_pmull keeps its streams on the stack ($nsp q accesses)" >&2; return 1; }
    else
      # The off switches restore the loop (the check above is not vacuous).
      [ "$nsp" -gt 12 ] || { echo "pmulllane: off switches leave calculate_pmull unrolled ($nsp q accesses)" >&2; return 1; }
    fi
  done
}

t_uabd() {
  # PLIRON_A64_UABD (vendored aarch64 lowering): `max(a, b) - min(a, b)` on
  # vector lanes and loopvec's select form of it are one `uabd`/`sabd` (png's
  # fpnge Paeth filter). Output equals stock with the knob off and on, under
  # the verifier; on aarch64 the paeth kernel uses `uabd`.
  rustc --edition 2021 -O tests/uabd/main.rs -o $out/uabd-stock$exe || return 1
  local e
  for e in "PLIRON_A64_UABD=0" "X=0"; do
    env $e PLIRON_VERIFY=full rustc $BE --edition 2021 -O tests/uabd/main.rs -o $out/uabd$exe || return 1
    diff <($out/uabd-stock$exe) <($out/uabd$exe) || { echo "uabd: [$e] differs from stock" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc $BE --edition 2021 -O --emit=obj tests/uabd/main.rs -o $out/uabd.o || return 1
  local dis
  dis=$(objdump -d --no-show-raw-insn $out/uabd.o | awk '/^[0-9a-f]+ </{fn=$2} {print fn, $0}')
  [ -n "$(grep -E "5paeth>:.*uabd" <<<"$dis" || true)" ] || { echo "uabd: no uabd in paeth" >&2; return 1; }
  [ -n "$(grep -E "7absd_i8>:.*sabd" <<<"$dis" || true)" ] || { echo "uabd: no sabd in absd_i8" >&2; return 1; }
}

t_veclast() {
  # PLIRON_VEC_LAST: loopvec takes loops with a value read past the loop
  # (a header param every latch sets to one lane value, read by nothing in
  # the loop) and carries the last lane of each vector group. Output equals
  # stock with the knob off and on, at -O under the verifier.
  rustc --edition 2021 -O tests/veclast/main.rs -o $out/veclast-stock$exe || return 1
  local e
  for e in "PLIRON_VEC_LAST=0" "X=0"; do
    env $e PLIRON_VERIFY=full rustc $BE --edition 2021 -O tests/veclast/main.rs -o $out/veclast$exe || return 1
    diff <($out/veclast-stock$exe) <($out/veclast$exe) || { echo "veclast: [$e] differs from stock" >&2; return 1; }
  done
}

t_addlp() {
  # PLIRON_NEON_ADDLP: `vpaddlq_*`/`vpadalq_*` (simd-adler32's NEON update)
  # are `iadd_pairwise` of the widened halves, one `uaddlp`/`saddlp`, not a
  # call to the stub. Output equals stock with the knob off and on, under the
  # verifier; on aarch64 no call to an `addlp` stub is left.
  rustc --edition 2021 -O tests/addlp/main.rs -o $out/addlp-stock$exe || return 1
  local e
  for e in "PLIRON_NEON_ADDLP=0" "X=0"; do
    env $e PLIRON_VERIFY=full rustc $BE --edition 2021 -O tests/addlp/main.rs -o $out/addlp$exe || return 1
    diff <($out/addlp-stock$exe) <($out/addlp$exe) || { echo "addlp: [$e] differs from stock" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-apple-*) ;; *) return 0 ;; esac
  rustc $BE --edition 2021 -O --emit=obj tests/addlp/main.rs -o $out/addlp.o || return 1
  local calls
  calls=$(objdump -dr --no-show-raw-insn $out/addlp.o | grep -cE "BRANCH26.*(addlp|adalp)" || true)
  [ "$calls" = 0 ] || { echo "addlp: $calls stub calls left" >&2; return 1; }
}

t_ldn() {
  # Interleaved pixel loops (image's `cicp` conversions): PLIRON_A64_LDN
  # makes loopvec's shuffled interleave groups `ld3`/`ld4`/`st3`/`st4`
  # (an RGBA -> RGB copy is `ld4` then `st3`), PLIRON_A64_NSTMERGE merges
  # the per-group `u32 -> u8` lane stores into one 16-byte `uzp1` store,
  # PLIRON_A64_FCVTAU is `round() as u8`, PLIRON_SATCLAMP_VEC drops the
  # clamp's vector `umax v, 0`. NaN, negatives, past-255 values, `.5` ties,
  # every length to 70, unaligned slices: output equals stock's with the
  # knobs off and on, under the verifier; on aarch64 the structure accesses
  # are in the code.
  rustc --edition 2021 -O tests/ldn/main.rs -o $out/ldn-stock$exe || return 1
  local e o
  local on="X=0" off="PLIRON_A64_LDN=0 PLIRON_A64_NSTMERGE=0 PLIRON_A64_FCVTAU=0 PLIRON_SATCLAMP_VEC=0"
  for e in "$off" "$on"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/ldn/main.rs -o $out/ldn$exe || return 1
      diff <($out/ldn-stock$exe) <($out/ldn$exe) || { echo "ldn: [$e] $o differs from stock" >&2; return 1; }
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  env $on rustc $BE --edition 2021 -O --emit=obj tests/ldn/main.rs -o $out/ldn.o || return 1
  local dis f
  # Prefixed with the function label; no `grep -q` (pipefail + SIGPIPE).
  dis=$(objdump -d --no-show-raw-insn $out/ldn.o | awk '/^[0-9a-f]+ </{fn=$2} {print fn, $0}')
  for f in "4luma>:.*ld3" "10drop_alpha>:.*ld4" "10drop_alpha>:.*st3" "9add_alpha>:.*st4" "4luma>:.*fcvtau" "4luma>:.*uzp1"; do
    [ -n "$(grep -E "$f" <<<"$dis" || true)" ] || { echo "ldn: no match for $f" >&2; return 1; }
  done
}

t_slpbytes() {
  # PLIRON_SLP_BYTES: image's `vertical_sample` accumulates the four
  # channels of an RGBA8 pixel read as one word (`channels4`'s `[255; 4]`
  # copy in between); the lanes are bytes 0..3 of that word, packed as
  # `uwiden_low(uwiden_low(scalar_to_vector(w)))` into one `f32x4`
  # accumulator. `bgra` (lane k is not byte k) and `rgb3` (lane 3 is the
  # constant 255) stay scalar. Output equals stock rustc's and the scalar
  # model's bit for bit, under the verifier, -O and opt-level 0.
  rustc --edition 2021 -O tests/slpbytes/main.rs -o $out/slpbytes-stock$exe || return 1
  local o e k
  for e in "PLIRON_SLP_BYTES=0" "PLIRON_SLP_BYTES=1"; do
    for o in "-O" "-Copt-level=0"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/slpbytes/main.rs -o $out/slpbytes$exe || return 1
      diff <($out/slpbytes-stock$exe) <($out/slpbytes$exe) || { echo "slpbytes: [$e] $o differs from stock" >&2; return 1; }
      if $out/slpbytes$exe | grep -q "^mismatches [1-9]"; then echo "slpbytes: [$e] differs from the model" >&2; return 1; fi
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_SLP_BYTES=1 rustc $BE --edition 2021 -O --emit=obj tests/slpbytes/main.rs -o $out/slpbytes.o || return 1
  for k in 7vsample 5words; do
    objdump -d --no-show-raw-insn $out/slpbytes.o | awk -v k="4main${k}>:" '$2 ~ k {f=1; next} /^[0-9a-f]+ </{f=0} f' \
      | grep -E "ucvtf\.4s" >/dev/null || { echo "slpbytes: $k is not vector code" >&2; return 1; }
  done
}

t_slprec() {
  # PLIRON_SLP_REC (default on for aarch64 since 2026-12-23, `=1` any
  # target): png's Paeth unfilter reads the
  # pixel it just wrote, so it cannot be vectorized across pixels; the
  # bytes of one pixel are independent and become one vector tree a pixel,
  # the left and upper-left pixels carried in vector registers (what LLVM's
  # SLP vectorizer does). Widths 3, 4, 6 and 8 bytes, rows of every
  # remainder. Output equals stock rustc's under the verifier with the knob
  # off, default and forced on; on aarch64 each loop is `abs.8h` vector code.
  rustc --edition 2021 -O tests/slprec/main.rs -o $out/slprec-stock$exe || return 1
  local e
  # PLIRON_RECASSOC + PLIRON_A64_UABDL (default on for aarch64 since
  # 2026-12-25): the carried pixel enters `pc`'s add last (`uaddw`) and
  # `|uwiden x - uwiden y|` is one `uabdl`.
  for e in "PLIRON_SLP_REC=0" "X=0" "PLIRON_SLP_REC=1" "PLIRON_RECASSOC=0 PLIRON_A64_UABDL=0" \
    "PLIRON_RECASSOC=1 PLIRON_A64_UABDL=1"; do
    env $e PLIRON_VERIFY=full rustc $BE --edition 2021 -O tests/slprec/main.rs -o $out/slprec$exe || return 1
    diff <($out/slprec-stock$exe) <($out/slprec$exe) || { echo "slprec: [$e] differs from stock" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  rustc $BE --edition 2021 -O --emit=obj tests/slprec/main.rs -o $out/slprec.o || return 1
  local k
  for k in 3 4 6 8; do
    objdump -d --no-show-raw-insn $out/slprec.o | awk -v k="unfilter${k}>:" '$2 ~ k {f=1; next} /^[0-9a-f]+ </{f=0} f' \
      | grep -E "abs\.8h" >/dev/null || { echo "slprec: the ${k}-byte loop is not vector code" >&2; return 1; }
  done
  PLIRON_RECASSOC=0 PLIRON_A64_UABDL=0 rustc $BE --edition 2021 -O --emit=obj tests/slprec/main.rs -o $out/slprec-off.o || return 1
  for k in 3 4 6 8; do
    local body
    body=$(objdump -d --no-show-raw-insn $out/slprec.o | awk -v k="unfilter${k}>:" '$2 ~ k {f=1; next} /^[0-9a-f]+ </{f=0} f')
    grep -q "uabdl" <<<"$body" || { echo "slprec: the ${k}-byte loop has no uabdl" >&2; return 1; }
    grep -q "uaddw" <<<"$body" || { echo "slprec: the ${k}-byte loop has no uaddw (recassoc)" >&2; return 1; }
    # The off switches restore the old loop (the checks above are not vacuous).
    body=$(objdump -d --no-show-raw-insn $out/slprec-off.o | awk -v k="unfilter${k}>:" '$2 ~ k {f=1; next} /^[0-9a-f]+ </{f=0} f')
    ! grep -qE "uabdl|uaddw" <<<"$body" || { echo "slprec: the off switches leave uabdl/uaddw in the ${k}-byte loop" >&2; return 1; }
  done
}

t_ehcatch() {
  # PLIRON_INLINE_EHCATCH (default on for aarch64 since 2026-12-23): a
  # callee with landing pads
  # (`catch_unwind`'s `do_call`) is inlined into the invoke whose pad
  # catches; the clone's invokes take the catch action, so the unwinder's
  # search phase stops at this frame. `#![no_main]` leaves no outer catch on
  # the stack: a clone whose pads only clean up aborts ("failed to initiate
  # panic"). Output equals stock rustc's with the knob off, default and on.
  rustc --edition 2021 -O tests/ehcatch/main.rs -o $out/ehcatch-stock$exe || return 1
  local e o
  for e in "PLIRON_INLINE_EHCATCH=0" "X=0" "PLIRON_INLINE_EHCATCH=1"; do
    for o in "-O" "-Ccodegen-units=1 -O"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/ehcatch/main.rs -o $out/ehcatch$exe || return 1
      diff <($out/ehcatch-stock$exe) <($out/ehcatch$exe) || { echo "ehcatch: [$e] $o differs from stock" >&2; return 1; }
    done
  done
}

t_ehresume() {
  # PLIRON_EHRESUME=1: an inlined callee's `resume` (an invoke of
  # `_Unwind_Resume` into the site's cleanup pad) is a jump to that pad.
  # Drop order and the caught panics equal stock rustc's with the knob off
  # and on, and on, `run`'s object calls `_Unwind_Resume` fewer times.
  rustc --edition 2021 -O tests/ehresume/main.rs -o $out/ehresume-stock$exe || return 1
  local e o n0= n1=
  for e in "PLIRON_EHRESUME=0" "PLIRON_EHRESUME=1"; do
    for o in "-O" "-Ccodegen-units=1 -O"; do
      env $e PLIRON_VERIFY=full rustc $BE --edition 2021 $o tests/ehresume/main.rs -o $out/ehresume$exe || return 1
      diff <($out/ehresume-stock$exe) <($out/ehresume$exe) || { echo "ehresume: [$e] $o differs from stock" >&2; return 1; }
    done
    env $e rustc $BE --edition 2021 -O -Ccodegen-units=1 --emit=obj tests/ehresume/main.rs -o $out/ehresume.o || return 1
    local n=$(objdump -dr $out/ehresume.o | grep -c "_Unwind_Resume")
    if [ "$e" = "PLIRON_EHRESUME=0" ]; then n0=$n; else n1=$n; fi
  done
  [ "$n1" -lt "$n0" ] || { echo "ehresume: _Unwind_Resume references $n0 -> $n1 with the knob on" >&2; return 1; }
}

t_ehomit() {
  # PLIRON_OMIT_EH: omit unwind tables (.eh_frame/__eh_frame) when panic=abort
  # and rustc's must_emit_unwind_tables() is false (-Cforce-unwind-tables=no,
  # or targets without default_uwtable/requires_uwtable), while keeping them
  # for panic=unwind (even with -Cforce-unwind-tables=no) and explicit
  # -Cforce-unwind-tables=yes. Also executes a 10-arg leaf function end-to-end
  # on aarch64 under PLIRON_A64_LEAF_NOFP.
  rustc --edition 2021 -O tests/ehomit/main.rs -o $out/ehomit-stock$exe || return 1
  if [[ -z "$exe" ]]; then
    # 1. panic=unwind (default AND force-unwind-tables=no) MUST keep eh_frame & run Drop.
    local fl
    for fl in "-Cpanic=unwind" "-Cpanic=unwind -Cforce-unwind-tables=no"; do
      PLIRON_OMIT_EH=1 rustc $BE --edition 2021 -O -Ccodegen-units=1 $fl tests/ehomit/main.rs -o $out/ehomit-uw$exe || return 1
      diff <($out/ehomit-stock$exe) <($out/ehomit-uw$exe) || { echo "ehomit: unwind [$fl] output differs" >&2; return 1; }
      PLIRON_OMIT_EH=1 rustc $BE --edition 2021 -O -Ccodegen-units=1 $fl --emit=obj tests/ehomit/main.rs -o $out/ehomit-uw.o || return 1
      $llvmod -h $out/ehomit-uw.o | grep -q "eh_frame" || { echo "ehomit: [$fl] missing eh_frame" >&2; return 1; }
    done
    # 2. panic=abort -Cforce-unwind-tables=no: PLIRON_OMIT_EH=1 omits eh_frame; =0 emits it.
    PLIRON_OMIT_EH=1 rustc $BE --edition 2021 -O -Ccodegen-units=1 -Cpanic=abort -Cforce-unwind-tables=no --emit=obj tests/ehomit/main.rs -o $out/ehomit-ab-on.o || return 1
    if $llvmod -h $out/ehomit-ab-on.o | grep -q "eh_frame"; then
      echo "ehomit: panic=abort -Cforce-unwind-tables=no still emitted eh_frame" >&2; return 1
    fi
    PLIRON_OMIT_EH=0 rustc $BE --edition 2021 -O -Ccodegen-units=1 -Cpanic=abort -Cforce-unwind-tables=no --emit=obj tests/ehomit/main.rs -o $out/ehomit-ab-off.o || return 1
    $llvmod -h $out/ehomit-ab-off.o | grep -q "eh_frame" || { echo "ehomit: PLIRON_OMIT_EH=0 failed to emit eh_frame" >&2; return 1; }
    # 3. panic=abort -Cforce-unwind-tables=yes MUST emit eh_frame.
    PLIRON_OMIT_EH=1 rustc $BE --edition 2021 -O -Ccodegen-units=1 -Cpanic=abort -Cforce-unwind-tables=yes --emit=obj tests/ehomit/main.rs -o $out/ehomit-ab-yes.o || return 1
    $llvmod -h $out/ehomit-ab-yes.o | grep -q "eh_frame" || { echo "ehomit: panic=abort -Cforce-unwind-tables=yes missing eh_frame" >&2; return 1; }
  fi
  # 4. End-to-end 10-arg leaf execution + aarch64 frameless check under PLIRON_A64_LEAF_NOFP.
  PLIRON_OMIT_EH=1 PLIRON_A64_LEAF_NOFP=1 rustc $BE --edition 2021 -O -Ccodegen-units=1 -Cpanic=abort tests/ehomit/main.rs -o $out/ehomit-ab$exe || return 1
  local got=$($out/ehomit-ab$exe)
  [ "$got" = "sum10=73255" ] || { echo "ehomit: sum10 got '$got', want 'sum10=73255'" >&2; return 1; }
  case "$(rustc -vV | sed -n 's/host: //p')" in
    aarch64-*)
      PLIRON_A64_LEAF_NOFP=1 rustc $BE --edition 2021 -O -Ccodegen-units=1 --emit=obj tests/ehomit/main.rs -o $out/ehomit-leaf.o || return 1
      local body=$($llvmod -d --no-show-raw-insn $out/ehomit-leaf.o | awk '/sum10_leaf>:/{f=1;next} /^[0-9a-f]+ </{f=0} f')
      if echo "$body" | grep -qE "stp[[:space:]]+x29,[[:space:]]*x30"; then
        echo "ehomit: sum10_leaf still emitted stp x29, x30 under PLIRON_A64_LEAF_NOFP=1" >&2; return 1
      fi
      ;;
  esac
}

t_tapsample() {
  # PLIRON_NFOLD_EARLY + PLIRON_BCHECK_NARROW: image's horizontal_sample
  # tap loop (`get_pixel(left + i as u32, y)` under `enumerate()`) is
  # versioned, its checks proven through `ireduce`, a 32-bit add and
  # `uextend`. Taps past the row, past a one-pixel-short buffer and with
  # `left` near u32::MAX must take the checked copy: output (sums and
  # which calls panic) equals stock rustc's. On aarch64 `row` has both
  # copies with the knobs (8 `fmul`).
  rustc --edition 2021 -O tests/tapsample/main.rs -o $out/tapsample-stock$exe || return 1
  local o e
  for e in "X=1" "PLIRON_NFOLD_EARLY=1 PLIRON_BCHECK_NARROW=1" "PLIRON_NFOLD_EARLY=1 PLIRON_BCHECK_NARROW=1 PLIRON_BCHECK_MAX_BODY=80"; do
    for o in "-O" "-Copt-level=0"; do
      env $e rustc $BE --edition 2021 $o tests/tapsample/main.rs -o $out/tapsample$exe || return 1
      diff <($out/tapsample-stock$exe) <($out/tapsample$exe) || { echo "tapsample: [$e] $o differs from stock" >&2; return 1; }
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_NFOLD_EARLY=1 PLIRON_BCHECK_NARROW=1 \
    rustc $BE --edition 2021 -O --emit=obj tests/tapsample/main.rs -o $out/tapsample.o || return 1
  objdump -d --no-show-raw-insn $out/tapsample.o | awk '$2 ~ /4main3row>:/ {f=1; next} /^[0-9a-f]+ </{f=0} f' > $out/tapsample.s
  [ "$(grep -c fmul $out/tapsample.s)" -ge 8 ] || { echo "tapsample: row was not versioned" >&2; return 1; }
}

t_unrollexit() {
  # PLIRON_UNROLL_EXITS=<n> (default 8 since 2026-12-23, with
  # PLIRON_UNROLL_SYM_NATIVE): a constant-trip loop with data
  # exits unrolls fully, keeping each exit; loop values read past it go
  # through the exit edges (loop-closed form) or, read only on the
  # exhausted path, take the last trip's value. httparse's `offsetnz`
  # byte scan of a u64, an index plus running sum, two exits, `position`
  # into a join, an inner fixed loop under a runtime one and a carried
  # last byte, the found and exhausted exits joining before the carried
  # value is read (PLIRON_UNROLL_EXITMERGE): output equals stock rustc's
  # and the models'; on aarch64
  # `clz8` is register byte tests with the knobs (no stack copy, no loop).
  rustc --edition 2021 -O tests/unrollexit/main.rs -o $out/unrollexit-stock$exe || return 1
  local o e
  for e in "X=1" "PLIRON_UNROLL_EXITS=0" "PLIRON_UNROLL_SYM_NATIVE=0" "PLIRON_UNROLL_EXITS=2" "PLIRON_UNROLL_EXITMERGE=1" "PLIRON_UNROLL_EXITMERGE=0"; do
    for o in "-O" "-Copt-level=0"; do
      env $e rustc $BE --edition 2021 $o tests/unrollexit/main.rs -o $out/unrollexit$exe || return 1
      diff <($out/unrollexit-stock$exe) <($out/unrollexit$exe) || { echo "unrollexit: [$e] $o differs from stock" >&2; return 1; }
      if $out/unrollexit$exe | grep -q "^mismatches [1-9]"; then echo "unrollexit: [$e] differs from the model" >&2; return 1; fi
    done
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_UNROLL_EXITS=8 PLIRON_UNROLL_SYM_NATIVE=1 \
    rustc $BE --edition 2021 -O --emit=obj tests/unrollexit/main.rs -o $out/unrollexit.o || return 1
  objdump -d --no-show-raw-insn $out/unrollexit.o | awk '$2 ~ /4main4clz8>:/ {f=1; next} /^[0-9a-f]+ </{f=0} f' > $out/unrollexit.s
  grep 'tst' $out/unrollexit.s >/dev/null || { echo "unrollexit: clz8 has no byte tests" >&2; return 1; }
  if grep 'ldrb' $out/unrollexit.s >/dev/null; then
    echo "unrollexit: clz8 still reloads its bytes from the stack (the loop stayed)" >&2; return 1
  fi
}

t_scopedna() {
  # PLIRON_SCOPED_NOALIAS=1 (opt-in): an inlined callee's `&mut` param is a
  # second name for the caller's memory inside the inlined body. A `&self`
  # method inlined into a `&mut self` loop that grows the same Vec, an
  # in-place collect, callee stores read back by the caller and the
  # reverse: output matches stock rustc's, with rustc's MIR inliner and
  # with ours doing all the inlining (-Zinline-mir=no, where the first
  # version that let the fact reach the passes printed garbage).
  rustc --edition 2021 -O tests/scopedna/main.rs -o $out/scopedna-stock$exe || return 1
  local f i=0
  for f in "" "-Zinline-mir=no"; do
    i=$((i + 1))
    PLIRON_SCOPED_NOALIAS=1 rustc $BE --edition 2021 -O $f -C codegen-units=1 tests/scopedna/main.rs -o $out/scopedna$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/scopedna-stock$exe) <($out/scopedna$i$exe) || { echo "scopedna: output differs ($f)" >&2; return 1; }
  done
  # Keeping a clone-entry arg as a name of its own must not hide a constant
  # from the IR passes (tests/scopedna/hold.rs): `append_text` is the same
  # size with the knob off and on (it was 90 against 173 instructions).
  [[ -x "$llvmod" ]] || return 0
  local n0 n1 k
  for k in 0 1; do
    PLIRON_SCOPED_NOALIAS=$k rustc $BE --edition 2021 -O -C codegen-units=1 --emit=obj tests/scopedna/hold.rs -o $out/scopedna-hold$k.o || return 1
  done
  n0=$("$llvmod" -d --no-show-raw-insn $out/scopedna-hold0.o | awk '/append_text>:$/{f=1;next} /^$/{f=0} f' | wc -l)
  n1=$("$llvmod" -d --no-show-raw-insn $out/scopedna-hold1.o | awk '/append_text>:$/{f=1;next} /^$/{f=0} f' | wc -l)
  (( n0 > 0 && n1 <= n0 )) || { echo "scopedna: append_text is $n0 instructions without the knob, $n1 with it" >&2; return 1; }
}

t_bcheck() {
  # bcheck may only fold a bound check whose unsafe edge dies — a cold
  # not-found exit is cold yet live; folding the scan loop's own bound test
  # turned `s.contains('=')` into an out-of-bounds read (stage2 rustc
  # parse_cfg emitted the wrong --cfg diagnostic).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/bcheck/main.rs -o $out/bcheck$exe && $out/bcheck$exe
}

t_unswitch() {
  # unswitch must drop a whole dead-fragment region, not just no-pred
  # blocks: the folded side of HashMap::get's capacity check leaves a
  # self-referencing dead cycle whose defs feed live clones — removing
  # only pred-less blocks detached v-defs still in use (hmget verifier hit).
  PLIRON_STEPCACHE=0 PLIRON_STATS=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/unswitch/main.rs -o $out/unswitch$exe 2> $out/unswitch.stats && $out/unswitch$exe
  grep -Eq 'unswitch [1-9]' $out/unswitch.stats || { echo "unswitch did not fire" >&2; exit 1; }
}

t_slotmerge() {
  # slotmerge may only share slots with disjoint live ranges — escaped,
  # overlapping, and edge-carried pointers must keep their own memory or
  # live data is aliased (per-arm aggregate allocas are the frame-size win).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/slotmerge/main.rs -o $out/slotmerge$exe && $out/slotmerge$exe
  # frame-size regression: 20 match arms x 2 disjoint 136-B aggregates must
  # color to ~2 regions (~272 B), not sum to ~5.4 KB — unmerged, this is the
  # shape that made stage2 rustc_parse::parse_item_kind allocate ~18 KB and
  # SIGBUS on deep parser recursion (tests/ui/expr/if/expr-stack-overflow).
  if command -v objdump >/dev/null; then
    rustc $BE --crate-type rlib --edition 2021 -O -C codegen-units=1 tests/slotmerge/big.rs -o $out/big.rlib
    objdump -d $out/big.rlib > $out/big.dis
    frame=$(awk '/dispatch.*>:/{f=1} f&&/sub/{print; exit}' $out/big.dis |
        sed -n 's/.*sub[[:space:]]*sp, sp, #\(0x[0-9a-f]*\).*/\1/p; s/.*sub[ql]*[[:space:]]*\$\(0x[0-9a-f]*\),%rsp.*/\1/p')
    if [ -n "$frame" ] && [ "$((frame))" -ge 1024 ]; then
        echo "slotmerge: dispatch frame is $((frame))B (expected <1024)" >&2; exit 1
    fi
  fi
}

# r[verify front.ir.lifetime]
t_o0std() {
  # std's generic code at opt-level 0: optimized MIR from std's metadata
  # (inlined, storage markers kept) through the opt-level-0 pipeline. A
  # start marker anchored on a `stack_addr` the egraph moved made slotmerge
  # reuse a live slot (`HashSet::symmetric_difference` gave {4} for
  # {1,2,3} ^ {2,3,4}). The gate reruns this under PLIRON_SM_POISON
  # (`poison:o0std`), which fails on a wrong interval whether or not a
  # merge reuses the bytes.
  rustc --edition 2021 -Copt-level=0 tests/o0std/main.rs -o $out/o0std-stock$exe || return 1
  $out/o0std-stock$exe > $out/o0std-stock.out || return 1
  for o in 0 1; do
    rustc $BE --edition 2021 -Copt-level=$o tests/o0std/main.rs -o $out/o0std$o$exe || return 1
    diff $out/o0std-stock.out <($out/o0std$o$exe) || { echo "o0std: output differs from stock rustc's (opt-level $o)" >&2; return 1; }
  done
}

t_bittab() {
  # bittab must test bit 0 of the shifted mask — `sh != 0` accepts the whole
  # [lo, max] interval, so sparse sets take the interval's holes (rustc's
  # check_const_closure matched `kw::Fn` against {Move,Static,Use}).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/bittab/main.rs -o $out/bittab$exe && $out/bittab$exe
}

# r[verify lower.trunc-i1-mask]
t_booltrunc() {
  # trunc-to-i1 of a bool byte load must keep its `band 1` even though rustc
  # marks the load `!range [0,2)`: the byte load can stop being a byte load
  # when loadfwd/slotprom rewrite its producer into wide-word extraction, and
  # the elided mask was the only thing zeroing the upper bits (the stage2
  # `impl_is_of_trait` miscompile — a false bool returned as `byte1 | junk<<8`
  # and the caller's full-word branch took the trait-impl path on an inherent
  # impl). Native callers test byte-precision here, so the oracle is the CLIF.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/booltrunc/main.rs -o $out/booltrunc$exe && $out/booltrunc$exe
  PLIRON_CLIF=extract rustc $BE --edition 2021 -O -C codegen-units=1 tests/booltrunc/main.rs -o $out/booltrunc-clif$exe 2> $out/booltrunc.clif || return 1
  "$py" - "$out/booltrunc.clif" <<'PYEOF'
import re, sys
s = open(sys.argv[1]).read()
# First dump of extract only (before any pipeline step): the byte load must
# not reach the return unmasked — a `band` with constant 1 has to sit on the
# path. Pre-fix the load result was returned directly (`return v<load>`).
end = s.find("==== clif", s.find("==== clif") + 1)
first = s[s.find("==== clif"):end if end > 0 else len(s)]
m = re.search(r"(v\d+) = load\.i8[^\n]*\n(?:.*\n)*?\s+return \1\n", first)
if m:
    sys.exit("bool byte load reaches the return without a bit-0 mask")
if not re.search(r"band v\d+, v\d+  ; v\d+ = 1\n\s+return v\d+\n", first) \
   and not re.search(r"v\d+ = band v\d+, v\d+  ; v\d+ = 1", first):
    sys.exit("no band-1 mask on the bool trunc path")
PYEOF
  # The mask must also survive the whole pipeline: vrp/mask01 can logically
  # prove `band x, 1` redundant from rustc's `!range` fact on the load, but
  # dropping it is the same type-vs-physical-bits confusion one level down
  # (the fact is a memory-contents fact, silent about the register once
  # slotprom rewrites the producer into extraction). `PLIRON_VFACTS=1` runs
  # the facts-reading `vrpf` ahead of the pipeline — pre-hardening it folded
  # the mask away before the rewrite and the bool went out dirty again.
  for vf in 0 1; do
    PLIRON_VFACTS=$vf PLIRON_CLIF=extract PLIRON_CLIF_STEPS=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/booltrunc/main.rs -o $out/booltrunc-vf$vf$exe 2> $out/booltrunc-vf$vf.steps || return 1
    "$py" - "$out/booltrunc-vf$vf.steps" <<'PYEOF'
import re, sys
s = open(sys.argv[1]).read()
# Last pipeline dump of extract: the return's operand must be a band-1
# result (the byte extraction path `ushr`/`ireduce` feeding the return
# unmasked is the dirty-bool crime shape).
last = s[s.rfind("==== clif"):]
m = re.search(r"return (v\d+)\n", last)
if not m:
    sys.exit("no return in the final dump")
ret = m.group(1)
if not re.search(re.escape(ret) + r" = band v\d+, v\d+", last):
    sys.exit("final return operand is not a band-1 mask result")
PYEOF
  done
}

t_polsw() {
  # switch-on-sparse-discriminant dispatch (rustc's param_default_policy shape)
  rustc $BE --edition 2024 -O tests/polsw/main.rs -o $out/polsw$exe && $out/polsw$exe
}

t_tailrec() {
  # tailrec must carry updated params AND the accumulator across the
  # back-edge (LLVM TRE for `op(expr, f(args))`) — a re-executed identity or
  # stale param miscomputes; non-commutative ops must be left alone.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/tailrec/main.rs -o $out/tailrec$exe && $out/tailrec$exe
}

# r[verify iropt.sroa]
t_sroa() {
  # sroa pin: a non-copyable call arg with a known pointee extent pins only
  # that byte range into shared `pin_a` memory — the callee's writes and
  # pointers retained past the call must land where the caller's promoted
  # fields live, and multiple pinned args on one call retarget
  # independently (two Pins on one op must not trip the self-copy guard).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/sroa/main.rs -o $out/sroa$exe && $out/sroa$exe &&
  # A by-value arg moved through a stored `&mut` (a flow operand) pins its
  # whole extent; an unpinned Escape left the callee reading past `pin_a`
  # (fuzz seed 16787).
  rustc $BE --edition 2021 -O -C codegen-units=1 -Zmir-opt-level=0 tests/sroa/flowpin.rs -o $out/sroa_flowpin$exe && $out/sroa_flowpin$exe
}

t_spills() {
  # Spill-cutting flags (docs/history/2026-10-27-spills.md) must not change
  # what tests/spills computes. PLIRON_LTUNDEF restarts SROA-promoted locals
  # at zero at their lifetime markers: locals whose storage window sits
  # inside a loop (a `Result<(), E>` per iteration, an inlined inner visitor
  # loop) and one carried across iterations must print the same either way.
  # PLIRON_REMATCALL rematerializes cheap constants into loops that contain
  # calls: `ltu_visit`'s spill area must also shrink under it (the two
  # frame-info legs pin PLIRON_ARGREMAT=0, which already removes that spill).
  PLIRON_ARGREMAT=0 PLIRON_LTUNDEF=0 PLIRON_REMATCALL=0 PLIRON_FRAME_INFO=ltu_visit rustc $BE --edition 2021 -O -C codegen-units=1 tests/spills/main.rs -o $out/spills0$exe 2> $out/spills0.fi &&
      $out/spills0$exe > $out/spills.out
  PLIRON_LTUNDEF=1 PLIRON_REMATCALL=0 rustc $BE --edition 2021 -O -C codegen-units=1 tests/spills/main.rs -o $out/spills1$exe &&
      $out/spills1$exe | diff --strip-trailing-cr - $out/spills.out
  # PLIRON_LTUNDEF_ALL: zeros at every marker, not only in call or
  # high-pressure loops (docs/history/2026-10-31-tokenize.md).
  PLIRON_LTUNDEF=1 PLIRON_LTUNDEF_ALL=1 PLIRON_REMATCALL=0 rustc $BE --edition 2021 -O -C codegen-units=1 tests/spills/main.rs -o $out/spills3$exe &&
      $out/spills3$exe | diff --strip-trailing-cr - $out/spills.out
  PLIRON_ARGREMAT=0 PLIRON_REMATCALL=1 PLIRON_LTUNDEF=1 PLIRON_FRAME_INFO=ltu_visit rustc $BE --edition 2021 -O -C codegen-units=1 tests/spills/main.rs -o $out/spills2$exe 2> $out/spills2.fi &&
      $out/spills2$exe | diff --strip-trailing-cr - $out/spills.out
  local s0 s2
  s0=$(sed -nE 's/^frame-info .*ltu_visit: .*spills=([0-9]+).*/\1/p' $out/spills0.fi)
  s2=$(sed -nE 's/^frame-info .*ltu_visit: .*spills=([0-9]+).*/\1/p' $out/spills2.fi)
  if [[ -z "$s0" || -z "$s2" || "$s2" -ge "$s0" ]]; then
    echo "spills: ltu_visit spill bytes $s0 -> $s2 under PLIRON_REMATCALL (want a drop)"; return 1
  fi
}

t_slotpromlt() {
  # PLIRON_SLOTPROM_LT ends slotprom-promoted fields at their slot's
  # lifetime markers; PLIRON_SLOTPROM_SYNCCOST keeps a slot in memory when
  # its `&mut` calls' writebacks and reloads outweigh what promotion saves
  # (docs/history/2026-10-27-spills2.md). Per-iteration locals filled
  # through `&mut` calls and an `Ast::fmt`-shaped heap-stack visitor must
  # print the same under every combination; `walk`'s spill bytes must
  # drop under SYNCCOST.
  PLIRON_SLOTPROM_LT=0 PLIRON_SLOTPROM_SYNCCOST=0 PLIRON_RA2_XBLOCK=0 PLIRON_FRAME_INFO=4walk rustc $BE --edition 2021 -O -C codegen-units=1 tests/slotprom_lt/main.rs -o $out/spl0$exe 2> $out/spl0.fi &&
      $out/spl0$exe > $out/spl.out
  PLIRON_SLOTPROM_LT=1 PLIRON_SLOTPROM_SYNCCOST=0 rustc $BE --edition 2021 -O -C codegen-units=1 tests/slotprom_lt/main.rs -o $out/spl1$exe &&
      $out/spl1$exe | diff --strip-trailing-cr - $out/spl.out
  PLIRON_SLOTPROM_LT=1 PLIRON_SLOTPROM_SYNCCOST=1 PLIRON_FRAME_INFO=4walk rustc $BE --edition 2021 -O -C codegen-units=1 tests/slotprom_lt/main.rs -o $out/spl2$exe 2> $out/spl2.fi &&
      $out/spl2$exe | diff --strip-trailing-cr - $out/spl.out
  local s0 s2
  s0=$(sed -nE 's/^frame-info .*4walk: .*spills=([0-9]+).*/\1/p' $out/spl0.fi)
  s2=$(sed -nE 's/^frame-info .*4walk: .*spills=([0-9]+).*/\1/p' $out/spl2.fi)
  if [[ -z "$s0" || -z "$s2" || "$s2" -ge "$s0" ]]; then
    echo "slotpromlt: walk spill bytes $s0 -> $s2 under PLIRON_SLOTPROM_SYNCCOST (want a drop)"; return 1
  fi
  # PLIRON_RA2_XBLOCK (vendored regalloc2: redundant-move state survives into
  # a call's return block): same output under the regalloc2 checker, and
  # the reload/store-back pairs it drops must make the code smaller. Counted
  # in instructions (less loop-alignment NOPs) where llvm-objdump exists:
  # object bytes also move with relocations (a rematerialized address
  # reload is adrp+add with two relocations instead of one stack load).
  PLIRON_RA2_XBLOCK=1 PLIRON_RA_CHECK=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/slotprom_lt/main.rs -o $out/spl3$exe &&
      $out/spl3$exe | diff --strip-trailing-cr - $out/spl.out
  # Spill CSE (vendored cranelift `reload_cse`, PLIRON_PATCH #94) drops
  # the same store-backs, so both are measured against a baseline without
  # it, and it must shrink the code on its own too. `bump_hoist` and
  # `edgesel` already delete these moves pre-regalloc, so the comparison
  # pins them off to keep measuring what RA2_XBLOCK contributes; so does
  # `MEMFAST_SMALL` (default `loop` since 2026-11-13), which inlines the
  # short copies whose calls these moves surrounded, and `LICM_DOMCOND`
  # (default on since 2026-11-13), which lets LICM promote the fields
  # those reloads fetched (1546 -> 1500 instructions on its own), and
  # `LF_TRIVPHI` (default on since 2026-11-13), which no longer creates
  # the single-value block params whose edge moves these were. And
  # `PLIRON_RA2_POSTOPT` (default 15 since 2026-11-17), whose redundant
  # spill-store bit removes the same store-backs after allocation. And
  # `PLIRON_RA2_REGION` / `PLIRON_RA2_SPILLHOIST` (default on since
  # 2026-11-18): region splitting plus a store at the definition also
  # remove the traffic XBLOCK was measured on (1500 -> 1500 with them).
  # And `PLIRON_ZFRESH` (default 3 since 2026-11-28): the fresh zero
  # materializations at edges replace exactly the zero-copy moves XBLOCK
  # eliminated here — 1459 -> 1457 with either one alone, no further
  # drop combined. And `PLIRON_PEEL_BLIND` (default off since 2026-12-09):
  # stopping blind peeling shrinks `slotprom_lt` from 1459 -> 1402
  # instructions and removes the duplicated loop moves XBLOCK measured.
  # x64 bottom-up spill placement, rematerialization (`PLIRON_REMAT`), and
  # direct memory-operand spill folding (`PLIRON_X64_ANYMEM`/`PLIRON_X64_RELOADFOLD`)
  # also fold/eliminate the same reload traffic `XBLOCK` measures here; pin them
  # off too. And `PLIRON_VRP_LATE` + `PLIRON_NICHE_DISCR` (default on
  # 2026-12-14/13): each independently deletes the largest remaining slice of
  # the call-surrounded reload/store-back traffic on aarch64 (baseline
  # 1425 -> 1464/1461 instructions with either pinned off alone; the
  # IRUNROLL/CLIF_CONSTLOAD/BRTHREAD_PARAM/LICM_EXTLOAD group shares ~12 more,
  # but those don't touch XBLOCK's traffic). With only the two pinned the
  # fixture is back to the full-isolation state: XBLOCK -1, SPILLCSE -4 —
  # XBLOCK's disjoint contribution on this fixture is nearly exhausted and
  # the next default-on pass that removes a reload will zero it; refresh the
  # fixture rather than pin a third wave.
  #
  # 2026-12-18: the zeroing happened, so the XBLOCK size measurement is
  # dropped (the feature itself stays in vendored regalloc2 at default-off).
  # Isolation was flat on aarch64 since before 2026-12-10 and on x64-linux
  # by mid-December, and no pinning can recreate the October isolation
  # state: the traffic XBLOCK eats is consumed upstream by passes that are
  # default-on (RA2_POSTOPT, ZFRESH, REGION/SPILLHOIST) or always-on (the
  # cranelift reload rematerialization through edit_vregs). In the full
  # default pipeline XBLOCK still moves code but nets ~0.017% fewer
  # instructions on regex-syntax, its original -2,272 B benchmark
  # (-18/106k aarch64, -21/126k x64) — real but far below what a gate
  # test can measure. SPILLCSE's measurement stays: still -1/-2 in
  # isolation on x64/aarch64.
  # And `PLIRON_RA2_FIXDETACH=4` (default since 2026-12-19) detaches
  # entry-arg/call-result fixed-def bundles and removes the same moves.
  # And `PLIRON_PLACE_OPT` (default on since 2026-12-20): `SPILLCSE` still
  # removes `stur x1, [sp, #0x50]` (-1) in `walk`, but the -4 B shift exposes
  # an unreachable `b` before the loop-alignment `nop` (+1), cancelling the
  # global non-`nop` count (1289 -> 1289 vs 1287 -> 1284 pinned off).
  # And `PLIRON_MEMFAST_BARE` (default on since 2026-12-22): with
  # `MEMFAST_SMALL=0` pinned every copy site is bare, a plain libc call, and
  # the `[16, 32]` diamond whose store-back SPILLCSE removes is gone
  # (1258 -> 1258); pinned off.
  local _ra_off="PLIRON_MEMFAST_BARE=0 PLIRON_RA2_REGION=0 PLIRON_RA2_SPILLHOIST=0 PLIRON_RA2_POSTOPT=0 PLIRON_RA2_SLOTPAIR=0 PLIRON_RA2_FIXDETACH=0 PLIRON_REMAT=0 PLIRON_X64_ANYMEM=0 PLIRON_X64_RELOADFOLD=0 PLIRON_LF_TRIVPHI=0 PLIRON_LICM_DOMCOND=0 PLIRON_MEMFAST_SMALL=0 PLIRON_BUMPHOIST=0 PLIRON_EDGESEL=0 PLIRON_ZFRESH=0 PLIRON_PEEL_BLIND=1 PLIRON_VRP_LATE=0 PLIRON_NICHE_DISCR=0 PLIRON_PLACE_OPT=0"
  env $_ra_off PLIRON_RA2_XBLOCK=0 PLIRON_SPILLCSE=0 rustc $BE --edition 2021 -O -C codegen-units=1 --emit=obj tests/slotprom_lt/main.rs -o $out/spl0.o
  env $_ra_off PLIRON_RA2_XBLOCK=0 PLIRON_SPILLCSE=1 rustc $BE --edition 2021 -O -C codegen-units=1 --emit=obj tests/slotprom_lt/main.rs -o $out/spl4.o
  local z0 z4
  if [[ -x "$llvmod" ]]; then
    z0=$("$llvmod" -d --no-show-raw-insn $out/spl0.o | grep -E '^ *[0-9a-f]+:' | grep -vcw nop)
    z4=$("$llvmod" -d --no-show-raw-insn $out/spl4.o | grep -E '^ *[0-9a-f]+:' | grep -vcw nop)
  else
    z0=$(wc -c < $out/spl0.o); z4=$(wc -c < $out/spl4.o)
  fi
  if [[ "$z4" -ge "$z0" ]]; then
    echo "slotpromlt: code size $z0 -> $z4 under PLIRON_SPILLCSE (want a drop)"; return 1
  fi
  PLIRON_SPILLCSE=1 PLIRON_RA_CHECK=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/slotprom_lt/main.rs -o $out/spl4$exe &&
      $out/spl4$exe | diff --strip-trailing-cr - $out/spl.out
}

t_byvalhome() {
  # PLIRON_BYVALHOME: a by-value argument copy of a local (`memcpy(tmp,
  # local); call f(tmp)`) becomes the local itself when the local gets a
  # whole new value before anything reads it again, and the local then
  # stays one stack object through SROA (docs/history/2026-10-27-spills3.md).
  # A parser-shaped loop that moves a 72-byte aggregate through `?` calls
  # and rebuilds it from their results must print the same with the flag
  # off and on (the output also matches stock rustc). memcpyopt's
  # generalized forwarding now removes the same temps under the flag-off
  # pipeline too, so the flag adds no further drop here — the contract is
  # that homing still fires and never grows the frame.
  PLIRON_BYVALHOME=0 PLIRON_FRAME_INFO=5parse rustc $BE --edition 2021 -O -C codegen-units=1 tests/byval_home/main.rs -o $out/bvh0$exe 2> $out/bvh0.fi &&
      $out/bvh0$exe > $out/bvh.out
  PLIRON_BYVALHOME=1 PLIRON_FRAME_INFO=5parse PLIRON_TRACE='pliron::stats=info' rustc $BE --edition 2021 -O -C codegen-units=1 tests/byval_home/main.rs -o $out/bvh1$exe 2> $out/bvh1.fi &&
      $out/bvh1$exe | diff --strip-trailing-cr - $out/bvh.out
  PLIRON_BYVALHOME=1 rustc $BE --edition 2021 tests/byval_home/main.rs -o $out/bvh2$exe &&
      $out/bvh2$exe | diff --strip-trailing-cr - $out/bvh.out
  grep -q "by-value args homed" $out/bvh1.fi || {
    echo "byvalhome: no args homed under PLIRON_BYVALHOME"; return 1
  }
  local s0 s1
  s0=$(sed -nE 's/^frame-info .*5parse[^:]*: .*fixed=([0-9]+).*/\1/p' $out/bvh0.fi | head -1)
  s1=$(sed -nE 's/^frame-info .*5parse[^:]*: .*fixed=([0-9]+).*/\1/p' $out/bvh1.fi | head -1)
  if [[ -z "$s0" || -z "$s1" || "$s1" -gt "$s0" ]]; then
    echo "byvalhome: parse frame bytes $s0 -> $s1 under PLIRON_BYVALHOME (must not grow)"; return 1
  fi
}

# r[verify iropt.inline.model]
t_inlinecm() {
  # inlinecm: the cost model must accept the constant-mode dispatch the fixed
  # thresholds reject (and reject call-dense bodies they'd take); recursive
  # and oversized callees stay calls under both. Outputs must match.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/inlinecm/main.rs -o $out/inlinecm$exe &&
      $out/inlinecm$exe > $out/inlinecm.out
  PLIRON_INLINE_MODEL=0 rustc $BE --edition 2021 -O -C codegen-units=1 tests/inlinecm/main.rs -o $out/inlinecm_l$exe &&
      $out/inlinecm_l$exe | diff --strip-trailing-cr - $out/inlinecm.out
}

t_closurehint() {
  # PLIRON_CLOSURE_HINT (default on, =0 off): a closure carries the inline
  # hint rustc_codegen_llvm gives it. A blend stage written as tiny-skia
  # 0.11 writes them calls one 16-lane closure per colour channel; the
  # closure is far over the limit of a function without a hint, so without
  # it three of a stage's four calls stay (`reject (score)`).
  #
  # PLIRON_INLINE_LOOPENG_LEAF=0 pins a later default that consumes the
  # delta on x86-64 (LOOPENG_LEAF_X64, 8faea62d, 2026-12-14 wave 10): its
  # single-caller rule waives a *leaf* callee out from under the
  # looping-engine guard, and this closure is exactly that shape — leaf,
  # called once per channel by a looping blend stage — so with it on the
  # calls inline even without the hint (on/off=0/0). aarch64 never scopes
  # the waiver in, so the fixture only drifted on x64; the generic pin
  # keeps the meaning if the scope widens later.
  # PLIRON_INLINE_LEAN=0 pins the aarch64 lean waiver (LEAN_A64=16,
  # 2026-12-25) the same way: the closure is lean enough that the waiver
  # inlines it with the hint or without (on/off=0/0).
  local f
  for f in on off; do
    rm -f $out/closurehint_$f.rem.*
    (
      [ $f = off ] && export PLIRON_CLOSURE_HINT=0
      PLIRON_INLINE_LEAN=0 \
      PLIRON_INLINE_LOOPENG_LEAF=0 \
      PLIRON_INLINE_TWOPASS=0 \
      PLIRON_REMARKS=$out/closurehint_$f.rem \
        rustc $BE --edition 2021 -O -C codegen-units=1 tests/closurehint/main.rs -o $out/closurehint_$f$exe
    ) && $out/closurehint_$f$exe | diff --strip-trailing-cr - tests/closurehint/expected.out || return 1
  done
  # Remarks name only refusals: a stage's calls of its own closure (`_RNCNv`).
  cnt_reject() {
    awk -F '\t' '$1 == "inline" && index($2, "11source_over") && $3 ~ /^_RNCNv/ && index($3, "11source_over") && $4 ~ /reject \(score\)/ { n++ } END { print n+0 }' $out/closurehint_$1.rem.*
  }
  local n_on n_off
  n_on=$(cnt_reject on); n_off=$(cnt_reject off)
  if [ "$n_on" -ne 0 ] || [ "$n_off" -eq 0 ]; then
    echo "closurehint: source_over closure calls kept on/off=$n_on/$n_off (want 0/>0)" >&2
    return 1
  fi
}

t_inlinelean() {
  # PLIRON_INLINE_LEANCOST: a nalgebra-shaped `Mat::mul` (hundreds of raw
  # ops, about a third of them real once its inline(always) BLAS helpers
  # are inside) is inlined into `assemble` under a small limit only with
  # the knob. PLIRON_INLINE_LEANCOST_FP=4 keeps the waiver for that
  # floating-point kernel but not for the same scaffolded shape on i32.
  local f lc fp
  for f in off on fp; do
    rm -f $out/inlinelean_$f.rem.*
    lc=2; fp=0; [ $f = off ] && lc=0; [ $f = fp ] && fp=4
    PLIRON_INLINE=32 PLIRON_INLINE_LEANCOST=$lc PLIRON_INLINE_LEANCOST_PCT=40 PLIRON_INLINE_LEANCOST_FP=$fp PLIRON_REMARKS=$out/inlinelean_$f.rem \
      rustc $BE --edition 2021 -O -C codegen-units=1 tests/inlinelean/main.rs -o $out/inlinelean_$f$exe &&
      $out/inlinelean_$f$exe | diff --strip-trailing-cr - tests/inlinelean/expected.out || return 1
  done
  # Remarks name only refusals. The callee pattern anchored at `_RINvMs`
  # is the matrix method itself, not one of its `from_fn` closures.
  cnt_reject() {
    awk -F '\t' -v c="$1" -v m="$2" '$1 == "inline" && index($2, c) && $3 ~ "^_RINvMs" && index($3, m) && $4 ~ /reject \(score\)/ { n++ } END { print n+0 }' $out/inlinelean_$3.rem.*
  }
  local f_off f_on f_fp i_off i_on i_fp
  f_off=$(cnt_reject 8assemble E3mul off); f_on=$(cnt_reject 8assemble E3mul on); f_fp=$(cnt_reject 8assemble E3mul fp)
  i_off=$(cnt_reject 9iassemble E4imul off); i_on=$(cnt_reject 9iassemble E4imul on); i_fp=$(cnt_reject 9iassemble E4imul fp)
  if [ "$f_off" -eq 0 ] || [ "$f_on" -ne 0 ] || [ "$f_fp" -ne 0 ] || [ "$i_off" -eq 0 ] || [ "$i_on" -ne 0 ] || [ "$i_fp" -eq 0 ]; then
    echo "inlinelean: rejects float off/on/fp=$f_off/$f_on/$f_fp int=$i_off/$i_on/$i_fp (want >0/0/0 and >0/0/>0)" >&2
    return 1
  fi
}

t_inlinev8cap() {
  # PLIRON_INLINE_V8CAP (wasm): a small caller with several call sites
  # (`pick`) keeps a callee (`mix`) that would take it past the cap as a
  # call; a caller nobody calls (`drive`) inlines it. Remarks decide.
  local f n_pick n_drive
  for f in off on; do
    rm -f $out/inlinev8cap_$f.rem.*
    # cap 20: `pick` 6 lean ops, `mix` 15 (30 before PLIRON_INLINE_SMALLSLOT
    # stopped counting the address ops of `mix`'s skipped slot accesses).
    if [ $f = on ]; then cap=20; else cap=0; fi
    PLIRON_INLINE_V8CAP=$cap PLIRON_REMARKS=$out/inlinev8cap_$f.rem \
      rustc $BE --crate-type=lib --edition 2021 -O -C codegen-units=1 --target wasm32-unknown-unknown \
        --emit obj -o $out/inlinev8cap_$f.o tests/inlinev8cap/lib.rs || return 1
  done
  n_off=$(cat $out/inlinev8cap_off.rem.* 2>/dev/null | grep -c 'reject (v8cap)' || true)
  n_pick=$(cat $out/inlinev8cap_on.rem.* | grep '4pick' | grep '3mix' | grep -c 'reject (v8cap)' || true)
  n_drive=$(cat $out/inlinev8cap_on.rem.* | grep '5drive' | grep -c 'reject (v8cap)' || true)
  if [ "$n_off" -ne 0 ] || [ "$n_pick" -eq 0 ] || [ "$n_drive" -ne 0 ]; then
    echo "inlinev8cap: v8cap rejects: off $n_off, pick->mix $n_pick, drive $n_drive (want 0, >0, 0)" >&2
    return 1
  fi
}

t_inlineonce4() {
  # PLIRON_INLINE_ONCE=4 (wasm): a caller that was loop-free before the
  # site can absorb more than one looped single-caller callee; a call
  # already inside a loop still cannot. Remarks decide.
  local f cnt
  for f in once3 once4 once5; do
    rm -f $out/inlineonce4_$f.rem.*
    mode=${f#once}
    PLIRON_INLINE_ONCE_WASM=$mode PLIRON_REMARKS=$out/inlineonce4_$f.rem \
      rustc $BE --crate-type=lib --edition 2021 -O -C codegen-units=1 --target wasm32-unknown-unknown \
        --emit obj -o $out/inlineonce4_$f.o tests/inlineonce4/lib.rs || return 1
  done
  cnt() { awk -F '\t' -v c="$1" -v m="$2" -v file="$3" '$1 == "inline" && index($2, c) && index($3, m) && $4 ~ /reject \(score\)/ { n++ } END { print n+0 }' $out/inlineonce4_$3.rem.*; }
  local a3 b3 c3 a4 b4 c4 a5 b5 c5
  a3=$(cnt drive 5loopa once3); b3=$(cnt drive 5loopb once3); c3=$(cnt spin 5loopc once3)
  a4=$(cnt drive 5loopa once4); b4=$(cnt drive 5loopb once4); c4=$(cnt spin 5loopc once4)
  a5=$(cnt drive 5loopa once5); b5=$(cnt drive 5loopb once5); c5=$(cnt spin 5loopc once5)
  if [ $((a3 + b3)) -eq 0 ] || [ "$a4" -ne 0 ] || [ "$b4" -ne 0 ] || [ "$c4" -eq 0 ] || [ "$a5" -ne 0 ] || [ "$b5" -ne 0 ] || [ "$c5" -eq 0 ]; then
    echo "inlineonce4: score rejects drive loopa/loopb mode3=$a3/$b3 mode4=$a4/$b4 mode5=$a5/$b5, spin loopc mode4/5=$c4/$c5 (want one of first pair >0, 0, 0, 0, 0, >0)" >&2
    return 1
  fi
}

t_maskelimloop() {
  # PLIRON_WASM_MASKELIM: no `& 255` left on the bignum borrow carried
  # around `big_sub`'s limb loop (the mask fixpoint starts operators at 0
  # bits); with PLIRON_WASM_MASKELIM_OPT=0 the old fixpoint keeps some.
  command -v wasm-objdump >/dev/null || { echo "maskelimloop: no wasm-objdump, skipped" >&2; return 0; }
  local f n
  for f in opt old; do
    if [ $f = old ]; then o=0; else o=1; fi
    PLIRON_WASM_MASKELIM=1 PLIRON_WASM_MASKELIM_OPT=$o \
      rustc $BE --crate-type=lib --edition 2024 -O --target wasm32-unknown-unknown \
        --emit obj -o $out/maskelimloop_$f.o tests/maskelimloop/lib.rs || return 1
  done
  n_opt=$(wasm-objdump -d $out/maskelimloop_opt.o | awk '/<big_sub>:/{p=1} p' | grep -c 'i32.const 255' || true)
  n_old=$(wasm-objdump -d $out/maskelimloop_old.o | awk '/<big_sub>:/{p=1} p' | grep -c 'i32.const 255' || true)
  if [ "$n_opt" -ne 0 ] || [ "$n_old" -eq 0 ]; then
    echo "maskelimloop: & 255 in big_sub: $n_opt with the fix, $n_old without (want 0, >0)" >&2
    return 1
  fi
}

t_wasmv128() {
  # simd128 hygiene: constant-size memcpy/memset expand inline with scalar
  # chunks unless the module has the simd128 feature — a v128 memory op in a
  # module whose target_features section omits simd128 fails validation on
  # engines without it (and contradicts the guest's cfg!). With
  # `-Ctarget-feature=+simd128` the wide chunks must appear.
  command -v wasm-objdump >/dev/null || { echo "wasmv128: no wasm-objdump, skipped" >&2; return 0; }
  rustc $BE --crate-type=lib --edition 2024 -O --target wasm32-unknown-unknown \
    --emit obj -o $out/wasmv128_plain.o tests/wasmv128/lib.rs || return 1
  rustc $BE --crate-type=lib --edition 2024 -O --target wasm32-unknown-unknown \
    -Ctarget-feature=+simd128 \
    --emit obj -o $out/wasmv128_simd.o tests/wasmv128/lib.rs || return 1
  local n_plain n_simd
  n_plain=$(wasm-objdump -d $out/wasmv128_plain.o | grep -cE 'v128\.|i8x16\.|i16x8\.|i32x4\.|i64x2\.|f32x4\.|f64x2\.' || true)
  n_simd=$(wasm-objdump -d $out/wasmv128_simd.o | grep -cE 'v128\.|i8x16\.' || true)
  if [ "$n_plain" -ne 0 ] || [ "$n_simd" -eq 0 ]; then
    echo "wasmv128: v128 ops $n_plain without simd128, $n_simd with (want 0, >0)" >&2
    return 1
  fi
}

# r[verify iropt.ipo.datalog]
# r[verify iropt.ipo.nowrite]
# r[verify iropt.ipo.nocapture]
# r[verify iropt.ipo.nounwind]
# r[verify iropt.ipo.willreturn]
t_facts() {
  # Bottom-up summaries: the facts PLIRON_FACTS prints for tests/facts must
  # match the expectations in its comments, and the program must still run.
  PLIRON_NOUNWIND=1 PLIRON_FACTS=fx_ rustc $BE --edition 2021 -O -C codegen-units=1 tests/facts/main.rs -o $out/facts$exe 2> $out/facts.txt && $out/facts$exe
  sed -E 's/_RNvCs[A-Za-z0-9]+_4main[0-9]+//' $out/facts.txt > $out/facts.got
  local bad=0
  while read -r want; do
    grep -qxF "$want" $out/facts.got || { echo "facts: missing '$want'" >&2; bad=1; }
  done <<'EOF'
nocapture fx_stash: [1]
nocapture fx_launder: []
nocapture fx_poke: [0, 1]
nocapture fx_copy: [0, 1]
nocapture fx_slotbyte: [0, 1]
nocapture fx_sum: [0]
nocapture fx_second: [0]
nowrite fx_stash: None
nowrite fx_sum: Some(true)
nowrite fx_depth: Some(true)
nnret fx_second: true
nnret fx_maybe: false
retarg fx_second: Some(1)
nounwind fx_depth: true
willreturn fx_sum: true
willreturn fx_depth: false
willreturn fx_vread: false
EOF
  return $bad
}

# r[verify iropt.order]
# r[verify iropt.inline.eh]
t_invokeblk() {
  # Every invoke ends its block after each IR pass (domcheck's mid-invoke
  # check); the program must still run and unwind correctly.
  PLIRON_CHECK_DOM=1 PLIRON_TRACE=pliron::domcheck=error rustc $BE --edition 2021 -O -C codegen-units=1 tests/invokeblk/main.rs -o $out/invokeblk$exe 2> $out/invokeblk.log || { cat $out/invokeblk.log >&2; return 1; }
  if grep -q "domcheck after" $out/invokeblk.log; then grep "domcheck after" $out/invokeblk.log | head -3 >&2; return 1; fi
  # The domcheck above is the fix's coverage; the run needs catch_unwind,
  # which can't intercept stock-std SEH throws on Windows (see `unwind`).
  [[ -n "$exe" && -z "$seh" ]] && return 0
  $out/invokeblk$exe 2>/dev/null > $out/invokeblk.out
  printf 'drop 3\n12\ndrop 1000\ncaught true\n' | diff - $out/invokeblk.out
}

t_resumehoist() {
  # An inlined callee's resume (an invoke of the caller's pad) ends the
  # callee's locals, branch-local ones moved to the clone entry first;
  # every IR pass must still see defs dominate uses, and the caller's
  # locals its pad drops must survive (output matches stock rustc's).
  # DROPLIM=0: the test's ended-locals come from inlined drop glue.
  PLIRON_INLINE_DROPLIM=0 PLIRON_SM_MARKFLOW=1 PLIRON_SLOTMERGE_MARK=1 PLIRON_INLINE_RESUME_DOM=1 PLIRON_INLINE_RESUME_HOIST=1 PLIRON_INLINE_RESUME_INFO=caller PLIRON_CHECK_DOM=1 PLIRON_TRACE=pliron::domcheck=error rustc $BE --edition 2021 -O tests/resumehoist/main.rs -o $out/resumehoist$exe 2> $out/resumehoist.log || { cat $out/resumehoist.log >&2; return 1; }
  if grep -q "domcheck after" $out/resumehoist.log; then grep "domcheck after" $out/resumehoist.log | head -3 >&2; return 1; fi
  grep -q "hoisted=[1-9]" $out/resumehoist.log || { echo "resumehoist: nothing hoisted" >&2; grep inline-resume $out/resumehoist.log >&2; return 1; }
  [[ -n "$exe" ]] && return 0
  $out/resumehoist$exe 2>/dev/null | diff --strip-trailing-cr - tests/resumehoist/expected.out
}

# r[verify iropt.inline.recursion]
t_inlinerec() {
  # A big single-caller helper stays a call from a recursive visitor
  # (PLIRON_INLINE_RECSTACK: every recursion level would carry its frame);
  # output matches stock rustc's. RECSELF=0: the self-recursive-caller
  # clause is what keeps it a call under the default flip — this stanza
  # exercises that clause's off-path (the on-path is inlinerecself's).
  PLIRON_INLINE_RECSELF=0 PLIRON_INLINE_RECSTACK=1 PLIRON_TRACE=pliron::inline=debug rustc $BE --edition 2021 -O tests/inlinerec/main.rs -o $out/inlinerec$exe 2> $out/inlinerec.log || { tail -20 $out/inlinerec.log >&2; return 1; }
  if grep -qE '5check: n=[0-9]+ .*accept' $out/inlinerec.log; then echo "inlinerec: check inlined into the recursive visit" >&2; return 1; fi
  $out/inlinerec$exe | diff --strip-trailing-cr - tests/inlinerec/expected.out
}

# r[verify iropt.inline.recself]
t_inlinerecself() {
  # PLIRON_INLINE_RECSELF (opt-in): the single-caller bonus may fire into a
  # *self*-recursive caller — regex's `Compiler::fill` (a lone Hole::Many
  # self-loop) taking `MaybeInst::fill` out of line for ~48 insns a call.
  # The mutual-cycle clause of RECSTACK is untouched (`inlinerec` keeps its
  # helper a call). Output matches stock rustc's either way.
  local f n_on
  for f in off on; do
    rm -f $out/inlinerecself_$f.log
    local k=0
    [ $f = on ] && k=1
    PLIRON_INLINE_TWOPASS=0 PLIRON_INLINE_RECSELF=$k PLIRON_TRACE=pliron::inline=debug rustc $BE --edition 2021 -O tests/inlinerecself/main.rs -o $out/inlinerecself_$f$exe 2> $out/inlinerecself_$f.log || { tail -20 $out/inlinerecself_$f.log >&2; return 1; }
    $out/inlinerecself_$f$exe | diff --strip-trailing-cr - tests/inlinerecself/expected.out || return 1
  done
  grep -aqE ' -> .*5patch: n=[0-9]+ .*reject \(score\)' $out/inlinerecself_off.log || { echo "inlinerecself: patch inlined even without the knob" >&2; return 1; }
  n_on=$(grep -acE ' -> .*5patch: n=[0-9]+ .*accept' $out/inlinerecself_on.log)
  [ "$n_on" -ge 1 ] || { echo "inlinerecself: patch stayed a call under PLIRON_INLINE_RECSELF=1" >&2; return 1; }
}

t_inlinerecx() {
  # A caller outside a derived-Clone cycle enters the cycle once
  # (PLIRON_INLINE_RECX): the sites cloned out of that inline stay calls
  # (66 sites into `defaulted` without the rule, 2 with it); output
  # matches stock rustc's.
  # Pin the historical DROPLIM=64 cap (as in partslotgep/leantp after fd31d191)
  # so `defaulted` keeps reaching the `rec-chain` rejection instead of rejecting
  # on `score` under DROPLIM=256.
  PLIRON_INLINE_DROPLIM=64 PLIRON_INLINE_TWOPASS=0 PLIRON_INLINE_RECX=1 PLIRON_TRACE=pliron::inline=debug rustc $BE --edition 2021 -O tests/inlinerecx/main.rs -o $out/inlinerecx$exe 2> $out/inlinerecx.log || { tail -20 $out/inlinerecx.log >&2; return 1; }
  local n; n=$(grep -acE '9defaulted.* -> .*: accept' $out/inlinerecx.log)
  if [ "$n" -gt 8 ]; then echo "inlinerecx: $n sites inlined into defaulted, the clone cycle was unrolled" >&2; return 1; fi
  # On Windows the same sites are rejected earlier (score/ineligible)
  # before rec-chain is consulted; the accept-count check above still
  # proves the cycle is not unrolled.
  [[ -n "$exe" ]] || grep -aqE '9defaulted.* -> .*reject \(rec-chain\)' $out/inlinerecx.log || { echo "inlinerecx: no rec-chain rejection in defaulted" >&2; return 1; }
  $out/inlinerecx$exe | diff --strip-trailing-cr - tests/inlinerecx/expected.out
}

t_mcrdwrap() {
  # memcpyopt: one temporary feeds two `String::new()` values, the first
  # built before a loop and appended to in it, the second built in the
  # loop. Forwarding the first copy rebased the temporary onto the outer
  # string, so from the second iteration on the inner one started as a
  # copy of it: two owners of one heap block, an abort in the allocator
  # (dsa `emit_shrink`, 2026-11-16; this program aborted the same way on
  # defaults). The wrap scan of post-copy readers must refuse that
  # forward here (if it has nothing to refuse, the program no longer
  # tests the rule), and the output matches stock rustc's.
  PLIRON_TRACE=pliron::memcpyopt=debug rustc $BE --edition 2021 -O tests/mcrdwrap/main.rs -o $out/mcrdwrap$exe 2> $out/mcrdwrap.log || { tail -20 $out/mcrdwrap.log >&2; return 1; }
  grep -aq 'dst changed on a route from the copy to a post-copy read' $out/mcrdwrap.log || { echo "mcrdwrap: the reader wrap scan refused no forward" >&2; return 1; }
  $out/mcrdwrap$exe | diff --strip-trailing-cr - tests/mcrdwrap/expected.out
}

# r[verify par.facts.thin-claim]
t_xfactsplugin() {
  # Two-phase facts must not hold modules when rustc skips the thin step
  # (-Clinker-plugin-lto, as cargo passes to an lto=true build's deps):
  # held modules were written as empty objects and the archive failed.
  PLIRON_XFACTS_ALL=1 rustc $BE --edition 2021 -O -C codegen-units=4 -C linker-plugin-lto --crate-type rlib tests/xfactsplugin/lib.rs -o $out/libxfactsplugin.rlib || return 1
  # Cross-crate `-Clto=thin` (cargo's lto = "thin") falls back to fat LTO
  # instead of the fatal "cross-crate ThinLTO is not supported".
  PLIRON_XFACTS_ALL=1 rustc $BE --edition 2021 -O -C codegen-units=4 --crate-type rlib --crate-name xfactsplugin tests/xfactsplugin/lib.rs -o $out/libxfactsplugin2.rlib || return 1
  # windows-msvc has no relocatable (-r) link, so fat/thin LTO is
  # unsupported there — the fallback leg only exists elsewhere.
  [[ -n "$exe" ]] && return 0
  PLIRON_XFACTS_ALL=1 rustc $BE --edition 2021 -O -C lto=thin tests/xfactsplugin/main.rs --extern xfactsplugin=$out/libxfactsplugin2.rlib -o $out/xfactsplugin$exe 2> $out/xfactsplugin.log || { cat $out/xfactsplugin.log >&2; return 1; }
  $out/xfactsplugin$exe | diff --strip-trailing-cr - tests/xfactsplugin/expected.out
}

# r[verify iropt.inline.dead]
# r[verify par.xcgu.deadfree]
t_deadfree() {
  # PLIRON_DEADFREE frees dead local bodies (xcgu copies inlining used
  # up) during inlining instead of emitting them unoptimized: the program
  # must still link (a missed caller fails lowering loudly) and print
  # what stock rustc's build prints; something must actually be freed.
  rustc --edition 2024 -O -C codegen-units=8 tests/std/main.rs -o $out/deadfree-stock$exe || return 1
  PLIRON_DEADFREE=1 PLIRON_TRACE=pliron::stats=info rustc $BE --edition 2024 -O -C codegen-units=8 tests/std/main.rs -o $out/deadfree$exe 2> $out/deadfree.log || { grep -E "error|panicked" $out/deadfree.log | head -5 >&2; return 1; }
  grep -q "deadfree .*inliner freed" $out/deadfree.log || { echo "deadfree: nothing freed" >&2; return 1; }
  [[ -n "$exe" ]] && return 0
  local tid="s/thread '([^']+)' \([0-9]+\)/thread '\1'/"
  diff <($out/deadfree-stock$exe 2>&1 | sed -E "$tid") <($out/deadfree$exe 2>&1 | sed -E "$tid")
}

# r[verify par.mem.lowerfree]
# r[verify par.det.throttle]
# r[verify verify.stanza.off-side]
t_lowerfree() {
  # PLIRON_LOWERFREE drops each CGU's pliron Context once phase (A) has
  # lowered it (and compiled jobs' CLIF bodies); PLIRON_JEARENA moves the
  # backend's threads to immediately-purging jemalloc arenas. Both only
  # free: every CGU object must be byte-identical to the kill-switch-off
  # build (`=0`; both are default-on), the program must print what stock
  # rustc's build prints, and the Context must actually go (a late reader
  # panics: "used after LOWERFREE released it").
  local f
  rm -rf $out/lowerfree-off $out/lowerfree-on
  PLIRON_LOWERFREE=0 PLIRON_JEARENA=0 rustc $BE --edition 2024 -O -C codegen-units=8 --emit obj --out-dir $out/lowerfree-off tests/std/main.rs || return 1
  PLIRON_TRACE=pliron::stats=info rustc $BE --edition 2024 -O -C codegen-units=8 --emit obj --out-dir $out/lowerfree-on tests/std/main.rs 2> $out/lowerfree.log || { grep -E "error|panicked" $out/lowerfree.log | head -5 >&2; return 1; }
  grep -q "lowerfree .*Context released" $out/lowerfree.log || { echo "lowerfree: nothing released" >&2; return 1; }
  for f in $out/lowerfree-off/*.o; do
    cmp $f $out/lowerfree-on/${f##*/} || { echo "lowerfree: ${f##*/} differs from the flags-off build" >&2; return 1; }
  done
  # PLIRON_LOWERFREE_DBG: a -g build releases the Context too, having taken
  # the variables' constant pieces and stack slots first; the objects
  # (DWARF included) must not change.
  rm -rf $out/lowerfree-goff $out/lowerfree-gon
  PLIRON_LOWERFREE_DBG=0 rustc $BE --edition 2024 -O -g -C codegen-units=8 --emit obj --out-dir $out/lowerfree-goff tests/std/main.rs || return 1
  PLIRON_LOWERFREE_DBG=1 PLIRON_TRACE=pliron::stats=info rustc $BE --edition 2024 -O -g -C codegen-units=8 --emit obj --out-dir $out/lowerfree-gon tests/std/main.rs 2> $out/lowerfree-g.log || { grep -E "error|panicked" $out/lowerfree-g.log | head -5 >&2; return 1; }
  grep -q "lowerfree .*Context released" $out/lowerfree-g.log || { echo "lowerfree -g: nothing released" >&2; return 1; }
  for f in $out/lowerfree-goff/*.o; do
    cmp $f $out/lowerfree-gon/${f##*/} || { echo "lowerfree -g: ${f##*/} differs under PLIRON_LOWERFREE_DBG=1" >&2; return 1; }
  done
  rustc $BE --edition 2024 -O -C codegen-units=8 tests/std/main.rs -o $out/lowerfree$exe || return 1
  [[ -n "$exe" ]] && return 0
  rustc --edition 2024 -O -C codegen-units=8 tests/std/main.rs -o $out/lowerfree-stock$exe || return 1
  local tid="s/thread '([^']+)' \([0-9]+\)/thread '\1'/"
  diff <($out/lowerfree-stock$exe 2>&1 | sed -E "$tid") <($out/lowerfree$exe 2>&1 | sed -E "$tid")
}

t_codecache() {
  # PLIRON_CODECACHE: the step cache's compile tier replays a function's
  # stored machine code when its final CLIF, ISA, PLIRON_* environment and
  # thread state are those of the stored compile. The objects of a cold
  # build with it, of a warm rebuild that replays every compile, and of a
  # -g pair must be byte-identical to the tier-off build's; the warm build
  # must replay (no compile); and PLIRON_CODECACHE_CHECK=1 compiles on each
  # hit and panics if a stored entry differs from the fresh compile. Leg
  # twins: below. Every build sets PLIRON_CGUCACHE=0: a CGU replay would
  # leave the compile tier nothing to do.
  local f d
  for g in "" "-g"; do
    d=$out/codecache$g
    rm -rf $d && mkdir -p $d
    PLIRON_CGUCACHE=0 PLIRON_CACHE_DIR=$d/off-cache rustc $BE --edition 2024 -O $g -C codegen-units=8 --emit obj --out-dir $d/off tests/std/main.rs || return 1
    PLIRON_CGUCACHE=0 PLIRON_CODECACHE=1 PLIRON_CACHE_DIR=$d/cache rustc $BE --edition 2024 -O $g -C codegen-units=8 --emit obj --out-dir $d/cold tests/std/main.rs || return 1
    PLIRON_CGUCACHE=0 PLIRON_CODECACHE=1 PLIRON_CACHE_DIR=$d/cache PLIRON_TRACE_FILE=$d/warm.trace rustc $BE --edition 2024 -O $g -C codegen-units=8 --emit obj --out-dir $d/warm tests/std/main.rs || return 1
    PLIRON_CGUCACHE=0 PLIRON_CODECACHE=1 PLIRON_CODECACHE_CHECK=1 PLIRON_CACHE_DIR=$d/cache rustc $BE --edition 2024 -O $g -C codegen-units=8 --emit obj --out-dir $d/check tests/std/main.rs 2> $d/check.log || { grep -E "error|panicked|codecache" $d/check.log | head -5 >&2; return 1; }
    grep -q " codecache-hit " $d/warm.trace || { echo "codecache$g: the warm build replayed nothing" >&2; return 1; }
    ! grep -q " codecache-miss " $d/warm.trace || { echo "codecache$g: the warm build compiled $(grep -c ' codecache-miss ' $d/warm.trace) functions" >&2; return 1; }
    for f in $d/off/*.o; do
      for v in cold warm check; do
        cmp $f $d/$v/${f##*/} || { echo "codecache$g: ${f##*/} differs in the $v build" >&2; return 1; }
      done
    done
  done
  # Leg twins (tests/codecache): two instances with identical CLIF and one
  # stack slot, which MERGEFN aliases. Serial lowering on an empty cache,
  # so the second replays the entry the first stored within one build: the
  # merge must survive the replay (the merge key once printed the replayed
  # frame layout differently, and cold rg builds varied with which twin
  # won the race).
  d=$out/codecache-twins
  rm -rf $d && mkdir -p $d
  PLIRON_PAR=1 PLIRON_CGUCACHE=0 PLIRON_CACHE_DIR=$d/off-cache rustc $BE --edition 2024 -O -C codegen-units=1 --emit obj --out-dir $d/off tests/codecache/main.rs || return 1
  PLIRON_PAR=1 PLIRON_CGUCACHE=0 PLIRON_CODECACHE=1 PLIRON_CACHE_DIR=$d/cache PLIRON_TRACE_FILE=$d/cold.trace rustc $BE --edition 2024 -O -C codegen-units=1 --emit obj --out-dir $d/cold tests/codecache/main.rs || return 1
  grep -q " codecache-hit .*mix" $d/cold.trace || { echo "codecache-twins: no twin replayed within the cold build" >&2; return 1; }
  cmp $d/off/main.o $d/cold/main.o || { echo "codecache-twins: a replayed twin changed the object (MERGEFN)" >&2; return 1; }
}

t_cgucache() {
  # PLIRON_CGUCACHE: the CGU tier replays a CGU's IR passes and lowering
  # (cgucache.rs). Leg `pool` (tests/cgucache, 16 CGUs requested so `a` and `b` stay apart, the job pool): a
  # cold build, a warm rebuild that hits every CGU, an edit that makes
  # `a::f` write the static its callers read around the call (its `nowrite`
  # fact goes), and PLIRON_CGUCACHE_CHECK=1 (recompute every hit and
  # compare) on the edit; each binary must equal the tier-off build of the
  # same source and print what it should. Leg `poolx`: the same with
  # PLIRON_XCGU=0 PLIRON_REPART=0, so the callers know `a::f` only by the facts they adopt
  # (copies put the edit in their IR, the repartitioner moves them next to it). Leg `chunk` (tests/std chunked
  # into two serial chunks): the same over an edit to `main`. Leg `chunks`:
  # `chunk` in three chunks under PLIRON_REPART_STABLE=1 (the
  # repartitioner's stable plan). Then the
  # stanza proves it would see a key gap: under
  # PLIRON_UNSAFE_CGUCACHE_NOIR=1 (key A without the IR) and
  # PLIRON_UNSAFE_CGUCACHE_NODIGEST=1 (key B without the adopted facts) the
  # edited build must come out stale, and the oracle must panic on it.
  local d leg src cg ed want0 want1 n
  local -a E
  for leg in pool poolx chunk chunks; do
    d=$out/cgucache-$leg
    rm -rf $d && mkdir -p $d
    case $leg in
      pool) src=tests/cgucache/main.rs; cg=16; E=(); ed='s|// EDIT_WRITE|unsafe { S += 1 }|' ;;
      poolx) src=tests/cgucache/main.rs; cg=16; E=(PLIRON_XCGU=0 PLIRON_REPART=0); ed='s|// EDIT_WRITE|unsafe { S += 1 }|' ;;
      chunk) src=tests/std/main.rs; cg=1; E=(PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=2); ed='s|(1..=10).map|(1..=11).map|' ;;
      chunks) src=tests/std/main.rs; cg=1; E=(PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=3 PLIRON_REPART_STABLE=1); ed='s|(1..=10).map|(1..=11).map|' ;;
    esac
    cp $src $d/m.rs
    # cc_build NAME CACHE [K=V..]: $d/m.rs -> $d/NAME/m, log $d/NAME.log.
    cc_build() {
      local n=$1 c=$2; shift 2
      env ${E[@]+"${E[@]}"} PLIRON_CACHE_DIR=$d/$c PLIRON_TRACE=pliron::cgucache "$@" \
        rustc $BE --edition 2024 -O -C codegen-units=$cg -o $d/$n/m $d/m.rs 2> $d/$n.log
    }
    cc_stat() { grep -o "cgucache hitsA=.*" $d/$1.log | tail -1; }
    for n in off0 cold0 warm0 off1 warm1 check1 nr0 nr1 nrchk nd0 nd1 ndchk; do mkdir -p $d/$n; done
    cc_build off0 offcache PLIRON_CGUCACHE=0 || return 1
    cc_build cold0 cache PLIRON_CGUCACHE=1 || return 1
    cc_build warm0 cache PLIRON_CGUCACHE=1 || return 1
    want0=$($d/off0/m 2>/dev/null | tr '\n' ' ')
    cc_stat warm0 | grep -q "misses=0 bypassed=0" && ! cc_stat warm0 | grep -q "hitsB=0 " \
      || { echo "cgucache-$leg: the warm build did not replay every CGU: $(cc_stat warm0)" >&2; return 1; }
    sed -i.bak "$ed" $d/m.rs
    cc_build off1 offcache PLIRON_CGUCACHE=0 || return 1
    cc_build warm1 cache PLIRON_CGUCACHE=1 || return 1
    cc_build check1 cache PLIRON_CGUCACHE=1 PLIRON_CGUCACHE_CHECK=1 || { grep -E "panicked|CGUCACHE" $d/check1.log | head -3 >&2; return 1; }
    want1=$($d/off1/m 2>/dev/null | tr '\n' ' ')
    [ "$want0" != "$want1" ] || { echo "cgucache-$leg: the edit changed nothing the program prints" >&2; return 1; }
    cc_stat warm1 | grep -q "misses=0 " && { echo "cgucache-$leg: the edited build missed nothing: $(cc_stat warm1)" >&2; return 1; }
    cc_stat check1 | grep -q "checked=0" && { echo "cgucache-$leg: the oracle compared nothing" >&2; return 1; }
    for n in cold0 warm0; do cmp -s $d/off0/m $d/$n/m || { echo "cgucache-$leg: the $n binary differs from the tier-off build" >&2; return 1; }; done
    for n in warm1 check1; do cmp -s $d/off1/m $d/$n/m || { echo "cgucache-$leg: the $n binary differs from the tier-off build" >&2; return 1; }; done
    [ "$($d/warm1/m 2>/dev/null | tr '\n' ' ')" = "$want1" ] || { echo "cgucache-$leg: the edited warm build printed the wrong thing" >&2; return 1; }
    # Sensitivity: a broken key must show up as a stale binary and an oracle panic.
    cp $src $d/m.rs
    cc_build nr0 ucache-nr PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NOIR=1 || return 1
    sed -i.bak "$ed" $d/m.rs
    cc_build nr1 ucache-nr PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NOIR=1 # a stale CGU may not even link
    ! cmp -s $d/off1/m $d/nr1/m || { echo "cgucache-$leg: without the IR in key A the edited build still came out right: the stanza cannot see a key gap" >&2; return 1; }
    if cc_build nrchk ucache-nr PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NOIR=1 PLIRON_CGUCACHE_CHECK=1; then
      echo "cgucache-$leg: the oracle did not panic on a stale entry" >&2; return 1
    fi
    [ $leg = poolx ] || continue
    cp $src $d/m.rs
    cc_build nd0 ucache-nd PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NODIGEST=1 || return 1
    sed -i.bak "$ed" $d/m.rs
    cc_build nd1 ucache-nd PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NODIGEST=1
    [ "$($d/nd1/m 2>/dev/null | tr '\n' ' ')" != "$want1" ] || { echo "cgucache-$leg: without the adopted facts in key B the edited build still ran right: the stanza cannot see a digest gap" >&2; return 1; }
    if cc_build ndchk ucache-nd PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NODIGEST=1 PLIRON_CGUCACHE_CHECK=1; then
      echo "cgucache-$leg: the oracle did not panic on a stale key B" >&2; return 1
    fi
  done
  # Leg `rlib`: default-on PLIRON_CGUCACHE_RLIB on a `--crate-type rlib`
  # build (bitcode_needed sets st.lto_payload). Warm build hits every CGU,
  # edited build misses at least one, CHECK=1 compares every hit, every
  # libm.rlib matches the tier-off build byte-for-byte, and NOIR=1 catches
  # a stale rlib.
  d=$out/cgucache-rlib
  rm -rf $d && mkdir -p $d
  cp tests/cgucache/main.rs $d/m.rs
  ccr_build() {
    local n=$1 c=$2; shift 2
    env PLIRON_CACHE_DIR=$d/$c PLIRON_TRACE=pliron::cgucache "$@" \
      rustc $BE --edition 2024 -O --crate-type rlib -C codegen-units=16 --out-dir $d/$n $d/m.rs 2> $d/$n.log
  }
  ccr_stat() { grep -o "cgucache hitsA=.*" $d/$1.log | tail -1; }
  for n in off0 cold0 warm0 off1 warm1 check1 nr0 nr1 nrchk; do mkdir -p $d/$n; done
  ccr_build off0 offcache PLIRON_CGUCACHE=0 || return 1
  ccr_build cold0 cache PLIRON_CGUCACHE=1 || return 1
  ccr_build warm0 cache PLIRON_CGUCACHE=1 || return 1
  ccr_stat warm0 | grep -q "misses=0 bypassed=0" && ! ccr_stat warm0 | grep -q "hitsB=0 " \
    || { echo "cgucache-rlib: the warm build did not replay every CGU: $(ccr_stat warm0)" >&2; return 1; }
  sed -i.bak 's|// EDIT_WRITE|unsafe { S += 1 }|' $d/m.rs
  ccr_build off1 offcache PLIRON_CGUCACHE=0 || return 1
  ccr_build warm1 cache PLIRON_CGUCACHE=1 || return 1
  ccr_build check1 cache PLIRON_CGUCACHE=1 PLIRON_CGUCACHE_CHECK=1 || { grep -E "panicked|CGUCACHE" $d/check1.log | head -3 >&2; return 1; }
  ! cmp -s $d/off0/libm.rlib $d/off1/libm.rlib || { echo "cgucache-rlib: the edit changed nothing in libm.rlib" >&2; return 1; }
  ccr_stat warm1 | grep -q "misses=0 " && { echo "cgucache-rlib: the edited build missed nothing: $(ccr_stat warm1)" >&2; return 1; }
  ccr_stat check1 | grep -q "checked=0" && { echo "cgucache-rlib: the oracle compared nothing" >&2; return 1; }
  for n in cold0 warm0; do cmp -s $d/off0/libm.rlib $d/$n/libm.rlib || { echo "cgucache-rlib: $n libm.rlib differs from tier-off" >&2; return 1; }; done
  for n in warm1 check1; do cmp -s $d/off1/libm.rlib $d/$n/libm.rlib || { echo "cgucache-rlib: $n libm.rlib differs from tier-off" >&2; return 1; }; done
  cp tests/cgucache/main.rs $d/m.rs
  ccr_build nr0 ucache-nr PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NOIR=1 || return 1
  sed -i.bak 's|// EDIT_WRITE|unsafe { S += 1 }|' $d/m.rs
  ccr_build nr1 ucache-nr PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NOIR=1 || return 1
  ! cmp -s $d/off1/libm.rlib $d/nr1/libm.rlib || { echo "cgucache-rlib: without the IR in key A the edited rlib still matched" >&2; return 1; }
  if ccr_build nrchk ucache-nr PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NOIR=1 PLIRON_CGUCACHE_CHECK=1; then
    echo "cgucache-rlib: the oracle did not panic on a stale rlib entry" >&2; return 1
  fi
  # Leg `shimlate`: the chunked path under PLIRON_TEST_SHIM_LATE=1 (the
  # allocator shim's pool job publishes its facts only after a chunk has).
  # Chunks numbered from 0 shared ordinal 0 with the shim, so a late shim
  # overwrote chunk0's facts and chunk1 adopted the shim's: a compile that
  # followed thread timing, and under the tier a key B miss (the flake of
  # 2026-12-25) or an entry stored under a digest its adopt did not read.
  # The late build must equal the default one, chunk by chunk import counts
  # included, and the shim must really have published after chunk0.
  d=$out/cgucache-shimlate
  rm -rf $d && mkdir -p $d/base $d/late
  local v
  for v in base late; do
    env $([ $v = late ] && echo PLIRON_TEST_SHIM_LATE=1) PLIRON_CGUCACHE=0 PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=3 \
      PLIRON_REPART_STABLE=1 PLIRON_TRACE=pliron::stats \
      rustc $BE --edition 2024 -O -C codegen-units=1 -o $d/$v/m tests/std/main.rs 2> $d/$v.log || return 1
    grep -oE "xfacts [^ ]*chunk[0-9]+: imported [0-9]+" $d/$v.log | sort > $d/$v.imp
  done
  grep -nE "xfacts (: |[^ ]*chunk0: )published" $d/late.log | head -1 | grep -q chunk0 \
    || { echo "cgucache-shimlate: the shim published ahead of chunk0: the hook did not hold it" >&2; return 1; }
  [ -s $d/base.imp ] && cmp -s $d/base.imp $d/late.imp \
    || { echo "cgucache-shimlate: a late shim changed what the chunks adopt: $(paste -d' ' $d/base.imp $d/late.imp | tr '\n' ';')" >&2; return 1; }
  cmp -s $d/base/m $d/late/m || { echo "cgucache-shimlate: a late shim changed the binary" >&2; return 1; }
  # Leg `g`: -g (16 CGUs, the pool). Edit 1 renames `a::f`'s parameter
  # (`x` -> `xx`): only DWARF changes (a name and columns). Edit 2 puts a
  # blank line on top, which moves every line. After each, every CGU
  # object (kept by a linker wrapper: -C save-temps asks for bitcode,
  # which the tier bypasses) must equal the tier-off build's, and the
  # oracle must pass. Under PLIRON_UNSAFE_CGUCACHE_NODBG=1 (no debug info
  # in the keys) edit 1 must come out stale and the oracle panic.
  d=$out/cgucache-g
  rm -rf $d && mkdir -p $d
  cp tests/cgucache/main.rs $d/m.rs
  local ed1='s|pub fn f(x: u32)|pub fn f(xx: u32)|; s|let mut s = x;|let mut s = xx;|; s|for i in 0..x % 7|for i in 0..xx % 7|'
  printf '%s\n' '#!/bin/sh' 'for a in "$@"; do case $a in *-cgu.*.rcgu.o) cp "$a" "$CCG_KEEP/" || exit 1;; esac; done' 'exec cc "$@"' > $d/wrap-cc
  chmod +x $d/wrap-cc
  ccg() {
    local n=$1 c=$2; shift 2
    rm -rf $d/$n && mkdir -p $d/$n/o
    env CCG_KEEP=$d/$n/o PLIRON_CACHE_DIR=$d/$c PLIRON_TRACE=pliron::cgucache "$@" \
      rustc $BE --edition 2024 -O ${CCG_G:--g} -C codegen-units=16 -C linker=$d/wrap-cc -o $d/$n/m $d/m.rs 2> $d/$n.log
  }
  ccg_objs() { (cd $d/$1/o && for f in m.m.*-cgu.*.rcgu.o; do echo "$f $(cksum < $f)"; done); }
  ccg_stat() { grep -o "cgucache hitsA=.*" $d/$1.log | tail -1; }
  ccg off0 offcache PLIRON_CGUCACHE=0 || return 1
  ccg cold0 cache PLIRON_CGUCACHE=1 || return 1
  ccg warm0 cache PLIRON_CGUCACHE=1 || return 1
  ccg_stat warm0 | grep -q "misses=0 bypassed=0" && ! ccg_stat warm0 | grep -q "hitsB=0 " \
    || { echo "cgucache-g: the warm -g build did not replay every CGU: $(ccg_stat warm0)" >&2; return 1; }
  for n in cold0 warm0; do [ "$(ccg_objs off0)" = "$(ccg_objs $n)" ] || { echo "cgucache-g: the $n objects differ from the tier-off build" >&2; return 1; }; done
  local e prev=off0
  for e in 1 2; do
    if [ $e = 1 ]; then sed -i.bak "$ed1" $d/m.rs; else perl -0pi -e 's/^/\n/' $d/m.rs; fi
    ccg off$e offcache PLIRON_CGUCACHE=0 || return 1
    ccg warm$e cache PLIRON_CGUCACHE=1 || return 1
    ccg check$e cache PLIRON_CGUCACHE=1 PLIRON_CGUCACHE_CHECK=1 || { grep -E "panicked|CGUCACHE" $d/check$e.log | head -3 >&2; return 1; }
    [ "$(ccg_objs $prev)" != "$(ccg_objs off$e)" ] || { echo "cgucache-g: edit $e changed no object" >&2; return 1; }
    ccg_stat warm$e | grep -q "misses=0 " && { echo "cgucache-g: the build after edit $e missed nothing: $(ccg_stat warm$e)" >&2; return 1; }
    ccg_stat check$e | grep -q "checked=0" && { echo "cgucache-g: the oracle compared nothing after edit $e" >&2; return 1; }
    for n in warm$e check$e; do [ "$(ccg_objs off$e)" = "$(ccg_objs $n)" ] || { echo "cgucache-g: the $n objects differ from the tier-off build" >&2; return 1; }; done
    prev=off$e
  done
  cp tests/cgucache/main.rs $d/m.rs
  ccg nb0 ucache-nb PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NODBG=1 || return 1
  sed -i.bak "$ed1" $d/m.rs
  ccg nb1 ucache-nb PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NODBG=1 || return 1
  [ "$(ccg_objs off1)" != "$(ccg_objs nb1)" ] || { echo "cgucache-g: without debug info in the keys the edited build still came out right: the leg cannot see a key gap" >&2; return 1; }
  if ccg nbchk ucache-nb PLIRON_CGUCACHE=1 PLIRON_UNSAFE_CGUCACHE_NODBG=1 PLIRON_CGUCACHE_CHECK=1; then
    echo "cgucache-g: the oracle did not panic on stale debug info" >&2; return 1
  fi
  # Leg `slrank`: the whole-pipeline cache keyed on source locations by
  # rank (PLIRON_PIPECACHE_SLRANK=1), CGU tier off. A statement added to
  # `a::f` gives it new locations and renumbers those of the functions
  # after it; the warm build must equal a cold one and replay more
  # functions than the same build keyed on absolute ids. Line tables only:
  # with variables (-g) a function carries value labels and skips the
  # whole-pipeline cache.
  local CCG_G="-C debuginfo=1"
  cp tests/cgucache/main.rs $d/m.rs
  ccg sloff0 slocache PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=0 || return 1
  ccg sla0 slacache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_SLRANK=0 || return 1
  ccg slr0 slrcache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_SLRANK=1 || return 1
  perl -0pi -e 's|// EDIT_WRITE|// EDIT_WRITE\n        let x = std::hint::black_box(x);|' $d/m.rs
  ccg sloff slocache PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=0 || return 1
  ccg sla1 slacache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_SLRANK=0 PLIRON_TRACE=pliron::stepcache || return 1
  ccg slr1 slrcache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_SLRANK=1 PLIRON_TRACE=pliron::stepcache || return 1
  [ "$(ccg_objs sloff0)" != "$(ccg_objs sloff)" ] || { echo "cgucache-slrank: the edit changed no object" >&2; return 1; }
  for n in sla1 slr1; do [ "$(ccg_objs sloff)" = "$(ccg_objs $n)" ] || { echo "cgucache-slrank: the $n objects differ from the uncached build" >&2; return 1; }; done
  local ha hr
  ha=$(grep -c "stepcache .*pipe-hit" $d/sla1.log); hr=$(grep -c "stepcache .*pipe-hit" $d/slr1.log)
  echo "cgucache-slrank: pipe hits after the edit: absolute $ha, by rank $hr"
  [ "$hr" -gt "$ha" ] || { echo "cgucache-slrank: keys by rank replayed no more than absolute keys ($hr vs $ha)" >&2; return 1; }
  # Leg `labrank`: the same at -Cdebuginfo=2, where functions carry value
  # labels and variable slot keys (PLIRON_PIPECACHE_LABRANK=1: by rank;
  # =0: such functions skip the whole-pipeline cache). The warm build after
  # the edit must equal a cold one and replay more functions than =0.
  CCG_G="-C debuginfo=2"
  cp tests/cgucache/main.rs $d/m.rs
  ccg lboff0 lbocache PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=0 || return 1
  ccg lbn0 lbncache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_LABRANK=0 || return 1
  ccg lbr0 lbrcache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_LABRANK=1 || return 1
  for n in lbn0 lbr0; do [ "$(ccg_objs lboff0)" = "$(ccg_objs $n)" ] || { echo "cgucache-labrank: the cold $n objects differ from the uncached build" >&2; return 1; }; done
  perl -0pi -e 's|// EDIT_WRITE|// EDIT_WRITE\n        let x = std::hint::black_box(x);|' $d/m.rs
  ccg lboff lbocache PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=0 || return 1
  ccg lbn1 lbncache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_LABRANK=0 PLIRON_TRACE=pliron::stepcache || return 1
  ccg lbr1 lbrcache PLIRON_CGUCACHE=0 PLIRON_PIPECACHE_LABRANK=1 PLIRON_TRACE=pliron::stepcache || return 1
  [ "$(ccg_objs lboff0)" != "$(ccg_objs lboff)" ] || { echo "cgucache-labrank: the edit changed no object" >&2; return 1; }
  for n in lbn1 lbr1; do [ "$(ccg_objs lboff)" = "$(ccg_objs $n)" ] || { echo "cgucache-labrank: the $n objects differ from the uncached build" >&2; return 1; }; done
  ha=$(grep -c "stepcache .*pipe-hit" $d/lbn1.log); hr=$(grep -c "stepcache .*pipe-hit" $d/lbr1.log)
  echo "cgucache-labrank: pipe hits after the edit: labelled skipped $ha, by rank $hr"
  [ "$hr" -gt "$ha" ] || { echo "cgucache-labrank: label ranks replayed no more than skipping ($hr vs $ha)" >&2; return 1; }
}

t_incrxfacts() {
  # An optimized -Cincremental build, then two rebuilds after edits to one
  # function, so rustc reuses the other CGUs' objects. Incremental builds
  # stay out of the xfacts merge (cgupool.rs, CrateCfg::new): a reused
  # object's adopted facts are not dep-graph inputs, and a stage-B job
  # parked on a reused CGU's ordinal, which never submits (the rebuild
  # hung). Each build has a 120 s watchdog; the edited panic must still run
  # the caller's drop.
  local d=$out/incrxfacts r
  rm -rf $d && mkdir -p $d
  cp tests/incrxfacts/main.rs $d/m.rs
  for step in base mul panic; do
    case $step in
      mul) sed -i.bak 's/wrapping_mul(31)/wrapping_mul(37)/' $d/m.rs ;;
      panic) sed -i.bak 's|// EDIT_PANIC|if x == 7 { panic!("boom") }|' $d/m.rs ;;
    esac
    perl -e 'alarm 120; exec @ARGV' rustc $BE --edition 2024 -O -C incremental=$d/inc -o $d/m $d/m.rs || { echo "incrxfacts: the $step build failed or hung (rc $?)" >&2; return 1; }
    r=$($d/m 2>/dev/null | tr '\n' ' ')
    case $step in
      panic) [ "$r" = "drop G result false " ] ;;
      *) [ "$r" = "drop G result true " ] ;;
    esac || { echo "incrxfacts: the $step build printed '$r'" >&2; return 1; }
  done
}

t_dbgcompact() {
  # PLIRON_DBGCOMPACT drops the source locations nothing names after the
  # IR passes and renumbers the rest in order: a -g build's objects (DWARF
  # included) must be byte-identical to the off switch's, and the
  # compaction must have dropped something.
  local f
  rm -rf $out/dbgcompact-off $out/dbgcompact-on
  PLIRON_DBGCOMPACT=0 rustc $BE --edition 2024 -O -g -C codegen-units=8 --emit obj --out-dir $out/dbgcompact-off tests/std/main.rs || return 1
  PLIRON_TRACE=pliron::dbg=debug rustc $BE --edition 2024 -O -g -C codegen-units=8 --emit obj --out-dir $out/dbgcompact-on tests/std/main.rs 2> $out/dbgcompact.log || { grep -E "error|panicked" $out/dbgcompact.log | head -5 >&2; return 1; }
  grep -qE "dbgcompact .*: ([0-9]+) -> ([0-9]+) locations" $out/dbgcompact.log || { echo "dbgcompact: did not run" >&2; return 1; }
  awk '/dbgcompact .* -> .* locations/ { if ($(NF-1) < $(NF-3)) d = 1 } END { exit !d }' $out/dbgcompact.log || { echo "dbgcompact: dropped nothing" >&2; return 1; }
  for f in $out/dbgcompact-off/*.o; do
    cmp $f $out/dbgcompact-on/${f##*/} || { echo "dbgcompact: ${f##*/} differs from PLIRON_DBGCOMPACT=0" >&2; return 1; }
  done
}

# r[verify iropt.ircompact]
# r[verify par.det.throttle]
t_ircompact() {
  # PLIRON_IRCOMPACT rebuilds each CGU's span pools at the stage-A/B
  # boundary. The rewrite is representation-only, so every CGU object must
  # be byte-identical to the default build, and the trace must show the
  # compactor actually ran.
  local f
  rm -rf $out/ircompact-off $out/ircompact-on $out/ircompact.log
  rustc $BE --edition 2024 -O -C codegen-units=8 --emit obj --out-dir $out/ircompact-off tests/std/main.rs || return 1
  PLIRON_IRCOMPACT=1 PLIRON_MEM_MARK=1 PLIRON_TRACE_FILE=$out/ircompact.log rustc $BE --edition 2024 -O -C codegen-units=8 --emit obj --out-dir $out/ircompact-on tests/std/main.rs || return 1
  grep -q "ircompact .*dropped-result" $out/ircompact.log || { echo "ircompact: compactor did not run" >&2; return 1; }
  for f in $out/ircompact-off/*.o; do
    cmp $f $out/ircompact-on/${f##*/} || { echo "ircompact: ${f##*/} differs from the default build" >&2; return 1; }
  done
}

# r[verify front.ir.consts]
t_constinter() {
  # PLIRON_CONSTINTER shares identical constants' undef shells. That can
  # change downstream optimization (shared operands make repeated pure ops
  # visible to CSE), so byte identity is not the contract here: the end
  # to end check is that the optimized program still runs identically.
  # The MEM_MARK record proves the constant census ran on this build.
  rm -f $out/constinter-off$exe $out/constinter-on$exe $out/constinter.log
  PLIRON_CONSTINTER=0 rustc $BE --edition 2024 -O -C codegen-units=8 tests/std/main.rs -o $out/constinter-off$exe || return 1
  PLIRON_CONSTINTER=1 PLIRON_MEM_MARK=1 PLIRON_TRACE_FILE=$out/constinter.log rustc $BE --edition 2024 -O -C codegen-units=8 tests/std/main.rs -o $out/constinter-on$exe || return 1
  grep -q "constmem " $out/constinter.log || { echo "constinter: no constant census" >&2; return 1; }
  local tid="s/thread '([^']+)' \([0-9]+\)/thread '\1'/"
  diff <($out/constinter-off$exe 2>&1 | sed -E "$tid") <($out/constinter-on$exe 2>&1 | sed -E "$tid")
}

t_lowerfree_wasm() {
  # The wasm path of PLIRON_LOWERFREE: the emitter reads its signatures and
  # link/custom sections from the Context before lowering, so the Context
  # goes at phase (A)'s end as on native. Every CGU object must be
  # byte-identical to the kill-switch-off build and the Context must
  # actually go. Both flags are default-on; `=0` is the off leg.
  local f w="--target wasm32-unknown-unknown --emit obj --crate-type rlib --edition 2021 -O -C codegen-units=8"
  rm -rf $out/lowerfree-wasm-off $out/lowerfree-wasm-on
  PLIRON_LOWERFREE=0 PLIRON_JEARENA=0 rustc $BE $w --out-dir $out/lowerfree-wasm-off bench/wasm/lib.rs || return 1
  PLIRON_TRACE=pliron::stats=info rustc $BE $w --out-dir $out/lowerfree-wasm-on bench/wasm/lib.rs 2> $out/lowerfree-wasm.log || { grep -E "error|panicked" $out/lowerfree-wasm.log | head -5 >&2; return 1; }
  grep -q "lowerfree .*Context released" $out/lowerfree-wasm.log || { echo "lowerfree-wasm: nothing released" >&2; return 1; }
  for f in $out/lowerfree-wasm-off/*.o; do
    cmp $f $out/lowerfree-wasm-on/${f##*/} || { echo "lowerfree-wasm: ${f##*/} differs from the flags-off build" >&2; return 1; }
  done
}

# r[verify par.xcgu.closed]
t_xcgurot() {
  # xcgu copies carry their callees' bodies: `usize::rotate_left` (not the
  # intrinsic) must be copied too, or the link fails (undefined symbol).
  rustc $BE --edition 2021 -Copt-level=1 -C codegen-units=16 tests/xcgurot/main.rs -o $out/xcgurot$exe && $out/xcgurot$exe
}

# r[verify par.xcgu.eligible]
t_xcgufnptr() {
  # A non-Rust-ABI callback compared by address keeps one address under
  # xcgu (no internal duplicate in other CGUs).
  rustc $BE --edition 2021 -O -C codegen-units=16 tests/xcgufnptr/main.rs -o $out/xcgufnptr$exe && $out/xcgufnptr$exe
}

t_xcguhome() {
  # PLIRON_XCGU_HOME (legacy xcgu path, PLIRON_REPART=0): degraded copies
  # inlining left called go back to the home definition. Output matches stock
  # rustc's either way; with HOME the never-inlined `work` (which calls a
  # cold, uncopyable fn) is defined once, not once per calling CGU.
  # `PLIRON_XCGU_PROMOTE=copyable` + `HOME=all` additionally promotes the
  # homes of copied items to hidden-external and sends every surviving copy
  # home; `HOME=mono` does the same and also elects one owner partition for
  # each shared `inlined` mono item (rustc's "CGU-private copies").
  local n0 n1 na nm
  PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_HOME=0 rustc $BE --edition 2021 -O -C codegen-units=16 tests/xcguhome/main.rs -o $out/xcguhome0$exe && $out/xcguhome0$exe | diff --strip-trailing-cr - tests/xcguhome/expected.out && \
  PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_HOME=1 rustc $BE --edition 2021 -O -C codegen-units=16 tests/xcguhome/main.rs -o $out/xcguhome1$exe && $out/xcguhome1$exe | diff --strip-trailing-cr - tests/xcguhome/expected.out && \
  PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_PROMOTE=copyable PLIRON_XCGU_HOME=all rustc $BE --edition 2021 -O -C codegen-units=16 tests/xcguhome/main.rs -o $out/xcguhomea$exe && $out/xcguhomea$exe | diff --strip-trailing-cr - tests/xcguhome/expected.out && \
  PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_PROMOTE=copyable PLIRON_XCGU_HOME=mono rustc $BE --edition 2021 -O -C codegen-units=16 tests/xcguhome/main.rs -o $out/xcguhomem$exe && $out/xcguhomem$exe | diff --strip-trailing-cr - tests/xcguhome/expected.out || return 1
  # Count `work` definitions across the per-CGU object files: PE carries no
  # symbol table, and on Mach-O/ELF the linker can dead-strip duplicate local
  # copies when `main` inlines the wrappers (`nightly-2026-12-19`).
  local leg oo
  for leg in 0 1 a m; do
    oo=$out/xcguhome-obj$leg; rm -rf "$oo"; mkdir -p "$oo"
    case $leg in
      0) PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_HOME=0 rustc $BE --edition 2021 -O -C codegen-units=16 --emit obj --out-dir "$oo" tests/xcguhome/main.rs || return 1 ;;
      1) PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_HOME=1 rustc $BE --edition 2021 -O -C codegen-units=16 --emit obj --out-dir "$oo" tests/xcguhome/main.rs || return 1 ;;
      a) PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_PROMOTE=copyable PLIRON_XCGU_HOME=all rustc $BE --edition 2021 -O -C codegen-units=16 --emit obj --out-dir "$oo" tests/xcguhome/main.rs || return 1 ;;
      m) PLIRON_REPART=0 PLIRON_XCGU_SIZE=1000 PLIRON_XCGU_PROMOTE=copyable PLIRON_XCGU_HOME=mono rustc $BE --edition 2021 -O -C codegen-units=16 --emit obj --out-dir "$oo" tests/xcguhome/main.rs || return 1 ;;
    esac
  done
  n0=$("$llvmnm" --defined-only $out/xcguhome-obj0/*.o | grep -c '1a4work')
  n1=$("$llvmnm" --defined-only $out/xcguhome-obj1/*.o | grep -c '1a4work')
  na=$("$llvmnm" --defined-only $out/xcguhome-obja/*.o | grep -c '1a4work')
  nm=$("$llvmnm" --defined-only $out/xcguhome-objm/*.o | grep -c '1a4work')
  echo "xcguhome: work defined $n0 times without HOME, $n1 with, $na with promote+all, $nm with promote+mono"
  [ "$n1" = 1 ] && [ "$n0" -gt 1 ] && [ "$na" = 1 ] && [ "$nm" = 1 ]
}

t_xcgulink() {
  # A concrete dependency item already has a canonical hidden-external
  # definition in the dependency archive. rustc's CGU-private inlined
  # copies downstream may survive as local definitions, but HOME=mono must
  # never promote one under the dependency's symbol: hidden is still a
  # strong global at static archive-link time. MONOMIN=0 makes the small
  # method large enough for the mono-home election; the direct relocatable
  # link is the two-object duplicate-symbol oracle.
  local d=$out/xcgulink member
  rm -rf "$d"; mkdir -p "$d/depobj" "$d/appobj"
  PLIRON_XCGU_MONOMIN=0 rustc $BE --edition 2021 -O -C codegen-units=4 --crate-type rlib tests/xcgulink/dep.rs -o "$d/libdep.rlib" || return 1
  member=$("$llvmnm" -A --defined-only "$d/libdep.rlib" 2>/dev/null | sed -n 's/^[^:]*:\([^:]*\):.* T .*bigcopy.*$/\1/p' | head -1)
  [[ -n "$member" ]] || { echo "xcgulink: dependency has no canonical bigcopy definition" >&2; return 1; }
  (cd "$d/depobj" && "$llvmar" x ../libdep.rlib "$member") || return 1
  PLIRON_XCGU_MONOMIN=0 rustc $BE --edition 2021 -O -C codegen-units=8 --emit obj --out-dir "$d/appobj" tests/xcgulink/main.rs --extern dep="$d/libdep.rlib" || return 1
  if "$llvmnm" --defined-only "$d"/appobj/*.o 2>/dev/null | awk '$2 == "T" && $3 !~ /^_+pliron_xd_/' | grep -qE 'bigcopy|biglife|biggen'; then
    echo "xcgulink: downstream copy promoted to the dependency's global symbol" >&2
    return 1
  fi
  # Windows link.exe has no useful relocatable-link mode here; the binding
  # check above is the regression oracle there.
  if [[ -z "$exe" ]]; then
    ld -r "$d/depobj/$member" "$d"/appobj/*.o -o "$d/linked.o" >"$d/ld.log" 2>&1 || { cat "$d/ld.log" >&2; return 1; }
  fi
  PLIRON_XCGU_MONOMIN=0 rustc $BE --edition 2021 -O -C codegen-units=8 tests/xcgulink/main.rs --extern dep="$d/libdep.rlib" -o "$d/xcgulink$exe" && "$d/xcgulink$exe"
}

t_xdedup() {
  # Survivor-aware per-CGU inline copy dedup (`PLIRON_XDEDUP=1`):
  # - matches stock rustc output across dep rlib + main bin (both with
  #   `Vec<u64>` upstream-primitive generics and crate-owned `#[inline]`
  #   items below MONOMIN);
  # - survives CGU cache cold + warm + CHECK replay identically;
  # - works under legacy `PLIRON_REPART=0` as well as default `affinity`;
  # - must-fail probe `PLIRON_UNSAFE_XDEDUP_ELECT=1` MUST make the independent
  #   election verifier panic even under `PLIRON_CGUCACHE_CHECK=1`.
  local d=$out/xdedup
  rm -rf "$d"; mkdir -p "$d/cache" "$d/cache-bad" "$d/obj" "$d/obj-warm" "$d/obj-off"
  rustc --edition 2021 -O -C codegen-units=4 --crate-type rlib --crate-name dep tests/xdedup/dep.rs -o "$d/libdep-stock.rlib" || return 1
  rustc --edition 2021 -O -C codegen-units=8 tests/xdedup/main.rs --extern dep="$d/libdep-stock.rlib" -o "$d/stock$exe" || return 1
  "$d/stock$exe" >"$d/expected" || return 1

  # Default repart + PLIRON_XDEDUP=1 must match stock and pass verifier.
  PLIRON_XDEDUP=1 PLIRON_TRACE=pliron::stats PLIRON_CACHE_DIR="$d/cache" \
    rustc $BE --edition 2021 -O -C codegen-units=4 --crate-type rlib --crate-name dep tests/xdedup/dep.rs -o "$d/libdep.rlib" 2>"$d/dep.log" || return 1
  PLIRON_XDEDUP=1 PLIRON_TRACE=pliron::stats PLIRON_CACHE_DIR="$d/cache" \
    rustc $BE --edition 2021 -O -C codegen-units=8 tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/main$exe" 2>"$d/main.log" || return 1
  "$d/main$exe" | diff --strip-trailing-cr - "$d/expected" || return 1
  # Legacy repart=0 keeps m_a..m_d in separate CGUs on both aarch64 and x86-64,
  # guaranteeing at least one deduped surviving copy for the count and
  # wrong-election assertions below.
  PLIRON_REPART=0 PLIRON_XDEDUP=1 PLIRON_TRACE=pliron::stats PLIRON_CACHE_DIR="$d/cache" \
    rustc $BE --edition 2021 -O -C codegen-units=8 tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/legacy$exe" 2>"$d/legacy.log" || return 1
  "$d/legacy$exe" | diff --strip-trailing-cr - "$d/expected" || return 1
  grep -Eq 'xdedup verified: cands=[1-9][0-9]* deduped=[1-9][0-9]*' "$d/legacy.log" || {
    echo "xdedup: verifier did not report any deduped candidates" >&2
    cat "$d/legacy.log" >&2
    return 1
  }
  echo "xdedup: $(grep 'xdedup verified:' "$d/legacy.log" | tail -1)"

  # Warm + CGU CHECK replay over emitted objects must equal tier-off cold XDEDUP.
  # Use `--crate-type rlib` (multi-CGU) and extract `.rcgu.o` members.
  local dabs
  dabs=$(cd "$d" && pwd)
  mkdir -p "$d/r-off" "$d/r-cold" "$d/r-warm"
  PLIRON_XDEDUP=1 PLIRON_CGUCACHE=0 \
    rustc $BE --edition 2021 -O -C codegen-units=8 --crate-type rlib --crate-name xdedup_lib tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/r-off/out.rlib" || return 1
  PLIRON_XDEDUP=1 PLIRON_CACHE_DIR="$d/cache" \
    rustc $BE --edition 2021 -O -C codegen-units=8 --crate-type rlib --crate-name xdedup_lib tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/r-cold/out.rlib" || return 1
  PLIRON_XDEDUP=1 PLIRON_CGUCACHE_CHECK=1 PLIRON_CACHE_DIR="$d/cache" \
    rustc $BE --edition 2021 -O -C codegen-units=8 --crate-type rlib --crate-name xdedup_lib tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/r-warm/out.rlib" || return 1
  (cd "$d/obj-off" && rm -f *.o && "$llvmar" x "$dabs/r-off/out.rlib" >/dev/null 2>&1) || return 1
  (cd "$d/obj" && rm -f *.o && "$llvmar" x "$dabs/r-cold/out.rlib" >/dev/null 2>&1) || return 1
  (cd "$d/obj-warm" && rm -f *.o && "$llvmar" x "$dabs/r-warm/out.rlib" >/dev/null 2>&1) || return 1
  local f b
  for f in "$d"/obj-off/*.rcgu.o; do
    b=$(basename "$f")
    cmp "$f" "$d/obj/$b" || { echo "xdedup: obj mismatch (off vs cached): $b" >&2; return 1; }
    cmp "$f" "$d/obj-warm/$b" || { echo "xdedup: obj mismatch (off vs check): $b" >&2; return 1; }
  done

  # No duplicate strong global bindings across all emitted CGU objects.
  local dupbind
  dupbind=$("$llvmnm" -A --defined-only "$d"/obj/*.rcgu.o 2>/dev/null | awk '$3 ~ /^[A-Z]$/ && $3 !~ /^[WU]$/ && $4 !~ /^_+pliron_/ {print $4}' | sort | uniq -d)
  [[ -z "$dupbind" ]] || { echo "xdedup: duplicate strong object binding: $dupbind" >&2; return 1; }

  # Must-fail probe: wrong deterministic election MUST make the verifier panic
  # even under a self-consistent cache CHECK run.
  if PLIRON_REPART=0 PLIRON_XDEDUP=1 PLIRON_UNSAFE_XDEDUP_ELECT=1 PLIRON_CACHE_DIR="$d/cache-bad" \
    rustc $BE --edition 2021 -O -C codegen-units=8 tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/bad$exe" 2>"$d/bad.log"; then
    echo "xdedup: PLIRON_UNSAFE_XDEDUP_ELECT=1 unexpectedly passed!" >&2
    return 1
  fi
  grep -q 'PLIRON_XDEDUP election verifier FAILED' "$d/bad.log" || {
    echo "xdedup: wrong-election probe failed for the wrong reason:" >&2
    cat "$d/bad.log" >&2
    return 1
  }

  # Must-fail cache-key probe: dropping the adopt digest from key B
  # (`PLIRON_UNSAFE_CGUCACHE_NODIGEST=1`) lets a non-owner replay a stale Import
  # when the earlier owner stops surviving (leaving 0 owners and failing
  # `verify_crate`). Normal `PLIRON_XDEDUP=1` must pass every edit and match
  # stock.
  mkdir -p "$d/cache-nodig" "$d/cache-ok"
  PLIRON_XDEDUP=1 PLIRON_REPART=0 PLIRON_UNSAFE_CGUCACHE_NODIGEST=1 PLIRON_CACHE_DIR="$d/cache-nodig" \
    rustc $BE --edition 2021 -O -C codegen-units=8 tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/nd-base$exe" 2>"$d/nd-base.log" || return 1
  PLIRON_XDEDUP=1 PLIRON_REPART=0 PLIRON_CACHE_DIR="$d/cache-ok" \
    rustc $BE --edition 2021 -O -C codegen-units=8 tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/ok-base$exe" 2>"$d/ok-base.log" || return 1
  local tag nodig_failed=0
  for tag in drop_a drop_b drop_c drop_d; do
    rustc --edition 2021 -O -C codegen-units=8 --cfg drop_first --cfg "$tag" \
      tests/xdedup/main.rs --extern dep="$d/libdep-stock.rlib" -o "$d/nd-stock-$tag$exe" 2>/dev/null || return 1
    PLIRON_XDEDUP=1 PLIRON_REPART=0 PLIRON_CACHE_DIR="$d/cache-ok" \
      rustc $BE --edition 2021 -O -C codegen-units=8 --cfg drop_first --cfg "$tag" \
      tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/ok-$tag$exe" 2>"$d/ok-$tag.log" || return 1
    "$d/nd-stock-$tag$exe" >"$d/exp-$tag" || return 1
    "$d/ok-$tag$exe" | diff --strip-trailing-cr - "$d/exp-$tag" || return 1
    if ! PLIRON_XDEDUP=1 PLIRON_REPART=0 PLIRON_UNSAFE_CGUCACHE_NODIGEST=1 PLIRON_CACHE_DIR="$d/cache-nodig" \
      rustc $BE --edition 2021 -O -C codegen-units=8 --cfg drop_first --cfg "$tag" \
      tests/xdedup/main.rs --extern dep="$d/libdep.rlib" -o "$d/nd-$tag$exe" 2>"$d/nd-$tag.log"; then
      if grep -q 'PLIRON_XDEDUP election verifier FAILED' "$d/nd-$tag.log"; then
        nodig_failed=1
      fi
    fi
  done
  [ "$nodig_failed" = 1 ] || {
    echo "xdedup: PLIRON_UNSAFE_CGUCACHE_NODIGEST=1 did not fail verifier on any owner-drop edit" >&2
    return 1
  }
}

t_cacheident() {
  # Byte-identity oracle for the stepcache disk pipe tier under multi-CGU
  # shared-generic instantiation — the shape of the 2026-12 grow_amortized
  # corruption: same mono item instantiated in several CGUs, cross-
  # instantiation cache hits replaying one instantiation's product into
  # another's context. Compiles a crate whose every function drives the
  # shared Vec growth paths at -Ccodegen-units=8, uncached vs pipe-disk-
  # cached, and compares every .rcgu.o member byte-for-byte. Two reps:
  # cross-CGU producer ordering is parallel, so a race is intermittent.
  local gen=$out/cacheident-gen.rs i
  : > $gen
  for i in $(seq 0 599); do
    printf '#[inline(never)]\npub fn f%04d(x: u64) -> u64 {\n    let mut v: Vec<u64> = Vec::new();\n    for k in 0..(x %% 7 + 3) { v.push(x ^ %du64.wrapping_add(k)); }\n    let mut w: Vec<u8> = Vec::new();\n    for k in 0..(x %% 5 + 2) { w.push((x as u8).wrapping_add(k as u8)); }\n    v.iter().sum::<u64>() + w.len() as u64\n}\n' "$i" "$((i * 2654435761 % 4294967296))" >> $gen
  done
  printf 'pub fn total(x: u64) -> u64 { let mut s = 0u64; ' >> $gen
  for i in $(seq 0 599); do printf 's = s.wrapping_add(f%04d(x)); ' "$i" >> $gen; done
  printf 's }\n' >> $gen
  local cguflags="-Ccodegen-units=8"
  mkdir -p $out/cid-ref $out/cid-t1 $out/cid-t2
  PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=0 PLIRON_MEMCACHE=0 rustc $BE --edition 2021 -O $cguflags --crate-type rlib --crate-name cacheidenttest $gen -o $out/cid-ref/out.rlib 2>/dev/null || return 1
  # Prime the shared cache first: in a fresh-cache build every CGU compiles
  # concurrently, so stores rarely land before the matching lookups and hits
  # almost never fire — an unprimed oracle is vacuous. t1/t2 then replay
  # cross-process hit variants, which is the shape this oracle guards.
  mkdir -p $out/cid-prime
  PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=1 PLIRON_MEMCACHE=0 PLIRON_CACHE_DIR=$out/cid-cache1 rustc $BE --edition 2021 -O $cguflags --crate-type rlib --crate-name cacheidenttest $gen -o $out/cid-prime/out.rlib 2>/dev/null || return 1
  PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=1 PLIRON_MEMCACHE=0 PLIRON_CACHE_DIR=$out/cid-cache1 rustc $BE --edition 2021 -O $cguflags --crate-type rlib --crate-name cacheidenttest $gen -o $out/cid-t1/out.rlib 2>/dev/null || return 1
  PLIRON_CGUCACHE=0 PLIRON_STEPCACHE=1 PLIRON_MEMCACHE=0 PLIRON_CACHE_DIR=$out/cid-cache1 rustc $BE --edition 2021 -O $cguflags --crate-type rlib --crate-name cacheidenttest $gen -o $out/cid-t2/out.rlib 2>/dev/null || return 1
  [[ -x "$llvmar" ]] || { echo "cacheident: no llvm-ar" >&2; return 1; }
  local d ndiff=0 ncmp=0 b outabs
  outabs=$(cd $out && pwd)
  for d in ref t1 t2; do
    mkdir -p $out/cid-x-$d && (cd $out/cid-x-$d && rm -f *.rcgu.o && "$llvmar" x $outabs/cid-$d/out.rlib 2>/dev/null) || return 1
  done
  for rep in t1 t2; do
    for f in $out/cid-x-$rep/*.rcgu.o; do
      b=$(basename $f); ncmp=$((ncmp+1))
      cmp -s "$f" "$out/cid-x-ref/$b" || { ndiff=$((ndiff+1)); echo "cacheident: DIFF $rep/$b" >&2; }
    done
  done
  [[ "$ncmp" -gt 0 ]] || { echo "cacheident: no rcgu objects compared" >&2; return 1; }
  [[ "$ndiff" -eq 0 ]] || { echo "cacheident: $ndiff/$ncmp cached objects differ from uncached" >&2; return 1; }
}

t_dbginv() {
  # Debug-invariance oracle: compiling the same crate at -O with
  # -Cdebuginfo=none vs -Cdebuginfo=line-tables-only must emit identical
  # machine code (modulo debug sections and symbol/relocation addresses).
  # `PLIRON_PANICSTUB=0` excludes panicstub's intentional srcloc keying
  # for `-g` backtraces (`panicstub.rs:223`).
  local d="$out/dbginv"
  rm -rf "$d" && mkdir -p "$d"
  PLIRON_CGUCACHE=0 PLIRON_PANICSTUB=0 PLIRON_TRACE=pliron::stats \
    rustc $BE --edition 2021 -O -Ccodegen-units=1 -Cdebuginfo=none --emit obj \
    tests/dbginv/main.rs -o "$d/none.o" 2> "$d/none.log" || return 1
  PLIRON_CGUCACHE=0 PLIRON_PANICSTUB=0 PLIRON_TRACE=pliron::stats \
    rustc $BE --edition 2021 -O -Ccodegen-units=1 -Cdebuginfo=line-tables-only --emit obj \
    tests/dbginv/main.rs -o "$d/lt.o" 2> "$d/lt.log" || return 1
  grep -q "irunroll " "$d/none.log" || { echo "dbginv: irunroll did not fire (vacuous)" >&2; return 1; }
  "$llvmod" -d --no-show-raw-insn "$d/none.o" | sed -E '
    /file format/d;
    s/^[[:space:]]*[0-9a-f]+:/ADDR:/;
    s/<[^>]*>/<SYM>/g;
    s/#.*$//;
    s/[[:space:]]+$//;
  ' | awk 'NF' > "$d/none.asm"
  "$llvmod" -d --no-show-raw-insn "$d/lt.o" | sed -E '
    /file format/d;
    s/^[[:space:]]*[0-9a-f]+:/ADDR:/;
    s/<[^>]*>/<SYM>/g;
    s/#.*$//;
    s/[[:space:]]+$//;
  ' | awk 'NF' > "$d/lt.asm"
  [[ -s "$d/none.asm" ]] || { echo "dbginv: empty disassembly" >&2; return 1; }
  diff -u "$d/none.asm" "$d/lt.asm" > "$d/diff.txt" || {
    echo "dbginv: -Cdebuginfo=none vs -Cdebuginfo=line-tables-only .text differs:" >&2
    head -n 60 "$d/diff.txt" >&2
    return 1
  }
}

t_pardet() {
  # Parallel per-function compilation must not change object bytes: the
  # biggest-first scheduling order is a performance detail, never part of
  # the output. Parallel vs serial objects (and two parallel runs) compare
  # byte-for-byte — functions, data objects and layout — on crates with
  # enough functions for the pool to actually interleave. Guards the
  # finish_jobs declaration-order re-sort (2026-12: emission followed
  # produce order and regex-syntax diverged 15/16 members par-vs-ser).
  # PLIRON_CGUCACHE=0: the second parallel build must not replay the first.
  local cc t
  for cc in xcguhome sroa; do
    for t in par ser par2; do
      local penv=
      [[ $t == ser ]] && penv=0
      mkdir -p $out/pd-$cc-$t
      if [[ -n "$penv" ]]; then
        PLIRON_CGUCACHE=0 PLIRON_PAR=0 rustc $BE --edition 2021 -O -Ccodegen-units=4 --emit obj --out-dir $out/pd-$cc-$t tests/$cc/main.rs 2>/dev/null || return 1
      else
        PLIRON_CGUCACHE=0 rustc $BE --edition 2021 -O -Ccodegen-units=4 --emit obj --out-dir $out/pd-$cc-$t tests/$cc/main.rs 2>/dev/null || return 1
      fi
    done
    local f b ndiff=0 ncmp=0
    for f in $out/pd-$cc-par/*.o; do
      b=$(basename $f); ncmp=$((ncmp+1))
      cmp -s "$f" "$out/pd-$cc-ser/$b" || { ndiff=$((ndiff+1)); echo "pardet: DIFF par-vs-ser $cc/$b" >&2; }
      cmp -s "$f" "$out/pd-$cc-par2/$b" || { ndiff=$((ndiff+1)); echo "pardet: DIFF par-vs-par $cc/$b" >&2; }
    done
    [[ "$ncmp" -gt 0 ]] || { echo "pardet: no objects compared for $cc" >&2; return 1; }
    [[ "$ndiff" -eq 0 ]] || { echo "pardet: $ndiff object pairs differ for $cc" >&2; return 1; }
  done
  # Also verify `PLIRON_CGUPAR=0` (serial_publish_or_defer) against default
  # parallel CGU pool at -Ccodegen-units=16 on xcguhome: guards both
  # cross-schedule byte-identity and the missing release_parked/notify_all
  # deadlock in serial_publish_or_defer (2026-12-19).
  # `ops1_16`: the op-count admission budgets (`PLIRON_CGU_IOPS`/`_AOPS`)
  # at 1 op admit one CGU at a time through their exemptions only; the
  # schedule changes, the objects must not (2026-12-21).
  for t in par16 cgupar0_16 ops1_16; do
    mkdir -p $out/pd-xcguhome-$t
    if [[ $t == cgupar0_16 ]]; then
      PLIRON_CGUPAR=0 rustc $BE --edition 2021 -O -Ccodegen-units=16 --emit obj --out-dir $out/pd-xcguhome-$t tests/xcguhome/main.rs 2>/dev/null || return 1
    elif [[ $t == ops1_16 ]]; then
      PLIRON_CGU_IOPS=1 PLIRON_CGU_AOPS=1 rustc $BE --edition 2021 -O -Ccodegen-units=16 --emit obj --out-dir $out/pd-xcguhome-$t tests/xcguhome/main.rs 2>/dev/null || return 1
    else
      rustc $BE --edition 2021 -O -Ccodegen-units=16 --emit obj --out-dir $out/pd-xcguhome-$t tests/xcguhome/main.rs 2>/dev/null || return 1
    fi
  done
  local f b ndiff=0 ncmp=0
  for f in $out/pd-xcguhome-par16/*.o; do
    b=$(basename $f); ncmp=$((ncmp+1))
    cmp -s "$f" "$out/pd-xcguhome-cgupar0_16/$b" || { ndiff=$((ndiff+1)); echo "pardet: DIFF par16-vs-cgupar0 xcguhome/$b" >&2; }
    cmp -s "$f" "$out/pd-xcguhome-ops1_16/$b" || { ndiff=$((ndiff+1)); echo "pardet: DIFF par16-vs-ops1 xcguhome/$b" >&2; }
  done
  [[ "$ncmp" -gt 0 ]] || { echo "pardet: no objects compared for xcguhome-16" >&2; return 1; }
  [[ "$ndiff" -eq 0 ]] || { echo "pardet: $ndiff object pairs differ for xcguhome-16" >&2; return 1; }
}

t_repart() {
  # PLIRON_REPART (default `affinity`, plus greedy `1`): backend-owned root
  # assignment must actually move roots, internalize reunited private roots
  # in affinity mode, keep zero duplicate strong object bindings, still run
  # cross-CGU / ABI-rewrite programs correctly, and preserve the xcgulink
  # archive-link oracle (no downstream hidden-external copy of a dependency's
  # canonical symbol).
  local d=$out/repart dupbind
  rm -rf "$d"; mkdir -p "$d/aff-obj" "$d/g1-obj"
  # Default (`affinity`) mode: trace proves affinity ran, moved roots, and
  # internalized private roots reunited with their callers.
  env -u PLIRON_REPART PLIRON_STATS=1 rustc $BE --edition 2021 -O -C codegen-units=8 tests/xcguhome/main.rs -o "$d/xcguhome-aff$exe" 2>"$d/trace-aff.log" || return 1
  "$d/xcguhome-aff$exe" | diff --strip-trailing-cr - tests/xcguhome/expected.out || return 1
  grep -Eq 'repart\(affinity\): [1-9][0-9]*/[0-9]+ movable roots reassigned' "$d/trace-aff.log" || { echo "repart(affinity): no movable roots reassigned" >&2; cat "$d/trace-aff.log" >&2; return 1; }
  grep -Eq 'repart\(affinity\): .* [1-9][0-9]* internalized,' "$d/trace-aff.log" || { echo "repart(affinity): no private roots internalized" >&2; cat "$d/trace-aff.log" >&2; return 1; }
  env -u PLIRON_REPART rustc $BE --edition 2021 -O -C codegen-units=8 --emit obj --out-dir "$d/aff-obj" tests/xcguhome/main.rs 2>"$d/objbuild-aff.log" || return 1
  dupbind=$("$llvmnm" -A --defined-only "$d/aff-obj"/*.o 2>/dev/null | awk '$3 ~ /^[A-Z]$/ && $3 !~ /^[WU]$/ && $4 !~ /^_+pliron_/ {print $4}' | sort | uniq -d)
  [[ -z "$dupbind" ]] || { echo "repart(affinity): duplicate strong object binding: $dupbind" >&2; return 1; }
  env -u PLIRON_REPART rustc $BE --edition 2021 -O -C codegen-units=8 tests/sroa/main.rs -o "$d/sroa-aff$exe" && "$d/sroa-aff$exe" >/dev/null || return 1
  env -u PLIRON_REPART PLIRON_TRACE=pliron::stats PLIRON_REPART_DUMP=items rustc $BE --edition 2021 -O -C codegen-units=8 tests/repartcopy/main.rs -o "$d/repartcopy$exe" 2>"$d/repartcopy.log" || return 1
  [[ "$("$d/repartcopy$exe")" == "411" ]] || { echo "repartcopy: bad output" >&2; return 1; }
  local slots s missing=0
  slots=$(grep 'repart item ' "$d/repartcopy.log" | grep '25swap_nonoverlapping_bytes ' | grep 'role=local-copy' | sed 's/.*slot=\([^ ]*\).*/\1/' | sort -u)
  [[ -n "$slots" ]] || { echo "repartcopy: no byte-swap local copy in plan" >&2; return 1; }
  for s in $slots; do
    grep 'repart item ' "$d/repartcopy.log" | grep -F "slot=$s" | grep -q 'swap_nonoverlapping_chunksKj8' || missing=1
  done
  [[ "$missing" -eq 0 ]] || { echo "repartcopy: byte-swap copy missing chunk body" >&2; return 1; }

  # Scan-combinator copy closure (`PLIRON_REPART_INLFREE`, default on):
  # callers pinned in several slots share scanlib scan-worker
  # instantiations homed in one CGU; the transitive copy closure is almost
  # entirely small upstream-`inlined` glue, which must not spend the
  # closure budget. Without the exemption the copies die on the budget
  # and every caller slot keeps the scan an out-of-line call (winnow's
  # `take_till` in toml_edit).
  rustc --edition 2021 -O --crate-type rlib --crate-name scanlib tests/repartscan/scanlib.rs -o "$d/libscanlib.rlib" || return 1
  env -u PLIRON_REPART PLIRON_TRACE=pliron::stats PLIRON_REPART_DUMP=items rustc $BE --edition 2021 -O -C codegen-units=8 --extern scanlib="$d/libscanlib.rlib" tests/repartscan/main.rs -o "$d/repartscan$exe" 2>"$d/repartscan.log" || return 1
  "$d/repartscan$exe" | diff --strip-trailing-cr - tests/repartscan/expected.out || return 1
  grep 'repart item ' "$d/repartscan.log" | grep -E 'scan_tokens|scan_delimited' | grep -q 'role=local-copy' || { echo "repartscan: no scan-worker local copy in plan" >&2; return 1; }

  (unset PLIRON_REPART; out="$d/aff-link" t_xcgulink) || return 1

  # Greedy mode (`PLIRON_REPART=1`) seam check.
  PLIRON_REPART=1 PLIRON_STATS=1 rustc $BE --edition 2021 -O -C codegen-units=8 tests/xcguhome/main.rs -o "$d/xcguhome$exe" 2>"$d/trace.log" || return 1
  "$d/xcguhome$exe" | diff --strip-trailing-cr - tests/xcguhome/expected.out || return 1
  grep -Eq 'repart: [1-9][0-9]*/[0-9]+ movable roots reassigned' "$d/trace.log" || { echo "repart: no movable roots reassigned" >&2; return 1; }
  PLIRON_REPART=1 rustc $BE --edition 2021 -O -C codegen-units=8 --emit obj --out-dir "$d/g1-obj" tests/xcguhome/main.rs 2>"$d/objbuild.log" || return 1
  dupbind=$("$llvmnm" -A --defined-only "$d/g1-obj"/*.o 2>/dev/null | awk '$3 ~ /^[A-Z]$/ && $3 !~ /^[WU]$/ && $4 !~ /^_+pliron_/ {print $4}' | sort | uniq -d)
  [[ -z "$dupbind" ]] || { echo "repart: duplicate strong object binding: $dupbind" >&2; return 1; }
  PLIRON_REPART=1 rustc $BE --edition 2021 -O -C codegen-units=8 tests/sroa/main.rs -o "$d/sroa$exe" && "$d/sroa$exe" >/dev/null || return 1
  (export PLIRON_REPART=1; out="$d/g1-link" t_xcgulink)
}

t_chunk() {
  # PLIRON_CHUNK=1 (default-off): backend-internal sub-CGU partitioning of a
  # single-CGU crate before `CodegenCx::new` / `define`, merged via `ld -r`.
  # Verifies roots actually move across chunks with elected homes, runtime
  # behavior (including unwind) matches expected.out, and emitted objects are
  # byte-identical across builds.
  local d=$out/chunk
  rm -rf "$d"; mkdir -p "$d"
  PLIRON_TRACE=pliron::stats PLIRON_CHUNK=1 PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=4 \
    rustc $BE --edition 2021 -O -C codegen-units=1 tests/unwindstd/main.rs -o "$d/unwindstd$exe" 2>"$d/unwindstd.log" || return 1
  "$d/unwindstd$exe" | diff --strip-trailing-cr - tests/unwindstd/expected.out || return 1
  grep -Eq 'chunk .*: k=4 .*moved=[1-9][0-9]*/[0-9]+ .* homes=[1-9][0-9]*' "$d/unwindstd.log" || {
    echo "chunk: expected moved roots and elected homes" >&2; cat "$d/unwindstd.log" >&2; return 1
  }
  if grep -q 'allroots=true' "$d/unwindstd.log"; then
    grep -Eq 'chunk .*: .* localize=[1-9][0-9]*' "$d/unwindstd.log" || {
      echo "chunk: expected localized bridge symbols" >&2; cat "$d/unwindstd.log" >&2; return 1
    }
  fi
  # PLIRON_CGUCACHE=0: the second build must compile, not replay the first.
  PLIRON_CGUCACHE=0 PLIRON_CHUNK=1 PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=4 \
    rustc $BE --edition 2021 -O -C codegen-units=1 --emit obj tests/unwindstd/main.rs -o "$d/uw1.o" || return 1
  PLIRON_CGUCACHE=0 PLIRON_CHUNK=1 PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=4 \
    rustc $BE --edition 2021 -O -C codegen-units=1 --emit obj tests/unwindstd/main.rs -o "$d/uw2.o" || return 1
  cmp "$d/uw1.o" "$d/uw2.o" || { echo "chunk: non-deterministic object output" >&2; return 1; }
  if grep -q 'allroots=true' "$d/unwindstd.log"; then
    local leaked
    leaked=$("$llvmnm" --defined-only -g "$d/uw1.o" | awk '$2=="T" {print $3}' | grep -Ev '(^_?main$|lang_start|4main4main)' || true)
    if [[ -n "$leaked" ]]; then
      echo "chunk: promoted bridge symbols leaked as globals:" >&2; echo "$leaked" >&2; return 1
    fi
  fi
  if [[ "$(uname -s)" == Linux ]]; then
    local tsubs
    tsubs=$("$llvmbin/llvm-readobj" -S "$d/uw1.o" | grep -c 'Name: \.text\.subsection' || true)
    if (( tsubs <= 1 )); then
      echo "chunk: expected >1 .text.subsection sections after ld -r --unique, got $tsubs" >&2; return 1
    fi
  fi
  PLIRON_CHUNK=1 PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=4 \
    rustc $BE --edition 2021 -O -C codegen-units=1 tests/xcguhome/main.rs -o "$d/xcguhome$exe" || return 1
  "$d/xcguhome$exe" | diff --strip-trailing-cr - tests/xcguhome/expected.out || return 1
  PLIRON_CHUNK=1 PLIRON_CHUNK_MIN_ITEMS=1 PLIRON_CHUNK_K=4 \
    rustc $BE --edition 2021 -O -C codegen-units=1 tests/sroa/main.rs -o "$d/sroa$exe" && "$d/sroa$exe" >/dev/null || return 1
}

t_selmul() {
  # Late select-chain folds, the madd carry, the stepped exit compare and
  # same-loop remat (all opt-in): output must match stock LLVM rustc's.
  PLIRON_SELCHAIN=1 PLIRON_MULCARRY=1 PLIRON_STEPCMP=1 PLIRON_REMATLOOP=0 rustc $BE --edition 2021 -O tests/selmul/main.rs -o $out/selmul$exe && $out/selmul$exe | diff --strip-trailing-cr - tests/selmul/expected.out
}

t_elabloops() {
  # Egraph loop stacks by loop nest (PLIRON_ELABLOOPS, vendored Cranelift
  # patch 66) with the late parse steps, on selmul's eqbug/parse shapes:
  # output must match stock rustc's, at -O and unoptimized.
  PLIRON_ELABLOOPS=1 PLIRON_SELCHAIN=1 PLIRON_MULCARRY=1 PLIRON_STEPCMP=1 rustc $BE --edition 2021 -O tests/selmul/main.rs -o $out/elabloops$exe && $out/elabloops$exe | diff --strip-trailing-cr - tests/selmul/expected.out && \
  PLIRON_ELABLOOPS=1 rustc $BE --edition 2021 tests/selmul/main.rs -o $out/elabloops$exe && $out/elabloops$exe | diff --strip-trailing-cr - tests/selmul/expected.out
}

t_ehlivein() {
  # EDGEHOIST's physical may-liveness scan (`edgehoist_clobbers`, default
  # on) against the old conservative vreg demand analysis it replaced
  # (`PLIRON_EH_LIVEIN=0` keeps it as a control). The scan accepts an
  # edge-move hoist whose written location is dead on the exit path even
  # when the exit forwards values live-in through the loop (the old
  # analysis bailed on any live-in blockparam arg). Pins: output matches
  # stock both ways (the scan's rejections — a location read before its
  # rewrite on the exit path — are what keeps it correct), and the scan
  # applies strictly more hoists than the control (aarch64, where the
  # trampolines were measured). The pre-0.136 pin was a strictly smaller
  # static binary; upstream's new lowering shapes hand the scan more
  # hoistable edges (18 applied hoists against the control's 2 on
  # selmul), and hoists on shared edges the merge pass cannot absorb
  # duplicate the move statically, so the static instruction count now
  # drifts a few instructions either way while the dynamic win — moves
  # out of loop-carried edge trampolines — is unchanged. The scan is
  # still held to a +10% static sanity bound.
  PLIRON_EH_LIVEIN=1 rustc $BE --edition 2021 -O tests/selmul/main.rs -o $out/ehlv1$exe && $out/ehlv1$exe | diff --strip-trailing-cr - tests/selmul/expected.out || return 1
  PLIRON_EH_LIVEIN=0 rustc $BE --edition 2021 -O tests/selmul/main.rs -o $out/ehlv0$exe && $out/ehlv0$exe | diff --strip-trailing-cr - tests/selmul/expected.out || return 1
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_EH_TRACE=1 PLIRON_EH_LIVEIN=1 rustc $BE --edition 2021 -O --emit=obj tests/selmul/main.rs -o $out/ehlv1.o 2> $out/ehlv1.trace || return 1
  PLIRON_EH_TRACE=1 PLIRON_EH_LIVEIN=0 rustc $BE --edition 2021 -O --emit=obj tests/selmul/main.rs -o $out/ehlv0.o 2> $out/ehlv0.trace || return 1
  local h1 h0 n1 n0
  h1=$(grep -cE '^EH b[0-9]+ e=Block' $out/ehlv1.trace)
  h0=$(grep -cE '^EH b[0-9]+ e=Block' $out/ehlv0.trace)
  if [ -z "$h1" ] || [ -z "$h0" ] || [ "$h1" -le "$h0" ]; then
    echo "ehlivein: $h1 hoists with the scan vs $h0 with the old analysis (want strictly more)" >&2
    return 1
  fi
  n1=$($llvmod -d $out/ehlv1.o | grep -cE '^\s*[0-9a-f]+:')
  n0=$($llvmod -d $out/ehlv0.o | grep -cE '^\s*[0-9a-f]+:')
  if [ -z "$n1" ] || [ -z "$n0" ] || [ "$n1" -gt $((n0 * 110 / 100)) ]; then
    echo "ehlivein: instructions $n1 with the scan vs $n0 with the old analysis (want within +10%)" >&2
    return 1
  fi
}

t_dseunwind() {
  # Stores through `&mut self` before a call that unwinds stay: the caller
  # that catches the panic reads them (dse unwind exits).
  rustc $BE --edition 2021 -O tests/dseunwind/main.rs -o $out/dseunwind$exe && $out/dseunwind$exe
}

t_unwindmem() {
  # Caller memory a `catch_unwind` caller reads after a panic: no pass may
  # hold it in registers or drop stores across a call that may unwind.
  rustc $BE --edition 2021 -O tests/unwindmem/main.rs -o $out/unwindmem$exe && $out/unwindmem$exe | diff --strip-trailing-cr - tests/unwindmem/expected.out
}

t_unwindstd() {
  # std's unwind-safety guards (SetLenOnDrop, sort holes, RefCell flags,
  # drop order, ...) under a panic at each of 12 points vs stock rustc.
  rustc $BE --edition 2021 -O tests/unwindstd/main.rs -o $out/unwindstd$exe && $out/unwindstd$exe | diff --strip-trailing-cr - tests/unwindstd/expected.out
}

t_mirshapes() {
  # Hand-written MIR in the shapes rustc's MoveElimination produces
  # (interior sret, escaping return place, no storage markers) and odd
  # StorageLive/Dead placement: output must match stock rustc's
  # (docs/history/2026-10-22-mir-move-elimination.md).
  for f in mirshapes markers; do
    rustc $BE --edition 2021 -O tests/mirshapes/$f.rs -o $out/$f$exe && $out/$f$exe | diff --strip-trailing-cr - tests/mirshapes/$f.expected.out || return 1
  done
}

t_pairret() {
  # A `PassMode::Pair` return with a bool half reaches the caller as an i1
  # immediate (`immediate_backend_type`), so `!p.1` stays 0/1 (fuzz seed 18889).
  for o in -Zmir-opt-level=0 -O; do
    rustc $BE --edition 2021 $o -C codegen-units=1 tests/pairret/main.rs -o $out/pairret$exe && $out/pairret$exe || return 1
  done
}

t_bytescan() {
  # Byte-set scans over a constant table (opt-in `PLIRON_BYTESCAN`, gate job
  # `optin:bytescan`): output must match stock rustc's. codegen-units=8
  # puts the table in another CGU (its bytes come from rustc's evaluation).
  for o in "-C codegen-units=1" "-C codegen-units=8"; do
    rustc $BE --edition 2021 -O $o tests/bytescan/main.rs -o $out/bytescan$exe && $out/bytescan$exe | diff --strip-trailing-cr - tests/bytescan/expected.out || return 1
  done
}

t_slpsplat() {
  # slp xpack: two loads of one address splat only when nothing writes it
  # between them (rustlantis seeds 538/683/730).
  rustc $BE --edition 2021 -O tests/slpsplat/main.rs -o $out/slpsplat$exe && $out/slpsplat$exe
}

t_applestackargs() {
  # apple_aarch64 packs narrow stack args (u16 at +8, i8 at +0xa): an
  # extended one is stored/loaded at its own width, not the word (-O0,
  # where internal calls use the Apple convention).
  rustc $BE --edition 2021 tests/applestackargs/main.rs -o $out/applestackargs$exe && $out/applestackargs$exe | diff --strip-trailing-cr - tests/applestackargs/expected.out
}

# r[verify front.fn.attrs]
# r[verify native.obj.align]
t_fnalign() {
  # #[rustc_align(N)] reaches the object: plain fns and dyn shims.
  rustc $BE --edition 2021 tests/fnalign/main.rs -o $out/fnalign$exe && $out/fnalign$exe && \
  rustc $BE --edition 2021 -O tests/fnalign/main.rs -o $out/fnalign$exe && $out/fnalign$exe
}

# r[verify front.abi.internal]
# r[verify clif.lower.tailcc]
# r[verify clif.lower.tailcc.except]
# r[verify clif.lower.byval]
t_rusttailcc() {
  # extern "tail" with byval (OnStack) aggregates: StructArgument exists
  # only on SysV x86-64; arm64 and Windows pass them as plain pointers.
  rustc $BE $stockcfg --edition 2021 --cfg aarch64 tests/rusttailcc/main.rs -o $out/rusttailcc$exe && $out/rusttailcc$exe >/dev/null 2>&1 && \
  rustc $BE $stockcfg --edition 2021 --cfg aarch64 -O tests/rusttailcc/main.rs -o $out/rusttailcc$exe && $out/rusttailcc$exe >/dev/null 2>&1
}

t_asmlabels() {
  # GAS numeric local labels with a leading zero (`01b`); aarch64 only.
  [ "$(uname -m)" = arm64 ] || return 0
  rustc $BE --edition 2021 tests/asmlabels/main.rs -o $out/asmlabels$exe
}

# r[verify front.abi.variadic]
# r[verify native.win.crtfree]
t_cvariadic() {
  # C-variadic defs: va_list layout per target; VaList forwarded to libc.
  if [[ -z "$exe" ]]; then
    rustc $BE --edition 2024 tests/cvariadic/main.rs -o $out/cvariadic$exe && $out/cvariadic$exe && \
    rustc $BE --edition 2024 -O tests/cvariadic/main.rs -o $out/cvariadic$exe && $out/cvariadic$exe
    return
  fi
  # Windows: `vsnprintf` isn't in the MSVC import libs here — msvcrt.lib
  # weak-aliases it to `_vsnprintf`, which lives only in the WinSDK's
  # legacy_stdio_definitions.lib (absent on this box), and ucrt.lib has
  # no import entry at all. The DLL itself exports it, so link CRT-free
  # against mkwinlibs' synthesized implibs instead.
  local libs=target/winlibs
  if [[ ! -f $libs/msvcrt.lib ]]; then
    uv run --no-project tools/mkwinlibs/mkwinlibs.py $libs \
      || python tools/mkwinlibs/mkwinlibs.py $libs \
      || py -3 tools/mkwinlibs/mkwinlibs.py $libs
  fi
  PLIRON_CRTFREE=1 rustc $BE --edition 2024 -Clinker=rust-lld -Lnative=$libs tests/cvariadic/main.rs -o $out/cvariadic$exe && $out/cvariadic$exe && \
  PLIRON_CRTFREE=1 rustc $BE --edition 2024 -O -Clinker=rust-lld -Lnative=$libs tests/cvariadic/main.rs -o $out/cvariadic$exe && $out/cvariadic$exe
}

t_narrowlsr() {
  # aarch64 add-with-lsr fold on i8/i16 operands (fuzz 1939/3441).
  rustc $BE --edition 2021 tests/narrowlsr/main.rs -o $out/narrowlsr$exe && $out/narrowlsr$exe && \
  rustc $BE --edition 2021 -O tests/narrowlsr/main.rs -o $out/narrowlsr$exe && $out/narrowlsr$exe
}

# r[verify clif.vendor.jt]
t_narrowext() {
  # aarch64 clean-narrow-int facts (PLIRON_NARROWEXT) and shared br_table
  # edge blocks (PLIRON_EDGEDEDUP): both default-on; also force-on and
  # kill-switch (=0) legs.
  rustc $BE --edition 2021 -O tests/narrowext/main.rs -o $out/narrowext$exe && $out/narrowext$exe >/dev/null && \
  PLIRON_NARROWEXT=1 PLIRON_EDGEDEDUP=1 rustc $BE --edition 2021 -O tests/narrowext/main.rs -o $out/narrowext$exe && $out/narrowext$exe >/dev/null && \
  PLIRON_NARROWEXT=0 PLIRON_EDGEDEDUP=0 rustc $BE --edition 2021 -O tests/narrowext/main.rs -o $out/narrowext$exe && $out/narrowext$exe >/dev/null && \
  PLIRON_NARROWEXT=1 PLIRON_EDGEDEDUP=1 rustc $BE --edition 2021 tests/narrowext/main.rs -o $out/narrowext$exe && $out/narrowext$exe >/dev/null
}

t_cmp3() {
  # Ordering / Option<Ordering> tests folded through three-way-compare
  # joins (PLIRON_CMP3, default on): every test form, int/float boundaries,
  # derived lexicographic structs, sort/binary_search. Checksum pinned from
  # stock. Legs: defaults, force-on, kill-switch.
  local want=6973952887107744103
  rustc $BE --edition 2021 -O tests/cmp3/main.rs -o $out/cmp3$exe && [[ "$($out/cmp3$exe)" == $want ]] && \
  PLIRON_CMP3=1 rustc $BE --edition 2021 -O tests/cmp3/main.rs -o $out/cmp3$exe && [[ "$($out/cmp3$exe)" == $want ]] && \
  PLIRON_CMP3=0 rustc $BE --edition 2021 -O tests/cmp3/main.rs -o $out/cmp3$exe && [[ "$($out/cmp3$exe)" == $want ]] && \
  PLIRON_CMP3=1 rustc $BE --edition 2021 tests/cmp3/main.rs -o $out/cmp3$exe && [[ "$($out/cmp3$exe)" == $want ]]
}

t_floatminmax() {
  # f32/f64 `max`/`min` bit-exactness: the `maximum_number_nsz`/
  # `minimum_number_nsz` intrinsics must reach the `llvm.maxnum`/`minnum`
  # lowering chain, not the fallback MIR body — the fallback is spec-legal
  # but returns the second operand on ±0 ties where stock (aarch64
  # `fmaxnm`) deterministically orders +0 > -0. Checksum pinned from stock;
  # the test also self-asserts the spec-determined NaN cases. Legs:
  # defaults, inline chain force-on, kill-switch (libm libcalls), -O0-ish.
  local want_aarch64=6599552506581394963 want_x86=8082481507239276709 want
  # The zero-tie pin is target-specific stock semantics. x86 stock uses the
  # second operand on a tie (maxsd/minsd) and the first NaN when both inputs
  # are NaN; aarch64 stock canonicalizes zero ties. Both are valid nsz
  # choices, so the stock binary selects the oracle.
  rustc --edition 2021 -O tests/floatminmax/main.rs -o $out/floatminmax-stock$exe || return 1
  local stockout stockrc
  if stockout=$($out/floatminmax-stock$exe 2>/dev/null); then stockrc=0; else stockrc=$?; fi
  case "$stockout" in
    $want_aarch64) want=$want_aarch64 ;;
    $want_x86) want=$want_x86 ;;
    *)
      echo "floatminmax: skipped (stock rustc has unrecognized min/max semantics on this host)"
      return 0
      ;;
  esac
  if [[ $stockrc != 0 ]]; then
    echo "floatminmax: skipped (stock rustc assertions failed on this host)"
    return 0
  fi
  rustc $BE --edition 2021 -O tests/floatminmax/main.rs -o $out/floatminmax$exe || return 1
  [[ "$($out/floatminmax$exe)" == $want ]] || return 1
  PLIRON_FMINMAX=1 rustc $BE --edition 2021 -O tests/floatminmax/main.rs -o $out/floatminmax$exe || return 1
  [[ "$($out/floatminmax$exe)" == $want ]] || return 1
  # The libcall kill-switch exposes the host libm's own tie/NaN choices. On
  # x86 glibc those are neither stock LLVM's nor internally consistent across
  # min/max; it remains a valid nsz experiment but is not a bit-parity path.
  if [[ $want != $want_x86 ]]; then
    PLIRON_FMINMAX=0 rustc $BE --edition 2021 -O tests/floatminmax/main.rs -o $out/floatminmax$exe || return 1
    [[ "$($out/floatminmax$exe)" == $want ]] || return 1
  fi
  PLIRON_FMINMAX=1 rustc $BE --edition 2021 tests/floatminmax/main.rs -o $out/floatminmax$exe || return 1
  [[ "$($out/floatminmax$exe)" == $want ]]
}

t_sretnosync() {
  # PLIRON_SROA_SRETNOSYNC=1 (opt-in): sroa skips the writeback of a split
  # temporary before a call whose only pin on it is its whole sret argument
  # (a call's destination is uninitialized when the call starts). Shapes: a
  # dispatch loop refilling one sret destination, a destination built in
  # place then refilled, an unwinding call into a live destination.
  # Checksum pinned from stock. Legs: defaults, opt-in (which must skip at
  # least one writeback), kill-switch.
  local want=16546534420139252717
  # Windows skips the unwinding leg (stock-SEH catch_unwind); the hash differs.
  [[ -n "$stockcfg" ]] && want=3536152279510845128
  # `Flow` has 19 scalar slices ([Val; 8] + tag + target + n), above the
  # default `PLIRON_SROA_MAXSLICES=16` cap; raise the slice cap on the
  # opt-in trace leg so SROA splits `Flow` and exercises SRETNOSYNC.
  rustc $BE $stockcfg --edition 2021 -O tests/sretnosync/main.rs -o $out/sretnosync$exe && [[ "$($out/sretnosync$exe)" == $want ]] && \
  PLIRON_SROA_MAXSLICES=32 PLIRON_SROA_SRETNOSYNC=1 PLIRON_TRACE=pliron::sroa=debug rustc $BE $stockcfg --edition 2021 -O tests/sretnosync/main.rs -o $out/sretnosync$exe 2> $out/sretnosync.log && [[ "$($out/sretnosync$exe)" == $want ]] && \
  { grep -aq 'sret writeback skipped' $out/sretnosync.log || { echo "sretnosync: no writeback skipped" >&2; false; }; } && \
  PLIRON_SROA_SRETNOSYNC=0 rustc $BE $stockcfg --edition 2021 -O tests/sretnosync/main.rs -o $out/sretnosync$exe && [[ "$($out/sretnosync$exe)" == $want ]]
}

t_bigtmp() {
  # PLIRON_MEMCPYOPT_BIGTMP: driftsort_main's 4 KiB scratch, filled by an
  # inlined memset in a temporary and copied whole into the slot drift::sort
  # receives, is one slot (frame 4 KiB like LLVM's, not 8). memcpyopt's
  # "tmp could promote" guard must not protect a temporary larger than
  # sroa's MAX_SIZE. Output pinned from stock. Legs: defaults, the knob on
  # (stack slots under 8 KiB), the knob off.
  local want="300 8020576894555092059" s
  rustc $BE --edition 2021 -O tests/bigtmp/main.rs -o $out/bigtmp$exe && [[ "$($out/bigtmp$exe)" == "$want" ]] || return 1
  PLIRON_MEMCPYOPT_BIGTMP=1 PLIRON_FRAME_INFO=driftsort_main rustc $BE --edition 2021 -O tests/bigtmp/main.rs -o $out/bigtmp$exe 2> $out/bigtmp.fi && [[ "$($out/bigtmp$exe)" == "$want" ]] || return 1
  s=$(sed -nE 's/^frame-info .*driftsort_main.*: slots=([0-9]+).*/\1/p' $out/bigtmp.fi | head -1)
  [[ -n "$s" && "$s" -lt 8192 ]] || { echo "bigtmp: driftsort_main stack slots '${s}' (want < 8192)" >&2; return 1; }
  PLIRON_MEMCPYOPT_BIGTMP=0 rustc $BE --edition 2021 -O tests/bigtmp/main.rs -o $out/bigtmp$exe && [[ "$($out/bigtmp$exe)" == "$want" ]]
}

t_fragcopyout() {
  # PLIRON_SROA_FRAGCOPY_OUT=<min bytes>: an 80-byte struct of words, u32s
  # and bools (FRAGCOPY's sub-word pieces) that stores build and one copy
  # moves into a new Box is split, so the copy becomes the stores into the
  # box and `make` keeps no stack slot (regex-syntax Properties::empty).
  # Output pinned from stock. Legs: defaults, the rule at 64 (no slots in
  # `make`), the rule off.
  local want=14794945474585521765 s
  rustc $BE --edition 2021 -O tests/fragcopyout/main.rs -o $out/fragcopyout$exe && [[ "$($out/fragcopyout$exe)" == "$want" ]] || return 1
  PLIRON_SROA_FRAGCOPY_OUT=64 PLIRON_FRAME_INFO=4main4make rustc $BE --edition 2021 -O tests/fragcopyout/main.rs -o $out/fragcopyout$exe 2> $out/fragcopyout.fi && [[ "$($out/fragcopyout$exe)" == "$want" ]] || return 1
  s=$(sed -nE 's/^frame-info .*4main4make: slots=([0-9]+).*/\1/p' $out/fragcopyout.fi | head -1)
  [[ "$s" == 0 ]] || { echo "fragcopyout: make has stack slots '${s}' (want 0)" >&2; return 1; }
  PLIRON_SROA_FRAGCOPY_OUT=0 rustc $BE --edition 2021 -O tests/fragcopyout/main.rs -o $out/fragcopyout$exe && [[ "$($out/fragcopyout$exe)" == "$want" ]]
}

t_pwritecut() {
  # memcpyopt's dst-reader scan must not let a partial dst write on the
  # copy-bypassing arm hide the tmp writes behind it: rejected leaves may
  # update x, not tear the rest of the accepted leaf.
  rustc $BE --edition 2021 -O tests/pwritecut/main.rs -o $out/pwritecut$exe &&
    $out/pwritecut$exe | diff --strip-trailing-cr - tests/pwritecut/expected.out
}

t_nopcopy() {
  # PLIRON_MEMCPYOPT_NOPCOPY (default on since 2026-12-13, `=0` off): erase
  # `memcpy`/`memmove` whose dst
  # and src resolve to the same `(base, offset)`. `phisimp` binding a
  # block-parameter copy destination to its source leaves `memcpy(a, a)`;
  # a surviving self-copy makes sroa refuse the alloca ("accesses: out of
  # range / self-copy"), so `selfcopy`'s `Option<Fb>` temp round-trips
  # through the stack. Legs: refusal present with the knob off (it is in
  # `DEFAULT_ON`, so the off leg says `=0`), gone with it, identical output
  # both ways (also against stock rustc).
  rustc --edition 2021 -O tests/nopcopy/main.rs -o $out/nopcopy-stock$exe || return 1
  PLIRON_MEMCPYOPT_NOPCOPY=0 PLIRON_STATS_WHY=1 PLIRON_SROA_WHYFN=selfcopy rustc $BE --edition 2021 -O -C codegen-units=1 tests/nopcopy/main.rs -o $out/nopcopy-off$exe 2> $out/nopcopy-off.why || return 1
  grep -q "whyfn .* self-copy .*selfcopy" $out/nopcopy-off.why || { echo "nopcopy: expected sroa self-copy refusal without the fix" >&2; return 1; }
  PLIRON_MEMCPYOPT_NOPCOPY=1 PLIRON_STATS_WHY=1 PLIRON_SROA_WHYFN=selfcopy rustc $BE --edition 2021 -O -C codegen-units=1 tests/nopcopy/main.rs -o $out/nopcopy-on$exe 2> $out/nopcopy-on.why || return 1
  ! grep -q "whyfn .* self-copy .*selfcopy" $out/nopcopy-on.why || { echo "nopcopy: sroa self-copy refusal still present" >&2; return 1; }
  diff <($out/nopcopy-stock$exe) <($out/nopcopy-off$exe) || { echo "nopcopy: output differs (off)" >&2; return 1; }
  diff <($out/nopcopy-stock$exe) <($out/nopcopy-on$exe) || { echo "nopcopy: output differs (on)" >&2; return 1; }
}

t_sibcall() {
  # PLIRON_SIBCALL (default on, aarch64): `call; return` becomes `return_call`
  # on the platform ABIs and the internal `tail` one when nothing in the
  # caller's frame is visible to the callee. The program hands a slot
  # address to a callee, stores one in memory a callee reads, passes stack
  # arguments, returns through sret, and keeps sixteen values live across a
  # function that tail-calls a leaf (FASTCC must count the leaf's writes).
  # Output pinned by stock rustc with the step off, by default, and on
  # with 4 CGUs and the regalloc2 checker. On aarch64, `walk_even` must branch to
  # `walk_odd`, and `slot_arg` / `slot_stored` / `stack_args` must still
  # call theirs.
  rustc --edition 2021 -O tests/sibcall/main.rs -o $out/sibcall-stock$exe || return 1
  local v i=0
  for v in "PLIRON_SIBCALL=0 CGU=1" " CGU=1" "PLIRON_SIBCALL=1 PLIRON_RA_CHECK=1 CGU=4"; do
    i=$((i + 1))
    env ${v% CGU=*} rustc $BE --edition 2021 -O -C codegen-units=${v##*CGU=} tests/sibcall/main.rs -o $out/sibcall$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/sibcall-stock$exe) <($out/sibcall$i$exe) || { echo "sibcall: output differs ($v)" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  local dis f
  dis=$("$llvmod" -d --no-show-raw-insn $out/sibcall2$exe)
  body() { awk -v f="$1" '$0 ~ "^[0-9a-f]+ <_*[^ ]*" f ">:$" {p=1; next} /^$/ {p=0} p' <<< "$dis"; }
  body 9walk_even | grep -qE "\sb\s.*walk_odd>" || { echo "sibcall: walk_even does not branch to walk_odd" >&2; return 1; }
  for f in "8slot_arg read_ptr" "11slot_stored read_held" "10stack_args 3ten"; do
    body "${f% *}" | grep -qE "\sbl\s.*${f#* }>" || { echo "sibcall: ${f% *} lost its call to ${f#* }" >&2; return 1; }
  done
}

t_mergefn() {
  # PLIRON_MERGEFN: identical bodies of one CGU become one body with alias
  # symbols, as LLVM's MergeFunctions does for stock rustc
  # (`-Zmerge-functions=aliases`). Output pinned by stock rustc with the knob
  # off, on, on with 4 CGUs, and on with `-Zmerge-functions=disabled`. In the
  # 1-CGU object: the two `area` impls (direct and vtable calls), the two
  # guards (landing pads), the two exports, `fib_a` / `fib_b` (each calls
  # itself) and `wrap_a` / `wrap_b` (callers of two merged leaves) share an
  # address; `call_a` / `call_b` (same code, different callee) do not, and
  # nothing does under `-Zmerge-functions=disabled`.
  rustc --edition 2021 -O tests/mergefn/main.rs -o $out/mergefn-stock$exe || return 1
  local v i=0
  for v in "PLIRON_MERGEFN=0 CGU=1" "PLIRON_MERGEFN=1 CGU=1" "PLIRON_MERGEFN=1 CGU=4" "PLIRON_MERGEFN=1 -Zmerge-functions=disabled CGU=1"; do
    i=$((i + 1))
    local e=${v% CGU=*} fl=
    [[ "$e" == *" -Z"* ]] && { fl=${e#* }; e=${e%% *}; }
    env $e rustc $BE $fl --edition 2021 -O -C codegen-units=${v##*CGU=} tests/mergefn/main.rs -o $out/mergefn$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/mergefn-stock$exe) <($out/mergefn$i$exe) || { echo "mergefn: output differs ($v)" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in *-windows-*) return 0 ;; esac
  local syms addr
  PLIRON_MERGEFN=1 rustc $BE --edition 2021 -O -C codegen-units=1 --emit obj tests/mergefn/main.rs -o $out/mergefn-on.o || return 1
  PLIRON_MERGEFN=1 rustc $BE -Zmerge-functions=disabled --edition 2021 -O -C codegen-units=1 --emit obj tests/mergefn/main.rs -o $out/mergefn-dis.o || return 1
  addr() { awk -v s="$2" '$3 ~ s"$" {print $1}' <<< "$1"; }
  # ELF objects put every function in a section of its own, where llvm-nm
  # prints address 0 for all of them: key a symbol by section index and
  # value there (`NDX:VALUE t NAME`, the columns `addr` reads).
  symtab() {
    if [[ "$(head -c4 "$1" | od -An -c | tr -d ' ')" == "177ELF" ]]; then
      "$llvmbin/llvm-readobj$exe" --elf-output-style=GNU --symbols "$1" | awk '$4 == "FUNC" && $7 ~ /^[0-9]+$/ {print $7 ":" $2, "t", $8}'
    else
      "$llvmnm" --defined-only "$1"
    fi
  }
  syms=$(symtab $out/mergefn-on.o)
  for p in "RectNtB2_5Shape4area TileNtB4_5Shape4area" "7guard_a 7guard_b" "mergefn_exported_a mergefn_exported_b" "5fib_a 5fib_b" "6wrap_a 6wrap_b"; do
    [[ -n "$(addr "$syms" "${p% *}")" && "$(addr "$syms" "${p% *}")" == "$(addr "$syms" "${p#* }")" ]] || { echo "mergefn: ${p% *} and ${p#* } not merged" >&2; return 1; }
  done
  for p in "6call_a 6call_b"; do
    [[ "$(addr "$syms" "${p% *}")" != "$(addr "$syms" "${p#* }")" ]] || { echo "mergefn: ${p% *} and ${p#* } merged" >&2; return 1; }
  done
  syms=$(symtab $out/mergefn-dis.o)
  [[ "$(addr "$syms" 7guard_a)" != "$(addr "$syms" 7guard_b)" ]] || { echo "mergefn: merged under -Zmerge-functions=disabled" >&2; return 1; }
}

t_fnalign() {
  # PLIRON_FNALIGN_LOOPONLY=1 (aarch64): functions start on 4 bytes unless
  # their code asks for more. A loop-head pad is buffer-relative, so a
  # function holding one (its `nop`s) must still start on 16; at least one
  # function must start off 16 (the knob did something). The program runs.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  PLIRON_FNALIGN_LOOPONLY=1 rustc $BE $stockcfg --edition 2024 -O -C codegen-units=1 --emit obj tests/std/main.rs -o $out/fnalign.o || return 1
  local tab
  tab=$("$llvmod" -d --no-show-raw-insn $out/fnalign.o | awk '/^[0-9a-f]+ <.*>:$/ {if (f != "") print substr(a, length(a)), n, f; a = $1; f = $2; n = 0; next} /\tnop/ {n++} END {print substr(a, length(a)), n, f}')
  local bad un pad
  bad=$(awk '$2 > 0 && $1 != "0"' <<< "$tab" | wc -l); un=$(awk '$1 != "0"' <<< "$tab" | wc -l); pad=$(awk '$2 > 0' <<< "$tab" | wc -l)
  (( pad > 0 )) || { echo "fnalign: no padded function" >&2; return 1; }
  (( bad == 0 )) || { echo "fnalign: $bad padded functions off a 16-byte boundary" >&2; awk '$2 > 0 && $1 != "0"' <<< "$tab" >&2; return 1; }
  (( un > 0 )) || { echo "fnalign: every function is 16-aligned" >&2; return 1; }
  PLIRON_FNALIGN_LOOPONLY=1 rustc $BE $stockcfg --edition 2024 -O tests/std/main.rs -o $out/fnalign$exe && $out/fnalign$exe > /dev/null
}

t_partinline() {
  # PLIRON_PARTINLINE (default on): the entry guard of drop glue the inliner kept is
  # copied in front of each call. Output (with a drop count) pinned by stock
  # rustc, the pass off, on, and on with 4 CGUs (the drop glue is then a
  # cross-CGU copy until `xcgu-home`); PLIRON_PARTINLINE_WIDE=1 adds guards
  # behind jumps and niche decodes (`Name`).
  rustc --edition 2021 -O tests/partinline/main.rs -o $out/partinline-stock$exe || return 1
  local v i=0
  for v in "PLIRON_PARTINLINE=0 CGU=1" "PLIRON_PARTINLINE=1 CGU=1" "PLIRON_PARTINLINE=1 CGU=4" \
      "PLIRON_PARTINLINE_WIDE=1 CGU=1" "PLIRON_PARTINLINE_WIDE=1 CGU=4"; do
    i=$((i + 1))
    env ${v% CGU=*} rustc $BE --edition 2021 -O -C codegen-units=${v##*CGU=} tests/partinline/main.rs -o $out/partinline$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/partinline-stock$exe) <($out/partinline$i$exe) || { echo "partinline: output differs ($v)" >&2; return 1; }
  done
}

t_partslot() {
  # PLIRON_PARTINLINE_SLOT: partinline also guards drop glue whose entry
  # keeps its loop counter in the glue's own alloca (a slice's drop glue
  # before sroa: `store 0; br header; load; icmp eq _, len`), so an empty
  # slice skips the call (tokio's `WakeList`). Drops are counted and summed:
  # output equal to stock with the rule off and on, 1 and 4 CGUs, -O and
  # opt-level 0; with the rule the `[D]` glue's guard is copied into
  # `release` (no copy without it).
  rustc --edition 2021 -O tests/partslot/main.rs -o $out/partslot-stock$exe || return 1
  local v o
  for v in "PLIRON_PARTINLINE_SLOT=0 CGU=1" "PLIRON_PARTINLINE_SLOT=1 CGU=1" "PLIRON_PARTINLINE_SLOT=1 CGU=4"; do
    for o in "-O" "-Copt-level=0"; do
      env ${v% CGU=*} PLIRON_VERIFY=full rustc $BE --edition 2021 $o -C codegen-units=${v##*CGU=} tests/partslot/main.rs -o $out/partslot$exe || return 1
      [[ -n "$exe" ]] && continue
      diff <($out/partslot-stock$exe) <($out/partslot$exe) || { echo "partslot: output differs ($v $o)" >&2; return 1; }
    done
  done
  local n
  n=$(PLIRON_PARTINLINE_SLOT=1 PLIRON_CGUCACHE=0 PLIRON_TRACE=pliron::partinline=debug rustc $BE --edition 2021 -O --emit=obj tests/partslot/main.rs -o $out/partslot.o 2>&1 | grep -c "drop_glueS.*main1D.* copied into .*7release" || true)
  [ "$n" -ge 1 ] || { echo "partslot: no slice drop glue guard copied into release" >&2; return 1; }
}

t_partslotgep() {
  # PLIRON_PARTINLINE_SLOTGEP: the slot rule also keys constant-offset geps
  # of the drop glue's own allocas, so glue that copies a two-byte
  # `Option<u8>` out of a `Cell` into a temporary before sroa (tokio's
  # `coop::RestoreOnPending`) has a guard: a `None` skips the call.
  # Restores are counted and hashed: output equal to stock with the rule
  # off and on, 1 and 4 CGUs, -O and opt-level 0; with the rule the guard
  # is copied into `poll` and `poll2` (no copy without it). A rule that
  # keyed every gep at offset 0 changes the output.
  rustc --edition 2021 -O tests/partslotgep/main.rs -o $out/partslotgep-stock$exe || return 1
  local v o
  for v in "PLIRON_PARTINLINE_SLOTGEP=0 CGU=1" "PLIRON_PARTINLINE_SLOTGEP=1 CGU=1" "PLIRON_PARTINLINE_SLOTGEP=1 CGU=4"; do
    for o in "-O" "-Copt-level=0"; do
      env ${v% CGU=*} PLIRON_VERIFY=full rustc $BE --edition 2021 $o -C codegen-units=${v##*CGU=} tests/partslotgep/main.rs -o $out/partslotgep$exe || return 1
      [[ -n "$exe" ]] && continue
      diff <($out/partslotgep-stock$exe) <($out/partslotgep$exe) || { echo "partslotgep: output differs ($v $o)" >&2; return 1; }
    done
  done
  local n
  # Pin the historical DROPLIM=64 cap for the trace check so this stanza
  # keeps exercising PLIRON_PARTINLINE_SLOTGEP's guard-copy path.
  n=$(PLIRON_INLINE_DROPLIM=64 PLIRON_PARTINLINE_SLOTGEP=1 PLIRON_CGUCACHE=0 PLIRON_TRACE=pliron::partinline=debug rustc $BE --edition 2021 -O --emit=obj tests/partslotgep/main.rs -o $out/partslotgep.o 2>&1 | grep -c "drop_glue.*main7Restore.* copied into .*main5poll2" || true)
  [ "$n" -ge 1 ] || { echo "partslotgep: no Restore drop glue guard copied into poll2" >&2; return 1; }
}

t_leantp() {
  # PLIRON_INLINE_LEAN_TP=3: the lean wrapper test after a two-pass (mode 2)
  # refusal, where the site's first argument is a caller slot of at most 16
  # bytes: `Result::unwrap_or` dropping its unused `Poll::Ready(Restore(None))`
  # default (tokio's coop `poll_proceed`). Output equal to stock with the
  # knob 0, 3 and 1, 1 and 4 CGUs, -O and opt-level 0; with `=3` the trace
  # names the `unwrap_or` site, with `=0` nothing.
  rustc --edition 2021 -O tests/leantp/main.rs -o $out/leantp-stock$exe || return 1
  local v o
  for v in "PLIRON_INLINE_LEAN_TP=0 CGU=1" "PLIRON_INLINE_LEAN_TP=3 CGU=1" "PLIRON_INLINE_LEAN_TP=3 CGU=4" "PLIRON_INLINE_LEAN_TP=1 CGU=1"; do
    for o in "-O" "-Copt-level=0"; do
      env ${v% CGU=*} PLIRON_VERIFY=full rustc $BE --edition 2021 $o -C codegen-units=${v##*CGU=} tests/leantp/main.rs -o $out/leantp$exe || return 1
      [[ -n "$exe" ]] && continue
      diff <($out/leantp-stock$exe) <($out/leantp$exe) || { echo "leantp: output differs ($v $o)" >&2; return 1; }
    done
  done
  local n0 n3
  # Pin the historical DROPLIM=64 cap for the trace check so this stanza
  # keeps exercising PLIRON_INLINE_LEAN_TP=3's refusal-recovery path.
  n3=$(PLIRON_INLINE_DROPLIM=64 PLIRON_INLINE_LEAN_TP=3 PLIRON_CGUCACHE=0 PLIRON_TRACE=pliron::inline=debug rustc $BE --edition 2021 -O --emit=obj tests/leantp/main.rs -o $out/leantp.o 2>&1 | grep -c "lean_tp .*unwrap_or" || true)
  n0=$(PLIRON_INLINE_DROPLIM=64 PLIRON_INLINE_LEAN_TP=0 PLIRON_CGUCACHE=0 PLIRON_TRACE=pliron::inline=debug rustc $BE --edition 2021 -O --emit=obj tests/leantp/main.rs -o $out/leantp.o 2>&1 | grep -c "lean_tp " || true)
  [ "$n3" -ge 1 ] && [ "$n0" -eq 0 ] || { echo "leantp: lean_tp sites =3/=0: $n3/$n0 (want >0/0)" >&2; return 1; }
}

t_vtablehome() {
  # PLIRON_XCGU_HOME_DATA=1 (opt-in): a shared mono item named by vtable
  # data still converts to its elected owner after inlining. Besides the
  # output check, linking this four-CGU binary proves the undefined
  # non-owner references resolve to the hidden owner in the rlib-style
  # object set.
  rustc --edition 2021 -O tests/vtablehome/main.rs -o $out/vtablehome-stock$exe 2>/dev/null || return 1
  local v i=0
  for v in " CGU=4" "PLIRON_XCGU_HOME_DATA=1 CGU=4"; do
    i=$((i + 1))
    env ${v% CGU=*} rustc $BE --edition 2021 -O -C codegen-units=${v##*CGU=} tests/vtablehome/main.rs -o $out/vtablehome$i$exe 2>/dev/null || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/vtablehome-stock$exe) <($out/vtablehome$i$exe) || { echo "vtablehome: output differs ($v)" >&2; return 1; }
  done
}

t_rustfacts() {
  # rustc's facts the builder used to drop (`unchecked_*` nsw/nuw, `trunc`
  # flags, `or disjoint`, `exact` division, load `range`s, alignment, cold
  # switch arms) and their opt-in lowering consumers, and `PLIRON_VFACTS`
  # (load ranges and nsw/nuw read by the CLIF range analysis). `exact` division by a
  # constant is a shift plus a multiply by the odd part's inverse mod 2^w:
  # output pinned by stock rustc with the consumers off and on; on aarch64
  # `d24` must divide without a multiply-high (`smulh`).
  rustc --edition 2021 -O tests/rustfacts/main.rs -o $out/rustfacts-stock$exe || return 1
  local v i=0
  for v in "PLIRON_EXACT_DIV=0" "PLIRON_EXACT_DIV=1 PLIRON_DISJOINT_ADD=1 PLIRON_COLD_SWITCH=1 PLIRON_TRUNC_FLAGS=1 PLIRON_VFACTS=1"; do
    i=$((i + 1))
    env $v rustc $BE --edition 2021 -O tests/rustfacts/main.rs -o $out/rustfacts$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/rustfacts-stock$exe a b) <($out/rustfacts$i$exe a b) || { echo "rustfacts: output differs ($v)" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  local dis
  dis=$("$llvmod" -d --no-show-raw-insn $out/rustfacts2$exe)
  awk '$0 ~ "^[0-9a-f]+ <_*[^ ]*3d24>:$" {p=1; next} /^$/ {p=0} p' <<< "$dis" | grep -q smulh && { echo "rustfacts: d24 still divides with smulh" >&2; return 1; }
  # PLIRON_VFACTS: the tag's range drops `cmp #3`, `nuw` the zero test.
  awk '$0 ~ "^[0-9a-f]+ <_*[^ ]*6e3_idx>:$" {p=1; next} /^$/ {p=0} p' <<< "$dis" | grep -qE "cmp.*#0x3$" && { echo "rustfacts: e3_idx still tests the tag against 3" >&2; return 1; }
  awk '$0 ~ "^[0-9a-f]+ <_*[^ ]*6add_nz>:$" {p=1; next} /^$/ {p=0} p' <<< "$dis" | grep -qE "csel|cmp|cbz|cbnz" && { echo "rustfacts: add_nz still tests y == 0" >&2; return 1; }
  return 0
}

t_srcfwd() {
  # PLIRON_MEMCPYOPT_SRCFWD: a temporary that only a copy of an unaliased
  # by-value parameter writes reads the parameter. The parameter written
  # between the copy and the reads, directly or through a pointer a call
  # kept, must keep the copy. Output pinned by stock rustc, the knob off,
  # on, and on with 4 CGUs.
  rustc --edition 2021 -O tests/srcfwd/main.rs -o $out/srcfwd-stock$exe || return 1
  local v i=0
  for v in "PLIRON_MEMCPYOPT_SRCFWD=0 CGU=1" "PLIRON_MEMCPYOPT_SRCFWD=1 CGU=1" "PLIRON_MEMCPYOPT_SRCFWD=1 CGU=4"; do
    i=$((i + 1))
    env ${v% CGU=*} rustc $BE --edition 2021 -O -C codegen-units=${v##*CGU=} tests/srcfwd/main.rs -o $out/srcfwd$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/srcfwd-stock$exe) <($out/srcfwd$i$exe) || { echo "srcfwd: output differs ($v)" >&2; return 1; }
  done
}

t_solecopy() {
  # PLIRON_MEMCPYOPT_SOLECOPY: memcpyopt's "tmp could promote" guard does not
  # protect a temporary whose only reader is the copy into its destination
  # (144-byte items built in temps and pushed). Output pinned by stock rustc,
  # the knob off, on, and on with 4 CGUs.
  rustc --edition 2021 -O tests/solecopy/main.rs -o $out/solecopy-stock$exe || return 1
  local v i=0
  for v in "PLIRON_MEMCPYOPT_SOLECOPY=0 CGU=1" "PLIRON_MEMCPYOPT_SOLECOPY=1 CGU=1" "PLIRON_MEMCPYOPT_SOLECOPY=1 CGU=4"; do
    i=$((i + 1))
    env ${v% CGU=*} rustc $BE --edition 2021 -O -C codegen-units=${v##*CGU=} tests/solecopy/main.rs -o $out/solecopy$i$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/solecopy-stock$exe) <($out/solecopy$i$exe) || { echo "solecopy: output differs ($v)" >&2; return 1; }
  done
}

t_x18() {
  # PLIRON_X18=1 (opt-in, aarch64): the platform register is allocatable on
  # Linux ELF only. Until 2026-11-19 the knob also took x18 on Darwin, where
  # the kernel zeroes it on a context switch. The object for the host
  # (Darwin) must not name x18 under the knob; a Linux object must.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-apple-darwin) ;; *) return 0 ;; esac
  local n t
  for t in aarch64-apple-darwin aarch64-unknown-linux-musl; do
    PLIRON_X18=1 rustc $BE --edition 2021 -O --crate-type=lib --emit=obj --target $t tests/x18/press.rs -o $out/x18-$t.o || return 1
    n=$("$llvmod" -d --no-show-raw-insn $out/x18-$t.o | grep -cE '[ ,[](x18|w18)([ ,]|$)' || true)
    case $t in
      *darwin) (( n == 0 )) || { echo "x18: $n uses of x18 on Darwin under PLIRON_X18=1" >&2; return 1; } ;;
      *) (( n > 0 )) || { echo "x18: no use of x18 on Linux under PLIRON_X18=1 (test lost its pressure)" >&2; return 1; } ;;
    esac
  done
  # x18 is caller-saved under the knob: a `bl` must clobber it. 28 values
  # live across an opaque call in presscall.rs; before the
  # get_regs_clobbered_by_call fix the allocator left one in x18 across
  # `bl` (the 2026-11-18 blake3 stack-overflow repro). The check: an x18
  # defined by an ALU op, then a `bl`, then an x18 read with no
  # load/store of x18 in between.
  PLIRON_X18=1 rustc $BE --edition 2021 -O --crate-type=lib --emit=obj --target aarch64-unknown-linux-musl tests/x18/presscall.rs -o $out/x18-call.o || return 1
  "$llvmod" -d --no-show-raw-insn $out/x18-call.o | awk '
    {
      line = $0
      sub(/^[^:]*:/, "", line); gsub(/^[ \t]+/, "", line)
      split(line, f, /[ \t]+/); m = f[1]
      ops = line; sub(/^[^ \t]+[ \t]*/, "", ops)
      split(ops, o, ","); d1 = o[1]; d2 = o[2]
      gsub(/^[ \t]+|[ \t]+$/, "", d1); gsub(/^[ \t]+|[ \t]+$/, "", d2)
    }
    m ~ /^blr?$/ { if (vol) pend = 1; next }
    {
      tmp = ops; cnt = 0
      while (sub(/(^|[ ,\[])(w18|x18)([ ,\]]|$)/, " ", tmp)) cnt++
      if (!cnt) next
      isdef = 0
      # loads and ALU ops write their destination; x18 in the dest
      # slot starts a new value. stores/compares/branches read only.
      if (m ~ /^ld/) isdef = (d1 ~ /^[wx]18$/ || d2 ~ /^[wx]18$/)
      else if (m !~ /^(st|cmp|cmn|tst|ccmp|ccmn|cb|tb|prfm|b\.|b$|ret)/) {
        isdef = (cnt == 1 && d1 ~ /^[wx]18$/)
      }
      if (!isdef && pend) bad = 1
      if (isdef) { vol = 1; pend = 0 }
    }
    END { exit bad }
  ' || { echo "x18: value live in x18 across a bl under PLIRON_X18=1 (call clobber missing)" >&2; return 1; }
}

t_x16() {
  # PLIRON_X16 (default on since 2026-11-26, aarch64, all targets): x16
  # joins the allocatable set like LLVM. The object under the knob must
  # name x16 in pressure code; with it off x16 may still appear as the
  # emitter scratch, but this function has no far stack offsets so it
  # must not.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  local n
  PLIRON_X16=0 rustc $BE --edition 2021 -O --crate-type=lib --emit=obj tests/x16/press.rs -o $out/x16-off.o || return 1
  n=$("$llvmod" -d --no-show-raw-insn $out/x16-off.o | grep -cE '[ ,[](x16|w16)([ ,]|$)' || true)
  (( n == 0 )) || { echo "x16: $n uses of x16 with the knob off" >&2; return 1; }
  PLIRON_X16=1 rustc $BE --edition 2021 -O --crate-type=lib --emit=obj tests/x16/press.rs -o $out/x16-on.o || return 1
  n=$("$llvmod" -d --no-show-raw-insn $out/x16-on.o | grep -cE '[ ,[](x16|w16)([ ,]|$)' || true)
  (( n > 0 )) || { echo "x16: no use of x16 under PLIRON_X16=1 (test lost its pressure)" >&2; return 1; }
  # x16 stays call-clobbered under the knob: no value may live in x16
  # across a `bl` (same check as t_x18).
  PLIRON_X16=1 rustc $BE --edition 2021 -O --crate-type=lib --emit=obj tests/x16/presscall.rs -o $out/x16-call.o || return 1
  "$llvmod" -d --no-show-raw-insn $out/x16-call.o | awk '
    {
      line = $0
      sub(/^[^:]*:/, "", line); gsub(/^[ \t]+/, "", line)
      split(line, f, /[ \t]+/); m = f[1]
      ops = line; sub(/^[^ \t]+[ \t]*/, "", ops)
      split(ops, o, ","); d1 = o[1]; d2 = o[2]
      gsub(/^[ \t]+|[ \t]+$/, "", d1); gsub(/^[ \t]+|[ \t]+$/, "", d2)
    }
    m ~ /^blr?$/ { if (vol) pend = 1; next }
    {
      tmp = ops; cnt = 0
      while (sub(/(^|[ ,\[])(w16|x16)([ ,\]]|$)/, " ", tmp)) cnt++
      if (!cnt) next
      isdef = 0
      if (m ~ /^ld/) isdef = (d1 ~ /^[wx]16$/ || d2 ~ /^[wx]16$/)
      else if (m !~ /^(st|cmp|cmn|tst|ccmp|ccmn|cb|tb|prfm|b\.|b$|ret)/) {
        isdef = (cnt == 1 && d1 ~ /^[wx]16$/)
      }
      if (!isdef && pend) bad = 1
      if (isdef) { vol = 1; pend = 0 }
    }
    END { exit bad }
  ' || { echo "x16: value live in x16 across a bl under PLIRON_X16=1 (call clobber missing)" >&2; return 1; }
  # A borrowed address scratch is saved in the 16 bytes below `sp`: an
  # sp-based access at an offset that fits imm12 only un-bumped
  # (4080..4095) must take the mov+RegReg form — without it this used to
  # ICE in mem_finalize ("the bump is small and aligned", the
  # compress_to_vec_inner/brotli-decompressor panic).
  local cc="target/$PROF/clif-check"
  [ -x "$cc" ] || cc="target/debug/clif-check"
  if [ -x "$cc" ]; then
    PLIRON_X16=1 PLIRON_X16_MAXFRAME=0 "$cc" codegen tests/x16/clif "$out/x16-far.json" >/dev/null || { echo "x16: far-offset SlotOffset ICEs under PLIRON_X16=1" >&2; return 1; }
  fi
}

t_vecfma() {
  # PLIRON_VEC_FMA keeps simd_fma as one vector llvm.fma; with scalar lane
  # leaves (PLIRON_SIMD=0 here, x86-64 __m512 in matrixmultiply) lowering
  # panicked "expected a scalar". Fused results pinned from stock, both ways.
  local k
  for k in 1 0; do
    PLIRON_SIMD=$k rustc $BE --edition 2021 -O tests/vecfma/main.rs -o $out/vecfma$k$exe || { echo "vecfma: build failed (PLIRON_SIMD=$k)" >&2; return 1; }
    [[ -n "$exe" ]] && continue
    $out/vecfma$k$exe | diff --strip-trailing-cr - tests/vecfma/expected.out || { echo "vecfma: output differs (PLIRON_SIMD=$k)" >&2; return 1; }
  done
}

t_halfclob() {
  # PLIRON_A64_HALFCLOB=1 (opt-in, aarch64): v8-v15 keep their low 64 bits
  # across calls, so a call across which no value wider than 64 bits is
  # live clobbers them for nothing. Doubles and floats across libm calls,
  # a 128-bit vector across a local call whose callee keeps a double in
  # v8-v15 (FASTCC must still report those as clobbered above 64 bits),
  # and a loop. Output against stock with the knob off and on (regalloc2
  # checker on); with it on, `narrow` keeps a value in d8-d15.
  rustc --edition 2021 -O tests/halfclob/main.rs -o $out/halfclob-stock$exe || return 1
  local k
  for k in 0 1; do
    PLIRON_A64_HALFCLOB=$k PLIRON_RA_CHECK=1 rustc $BE --edition 2021 -O tests/halfclob/main.rs -o $out/halfclob$k$exe || return 1
    [[ -n "$exe" ]] && continue
    diff <($out/halfclob-stock$exe) <($out/halfclob$k$exe) || { echo "halfclob: output differs (PLIRON_A64_HALFCLOB=$k)" >&2; return 1; }
  done
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  "$llvmod" -d --no-show-raw-insn $out/halfclob1$exe | awk '/<_*[^ ]*6narrow>:$/ {p=1; next} /^$/ {p=0} p' \
    | grep -qE '(stp|str|stur)[[:space:]]+d(8|9|1[0-5])' || { echo "halfclob: narrow saves no d8-d15 with the knob on" >&2; return 1; }
}

t_shrinkwrap() {
  # PLIRON_SHRINKWRAP=1 (opt-in, aarch64): the save block must keep its
  # callee saves through emission (EDGEHOIST retargeted a branch past it,
  # edge merging could drop it: regex's IntervalSet::canonicalize restored
  # registers it never saved). Checksum pinned from stock. Legs: defaults,
  # shrink-wrapping, shrink-wrapping with leaf/tail-call splits.
  local want=9046835003109166056
  rustc $BE --edition 2021 -O tests/shrinkwrap/main.rs -o $out/shrinkwrap$exe && [[ "$($out/shrinkwrap$exe)" == $want ]] && \
  PLIRON_SHRINKWRAP=1 rustc $BE --edition 2021 -O tests/shrinkwrap/main.rs -o $out/shrinkwrap$exe && [[ "$($out/shrinkwrap$exe)" == $want ]] && \
  PLIRON_SHRINKWRAP=1 PLIRON_SHRINKWRAP_LEAF=1 rustc $BE --edition 2021 -O tests/shrinkwrap/main.rs -o $out/shrinkwrap$exe && [[ "$($out/shrinkwrap$exe)" == $want ]] || return 1
  # PLIRON_SHRINKWRAP_FRAME=1: the frame record moves to the save block
  # too. Same checksum, and a panic below the save block unwinds through
  # it and runs the drop that lives there.
  PLIRON_SHRINKWRAP_FRAME=1 rustc $BE --edition 2021 -O tests/shrinkwrap/main.rs -o $out/shrinkwrap$exe && [[ "$($out/shrinkwrap$exe)" == $want ]] && \
  PLIRON_SHRINKWRAP_FRAME=1 PLIRON_SHRINKWRAP_LEAF=1 rustc $BE --edition 2021 -O tests/shrinkwrap/main.rs -o $out/shrinkwrap$exe && [[ "$($out/shrinkwrap$exe)" == $want ]] && \
  PLIRON_SHRINKWRAP_FRAME=2 rustc $BE --edition 2021 -O tests/shrinkwrap/main.rs -o $out/shrinkwrap$exe && [[ "$($out/shrinkwrap$exe)" == $want ]] || return 1
  local uw=$'7\ndrop 5\n30\ndrop 3\ntrue' k
  for k in 0 1 2; do
    PLIRON_SHRINKWRAP_FRAME=$k rustc $BE --edition 2021 -O tests/shrinkwrap/unwind.rs -o $out/swunwind$k$exe || return 1
    [[ "$($out/swunwind$k$exe)" == "$uw" ]] || { echo "shrinkwrap: unwind.rs output differs (PLIRON_SHRINKWRAP_FRAME=$k)" >&2; return 1; }
  done
}

t_regionsplit() {
  # PLIRON_RA2_REGION (default 1, vendored regalloc2) and
  # PLIRON_RA2_SPILLHOIST (default on): min-cut region splitting plus one
  # spill store at the definition. Values live through a function and used
  # in one loop, live across a call-heavy loop elsewhere (brotli's
  # BrotliHistogramCombine), and entry-to-exit values across calls
  # (html-rewriter's build_state). Output must match stock rustc in every
  # mode, and the regalloc2 checker must accept every function.
  rustc --edition 2021 -O tests/regionsplit/main.rs -o $out/regionsplit-stock$exe || return 1
  local want m
  want=$($out/regionsplit-stock$exe) || return 1
  for m in 0 1 2; do
    PLIRON_RA2_REGION=$m PLIRON_RA2_SPILLHOIST=1 PLIRON_RA_CHECK=1 \
      rustc $BE --edition 2021 -O tests/regionsplit/main.rs -o $out/regionsplit$m$exe || return 1
    [[ "$($out/regionsplit$m$exe)" == "$want" ]] || { echo "regionsplit: output differs (PLIRON_RA2_REGION=$m)" >&2; return 1; }
  done
}

t_evictspan() {
  # PLIRON_RA2_EVICT_SPAN (default 4, vendored regalloc2): a third-party
  # vreg whose live span reaches a block more than EVICT_SPAN times
  # hotter than the merge edge may not be evicted — alone in its fresh
  # bundle it must hold a register through that block, and one forced
  # spill there outweighs the edge move the merge removes (the
  # BrotliCreateHqZopfli regression: a cold edge evicted a squatter
  # spanning a 60k-trip loop, and the singleton bundle went minimal —
  # spill+reload per use). Fixture: brotli's BrotliHistogramCombine,
  # where merge edges would evict vregs spanning hotter blocks (on: 0
  # evicted, 10 hotspan refusals; SPAN=0: 2 evicted). The previous
  # fixture, core's Big64x20::mul_pow2, drifted at 72643e7e
  # (LOOPROT_ONCE, 2026-12-12): single rotation stopped the
  # first-iteration cascade that manufactured its profitable-eviction
  # scenario — merge candidates shrank 45→20 and the survivors now fail
  # the cold gate (arg_cost ~90k-966k vs incoming ~500-128k), so
  # SPAN=0 evicts nothing there.
  # Asserts both directions: the veto refuses them all, and with the
  # veto off the fixture still evicts (otherwise it no longer exercises
  # the gate).
  # The fixture CLIF carries the `apple_aarch64` signature — only
  # compilable on hosts with the aarch64 ISA enabled.
  case "$(rustc -vV | sed -n 's/host: //p')" in aarch64-*) ;; *) return 0 ;; esac
  local cc="target/$PROF/clif-check"
  [ -x "$cc" ] || cc="target/debug/clif-check"
  [ -x "$cc" ] || return 0
  local on off
  on=$(PLIRON_RA2_MOVESTATS=1 PLIRON_RA2_EVICT=1 "$cc" codegen tests/evictspan/clif "$out/evictspan-on.json" 2>/dev/null) || return 1
  off=$(PLIRON_RA2_MOVESTATS=1 PLIRON_RA2_EVICT=1 PLIRON_RA2_EVICT_SPAN=0 "$cc" codegen tests/evictspan/clif "$out/evictspan-off.json" 2>/dev/null) || return 1
  echo "$on" | grep -q "0 vregs evicted" || { echo "evictspan: hot-span squatters evicted under the veto" >&2; return 1; }
  echo "$on" | grep -qE "hotspan +[1-9]" || { echo "evictspan: no hotspan refusal recorded" >&2; return 1; }
  echo "$off" | grep -qE "[1-9][0-9]* vregs evicted" || { echo "evictspan: SPAN=0 evicts nothing — the fixture drifted" >&2; return 1; }
}

# r[verify clif.vendor.noret]
t_noret() {
  # PLIRON_NORETTRAP (default on): no trap after a call that cannot return
  # (panics, `-> !`, uninhabited returns, `_Unwind_Resume`) when code follows
  # it. Unwinding (-O and -O0) and -Cpanic=abort output match stock rustc's,
  # and the flag must actually drop traps (fewer udf/ud2 in the object).
  local m o i=0
  for m in "" "-O" "-O -Cpanic=abort"; do
    i=$((i + 1)); o=$out/noret$i
    rustc --edition 2021 ${m} tests/noret/main.rs -o $o-stock$exe || return 1
    rustc $BE --edition 2021 ${m} -C codegen-units=1 tests/noret/main.rs -o $o$exe || return 1
    diff <($o-stock$exe 2>/dev/null) <($o$exe 2>/dev/null) || { echo "noret: output differs (${m})" >&2; return 1; }
  done
  local n0 n1
  # Kill switch vs force-on: defaults alone would make both legs identical.
  PLIRON_NORETTRAP=0 rustc $BE --edition 2021 -O -C codegen-units=1 --emit=obj tests/noret/main.rs -o $out/noret0.o || return 1
  PLIRON_NORETTRAP=1 rustc $BE --edition 2021 -O -C codegen-units=1 --emit=obj tests/noret/main.rs -o $out/noret1.o || return 1
  n0=$("$llvmod" -d $out/noret0.o | grep -cE '\b(udf|ud2)\b' || true)
  n1=$("$llvmod" -d $out/noret1.o | grep -cE '\b(udf|ud2)\b' || true)
  (( n1 < n0 )) || { echo "noret: traps $n0 -> $n1, none dropped" >&2; return 1; }
}

t_edgemerge() {
  # PLIRON_EDGEMERGE / PLIRON_EPIMERGE (default mode 1; =0 off, =2 merge-all, =3 merge outside loops; mode 3 also runs with
  # PLIRON_LIBCALL_DIRECT=1):
  # shared regalloc edge blocks and one epilogue per function. Plain defaults,
  # then explicit mode 1 and merge-everything mode 2.
  # Windows skips the catch_unwind leg (stock-SEH): different expected output.
  local exp=tests/edgemerge/expected.out; [[ -n "$stockcfg" ]] && exp=tests/edgemerge/expected-win.out
  rustc $BE $stockcfg --edition 2021 -O tests/edgemerge/main.rs -o $out/edgemerge$exe && \
  $out/edgemerge$exe | diff --strip-trailing-cr - $exp || return 1
  local m
  for m in 0 1 2 3; do
    PLIRON_LIBCALL_DIRECT=$(( m == 3 )) PLIRON_EDGEMERGE=$m PLIRON_EPIMERGE=$m rustc $BE $stockcfg --edition 2021 -O tests/edgemerge/main.rs -o $out/edgemerge$exe &&
    $out/edgemerge$exe | diff --strip-trailing-cr - $exp || return 1
  done
  # PLIRON_BJALIAS (default on): bare-jump edge blocks get their labels
  # aliased to the real target before emission, so a branch to one whose
  # target lands on the next instruction folds in MachBuffer's purgatory
  # instead of surviving as a `b .+4` (word 0x14000001 on aarch64).
  if [[ -x "$llvmod" && "$(uname -m)" == arm64 ]]; then
    PLIRON_BJALIAS=0 rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/edgemerge/main.rs -o $out/em_bj0.o
    rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/edgemerge/main.rs -o $out/em_bj1.o
    d0=$("$llvmod" -d $out/em_bj0.o | grep -cE '^\s*[0-9a-f]+:\s*14000001\s+b\b' || true)
    d1=$("$llvmod" -d $out/em_bj1.o | grep -cE '^\s*[0-9a-f]+:\s*14000001\s+b\b' || true)
    (( d1 < d0 )) || { echo "edgemerge: dead b .+4 $d0 -> $d1, bjalias no better" >&2; return 1; }
  fi
}

# r[verify native.asm.splice]
# r[verify native.asm.cfi]
t_asmcfi() {
  # global_asm with .cfi_*: Mach-O __eh_frame + raw `_name` symbols; aarch64.
  [ "$(uname -m)" = arm64 ] || return 0
  rustc $BE --edition 2021 tests/asmcfi/main.rs -o $out/asmcfi$exe && $out/asmcfi$exe
}

# r[verify par.facts.two-phase]
t_xfactsall() {
  # PLIRON_XFACTS_ALL: two-phase cross-CGU facts behind rustc's thin-local
  # LTO barrier. The first-submitted CGU (ordinal-prefix adoption sees
  # nothing) must import facts from later ones, and the program must run.
  PLIRON_XFACTS_ALL=1 PLIRON_TRACE=pliron::stats=info rustc $BE $stockcfg --edition 2021 -O -C codegen-units=4 tests/std/main.rs -o $out/xfactsall$exe 2> $out/xfactsall.txt \
    && $out/xfactsall$exe > /dev/null 2>&1 \
    && grep -qE "cgu\.0: imported [1-9]" $out/xfactsall.txt
}

t_stackmove() {
  # PLIRON_SM_COALESCE with the slot-liveness stack: a local moved whole
  # into another (and dropped on an unwind path) shares its slot; the
  # program, which panics through it once, must match stock rustc.
  PLIRON_SM_COALESCE=1 PLIRON_NOCAP_FIELDS=1 PLIRON_SLOTMERGE_MARK=1 PLIRON_SM_MARKFLOW=1 PLIRON_SM_PRECISE=1 \
    rustc $BE --edition 2021 -O tests/stackmove/main.rs -o $out/stackmove$exe \
    && [[ "$($out/stackmove$exe 2>/dev/null)" == "5 11130 true" ]]
}

t_nocapfields() {
  # PLIRON_NOCAP_FIELDS: a field read from an aggregate carries only what
  # was inserted there (enumerate's index doesn't capture the slice).
  PLIRON_NOCAP_FIELDS=1 PLIRON_FACTS=fx_ rustc $BE --edition 2021 -O -C codegen-units=1 tests/nocapfields/main.rs -o $out/nocapfields$exe 2> $out/nocapfields.txt && [[ "$($out/nocapfields$exe)" == "135" ]] || return 1
  sed -E 's/_RNvCs[A-Za-z0-9]+_4main[0-9]+//' $out/nocapfields.txt > $out/nocapfields.got
  grep -qxF "nocapture fx_enum: [0]" $out/nocapfields.got && grep -qxF "nocapture fx_enum_leak: [1]" $out/nocapfields.got \
    && grep -qxF "nocapture fx_pair: [0]" $out/nocapfields.got && grep -qxF "nocapture fx_grow: [0]" $out/nocapfields.got
}

t_dbgnested() {
  # -g on a `static mut` whose initializer borrows `&mut [..]`: the nested
  # static it interns is a synthetic def and gets no debug info.
  rustc $BE --edition 2021 -g tests/dbgnested/main.rs -o $out/dbgnested$exe && [[ "$($out/dbgnested$exe)" == "10 4" ]]
}

t_asmextern() {
  # asm! calling C by raw Mach-O name (`bl _malloc`): the undefined
  # reference must keep its `_` through objmerge's splice.
  [[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] || return 0
  rustc $BE --edition 2021 -Copt-level=1 tests/asmextern/main.rs -o $out/asmextern$exe && $out/asmextern$exe
}

# r[impl verify.dbg.neutral]
# r[verify model.dbg-neutral]
# r[verify iropt.dbg]
# r[verify native.dbg.format]
# r[verify native.dbg.inline]
# r[verify native.dbg.vars]
# r[verify native.dbg.types]
# r[verify native.dbg.neutral]
# r[verify verify.dbg.neutral]
t_debuginfo() {
  # -g: line tables and inlined frames, checked through std's own panic
  # backtrace (it reads the DWARF) at O0 and O2; variables at O0 (lldb);
  # the DWARF verifies; and -g changes no optimized code (identical text
  # with and without it).
  local src=tests/debuginfo/main.rs o bt l
  [[ -n "$exe" ]] && return 0
  for o in 0 2; do
    rustc $BE --edition 2021 -g -Copt-level=$o -Ccodegen-units=1 $src -o $out/debuginfo$o$exe
    bt=$(RUST_BACKTRACE=1 $out/debuginfo$o$exe 2>&1 || true)
    for f in leaf mid top main; do
      l=$(grep -n "// L:$f\$" $src | cut -d: -f1)
      echo "$bt" | grep -A1 -E "main::$f\$" | grep -q "main.rs:$l:" ||
        { echo "debuginfo O$o: no frame main::$f at main.rs:$l" >&2; echo "$bt" >&2; exit 1; }
    done
  done
  # lldb runs under a time limit: a wedged debugserver (task_for_pid stuck
  # after a Rosetta process hung, 2026-10-24) must fail this, not hang it.
  local tmo; tmo=$(command -v gtimeout || command -v timeout || true)
  lldbt() { ${tmo:+$tmo 120} lldb "$@"; }
  # Variables, through line breakpoints, when lldb is around: at O0 from
  # their slots (std types too: `NonNull`'s pattern-typed pointer, `Cap`'s
  # `__0`); at O2 from location lists (`acc` is loop-carried).
  if command -v lldb >/dev/null; then
    l=$(grep -n "// L:top\$" $src | cut -d: -f1)
    lldbt --batch -o "breakpoint set --file main.rs --line $l" -o run -o "frame variable p v" \
      -- $out/debuginfo0$exe > $out/debuginfo.lldb 2>&1 || true
    grep -q "p = (a = 5, b = -7)" $out/debuginfo.lldb && grep -q "length = 3" $out/debuginfo.lldb ||
      { echo "debuginfo: lldb shows no p/v at main.rs:$l" >&2; cat $out/debuginfo.lldb >&2; exit 1; }
    l=$(grep -n "// L:main2\$" $src | cut -d: -f1)
    lldbt --batch -o "breakpoint set --file main.rs --line $l" -o run -o "frame variable s w" \
      -- $out/debuginfo0$exe > $out/debuginfo.lldb 2>&1 || true
    grep -q 'pointer = "hi"' $out/debuginfo.lldb && grep -q "__0 = 2" $out/debuginfo.lldb ||
      { echo "debuginfo: lldb shows no String/Vec at main.rs:$l" >&2; cat $out/debuginfo.lldb >&2; exit 1; }
    l=$(grep -n "// L:shapes\$" $src | cut -d: -f1)
    lldbt --batch -o "breakpoint set --file main.rs --line $l" -o run -o "frame variable n o r" \
      -o "frame variable main::LIMIT" -- $out/debuginfo0$exe > $out/debuginfo.lldb 2>&1 || true
    grep -q "(unsigned int) n = 50" $out/debuginfo.lldb && grep -q "__0 = 6" $out/debuginfo.lldb &&
      grep -q "__0 = -9" $out/debuginfo.lldb && grep -q "main::LIMIT = 77" $out/debuginfo.lldb ||
      { echo "debuginfo: lldb shows no inner n / enum payloads / static at main.rs:$l" >&2; cat $out/debuginfo.lldb >&2; exit 1; }
    l=$(grep -n "// L:steps\$" $src | cut -d: -f1)
    lldbt --batch -o "breakpoint set --file main.rs --line $l" -o run -o next -o "frame select" \
      -- $out/debuginfo0$exe > $out/debuginfo.lldb 2>&1 || true
    grep -q -- "-> .*L:steps2" $out/debuginfo.lldb ||
      { echo "debuginfo: next from main.rs:$l stopped elsewhere" >&2; cat $out/debuginfo.lldb >&2; exit 1; }
    # Function breakpoints by bare name (subprograms live in namespaces).
    lldbt --batch -o "breakpoint set --name top" -o "breakpoint set --name shapes" \
      -- $out/debuginfo0$exe > $out/debuginfo.lldb 2>&1 || true
    [[ $(grep -c "where = .*main::\(top\|shapes\)" $out/debuginfo.lldb) == 2 ]] ||
      { echo "debuginfo: lldb can't break on top/shapes by name" >&2; cat $out/debuginfo.lldb >&2; exit 1; }
    l=$(grep -n "// L:sum\$" $src | cut -d: -f1)
    # `x` is dead by then, but its register still holds it.
    lldbt --batch -o "breakpoint set --file main.rs --line $l" -o run -o "frame variable k acc x" \
      -- $out/debuginfo2$exe > $out/debuginfo.lldb 2>&1 || true
    grep -q "k = 5" $out/debuginfo.lldb && grep -q "acc = 15" $out/debuginfo.lldb &&
      grep -q "x = 2" $out/debuginfo.lldb ||
      { echo "debuginfo: lldb shows no k/acc/x at O2 main.rs:$l" >&2; cat $out/debuginfo.lldb >&2; exit 1; }
  fi
  rustc $BE --edition 2021 -g -O -Ccodegen-units=1 --emit obj $src -o $out/debuginfo-g.o
  rustc $BE --edition 2021 -O -Ccodegen-units=1 --emit obj $src -o $out/debuginfo-nog.o
  # rustup ships no llvm-dwarfdump; use one from PATH or Homebrew's LLVM.
  local dd; dd=$(command -v llvm-dwarfdump || echo /opt/homebrew/opt/llvm/bin/llvm-dwarfdump)
  if [[ -x "$dd" ]]; then
    "$dd" --verify $out/debuginfo-g.o > $out/debuginfo.verify ||
      { cat $out/debuginfo.verify >&2; exit 1; }
  fi
  if [[ "$(uname -s)" == Linux ]]; then
    # ELF objects use per-function sections (stock LLVM spells them
    # `.text.<mangled>`; cranelift-object currently repeats `.text.subsection`),
    # so there is no single `.text` for objcopy to dump.  Concatenate the bytes
    # of every executable input section in section order instead.  Filtering by
    # SHF_EXECINSTR keeps the comparison to machine code and is independent of
    # section names; filtering before concatenating preserves the relative
    # function order even when debug sections are interspersed.
    elf_text() {
      "$py" - "$1" <<'PYEOF'
import struct
import sys

data = open(sys.argv[1], "rb").read()
if data[:4] != b"\x7fELF":
    raise SystemExit("not an ELF object")
elf64 = data[4] == 2
endian = "<" if data[5] == 1 else ">"
if elf64:
    shoff = struct.unpack_from(endian + "Q", data, 0x28)[0]
    shentsize = struct.unpack_from(endian + "H", data, 0x3A)[0]
    shnum = struct.unpack_from(endian + "H", data, 0x3C)[0]
    shfmt = endian + "IIQQQQIIQQ"
else:
    shoff = struct.unpack_from(endian + "I", data, 0x20)[0]
    shentsize = struct.unpack_from(endian + "H", data, 0x2E)[0]
    shnum = struct.unpack_from(endian + "H", data, 0x30)[0]
    shfmt = endian + "IIIIIIIIII"

def section(i):
    return struct.unpack_from(shfmt, data, shoff + i * shentsize)

# Extended section numbering keeps the real count in section zero's sh_size.
if shnum == 0:
    shnum = section(0)[5]

out = bytearray()
SHT_NOBITS = 8
SHF_EXECINSTR = 0x4
for i in range(shnum):
    sh = section(i)
    sh_type, flags, offset, size = sh[1], sh[2], sh[4], sh[5]
    if flags & SHF_EXECINSTR and sh_type != SHT_NOBITS:
        # Encode the boundary and alignment as well as the bytes: concatenating
        # raw section contents alone could hide code moving across a function
        # boundary or a debug-info-only function alignment change.
        out += struct.pack("<QQ", size, sh[8])
        out += data[offset:offset + size]
sys.stdout.buffer.write(out)
PYEOF
    }
    elf_text $out/debuginfo-g.o > $out/debuginfo-g.text
    elf_text $out/debuginfo-nog.o > $out/debuginfo-nog.text
  else
    local sec=.text; [[ "$(uname -s)" == Darwin ]] && sec=__TEXT,__text
    "$llvmoc" --dump-section "$sec=$out/debuginfo-g.text" $out/debuginfo-g.o /dev/null
    "$llvmoc" --dump-section "$sec=$out/debuginfo-nog.text" $out/debuginfo-nog.o /dev/null
  fi
  cmp -s $out/debuginfo-g.text $out/debuginfo-nog.text || { echo "debuginfo: -g changed the code" >&2; exit 1; }
}

t_dbgextpath() {
  # -g: a generic from another crate, compiled in its own directory from a
  # relative `src/lib.rs`, instantiated here. The line table must name the
  # file under that crate's root, not `src/lib.rs` against our comp_dir
  # (pulldown-cmark's escape.rs resolved to a nonexistent
  # `<bench>/src/escape.rs`).
  [[ -n "$exe" ]] && return 0
  local dd; dd=$(command -v llvm-dwarfdump || echo /opt/homebrew/opt/llvm/bin/llvm-dwarfdump)
  [[ -x "$dd" ]] || return 0
  local d; d=$(cd $out && pwd)/dbgextpath
  rm -rf $d; mkdir -p $d/dep/src $d/app
  printf '#[inline]\npub fn twice<T: Copy + core::ops::Add<Output = T>>(x: T) -> T {\n    x + x\n}\n' > $d/dep/src/lib.rs
  printf 'fn main() {\n    println!("{}", dep::twice(std::hint::black_box(21u32)));\n}\n' > $d/app/main.rs
  (cd $d/dep && rustc $BE --edition 2021 -g -O --crate-type rlib --crate-name dep src/lib.rs -o libdep.rlib)
  (cd $d/app && rustc $BE --edition 2021 -g -O -Ccodegen-units=1 --emit obj --extern dep=../dep/libdep.rlib main.rs -o main.o)
  "$dd" --debug-line $d/app/main.o > $d/lines.txt
  grep -q "\"$d/dep/src\"" $d/lines.txt ||
    { echo "dbgextpath: dep's src/lib.rs not under $d/dep in the line table" >&2; cat $d/lines.txt >&2; exit 1; }
}

# r[verify clif.lower.simdshift]
t_simdshift() {
  # Native vector shifts (splat and per-lane amounts) and narrowing casts
  # must match stock; on aarch64 memchr's movemask must stay in vector
  # registers (ushr.8h + sqxtun, or one shrn with PLIRON_BITCAST2), not go
  # lane by lane.
  # 64-bit vectors (and NEON's `vshr_n_u32`): upstream Cranelift's aarch64
  # backend rejected them (zmij ICEd five crates); vendored rules shift the
  # `.2s/.4h/.8b` arrangements natively (checked below).
  local want=$'3fe0259ce64e21d9\ne00617d9b4226fe0\n006f56df0000007f\n7f8faca96331823f'
  rustc $BE --edition 2021 -O tests/simdshift/main.rs -o $out/simdshift$exe &&
      [[ "$($out/simdshift$exe | tr -d '\r')" == "$want" ]] &&
  rustc $BE --edition 2021 tests/simdshift/main.rs -o $out/simdshift0$exe &&
      [[ "$($out/simdshift0$exe | tr -d '\r')" == "$want" ]] || return 1
  if [[ -x "$llvmod" && "$(uname -m)" == arm64 ]]; then
    rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/simdshift/main.rs -o $out/simdshift.o
    "$llvmod" -d --no-show-raw-insn $out/simdshift.o > $out/simdshift.dis
    awk '/movemask.*>:$/{p=1;next} /^$/{p=0} p' $out/simdshift.dis > $out/simdshift.mm
    { grep -q 'shrn' $out/simdshift.mm || { grep -q 'ushr.8h' $out/simdshift.mm && grep -q 'sqxtun' $out/simdshift.mm; }; } &&
      ! grep -q 'umov.h' $out/simdshift.mm ||
      { echo "simdshift: movemask not vectorized" >&2; return 1; }
    awk '/main4neon.*>:$/{p=1;next} /^$/{p=0} p' $out/simdshift.dis | grep -q 'ushr.2s' ||
      { echo "simdshift: vshr_n_u32 not a native .2s shift" >&2; return 1; }
  fi
}

t_simd_tf() {
  # Per-function #[target_feature] ISA propagation, inline-guard safety, and
  # native x86-64 / portable SIMD intrinsic lowering must match stock rustc.
  rustc --edition 2021 -O tests/simd_tf/main.rs -o $out/simd_tf_stock$exe || return 1
  local want
  want="$($out/simd_tf_stock$exe | tr -d '\r')" || return 1
  rustc $BE --edition 2021 -O tests/simd_tf/main.rs -o $out/simd_tf$exe &&
      [[ "$($out/simd_tf$exe | tr -d '\r')" == "$want" ]] &&
  rustc $BE --edition 2021 tests/simd_tf/main.rs -o $out/simd_tf0$exe &&
      [[ "$($out/simd_tf0$exe | tr -d '\r')" == "$want" ]] || return 1
}

# r[verify clif.lower.shift128k]
t_shift128k() {
  # i128 shifts by a constant lower as 64-bit halves; the generic path
  # (PLIRON_SHIFT128K=0) must compute the same. On aarch64 `mulhi`'s
  # `(x * y) >> 64` must not use the variable-shift sequence (`tst #0x40`).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/shift128k/main.rs -o $out/shift128k$exe &&
      $out/shift128k$exe | grep -qx 'shift128k ok' &&
  PLIRON_SHIFT128K=0 rustc $BE --edition 2021 -O -C codegen-units=1 tests/shift128k/main.rs -o $out/shift128k0$exe &&
      $out/shift128k0$exe | grep -qx 'shift128k ok' || return 1
  if [[ -x "$llvmod" && "$(uname -m)" == arm64 ]]; then
    rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/shift128k/main.rs -o $out/shift128k.o
    "$llvmod" -d --no-show-raw-insn $out/shift128k.o > $out/shift128k.dis
    awk '/mulhi.*>:$/{p=1;next} /^$/{p=0} p' $out/shift128k.dis > $out/shift128k.mulhi
    grep -q 'umulh' $out/shift128k.mulhi || { echo "shift128k: mulhi not found or no umulh" >&2; return 1; }
    if grep -q '#0x40' $out/shift128k.mulhi; then
      echo "shift128k: mulhi's >> 64 used the variable 128-bit shift" >&2; return 1
    fi
  fi
}

# r[verify clif.lower.immsynth]
t_immsynth() {
  # PLIRON_IMMSYNTH (default on): logical-immediate-aware constant synthesis.
  # 472 generated constants (byte replications, deviations, masks, runs,
  # random u64s) must materialize bit-exactly — the golden file is
  # compiler-independent — and the PLIRON_IMMSYNTH=0 movz/movn/movk-only path
  # must agree. On aarch64 the disassembly pins LLVM's shapes: each of the
  # serde_json SWAR constants in at most two instructions, a random u64 in
  # the four-instruction slice form.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/immsynth/main.rs -o $out/immsynth$exe &&
      $out/immsynth$exe > $out/immsynth.out &&
      diff -q tests/immsynth/golden.txt $out/immsynth.out >/dev/null &&
  PLIRON_IMMSYNTH=0 rustc $BE --edition 2021 -O -C codegen-units=1 tests/immsynth/main.rs -o $out/immsynth0$exe &&
      $out/immsynth0$exe > $out/immsynth0.out &&
      diff -q tests/immsynth/golden.txt $out/immsynth0.out >/dev/null || return 1
  if [[ -x "$llvmod" && "$(uname -m)" == arm64 ]]; then
    rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/immsynth/pin.rs -o $out/immsynthpin.o
    "$llvmod" -d --no-show-raw-insn $out/immsynthpin.o > $out/immsynthpin.dis
    local fn n
    for fn in serde_backslash serde_himask serde_lomask; do
      awk "/${fn}.*>:\$/{p=1;next} p { print; if (\$0 ~ /[[:space:]]ret([[:space:]]|$)/) exit }" $out/immsynthpin.dis > $out/immsynthpin.$fn
      n=$(grep -cE "^\s*[0-9a-f]+:" $out/immsynthpin.$fn)
      # 2 materialization instructions + ret = 3 lines.
      [[ -n "$n" && "$n" -le 3 ]] || { echo "immsynth: $fn materializes in more than 2 instructions ($n)" >&2; return 1; }
    done
    awk '/random_u64.*>:$/{p=1;next} p { print; if ($0 ~ /[[:space:]]ret([[:space:]]|$)/) exit }' $out/immsynthpin.dis > $out/immsynthpin.random
    n=$(grep -cE "^\s*[0-9a-f]+:" $out/immsynthpin.random)
    # 4 slice instructions + ret = 5 lines; the invariant is it never gets LONGER.
    [[ -n "$n" && "$n" -le 5 ]] || { echo "immsynth: random u64 regressed past 4 instructions ($n)" >&2; return 1; }
    awk '/exact_mask.*>:$/{p=1;next} p { print; if ($0 ~ /[[:space:]]ret([[:space:]]|$)/) exit }' $out/immsynthpin.dis > $out/immsynthpin.mask
    n=$(grep -cE "^\s*[0-9a-f]+:" $out/immsynthpin.mask)
    [[ -n "$n" && "$n" -le 2 ]] || { echo "immsynth: exact logical immediate not a single orr ($n)" >&2; return 1; }
  fi
}

# r[verify clif.lower.elabkeepc2]
t_elabkeepc2() {
  # PLIRON_ELABKEEP_C2: a constant needing two+ aarch64 instructions keeps
  # its licm hoist instead of being rematerialized inside the loop. Pin:
  # the masklex mask (movz+movk) must sit outside the backward-branch span
  # of the byte loop. Runs on aarch64 only; correctness everywhere.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/elabkeepc2/main.rs -o $out/elabkeepc2$exe &&
      $out/elabkeepc2$exe > /dev/null || return 1
  if [[ -x "$llvmod" && "$(uname -m)" == arm64 ]]; then
    PLIRON_ELABKEEP_C2=1 rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/elabkeepc2/main.rs -o $out/ekc2.o || return 1
    "$llvmod" -d --no-show-raw-insn $out/ekc2.o | awk '/masklex.*>:$/{p=1;next} /^$/{p=0} p' > $out/ekc2.dis
    "$py" - "$out/ekc2.dis" <<'PYEOF' || return 1
import sys, re
lines = open(sys.argv[1]).read().splitlines()
insts = []
for l in lines:
    m = re.match(r"^\s*([0-9a-f]+):\s+(\S+)", l)
    if m:
        insts.append((int(m.group(1), 16), m.group(2), l))
if not insts:
    print("elabkeepc2: no instructions parsed", file=sys.stderr)
    sys.exit(1)
# backward branches define loop spans; the branch target is the LAST hex
# in the disassembly line (tbz/cbz carry bit numbers as earlier hexes).
spans = []
for a, op, l in insts:
    if op.startswith("b") or op.startswith("tb") or op.startswith("cb"):
        # immediate bit-numbers are `#0xN`; the branch target is the first
        # bare `0xN` (the trailing `<sym+0xN>` relocation print is ignored).
        hexes = re.findall(r"(?<!#)0x([0-9a-f]+)", l.split("<")[0])
        if hexes:
            t = int(hexes[0], 16)
            if t < a:
                spans.append((t, a))
inside = lambda a: any(lo <= a <= hi for lo, hi in spans)
if not spans:
    print("elabkeepc2: no loop found in masklex", file=sys.stderr); sys.exit(1)
# movk is the discriminator: single-instruction constants (free remats)
# never need one; only a two-plus-instruction constant like the mask does.
movks = [a for a, op, _ in insts if op.startswith("movk")]
bad = [hex(a) for a in movks if inside(a)]
if bad:
    print(f"elabkeepc2: mask materialized inside loop at {bad} (spans {[hex(lo)+'-'+hex(hi) for lo,hi in spans]})", file=sys.stderr); sys.exit(1)
PYEOF
  fi
}

# r[verify iropt.constload.copy]
t_constcopy() {
  # PLIRON_CONSTCOPY (default on) replaces an alloca copied from a constant global with
  # the global (blake3's MSG_SCHEDULE[round]); copies that are written
  # afterwards or escape must stay. Outputs are pinned by asserts, and the
  # pass must fire.
  PLIRON_CONSTCOPY=0 rustc $BE --edition 2021 -O tests/constcopy/main.rs -o $out/constcopy0$exe &&
      $out/constcopy0$exe | grep -qx 'constcopy ok' &&
  PLIRON_TRACE=pliron::stats rustc $BE --edition 2021 -O tests/constcopy/main.rs -o $out/constcopy1$exe 2> $out/constcopy.txt &&
      $out/constcopy1$exe | grep -qx 'constcopy ok' || return 1
  grep -qE 'constcopy .*: [1-9][0-9]* allocas' $out/constcopy.txt ||
    { echo "constcopy: no alloca replaced on defaults" >&2; return 1; }
}

# r[verify lower.smallmem]
t_smallmem() {
  # PLIRON_SMALLMEM=256: constant-size memcpy/memmove/memset in the 129-256B
  # band expand inline (native; wasm keeps memory.copy) instead of calling
  # libc. Overlapping memmove both directions, plain copies and memsets
  # across the band, output pinned across stock, default and the knob.
  # Shape: with the knob the 136B probe has no mem* call, the 264B probe
  # keeps one; default is the reverse.
  local pin
  rustc --edition 2021 -O tests/smallmem/main.rs -o $out/smallmem-stock$exe || return 1
  pin=$($out/smallmem-stock$exe) || return 1
  PLIRON_SMALLMEM=128 rustc $BE --edition 2021 -O tests/smallmem/main.rs -o $out/smallmem0$exe &&
      [[ "$($out/smallmem0$exe)" == "$pin" ]] || return 1
  PLIRON_SMALLMEM=256 rustc $BE --edition 2021 -O tests/smallmem/main.rs -o $out/smallmem1$exe &&
      [[ "$($out/smallmem1$exe)" == "$pin" ]] || { echo "smallmem: knob-on output differs" >&2; return 1; }
  [[ -x "$llvmod" ]] || { echo "smallmem: no llvm-objdump, shape legs skipped" >&2; return 0; }
  PLIRON_SMALLMEM=128 rustc $BE --edition 2021 -O -C codegen-units=1 --emit obj tests/smallmem/main.rs -o $out/smallmem0.o 2>/dev/null || return 1
  PLIRON_SMALLMEM=256 rustc $BE --edition 2021 -O -C codegen-units=1 --emit obj tests/smallmem/main.rs -o $out/smallmem1.o 2>/dev/null || return 1
  local c136_off c136_on c264_on
  c136_off=$($llvmod -dr --no-show-raw-insn $out/smallmem0.o 2>/dev/null | sed -n '/smallmem_cp136>:/,/^$/p' | grep -cE 'memmove|memcpy' || true)
  c136_on=$($llvmod -dr --no-show-raw-insn $out/smallmem1.o 2>/dev/null | sed -n '/smallmem_cp136>:/,/^$/p' | grep -cE 'memmove|memcpy' || true)
  c264_on=$($llvmod -dr --no-show-raw-insn $out/smallmem1.o 2>/dev/null | sed -n '/smallmem_cp264>:/,/^$/p' | grep -cE 'memmove|memcpy' || true)
  [[ "$c136_off" -ge 1 ]] || { echo "smallmem: default cp136 has no mem* call ($c136_off)" >&2; return 1; }
  [[ "$c136_on" -eq 0 ]] || { echo "smallmem: knob-on cp136 still calls mem* ($c136_on)" >&2; return 1; }
  [[ "$c264_on" -ge 1 ]] || { echo "smallmem: knob-on cp264 lost its mem* call" >&2; return 1; }
}

# r[verify lower.memcmpfast]
t_memfastcmp() {
  # Constant-length memcmp/bcmp up to 16B lower inline. Output pins every
  # length, every differing byte position and both orderings against stock;
  # PLIRON_MEMFAST=0 is the correctness control. Shape: n=3/16 have no
  # libc memcmp reference by default, n=17 keeps one.
  local pin
  rustc --edition 2021 -O tests/memfastcmp/main.rs -o $out/memfastcmp-stock$exe || return 1
  pin=$($out/memfastcmp-stock$exe) || return 1
  PLIRON_MEMFAST=0 rustc $BE --edition 2021 -O tests/memfastcmp/main.rs -o $out/memfastcmp0$exe &&
      [[ "$($out/memfastcmp0$exe)" == "$pin" ]] || return 1
  rustc $BE --edition 2021 -O tests/memfastcmp/main.rs -o $out/memfastcmp1$exe &&
      [[ "$($out/memfastcmp1$exe)" == "$pin" ]] || { echo "memfastcmp: output differs" >&2; return 1; }
  [[ -x "$llvmod" ]] || { echo "memfastcmp: no llvm-objdump, shape legs skipped" >&2; return 0; }
  rustc $BE --edition 2021 -O -C codegen-units=1 --emit obj tests/memfastcmp/main.rs -o $out/memfastcmp1.o 2>/dev/null || return 1
  local c3 c16 c17
  c3=$($llvmod -dr --no-show-raw-insn $out/memfastcmp1.o 2>/dev/null | sed -nE '/<_?memcmpfast3>:/,/^$/p' | grep -cE '(R_X86_64|IMAGE_REL_AMD64|ARM64_RELOC|X86_64_RELOC).*memcmp' || true)
  c16=$($llvmod -dr --no-show-raw-insn $out/memfastcmp1.o 2>/dev/null | sed -nE '/<_?memcmpfast16>:/,/^$/p' | grep -cE '(R_X86_64|IMAGE_REL_AMD64|ARM64_RELOC|X86_64_RELOC).*memcmp' || true)
  c17=$($llvmod -dr --no-show-raw-insn $out/memfastcmp1.o 2>/dev/null | sed -nE '/<_?memcmpfast17>:/,/^$/p' | grep -cE '(R_X86_64|IMAGE_REL_AMD64|ARM64_RELOC|X86_64_RELOC).*memcmp' || true)
  [[ "$c3" -eq 0 && "$c16" -eq 0 ]] || { echo "memfastcmp: short probes still reference memcmp ($c3/$c16)" >&2; return 1; }
  [[ "$c17" -ge 1 ]] || { echo "memfastcmp: n=17 lost its memcmp call" >&2; return 1; }
}

t_memstride() {
  # PLIRON_MEMFAST_STRIDE: a runtime-size copy whose size is a known
  # multiple of a stride keeps only the inline tiers that hold a multiple
  # (stride over 32: the plain libc call). Every length is copied and
  # hashed; the output is pinned from stock. Legs: the knob on, wrong
  # strides forced at every site (the dropped tiers' sizes must reach
  # libc), the knob off; shape: copy_s40 (stride 40) is shorter with it.
  local pin f n0 n1
  rustc --edition 2021 -O tests/memstride/main.rs -o $out/memstride-stock$exe || return 1
  pin=$($out/memstride-stock$exe) || return 1
  for f in "" 2 3 4 8 12 16 33; do
    PLIRON_MEMFAST_STRIDE=1 PLIRON_MEMFAST_STRIDE_FORCE=$f rustc $BE --edition 2021 -O tests/memstride/main.rs -o $out/memstride$exe &&
      [[ "$($out/memstride$exe)" == "$pin" ]] || { echo "memstride: output differs (force '$f')" >&2; return 1; }
  done
  PLIRON_MEMFAST_STRIDE=0 rustc $BE --edition 2021 -O tests/memstride/main.rs -o $out/memstride$exe &&
    [[ "$($out/memstride$exe)" == "$pin" ]] || { echo "memstride: output differs (knob off)" >&2; return 1; }
  [[ -x "$llvmod" ]] || { echo "memstride: no llvm-objdump, shape leg skipped" >&2; return 0; }
  PLIRON_MEMFAST_STRIDE=0 rustc $BE --edition 2021 -O --emit obj tests/memstride/main.rs -o $out/memstride0.o || return 1
  PLIRON_MEMFAST_STRIDE=1 rustc $BE --edition 2021 -O --emit obj tests/memstride/main.rs -o $out/memstride1.o || return 1
  n0=$($llvmod -d --no-show-raw-insn $out/memstride0.o | sed -nE '/copy_s40>:/,/^$/p' | grep -cE '^ +[0-9a-f]+:' || true)
  n1=$($llvmod -d --no-show-raw-insn $out/memstride1.o | sed -nE '/copy_s40>:/,/^$/p' | grep -cE '^ +[0-9a-f]+:' || true)
  [[ "$n1" -gt 0 && "$n1" -lt "$n0" ]] || { echo "memstride: copy_s40 not shorter with the knob ($n0 -> $n1)" >&2; return 1; }
}

t_copyleaf() {
  # PLIRON_MEMFAST_LEAF: runtime-size copies whose inline size tiers survive
  # the pipeline become calls to the CGU's leaf copy helper (aarch64, with
  # FASTCC). Every length goes through each site; the output is pinned from
  # stock. Legs: =1, =2, =2 with the helper for one site, the knob off;
  # shape (aarch64): the helper is in the object.
  local pin l
  rustc --edition 2021 -O tests/copyleaf/main.rs -o $out/copyleaf-stock$exe || return 1
  pin=$($out/copyleaf-stock$exe) || return 1
  for l in 0 1 2 2:1; do
    PLIRON_MEMFAST_LEAF=${l%%:*} PLIRON_MEMFAST_LEAF_MIN=${l#*:} rustc $BE --edition 2021 -O tests/copyleaf/main.rs -o $out/copyleaf$exe &&
      [[ "$($out/copyleaf$exe)" == "$pin" ]] || { echo "copyleaf: output differs (leaf '$l')" >&2; return 1; }
  done
  [[ "$(uname -m)" == arm64 || "$(uname -m)" == aarch64 ]] || return 0
  [[ -x "$llvmod" ]] || { echo "copyleaf: no llvm-objdump, shape leg skipped" >&2; return 0; }
  PLIRON_MEMFAST_LEAF=1 rustc $BE --edition 2021 -O --emit obj tests/copyleaf/main.rs -o $out/copyleaf1.o || return 1
  $llvmod -t $out/copyleaf1.o | grep -q __pliron_copy_leaf || { echo "copyleaf: no helper with the knob" >&2; return 1; }
}

# r[verify iropt.ipo.willreturn]
t_willret() {
  # willreturn must deny loops and recursion (Rust has no forward-progress
  # rule): the program checks that a call to a spinning fn is not erased,
  # and the dumped facts must match.
  PLIRON_FACTS=wr_ rustc $BE --edition 2021 -O -C codegen-units=1 tests/willret/main.rs -o $out/willret$exe 2> $out/willret.txt && $out/willret$exe
  sed -E 's/_RNvCs[A-Za-z0-9]+_4main[0-9]+//' $out/willret.txt > $out/willret.got
  local bad=0
  while read -r want; do
    grep -qxF "$want" $out/willret.got || { echo "willret: missing '$want'" >&2; bad=1; }
  done <<'EOF'
willreturn wr_spin: false
willreturn wr_ping: false
willreturn wr_pong: false
willreturn wr_leaf: true
EOF
  return $bad
}

# r[verify front.intrinsic.blackbox]
t_bbnn() {
  # black_box(&str)'s data-pointer leaf is non-null by type. Seeding that
  # fact through the barrier lets niche fold Chars::next's redundant null
  # branch after the ptr == end test (chars_alpha's inlined bench shape).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/bbnn/main.rs -o $out/bbnn$exe && $out/bbnn$exe
  PLIRON_BBNN=1 PLIRON_CLIF=4main rustc $BE --edition 2021 -O -C codegen-units=1 tests/bbnn/main.rs -o $out/bbnn-clif$exe 2> $out/bbnn.clif || return 1
  "$py" - "$out/bbnn.clif" <<'PYEOF'
import re, sys
s = open(sys.argv[1]).read()
end = s.rfind(" final ====")
if end < 0:
    sys.exit("no final main CLIF dump")
s = s[s.rfind("==== clif", 0, end):]
# In the scan-loop head the end test must go straight to the byte load.
# Before bbnn, its false arm was a second block containing
# `icmp eq ptr, 0` (the Option<&u8> niche test). Any such two-block pair
# in main's final dump means the fact did not reach jumpthread.
pat = re.compile(
    r"block\d+\(v\d+: i64\):\n"
    r"\s+v\d+ = icmp(?:\.i64)? eq (v\d+), v\d+\n"
    r"\s+brif v\d+, block\d+, block\d+\n"
    r"\n"
    r"\s+block\d+:\n"
    r"\s+v\d+ = icmp\.i64 eq \1, v\d+  ; .* = 0"
)
if pat.search(s):
    sys.exit("black_box(&str) niche null test survived PLIRON_BBNN")
PYEOF
}

# r[verify iropt.ipo.ret]
t_retattr() {
  # nnret/retarg must both fire (stats) and never lie (asserts): a wrongly
  # inferred nonnull-return or returned-arg folds these null/equality checks
  # the wrong way.
  PLIRON_STATS=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/retattr/main.rs -o $out/retattr$exe 2> $out/retattr.stats && $out/retattr$exe
  grep -Eq 'nnret .*: [1-9][0-9]* of' $out/retattr.stats || { echo "nnret inferred nothing" >&2; exit 1; }
  grep -Eq 'retarg .*: [1-9][0-9]* returned-arg bodies' $out/retattr.stats || { echo "retarg inferred nothing" >&2; exit 1; }
  grep -Eq 'retarg .*: [0-9]+ returned-arg bodies, [1-9][0-9]* call results folded' $out/retattr.stats || { echo "retarg folded nothing" >&2; exit 1; }
}

# r[verify clif.vendor.align]
# r[verify native.obj.loopalign]
t_loopalign() {
  # Loop headers are 16-byte aligned (vcode marks back-edge targets in
  # emission order and pads before their labels — LLVM's `.p2align 4` loop
  # tops). Every backward-jump target must sit on a 16-byte boundary;
  # PLIRON_ALIGN=0 disables.
  if [[ -x "$llvmod" && "$(uname -m)" == x86_64 ]]; then
    rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/loopalign/main.rs -o $out/loopalign.o &&
        "$llvmod" -d --no-show-raw-insn $out/loopalign.o | sed -n '/spin.*>:/,/^$/p' > $out/loopalign.dis
    back=0; bad=0
    while read -r line; do
      if [[ "$line" =~ ^[[:space:]]*([0-9a-f]+):.*j[a-z]+[[:space:]]+0x([0-9a-f]+) ]]; then
        addr=$((16#${BASH_REMATCH[1]})); tgt=$((16#${BASH_REMATCH[2]}))
        if (( tgt < addr )); then
          back=$((back+1))
          (( tgt % 16 != 0 )) && bad=$((bad+1))
        fi
      fi
    done < $out/loopalign.dis
    (( back > 0 )) || { echo "loopalign: no back-edge found" >&2; exit 1; }
    # On Windows the placed layout can put a conditional branch falling
    # through into a loop head; padding is deliberately skipped there
    # (the NOPs would run per trip). Verify the pad machinery itself
    # with placement off.
    if (( bad != 0 )) && [[ -n "$exe" ]]; then
      PLIRON_PLACE=0 rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/loopalign/main.rs -o $out/loopalign0.o &&
        "$llvmod" -d --no-show-raw-insn $out/loopalign0.o | sed -n '/spin.*>:/,/^$/p' > $out/loopalign0.dis
      back=0; bad=0
      while read -r line; do
        if [[ "$line" =~ ^[[:space:]]*([0-9a-f]+):.*j[a-z]+[[:space:]]+0x([0-9a-f]+) ]]; then
          addr=$((16#${BASH_REMATCH[1]})); tgt=$((16#${BASH_REMATCH[2]}))
          if (( tgt < addr )); then
            back=$((back+1))
            (( tgt % 16 != 0 )) && bad=$((bad+1))
          fi
        fi
      done < $out/loopalign0.dis
      (( back > 0 )) || { echo "loopalign: no back-edge found (PLACE=0)" >&2; exit 1; }
    fi
    (( bad == 0 )) || { echo "loopalign: $bad unaligned back-edge target(s)" >&2; exit 1; }
  fi
}

t_commute() {
  # commute must order the fewer-use operand first on commutative binops so
  # two-address isel clobbers the dead operand (a loop-invariant splat in
  # `a * b[i]` must become `mulpd splat, load`, not `movdqa` + `mulpd`).
  PLIRON_STEPCACHE=0 PLIRON_STATS=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/commute/main.rs -o $out/commute$exe 2> $out/commute.stats && $out/commute$exe
  grep -Eq 'commute [1-9][0-9]* .*saxpy' $out/commute.stats || { echo "commute did not fire on saxpy" >&2; exit 1; }
}

t_xpack() {
  # xpack pairs isomorphic scalar insts in one block into two-lane vector ops;
  # the quad_roots sqrts must pack into sqrtpd (x64 SSE2).
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/xpack/main.rs -o $out/xpack$exe && $out/xpack$exe &&
    echo "xpack ok" || exit 1
  if [[ -x "$llvmod" && "$(uname -m)" == x86_64 ]]; then
    rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/xpack/main.rs -o $out/xpack.o &&
        "$llvmod" -d --no-show-raw-insn $out/xpack.o > $out/xpack.dis &&
        grep -q sqrtpd $out/xpack.dis || { echo "xpack: no sqrtpd emitted" >&2; exit 1; }
  fi
}

t_loopvec() {
  # an inlined matmul's bounds-checked inner loop must version (bcheck) and
  # vectorize (loopvec) even though sibling loops crowd the pass budget and
  # the checks unwind through try_call panic paths.
  rustc $BE --edition 2021 -O -C codegen-units=1 tests/loopvec/main.rs -o $out/loopvec$exe && $out/loopvec$exe
  if [[ -x "$llvmod" ]]; then
    rustc $BE --emit obj --edition 2021 -O -C codegen-units=1 tests/loopvec/main.rs -o $out/loopvec.o
    # File, not pipe: `grep -q` closing early would SIGPIPE llvm-objdump and
    # pipefail would turn a match into a failure.
    "$llvmod" -d --no-show-raw-insn $out/loopvec.o > $out/loopvec.dis
    if [[ "$(uname -m)" == x86_64 ]]; then
        grep -qE 'mulpd|addpd' $out/loopvec.dis || { echo "loopvec: no packed f64 emitted" >&2; exit 1; }
        grep -qE 'pcmpeqb' $out/loopvec.dis || { echo "loopvec: no byte-mask count emitted" >&2; exit 1; }
    else
        grep -qE 'fmla\.2d|fmul\.2d|fadd\.2d' $out/loopvec.dis || { echo "loopvec: no f64x2 emitted" >&2; exit 1; }
        grep -qE 'cmeq\.16b' $out/loopvec.dis || { echo "loopvec: no byte-mask count emitted" >&2; exit 1; }
    fi
  fi
}

# r[verify iropt.inline.hot]
# r[verify native.pgo.ctor]
t_pgo() {
  # gen -> run -> use -> verify (docs/pgo.md): an instrumented build dumps
  # a .prof at exit, the pliron-prof CLI reads it, and a PGO_USE build
  # matches every function back and runs identically.
  (cd tools/pliron-prof && cargo build --release) &&
  (cd tools/pliron-prof-rt && cargo build --release) &&
  # thin .a: only the runtime object (bundled core/compiler_builtins
  # members' __rustc shims collide with the link's own std)
  local rt=$PWD/$out/libpliron_prof_rt.a
  # staticlib lands as `libX.a` on unix-ish, `X.lib` on windows-msvc —
  # same ar archive either way (llvm-ar reads both).
  local rt_full=$PWD/tools/pliron-prof-rt/target/release/libpliron_prof_rt.a
  [ -f "$rt_full" ] ||
    rt_full=$PWD/tools/pliron-prof-rt/target/release/pliron_prof_rt.lib
  local cli=$PWD/tools/pliron-prof/target/release/pliron-prof
  local prof=$out/pgo.prof
  (mkdir -p $out/pga && cd $out/pga &&
    "$llvmar" x $rt_full &&
    for o in pliron_prof_rt-*.o; do
      for s in $("$llvmnm" -g --defined-only "$o" | awk '{print $3}' |
        grep -E 'rust_begin_unwind|rust_eh_personality'); do
        "$llvmoc" --redefine-sym "$s=__pliron_rt_shim_$s" "$o"
      done
    done &&
    "$llvmar" rcs $rt pliron_prof_rt-*.o) &&
  rm -f $prof
  PLIRON_PGO=1 rustc $BE --edition 2021 -O -C codegen-units=1 tests/pgo/main.rs \
    -o $out/pgo_i$exe -Clink-arg="$rt" &&
    PLIRON_PROFILE_FILE=$prof $out/pgo_i$exe > $out/pgo_i.out &&
    $cli dump $prof > $out/pgo.dump &&
    grep -q 'functions' $out/pgo.dump &&
    # pgo::load reads the merged PLPROF01 map, not the raw PLRAW01 dump —
    # without this merge the use-side is rejected ("bad profile") and the
    # '0 functions matched' check below passes vacuously.
    $cli merge $prof -o $out/pgo.merged &&
    PLIRON_PGO_USE=$out/pgo.merged rustc $BE --edition 2021 -O -C codegen-units=1 tests/pgo/main.rs \
      -o $out/pgo_u$exe 2> $out/pgo_use.txt &&
    grep -Eq ': [1-9][0-9]* functions matched' $out/pgo_use.txt &&
    $out/pgo_u$exe | diff - $out/pgo_i.out
  # wasm leg: the instrumented module carries no runtime; the host pulls
  # the same .prof out of linear memory via __pliron_prof_hdrs.
  if command -v node > /dev/null 2>&1 && command -v cargo > /dev/null 2>&1; then
    # Keyed on the backend: cargo doesn't track the dylib, so a reused
    # dir would keep core from an older backend.
    local wdir=$PWD/$out/wasm-pgo-$(cksum < target/$PROF/$lib | cut -d' ' -f1)
    mkdir -p "$wdir" && touch "$wdir"
    # Prune only keys idle for an hour: a concurrent run may own a younger one.
    find "$PWD/$out" -mindepth 1 -maxdepth 1 -type d -name 'wasm-pgo*' -mmin +60 \
      ! -path "$wdir" -exec rm -rf {} + 2>/dev/null || true
    # RUSTFLAGS must be fully windows-spelled on msys: cargo's POSIX-path
    # translation mangles flag values containing ':' when any flag's path
    # is /c/-spelled. Build both off one native root.
    local wroot=$PWD
    case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) wroot=$(cygpath -m "$wroot") ;; esac
    cargo build -q --release --manifest-path tools/pliron-wasm-ld/Cargo.toml &&
    (cd tests/wasm &&
      RUSTFLAGS="-Zcodegen-backend=$wroot/target/$PROF/$lib -Clinker=$wroot/tools/pliron-wasm-ld/target/release/pliron-wasm-ld$exe" \
        CARGO_TARGET_DIR=$wdir PLIRON_PGO=1 \
        cargo build -q --release --target wasm32-unknown-unknown \
        -Zbuild-std=core,compiler_builtins \
        -Zbuild-std-features=compiler-builtins-mem) &&
    node tests/wasm/run.mjs \
      $wdir/wasm32-unknown-unknown/release/wasmtest.wasm &&
    node tests/wasm/pgo_extract.mjs \
      $wdir/wasm32-unknown-unknown/release/wasmtest.wasm $out/pgo-wasm.prof &&
    $cli dump $out/pgo-wasm.prof > $out/pgo-wasm.dump &&
    grep -q 'functions' $out/pgo-wasm.dump
  fi
}

t_proc_macro() {
  # proc macro built by us, loaded by stock rustc: exercises the C ABI (byval/sret) across the bridge
  rustc $BE --edition 2021 --crate-type proc-macro tests/proc_macro/pm.rs -o $out/libpm.$so &&
      rustc --edition 2021 tests/proc_macro/main.rs --extern pm=$out/libpm.$so -o $out/pm_user$exe && $out/pm_user$exe
}

# r[verify native.lto.fat]
# r[verify native.lto.payload]
t_lto() {
  # Fat LTO (-Clto): rustc leaves upstream Rust objects off the link line and
  # expects the backend's single LTO module to carry the whole crate graph
  # (src/lto.rs). main -> mid -> base: cross-crate generics, a #[used]
  # constructor nothing references, TLS, unwinding both ways across the
  # boundary, std. Built at O0 and -O, without and with -Clto, plus a -Clto
  # staticlib driven from C.
  local d=$out/lto o lto; rm -rf $d; mkdir -p $d
  local r="rustc $BE --edition 2024"
  local ext="--extern base=$d/libbase.rlib --extern mid=$d/libmid.rlib -L $d"
  for o in -Copt-level=0 -O; do
    $r $o --crate-type rlib --crate-name base tests/lto/base.rs -o $d/libbase.rlib &&
      $r $o --crate-type rlib --crate-name mid tests/lto/mid.rs --extern base=$d/libbase.rlib \
        -o $d/libmid.rlib || return 1
    for lto in -Clto=no -Clto; do
      $r $o $lto tests/lto/main.rs $ext -o $d/main$exe &&
        $d/main$exe | diff --strip-trailing-cr - tests/lto/expected.out ||
        { echo "lto: main $o $lto failed" >&2; return 1; }
    done
  done
  # rlib objects carry the LTO payload section; linked images never do.
  $llvmod -h $d/libbase.rlib | grep -qE "pliron[._]lto" ||
    { echo "lto: no payload section in libbase.rlib" >&2; return 1; }
  if $llvmod -h $d/main$exe | grep -qE "pliron[._]lto"; then
    echo "lto: payload section leaked into the executable" >&2; return 1
  fi
  printf '%s\n' '#[unsafe(no_mangle)]' 'pub extern "C" fn lto_entry(x: u32) -> u32 {' \
    '    let r = std::panic::catch_unwind(|| base::checked(x)).unwrap_or(1);' \
    '    r + mid::sums().0 as u32 + base::total(&[x as u16]) as u32' '}' > $d/slib.rs
  printf '%s\n' '#include <stdio.h>' 'unsigned lto_entry(unsigned);' \
    'int main(void) { printf("%u %u\n", lto_entry(2), lto_entry(9)); return 0; }' > $d/cmain.c
  $r -O -Clto --crate-type staticlib $d/slib.rs $ext -o $d/libslib.a &&
    cc $d/cmain.c $d/libslib.a -lpthread -ldl -lm -o $d/cmain &&
    [[ "$($d/cmain 2>/dev/null | tail -1)" == "278 266" ]] || { echo "lto: staticlib leg failed" >&2; return 1; }
  # Real cross-crate IR-LTO verification: a non-#[inline] loop in crate `xc`
  # is internalized, inlined across the crate boundary into `lto_fold`, and
  # constant-folded down to zero calls under `-O -Clto`.
  cat > $d/xc.rs <<'RS'
pub fn cross_crate_loop_hash(mut x: u64, n: u32) -> u64 {
    let mut i = 0u32;
    let mut acc = 0x1234_5678u64;
    while i < n {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        acc ^= x.rotate_left(17);
        acc = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        i += 1;
    }
    acc ^ x
}
RS
  cat > $d/xmain.rs <<'RS'
#[unsafe(no_mangle)]
pub extern "C" fn lto_fold() -> u64 {
    xc::cross_crate_loop_hash(42, 4)
}
fn main() { println!("{}", lto_fold()); }
RS
  $r -O --crate-type rlib --crate-name xc $d/xc.rs -o $d/libxc.rlib &&
    $r -O -Clto --extern xc=$d/libxc.rlib $d/xmain.rs -o $d/xmain$exe &&
    [[ "$($d/xmain$exe)" == "5168389895274775474" ]] ||
    { echo "lto: cross-crate IR-LTO fold failed" >&2; return 1; }
  if $llvmod -d --disassemble-symbols=lto_fold $d/xmain$exe 2>/dev/null | grep -qE "\b(call|callq|bl)\b"; then
    echo "lto: lto_fold was not inlined across crate boundary" >&2; return 1
  fi
  # `-Clto=thin` (cargo's lto = "thin") falls back to fat LTO, but without
  # the whole-program IR merge: nushell's `nu_plugin_polars` took one rustc
  # past 32 GiB with it. Witness: `thin_mix` calls a private
  # `#[inline(never)]` helper, so rustc does not inline it across crates
  # on its own. The IR merge internalizes and inlines it (no symbol left);
  # the native link keeps it. `PLIRON_LTO_IR_THIN=1` merges under thin too.
  cat > $d/xt.rs <<'RS'
#[inline(never)]
fn noise(x: u64) -> u64 {
    std::hint::black_box(x ^ 0x55)
}
pub fn thin_mix(x: u64, n: u32) -> u64 {
    let mut a = x;
    for _ in 0..n {
        a = noise(a).rotate_left(7);
    }
    a
}
RS
  cat > $d/xtmain.rs <<'RS'
fn main() {
    let n = std::env::args().count() as u32 + 2;
    println!("{}", xt::thin_mix(42, n));
}
RS
  $r -O --crate-type rlib --crate-name xt $d/xt.rs -o $d/libxt.rlib || return 1
  local lt want sym
  for lt in "-Clto=thin 1" "-Clto 0"; do
    set -- $lt
    $r -O $1 --extern xt=$d/libxt.rlib $d/xtmain.rs -o $d/xtmain$exe 2>/dev/null &&
      [[ "$($d/xtmain$exe)" == "267741824" ]] ||
      { echo "lto: thin_mix under $1 failed" >&2; return 1; }
    sym=$($llvmnm $d/xtmain$exe 2>/dev/null | grep -c 8thin_mix || true)
    [[ "$sym" == "$2" ]] ||
      { echo "lto: $1 left $sym thin_mix symbols, want $2 (IR merge under thin?)" >&2; return 1; }
  done
}

# r[verify wasm.pipeline]
# r[verify wasm.obj.module]
# r[verify wasm.obj.imports]
# r[verify wasm.obj.link]
# r[verify wasm.audit.copyfwd]
# r[verify wasm.ld.args]
# r[verify wasm.ld.gc]
# r[verify wasm.ld.layout]
t_wasm_smoke() {
  # Emit pipeline only: leaf crates -> pliron wasm objects -> pliron-wasm-ld
  # -> node. No -Zbuild-std, so ~seconds; the std-through-pliron legs are
  # `tests/wasm/run.sh` (the `wasm` stanza).
  command -v node >/dev/null \
    && rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown \
    || return 0
  tests/wasm/smoke.sh
}

# r[verify native.win.stock-std]
# r[verify native.win.emulated]
t_sysroot() {
  (cd tests/sysroot && export RUSTFLAGS="$BE" CARGO_TARGET_DIR=../../target/sysroot &&
    T="$(rustc -vV | sed -n 's/host: //p')" &&
    cargo build -Zbuild-std=std,panic_unwind --target "$T" --bins &&
    ../../target/sysroot/$T/debug/sysroot-test$exe &&
    ../../target/sysroot/$T/debug/unwind-test$exe)
}

t_mold() {
  # Both pure-Rust linkers are ELF-only (Mach-O lives in the commercial sold
  # fork), so this path targets *-linux-musl: static, self-contained CRT.
  # wild speaks the lld-compatible dialect; mold speaks GNU ld.
  case "$(uname -m)" in
    arm64|aarch64) mtarget=aarch64-unknown-linux-musl ;;
    x86_64)        mtarget=x86_64-unknown-linux-musl ;;
    *) echo "mold test: unsupported host arch" >&2; exit 1 ;;
  esac
  if command -v wild >/dev/null; then
    LD="$(command -v wild)"; flavor=ld.lld
  else
    LD="$(command -v mold || echo "$PWD/../mold/target/release/mold")"; flavor=ld
  fi
  rustup target list --installed | grep -qx "$mtarget" ||
    rustup target add "$mtarget"
  rustc $BE --edition 2024 -O --target "$mtarget" \
    -Clinker="$LD" -Clinker-flavor=$flavor \
    tests/std/main.rs -o "$out/std_rustld"
  if [[ "$(uname -s)" == Linux ]]; then "$out/std_rustld";
  elif command -v docker >/dev/null; then
    docker run --rm -v "$PWD/$out:/t" -w /t alpine ./std_rustld
  elif command -v "qemu-${mtarget%%-*}" >/dev/null; then
    "qemu-${mtarget%%-*}" "$out/std_rustld"
  else
    echo "rust-ld: linked $out/std_rustld (no docker/qemu to run it)"
  fi
}

want nostd && t_nostd
want std && t_std
# unwind can't intercept stock-std SEH throws on Windows; --sysroot covers
# it — or PLIRON_SEH=1, which emits real SEH tables.
{ [[ -z "$exe" ]] || [[ -n "$seh" ]]; } && want unwind && t_unwind
# asm test has x86-64 and aarch64 variants; other targets unsupported.
case "$(uname -m)" in x86_64|aarch64|arm64) want asm && t_asm ;; esac
want unroll && t_unroll
want licm && t_licm
want loadpre && t_loadpre
want pairfuse && t_pairfuse
want zext128 && t_zext128
want atomic128 && t_atomic128
want edgespec && t_edgespec
want cparm && t_cparm
want celim && t_celim
want punroll && t_punroll
want icmpfold && t_icmpfold
want rangefold && t_rangefold
want coldargs && t_coldargs
want coldcopy && t_coldcopy
want fastcc && t_fastcc
want scopedna && t_scopedna
want neonpair && t_neonpair
want pmull && t_pmull
want rshrn && t_rshrn
want pmulhrsw && t_pmulhrsw
want a64crypto && t_a64crypto
want trapwarn && t_trapwarn
want a64tbl && t_a64tbl
want pngfilt && t_pngfilt
want slpacc && t_slpacc
want slpbytes && t_slpbytes
want pngchunk && t_pngchunk
want pngzip && t_pngzip
want pmulllane && t_pmulllane
want ldn && t_ldn
want addlp && t_addlp
want veclast && t_veclast
want uabd && t_uabd
want frinta && t_frinta
want cinc && t_cinc
want undefmemset && t_undefmemset
want a64isb && t_a64isb
want a64atomfree && t_a64atomfree
want sortfnptr && t_sortfnptr
want unrollexit && t_unrollexit
want tapsample && t_tapsample
want slprec && t_slprec
want ehcatch && t_ehcatch
want ehresume && t_ehresume
want ehomit && t_ehomit
want bcheck && t_bcheck
want unswitch && t_unswitch
want slotmerge && t_slotmerge
want o0std && t_o0std
want bittab && t_bittab
want polsw && t_polsw
want tailrec && t_tailrec
want sroa && t_sroa
want inlinecm && t_inlinecm
want inlinelean && t_inlinelean
want closurehint && t_closurehint
want inlinev8cap && t_inlinev8cap
want inlineonce4 && t_inlineonce4
want maskelimloop && t_maskelimloop
want wasmv128 && t_wasmv128
want spills && t_spills
want slotpromlt && t_slotpromlt
want byvalhome && t_byvalhome
want bbnn && t_bbnn
want booltrunc && t_booltrunc
want retattr && t_retattr
want willret && t_willret
want constcopy && t_constcopy
want smallmem && t_smallmem
want cacheident && t_cacheident
want pardet && t_pardet
want dbginv && t_dbginv
want memfastcmp && t_memfastcmp
want memstride && t_memstride
want copyleaf && t_copyleaf
want shift128k && t_shift128k
want immsynth && t_immsynth
want elabkeepc2 && t_elabkeepc2
want simdshift && t_simdshift
want simd_tf && t_simd_tf
want shani && t_shani
want invokeblk && t_invokeblk
# resumehoist looks for inlined `_Unwind_Resume` invokes; on Windows MIR
# resumes lower to `pliron.eh.rethrow` via cleanup_ret (funclet path), so
# the hoist counter can never fire — and catch_unwind can't catch stock-std
# SEH throws anyway.
[[ -z "$exe" ]] && want resumehoist && t_resumehoist
want inlinerec && t_inlinerec
want inlinerecx && t_inlinerecx
want inlinerecself && t_inlinerecself
want mcrdwrap && t_mcrdwrap
want xfactsplugin && t_xfactsplugin
want deadfree && t_deadfree
want lowerfree && t_lowerfree
want dbgcompact && t_dbgcompact
want codecache && t_codecache
want incrxfacts && t_incrxfacts
want cgucache && t_cgucache
want ircompact && t_ircompact
want constinter && t_constinter
want lowerfree-wasm && t_lowerfree_wasm
want xcgurot && t_xcgurot
want xcgufnptr && t_xcgufnptr
want xcguhome && t_xcguhome
want xcgulink && t_xcgulink
want xdedup && t_xdedup
want repart && t_repart
want chunk && t_chunk
want selmul && t_selmul
want elabloops && t_elabloops
want ehlivein && t_ehlivein
# catch_unwind can't intercept stock-std SEH throws on Windows (see `unwind`).
[[ -z "$exe" ]] && want noret && t_noret
# Same stock-std SEH limitation as `unwind` above: every check here is a
# caught panic, which our emulated-EH catch can't see on Windows.
[[ -z "$exe" ]] && want dseunwind && t_dseunwind
[[ -z "$exe" ]] && want unwindmem && t_unwindmem
[[ -z "$exe" ]] && want unwindstd && t_unwindstd
want mirshapes && t_mirshapes
want pairret && t_pairret
want bytescan && t_bytescan
want slpsplat && t_slpsplat
want applestackargs && t_applestackargs
want fnalign && t_fnalign
# rusttailcc: byval args pass as plain pointers on Windows (x64
# StructArgument's copy-out calls memcpy with SysV-ordered regs); the
# panic-catch half is cfg'd out under pliron_stock_seh.
want rusttailcc && t_rusttailcc
want asmlabels && t_asmlabels
# cvariadic: on Windows the test links CRT-free against mkwinlibs
# implibs (this box's MSVC libs can't resolve vsnprintf — see
# t_cvariadic) rather than being skipped.
want cvariadic && t_cvariadic
want narrowlsr && t_narrowlsr
want narrowext && t_narrowext
want cmp3 && t_cmp3
want floatminmax && t_floatminmax
want sretnosync && t_sretnosync
want bigtmp && t_bigtmp
want fragcopyout && t_fragcopyout
want nopcopy && t_nopcopy
want pwritecut && t_pwritecut
want shrinkwrap && t_shrinkwrap
want sibcall && t_sibcall
want mergefn && t_mergefn
want fnalign && t_fnalign
want x18 && t_x18
want x16 && t_x16
want halfclob && t_halfclob
want vecfma && t_vecfma
want partinline && t_partinline
want partslot && t_partslot
want partslotgep && t_partslotgep
want leantp && t_leantp
want vtablehome && t_vtablehome
want solecopy && t_solecopy
want srcfwd && t_srcfwd
want rustfacts && t_rustfacts
want regionsplit && t_regionsplit
want evictspan && t_evictspan
want edgemerge && t_edgemerge
want asmcfi && t_asmcfi
want asmextern && t_asmextern
want dbgnested && t_dbgnested
want dbgextpath && t_dbgextpath
want nocapfields && t_nocapfields
# stackmove's expected output requires catch_unwind to intercept a panic —
# impossible against the stock-std SEH throw on Windows.
[[ -z "$exe" ]] && want stackmove && t_stackmove
want xfactsall && t_xfactsall
want debuginfo && t_debuginfo
want facts && t_facts
want loopalign && t_loopalign
want commute && t_commute
want xpack && t_xpack
want loopvec && t_loopvec
want proc_macro && t_proc_macro
# Windows: link.exe has no relocatable link, so -Clto is a clean error there.
[[ -z "$exe" ]] && want lto && t_lto
want pgo && t_pgo
[[ -n "$sysroot" ]] && want sysroot && t_sysroot
[[ -n "$mold" ]] && want mold && t_mold
want wasm_smoke && t_wasm_smoke
if want wasm && command -v node >/dev/null \
    && rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown; then
  tests/wasm/run.sh
fi
