//! pliron-wasm-ld: links wasm objects from rustc_codegen_pliron (see its
//! `src/wasm.rs` for the object format) into one module. Accepts wasm-ld
//! style arguments: objects, rlibs/archives, `-o`, `--export=<sym>`; other
//! flags are ignored. Archive members are pulled in only when they define a
//! symbol that is still undefined.
//!
//! Also ingests LLVM relocatable wasm (`linking` + `reloc.*`) from clang/`cc`
//! C archives (zstd, lz4, psm, …) into the same symbol model. Native
//! ELF/Mach-O objects are not handled here yet.
//!
//! Memory layout: [0, 1024) unused, then the stack (grows down to 1024),
//! then data, then `__heap_base` up to `__heap_end` (end of initial memory).
//!
//! Static constructors (`.init_array[.N]` entries, LLVM init functions) are
//! called from a synthesized `__wasm_call_ctors`, by priority. A program
//! that calls or exports that function runs them itself; in any other
//! module every exported function gets a wrapper that runs them once,
//! before the first export's body (`wrap_exports` below).

mod addroff;
mod datamerge;
pub mod icf;
mod brhint;
mod llvm;

use rustc_hash::FxHashMap as HashMap;
use rustc_hash::FxHashSet as HashSet;
use std::collections::hash_map::Entry;

use wasm_encoder as we;
use wasm_encoder::Encode;
use wasm_encoder::reencode::{Error as ReError, Reencode};
use wasmparser as wp;

static STACK_SIZE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1 << 20);

fn stack() -> u32 {
    STACK_SIZE.load(std::sync::atomic::Ordering::Relaxed)
}

fn set_z_option(opt: &str) {
    if let Some(n) = opt
        .strip_prefix("stack-size=")
        .and_then(|n| n.parse::<u32>().ok())
    {
        STACK_SIZE.store(n.next_multiple_of(16), std::sync::atomic::Ordering::Relaxed);
    }
}
pub(crate) const GLOBAL: u8 = 1;
pub(crate) const INIT_ARRAY: u8 = 4;
/// `#[used(linker)]`: keep through GC even when unreferenced.
pub(crate) const USED: u8 = 8;
/// An anonymous constant (`unnamed_addr`): its address is not observable,
/// so a copy with the same contents may stand in for it
/// (`PLIRON_WASM_DATAMERGE`, `datamerge.rs`).
pub(crate) const MERGEABLE: u8 = 16;
/// Constructor priority of a plain `.init_array` entry (LLVM's default).
pub(crate) const DEFAULT_PRIO: u32 = 65535;
const CALL_CTORS: &str = "__wasm_call_ctors";

pub(crate) struct DataObj {
    pub(crate) name: String,
    pub(crate) flags: u8,
    /// Constructor priority of an `INIT_ARRAY` object (lower runs first).
    pub(crate) prio: u32,
    pub(crate) align: u32,
    pub(crate) bytes: Vec<u8>,
    pub(crate) relocs: Vec<(u32, bool, String, i32)>,
}

/// Late MEMORY_ADDR / TABLE_INDEX patch in a function body (LLVM objects).
pub(crate) struct CodeAbsReloc {
    pub(crate) body: u32,
    pub(crate) off: u32,
    pub(crate) func: bool,
    pub(crate) sleb: bool,
    pub(crate) sym: String,
    pub(crate) addend: i32,
}

pub(crate) struct Obj<'a> {
    pub(crate) name: String,
    types: Vec<wp::FuncType>,
    /// Function imports: (module, name, type).
    fimports: Vec<(String, String, u32)>,
    /// Global imports: (module, name).
    gimports: Vec<(String, String)>,
    ftypes: Vec<u32>,
    exports: HashMap<String, u32>,
    bodies: Vec<wp::FunctionBody<'a>>,
    pub(crate) funcs: Vec<(String, u8)>,
    pub(crate) data: Vec<DataObj>,
    /// Data-object name -> `data` index, built lazily for `local` lookups.
    pub(crate) data_names: HashMap<String, usize>,
    /// Custom sections other than our own, concatenated by name into the output.
    customs: Vec<(String, &'a [u8])>,
    /// `+feature` names from the `target_features` section.
    features: Vec<String>,
    /// LLVM relocatable object (ingested from `linking` / `reloc.*`).
    llvm: bool,
    /// Defined data-symbol name → offset within its DataObj.
    data_sym_off: HashMap<String, u32>,
    /// Absolute address / table-slot patches applied at emit.
    code_abs: Vec<CodeAbsReloc>,
    /// Constructors of an LLVM object (`WASM_INIT_FUNCS`): (priority,
    /// function symbol). LLVM keeps no `.init_array` data in the object.
    pub(crate) init_funcs: Vec<(u32, String)>,
}

struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn u32(&mut self) -> u32 {
        let (h, t) = self.0.split_at(4);
        self.0 = t;
        u32::from_le_bytes(h.try_into().unwrap())
    }
    fn u8(&mut self) -> u8 {
        let b = self.0[0];
        self.0 = &self.0[1..];
        b
    }
    fn bytes(&mut self) -> &'a [u8] {
        let n = self.u32() as usize;
        let (h, t) = self.0.split_at(n);
        self.0 = t;
        h
    }
    fn str(&mut self) -> String {
        String::from_utf8(self.bytes().to_vec()).unwrap()
    }
}

fn parse<'a>(name: String, bytes: &'a [u8]) -> Result<Obj<'a>, String> {
    let mut o = Obj {
        name,
        types: vec![],
        fimports: vec![],
        gimports: vec![],
        ftypes: vec![],
        exports: HashMap::default(),
        bodies: vec![],
        funcs: vec![],
        data: vec![],
        data_names: HashMap::default(),
        customs: vec![],
        features: vec![],
        llvm: false,
        data_sym_off: HashMap::default(),
        code_abs: vec![],
        init_funcs: vec![],
    };
    for p in wp::Parser::new(0).parse_all(bytes) {
        match p.map_err(|e| format!("{}: {e}", o.name))? {
            wp::Payload::TypeSection(r) => {
                for t in r.into_iter_err_on_gc_types() {
                    o.types.push(t.map_err(|e| format!("{}: {e}", o.name))?);
                }
            }
            wp::Payload::ImportSection(r) => {
                for imp in r.into_imports() {
                    let imp = imp.map_err(|e| format!("{}: {e}", o.name))?;
                    match imp.ty {
                        wp::TypeRef::Func(t) => {
                            o.fimports.push((imp.module.into(), imp.name.into(), t))
                        }
                        wp::TypeRef::Global(_) => {
                            o.gimports.push((imp.module.into(), imp.name.into()))
                        }
                        _ => {}
                    }
                }
            }
            wp::Payload::FunctionSection(r) => {
                for t in r {
                    o.ftypes
                        .push(t.map_err(|e| format!("{}: {e}", o.name))?);
                }
            }
            wp::Payload::ExportSection(r) => {
                for e in r {
                    let e = e.map_err(|e| format!("{}: {e}", o.name))?;
                    if e.kind == wp::ExternalKind::Func {
                        o.exports.insert(e.name.into(), e.index);
                    }
                }
            }
            wp::Payload::CodeSectionEntry(b) => o.bodies.push(b),
            wp::Payload::CustomSection(c)
                if !matches!(
                    c.name(),
                    "pliron.link" | "name" | "producers" | "target_features" | "linking"
                ) && !c.name().starts_with("reloc.")
                    && !c.name().starts_with(".debug") =>
            {
                o.customs.push((c.name().to_string(), c.data()));
            }
            wp::Payload::CustomSection(c) if c.name() == "target_features" => {
                let mut r = wp::BinaryReader::new(c.data(), 0);
                for _ in 0..r
                    .read_var_u32()
                    .map_err(|e| format!("{}: {e}", o.name))?
                {
                    let prefix = r.read_u8().map_err(|e| format!("{}: {e}", o.name))?;
                    let name = r.read_string().map_err(|e| format!("{}: {e}", o.name))?;
                    if prefix == b'+' {
                        o.features.push(name.to_string());
                    }
                }
            }
            wp::Payload::CustomSection(c) if c.name() == "pliron.link" => {
                let mut r = Rd(c.data());
                for _ in 0..r.u32() {
                    let n = r.str();
                    let f = r.u8();
                    o.funcs.push((n, f));
                }
                for _ in 0..r.u32() {
                    let name = r.str();
                    let flags = r.u8();
                    let align = r.u32();
                    let bytes = r.bytes().to_vec();
                    let relocs = (0..r.u32())
                        .map(|_| {
                            let off = r.u32();
                            let func = r.u8() != 0;
                            let sym = r.str();
                            (off, func, sym, r.u32() as i32)
                        })
                        .collect();
                    o.data_names.entry(name.clone()).or_insert(o.data.len());
                    o.data.push(DataObj {
                        name,
                        flags,
                        prio: DEFAULT_PRIO,
                        align,
                        bytes,
                        relocs,
                    });
                }
                // Trailer (absent in objects without one): the priorities
                // of the `.init_array.N` entries, by data index.
                if !r.0.is_empty() {
                    for _ in 0..r.u32() {
                        let (di, prio) = (r.u32() as usize, r.u32());
                        o.data
                            .get_mut(di)
                            .ok_or_else(|| format!("{}: priority of data object {di}", o.name))?
                            .prio = prio;
                    }
                }
            }
            _ => {}
        }
    }
    llvm::ingest(&mut o, bytes)?;
    Ok(o)
}

#[derive(Clone, Copy, Debug)]
enum Def {
    Func(usize, u32),
    Data(usize, usize),
}

impl Obj<'_> {
    fn local(&self, oi: usize, sym: &str) -> Option<Def> {
        if let Some(&f) = self.exports.get(sym) {
            return Some(Def::Func(oi, f));
        }
        self.data_names.get(sym).map(|&i| Def::Data(oi, i))
    }

    fn globals(&self, oi: usize) -> impl Iterator<Item = (&str, Def)> {
        let fs = self
            .funcs
            .iter()
            .filter(|(_, f)| f & GLOBAL != 0)
            .map(move |(n, _)| (&n[..], Def::Func(oi, self.exports[n])));
        let ds = self
            .data
            .iter()
            .enumerate()
            .filter(|(_, d)| d.flags & GLOBAL != 0)
            .map(move |(i, d)| (&d.name[..], Def::Data(oi, i)));
        fs.chain(ds)
    }

    fn refs(&self) -> impl Iterator<Item = &str> {
        let fi = self
            .fimports
            .iter()
            .filter(|i| i.0 == "env")
            .map(|i| &i.1[..]);
        let gi = self
            .gimports
            .iter()
            .filter(|g| g.0.starts_with("GOT."))
            .map(|g| &g.1[..]);
        let dr = self
            .data
            .iter()
            .flat_map(|d| d.relocs.iter().map(|r| &r.2[..]));
        let ca = self.code_abs.iter().map(|r| &r.sym[..]);
        fi.chain(gi).chain(dr).chain(ca)
    }
}

// r[impl wasm.ld.got]
struct Mapper<'m> {
    funcs: &'m [u32],
    globals: &'m [u32],
    types: &'m [u32],
    /// Per global-import index: link-time constant for GOT.* imports
    /// (data addresses and table slots) chosen for folding. Bodies read
    /// them as `i32.const` instead of `global.get`.
    gconsts: &'m [Option<i32>],
}

impl Reencode for Mapper<'_> {
    type Error = std::convert::Infallible;
    fn function_index(&mut self, f: u32) -> Result<u32, ReError<Self::Error>> {
        Ok(self.funcs[f as usize])
    }
    fn global_index(&mut self, g: u32) -> Result<u32, ReError<Self::Error>> {
        Ok(self.globals[g as usize])
    }
    fn type_index(&mut self, t: u32) -> Result<u32, ReError<Self::Error>> {
        Ok(self.types[t as usize])
    }
    fn table_index(&mut self, _: u32) -> Result<u32, ReError<Self::Error>> {
        Ok(0)
    }
    fn memory_index(&mut self, _: u32) -> Result<u32, ReError<Self::Error>> {
        Ok(0)
    }
    fn instruction<'a>(
        &mut self,
        arg: wp::Operator<'a>,
    ) -> Result<we::Instruction<'a>, ReError<Self::Error>> {
        // GOT globals hold link-time constants (data address, table
        // slot); fold the read into an immediate like a static address.
        if let wp::Operator::GlobalGet { global_index } = arg
            && let Some(Some(v)) = self.gconsts.get(global_index as usize)
        {
            return Ok(we::Instruction::I32Const(*v));
        }
        wasm_encoder::reencode::utils::instruction(self, arg)
    }
}

/// Length in bytes of `v` encoded as a signed LEB128.
fn sleb_len(mut v: i32) -> u32 {
    let mut n = 0;
    loop {
        n += 1;
        let sign = v & 0x40 != 0;
        v >>= 7;
        if (v == 0 && !sign) || (v == -1 && sign) {
            return n;
        }
    }
}

fn val_type(t: wp::ValType) -> we::ValType {
    match t {
        wp::ValType::I32 => we::ValType::I32,
        wp::ValType::I64 => we::ValType::I64,
        wp::ValType::F32 => we::ValType::F32,
        wp::ValType::F64 => we::ValType::F64,
        wp::ValType::V128 => we::ValType::V128,
        t => panic!("unsupported value type {t:?}"),
    }
}

/// Links with wasm-ld style `args` (without argv[0]). Also called in-process by rustc.wasm,
/// which cannot spawn a linker.
// r[impl wasm.ld.args]
pub fn link(args: Vec<String>) -> Result<(), String> {
    STACK_SIZE.store(1 << 20, std::sync::atomic::Ordering::Relaxed);
    let mut out = None;
    let mut exports = Vec::new();
    let mut inputs = Vec::new();
    let (mut dirs, mut libs) = (Vec::<String>::new(), Vec::<String>::new());
    let mut entry = true;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-o" => out = it.next().cloned(),
            "--export" => exports.extend(it.next().cloned()),
            "--no-entry" => entry = false,
            "-L" => dirs.extend(it.next().cloned()),
            "-l" => libs.extend(it.next().cloned()),
            "-z" => it.next().into_iter().for_each(|o| set_z_option(o)),
            "-m" | "-flavor" | "--sysroot" => {
                it.next();
            }
            s if s.starts_with("-z") => set_z_option(&s[2..]),
            s if s.starts_with("--export=") => exports.push(s["--export=".len()..].to_string()),
            s if s.starts_with("-L") => dirs.push(s[2..].to_string()),
            s if s.starts_with("-l") => libs.push(s[2..].to_string()),
            s if s.starts_with('-') => {}
            s => inputs.push(s.to_string()),
        }
    }
    let out = out.ok_or("missing -o")?;
    for l in &libs {
        let f = format!("lib{l}.a");
        let p = dirs
            .iter()
            .map(|d| std::path::Path::new(d).join(&f))
            .find(|p| p.exists())
            .ok_or_else(|| format!("cannot find -l{l}"))?;
        inputs.push(p.to_string_lossy().into_owned());
    }

    // Read inputs: direct objects are always linked; archive members on demand.
    let mut blobs: Vec<(String, Vec<u8>, bool)> = Vec::new();
    for path in &inputs {
        let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        if data.starts_with(b"!<arch>\n") {
            let ar = object::read::archive::ArchiveFile::parse(&*data)
                .map_err(|e| format!("{path}: {e}"))?;
            for m in ar.members() {
                let m = m.map_err(|e| format!("{path}: {e}"))?;
                let bytes = m.data(&*data).map_err(|e| format!("{path}: {e}"))?;
                if bytes.starts_with(b"\0asm") {
                    let n = format!("{path}({})", String::from_utf8_lossy(m.name()));
                    blobs.push((n, bytes.to_vec(), true));
                }
            }
        } else if data.starts_with(b"\0asm") {
            blobs.push((path.clone(), data, false));
        }
    }
    // LLVM index relocs must be rewritten before FunctionBody borrows the
    // bytes (GC/Mapper expect object-local indices already in place).
    for (_, b, _) in &mut blobs {
        llvm::prepatch(b)?;
    }
    let mut objs = Vec::new();
    for (n, b, _) in &blobs {
        objs.push(parse(n.clone(), b)?);
    }

    // r[impl wasm.ld.resolve]
    // Resolve: pull archive members until no undefined symbol can be satisfied.
    let mut provider: HashMap<&str, usize> = HashMap::default();
    for (oi, o) in objs.iter().enumerate() {
        if blobs[oi].2 {
            for (n, _) in o.globals(oi) {
                provider.entry(n).or_insert(oi);
            }
        }
    }
    let mut included: Vec<usize> = (0..objs.len()).filter(|&i| !blobs[i].2).collect();
    let mut is_in = vec![false; objs.len()];
    let mut defs: HashMap<String, Def> = HashMap::default();
    let mut k = 0;
    for &i in &included {
        is_in[i] = true;
    }
    // Explicit exports and the command entry point root archive members.
    let roots = exports
        .iter()
        .map(|s| &s[..])
        .chain(entry.then_some("_start"));
    for r in roots {
        if let Some(&p) = provider.get(r)
            && !is_in[p]
        {
            is_in[p] = true;
            included.push(p);
        }
    }
    let def_obj = |d: &Def| match d {
        Def::Func(oi, _) | Def::Data(oi, _) => *oi,
    };
    while k < included.len() {
        let oi = included[k];
        for (n, d) in objs[oi].globals(oi) {
            // When several objects define a symbol, the earliest input wins
            // (ELF's first-definition rule): e.g. std's panic_impl beats the
            // same-named def in a later archive like libc.a.
            match defs.entry(n.to_string()) {
                Entry::Occupied(mut e) => {
                    if def_obj(&d) < def_obj(e.get()) {
                        e.insert(d);
                    }
                }
                Entry::Vacant(e) => {
                    e.insert(d);
                }
            }
        }
        k += 1;
        if k == included.len() {
            let mut want = Vec::new();
            for &oi in &included {
                for r in objs[oi].refs() {
                    if objs[oi].local(oi, r).is_none() && !defs.contains_key(r) {
                        if let Some(&p) = provider.get(r) {
                            if !is_in[p] {
                                is_in[p] = true;
                                want.push(p);
                            }
                        }
                    }
                }
            }
            included.extend(want);
        }
    }
    let resolve = |oi: usize, sym: &str| objs[oi].local(oi, sym).or_else(|| defs.get(sym).copied());

    // Mark-sweep GC at symbol granularity. Roots: the command-line exports
    // (or every global function of a non-archive object when none are
    // given, matching the default export list below), `_start`, every
    // `.init_array` object and LLVM init function, every `#[used(linker)]`
    // datum, and `__pliron_prof_*` objects.
    // Edges: a live function's *reachable* `call`/`ref.func`/`return_call`
    // operands (imports resolve by symbol, defined functions by index) and
    // its `global.get`/`global.set` of GOT.mem/GOT.func imports; a live
    // data object's relocation targets. Everything unmarked is dropped
    // from the function/code/data/table sections.
    // r[impl wasm.ld.gc]
    let mut live_f: HashSet<(usize, u32)> = HashSet::default();
    let mut live_d: HashSet<(usize, usize)> = HashSet::default();
    // Function imports touched by a live body's reachable code; only
    // those need an entry in the output import section.
    let mut used_imp: HashSet<(usize, u32)> = HashSet::default();
    // Per-object GOT global-import use counts in live bodies; the
    // fold-or-keep decision below compares immediate size against the
    // cost of keeping a GOT global entry.
    let mut got_uses: HashMap<(usize, u32), u32> = HashMap::default();
    let mut wl: Vec<Def> = Vec::new();
    // Type indices referenced per live body (`block`/`loop`/`if`/`try`
    // blocktypes and `*_indirect` type operands): collected during the GC
    // scan so live bodies are decoded once, not twice. Dedup losers are
    // filtered out when the set is consumed below.
    let mut trefs: HashMap<usize, Vec<(u32, Vec<u32>)>> = HashMap::default();
    let roots: Vec<String> = if exports.is_empty() {
        included
            .iter()
            .filter(|&&oi| !blobs[oi].2)
            .flat_map(|&oi| {
                objs[oi]
                    .funcs
                    .iter()
                    .filter(|f| f.1 & GLOBAL != 0)
                    .map(|f| f.0.clone())
            })
            .collect()
    } else {
        exports.clone()
    };
    for n in roots.iter().map(|s| &s[..]).chain(entry.then_some("_start")) {
        if let Some(&d) = defs.get(n) {
            wl.push(d);
        }
    }
    for &oi in &included {
        for (di, d) in objs[oi].data.iter().enumerate() {
            if d.flags & (INIT_ARRAY | USED) != 0 || d.name.starts_with("__pliron_prof_") {
                wl.push(Def::Data(oi, di));
            }
        }
        for (_, sym) in &objs[oi].init_funcs {
            wl.extend(resolve(oi, sym));
        }
    }
    while let Some(d) = wl.pop() {
        match d {
            Def::Func(oi, f) => {
                let o = &objs[oi];
                let bi = f - o.fimports.len() as u32;
                if !live_f.insert((oi, bi)) {
                    continue;
                }
                let ops = o.bodies[bi as usize]
                    .get_operators_reader()
                    .map_err(|e| format!("{}: {e:?}", o.name))?;
                // Only reachable instructions contribute edges: a call in
                // code dominated by `unreachable`/`return`/`br` can never
                // execute, so it must not pin its callee. `frames[i]` is
                // true while the enclosing block is past an unconditional
                // terminator; `else` starts a fresh arm. `dead` counts the
                // true frames so reachability is O(1) per instruction.
                // Seeded with the implicit function-body frame.
                let mut frames: Vec<bool> = vec![false];
                let mut dead = 0usize;
                let mut uref = Vec::new();
                for op in ops {
                    let op = op.map_err(|e| format!("{}: {e:?}", o.name))?;
                    let reachable = dead == 0;
                    // Type indices must be marked even by dead code: the
                    // bytes are emitted verbatim, so a `call_indirect` or
                    // blocktype in unreachable code still names a type.
                    match &op {
                        wp::Operator::Block { blockty }
                        | wp::Operator::Loop { blockty }
                        | wp::Operator::If { blockty }
                        | wp::Operator::Try { blockty } => {
                            if let wp::BlockType::FuncType(t) = blockty {
                                uref.push(*t);
                            }
                        }
                        wp::Operator::TryTable { try_table } => {
                            if let wp::BlockType::FuncType(t) = try_table.ty {
                                uref.push(t);
                            }
                        }
                        wp::Operator::CallIndirect { type_index, .. }
                        | wp::Operator::ReturnCallIndirect { type_index, .. } => {
                            uref.push(*type_index);
                        }
                        _ => {}
                    }
                    match op {
                        wp::Operator::Block { .. }
                        | wp::Operator::Loop { .. }
                        | wp::Operator::If { .. }
                        | wp::Operator::Try { .. }
                        | wp::Operator::TryTable { .. } => frames.push(false),
                        wp::Operator::Else
                        | wp::Operator::Catch { .. }
                        | wp::Operator::CatchAll => {
                            if let Some(t) = frames.last_mut()
                                && std::mem::replace(t, false)
                            {
                                dead -= 1;
                            }
                        }
                        wp::Operator::End | wp::Operator::Delegate { .. } => {
                            if frames.pop() == Some(true) {
                                dead -= 1;
                            }
                        }
                        _ => {
                            if reachable {
                                match op {
                                    wp::Operator::Call { function_index: i }
                                    | wp::Operator::RefFunc { function_index: i }
                                    | wp::Operator::ReturnCall { function_index: i } => {
                                        if (i as usize) < o.fimports.len() {
                                            used_imp.insert((oi, i));
                                            let (m, n, _) = &o.fimports[i as usize];
                                            if m == "env"
                                                && let Some(d) = resolve(oi, n)
                                            {
                                                wl.push(d);
                                            }
                                        } else {
                                            wl.push(Def::Func(oi, i));
                                        }
                                    }
                                    wp::Operator::GlobalGet { global_index: i }
                                    | wp::Operator::GlobalSet { global_index: i } => {
                                        if let Some((m, n)) = o.gimports.get(i as usize)
                                            && (m == "GOT.mem" || m == "GOT.func")
                                        {
                                            *got_uses.entry((oi, i)).or_insert(0) += 1;
                                            if let Some(d) = resolve(oi, n) {
                                                wl.push(d);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            // Unconditional control-flow transfer: the rest
                            // of this block is unreachable until its `end`.
                            // (`return_call` etc. execute, so their edge was
                            // recorded above.)
                            match op {
                                wp::Operator::Unreachable
                                | wp::Operator::Br { .. }
                                | wp::Operator::BrTable { .. }
                                | wp::Operator::Return
                                | wp::Operator::ReturnCall { .. }
                                | wp::Operator::ReturnCallIndirect { .. }
                                | wp::Operator::Throw { .. }
                                | wp::Operator::Rethrow { .. } => {
                                    if let Some(t) = frames.last_mut()
                                        && !*t
                                    {
                                        *t = true;
                                        dead += 1;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if !uref.is_empty() {
                    trefs.entry(oi).or_default().push((bi, uref));
                }
                // LLVM MEMORY_ADDR / TABLE_INDEX in this body.
                for r in &objs[oi].code_abs {
                    if r.body == bi
                        && let Some(d) = resolve(oi, &r.sym)
                    {
                        wl.push(d);
                    }
                }
            }
            Def::Data(oi, di) => {
                if !live_d.insert((oi, di)) {
                    continue;
                }
                for (_, _, sym, _) in &objs[oi].data[di].relocs {
                    if let Some(d) = resolve(oi, sym) {
                        wl.push(d);
                    }
                }
            }
        }
    }
    // Cross-object duplicate bodies: the backend may emit the same
    // instance in several objects (xcgu copies); each object's internal
    // references point at its own copy, so every copy stays live.
    // Identical mangled names denote the same instance — same semantics —
    // so keep the smallest live body and redirect the losers' references
    // (calls, table entries, GOT, data relocs) to it through `fout`.
    // Restricted to rustc-mangled names with identical link flags and
    // signatures so an `export_name`/weak collision can't merge distinct
    // definitions. Loser bodies leave `live_f` before type/function
    // numbering so their slots are never emitted; `alias_f` records the
    // (oi, func-index) -> (oi, func-index) redirects. PLIRON_LDEDUP=0
    // disables.
    // r[impl wasm.ld.dedup]
    let mut alias_f: HashMap<(usize, u32), (usize, u32)> = HashMap::default();
    if std::env::var_os("PLIRON_LDEDUP").is_none_or(|v| v != "0") {
        let mut by_name: HashMap<&str, Vec<(usize, u32)>> = HashMap::default();
        for &oi in &included {
            let o = &objs[oi];
            let nimp = o.fimports.len() as u32;
            for (n, &f) in &o.exports {
                if f >= nimp && live_f.contains(&(oi, f - nimp)) {
                    by_name.entry(n.as_str()).or_default().push((oi, f));
                }
            }
        }
        let info = |oi: usize, n: &str, f: u32| -> Option<(u8, Vec<wp::ValType>, Vec<wp::ValType>)> {
            let o = &objs[oi];
            let bi = (f - o.fimports.len() as u32) as usize;
            let flags = o.funcs.iter().find(|(m, _)| m == n)?.1;
            if flags & 2 != 0 {
                return None;
            }
            let t = &o.types[o.ftypes[bi] as usize];
            Some((
                flags,
                t.params().to_vec(),
                t.results().to_vec(),
            ))
        };
        for (n, mut copies) in by_name {
            if copies.len() < 2
                || !(n.starts_with("_R") || n.starts_with("_ZN") || n.starts_with("ZN"))
            {
                continue;
            }
            let Some(want) = info(copies[0].0, n, copies[0].1) else {
                continue;
            };
            if copies
                .iter()
                .any(|&(oi, f)| info(oi, n, f).as_ref() != Some(&want))
            {
                continue;
            }
            // Smallest body wins; object order then index breaks ties.
            copies.sort_by_key(|&(oi, f)| {
                (
                    objs[oi].bodies[(f - objs[oi].fimports.len() as u32) as usize]
                        .range()
                        .len(),
                    oi,
                    f,
                )
            });
            let winner = copies[0];
            for &(oi, f) in &copies[1..] {
                live_f.remove(&(oi, f - objs[oi].fimports.len() as u32));
                alias_f.insert((oi, f), winner);
            }
        }
    }

    // Is this definition emitted? Dedup losers count as live: their
    // references redirect to the winner, which is emitted.
    let is_live = |d: Def| match d {
        Def::Func(oi, f) => {
            let (oi, f) = alias_f.get(&(oi, f)).copied().unwrap_or((oi, f));
            live_f.contains(&(oi, f - objs[oi].fimports.len() as u32))
        }
        Def::Data(oi, di) => live_d.contains(&(oi, di)),
    };

    // An import can also be needed by name, without a call edge: a live
    // `GOT.func` global or a func relocation in live data resolves an
    // undefined function symbol through the host-import table
    // (`value_of` below). Mark every import carrying such a name.
    let mut want: HashSet<&str> = HashSet::default();
    for &oi in &included {
        for (m, n) in &objs[oi].gimports {
            if m == "GOT.func" && resolve(oi, n).is_none() {
                want.insert(n);
            }
        }
        for (di, d) in objs[oi].data.iter().enumerate() {
            if live_d.contains(&(oi, di)) {
                for (_, func, sym, _) in &d.relocs {
                    if *func && resolve(oi, sym).is_none() {
                        want.insert(sym);
                    }
                }
            }
        }
        for r in &objs[oi].code_abs {
            if r.func
                && live_f.contains(&(oi, r.body))
                && resolve(oi, &r.sym).is_none()
            {
                want.insert(&r.sym);
            }
        }
    }
    for &oi in &included {
        for (i, (_, n, _)) in objs[oi].fimports.iter().enumerate() {
            if want.contains(n.as_str()) {
                used_imp.insert((oi, i as u32));
            }
        }
    }
    // r[impl wasm.ld.ctors]
    // Who runs the constructors? As in wasm-ld: when the program takes
    // care of it — live code calls `__wasm_call_ctors` or takes its address
    // (a WASI `_start`/`_initialize` does), an input defines it, or it is
    // exported for the embedder — nothing more happens. Otherwise, in a
    // module that has constructors, every exported function is wrapped so
    // they have run before its body does (the wrappers are built below).
    // `PLIRON_WASM_CTORWRAP=0` leaves the exports alone.
    let has_ctors = included.iter().any(|&oi| {
        !objs[oi].init_funcs.is_empty()
            || objs[oi].data.iter().enumerate().any(|(di, d)| {
                d.flags & INIT_ARRAY != 0 && !d.relocs.is_empty() && live_d.contains(&(oi, di))
            })
    });
    let ctors_called = defs.contains_key(CALL_CTORS)
        || exports.iter().any(|n| n == CALL_CTORS)
        || want.contains(CALL_CTORS)
        || used_imp.iter().any(|&(oi, i)| {
            let (m, n, _) = &objs[oi].fimports[i as usize];
            m == "env" && n == CALL_CTORS
        });
    let wrap_exports = has_ctors
        && !ctors_called
        && std::env::var_os("PLIRON_WASM_CTORWRAP").is_none_or(|v| v != "0");
    // Does the output still need this import? `env` imports that resolve
    // to a definition (or `__wasm_call_ctors`) are linked, not imported.
    // r[impl wasm.ld.imports]
    let imp_used = |oi: usize, i: usize| -> bool {
        let (m, n, _) = &objs[oi].fimports[i];
        (used_imp.contains(&(oi, i as u32)))
            && !(m == "env" && (resolve(oi, n).is_some() || n == CALL_CTORS))
    };

    // Types: only signatures a live function, needed import, or an
    // instruction in a live body actually references.
    let mut types: Vec<wp::FuncType> = Vec::new();
    // (params, results) arity -> output indices, so dedup compares only
    // inside a small bucket instead of scanning all types so far.
    let mut tidx: HashMap<(usize, usize), Vec<u32>> = HashMap::default();
    let mut tmaps: HashMap<usize, Vec<u32>> = HashMap::default();
    for &oi in &included {
        let o = &objs[oi];
        let mut used = vec![false; o.types.len()];
        for (i, t) in o.ftypes.iter().enumerate() {
            if live_f.contains(&(oi, i as u32)) {
                used[*t as usize] = true;
            }
        }
        for i in 0..o.fimports.len() {
            if imp_used(oi, i) {
                used[o.fimports[i].2 as usize] = true;
            }
        }
        // Body type references were collected during the GC scan; dedup
        // losers have left `live_f` and contribute nothing.
        if let Some(list) = trefs.get(&oi) {
            for (bi, u) in list {
                if live_f.contains(&(oi, *bi)) {
                    for &t in u {
                        used[t as usize] = true;
                    }
                }
            }
        }
        let m = o
            .types
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if !used[i] {
                    // Dead: only live bodies/funcs are emitted, so this
                    // index is never remapped.
                    return u32::MAX;
                }
                let key = (t.params().len(), t.results().len());
                let bucket = tidx.entry(key).or_default();
                match bucket.iter().find(|&&i| types[i as usize] == *t) {
                    Some(&i) => i,
                    None => {
                        types.push(t.clone());
                        let i = types.len() as u32 - 1;
                        bucket.push(i);
                        i
                    }
                }
            })
            .collect();
        tmaps.insert(oi, m);
    }

    // Functions: host imports first, then every included object's bodies.
    // Only `env` imports are link-time symbols; other modules (e.g.
    // `wasi_snapshot_preview1`) are always provided by the host.
    let mut host: Vec<(String, String, u32)> = Vec::new();
    let mut host_idx: HashMap<(&str, &str), u32> = HashMap::default();
    for &oi in &included {
        for (i, (m, n, t)) in objs[oi].fimports.iter().enumerate() {
            if imp_used(oi, i) && !host_idx.contains_key(&(m.as_str(), n.as_str())) {
                host_idx.insert((m.as_str(), n.as_str()), host.len() as u32);
                host.push((m.clone(), n.clone(), tmaps[&oi][*t as usize]));
            }
        }
    }
    // Output function indices: host imports, then each object's live
    // bodies in link order. Dead functions map to u32::MAX; dead-local
    // references cannot occur in live bodies, so their slots are unused.
    let mut fout: HashMap<usize, Vec<u32>> = HashMap::default();
    let mut next = host.len() as u32;
    for &oi in &included {
        let mut v = vec![u32::MAX; objs[oi].bodies.len()];
        for (i, f) in v.iter_mut().enumerate() {
            if live_f.contains(&(oi, i as u32)) {
                *f = next;
                next += 1;
            }
        }
        fout.insert(oi, v);
    }
    // `__wasm_call_ctors` is synthesized after every object's bodies,
    // then a tombstone `unreachable` function that dead-region
    // `ref.func`/`call` references are remapped onto: it is *not* a
    // borrowed import slot, so it can be declared without keeping a
    // real import alive (wasm-bindgen strips `__wbindgen_describe`, a
    // typical import 0). The `main` wrapper, `__wasm_call_ctors_once` and
    // the export wrappers follow when the module has them.
    let ctors_fn = next;
    let tomb_fn = ctors_fn + 1;
    let func_out = |d: Def| -> Option<u32> {
        match d {
            Def::Func(oi, f) => {
                let (oi, f) = alias_f.get(&(oi, f)).copied().unwrap_or((oi, f));
                match fout[&oi][(f - objs[oi].fimports.len() as u32) as usize] {
                    u32::MAX => None,
                    x => Some(x),
                }
            }
            Def::Data(..) => None,
        }
    };
    let mut fmaps: HashMap<usize, Vec<u32>> = HashMap::default();
    for &oi in &included {
        let o = &objs[oi];
        let mut m = Vec::new();
        for (md, n, _) in &o.fimports {
            m.push(match resolve(oi, n).filter(|_| md == "env") {
                Some(d @ Def::Func(..)) => func_out(d).unwrap_or(tomb_fn),
                Some(Def::Data(..)) => {
                    return Err(format!("{}: {n} is data, called as a function", o.name));
                }
                None if md == "env" && n == CALL_CTORS => ctors_fn,
                // Unused imports were dropped from `host`; a tombstone
                // slot is only ever referenced from dead code.
                None => host_idx
                    .get(&(md.as_str(), n.as_str()))
                    .copied()
                    .unwrap_or(tomb_fn),
            });
        }
        let nimp = o.fimports.len() as u32;
        m.extend(fout[&oi].iter().enumerate().map(|(bi, &f)| {
            if let Some(&(woi, wf)) = alias_f.get(&(oi, bi as u32 + nimp)) {
                let f = fout[&woi][(wf - objs[woi].fimports.len() as u32) as usize];
                return if f == u32::MAX { tomb_fn } else { f };
            }
            if f == u32::MAX {
                tomb_fn
            } else {
                f
            }
        }));
        fmaps.insert(oi, m);
    }

    // Identical anonymous constants share one copy
    // (`PLIRON_WASM_DATAMERGE`, default on since 2026-12-21, `=0` off;
    // read by the linker).
    // r[impl wasm.ld.datamerge]
    let dmerged = if std::env::var_os("PLIRON_WASM_DATAMERGE").is_none_or(|v| v != "0") {
        let t0 = std::time::Instant::now();
        let (m, st) = datamerge::merge(&objs, &included, &live_d, &resolve);
        if std::env::var_os("PLIRON_WASM_LD_VERBOSE").is_some() {
            eprintln!(
                "pliron-wasm-ld: datamerge: {} of {} constants merged, {} bytes ({} rounds), {:?}",
                st.merged,
                st.candidates,
                st.bytes,
                st.rounds,
                t0.elapsed()
            );
        }
        m
    } else {
        HashMap::default()
    };

    // r[impl wasm.ld.layout]
    // Data layout: live objects only; a merged constant takes its
    // representative's address (laid out earlier: representatives come
    // first in link order).
    let mut addr: HashMap<(usize, usize), u32> = HashMap::default();
    let mut cur = 1024 + stack();
    for &oi in &included {
        for (di, d) in objs[oi].data.iter().enumerate() {
            if !live_d.contains(&(oi, di)) {
                continue;
            }
            if let Some(r) = dmerged.get(&(oi, di)) {
                addr.insert((oi, di), addr[r]);
                continue;
            }
            cur = cur.next_multiple_of(d.align.max(1));
            addr.insert((oi, di), cur);
            cur += d.bytes.len() as u32;
        }
    }
    // `__pliron_prof_hdrs`: a synthesized `[count][u32 addrs...]` table of
    // every live `__pliron_prof_hdr.*` data object, exported as an i32
    // global — a PGO-instrumented wasm module has no runtime; the host
    // reads this table + the counters out of linear memory after running
    // (docs/pgo.md).
    let prof_hdrs: Vec<u32> = included
        .iter()
        .flat_map(|&oi| {
            objs[oi]
                .data
                .iter()
                .enumerate()
                .map(move |(di, d)| (oi, di, d))
        })
        .filter(|&(oi, di, d)| {
            d.name.starts_with("__pliron_prof_hdr.") && live_d.contains(&(oi, di))
        })
        .map(|(oi, di, _)| addr[&(oi, di)])
        .collect();
    let prof_tab = if prof_hdrs.is_empty() {
        0
    } else {
        let a = cur.next_multiple_of(4);
        cur = a + 4 + 4 * prof_hdrs.len() as u32;
        a
    };
    // `__pliron_eh`: flag (+0) and exception pointer (+4) for the backend's
    // emulated unwinding; zero-initialized, so no segment is emitted.
    // r[impl wasm.eh.word]
    let eh = cur.next_multiple_of(8);
    cur = eh + 8;
    // The "constructors have run" word of the export wrappers: zero until
    // the first export call. It lives in memory, next to the state the
    // constructors build, rather than in a global: instances that share
    // a memory share it, and a memory snapshot keeps it.
    let ctors_done = cur;
    if wrap_exports {
        cur += 4;
    }
    let data_end = cur;
    let heap_base = cur.next_multiple_of(16);
    let pages = (heap_base as u64).div_ceil(65536) + 1;
    let heap_end = (pages * 65536) as u32;

    // Function table: slot 0 is null.
    let mut table: Vec<u32> = Vec::new();
    let slot = |f: u32, table: &mut Vec<u32>| -> u32 {
        match table.iter().position(|&x| x == f) {
            Some(i) => i as u32 + 1,
            None => {
                table.push(f);
                table.len() as u32
            }
        }
    };
    let value_of =
        |oi: usize, sym: &str, func: bool, table: &mut Vec<u32>| -> Result<u32, String> {
            match (resolve(oi, sym), sym) {
                (Some(Def::Data(o, d)), _) if !func => {
                    let base = addr
                        .get(&(o, d))
                        .copied()
                        .ok_or_else(|| format!("{sym}: dead data referenced"))?;
                    let extra = objs[o].data_sym_off.get(sym).copied().unwrap_or(0);
                    Ok(base.wrapping_add(extra))
                }
                (Some(d @ Def::Func(..)), _) if func => Ok(slot(
                    func_out(d)
                        .ok_or_else(|| format!("{sym}: dead function referenced"))?,
                    table,
                )),
                (None, CALL_CTORS) if func => Ok(slot(ctors_fn, table)),
                (None, "__heap_base") => Ok(heap_base),
                (None, "__data_end") => Ok(data_end),
                (None, "__heap_end") => Ok(heap_end),
                (None, "__pliron_eh") => Ok(eh),
                (None, _) if func => {
                    let h = host
                        .iter()
                        .position(|h| h.1 == sym)
                        .ok_or_else(|| format!("undefined function {sym}"))?;
                    Ok(slot(h as u32, table))
                }
                _ => Err(format!(
                    "{}: undefined {} {sym}",
                    objs[oi].name,
                    if func { "function" } else { "symbol" }
                )),
            }
        };

    // Globals: 0 is the stack pointer; synthetic mutable globals (e.g.
    // PLIRON_WASM_TRIP's counter) come next, then each GOT import's
    // constant. GOT base depends on how many synthetics exist.
    let trip = included
        .iter()
        .flat_map(|&oi| &objs[oi].gimports)
        .any(|(m, n)| m == "env" && n == "__pliron_trip");
    let n_synth = trip as u32;
    let mut gvals: Vec<u32> = Vec::new();
    let mut gmaps: HashMap<usize, Vec<u32>> = HashMap::default();
    let mut gconsts: HashMap<usize, Vec<Option<i32>>> = HashMap::default();
    for &oi in &included {
        let mut m = Vec::new();
        let mut gc = Vec::new();
        for (gi, (module, n)) in objs[oi].gimports.iter().enumerate() {
            let (g, c) = match (module.as_str(), n.as_str()) {
                ("env", "__stack_pointer") => (0, None),
                ("env", "__pliron_trip") => (1, None),
                ("GOT.mem", s) | ("GOT.func", s) => {
                    // GOT entries are link-time constants, so bodies can
                    // read them as i32.const (see Mapper::instruction)
                    // instead of keeping an immutable GOT global around.
                    // But a large address encodes wider than a small
                    // global index: fold only when the immediate form is
                    // no bigger overall than the global it replaces.
                    // Dead targets are only consulted by dead bodies.
                    let live = resolve(oi, s).is_none_or(|d| is_live(d));
                    if !live {
                        (0, None)
                    } else {
                        let v = value_of(oi, s, module == "GOT.func", &mut table)?;
                        let uses = got_uses.get(&(oi, gi as u32)).copied().unwrap_or(0);
                        if uses * (1 + sleb_len(v as i32)) <= 8 + uses * 3 {
                            (0, Some(v as i32))
                        } else {
                            gvals.push(v);
                            (n_synth + gvals.len() as u32, None)
                        }
                    }
                }
                (m, s) => {
                    return Err(format!(
                        "{}: unknown global import {m}.{s}",
                        objs[oi].name
                    ));
                }
            };
            m.push(g);
            gc.push(c);
        }
        gmaps.insert(oi, m);
        gconsts.insert(oi, gc);
    }

    // Data bytes with relocations applied.
    let mut segs: Vec<(u32, Vec<u8>)> = Vec::new();
    for &oi in &included {
        for (di, d) in objs[oi].data.iter().enumerate() {
            if !live_d.contains(&(oi, di)) || dmerged.contains_key(&(oi, di)) {
                continue;
            }
            let mut bytes = d.bytes.clone();
            for (off, func, sym, add) in &d.relocs {
                let v = value_of(oi, sym, *func, &mut table)?.wrapping_add(*add as u32);
                bytes[*off as usize..*off as usize + 4].copy_from_slice(&v.to_le_bytes());
            }
            if bytes.iter().any(|&b| b != 0) {
                segs.push((addr[&(oi, di)], bytes));
            }
        }
    }
    // Reserve table slots for LLVM TABLE_INDEX immediates in live bodies
    // before the element section is encoded.
    for &oi in &included {
        for r in &objs[oi].code_abs {
            if r.func && live_f.contains(&(oi, r.body)) {
                let _ = value_of(oi, &r.sym, true, &mut table)?;
            }
        }
    }
    if !prof_hdrs.is_empty() {
        let mut b = Vec::with_capacity(4 + 4 * prof_hdrs.len());
        b.extend_from_slice(&(prof_hdrs.len() as u32).to_le_bytes());
        for a in &prof_hdrs {
            b.extend_from_slice(&a.to_le_bytes());
        }
        segs.push((prof_tab, b));
    }

    // r[impl wasm.ld.ctors]
    // Constructors: every pointer in an `.init_array` entry and every
    // LLVM init function, by priority (lower first), ties in link order.
    let mut ctors: Vec<(u32, u32)> = Vec::new();
    for &oi in &included {
        let ctor = |sym: &str, func: bool| {
            resolve(oi, sym)
                .filter(|_| func)
                .and_then(func_out)
                .ok_or_else(|| format!("{}: bad constructor {sym}", objs[oi].name))
        };
        for (prio, sym) in &objs[oi].init_funcs {
            ctors.push((*prio, ctor(sym, true)?));
        }
        for (di, d) in objs[oi].data.iter().enumerate() {
            if d.flags & INIT_ARRAY == 0 || !live_d.contains(&(oi, di)) {
                continue;
            }
            let mut ptrs: Vec<_> = d.relocs.iter().collect();
            ptrs.sort_by_key(|r| r.0);
            for (_, func, sym, _) in ptrs {
                ctors.push((d.prio, ctor(sym, *func)?));
            }
        }
    }
    ctors.sort_by_key(|c| c.0);
    let void_ty = match types
        .iter()
        .position(|t| t.params().is_empty() && t.results().is_empty())
    {
        Some(i) => i as u32,
        None => {
            types.push(wp::FuncType::new([], []));
            types.len() as u32 - 1
        }
    };

    // Like LLVM's FixFunctionBitcasts: a no-arg `main` gets a C `main(argc, argv)`
    // wrapper, which is the entry point wasm-bindgen and other hosts look for.
    // r[impl wasm.ld.main]
    let main_void = match defs.get("main").copied() {
        Some(d @ Def::Func(oi, f)) => func_out(d).filter(|_| {
            let t = &types[tmaps[&oi][objs[oi]
                .ftypes[(f - objs[oi].fimports.len() as u32) as usize]
                as usize] as usize];
            t.params().is_empty() && t.results() == [wp::ValType::I32]
        }),
        _ => None,
    };
    let argc_ty = main_void.map(|_| {
        let want = wp::FuncType::new([wp::ValType::I32, wp::ValType::I32], [wp::ValType::I32]);
        match types.iter().position(|t| *t == want) {
            Some(i) => i as u32,
            None => {
                types.push(want);
                types.len() as u32 - 1
            }
        }
    });
    let main_fn = tomb_fn + 1;

    // Exports.
    let mut ex: Vec<(String, u32)> = Vec::new();
    let start = (entry && defs.contains_key("_start")).then(|| "_start".to_string());
    for n in roots.into_iter().chain(start) {
        if let Some(f) = defs.get(&n).copied().and_then(func_out) {
            if !ex.iter().any(|e| e.0 == n) {
                ex.push((n, f));
            }
        }
    }

    if main_void.is_some() {
        match ex.iter_mut().find(|e| e.0 == "main") {
            Some(e) => e.1 = main_fn,
            None => ex.push(("main".into(), main_fn)),
        }
    }
    // `--export __wasm_call_ctors`: the embedder runs the constructors.
    if exports.iter().any(|n| n == CALL_CTORS) && !defs.contains_key(CALL_CTORS) {
        ex.push((CALL_CTORS.into(), ctors_fn));
    }

    // Output type of every defined function, in index order: the live
    // bodies, `__wasm_call_ctors`, the tombstone, the `main` wrapper.
    let mut ftys: Vec<u32> = Vec::new();
    for &oi in &included {
        for (i, t) in objs[oi].ftypes.iter().enumerate() {
            if live_f.contains(&(oi, i as u32)) {
                ftys.push(tmaps[&oi][*t as usize]);
            }
        }
    }
    ftys.extend([void_ty, void_ty]);
    ftys.extend(argc_ty);

    // r[impl wasm.ld.ctors]
    // Export wrappers (wasm-ld's "command exports", but the constructors
    // run once, not on every call): each exported function `f` becomes
    // `f.command_export`, which calls `__wasm_call_ctors_once` and then
    // `f` with its own arguments. The test of the "done" word is in that
    // callee, not in the wrapper: wasm-bindgen's descriptor interpreter
    // skips the direct calls it finds at the top of the wrapper of
    // `__wbindgen_skip_interpret_calls`, and nothing else.
    let once_fn = ftys.len() as u32 + host.len() as u32;
    let mut wrappers: Vec<(String, u32)> = Vec::new();
    if wrap_exports && !ex.is_empty() {
        ftys.push(void_ty);
        for (n, f) in ex.iter_mut() {
            let target = std::mem::replace(f, once_fn + 1 + wrappers.len() as u32);
            wrappers.push((format!("{n}.command_export"), target));
        }
        for (_, target) in &wrappers {
            ftys.push(ftys[(target - host.len() as u32) as usize]);
        }
    }

    // Encode.
    let mut module = we::Module::new();
    let mut ts = we::TypeSection::new();
    for t in &types {
        ts.ty().function(
            t.params().iter().map(|v| val_type(*v)),
            t.results().iter().map(|v| val_type(*v)),
        );
    }
    module.section(&ts);
    let mut is = we::ImportSection::new();
    for (m, n, t) in &host {
        is.import(m, n, we::EntityType::Function(*t));
    }
    module.section(&is);
    let mut fs = we::FunctionSection::new();
    for t in &ftys {
        fs.function(*t);
    }
    module.section(&fs);
    let mut tab = we::TableSection::new();
    let tsize = table.len() as u64 + 1;
    tab.table(we::TableType {
        element_type: we::RefType::FUNCREF,
        table64: false,
        minimum: tsize,
        maximum: Some(tsize),
        shared: false,
    });
    module.section(&tab);
    let mut ms = we::MemorySection::new();
    ms.memory(we::MemoryType {
        minimum: pages,
        maximum: None,
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&ms);
    let mut gs = we::GlobalSection::new();
    gs.global(
        we::GlobalType {
            val_type: we::ValType::I32,
            mutable: true,
            shared: false,
        },
        &we::ConstExpr::i32_const((1024 + stack()) as i32),
    );
    if trip {
        gs.global(
            we::GlobalType {
                val_type: we::ValType::I32,
                mutable: true,
                shared: false,
            },
            &we::ConstExpr::i32_const(0),
        );
    }
    for v in &gvals {
        gs.global(
            we::GlobalType {
                val_type: we::ValType::I32,
                mutable: false,
                shared: false,
            },
            &we::ConstExpr::i32_const(*v as i32),
        );
    }
    if !prof_hdrs.is_empty() {
        gs.global(
            we::GlobalType {
                val_type: we::ValType::I32,
                mutable: false,
                shared: false,
            },
            &we::ConstExpr::i32_const(prof_tab as i32),
        );
    }
    module.section(&gs);
    let mut es = we::ExportSection::new();
    es.export("memory", we::ExportKind::Memory, 0);
    if !prof_hdrs.is_empty() {
        // stack + trip + GOT values precede it in the global section.
        es.export(
            "__pliron_prof_hdrs",
            we::ExportKind::Global,
            n_synth + 1 + gvals.len() as u32,
        );
    }
    for (n, f) in &ex {
        es.export(n, we::ExportKind::Func, *f);
    }
    module.section(&es);
    let mut els = we::ElementSection::new();
    els.active(
        Some(0),
        &we::ConstExpr::i32_const(1),
        we::Elements::Functions(table.clone().into()),
    );
    // A `ref.func`/`call` inside a dead region of a live body is remapped
    // to the tombstone; declare it so the instruction still validates
    // (`ref.func` requires a declared function).
    els.declared(we::Elements::Functions(vec![tomb_fn].into()));
    module.section(&els);
    let mut code = we::CodeSection::new();
    for &oi in &included {
        let mut m = Mapper {
            funcs: &fmaps[&oi],
            globals: &gmaps[&oi],
            types: &tmaps[&oi],
            gconsts: &gconsts[&oi],
        };
        for (i, b) in objs[oi].bodies.iter().enumerate() {
            if !live_f.contains(&(oi, i as u32)) {
                continue;
            }
            // LLVM absolute / table-index immediates are patched now that
            // addresses and table slots are known.
            let abs: Vec<_> = objs[oi]
                .code_abs
                .iter()
                .filter(|r| r.body == i as u32)
                .collect();
            if abs.is_empty() {
                m.parse_function_body(&mut code, b.clone())
                    .map_err(|e| format!("{}: {e:?}", objs[oi].name))?;
            } else {
                let mut bytes = b.as_bytes().to_vec();
                for r in abs {
                    let v = value_of(oi, &r.sym, r.func, &mut table)?
                        .wrapping_add(r.addend as u32);
                    let slot = &mut bytes[r.off as usize..];
                    if r.sleb {
                        llvm::write_sleb5(slot, v as i32);
                    } else {
                        slot[..4].copy_from_slice(&v.to_le_bytes());
                    }
                }
                let body = wp::FunctionBody::new(wp::BinaryReader::new(&bytes, 0));
                m.parse_function_body(&mut code, body)
                    .map_err(|e| format!("{}: {e:?}", objs[oi].name))?;
            }
        }
    }
    let mut call_ctors = we::Function::new([]);
    for (_, f) in &ctors {
        call_ctors.instruction(&we::Instruction::Call(*f));
    }
    call_ctors.instruction(&we::Instruction::End);
    code.function(&call_ctors);
    let mut tomb = we::Function::new([]);
    tomb.instruction(&we::Instruction::Unreachable);
    tomb.instruction(&we::Instruction::End);
    code.function(&tomb);
    if let Some(orig) = main_void {
        let mut w = we::Function::new([]);
        w.instruction(&we::Instruction::Call(orig));
        w.instruction(&we::Instruction::End);
        code.function(&w);
    }
    if !wrappers.is_empty() {
        // `__wasm_call_ctors_once`. The word is set before the call, so an
        // export entered from a constructor (through the host) does not
        // start them again.
        let word = we::MemArg {
            offset: 0,
            align: 2,
            memory_index: 0,
        };
        let mut once = we::Function::new([]);
        for i in [
            we::Instruction::I32Const(ctors_done as i32),
            we::Instruction::I32Load(word),
            we::Instruction::I32Eqz,
            we::Instruction::If(we::BlockType::Empty),
            we::Instruction::I32Const(ctors_done as i32),
            we::Instruction::I32Const(1),
            we::Instruction::I32Store(word),
            we::Instruction::Call(ctors_fn),
            we::Instruction::End,
            we::Instruction::End,
        ] {
            once.instruction(&i);
        }
        code.function(&once);
        for (_, target) in &wrappers {
            let nparams = types[ftys[(target - host.len() as u32) as usize] as usize]
                .params()
                .len() as u32;
            let mut w = we::Function::new([]);
            w.instruction(&we::Instruction::Call(once_fn));
            for p in 0..nparams {
                w.instruction(&we::Instruction::LocalGet(p));
            }
            w.instruction(&we::Instruction::Call(*target));
            w.instruction(&we::Instruction::End);
            code.function(&w);
        }
    }
    module.section(&code);
    let mut named: Vec<(u32, &str)> = host
        .iter()
        .enumerate()
        .map(|(i, h)| (i as u32, &h.1[..]))
        .collect();
    for &oi in &included {
        for (n, &f) in &objs[oi].exports {
            match fout[&oi][(f - objs[oi].fimports.len() as u32) as usize] {
                u32::MAX => {}
                x => named.push((x, n)),
            }
        }
    }
    named.push((ctors_fn, CALL_CTORS));
    named.push((tomb_fn, "__pliron_dead"));
    if let Some(orig) = main_void {
        named.push((orig, "__original_main"));
        named.push((main_fn, "main"));
    }
    if !wrappers.is_empty() {
        named.push((once_fn, "__wasm_call_ctors_once"));
    }
    for (i, (n, _)) in wrappers.iter().enumerate() {
        named.push((once_fn + 1 + i as u32, n));
    }
    named.sort();
    named.dedup_by_key(|x| x.0);
    let mut fnames = we::NameMap::new();
    for (i, n) in named {
        fnames.append(i, n);
    }
    // Engines cap the segment count (V8: 100k), so coalesce neighbours,
    // zero-filling small gaps.
    let mut merged: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut order: Vec<_> = segs.iter().collect();
    order.sort_by_key(|s| s.0);
    for (a, bytes) in order {
        let (a, bytes) = (*a as u64, bytes.as_slice());
        match merged.last_mut() {
            Some((m, buf)) if a >= *m + buf.len() as u64 && a - (*m + buf.len() as u64) <= 64 => {
                buf.resize((a - *m) as usize, 0);
                buf.extend_from_slice(bytes);
            }
            _ => merged.push((a, bytes.to_vec())),
        }
    }
    let mut ds = we::DataSection::new();
    for (a, bytes) in &merged {
        ds.active(
            0,
            &we::ConstExpr::i32_const(*a as i32),
            bytes.iter().copied(),
        );
    }
    module.section(&ds);
    // r[impl wasm.ld.sections]
    let mut customs: Vec<(&str, Vec<u8>)> = Vec::new();
    for &oi in &included {
        for (n, d) in &objs[oi].customs {
            match customs.iter_mut().find(|(m, _)| m == n) {
                Some((_, buf)) => buf.extend_from_slice(d),
                None => customs.push((n, d.to_vec())),
            }
        }
    }
    for (name, data) in &customs {
        module.section(&we::CustomSection {
            name: (*name).into(),
            data: data.as_slice().into(),
        });
    }
    let mut names = we::NameSection::new();
    names.functions(&fnames);
    module.section(&names);
    let mut features: Vec<&str> = Vec::new();
    for &oi in &included {
        for f in &objs[oi].features {
            if !features.contains(&f.as_str()) {
                features.push(f);
            }
        }
    }
    if !features.is_empty() {
        let mut tf = Vec::new();
        features.len().encode(&mut tf);
        for f in features {
            tf.push(b'+');
            f.encode(&mut tf);
        }
        module.section(&we::CustomSection {
            name: "target_features".into(),
            data: tf.into(),
        });
    }
    let mut out_bytes = module.finish();
    // Post-link: identical-code folding first, while the module is still
    // plain (`addroff`/`brhint` work on its final bytes).
    // `PLIRON_WASM_ICF` (default on, `=0` off).
    if std::env::var_os("PLIRON_WASM_ICF").is_none_or(|v| v != "0") {
        let t0 = std::time::Instant::now();
        if let Some((b, st)) = icf::fold(&out_bytes)? {
            if std::env::var_os("PLIRON_WASM_LD_VERBOSE").is_some() {
                eprintln!(
                    "pliron-wasm-ld: icf: {} of {} functions folded into {} kept ({} rounds), {} -> {} bytes, {:?}",
                    st.removed,
                    st.defined,
                    st.classes_folded,
                    st.rounds,
                    st.bytes_before,
                    st.bytes_after,
                    t0.elapsed()
                );
            }
            out_bytes = b;
        }
    }
    // Post-link: GOT reads are i32.const now. Folding one into a memarg
    // is opt-in (`PLIRON_WASM_ADDROFF=1`); the chars_mixed probes got
    // slower with it on. Branch hints stay opt-in via PLIRON_WASM_BRHINT.
    addroff::apply(&mut out_bytes);
    brhint::apply(&mut out_bytes);
    std::fs::write(&out, out_bytes).map_err(|e| format!("{out}: {e}"))?;
    if std::env::var_os("PLIRON_WASM_LD_VERBOSE").is_some() {
        eprintln!(
            "pliron-wasm-ld: {} objects ({} from archives), {} functions, {} host imports, {} bytes data",
            included.len(),
            included.iter().filter(|&&i| blobs[i].2).count(),
            next,
            host.len(),
            data_end - 1024 - stack()
        );
        eprintln!("pliron-wasm-ld args: {args:?}");
        let total_f: usize = included.iter().map(|&oi| objs[oi].bodies.len()).sum();
        let total_d: usize = included.iter().map(|&oi| objs[oi].data.len()).sum();
        let body_bytes: usize = included
            .iter()
            .flat_map(|&oi| objs[oi].bodies.iter())
            .map(|b| b.range().len())
            .sum();
        let live_bytes: usize = included
            .iter()
            .flat_map(|&oi| objs[oi].bodies.iter().enumerate().map(move |(i, b)| (oi, i, b)))
            .filter(|&(oi, i, _)| live_f.contains(&(oi, i as u32)))
            .map(|(_, _, b)| b.range().len())
            .sum();
        eprintln!(
            "pliron-wasm-ld: {total_f} input functions ({body_bytes} B bodies) -> {} live ({live_bytes} B); {total_d} data objects -> {} live",
            live_f.len(),
            live_d.len()
        );
        if std::env::var_os("PLIRON_WASM_LD_DUMP").is_some() {
            let mut ds: Vec<_> = live_d
                .iter()
                .map(|&(oi, di)| (objs[oi].data[di].bytes.len(), &objs[oi].data[di].name))
                .collect();
            ds.sort();
            for (sz, n) in ds.iter().rev().take(60) {
                eprintln!("  data {sz:6} {n}");
            }
            let mut by_bytes: HashMap<&[u8], usize> = HashMap::default();
            for &(oi, di) in &live_d {
                let d = &objs[oi].data[di];
                if d.relocs.is_empty() {
                    *by_bytes.entry(&d.bytes).or_default() += 1;
                }
            }
            let dup: usize = by_bytes
                .iter()
                .map(|(b, n)| b.len() * (n - 1))
                .sum();
            eprintln!("  reloc-free dup data bytes: {dup}");
        }
    }
    Ok(())
}
