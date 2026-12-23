//! Fat LTO (`-Clto`, Cargo `lto = true`) without cross-crate optimization.
//!
//! Under fat LTO rustc_codegen_ssa leaves upstream Rust objects off the link
//! line (`are_upstream_rust_objects_already_included`) and expects the
//! backend's single fat-LTO module to contain the whole Rust crate graph
//! except `compiler_builtins` and `#![no_builtins]` crates
//! (`ignored_for_lto`), which stay ordinary rlibs on the link line.
//!
//! With `PLIRON_LTO_IR` (default on, no debuginfo) the pliron IR the CGUs
//! carry is decoded, merged and optimized as one program (`lto_ir.rs`);
//! under `-Clto=thin` it is not (see `fat`). Otherwise, and for objects
//! without IR, what we "LTO" is native code: `fat` gathers
//! - this crate's CGU objects (in memory, or a `serialize_module` payload
//!   when incremental compilation saved them as pre-LTO files),
//! - the allocator shim module (rustc hands it over as one of `modules`),
//! - every Rust object member of each rlib in `each_linked_rlib_for_lto`
//!   (named by the rlib's `lib.rmeta-link` member, as cg_llvm/cg_gcc do),
//!
//! and partially links them (`cc -r` / `ld -r`) into one relocatable object.
//! That is what LLVM's fat LTO hands the linker too (one object holding the
//! merged crate graph), minus the whole-program IR passes: the final link's
//! `-dead_strip` / `--gc-sections` drops what is unreferenced.
//!
//! "Bitcode" is our own versioned payload ([`LtoPayload`], postcard).
//! Objects that rustc asks to carry bitcode (`bitcode_needed`, i.e.
//! `-Cembed-bitcode`, `-Clinker-plugin-lto`, `--emit=llvm-bc`) get it in a
//! linker-discarded section (`objmerge::add_lto_section`); today it only
//! says "the native code is this object", and the version field is where
//! serialized pliron IR for real cross-crate LTO goes. An object without the
//! section is still usable — std's LLVM-built rlibs are plain native code
//! here too.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
use rustc_codegen_ssa::back::rmeta_link;
use rustc_codegen_ssa::back::write::{CodegenContext, FatLtoInput, SharedEmitter};
use rustc_codegen_ssa::{CompiledModule, ModuleKind};
use rustc_hash::FxHashSet;
use rustc_session::Session;
use rustc_session::config::OptLevel;
use rustc_session::output::OutputType;
use rustc_target::spec::{Cc, LinkerFlavor, Lld};
use serde::{Deserialize, Serialize};

use crate::PlironCodegenBackend;

/// Leads every encoded payload, so a foreign or truncated section fails
/// loudly instead of decoding as garbage.
const MAGIC: &[u8; 8] = b"PLIRLTO\0";
/// Variant of [`MAGIC`] whose `ir` field is raw deflate (`PLIRON_LTO_Z=1`).
const MAGIC_Z: &[u8; 8] = b"PLIRLTZ\0";

/// Bump on any change to [`LtoPayload`]'s layout: postcard is not
/// self-describing, and cargo does not rebuild dependencies when only the
/// backend dylib changed, so stale rlibs must be detected, not misread.
pub const VERSION: u32 = 2;

/// The per-module LTO "bitcode" of the pliron backend.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct LtoPayload {
    /// Always first: `decode` reads it alone before trusting the rest.
    pub version: u32,
    /// Native objects carried by value (`serialize_module`). Empty in an
    /// embedded section: the object holding the section is the code.
    pub objects: Vec<LtoObject>,
    /// Postcard-encoded pre-iropt pliron LLVM-dialect module ([`crate::lto_ir::SerModule`])
    /// for real cross-crate LTO. `None` when IR serialization is disabled or
    /// the module uses a construct that stays native (e.g. `global_asm!`, `-g`).
    pub ir: Option<Vec<u8>>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct LtoObject {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl LtoPayload {
    pub fn new(objects: Vec<LtoObject>) -> Self {
        LtoPayload {
            version: VERSION,
            objects,
            ir: None,
        }
    }

    pub fn with_ir(objects: Vec<LtoObject>, ir: Option<Vec<u8>>) -> Self {
        LtoPayload {
            version: VERSION,
            objects,
            ir,
        }
    }

    pub fn encode_with_magic(&self, magic: &[u8; 8]) -> Vec<u8> {
        let cap = magic.len()
            + 16
            + self
                .objects
                .iter()
                .map(|o| o.name.len() + o.bytes.len() + 16)
                .sum::<usize>()
            + self.ir.as_ref().map_or(0, |ir| ir.len() + 16);
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(magic);
        postcard::to_extend(self, out).expect("encode LTO payload")
    }

    pub fn encode(&self) -> Vec<u8> {
        self.encode_with_magic(MAGIC)
    }

    pub fn decode(data: &[u8]) -> Result<Self, String> {
        let (body, compressed) = if let Some(b) = data.strip_prefix(MAGIC) {
            (b, false)
        } else if let Some(b) = data.strip_prefix(MAGIC_Z) {
            (b, true)
        } else {
            return Err("not a pliron LTO payload (bad magic)".to_string());
        };
        let (version, _) = postcard::take_from_bytes::<u32>(body).map_err(|e| e.to_string())?;
        if version != VERSION {
            return Err(format!(
                "LTO payload version {version}, this backend reads version {VERSION} \
                 (rebuild the dependency with this backend)"
            ));
        }
        let mut p: Self = postcard::from_bytes(body).map_err(|e| e.to_string())?;
        if compressed
            && let Some(z) = p.ir.take()
        {
            p.ir = Some(
                miniz_oxide::inflate::decompress_to_vec(&z)
                    .map_err(|e| format!("decompress LTO IR: {e:?}"))?,
            );
        }
        Ok(p)
    }
}

/// The payload embedded in an object rustc asked to carry bitcode.
pub fn embedded_payload() -> Vec<u8> {
    LtoPayload::new(Vec::new()).encode()
}

/// Embedded payload carrying serialized pre-iropt pliron IR for cross-crate LTO.
pub fn embedded_payload_with_ir(ir: Vec<u8>) -> Vec<u8> {
    // Streaming payloads (`PLIRON_LTO_STREAM=1`) are already compressed inside
    // `encode_module_stream`; do not wrap or re-deflate them.
    if ir.starts_with(crate::lto_ir::STREAM_MAGIC) {
        return LtoPayload::with_ir(Vec::new(), Some(ir)).encode();
    }
    let level = match pliron_cfg::env_get("PLIRON_LTO_Z") {
        Some("0") | None => None,
        Some("1") => Some(1u8),
        Some(v) => v.parse::<u8>().ok().filter(|&l| (1..=10).contains(&l)),
    };
    if let Some(lvl) = level {
        let z = miniz_oxide::deflate::compress_to_vec(&ir, lvl);
        drop(ir);
        return LtoPayload::with_ir(Vec::new(), Some(z)).encode_with_magic(MAGIC_Z);
    }
    LtoPayload::with_ir(Vec::new(), Some(ir)).encode()
}

/// The embedded payload of a native object, if it has a readable one. An
/// unreadable one (another backend version's) is skipped: the object's
/// own native code is always a valid input.
fn object_payload(obj: &[u8], what: &dyn std::fmt::Display) -> Result<Option<LtoPayload>, String> {
    let f = object::File::parse(obj).map_err(|e| e.to_string())?;
    let (seg, name) = pliron_clif_lower::objmerge::lto_section_name(f.format());
    let Some(s) = f.sections().find(|s| {
        s.name_bytes().ok() == Some(name)
            && (seg.is_empty() || s.segment_name_bytes().ok().flatten() == Some(seg))
    }) else {
        return Ok(None);
    };
    match s.data().map_err(|e| e.to_string()).and_then(LtoPayload::decode) {
        Ok(p) => Ok(Some(p)),
        Err(e) => {
            if pliron_cfg::tracing_on() {
                tracing::warn!(target: "pliron::lto", "{what}: ignoring LTO payload: {e}");
            }
            Ok(None)
        }
    }
}

/// Collect undefined symbols referenced by a native object (e.g. stock `libstd`
/// calling back into `main`, allocator shims, or panic hooks) so IR-LTO
/// internalization never hides them.
fn collect_native_undefs(obj: &[u8], out: &mut FxHashSet<String>) {
    let Ok(f) = object::File::parse(obj) else {
        return;
    };
    let macho = f.format() == object::BinaryFormat::MachO;
    for sym in f.symbols() {
        if sym.is_undefined()
            && let Ok(name) = sym.name()
            && !name.is_empty()
        {
            let clean = if macho {
                name.strip_prefix('_').unwrap_or(name)
            } else {
                name
            };
            out.insert(clean.to_string());
        }
    }
}

/// `optimize_and_codegen_fat_lto`: merge all pliron-IR modules (local CGUs +
/// pliron-compiled upstream rlibs) into one whole-program pliron module, run
/// `pliron-ir-opt` + lowering once, and partial-link (`ld -r`) with any
/// remaining non-pliron native objects (e.g. stock LLVM `libstd`).
// r[impl native.lto.fat]
pub fn fat(
    sess: &Session,
    cgcx: &CodegenContext,
    shared_emitter: &SharedEmitter,
    exported_symbols_for_lto: &[String],
    each_linked_rlib_for_lto: &[PathBuf],
    modules: Vec<FatLtoInput<PlironCodegenBackend>>,
) -> CompiledModule {
    let _prof = sess.prof.generic_activity("pliron_fat_lto");
    let dcx = sess.dcx();
    let target = &sess.target;
    // r[impl wasm.obj.nolto]
    if target.is_like_wasm {
        dcx.fatal("fat LTO (-Clto) is not supported by the pliron backend on wasm targets");
    }
    let partial_link = partial_link_cmd(sess, false).unwrap_or_else(|why| {
        dcx.fatal(format!(
            "fat LTO (-Clto) is not supported by the pliron backend for target `{}`: {why}",
            sess.opts.target_triple
        ))
    });

    // The fat module takes a regular local CGU's name (cg_llvm keeps its
    // costliest module's), so its object lands where rustc expects one.
    let name = modules
        .iter()
        .find_map(|m| match m {
            FatLtoInput::InMemory(m) if m.kind == ModuleKind::Regular => Some(m.name.clone()),
            _ => None,
        })
        .or_else(|| {
            modules.iter().find_map(|m| match m {
                FatLtoInput::Serialized { name, .. } => Some(name.clone()),
                FatLtoInput::InMemory(m) => Some(m.name.clone()),
            })
        })
        .unwrap_or_else(|| "lto".to_string());
    let outs = &cgcx.output_filenames;
    let out = outs.temp_path_for_cgu(OutputType::Object, &name);
    let dir = outs.temp_path_ext_for_cgu("pliron-lto", &name);
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        dcx.fatal(format!("creating {}: {e}", dir.display()));
    }

    // `-Clto=thin` (cargo's `lto = "thin"`) gets here only because the
    // backend claims no ThinLTO and rustc falls back to fat (`lib.rs`).
    // ThinLTO is the mode that scales: it never builds one module of the
    // program. Merging the whole crate graph's IR in one rustc took
    // nushell's `nu_plugin_polars` test binary past the 32 GiB memory cap
    // of big-vps's slice (1.1 GiB with the native link only, 2026-12-23).
    // So under `thin` the link stays native unless `PLIRON_LTO_IR_THIN=1`.
    let thin_asked = sess.opts.cg.lto == rustc_session::config::LtoCli::Thin;
    let ir_lto_on = pliron_cfg::pass_enabled("PLIRON_LTO_IR")
        && sess.opts.debuginfo == rustc_session::config::DebugInfo::None
        && (!thin_asked || pliron_cfg::env_is("PLIRON_LTO_IR_THIN", "1"));
    let mut ser_mods: Vec<crate::lto_ir::SerModule> = Vec::new();
    let mut native_objs: Vec<(String, Vec<u8>)> = Vec::new();

    let try_take_ir = |label: &str,
                       ir: Option<Vec<u8>>,
                       fallback_obj: Vec<u8>,
                       ser_mods: &mut Vec<crate::lto_ir::SerModule>,
                       native_objs: &mut Vec<(String, Vec<u8>)>| {
        if ir_lto_on
            && let Some(ir_bytes) = ir
        {
            match crate::lto_ir::decode_module(&ir_bytes) {
                Ok(m) => {
                    ser_mods.push(m);
                    return;
                }
                Err(e) => {
                    if pliron_cfg::tracing_on() {
                        tracing::warn!(target: "pliron::lto", "{label}: falling back to native obj: {e}");
                    }
                }
            }
        }
        native_objs.push((label.to_string(), fallback_obj));
    };

    crate::cgupool::mark_unsubmitted_published();
    for m in modules {
        match m {
            FatLtoInput::InMemory(mut m) => {
                if let Some(key) = m.module_llvm.pending.take() {
                    let fin = crate::cgupool::run_until(key, &sess.prof, shared_emitter);
                    m.module_llvm.obj = fin.obj;
                    m.module_llvm.lto_ir = fin.lto_ir;
                }
                let ir = m.module_llvm.lto_ir.take().or_else(|| {
                    object_payload(&m.module_llvm.obj, &m.name)
                        .ok()
                        .flatten()
                        .and_then(|p| p.ir)
                });
                try_take_ir(
                    &format!("{}.o", m.name),
                    ir,
                    m.module_llvm.obj,
                    &mut ser_mods,
                    &mut native_objs,
                );
            }
            FatLtoInput::Serialized { name, bitcode_path } => {
                let data = std::fs::read(&bitcode_path).unwrap_or_else(|e| {
                    dcx.fatal(format!("reading LTO input {}: {e}", bitcode_path.display()))
                });
                let p = LtoPayload::decode(&data).unwrap_or_else(|e| {
                    dcx.fatal(format!("LTO input {}: {e}", bitcode_path.display()))
                });
                if ir_lto_on
                    && let Some(ir_bytes) = p.ir
                    && let Ok(sm) = crate::lto_ir::decode_module(&ir_bytes)
                {
                    ser_mods.push(sm);
                } else {
                    for o in p.objects {
                        native_objs.push((format!("{name}{}.o", o.name), o.bytes));
                    }
                }
            }
        }
    }

    let mut ours = 0;
    for rlib in each_linked_rlib_for_lto {
        let data = std::fs::read(rlib)
            .unwrap_or_else(|e| dcx.fatal(format!("reading {}: {e}", rlib.display())));
        let link = rmeta_link::read_from_data(&data, rlib, sess.target.is_like_aix).unwrap_or_else(|| {
            dcx.fatal(format!("{}: no readable lib.rmeta-link member", rlib.display()))
        });
        let ar = object::read::archive::ArchiveFile::parse(&*data)
            .unwrap_or_else(|e| dcx.fatal(format!("{}: {e}", rlib.display())));
        for member in ar.members() {
            let member =
                member.unwrap_or_else(|e| dcx.fatal(format!("{}: {e}", rlib.display())));
            let mname = String::from_utf8_lossy(member.name()).trim().to_string();
            if !link.rust_object_files.iter().any(|f| *f == mname) {
                continue;
            }
            let bytes = member
                .data(&*data)
                .unwrap_or_else(|e| dcx.fatal(format!("{}({mname}): {e}", rlib.display())));
            if bytes.starts_with(b"BC\xC0\xDE") || bytes.starts_with(b"\xDE\xC0\x17\x0B") {
                dcx.fatal(format!(
                    "{}({mname}) is LLVM bitcode (built by the LLVM backend with \
                     -Clinker-plugin-lto); the pliron backend can only LTO native objects",
                    rlib.display()
                ));
            }
            let what = format!("{}({mname})", rlib.display());
            let ir = match object_payload(bytes, &what) {
                Ok(Some(p)) => {
                    ours += 1;
                    p.ir
                }
                Ok(None) => None,
                Err(e) => dcx.fatal(format!("{what}: {e}")),
            };
            try_take_ir(&mname, ir, bytes.to_vec(), &mut ser_mods, &mut native_objs);
        }
    }

    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut put = |stem: &str, bytes: &[u8]| {
        // Index prefix: member names are unique per rlib, not globally.
        let p = dir.join(format!("{}-{}", inputs.len(), file_name(stem)));
        if let Err(e) = std::fs::write(&p, bytes) {
            dcx.fatal(format!("writing {}: {e}", p.display()));
        }
        inputs.push(p);
    };

    // Real cross-crate pliron-IR LTO: merge all decoded pliron modules into one
    // whole-program module, optimize & lower once, then partial-link with any
    // remaining native objects (stock LLVM libstd, asm-bearing modules, etc.).
    if !ser_mods.is_empty() {
        let exported: FxHashSet<String> = exported_symbols_for_lto.iter().cloned().collect();
        let mut native_undefs: FxHashSet<String> = FxHashSet::default();
        for (_, obj) in &native_objs {
            collect_native_undefs(obj, &mut native_undefs);
        }
        let optimize = sess.opts.optimize != OptLevel::No;
        let (mut ctx, module, mut st, any_tail_cc, summary) = crate::lto_ir::merge_modules(
            &ser_mods,
            &exported,
            &native_undefs,
            crate::target::of(sess),
            optimize,
        )
        .unwrap_or_else(|e| dcx.fatal(format!("pliron IR LTO merge failed: {e}")));
        drop(ser_mods);
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::lto", "IR LTO {name}: {summary}");
        }
        if pliron_cfg::env_is("PLIRON_LTO_STATS", "1") {
            eprintln!("pliron-lto {name}: {summary}, {} native objs", native_objs.len());
        }
        let cfg = crate::cgupool::CrateCfg::for_lto(sess, any_tail_cc);
        let (ir_txt, _) = crate::cgupool::finish_pre(&mut ctx, &mut st, module, &name, &cfg);
        let mut iropt_dur = std::time::Duration::ZERO;
        if cfg.optimize {
            let t = std::time::Instant::now();
            crate::cgupool::iropt_head(
                &mut ctx,
                &mut st,
                &sess.prof,
                &name,
                &cfg,
                crate::cgupool::FactsMode::Skip,
            );
            crate::cgupool::iropt_tail(&mut ctx, &mut st, &sess.prof, &name, &cfg, None);
            iropt_dur = t.elapsed();
        }
        let host = crate::RustcHost {
            sess,
            prof: Arc::new(crate::RustcProf(sess.prof.clone())),
        };
        let mut ctx_opt = Some(ctx);
        let fin = crate::cgupool::finish_b(
            crate::lower::CtxSlot::Own(&mut ctx_opt),
            &mut st,
            module,
            &name,
            &cfg,
            &host,
            ir_txt,
            None,
            iropt_dur,
        );
        put(&format!("{name}.pliron_lto.o"), &fin.obj);
    }

    for (stem, bytes) in &native_objs {
        put(stem, bytes);
    }
    drop(put);

    if pliron_cfg::tracing_on() {
        tracing::info!(target: "pliron::lto",
            "fat LTO {name}: {} objects from {} rlibs ({ours} with our payload) -> {}",
            inputs.len(), each_linked_rlib_for_lto.len(), out.display());
    }
    if inputs.len() == 1 {
        if let Err(e) = std::fs::rename(&inputs[0], &out) {
            dcx.fatal(format!("writing {}: {e}", out.display()));
        }
    } else {
        let mut cmd = partial_link;
        cmd.arg("-o").arg(&out).args(&inputs);
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::lto", "{cmd:?}");
        }
        match cmd.output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => dcx.fatal(format!(
                "fat LTO partial link failed ({}): {cmd:?}\n{}{}",
                o.status,
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            )),
            Err(e) => dcx.fatal(format!("fat LTO partial link: running {cmd:?}: {e}")),
        }
    }
    // Mach-O keeps DWARF in the input objects (the debug map in `out` names
    // them for dsymutil), so they must outlive the final link there.
    let keep = cgcx.save_temps
        || (target.is_like_darwin
            && sess.opts.debuginfo != rustc_session::config::DebugInfo::None);
    if !keep {
        let _ = std::fs::remove_dir_all(&dir);
    }

    CompiledModule {
        name,
        kind: ModuleKind::Regular,
        object: Some(out),
        global_asm_object: None,
        dwarf_object: None,
        bytecode: None,
        assembly: None,
        llvm_ir: None,
    }
}

fn file_name(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' })
        .collect()
}

/// A relocatable-link command (`-o out inputs...` still to append) for the
/// session's linker: the cc driver or ld rustc itself would link with.
/// When `unique_sections` is true, GNU/Unix ELF links also pass `--unique`
/// so `ld -r` preserves per-item `.text.subsection` / `.rodata.subsection` /
/// `.data.rel.ro.subsection` sections for `--gc-sections` instead of merging
/// them into one monolithic section.
// r[impl native.lto.refuse]
pub(crate) fn partial_link_cmd(sess: &Session, unique_sections: bool) -> Result<Command, String> {
    let (linker, flavor) = rustc_codegen_ssa::back::link::linker_and_flavor(sess);
    let target = &sess.target;
    // As rustc's `add_apple_link_args`: `-arch` is the llvm triple's arch
    // (arm64, arm64e, x86_64), and the deployment target is the session's —
    // left out, ld stamps the host OS version on the output and the final
    // link warns that an object targets a newer OS than the image.
    let apple_arch = target.llvm_target.split('-').next().unwrap_or("").to_string();
    let macos = target.os == rustc_target::spec::Os::MacOs;
    let min = || sess.apple_deployment_target().fmt_full().to_string();
    let mut cmd = Command::new(&linker);
    match flavor {
        LinkerFlavor::Darwin(Cc::Yes, _) => {
            cmd.args(["-r", "-nostdlib"]);
            if macos {
                cmd.args(["-arch", &apple_arch]).arg(format!("-mmacosx-version-min={}", min()));
            } else {
                cmd.arg("-target")
                    .arg(&*rustc_codegen_ssa::back::versioned_llvm_target(sess));
            }
            // Keep hidden symbols private-extern: ld64 -r would localize them,
            // and compiler_builtins / native libs may still reference them.
            cmd.arg("-Wl,-keep_private_externs");
        }
        LinkerFlavor::Darwin(Cc::No, lld) => {
            if lld == Lld::Yes && is_multiflavor_lld(&linker) {
                cmd.args(["-flavor", "darwin"]);
            }
            cmd.args(["-r", "-arch", &apple_arch, "-keep_private_externs"]);
            if macos {
                let v = min();
                cmd.args(["-platform_version", "macos", &v, &v]);
            }
        }
        LinkerFlavor::Gnu(Cc::Yes, _) | LinkerFlavor::Unix(Cc::Yes) => {
            cmd.args(["-r", "-nostdlib"]);
            if unique_sections {
                cmd.arg("-Wl,--unique");
            }
        }
        LinkerFlavor::Gnu(Cc::No, lld) => {
            if lld == Lld::Yes && is_multiflavor_lld(&linker) {
                cmd.args(["-flavor", "gnu"]);
            }
            cmd.arg("-r");
            if unique_sections {
                cmd.arg("--unique");
            }
        }
        LinkerFlavor::Unix(Cc::No) => {
            cmd.arg("-r");
            if unique_sections {
                cmd.arg("--unique");
            }
        }
        f => return Err(format!("linker flavor {f:?} has no relocatable (-r) link")),
    }
    Ok(cmd)
}

/// `lld`/`rust-lld` need `-flavor`; `ld.lld`/`ld64.lld` pick it from argv[0].
fn is_multiflavor_lld(linker: &Path) -> bool {
    matches!(linker.file_stem().and_then(|s| s.to_str()), Some("lld" | "rust-lld"))
}
