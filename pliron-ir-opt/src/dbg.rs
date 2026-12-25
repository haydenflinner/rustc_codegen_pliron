//! Source locations for DWARF (`-g`): the per-CGU tables behind
//! `Location::Dbg(id)` on pliron ops.
//!
//! The Builder interns one [`Loc`] per distinct (file, line, column,
//! scope, inlined-at) that rustc hands it and stamps each op it emits
//! with the id. Lowering copies the id into the CLIF srcloc, so after
//! compilation every machine-code range maps back to a `Loc`, which
//! `pliron-clif-lower`'s DWARF writer turns into line rows and inlined
//! subroutine trees. Id 0 means "no location" in every table.

use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::location::Located;
use pliron::operation::Operation;
use pliron::r#type::Typed;
use pliron::value::Value;
use pliron_llvm::ops::{GetElementPtrOp, StoreOp};
use rustc_hash::FxHashMap;

use crate::state::State;

/// A source position in a scope. `inlined_at` is the call site (a [`Loc`]
/// id in the caller's scope) when `scope` was inlined, else 0.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Loc {
    pub file: u32,
    pub line: u32,
    pub col: u32,
    /// The function this position belongs to: a [`DbgInfo::subs`] index.
    pub scope: u32,
    pub inlined_at: u32,
    /// The lexical block within `scope`: a [`DbgInfo::blocks`] index, 0 for
    /// the function body itself.
    pub block: u32,
}

/// A lexical block (`DW_TAG_lexical_block`): a `{ ... }` scope whose
/// variables a debugger shows only while the pc is in its code.
#[derive(Clone, Copy, Debug, Default, Hash)]
pub struct Block {
    /// The enclosing block; 0 = the function body.
    pub parent: u32,
}

/// A function as debug info names it (`DW_TAG_subprogram`).
#[derive(Clone, Debug, Default, Hash)]
pub struct Sub {
    /// Name with generic args, e.g. `push<u8>` (LLVM's: the path is `ns`).
    pub name: String,
    /// Enclosing namespaces, outermost first (`alloc`, `vec`, `{impl#1}`).
    pub ns: Vec<String>,
    /// The mangled symbol, for debuggers that key frames on it.
    pub linkage: String,
    pub file: u32,
    pub line: u32,
}

/// A type as DWARF describes it, built on the rustc side from the layout.
/// Type ids index [`DbgInfo::types`]; 0 means `void`.
#[derive(Clone, Debug, Hash)]
pub enum Type {
    /// `DW_TAG_base_type`; `enc` is a `DW_ATE_*` value.
    Base { name: String, size: u32, enc: u8 },
    Ptr { name: String, pointee: u32 },
    /// `DW_TAG_typedef` (`usize` = `u64`, as LLVM describes it).
    Typedef { name: String, base: u32 },
    /// Structs, tuples, closures, unions (all fields at offset 0), and
    /// the fat-pointer pairs.
    Struct { name: String, size: u32, align: u32, fields: Vec<Field>, union: bool },
    Array { name: String, elem: u32, len: u64, size: u32 },
    /// Fieldless enum: `(name, value)` per variant, over a `size`-byte tag.
    CEnum { name: String, size: u32, signed: bool, variants: Vec<(String, i128)> },
    /// Anything not described yet: just a name and a size.
    Opaque { name: String, size: u32 },
    /// Enum with data (LLVM's non-MSVC shape: a struct holding a
    /// `DW_TAG_variant_part`). `tag`: the discriminant's (offset, size).
    /// Each variant: its discriminant value (`None` for a niche layout's
    /// untagged variant — the default) and its fields, at offsets from the
    /// enum's start, as a struct named after the variant.
    Enum { name: String, size: u32, align: u32, tag: (u32, u32), variants: Vec<Variant> },
}

#[derive(Clone, Debug, Hash)]
pub struct Variant {
    pub name: String,
    pub discr: Option<u64>,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug, Hash)]
pub struct Field {
    pub name: String,
    pub ty: u32,
    pub offset: u32,
}

/// A source variable (`DW_TAG_variable` / `DW_TAG_formal_parameter`).
#[derive(Clone, Debug, Hash)]
pub struct Var {
    pub name: String,
    pub ty: u32,
    pub scope: u32,
    /// Its lexical block ([`Loc::block`]).
    pub block: u32,
    /// 1-based argument index; 0 for a local.
    pub arg: u32,
    pub file: u32,
    pub line: u32,
}

/// A `static` (`DW_TAG_variable` at CU level, located by its symbol).
#[derive(Clone, Debug, Hash)]
pub struct Global {
    /// Name, e.g. `COUNTER`, in namespaces `ns` (`my_crate`).
    pub name: String,
    pub ns: Vec<String>,
    /// The data symbol it lives at.
    pub sym: String,
    pub ty: u32,
    pub file: u32,
    pub line: u32,
}

/// "Variable `var` lives `offset` bytes into an alloca" (rustc's
/// `dbg_var_addr`), as seen at `loc`. `derefs`: then follow a pointer,
/// adding each offset (by-reference captures and arguments).
#[derive(Clone, Debug, Hash)]
pub struct Decl {
    pub var: u32,
    pub loc: u32,
    pub offset: u32,
    pub derefs: Vec<u32>,
    /// The alloca's size when declared: an erased alloca's `Value` can be
    /// reused, so lowering only trusts a decl whose alloca still matches.
    pub size: u64,
}

/// Bytes `[offset, offset + size)` of variable `var`, in the instance
/// whose declaration location is `loc` (so an inlined copy is a different
/// piece). A value carrying the piece's id in `Context::dbg_notes` holds
/// those bytes from its definition on; lowering turns each id into a
/// Cranelift value label, and the DWARF writer the label's machine-code
/// ranges into the variable's location list. One id per piece, not per
/// assignment: Cranelift ends a label's range where the next value with
/// the same label is defined, which is what a reassignment means.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Piece {
    pub var: u32,
    pub loc: u32,
    pub offset: u32,
    pub size: u32,
}

#[derive(Default)]
pub struct Pieces {
    pub list: Vec<Piece>,
    ids: FxHashMap<Piece, u32>,
    /// Pieces lowering gave a value label: some value holding them is
    /// computed at run time (as opposed to only constants).
    pub labelled: rustc_hash::FxHashSet<u32>,
}

impl Pieces {
    pub fn id(&mut self, p: Piece) -> u32 {
        *self.ids.entry(p).or_insert_with(|| {
            self.list.push(p);
            self.list.len() as u32 - 1
        })
    }
}

#[derive(Default)]
pub struct DbgInfo {
    /// `DW_AT_name` / `DW_AT_comp_dir` / `DW_AT_producer` of the CU.
    pub cu_name: String,
    pub comp_dir: String,
    pub producer: String,
    /// Source paths as debug info spells them (after path remapping).
    pub files: Vec<String>,
    file_ids: FxHashMap<String, u32>,
    pub subs: Vec<Sub>,
    pub blocks: Vec<Block>,
    /// The Builder's `DIScope`s: (subprogram, block) pairs.
    pub scopes: Vec<(u32, u32)>,
    scope_ids: FxHashMap<(u32, u32), u32>,
    pub locs: Vec<Loc>,
    loc_ids: FxHashMap<Loc, u32>,
    /// Defined function symbol → its own subprogram.
    pub fn_sub: FxHashMap<String, u32>,
    pub types: Vec<Type>,
    /// A generic struct/enum type's type parameters (name, type id) —
    /// `DW_TAG_template_type_parameter`s, which rust-lldb's formatters
    /// read element types from (`HashMap<K, V>`, `Vec<(A, B)>`).
    pub tparams: FxHashMap<u32, Vec<(String, u32)>>,
    pub vars: Vec<Var>,
    pub globals: Vec<Global>,
    pub decls: Vec<Decl>,
    /// Alloca result → its decl group: the [`DbgInfo::groups`] index
    /// lowering tags the alloca's stack slot with.
    pub alloca_decls: FxHashMap<Value, u32>,
    /// The decls naming one alloca.
    pub groups: Vec<Vec<u32>>,
    /// `-O0` with full debuginfo: keep variable slots in memory (slotprom
    /// skips them) so every local has a location, as LLVM's allocas do.
    pub keep_slots: bool,
    /// Optimizing: subprograms get `DW_AT_APPLE_optimized` (lldb's `[opt]`).
    pub optimized: bool,
    /// Variable pieces held in SSA values (see [`Piece`]). Behind a lock
    /// because lowering (which only borrows `State`) interns the pieces of
    /// stores into promoted allocas.
    pub pieces: std::sync::Mutex<Pieces>,
    /// Track variables through SSA values (pieces); `PLIRON_DBGVALS=0`
    /// turns it off (the dropped spills' variables then read as
    /// unavailable).
    pub values: bool,
}

impl DbgInfo {
    pub fn new(cu_name: String, comp_dir: String, producer: String) -> Self {
        DbgInfo {
            cu_name,
            comp_dir,
            producer,
            files: vec![String::new()],
            subs: vec![Sub::default()],
            blocks: vec![Block::default()],
            scopes: vec![(0, 0)],
            locs: vec![Loc::default()],
            types: vec![Type::Opaque { name: "void".into(), size: 0 }],
            ..Default::default()
        }
    }

    pub fn file(&mut self, path: &str) -> u32 {
        if let Some(&i) = self.file_ids.get(path) {
            return i;
        }
        let i = self.files.len() as u32;
        self.files.push(path.to_string());
        self.file_ids.insert(path.to_string(), i);
        i
    }

    pub fn sub(&mut self, s: Sub) -> u32 {
        self.subs.push(s);
        self.subs.len() as u32 - 1
    }

    /// The scope id of block `block` of subprogram `sub`.
    pub fn scope(&mut self, sub: u32, block: u32) -> u32 {
        *self.scope_ids.entry((sub, block)).or_insert_with(|| {
            self.scopes.push((sub, block));
            self.scopes.len() as u32 - 1
        })
    }

    /// A new lexical block inside scope `parent`; returns its scope id.
    pub fn new_block(&mut self, parent: u32) -> u32 {
        let (sub, pb) = self.scopes[parent as usize];
        self.blocks.push(Block { parent: pb });
        let b = self.blocks.len() as u32 - 1;
        self.scope(sub, b)
    }

    pub fn loc(&mut self, l: Loc) -> u32 {
        if let Some(&i) = self.loc_ids.get(&l) {
            return i;
        }
        let i = self.locs.len() as u32;
        self.locs.push(l);
        self.loc_ids.insert(l, i);
        i
    }

    /// Every field that reaches the object, for the CGU tier's key
    /// (`src/cgucache.rs`). The destructure is exhaustive on purpose: a
    /// new field must be classified here before the backend builds.
    /// `alloca_decls` is keyed by `Value`, which only the module encoder
    /// can number (`lto_ir::encode_module_key` writes it next to each
    /// alloca); the intern maps are derived from the vectors they index.
    pub fn key_hash<H: std::hash::Hasher>(&self, h: &mut H) {
        use std::hash::Hash;
        let DbgInfo {
            cu_name,
            comp_dir,
            producer,
            files,
            file_ids: _,
            subs,
            blocks,
            scopes,
            scope_ids: _,
            locs,
            loc_ids: _,
            fn_sub,
            types,
            tparams,
            vars,
            globals,
            decls,
            alloca_decls: _,
            groups,
            keep_slots,
            optimized,
            pieces,
            values,
        } = self;
        (cu_name, comp_dir, producer, files).hash(h);
        (subs, blocks, scopes, locs).hash(h);
        let mut fs: Vec<(&String, &u32)> = fn_sub.iter().collect();
        fs.sort_unstable();
        fs.hash(h);
        types.hash(h);
        let mut tp: Vec<(&u32, &Vec<(String, u32)>)> = tparams.iter().collect();
        tp.sort_unstable();
        tp.hash(h);
        (vars, globals, decls, groups, keep_slots, optimized, values).hash(h);
        let p = pieces.lock().unwrap();
        let Pieces { list, ids: _, labelled } = &*p;
        list.hash(h);
        let mut l: Vec<&u32> = labelled.iter().collect();
        l.sort_unstable();
        l.hash(h);
    }

    /// The byte size of type `t`.
    pub fn type_size(&self, t: u32) -> u32 {
        match &self.types[t as usize] {
            Type::Base { size, .. }
            | Type::Struct { size, .. }
            | Type::Array { size, .. }
            | Type::CEnum { size, .. }
            | Type::Enum { size, .. }
            | Type::Opaque { size, .. } => *size,
            Type::Ptr { .. } => 8,
            Type::Typedef { base, .. } => self.type_size(*base),
        }
    }

    /// The pieces of the variables `group` (an alloca's decls) puts at
    /// `[at, at + size)` of the alloca: one per decl the range falls in.
    pub fn group_pieces(&self, group: u32, at: u64, size: u64, out: &mut Vec<Piece>) {
        for &di in &self.groups[group as usize] {
            let d = &self.decls[di as usize];
            if !d.derefs.is_empty() || at < d.offset as u64 {
                continue;
            }
            let off = at - d.offset as u64;
            let vsize = self.type_size(self.vars[d.var as usize].ty) as u64;
            if off + size <= vsize && size > 0 {
                out.push(Piece { var: d.var, loc: d.loc, offset: off as u32, size: size as u32 });
            }
        }
    }

    /// Record `decl` as naming `alloca`.
    pub fn declare(&mut self, alloca: Value, decl: Decl) {
        self.decls.push(decl);
        let id = self.decls.len() as u32 - 1;
        let g = *self.alloca_decls.entry(alloca).or_insert_with(|| {
            self.groups.push(Vec::new());
            self.groups.len() as u32 - 1
        });
        self.groups[g as usize].push(id);
    }

    /// `l` as seen after inlining its function at call site `site`: the
    /// end of its inlined-at chain (the frame that was the callee's root)
    /// now continues at `site`. `memo` caches per call site.
    pub fn inline_at(&mut self, l: u32, site: u32, memo: &mut FxHashMap<u32, u32>) -> u32 {
        if l == 0 || site == 0 {
            return l;
        }
        if let Some(&r) = memo.get(&l) {
            return r;
        }
        let mut loc = self.locs[l as usize];
        loc.inlined_at = if loc.inlined_at == 0 {
            site
        } else {
            self.inline_at(loc.inlined_at, site, memo)
        };
        let r = self.loc(loc);
        memo.insert(l, r);
        r
    }
}

/// `PLIRON_DBGCOMPACT=1`, after the IR passes: keep only the locations
/// something still names, in their old order, and drop the intern map.
/// Inlining makes a location per (callee location, call site) through
/// [`DbgInfo::inline_at`], and most of them belong to copies that later
/// passes deleted, or to bodies that were inlined again (each level makes
/// a new chain). The roots are the ops' and blocks' `Location::Dbg`, the
/// decls and the variable pieces; a kept location keeps its `inlined_at`
/// chain. Ids are renumbered in increasing order, so every comparison
/// lowering and the DWARF writer make between ids (equality, and the
/// order of `srcloc`s) comes out the same and the object does not change.
/// Nothing interns a location after this; a later [`DbgInfo::loc`] would
/// still be correct, only without sharing an older equal entry. Returns
/// (before, after).
pub fn compact(ctx: &Context, st: &mut State, module: Ptr<Operation>) -> (usize, usize) {
    let Some(d) = st.dbg.as_mut() else {
        return (0, 0);
    };
    let n = d.locs.len();
    let mut live = vec![false; n];
    live[0] = true;
    let mut stack: Vec<u32> = Vec::new();
    let mut mark = |l: u32, live: &mut [bool], stack: &mut Vec<u32>| {
        if let Some(x) = live.get_mut(l as usize)
            && !*x
        {
            *x = true;
            stack.push(l);
        }
    };
    // Every op and block under the module, nested regions included.
    let mut ops: Vec<Ptr<Operation>> = vec![module];
    let mut all_ops: Vec<Ptr<Operation>> = Vec::new();
    let mut all_blocks: Vec<Ptr<BasicBlock>> = Vec::new();
    while let Some(op) = ops.pop() {
        all_ops.push(op);
        for r in op.deref(ctx).regions(ctx) {
            for b in r.deref(ctx).iter(ctx) {
                all_blocks.push(b);
                ops.extend(b.deref(ctx).iter(ctx));
            }
        }
    }
    for &op in &all_ops {
        mark(op.deref(ctx).dbg_loc(), &mut live, &mut stack);
    }
    for &b in &all_blocks {
        mark(block_dbg(ctx, b), &mut live, &mut stack);
    }
    for dc in &d.decls {
        mark(dc.loc, &mut live, &mut stack);
    }
    let tab = d.pieces.get_mut().unwrap();
    for pc in &tab.list {
        mark(pc.loc, &mut live, &mut stack);
    }
    while let Some(l) = stack.pop() {
        mark(d.locs[l as usize].inlined_at, &mut live, &mut stack);
    }
    // Old id -> new id; an id past the table (none expected) becomes 0,
    // which lowering treats as "no location" as it treated a dangling one.
    let mut map = vec![0u32; n];
    let mut locs = Vec::with_capacity(live.iter().filter(|&&x| x).count());
    for (i, &x) in live.iter().enumerate() {
        if x {
            map[i] = locs.len() as u32;
            locs.push(d.locs[i]);
        }
    }
    let re = |l: u32| map.get(l as usize).copied().unwrap_or(0);
    for l in &mut locs {
        l.inlined_at = re(l.inlined_at);
    }
    let after = locs.len();
    d.locs = locs;
    d.loc_ids = FxHashMap::default();
    for &op in &all_ops {
        let l = op.deref(ctx).dbg_loc();
        if l != 0 && re(l) != l {
            op.deref_mut(ctx).set_loc(pliron::location::Location::Dbg(re(l)));
        }
    }
    for &b in &all_blocks {
        let l = block_dbg(ctx, b);
        if l != 0 && re(l) != l {
            b.deref_mut(ctx).set_loc(pliron::location::Location::Dbg(re(l)));
        }
    }
    for dc in &mut d.decls {
        dc.loc = re(dc.loc);
    }
    // Piece ids stay (values carry them in `dbg_notes`); their keys change.
    let tab = d.pieces.get_mut().unwrap();
    tab.ids.clear();
    for (i, pc) in tab.list.iter_mut().enumerate() {
        pc.loc = re(pc.loc);
        tab.ids.insert(*pc, i as u32);
    }
    (n, after)
}

fn block_dbg(ctx: &Context, b: Ptr<BasicBlock>) -> u32 {
    match b.deref(ctx).loc() {
        pliron::location::Location::Dbg(l) => l,
        _ => 0,
    }
}

/// Before optimizing: erase each declared alloca nothing reads — only
/// stores into it, directly or through a GEP. At full debuginfo rustc
/// spills SSA locals into fresh allocas just to give them a location
/// (`spill_operand_to_stack`); left in, they skew inlining costs, slot
/// counts and load forwarding, so `-g` would change the code (it must
/// not; test.sh `debuginfo`). Instead each stored value carries its
/// variable pieces as `Context::dbg_notes` — not uses, so no pass sees
/// them — and the variables get location lists from wherever the values
/// end up. (A declared argument slot that is never read goes too — no
/// build reads it either.)
// r[impl iropt.dbg]
pub fn drop_spills(ctx: &mut Context, st: &mut State) {
    // Out of `st` for the walk: `gep_offset` reads the rest of it.
    let Some(mut d) = st.dbg.take() else {
        return;
    };
    ctx.dbg_notes.get_mut().clear();
    let mut pieces = Vec::new();
    let is_store_into = |ctx: &Context, u: &pliron::value::Use<Value>| {
        Operation::get_op::<StoreOp>(u.user_op(), ctx).is_some() && u.find_index(ctx) == 1
    };
    let allocas: Vec<Value> = d.alloca_decls.keys().copied().collect();
    let mut dropped = Vec::new();
    for a in allocas {
        let Some(def) = a.defining_op() else {
            continue;
        };
        let mut stores = Vec::new();
        let mut geps = Vec::new();
        let ok = a.uses(ctx).iter().all(|u| {
            let op = u.user_op();
            if is_store_into(ctx, u) {
                stores.push(op);
                true
            } else if Operation::get_op::<GetElementPtrOp>(op, ctx).is_some() && u.find_index(ctx) == 0 {
                let r = op.deref(ctx).get_result(ctx, 0);
                let us = r.uses(ctx);
                let ok = us.iter().all(|u| is_store_into(ctx, u));
                stores.extend(us.iter().map(|u| u.user_op()));
                geps.push(op);
                ok
            } else {
                false
            }
        });
        if !ok || stores.is_empty() {
            continue;
        }
        // The stored values now carry the variables (as LLVM turns a
        // promoted `dbg.declare` into `dbg.value`s of the stores).
        let g = d.alloca_decls[&a];
        for &op in stores.iter().filter(|_| d.values) {
            let o = op.deref(ctx);
            let p = o.get_operand(ctx, 1);
            let at = if p == a {
                Some(0)
            } else {
                p.defining_op().and_then(|g| crate::sroa::gep_offset(ctx, st, g))
            };
            let Some(at) = at.filter(|&x| x >= 0) else {
                continue;
            };
            let v = o.get_operand(ctx, 0);
            let size = crate::types::size_align(ctx, v.get_type(ctx)).0;
            pieces.clear();
            d.group_pieces(g, at as u64, size, &mut pieces);
            if pieces.is_empty() {
                continue;
            }
            let tab = d.pieces.get_mut().unwrap();
            let mut notes = ctx.dbg_notes.borrow_mut();
            let e = notes.entry(v).or_default();
            for &pc in &pieces {
                e.push(tab.id(pc));
                if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::dbg", tracing::Level::DEBUG) {
                    tracing::debug!(target: "pliron::dbg", "spill: {} [{}+{}] = v{}", d.vars[pc.var as usize].name, pc.offset, pc.size, v.uid());
                }
            }
        }
        // Each store and GEP uses the pointer once, so there are no repeats.
        for op in stores.into_iter().chain(geps) {
            Operation::erase(op, ctx);
        }
        Operation::erase(def, ctx);
        dropped.push(a);
    }
    for a in dropped {
        d.alloca_decls.remove(&a);
        st.allocas.remove(a);
    }
    st.dbg = Some(d);
}
