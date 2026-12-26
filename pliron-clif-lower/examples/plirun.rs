//! `plirun`: compile a dumped `.pliron` module (e.g. a CubeCL kernel from
//! `CUBECL_DEBUG_PLIRON=<dir>`) through the same scan -> ir-opt -> CLIF ->
//! object path the CubeCL `CUBECL_PLIRON_CLIF=1` JIT uses, without needing
//! cubek/cubecl built. Writes a native (or `PLIRUN_TARGET`-selected) object file.
//!
//!     cargo run -p pliron-clif-lower --example plirun -- kernel.pliron out.o
//!     PLIRUN_TARGET=x86_64-haswell cargo run -p pliron-clif-lower --features cross-x86 --example plirun -- --dir /tmp/ir /tmp/out
//!
//! `PLIRON_*` knobs work as usual: `PLIRON_CORPUS=<dir>` dumps each fn's
//! pre-pipeline CLIF, `PLIRON_TRACE=pliron::loopvec=debug` shows pass
//! decisions, `PLIRON_PIPELINE=a,b`/`PLIRON_<PASS>=0` gate steps.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use pliron::combine::Parser;
use pliron::context::{Context, Ptr};
use pliron::location::Source;
use pliron::operation::Operation;
use pliron::parsable::{State, state_stream_from_iterator};

use pliron_clif_lower::{iropt, lower, scan, types};

fn build_isa(target_spec: Option<&str>) -> (Arc<dyn cranelift_codegen::isa::TargetIsa>, bool, bool) {
    use cranelift_codegen::settings::{self, Configurable};
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("enable_verifier", "false").unwrap();
    fb.set("preserve_frame_pointers", "false").unwrap();
    fb.set("opt_level", "speed_and_size").unwrap();
    fb.set("enable_llvm_abi_extensions", "true").unwrap();
    fb.enable("enable_multi_ret_implicit_sret").unwrap();
    let flags = settings::Flags::new(fb);

    let Some(spec) = target_spec else {
        let isa = cranelift_native::builder()
            .expect("native ISA builder")
            .finish(flags)
            .expect("native ISA finish");
        return (isa, false, true);
    };

    let (triple_str, feats, f16c, set_wide_ceiling): (&str, &[&str], bool, bool) = match spec {
        "x86_64-sse2" => ("x86_64-unknown-linux-gnu", &[], false, true),
        "x86_64-haswell" => (
            "x86_64-unknown-linux-gnu",
            &[
                "has_sse3",
                "has_ssse3",
                "has_sse41",
                "has_sse42",
                "has_avx",
                "has_avx2",
                "has_fma",
                "has_bmi1",
                "has_bmi2",
                "has_popcnt",
                "has_lzcnt",
                "has_cmpxchg16b",
            ],
            true,
            true,
        ),
        "x86_64-haswell-unfixed" => (
            "x86_64-unknown-linux-gnu",
            &[
                "has_sse3",
                "has_ssse3",
                "has_sse41",
                "has_sse42",
                "has_avx",
                "has_avx2",
                "has_fma",
                "has_bmi1",
                "has_bmi2",
                "has_popcnt",
                "has_lzcnt",
                "has_cmpxchg16b",
            ],
            false,
            false,
        ),
        other => panic!("unknown PLIRUN_TARGET={other}; expected x86_64-sse2 | x86_64-haswell | x86_64-haswell-unfixed"),
    };
    let triple: target_lexicon::Triple = triple_str.parse().unwrap();
    let mut ib = cranelift_codegen::isa::lookup(triple).expect("isa lookup (pass --features cross-x86)");
    for f in feats {
        ib.enable(f).unwrap_or_else(|e| panic!("enable {f}: {e}"));
    }
    (ib.finish(flags).expect("isa finish"), f16c, set_wide_ceiling)
}

fn compile_one(
    input: &Path,
    output: &Path,
    isa: Arc<dyn cranelift_codegen::isa::TargetIsa>,
) -> Result<usize, String> {
    let text = std::fs::read_to_string(input).map_err(|e| format!("read: {e}"))?;
    let mut ctx = Context::new();
    let module: Ptr<Operation> = {
        let source = Source::new_from_file(&ctx, input.display().to_string());
        let ss = state_stream_from_iterator(text.chars(), State::new(&mut ctx, source));
        Operation::top_level_parser()
            .parse(ss)
            .map_err(|e| format!("parse: {e:?}"))?
            .0
    };

    let name = "kernel";
    let mut st = scan::scan(&mut ctx, module);
    st.target = pliron_clif_opt::target::of_isa(&*isa);
    let mut adj = None;
    let mode = iropt::inline::Mode {
        small: false,
        small_limit: iropt::inline::SMALL_LIMIT,
        hot: 0,
    };
    iropt::inline::run(&mut ctx, &mut st, mode, None, false, None, &mut adj);
    iropt::instcombine::run(&mut ctx, &mut st);
    iropt::memcpyopt::run(&mut ctx, &mut st);
    iropt::phisimp::run(&mut ctx, &mut st);
    iropt::sroa::run(&mut ctx, &mut st);
    iropt::constload::run(&mut ctx, &mut st);

    let object = lower::lower_to_object(
        false,
        false,
        lower::CtxSlot::Ref(&ctx),
        &mut st,
        isa,
        name,
        &lower::NoHost,
    );
    let n = object.len();
    std::fs::write(output, object).map_err(|e| format!("write: {e}"))?;
    Ok(n)
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("PLIRON_TRACE")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("off")),
        )
        .without_time()
        .with_target(false)
        .with_level(false)
        .with_writer(std::io::stderr)
        .init();

    let target_spec = std::env::var("PLIRUN_TARGET").ok();
    let (isa, host_f16c, set_wide_ceiling) = build_isa(target_spec.as_deref());

    // Host SIMD knobs, mirroring cubecl-llvm's `compile_clif`.
    {
        let flag = |name: &str| {
            isa.isa_flags()
                .iter()
                .find(|v| v.name == name)
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        };
        types::WIDE_SIMD.store(true, Relaxed);
        types::NATIVE_F16.store(flag("has_fp16"), Relaxed);
        types::F16C.store(flag("has_fp16") || host_f16c, Relaxed);
        types::NATIVE_BF16.store(false, Relaxed);
        let wide = if flag("has_avx512f") {
            512
        } else if flag("has_avx2") {
            256
        } else {
            0
        };
        types::WIDE_F32_BITS.store(wide, Relaxed);
        if set_wide_ceiling && wide >= 256 {
            #[cfg(any(target_arch = "x86_64", feature = "cross-x86"))]
            cranelift_codegen::isa::x64::WIDE_VECTOR_BITS.store(wide, Relaxed);
            pliron_clif_opt::pipeline::X64_WIDE_VECTOR_BITS.store(wide, Relaxed);
        }
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--dir") {
        let in_dir = Path::new(&args[1]);
        let out_dir = Path::new(&args[2]);
        std::fs::create_dir_all(out_dir).unwrap();
        let mut entries: Vec<_> = std::fs::read_dir(in_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("kernel.pliron").is_file())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        let mut ok = 0usize;
        let mut fail = 0usize;
        for e in entries {
            let kname = e.file_name().to_string_lossy().into_owned();
            let inp = e.path().join("kernel.pliron");
            let outp = out_dir.join(format!("{kname}.clif.o"));
            let isa_c = isa.clone();
            let t0 = std::time::Instant::now();
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                compile_one(&inp, &outp, isa_c)
            }));
            let us = t0.elapsed().as_micros();
            match res {
                Ok(Ok(bytes)) => {
                    ok += 1;
                    println!("OK\t{kname}\t{bytes}\t{us}");
                }
                Ok(Err(e)) => {
                    fail += 1;
                    println!("ERR\t{kname}\t{e}");
                }
                Err(p) => {
                    fail += 1;
                    let msg = p
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| p.downcast_ref::<&str>().copied())
                        .unwrap_or("panic");
                    println!("PANIC\t{kname}\t{}", msg.replace('\n', " | "));
                }
            }
        }
        eprintln!("plirun summary: ok={ok} fail={fail}");
        return;
    }

    let input = Path::new(args.first().expect("usage: plirun <in.pliron> <out.o>"));
    let output = Path::new(args.get(1).expect("usage: plirun <in.pliron> <out.o>"));
    compile_one(input, output, isa).unwrap();
    eprintln!("wrote {}", output.display());
}
