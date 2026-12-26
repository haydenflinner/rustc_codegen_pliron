//! Per-CGU lowering state shared by the IR passes and the Cranelift
//! lowering: side tables keyed by pliron `Value`/`Operation`, plus the
//! rustc-independent helpers that read them.

use cranelift_codegen::isa::CallConv;
use cranelift_module::Linkage;
use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron::identifier::Identifier;
use pliron::operation::Operation;
use pliron::printable::Printable;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::AtomicRmwKindAttr;
use pliron_llvm::ops::FuncOp;
pub use pliron::cols::{ColMap, ColSet};

/// PLIRON: string-keyed companion to [ColMap] — intern `String` names to
/// dense u32 once (`ids`), values in a parallel Vec. `iter`/`keys`
/// follow intern (insertion) order, matching `IndexMap` semantics that
/// `funcs`/`globals` emission order relies on.
#[derive(Clone, Debug)]
pub struct SymMap<V> {
    ids: FxHashMap<String, u32>,
    names: Vec<String>,
    vals: Vec<Option<V>>,
}

impl<V> Default for SymMap<V> {
    fn default() -> Self {
        Self {
            ids: FxHashMap::default(),
            names: Vec::new(),
            vals: Vec::new(),
        }
    }
}

impl<V> SymMap<V> {
    #[inline]
    pub fn get(&self, k: &str) -> Option<&V> {
        self.ids.get(k).and_then(|&i| self.vals[i as usize].as_ref())
    }
    #[inline]
    pub fn get_mut(&mut self, k: &str) -> Option<&mut V> {
        match self.ids.get(k) {
            Some(&i) => self.vals[i as usize].as_mut(),
            None => None,
        }
    }
    /// IndexMap::get_key_value — the canonical stored key.
    pub fn get_key_value(&self, k: &str) -> Option<(&String, &V)> {
        self.ids
            .get(k)
            .and_then(|&i| self.vals[i as usize].as_ref().map(|v| (&self.names[i as usize], v)))
    }
    pub fn insert(&mut self, k: String, v: V) -> Option<V> {
        match self.ids.get(k.as_str()) {
            Some(&i) => self.vals[i as usize].replace(v),
            None => {
                let i = self.vals.len() as u32;
                self.ids.insert(k.clone(), i);
                self.names.push(k);
                self.vals.push(Some(v));
                None
            }
        }
    }
    #[inline]
    pub fn contains_key(&self, k: &str) -> bool {
        self.get(k).is_some()
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.vals.iter().flatten().count()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Insertion-ordered (`IndexMap` parity).
    pub fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| self.vals[i].as_ref().map(|v| (n, v)))
    }
    /// [`iter`] yielding `&mut V`.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&String, &mut V)> {
        self.names
            .iter()
            .zip(self.vals.iter_mut())
            .filter_map(|(n, v)| v.as_mut().map(|v| (n, v)))
    }
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(k, _)| k)
    }
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }
}

impl<V> core::ops::Index<&str> for SymMap<V> {
    type Output = V;
    #[inline]
    fn index(&self, k: &str) -> &V {
        self.get(k).expect("SymMap index of absent key")
    }
}
impl<V> core::ops::Index<&String> for SymMap<V> {
    type Output = V;
    #[inline]
    fn index(&self, k: &String) -> &V {
        &self[k.as_str()]
    }
}
impl<V> core::ops::Index<String> for SymMap<V> {
    type Output = V;
    #[inline]
    fn index(&self, k: String) -> &V {
        &self[k.as_str()]
    }
}

impl<'a, V> IntoIterator for &'a SymMap<V> {
    type Item = (&'a String, &'a V);
    type IntoIter = Box<dyn Iterator<Item = Self::Item> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

impl<V> FromIterator<(String, V)> for SymMap<V> {
    fn from_iter<I: IntoIterator<Item = (String, V)>>(it: I) -> Self {
        let mut m = Self::default();
        m.extend(it);
        m
    }
}

impl FromIterator<String> for SymSet {
    fn from_iter<I: IntoIterator<Item = String>>(it: I) -> Self {
        let mut s = Self::default();
        s.extend(it);
        s
    }
}

impl<V> Extend<(String, V)> for SymMap<V> {
    fn extend<I: IntoIterator<Item = (String, V)>>(&mut self, it: I) {
        for (k, v) in it {
            self.insert(k, v);
        }
    }
}

/// PLIRON: interned-string set — [SymMap] with `()` values.
#[derive(Clone, Debug, Default)]
pub struct SymSet(SymMap<()>);

impl SymSet {
    #[inline]
    pub fn contains(&self, k: &str) -> bool {
        self.0.contains_key(k)
    }
    pub fn insert(&mut self, k: String) -> bool {
        self.0.insert(k, ()).is_none()
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }
}

impl Extend<String> for SymSet {
    fn extend<I: IntoIterator<Item = String>>(&mut self, it: I) {
        for k in it {
            self.insert(k);
        }
    }
}
use rustc_hash::{FxHashMap, FxHashSet};

/// `State::invokes`: call op -> (landing block, is catch_unwind catch-all).
/// Reads go through `Deref` to the map. `insert` tags the key in its
/// `Context` (`Operation::tag`), so `may_be_in` can answer "can block `b`
/// hold an invoke" from the block's tag count instead of a probe per op.
/// Nothing else tags ops; a removed key stays tagged, so `may_be_in`
/// errs only toward a scan.
#[derive(Clone, Debug, Default)]
pub struct Invokes(ColMap<Ptr<Operation>, (Ptr<BasicBlock>, bool)>);

impl Invokes {
    /// Wrap an empty map (its dense or compact layout is kept).
    pub fn with_map(m: ColMap<Ptr<Operation>, (Ptr<BasicBlock>, bool)>) -> Self {
        assert!(m.is_empty(), "Invokes::with_map: keys would be untagged");
        Invokes(m)
    }
    pub fn insert(
        &mut self,
        ctx: &Context,
        k: Ptr<Operation>,
        v: (Ptr<BasicBlock>, bool),
    ) -> Option<(Ptr<BasicBlock>, bool)> {
        Operation::tag(k, ctx);
        self.0.insert(k, v)
    }
    pub fn remove(&mut self, k: Ptr<Operation>) -> Option<(Ptr<BasicBlock>, bool)> {
        self.0.remove(k)
    }
    pub fn retain(&mut self, f: impl FnMut(&Ptr<Operation>) -> bool) {
        self.0.retain(f)
    }
    /// Whether an op of `b` may be a key: `false` means none is.
    #[inline]
    pub fn may_be_in(&self, ctx: &Context, b: Ptr<BasicBlock>) -> bool {
        !self.0.is_empty() && BasicBlock::may_hold_tagged(b, ctx)
    }
}

impl core::ops::Deref for Invokes {
    type Target = ColMap<Ptr<Operation>, (Ptr<BasicBlock>, bool)>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
use smallvec::SmallVec;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConstVal {
    /// Raw little-endian bits of a scalar of the value's type.
    Bits(u128),
    Zero,
    Undef,
    Bytes(Vec<u8>),
    /// Struct / array / vector of other constants.
    Agg(Vec<Value>),
    /// Address of a symbol plus a byte offset.
    Sym {
        sym: String,
        off: i64,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArgExt {
    #[default]
    None,
    Zext,
    Sext,
    /// Hidden struct-return pointer (`sret`).
    SRet,
    /// Aggregate passed by value on the stack (`byval`), with its size in bytes.
    ByVal(u32),
}

#[derive(Clone, Debug, Default)]
pub struct Exts {
    pub params: Vec<ArgExt>,
    pub ret: ArgExt,
    /// Bytes of the value an `sret` parameter returns (0: unknown). Only
    /// the corpus recorder reads it: the differential checker's stub
    /// writes this much through the return pointer and no more.
    pub sret_size: u64,
}

pub struct FuncInfo {
    pub op: Ptr<Operation>,
    pub ty: TypeHandle,
    pub linkage: Linkage,
    pub exts: Exts,
    pub no_inline: bool,
    pub always_inline: bool,
    /// Plain `#[inline]` (LLVM `inlinehint`): bigger inlining budget.
    pub inline_hint: bool,
    /// `#[cold]`: blocks calling it are laid out out of line.
    pub cold: bool,
    /// Declared or inferred unable to unwind (see nounwind.rs).
    pub nounwind: bool,
    /// Defined with an ODR linkage (`weak_odr`/`linkonce_odr`): every
    /// emitted copy is semantically identical, so contract facts inferred
    /// on this body hold for whichever copy a call binds (unlike
    /// `weak_any`/`linkonce_any`, which the linker may replace with an
    /// arbitrary definition). Marks `Preemptible` bodies that are still
    /// safe for `bodied` inference and `share_facts`.
    pub odr: bool,
    /// Backend type of the value returned through the sret pointer.
    pub sret_ty: Option<TypeHandle>,
    /// Params pointing at memory rustc marks `noalias readonly` (frozen `&T`):
    /// (param index, dereferenceable bytes), valid when the function has
    /// `nparams` params.
    pub frozen: Vec<(usize, u64)>,
    /// Params rustc marks `noalias`, by the same backend index as `frozen`:
    /// (param index, pointee size when rustc knows it, not `readonly`).
    pub noalias: Vec<(usize, u64, bool)>,
    /// Params rustc marks `nonnull`, by the same backend index as `frozen`.
    pub nonnull: Vec<usize>,
    /// Return leaves rustc marks `nonnull` (bit k = leaf k: a `&T`/`Box`
    /// return, or the data pointer of a `&[T]`/`&str` pair).
    pub ret_nonnull: u64,
    pub nparams: usize,
    /// The Rust ABI is `extern "tail"` (`FnAbi::conv == RustTail`): the
    /// signature must use `CallConv::Tail` even when the function is not
    /// local/internal (exported, imported, or address-taken), so callers
    /// and `return_call` agree with its real ABI.
    pub tail_cc: bool,
    /// Per-function extra `#[target_feature]` bits beyond the crate baseline
    /// (see [`tf`]). Used both to prevent unsound cross-feature inlining and
    /// to derive a per-function Cranelift `TargetIsa` with those ISA flags.
    pub target_features: u64,
}

/// Bitmask encoding for per-function `#[target_feature]` sets beyond the
/// crate-level target features.
pub mod tf {
    // x86-64 Cranelift ISA flags.
    pub const SSE3: u64 = 1 << 0;
    pub const SSSE3: u64 = 1 << 1;
    pub const SSE41: u64 = 1 << 2;
    pub const SSE42: u64 = 1 << 3;
    pub const POPCNT: u64 = 1 << 4;
    pub const BMI1: u64 = 1 << 5;
    pub const BMI2: u64 = 1 << 6;
    pub const LZCNT: u64 = 1 << 7;
    pub const CMPXCHG16B: u64 = 1 << 8;
    pub const AVX: u64 = 1 << 9;
    pub const AVX2: u64 = 1 << 10;
    pub const FMA: u64 = 1 << 11;
    pub const AVX512F: u64 = 1 << 12;
    pub const AVX512BW: u64 = 1 << 13;
    pub const AVX512VL: u64 = 1 << 14;
    pub const AVX512DQ: u64 = 1 << 15;
    pub const AVX512BITALG: u64 = 1 << 16;
    pub const AVX512VBMI: u64 = 1 << 17;
    pub const AVX512VNNI: u64 = 1 << 18;
    pub const AVXVNNI: u64 = 1 << 19;

    // AArch64 Cranelift ISA flags.
    pub const LSE: u64 = 1 << 20;
    pub const DOTPROD: u64 = 1 << 21;
    pub const I8MM: u64 = 1 << 22;
    pub const FP16: u64 = 1 << 23;
    pub const BTI: u64 = 1 << 24;

    // Other x86 features tracked for exact inlining compatibility
    // (e.g. inline asm / crypto intrinsics). SHA also has a Cranelift ISA
    // flag in the vendored x64 backend.
    pub const AES: u64 = 1 << 25;
    pub const PCLMULQDQ: u64 = 1 << 26;
    pub const SHA: u64 = 1 << 27;
    pub const F16C: u64 = 1 << 28;
    pub const MOVBE: u64 = 1 << 29;
    pub const ADX: u64 = 1 << 30;
    // Wasm32 SIMD.
    pub const SIMD128: u64 = 1 << 31;
    // AArch64 features with no Cranelift ISA flag, tracked so that stdarch's
    // `#[target_feature(enable = "sha2")]` wrappers (`vsha256hq_u32`, ...)
    // can inline into callers that have the feature (`PLIRON_A64_CRYPTO`;
    // without it they count as `OTHER` and stay calls).
    pub const A64_SHA2: u64 = 1 << 32;
    pub const A64_SHA3: u64 = 1 << 33;
    pub const A64_CRC: u64 = 1 << 34;
    pub const A64_SM4: u64 = 1 << 35;
    pub const A64_RDM: u64 = 1 << 36;
    /// Catch-all for any other `#[target_feature]` name: prevents unsound
    /// inlining into callers that might lack that feature.
    pub const OTHER: u64 = 1 << 63;

    /// Feature bit + transitive implied features for a Rust target-feature name.
    pub fn mask_for_name(name: &str) -> u64 {
        match name {
            // Always baseline on x86-64 / aarch64.
            "sse" | "sse2" | "fxsr" | "neon" => 0,
            // x86-64 SIMD hierarchy (each implies its predecessors).
            "sse3" => SSE3,
            "ssse3" => SSSE3 | SSE3,
            "sse4.1" => SSE41 | SSSE3 | SSE3,
            "sse4.2" => SSE42 | SSE41 | SSSE3 | SSE3,
            "popcnt" => POPCNT,
            "bmi1" => BMI1,
            "bmi2" => BMI2,
            "lzcnt" => LZCNT,
            "cmpxchg16b" => CMPXCHG16B,
            "avx" => AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "avx2" => AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "fma" => FMA | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "avx512f" => AVX512F | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "avx512bw" => AVX512BW | AVX512F | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "avx512vl" => AVX512VL | AVX512F | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "avx512dq" => AVX512DQ | AVX512F | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "avx512bitalg" => {
                AVX512BITALG | AVX512BW | AVX512F | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3
            }
            "avx512vbmi" => {
                AVX512VBMI | AVX512BW | AVX512F | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3
            }
            "avx512vnni" => AVX512VNNI | AVX512F | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "avxvnni" => AVXVNNI | AVX2 | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "aes" => AES | SSE3,
            "pclmulqdq" => PCLMULQDQ | SSE3,
            "sha" => SHA,
            "f16c" => F16C | AVX | SSE42 | SSE41 | SSSE3 | SSE3,
            "movbe" => MOVBE,
            "adx" => ADX,
            // AArch64.
            "lse" => LSE,
            "dotprod" => DOTPROD,
            "i8mm" => I8MM,
            "fp16" => FP16,
            "bti" => BTI,
            "sha2" | "sha3" | "crc" | "sm4" | "rdm" if !a64_known() => OTHER,
            "sha2" => A64_SHA2,
            "sha3" => A64_SHA3 | A64_SHA2,
            "crc" => A64_CRC,
            "sm4" => A64_SM4,
            "rdm" => A64_RDM,
            // Wasm32.
            "simd128" => SIMD128,
            _ => OTHER,
        }
    }

    fn a64_known() -> bool {
        pliron_cfg::env_is("PLIRON_A64_CRYPTO", "1")
    }

    /// True when `callee` may legally inline into `caller`: every feature
    /// required by `callee` must be present on `caller`, and opaque `OTHER`
    /// features are conservatively kept out of line.
    #[inline]
    pub fn inline_ok(caller: u64, callee: u64) -> bool {
        (callee & !caller) == 0 && (callee & OTHER) == 0
    }

    /// Mask of bits that actually affect Cranelift ISA flags (for deduplicating
    /// derived `TargetIsa` instances).
    #[inline]
    pub fn isa_key(mask: u64, x64: bool, aarch64: bool, vex_ok: bool) -> u64 {
        if x64 {
            let base = SSE3
                | SSSE3
                | SSE41
                | SSE42
                | POPCNT
                | BMI1
                | BMI2
                | LZCNT
                | CMPXCHG16B
                | PCLMULQDQ
                | SHA;
            let vex = AVX
                | AVX2
                | FMA
                | AVX512F
                | AVX512BW
                | AVX512VL
                | AVX512DQ
                | AVX512BITALG
                | AVX512VBMI
                | AVX512VNNI
                | AVXVNNI;
            mask & if vex_ok { base | vex } else { base }
        } else if aarch64 {
            mask & (LSE | DOTPROD | I8MM | FP16 | BTI)
        } else {
            0
        }
    }

    /// Cranelift ISA flag names enabled by `mask`.
    pub fn clif_flags(mask: u64, x64: bool, aarch64: bool, vex_ok: bool) -> Vec<&'static str> {
        let mut out = Vec::new();
        let m = isa_key(mask, x64, aarch64, vex_ok);
        if m == 0 {
            return out;
        }
        if x64 {
            const X64_MAP: &[(u64, &str)] = &[
                (SSE3, "has_sse3"),
                (SSSE3, "has_ssse3"),
                (SSE41, "has_sse41"),
                (SSE42, "has_sse42"),
                (POPCNT, "has_popcnt"),
                (BMI1, "has_bmi1"),
                (BMI2, "has_bmi2"),
                (LZCNT, "has_lzcnt"),
                (CMPXCHG16B, "has_cmpxchg16b"),
                (PCLMULQDQ, "has_pclmulqdq"),
                (SHA, "has_sha"),
                (AVX, "has_avx"),
                (AVX2, "has_avx2"),
                (FMA, "has_fma"),
                (AVX512F, "has_avx512f"),
                (AVX512BW, "has_avx512bw"),
                (AVX512VL, "has_avx512vl"),
                (AVX512DQ, "has_avx512dq"),
                (AVX512BITALG, "has_avx512bitalg"),
                (AVX512VBMI, "has_avx512vbmi"),
                (AVX512VNNI, "has_avx512vnni"),
                (AVXVNNI, "has_avx_vnni"),
            ];
            for &(bit, flag) in X64_MAP {
                if (m & bit) != 0 {
                    out.push(flag);
                }
            }
        } else if aarch64 {
            const A64_MAP: &[(u64, &str)] = &[
                (LSE, "has_lse"),
                (DOTPROD, "has_dotprod"),
                (I8MM, "has_i8mm"),
                (FP16, "has_fp16"),
                (BTI, "use_bti"),
            ];
            for &(bit, flag) in A64_MAP {
                if (m & bit) != 0 {
                    out.push(flag);
                }
            }
        }
        out
    }
}

pub struct GlobalInfo {
    pub ty: TypeHandle,
    pub init: Option<Value>,
    pub align: u64,
    pub mutable: bool,
    pub tls: bool,
    pub linkage: Linkage,
    pub used: bool,
    pub section: Option<String>,
}

#[derive(Clone)]
pub struct CallInfo {
    pub fn_ty: TypeHandle,
    pub exts: Exts,
    /// Whether the callee is a foreign (extern) function; only meaningful for
    /// C-variadic signatures, where foreign callees get real inline C-ABI
    /// arguments and Rust callees get a packed buffer pointer.
    pub foreign: bool,
    /// Explicit calling convention for the call (e.g. `extern "win64"` calls
    /// on non-Windows hosts). None = the default for the callee kind.
    pub cc: Option<CallConv>,
    /// `become f(...)`: emit a `return_call`/`return_call_indirect` (real TCO)
    /// instead of call+ret. Only honored when the caller's own convention is
    /// `CallConv::Tail` (Cranelift requires it).
    pub tail: bool,
    /// Per-operand `captures(none)` flags (indexed like the call's operand
    /// list), deduced by rustc from the callee's MIR. A non-captured pointer
    /// can't outlive the call, so slotmerge treats it as a bounded use
    /// rather than a function-end escape. The sret out-pointer is kept out
    /// of this list (`sret_nocap` below): SROA's `copyable_arg` reads a
    /// `nocap` mark as "a fresh copy is unobservable", which is backwards
    /// for a pointer the callee *returns through*.
    pub nocap: Option<Box<[bool]>>,
    /// The sret out-pointer is a bounded use (`deduced[0].captures_none`):
    /// the callee writes the return through it and can't retain it.
    /// CLIF-level consumers (slotprom/slotmerge) may sync the out-slot's
    /// fields around the call instead of pinning it to memory.
    pub sret_nocap: bool,
    /// Per-operand `(size, align)` for pointer args with a sized pointee —
    /// `&T`/`&mut T` (Direct) cover `size_of::<T>()` bytes at `T`'s align,
    /// `Indirect` params cover the arg's own layout. Raw pointers get none:
    /// `slice.as_mut_ptr()` legally covers the whole buffer. SROA pins
    /// exactly this range of the underlying alloca when the arg can't be
    /// proven copyable, letting the rest of the object promote (LLVM's
    /// partition-pinning equivalent).
    pub arg_extent: Option<Box<[(u64, u64)]>>,
    /// Per-operand rustc `noalias` flags (indexed like `nocap`): the operand
    /// is a `&mut`/`&`-frozen/Box borrow rustc declares unaliased for the
    /// call. The borrow's scope ends when the call returns, so a retained
    /// copy can never be legally used to touch the pointee afterwards —
    /// SROA treats such pins as non-escaping and syncs around them.
    pub arg_noalias: Option<Box<[bool]>>,
    /// Per-operand (indexed like `nocap`): a by-value `Indirect` param the
    /// callee never writes through — rustc's deduced `readonly`
    /// (`DeducedParamAttrs::read_only`). memcpyopt passes the caller's
    /// own local instead of a copy of it (`PLIRON_BYVALHOME`).
    pub arg_byval_ro: Option<Box<[bool]>>,
    /// Per-operand `readonly` attr from rustc's fn_abi — frozen `&T`
    /// (`PointerKind::SharedRef`, paired with `noalias` +
    /// `captures_readonly`) and deduced-readonly Indirect params. With
    /// `arg_noalias` bounding the borrow's duration, the operand is a
    /// bounded read of `arg_extent` bytes at the call's position.
    pub arg_ro: Option<Box<[bool]>>,
    /// `black_box` barrier: the callee is a never-defined `__pliron_bb*`
    /// symbol; lowering emits the CLIF `black_box` op instead of a call.
    pub bb: bool,
    /// Resolved `llvm.call.callee` symbol at CallInfo creation. The attr
    /// is constructor-only (set in `CallOp::new`), so the memoized copy
    /// can't go stale; `direct_callee` reads this instead of the attr
    /// dict, and ops without a `calls` entry still fall back to it.
    pub callee: Option<String>,
    /// The callee is guaranteed not to return: the call site's ABI return
    /// layout is uninhabited (`-> !`, an empty enum), or it is a runtime
    /// function declared noreturn (`_Unwind_Resume`). A return would be UB,
    /// so lowering marks the `unreachable` after it `TrapCode::NORETURN_CALL`
    /// (`PLIRON_NORETTRAP=1`), which emission drops.
    pub noret: bool,
}

#[derive(Default)]
// r[impl front.ir.sidetables]
// r[impl iropt.state]
pub struct State {
    /// What a pass may ask about the compilation target
    /// (`pliron_cfg::target`): set from rustc's target when the CGU's
    /// `State` is created (`src/target.rs`), `Target::host()` in unit
    /// tests. The lowering hands it on to the CLIF pipeline.
    pub target: pliron_cfg::target::Target,
    /// The session's panic strategy is not `unwind`: a panic aborts where
    /// it is raised, and an unwind from foreign code aborts at the first
    /// Rust frame, so nothing unwinds out of a function of this crate.
    /// `false` (may unwind) in unit tests.
    pub panic_abort: bool,
    pub consts: ColMap<Value, ConstVal>,
    /// `PLIRON_CONSTINTER`: hash of `(type, ConstVal)` to the undef-shell
    /// values with that hash. Candidates are compared against `consts`
    /// before reuse, so a collision only costs a probe. Constant values
    /// are immutable and context-wide; sharing one shell is the same
    /// representation LLVM's constants use, while the shell still gives
    /// operands an ordinary SSA `Value` to reference.
    pub const_intern: FxHashMap<u64, SmallVec<[Value; 1]>>,
    pub funcs: SymMap<FuncInfo>,
    pub globals: SymMap<GlobalInfo>,
    /// Bytes of immutable, `Freeze`, relocation-free statics this CGU only
    /// imports (defined in another CGU or crate), from rustc's evaluation
    /// of their initializer: constant tables CLIF passes may read.
    pub extern_bytes: FxHashMap<String, std::sync::Arc<[u8]>>,
    pub ident_to_sym: FxHashMap<String, String>,
    pub sym_to_ident: FxHashMap<String, Identifier>,
    pub allocas: ColMap<Value, (u64, u64)>,
    /// Allocas lowered as Cranelift variables (see sroa.rs), with their value type.
    pub promoted: ColMap<Value, TypeHandle>,
    /// `PLIRON_LTUNDEF=1`: a split alloca that keeps `llvm.lifetime`
    /// markers -> its promoted slices. Lowering restarts the slices'
    /// variables at a marker on the parent. A side table rather than
    /// cloned markers: one marker op per (marker, slice) cost syn +280 MiB.
    pub lt_slices: ColMap<Value, Vec<Value>>,
    /// Slice -> the `lt_slices` key whose markers bound it, so a slice
    /// that loses promotion and is split again hands its pieces the same
    /// bounds.
    pub lt_root: ColMap<Value, Value>,
    /// Fresh copies SROA makes for a diverging call; never split again.
    pub escape_copies: ColSet<Value>,
    /// `PLIRON_BYVALHOME=1`: allocas memcpyopt handed to a call by value
    /// in place of an argument copy (`memcpyopt::try_byval`). SROA leaves
    /// them one stack object: split, every other access would scalarize
    /// and the call would get a fresh copy of the scalars again.
    pub homes: ColSet<Value>,
    /// `PLIRON_SROA_TAILSPLIT=1`: allocas whose split deferred — a `Pin`
    /// on a bodiless-callee call operand blocked syncability, and the
    /// xfacts-adopt merge (iropt_tail) may yet prove the pin
    /// nonretaining. `sroa::retry_deferred` re-splits them there; a
    /// retry that still can't sync takes the ordinary pin split, so the
    /// outcome is never worse than deferring nothing.
    pub sroa_defer: ColSet<Value>,
    /// Set by `sroa::retry_deferred` once adopted facts are in `nocapture`/
    /// `nowrite`: lets `split` fall through to the pin path rather than
    /// re-deferring a deferred alloca it still can't prove.
    pub sroa_facts: bool,
    /// The gate `sroa::split` last declined each still-present alloca at
    /// (PLIRON_STATS `why`/`whyfn` lines; written only under `tracing_on`).
    pub sroa_why: ColMap<Value, &'static str>,
    pub calls: ColMap<Ptr<Operation>, CallInfo>,
    pub intrinsics: ColMap<Ptr<Operation>, String>,
    pub rmw: ColMap<Ptr<Operation>, AtomicRmwKindAttr>,
    pub strs: SymMap<Value>,
    pub counter: usize,
    pub cgu: String,
    /// Debug-location tables (`-g`); `None` without debuginfo.
    pub dbg: Option<Box<crate::dbg::DbgInfo>>,
    /// `#[rustc_align(N)]` / `-Cmin-function-alignment` per function symbol
    /// (rustc's `codegen_instance_attrs(..).alignment`, which also covers
    /// shims): the definition's minimum alignment in bytes.
    pub fn_align: FxHashMap<String, u64>,
    /// Symbol of the EH personality function. rustc mangles it as a
    /// std-internal symbol since nightly-2026-10-22
    /// (`_RNvCs.._7___rustc19rust_eh_personality`); empty means the
    /// unmangled `rust_eh_personality`.
    pub eh_personality: String,
    pub asm: String,
    /// EII symbol aliases: (alias, aliasee, weak); emitted as extra object symbols.
    pub aliases: Vec<(String, String, bool)>,
    /// call op → (landing block, is catch_unwind catch-all)
    pub invokes: Invokes,
    /// Direct `write_str` calls fmtfast substituted for an indirect
    /// `core::fmt::write` expansion. `inline::devirt` seeds the following
    /// devirt-inline round with them: semantically they are freshly
    /// devirtualized calls too, and the ordinary inliner otherwise never
    /// revisits a direct callee it has already rejected or never scanned.
    pub fmtfast_sites: ColSet<Ptr<Operation>>,
    pub last_call: Option<Ptr<Operation>>,
    pub llvm_stubs: SymSet,
    /// Volatile loads/stores/mem intrinsics: memory passes must leave them alone.
    pub volatile: ColSet<Ptr<Operation>>,
    /// Loads whose (pointer) result rustc marked `!nonnull`, and ops whose
    /// result an adjacent `assume(x != null)` covers (`ne_null`).
    pub nonnull: ColSet<Ptr<Operation>>,
    /// `icmp ne x, null` ops the builder made, with `x`: an `assume` of one
    /// marks `x` non-null when nothing separates the three.
    pub ne_null: ColMap<Ptr<Operation>, Value>,
    /// `icmp eq x, null` ops the builder made, with `x`: an `assume` of
    /// `not(<icmp>)` (`assume(!x.is_null())`) marks `x` non-null.
    pub eq_null: ColMap<Ptr<Operation>, Value>,
    /// Entry params of local functions that point at frozen memory, with
    /// their dereferenceable size (see `FuncInfo::frozen`).
    pub frozen: ColMap<Value, u64>,
    /// Entry params of local functions that rustc marks `noalias`:
    /// (dereferenceable bytes when known, writable when not `readonly`).
    pub noalias: ColMap<Value, (u64, bool)>,
    /// Functions that write no memory (`true`) or none before a normal return (nowrite.rs).
    pub nowrite: SymMap<bool>,
    /// Functions that provably come back (return/unwind/tail-call/UB) and
    /// behave deterministically — no volatile, atomic, asm, trap, indirect
    /// or unknown-callee interaction (willreturn.rs).
    pub willreturn: SymSet,
    /// Per-callee body-level capture analysis: param indices provably not
    /// retained past the call (nocapture.rs).
    pub nocapture: SymMap<rustc_hash::FxHashSet<u32>>,
    /// Capture summaries for the crate-wide solve (`PLIRON_NOCAPSUM`, under
    /// `PLIRON_XFACTS_ALL`): per bodied function, per param, captured here
    /// or the bodiless callee params it reaches (nocapture.rs).
    pub capsum: SymMap<Vec<crate::nocapture::CapSum>>,
    /// Capture nodes not retained (`nocapture::CapNode`: node `3i + d` is
    /// depth `d` of param `i`), from `PLIRON_NOCAP_DEEP` or adopted from the
    /// crate-wide solve. Only `nocapture` reads it.
    pub freenodes: SymMap<rustc_hash::FxHashSet<u32>>,
    /// Per-callee depth-0 write effects (nocapture.rs `CapNode::wf`): bit
    /// `i` set = the function may write through a load-free derivation of
    /// param `i`. Bits at or past the param count are always set. NOT a
    /// proof the pointee is unmodified on its own — sound only combined
    /// with `nocapture` on the position and caller-side isolation of the
    /// object (see the lattice's soundness note). Lowering turns it into
    /// per-call-site write-clean arg sets.
    pub writefx: SymMap<u64>,
    /// Bodies inferred to return a non-null pointer (nnret.rs); lowering
    /// seeds their call results into `FnLower::nonnull` for jumpthread.
    pub nnret: SymSet,
    /// Static entry heat by function op (`PLIRON_IPOHEAT`, ipoheat.rs):
    /// CGU-local, capped loop-depth-like call-frequency evidence. Missing
    /// entries mean cold/unknown (0); 1 is neutral entry frequency and only
    /// values above 1 are stored. Keyed by op rather than symbol so sroa's
    /// per-alloca profitability lookup is one hash probe.
    pub fnheat: FxHashMap<Ptr<Operation>, u32>,
    /// Args inside inlined clones that bind a `noalias readonly` callee
    /// param (`inline.rs`): arg → (leaf within the arg, dereferenceable
    /// bytes, region id). The pointee is frozen only for the clone's
    /// duration — the region id is the clone's entry block, so hoists can
    /// stay inside the scope (`frozen_loads`) rather than the function-wide
    /// `readonly can_move` flags `FnLower::frozen` gets.
    pub region_frozen: ColMap<Value, Vec<(u32, u64, Ptr<BasicBlock>)>>,
    /// Caller-side operands bound to `region_frozen` leaves: `*v` is
    /// frozen for the callee call's duration — exactly the clone's span —
    /// so the record is `(dereferenceable bytes, clone entry)`. Kept
    /// separate from `region_frozen`: those records seed `FnLower::noalias`
    /// on clone args, while operands are ordinary caller values that
    /// outlive the clone and must not claim function-wide `noalias`.
    pub region_frozen_op: ColMap<Value, Vec<(u64, Ptr<BasicBlock>)>>,
    /// Every region id a `region_frozen` or `region_frozen_op` record
    /// names (an over-approximation: kept by every writer of those tables,
    /// never shrunk when a record dies). `inline::frozen_args` skips its
    /// clone-load walk when no region on the clone's chain is here
    /// (`PLIRON_INLINE_FROZENSKIP`).
    pub frozen_regions: FxHashSet<Ptr<BasicBlock>>,
    /// Caller-side operands bound to an inlined callee's `nonnull` params:
    /// (leaf mask, clone entry = region). Non-null only inside that region
    /// (`PLIRON_INLINENN`; lowered into `Pipe::region_nn`).
    pub region_nn_op: ColMap<Value, Vec<(u64, Ptr<BasicBlock>)>>,
    /// Load ops inside inlined clones whose address provably derives from a
    /// `region_frozen` arg at a constant offset inside the pointee: op →
    /// region id (the clone's entry block). At lowering these seed
    /// `FnLower::scoped` — licm may hoist them without a clobber scan as
    /// long as the preheader stays inside the region: `noalias readonly`
    /// promises no write to the pointee for the call's duration.
    pub frozen_loads: ColMap<Ptr<Operation>, Ptr<BasicBlock>>,
    /// Loads rustc marked `!invariant.load` (`set_invariant_load`): every
    /// load from that address yields the same value, so the location can
    /// forward across arbitrary stores — `*pivot` in the partition loop
    /// stays live while the element swaps happen.
    pub invariant: ColSet<Ptr<Operation>>,
    /// Pliron blocks belonging to an inlined clone → the clone's entry
    /// block (the region id used by `frozen_loads`/`region_frozen`).
    pub region_blocks: ColMap<Ptr<BasicBlock>, Ptr<BasicBlock>>,
    /// Clone entry block → the enclosing clone's entry block (the region
    /// containing the callsite), or itself when the call sits in original
    /// code. Regions nest: a load tagged R may hoist anywhere in R, so a
    /// block whose own region is a descendant of R is in-region for it.
    pub region_parent: ColMap<Ptr<BasicBlock>, Ptr<BasicBlock>>,
    /// Inline history (LLVM's `InlineHistory`): a call op cloned out of an
    /// inlined body → its node in `inline_hist_nodes`, each node being
    /// `(inlined callee FuncOp, parent node)` with `u32::MAX` the root. The
    /// inliner refuses a callee already on a site's chain: inlining it
    /// again only unrolls recursion (regex-syntax's `drop_glue<ClassSet>`
    /// ↔ `drop_glue<ClassSetBinaryOp>` doubled each lap up to the
    /// caller cap — 100+ KiB per drop glue LLVM emits in < 1 KiB).
    pub inline_hist: ColMap<Ptr<Operation>, u32>,
    pub inline_hist_nodes: Vec<(Ptr<Operation>, u32)>,
    /// Args inside inlined clones that bind any `noalias` callee param
    /// (`&mut [T]` included — `frozen` is the `readonly` subset): arg →
    /// leaf within the arg. Each becomes a DISTINCT memory root at
    /// lowering (`FnLower::noalias`) — `partition`'s `v` and `pivot` must
    /// not merge even though `v.as_ptr() == pivot + 1`: `noalias` declares
    /// their pointees disjoint, and keeping the roots separate is what lets
    /// licm hoist the pivot load past the element swaps.
    pub region_noalias: ColMap<Value, Vec<u32>>,
    /// Entry params rustc marks `nonnull` (`&T`/`&str` data ptrs, `Box`,
    /// `NonNull`): a bitmask over the arg's leaf indices (see
    /// `FuncInfo::nonnull`). Also the continuation-block arg an inlined
    /// call's result becomes, from the callee's `FuncInfo::ret_nonnull`.
    pub nnargs: ColMap<Value, u64>,
    /// `inbounds` GEPs: null only if their base is.
    pub inbounds: ColSet<Ptr<Operation>>,
    /// Local fns with no remaining references after inlining; not lowered.
    pub dead_fns: SymSet,
    /// Bodies `PLIRON_OPT_FNS` leaves unoptimized: the per-function
    /// transforms skip them (`helpers::opt_body`); interprocedural
    /// rewrites and analyses still read them.
    pub opt_skip: rustc_hash::FxHashSet<Ptr<Operation>>,
    /// `PLIRON_INLINE_LEAN`: per function, the raw ops, calls and warm
    /// calls that inlined wrappers added beyond the calls they replaced.
    /// The inliner takes them off the function's counts when it scores
    /// it as a callee, so inlining a wrapper does not make its caller
    /// look bigger to the callers above (see `inline.rs`, `lean_k`).
    /// Under `PLIRON_INLINE_LEAN_DISC` the last two are the same for the
    /// function's `lean_cost`: lean ops and lean calls, so it also stays
    /// as lean as it was.
    pub lean_discount: rustc_hash::FxHashMap<Ptr<Operation>, [usize; 5]>,
    /// `PLIRON_INLINE_SWITCHSHAPE`: sticky `combinator_shape` bits (bit 0:
    /// non-loop, bit 1: in-loop) recorded before a callee absorbs callees, so
    /// bottom-up inlining cannot erase the shape guardrail by dropping `nwarm`
    /// to zero (`Token::clone` <- `CowRcStr::clone`).
    pub comb_shape: rustc_hash::FxHashMap<Ptr<Operation>, u8>,
    /// `PLIRON_INLINE_CARRY`: the last full inliner run's memos for the
    /// touched-callers run that follows it (`inline::InlineCarry`).
    pub inline_carry: Option<Box<crate::inline::InlineCarry>>,
    /// `PLIRON_INLINE_HOTCAP`: copies of a callee (second) each caller
    /// (first) took only because of the wasm loop-site bonus, over every
    /// inliner round of this CGU, so the cap holds across rounds.
    pub inline_hot_copies: rustc_hash::FxHashMap<String, rustc_hash::FxHashMap<String, usize>>,
    /// xcgu extra-copy symbols (`xcgu::copies` in lib.rs). Rustc never
    /// reports cross-CGU callers of a local-copy instance, so `dead_fns`
    /// must not strip them: a copy's only callers can be other copies
    /// whose call ops escape `direct_callee` (they survive to lowering
    /// and would emit dangling `U`s). Keeping an unused copy is only
    /// object-code bloat; stripping a referenced one breaks the link.
    pub xcgu_copies: SymSet,
    /// `PLIRON_XCGU_HOME=1`: the `xcgu_copies` whose home definition is
    /// linkable from this CGU; `=mono` additionally holds this CGU's
    /// non-owner `inlined` mono items and their `extra` copies
    /// (`inline::home_copies`).
    pub xcgu_home: SymSet,
    /// Symbols this CGU defines as an xcgu `extra` copy — or, under
    /// `XCGU_HOME=mono`, as a non-owner `inlined` mono item — the
    /// partition's own `Internal` items are `xcgu_copies` too, so
    /// `predefine_fn` uses this set to promote only a home definition,
    /// never a duplicate (`xcgu::promoted`).
    pub xcgu_extra: SymSet,
    /// The `xcgu_extra` entries that are copies of another CGU's body
    /// (`xcgu::copies`), without this CGU's own non-owner mono items:
    /// the speculative bodies `PLIRON_INLINE_XCGU_SOLO` and
    /// `PLIRON_INLINE_XCGU_LATE` treat apart.
    pub xcgu_made: SymSet,
    /// `PLIRON_XCRATE_BODY=1`: symbols this CGU defined as an imported
    /// `cross_crate_inlinable` + `is_mir_available` external body — the
    /// `available_externally` equivalent (`xcrate::collect` in lib.rs).
    /// `inline::xcrate_erased` erases every member back to a bodiless
    /// `Import` after inlining, so an imported body can never emit a
    /// symbol here (the upstream crate exports the real definition).
    pub xcrate_body: SymSet,
    /// `PLIRON_XCGU_OUTCOME=<path>` (measurement-only, off unless set):
    /// per-copy-instance fate records. Populated at copy-define time
    /// (`src/lib.rs`), updated at each successful inline
    /// (`inline::run`'s apply loop), classified and written at
    /// `finish_b`. `None` when the env var is absent; every hook is a
    /// single `if let Some`, so the cost when off is one branch per
    /// inline event.
    pub xcgu_out: Option<std::cell::RefCell<crate::xcguout::XcguOut>>,
    /// `PLIRON_XCGUFN_KILL=1`: `dead_fns` may strip `xcgu_copies` entries —
    /// the default exemption exists because copy-to-copy refs can evade
    /// `direct_callee`.
    pub xcgufn_kill: bool,
    /// `PLIRON_DEADUNOPT` (default on): `xcgu_copies`-protected fns that
    /// Crate built with `-Copt-level=0`: skip non-essential CLIF passes.
    pub unopt: bool,
    /// rustc would run LLVM's `MergeFunctions` with aliases for this crate
    /// (`-Zmerge-functions=aliases`, the target default, at an optimizing
    /// level): emission may fold identical bodies into one under
    /// `PLIRON_MERGEFN` (`lower.rs`, `merge_key`).
    pub merge_fns: bool,
    /// `dead_fns` finds callerless get the minimal (`Gate::Always`)
    /// pipeline instead of the full opt — they still lower and emit, so
    /// any caller `direct_callee` can't see links and runs fine, but
    /// the ~70%% of emitted fns that are provably dead weight stop
    /// paying for optimization.
    pub dead_unopt: SymSet,
    /// The same set keyed by `FuncOp`, for `opt_body`'s per-op filter.
    pub dead_unopt_ops: rustc_hash::FxHashSet<Ptr<Operation>>,
    pub deadunopt_on: bool,
    /// wasm: `spec` leaves `xcgu_copies` alone. `pliron-wasm-ld` folds
    /// same-mangled-name bodies across objects (smallest wins), so every
    /// copy of an instance must keep the generic semantics; a copy
    /// specialized on its own CGU's callsites is smaller and would win
    /// the fold for callers in other CGUs. `PLIRON_SPEC_COPIES=1` allows it.
    pub spec_skip_copies: bool,
    /// `PLIRON_EARLYDEAD=1`: mark callerless copies as `dead_unopt` at
    /// iropt start and after the last call-creating pass, so every
    /// `bodied`/`opt_body` pass skips them instead of optimizing bodies
    /// that are only emitted for link safety.
    pub earlydead: bool,
    /// `PLIRON_DEADFREE=1`: the `earlydead` points free dead bodies
    /// (`inline::free_dead`) instead of marking copies emit-only.
    pub deadfree: bool,
    /// Encoded LTO payload to embed in the native object (rustc asked for
    /// "bitcode" in this module: rlibs that a later `-Clto` link reads).
    /// `objmerge::add_lto_section` writes it; `src/lto.rs` owns the format.
    pub lto_payload: Option<Vec<u8>>,
    /// Lower non-volatile loads/stores as `notrap` (set by finish_module at -O).
    pub notrap: bool,
    /// Run `jumpthread` on each lowered Cranelift function (-O, `PLIRON_JUMPTHREAD`).
    pub jumpthread: bool,

    /// Run `loadfwd` on each lowered Cranelift function (`-O`, `PLIRON_LOADFWD`).
    pub loadfwd: bool,
    /// Drop stores into unread, non-escaping stack slots (`PLIRON_SLOT_DSE`).
    pub slot_dse: bool,
    /// Dead store elimination on each lowered Cranelift function
    /// (`-O`, `PLIRON_DSE`).
    pub dse: bool,

    /// Run `clifpeep` on each lowered Cranelift function (`-O`, `PLIRON_PEEP`).
    pub peep: bool,

    /// Run `tailmerge` on each lowered Cranelift function (`-O`, `PLIRON_TAILMERGE`).
    pub tailmerge: bool,
    /// Run `unreach` on each lowered Cranelift function (`-O`, `PLIRON_UNREACH`).
    pub unreach: bool,
    /// Run `taildup` on each lowered Cranelift function (`PLIRON_TAILDUP=0` disables).
    pub taildup: bool,
    /// LICM on each lowered Cranelift function (`-O`, `PLIRON_LICM`).
    pub licm: bool,
    /// IV strength reduction (`-O`, `PLIRON_INDUCT`).
    pub indvars: bool,
    /// Loop -> memset/memcpy idiom (`-O`, `PLIRON_IDIOM`).
    pub loopidiom: bool,
    /// Elementwise loop vectorizer (`-O`, `PLIRON_VEC`; SIMD targets only).
    pub loopvec: bool,
    /// Store-group SLP vectorizer (`-O`, `PLIRON_SLP`; SIMD targets only).
    pub slp: bool,
    /// Loop versioning to hoist provable bounds checks (`-O`, `PLIRON_BCHECK`).
    pub bcheck: bool,
    /// Accumulator tail-recursion elimination (`-O`, `PLIRON_TAILREC`).
    pub tailrec: bool,
    /// cond_br op → expected condition value (`likely`/`unlikely`).
    pub expect: ColMap<Ptr<Operation>, bool>,
    /// `#[link(wasm_import_module = ..)]` functions: symbol -> (module, name).
    pub wasm_imports: SymMap<(String, String)>,
    /// Loaded PGO profile (`PLIRON_PGO_USE`): FuncOp → function record.
    /// Only functions whose CFG fingerprint matched are present.
    pub prof: ColMap<Ptr<Operation>, crate::pgo::ProfFn>,
    /// Block → entry count (loaded profile). The inliner propagates it
    /// to cloned blocks (scaled by callsite/callee-entry ratio), so
    /// inlined code carries the callee's counts into the caller.
    pub prof_bcount: ColMap<Ptr<BasicBlock>, u64>,
    /// Indirect-call promotion sites (`PLIRON_DEVIRT` in a profile
    /// build): the virtual (and, opt-in, fn-pointer) call ops the front
    /// end emitted, with the trait method path for remarks (empty when
    /// remarks are off). `pgo::instrument` records each site's targets,
    /// `devirt::promote` guards the hot ones; both number a function's
    /// sites by position, so only ops still in place count.
    pub icall_sites: ColMap<Ptr<Operation>, String>,
    /// The direct calls `devirt::promote` put on guard hit arms (and the
    /// inliner's clones of them): what `devirt::report` checks after the
    /// inline rounds to say which promoted calls were inlined.
    pub icp_calls: rustc_hash::FxHashMap<Ptr<Operation>, crate::devirt::IcpCall>,
    /// The promoted calls the inliner has taken.
    pub icp_inlined: Vec<crate::devirt::IcpCall>,
    /// Home aliases this CGU's guards compare against
    /// (`devirt::home_alias` names; nothing else refers to them).
    pub icp_aliases: FxHashSet<String>,
    /// Bodies that are this crate's instantiation of a function another
    /// crate was profiled with (a local copy of a dependency's promoted
    /// target): local symbol -> the symbol the profile knows it by.
    /// `pgo::load` looks such a body up under that name.
    pub prof_as: FxHashMap<String, String>,
    /// The profile's hot count: the smallest block count among the blocks
    /// that together carry 99% of all counted executions (LLVM's
    /// `ProfileSummary` hot threshold). A call site at or above it is hot.
    /// Post-inline runtime-size memop hints (`PLIRON_PGO_MEMOP=1`): intrinsic op -> (hot_sz, pct).
    pub memop_hints: ColMap<Ptr<Operation>, (u64, u64)>,
    pub prof_hot: Option<u64>,
    /// Temporarily suppress PGO inline thresholds for the plain first phase
    /// of `PLIRON_PGO_INLINE_TWOPHASE=1`.
    pub pgo_inline_suppress: bool,
    /// Terminator → count per successor slot (from edge counters and
    /// single-pred block counts); drives profile-weighted block layout
    /// and `expect` seeding.
    pub prof_edges: ColMap<Ptr<Operation>, Vec<u64>>,
    /// `leaves` leaf-decomposition memo. Types are interned and immutable
    /// for the Context's lifetime, so the decomposition is stable for the
    /// whole CGU. `Arc` not `Rc`: `State` is `Send` (cgupool moves it to
    /// a worker thread).
    pub leaf_memo: std::cell::RefCell<
        FxHashMap<TypeHandle, std::sync::Arc<Vec<(u64, cranelift_codegen::ir::Type)>>>,
    >,    /// Set by every `facts_adopt*`. `cgupool::iropt_tail` adopts itself
    /// and refuses (unconditionally) a `State` that adopted before it: the
    /// passes it reruns on adopted facts (`srcfwd2`, `nocap3`) key on its
    /// own adopt, and on 2026-12-25 a caller that adopted outside skipped
    /// them (tier-on objects no longer equal to tier-off ones).
    pub facts_adopted: bool,
    /// Survivor-aware per-CGU copy dedup (`PLIRON_XDEDUP`): candidate symbol
    /// -> `None` (crate-owned, export directly as `Hidden`) or `Some(alias)`
    /// (upstream-primitive, owner keeps `Local` and emits hidden `alias`).
    /// Candidates stay `Linkage::Local` through stage A with their ABI and
    /// parameter specialization frozen (`spec`, `sret2reg`, `deadarg`,
    /// `tailcc`, `scan_avx2_wide`).
    pub xdedup_cands: SymMap<Option<String>>,
    /// Pre-`iropt_head` signature hashes for `xdedup_cands`, checked at
    /// `facts_build` so any unguarded stage-A ABI rewrite fails loudly.
    pub xdedup_pre_sig: SymMap<u64>,
    /// Populated at stage B on non-owners of aliased `xdedup_cands`: maps
    /// the IR symbol to the crate-disambiguated symbol `lower.rs` imports.
    pub xdedup_import_alias: SymMap<String>,
}

impl State {
    /// Drop every side-table entry whose op, block or value no longer
    /// exists — after bulk erasure (`inline::free_dead`), which frees whole
    /// bodies without the per-op `remove`s a pass erasing one op does.
    /// Passes iterate these tables' keys (`nounwind` walks `invokes`,
    /// `address_taken` asks every `consts` value `is_used`), so a stale
    /// key would deref a freed node.
    /// Returns the entries the swept tables still hold, which callers use to
    /// pace the next sweep (`inline::run` sweeps again only once it has
    /// freed ops in proportion to it).
    pub fn purge_dead(&mut self, ctx: &Context) -> usize {
        let lv = |v: &Value| v.is_live(ctx);
        let lo = |p: &Ptr<Operation>| p.is_live(ctx);
        let lb = |p: &Ptr<BasicBlock>| p.is_live(ctx);
        self.consts.retain(lv);
        self.allocas.retain(lv);
        self.promoted.retain(lv);
        self.lt_slices.retain(lv);
        self.lt_root.retain(lv);
        self.escape_copies.retain(lv);
        self.frozen.retain(lv);
        self.noalias.retain(lv);
        self.region_frozen.retain(lv);
        self.region_frozen_op.retain(lv);
        self.region_noalias.retain(lv);
        self.nnargs.retain(lv);
        self.calls.retain(lo);
        self.intrinsics.retain(lo);
        self.memop_hints.retain(lo);
        self.rmw.retain(lo);
        self.invokes.retain(lo);
        self.volatile.retain(lo);
        self.nonnull.retain(lo);
        self.frozen_loads.retain(lo);
        self.invariant.retain(lo);
        self.inline_hist.retain(lo);
        self.inbounds.retain(lo);
        self.expect.retain(lo);
        self.prof.retain(lo);
        self.prof_edges.retain(lo);
        self.opt_skip.retain(lo);
        self.lean_discount.retain(|k, _| lo(k));
        self.comb_shape.retain(|k, _| lo(k));
        self.dead_unopt_ops.retain(lo);
        self.region_blocks.retain(lb);
        self.region_parent.retain(lb);
        self.prof_bcount.retain(lb);
        self.icall_sites.retain(lo);
        self.icp_calls.retain(|o, _| lo(o));
        if self.last_call.is_some_and(|c| !c.is_live(ctx)) {
            self.last_call = None;
        }
        if let Some(d) = self.dbg.as_deref_mut() {
            d.alloca_decls.retain(|v, _| v.is_live(ctx));
        }
        ctx.dbg_notes.borrow_mut().retain(|v, _| v.is_live(ctx));
        self.consts.len()
            + self.allocas.len()
            + self.calls.len()
            + self.intrinsics.len()
            + self.invokes.len()
            + self.inbounds.len()
            + self.inline_hist.len()
            + self.region_blocks.len()
            + self.region_parent.len()
    }

    /// Release every table phase (B)/(C) of native lowering never reads,
    /// right after `PLIRON_LOWERFREE` drops the pliron `Context`.
    /// Callers must only set `keep_funcs`/`keep_prof` false when
    /// `PLIRON_FNORDER` and `PLIRON_FNORDER_FILE` won't read them.
    pub fn shed_after_phase_a(&mut self, keep_funcs: bool, keep_prof: bool) {
        self.consts = Default::default();
        self.const_intern = Default::default();
        if !keep_funcs {
            self.funcs = Default::default();
        }
        self.globals = Default::default();
        self.extern_bytes = Default::default();
        self.ident_to_sym = Default::default();
        self.sym_to_ident = Default::default();
        self.allocas = Default::default();
        self.promoted = Default::default();
        self.lt_slices = Default::default();
        self.lt_root = Default::default();
        self.escape_copies = Default::default();
        self.homes = Default::default();
        self.sroa_defer = Default::default();
        self.sroa_why = Default::default();
        self.calls = Default::default();
        self.intrinsics = Default::default();
        self.rmw = Default::default();
        self.strs = Default::default();
        self.fn_align = Default::default();
        self.invokes = Default::default();
        self.fmtfast_sites = Default::default();
        self.last_call = None;
        self.llvm_stubs = Default::default();
        self.volatile = Default::default();
        self.nonnull = Default::default();
        self.ne_null = Default::default();
        self.eq_null = Default::default();
        self.frozen = Default::default();
        self.noalias = Default::default();
        self.nowrite = Default::default();
        self.willreturn = Default::default();
        self.nocapture = Default::default();
        self.capsum = Default::default();
        self.freenodes = Default::default();
        self.writefx = Default::default();
        self.nnret = Default::default();
        self.fnheat = Default::default();
        self.region_frozen = Default::default();
        self.region_frozen_op = Default::default();
        self.frozen_regions = Default::default();
        self.region_nn_op = Default::default();
        self.frozen_loads = Default::default();
        self.invariant = Default::default();
        self.region_blocks = Default::default();
        self.region_parent = Default::default();
        self.inline_hist = Default::default();
        self.inline_hist_nodes = Default::default();
        self.region_noalias = Default::default();
        self.nnargs = Default::default();
        self.inbounds = Default::default();
        self.dead_fns = Default::default();
        self.opt_skip = Default::default();
        self.lean_discount = Default::default();
        self.comb_shape = Default::default();
        self.inline_hot_copies = Default::default();
        self.xcgu_copies = Default::default();
        self.xcgu_home = Default::default();
        self.xcgu_extra = Default::default();
        self.xcgu_made = Default::default();
        self.xcrate_body = Default::default();
        self.xdedup_cands = Default::default();
        self.xdedup_pre_sig = Default::default();
        self.xdedup_import_alias = Default::default();
        self.dead_unopt = Default::default();
        self.dead_unopt_ops = Default::default();
        self.expect = Default::default();
        self.wasm_imports = Default::default();
        if !keep_prof {
            self.prof = Default::default();
        }
        self.prof_bcount = Default::default();
        self.icall_sites = Default::default();
        self.icp_calls = Default::default();
        self.icp_inlined = Default::default();
        self.icp_aliases = Default::default();
        self.prof_as = Default::default();
        self.memop_hints = Default::default();
        self.prof_edges = Default::default();
        self.leaf_memo.borrow_mut().clear();
        self.leaf_memo.borrow_mut().shrink_to_fit();
    }

    /// `crate::types::leaves` through the per-CGU memo.
    pub fn leaves(
        &self,
        ctx: &Context,
        ty: TypeHandle,
    ) -> std::sync::Arc<Vec<(u64, cranelift_codegen::ir::Type)>> {
        if let Some(v) = self.leaf_memo.borrow().get(&ty) {
            return v.clone();
        }
        let v = std::sync::Arc::new(crate::types::leaves(ctx, ty));
        self.leaf_memo.borrow_mut().insert(ty, v.clone());
        v
    }
}

pub fn mask(bits: u128, w: u32) -> u128 {
    if w >= 128 {
        bits
    } else {
        bits & ((1u128 << w) - 1)
    }
}

/// if the leaf counts disagree.
pub(crate) fn leaf_arg(ctx: &Context, e: Ptr<BasicBlock>, leaf: usize) -> Option<(Value, usize)> {
    let mut off = 0usize;
    for a in e.deref(ctx).arguments(ctx) {
        let n = crate::types::leaves(ctx, a.get_type(ctx)).len();
        if leaf >= off && leaf < off + n {
            return Some((a, leaf - off));
        }
        off += n;
    }
    None
}

pub fn noalias_values(ctx: &Context, st: &State) -> Vec<(Value, u64, bool)> {
    let mut out = Vec::new();
    for f in st.funcs.values() {
        if f.noalias.is_empty() {
            continue;
        }
        let Some(e) = Operation::get_op::<FuncOp>(f.op, ctx).and_then(|o| o.get_entry_block(ctx))
        else {
            continue;
        };
        out.extend(
            f.noalias
                .iter()
                .filter_map(|&(i, d, w)| leaf_arg(ctx, e, i).map(|(a, _)| (a, d, w))),
        );
    }
    out
}

/// Entry-block params of bodies in this module that point at frozen memory.
pub fn frozen_values(ctx: &Context, st: &State) -> Vec<(Value, u64)> {
    let mut out = Vec::new();
    for f in st.funcs.values() {
        if f.frozen.is_empty() {
            continue;
        }
        let Some(e) = Operation::get_op::<FuncOp>(f.op, ctx).and_then(|o| o.get_entry_block(ctx))
        else {
            continue;
        };
        out.extend(
            f.frozen
                .iter()
                .filter_map(|&(i, s)| leaf_arg(ctx, e, i).map(|(a, _)| (a, s))),
        );
    }
    out
}

/// Entry-block params of bodies in this module that rustc marks `nonnull`,
/// as (arg, bitmask of nonnull leaf offsets within the arg).
pub fn nonnull_values(ctx: &Context, st: &State) -> Vec<(Value, u64)> {
    let mut out: Vec<(Value, u64)> = Vec::new();
    // `a`'s entry in `out` (first-seen order kept): was a linear search
    // of `out` per nonnull leaf, quadratic in the module's nonnull args.
    let mut at: FxHashMap<Value, usize> = FxHashMap::default();
    for f in st.funcs.values() {
        if f.nonnull.is_empty() {
            continue;
        }
        let Some(e) = Operation::get_op::<FuncOp>(f.op, ctx).and_then(|o| o.get_entry_block(ctx))
        else {
            continue;
        };
        for &i in &f.nonnull {
            let Some((a, off)) = leaf_arg(ctx, e, i) else {
                continue;
            };
            match at.entry(a) {
                std::collections::hash_map::Entry::Occupied(e) => out[*e.get()].1 |= 1 << off,
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(out.len());
                    out.push((a, 1 << off));
                }
            }
        }
    }
    out
}

/// Identity of one emitted copy of a symbol: `(name, printed fn type)`.
/// ABI-rewriting passes (`sret2reg`, `deadarg`) can leave one symbol
/// with copies whose contracts differ — e.g. an internal reg-return
/// `map_result` next to the sret copy a decl-only call binds. A fact
/// like `nowrite` computed on the reg-return body must not describe the
/// sret call's memory effects, so copies pool only with type-matching
/// siblings. The type is printed because `TypeHandle` is context-local
/// and CGUs hold separate `Context`s.
type CopyKey = (String, String);

/// One CGU's contribution to [`GlobalFacts`]: the merge state a single
/// `facts_publish` call produces.
#[derive(Default)]
struct CguFacts {
    /// Emitted copies seen per (symbol, fn type).
    copies: FxHashMap<CopyKey, u32>,
    /// Intersection of per-copy nocapture arg sets.
    nocapture: FxHashMap<CopyKey, FxHashSet<u32>>,
    /// Copies proving `nowrite = Some(true)` / `Some(false)` resp.
    nowrite_strict: FxHashMap<CopyKey, u32>,
    nowrite_relaxed: FxHashMap<CopyKey, u32>,
    /// Copies proving each contract.
    nnret: FxHashMap<CopyKey, u32>,
    willreturn: FxHashMap<CopyKey, u32>,
    nounwind: FxHashMap<CopyKey, u32>,
    /// Per-copy capture summaries, merged param by param (`CapSum::merge`).
    capsum: FxHashMap<CopyKey, Vec<crate::nocapture::CapSum>>,
    /// Union of per-copy writefx dirty masks (`u64::MAX` poison for a copy
    /// without a summary: a param any copy may write is dirty).
    writefx: FxHashMap<CopyKey, u64>,
    /// `PLIRON_XDEDUP`: candidate symbols that survived stage A as live
    /// bodies (not in `dead_fns` or `dead_unopt`) in this CGU.
    xdedup_live: FxHashSet<String>,
    /// `PLIRON_XDEDUP`: canonical signature hash of each `xdedup_live` symbol
    /// at the end of stage A, verified identical across all surviving holders.
    xdedup_sigs: FxHashMap<String, u64>,
}

/// Process-global callee-contract facts merged across codegen units
/// (`State::share_facts` / `facts_publish` + `facts_adopt`). A call to a
/// bodiless symbol binds whichever copy the linker picks; since contract
/// facts are semantic properties of the function *under the caller's
/// signature*, a fact is only shared once *every* emitted type-matching
/// copy seen so far agrees (`copies` vs per-fact counts, intersection
/// for `nocapture`). `Import` declarations never contribute;
/// `Preemptible` bodies that were excluded from inference (non-ODR)
/// count as copies but bring no facts, which poisons their symbol's
/// merge — conservative by construction.
///
/// Contributions are kept per participant ordinal so an adopting CGU
/// sees exactly the CGUs that preceded it in submission order — the
/// same set serial codegen gives it — regardless of which worker
/// finished first.
#[derive(Default)]
struct GlobalFacts {
    /// Participant ordinal -> that CGU's published facts.
    by_ord: std::collections::BTreeMap<u32, CguFacts>,
    /// Next ordinal for the serial path (`share_facts`).
    next_ord: u32,
    /// Publishes since the last reset (`PLIRON_TEST_SHIM_LATE` waits on it).
    publishes: u64,
    /// The crate-wide capture solve over every ordinal's summaries
    /// (`PLIRON_NOCAPSUM`): computed once, by the first `facts_adopt_all`,
    /// which runs behind the LTO barrier with every CGU published.
    capsolved: Option<FxHashMap<CopyKey, FxHashSet<u32>>>,
}

impl CguFacts {
    fn publish(&mut self, ctx: &Context, sym: &str, ty: TypeHandle, st: &State, nounwind: bool) {
        let key = (sym.to_string(), ty.disp(ctx).to_string());
        *self.copies.entry(key.clone()).or_default() += 1;
        // A copy without a summary (no nocapture run) captures every param.
        let sum = st.capsum.get(sym).cloned().unwrap_or_default();
        match self.capsum.get_mut(&key) {
            Some(have) => crate::nocapture::CapSum::merge(have, &sum),
            None => {
                self.capsum.insert(key.clone(), sum);
            }
        }
        let nc = self
            .nocapture
            .entry(key.clone())
            .or_insert_with(|| st.nocapture.get(sym).cloned().unwrap_or_default());
        if let Some(v) = st.nocapture.get(sym) {
            nc.retain(|a| v.contains(a));
        } else {
            nc.clear();
        }
        // writefx: union of dirty masks; a copy with no summary poisons.
        *self.writefx.entry(key.clone()).or_insert(0) |= st.writefx.get(sym).copied().unwrap_or(u64::MAX);
        match st.nowrite.get(sym) {
            Some(true) => *self.nowrite_strict.entry(key.clone()).or_default() += 1,
            Some(false) => *self.nowrite_relaxed.entry(key.clone()).or_default() += 1,
            None => {}
        }
        if st.nnret.contains(sym) {
            *self.nnret.entry(key.clone()).or_default() += 1;
        }
        if st.willreturn.contains(sym) {
            *self.willreturn.entry(key.clone()).or_default() += 1;
        }
        if nounwind {
            *self.nounwind.entry(key).or_default() += 1;
        }
    }

    fn merge(&mut self, other: &CguFacts) {
        for (s, &c) in &other.copies {
            *self.copies.entry(s.clone()).or_default() += c;
        }
        for (s, v) in &other.nocapture {
            self.nocapture
                .entry(s.clone())
                .or_insert_with(|| v.clone())
                .retain(|a| v.contains(a));
        }
        for (s, v) in &other.capsum {
            match self.capsum.get_mut(s) {
                Some(have) => crate::nocapture::CapSum::merge(have, v),
                None => {
                    self.capsum.insert(s.clone(), v.clone());
                }
            }
        }
        for (s, &m) in &other.writefx {
            *self.writefx.entry(s.clone()).or_insert(0) |= m;
        }
        self.xdedup_live.extend(other.xdedup_live.iter().cloned());
        for (s, &sig) in &other.xdedup_sigs {
            self.xdedup_sigs.entry(s.clone()).or_insert(sig);
        }
        for (m, o) in [
            (&mut self.nowrite_strict, &other.nowrite_strict),
            (&mut self.nowrite_relaxed, &other.nowrite_relaxed),
            (&mut self.nnret, &other.nnret),
            (&mut self.willreturn, &other.willreturn),
            (&mut self.nounwind, &other.nounwind),
        ] {
            for (s, &c) in o {
                *m.entry(s.clone()).or_default() += c;
            }
        }
    }

    fn nowrite(&self, key: &CopyKey) -> Option<bool> {
        let n = *self.copies.get(key)?;
        let strict = self.nowrite_strict.get(key).copied().unwrap_or(0);
        let relaxed = self.nowrite_relaxed.get(key).copied().unwrap_or(0);
        if strict == n {
            Some(true)
        } else if strict + relaxed == n {
            Some(false)
        } else {
            None
        }
    }

    fn proven(
        map: &FxHashMap<CopyKey, u32>,
        copies: &FxHashMap<CopyKey, u32>,
        key: &CopyKey,
    ) -> bool {
        match (map.get(key), copies.get(key)) {
            (Some(&c), Some(&n)) => c == n,
            _ => false,
        }
    }
}

static GLOBAL_FACTS: std::sync::LazyLock<std::sync::Mutex<GlobalFacts>> =
    std::sync::LazyLock::new(Default::default);

/// Clear the cross-CGU fact table — called once per `codegen_crate` so
/// per-crate ordinals never collide with a previous crate's leftovers
/// (a rustc process normally compiles one crate; this keeps embedded
/// drivers correct too).
// r[impl par.det.fresh]
pub fn reset_facts() {
    *GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner()) = GlobalFacts::default();
}

impl State {
    /// Serial-codegen form of the xfacts merge: publish under a fresh
    /// ordinal, then adopt every earlier ordinal — the prefix semantics
    /// the parallel path reproduces with explicit ordinals.
    pub fn share_facts(&mut self, ctx: &mut Context) {
        let mut g = GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner());
        let ord = g.next_ord;
        g.next_ord += 1;
        drop(g);
        self.facts_publish(ctx, ord);
        self.facts_adopt(ctx, ord);
    }

    /// Publish this CGU's emitted bodies to [`GLOBAL_FACTS`] under
    /// participant ordinal `ord`.
    // r[impl par.facts.publish]
    pub fn facts_publish(&mut self, ctx: &Context, ord: u32) {
        let cf = self.facts_build(ctx);
        let mut g = GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner());
        g.by_ord.insert(ord, cf);
        g.publishes += 1;
    }

    /// How many publishes the facts table took since its last reset.
    pub fn facts_publishes() -> u64 {
        GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner()).publishes
    }

    /// Canonical hash of the ABI-relevant parts of `FuncInfo` for
    /// `PLIRON_XDEDUP` freeze verification.
    pub fn xdedup_sig_hash(ctx: &Context, f: &FuncInfo) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        f.ty.disp(ctx).to_string().hash(&mut h);
        let ext_tag = |e: ArgExt| -> (u8, u32) {
            match e {
                ArgExt::None => (0, 0),
                ArgExt::Zext => (1, 0),
                ArgExt::Sext => (2, 0),
                ArgExt::SRet => (3, 0),
                ArgExt::ByVal(n) => (4, n),
            }
        };
        f.exts.params.len().hash(&mut h);
        for &p in &f.exts.params {
            ext_tag(p).hash(&mut h);
        }
        ext_tag(f.exts.ret).hash(&mut h);
        f.exts.sret_size.hash(&mut h);
        f.tail_cc.hash(&mut h);
        h.finish()
    }

    /// Snapshot `xdedup_cands` signatures before `iropt_head` runs so
    /// `facts_build` can assert no stage-A pass mutated a candidate's ABI.
    pub fn record_xdedup_pre_sigs(&mut self, ctx: &Context) {
        if self.xdedup_cands.is_empty() {
            return;
        }
        self.xdedup_pre_sig = Default::default();
        for sym in self.xdedup_cands.keys() {
            if let Some(f) = self.funcs.get(sym.as_str())
                && crate::has_body(ctx, f.op)
            {
                self.xdedup_pre_sig
                    .insert(sym.clone(), Self::xdedup_sig_hash(ctx, f));
            }
        }
    }

    /// True when `sym` is an `xdedup` candidate that survived stage A as a
    /// live (non-`dead_fns`, non-`dead_unopt`) body in this CGU.
    fn xdedup_live_one(&self, ctx: &Context, sym: &str, f: &FuncInfo) -> bool {
        self.xdedup_cands.contains_key(sym)
            && crate::has_body(ctx, f.op)
            && !self.dead_fns.contains(sym)
            && !self.dead_unopt.contains(sym)
    }

    /// Snapshot of every participant ordinal's published `PLIRON_XDEDUP`
    /// survival set and signature hashes, for the end-of-crate verifier.
    pub fn xdedup_published_facts(
        &self,
    ) -> std::collections::BTreeMap<u32, (FxHashSet<String>, FxHashMap<String, u64>)> {
        let _ = self;
        Self::xdedup_published_facts_global()
    }

    pub fn xdedup_published_facts_global()
    -> std::collections::BTreeMap<u32, (FxHashSet<String>, FxHashMap<String, u64>)> {
        let g = GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner());
        g.by_ord
            .iter()
            .map(|(&ord, cf)| (ord, (cf.xdedup_live.clone(), cf.xdedup_sigs.clone())))
            .collect()
    }

    /// The facts [`State::facts_publish`] would publish for this CGU.
    fn facts_build(&self, ctx: &Context) -> CguFacts {
        let filt = pliron_cfg::env_get("PLIRON_STATS_XCGU").unwrap_or("");
        let mut cf = CguFacts::default();
        let mut exported = 0usize;
        for (sym, f) in self.funcs.iter() {
            if f.linkage == Linkage::Import || !crate::has_body(ctx, f.op) {
                continue;
            }
            exported += 1;
            cf.publish(ctx, sym, f.ty, self, f.nounwind);
            if self.xdedup_live_one(ctx, sym, f) {
                let sig = Self::xdedup_sig_hash(ctx, f);
                if let Some(&pre) = self.xdedup_pre_sig.get(sym.as_str()) {
                    assert_eq!(
                        sig, pre,
                        "PLIRON_XDEDUP: stage A altered ABI of candidate {sym} in {}",
                        self.cgu
                    );
                }
                cf.xdedup_live.insert(sym.clone());
                cf.xdedup_sigs.insert(sym.clone(), sig);
            }
            if !filt.is_empty() && sym.contains(&filt) {
                tracing::info!(target: "pliron::stats",
                    "xfacts {} publish {sym}", self.cgu);
            }
        }
        if pliron_cfg::env_set("PLIRON_MEM_MARK") {
            let maps = [cf.copies.len(), cf.nocapture.len(), cf.nowrite_strict.len(), cf.nowrite_relaxed.len(), cf.nnret.len(), cf.willreturn.len(), cf.nounwind.len()];
            let kb: usize = cf.copies.keys().map(|(a, b)| a.len() + b.len()).sum();
            pliron_cfg::mark(&format!("facts {} exported={exported} entries={maps:?} copy-key-bytes={kb}", self.cgu));
        }
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats",
                "xfacts {}: published {exported}", self.cgu);
        }
        cf
    }

    /// Adopt merged contract facts for symbols this CGU only declares —
    /// a foreign call binds an emitted copy the fact was computed on, so
    /// the shared fact describes the bound code. Local results always
    /// win: import only fills `funcs` entries without a body. The merge
    /// covers exactly participant ordinals `< ord` — under the parallel
    /// scheduler the caller parks until that prefix is complete, giving
    /// the same adopt set serial codegen produces.
    // r[impl par.facts.prefix]
    pub fn facts_adopt(&mut self, ctx: &mut Context, ord: u32) {
        self.facts_adopt_from(ctx, 0, ord, false);
    }

    /// [`State::facts_adopt_since`] that also returns
    /// [`State::adopt_digest_since`] of what it read, from the very merge
    /// it adopted (the CGU tier compares it with the digest in key B).
    pub fn facts_adopt_digest(&mut self, ctx: &mut Context, lo: u32, ord: u32) -> Vec<u8> {
        let queries = self.adopt_queries(ctx);
        self.facts_adopt_from(ctx, lo, ord, false).digest(&queries)
    }

    /// [`State::facts_adopt`] over ordinals `lo..ord` only. The chunked
    /// path (`finish_module_chunk`) numbers its chunks from 1 and adopts
    /// from 1: the allocator shim publishes ordinal 0 from a pool worker
    /// at a time no chunk waits for.
    pub fn facts_adopt_since(&mut self, ctx: &mut Context, lo: u32, ord: u32) {
        self.facts_adopt_from(ctx, lo, ord, false);
    }

    /// `PLIRON_XFACTS_ALL` (two-phase facts): adopt from every other
    /// participant, not just the lower ordinals. Only deterministic once
    /// every CGU has published — the caller runs it behind rustc's
    /// thin-local LTO barrier, after every module's `optimize`.
    pub fn facts_adopt_all(&mut self, ctx: &mut Context, ord: u32) {
        self.facts_adopt_from(ctx, 0, ord, true);
    }

    // r[impl par.facts.agree]
    fn facts_adopt_from(&mut self, ctx: &mut Context, lo: u32, ord: u32, all: bool) -> CguFacts {
        self.facts_adopted = true;
        let filt = pliron_cfg::env_get("PLIRON_STATS_XCGU").unwrap_or("");
        let mut g = CguFacts::default();
        let mut solved: Option<FxHashMap<CopyKey, FxHashSet<u32>>> = None;
        {
            let mut global = GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner());
            for (&o, cf) in global.by_ord.iter() {
                if (lo..ord).contains(&o) || (all && o != ord) {
                    g.merge(cf);
                }
            }
            // r[impl par.facts.capsum]
            if all && pliron_cfg::env_is("PLIRON_NOCAPSUM", "1") {
                if global.capsolved.is_none() {
                    let mut every = CguFacts::default();
                    for cf in global.by_ord.values() {
                        every.merge(cf);
                    }
                    global.capsolved = Some(crate::nocapture::solve_capsum(&every.capsum));
                }
                solved = global.capsolved.clone();
            }
        }
        // `PLIRON_XDEDUP`: apply surviving-copy election using the exact same
        // merged facts `g` that adopt reads and key B digests. Runs ahead of
        // the adopt loop so any newly erased non-owner immediately adopts
        // contract facts from `g`.
        if !all && !self.xdedup_cands.is_empty() {
            let mut cands: Vec<(String, Option<String>)> = self
                .xdedup_cands
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            cands.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let wrong_elect = pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_XDEDUP_ELECT");
            let mut erased = 0usize;
            for (sym, alias_opt) in cands {
                let Some(f) = self.funcs.get(sym.as_str()) else {
                    continue;
                };
                if !self.xdedup_live_one(ctx, sym.as_str(), f) {
                    continue;
                }
                let my_sig = Self::xdedup_sig_hash(ctx, f);
                if let Some(&owner_sig) = g.xdedup_sigs.get(sym.as_str()) {
                    assert_eq!(
                        my_sig, owner_sig,
                        "PLIRON_XDEDUP: ABI mismatch for candidate {sym} in {} (local {my_sig:#x} != earlier {owner_sig:#x})",
                        self.cgu
                    );
                }
                let has_earlier_live = g.xdedup_live.contains(sym.as_str());
                let is_owner = if wrong_elect {
                    has_earlier_live
                } else {
                    !has_earlier_live
                };
                let fop = f.op;
                if is_owner {
                    if let Some(alias) = alias_opt {
                        self.aliases.push((alias, sym, false));
                    } else if let Some(f) = self.funcs.get_mut(sym.as_str()) {
                        f.linkage = Linkage::Hidden;
                    }
                } else {
                    crate::inline::erase_body(ctx, fop);
                    if let Some(f) = self.funcs.get_mut(sym.as_str()) {
                        f.linkage = Linkage::Import;
                    }
                    if let Some(alias) = alias_opt {
                        self.xdedup_import_alias.insert(sym, alias);
                    }
                    erased += 1;
                }
            }
            if erased > 0 {
                self.purge_dead(ctx);
            }
        }
        let mut imported = 0usize;
        for (sym, f) in self.funcs.iter_mut() {
            if crate::has_body(ctx, f.op) {
                continue;
            }
            // Only copies emitted under this decl's signature count: an
            // ABI-divergent copy's contract says nothing about the code
            // this call binds.
            let key = (sym.clone(), f.ty.disp(ctx).to_string());
            if !g.copies.contains_key(&key) {
                continue;
            }
            let mut hit = false;
            if let Some(v) = g.nocapture.get(&key) {
                self.nocapture.insert(sym.clone(), v.clone());
                hit = !v.is_empty();
            }
            // The crate-wide solve: what the copies keep once their own
            // cross-CGU callees are known. Both sets are sound; take both.
            if !filt.is_empty() && sym.contains(&filt) && solved.is_some() {
                tracing::info!(target: "pliron::stats", "xfacts {} capsum {sym}: solved {:?}, summary {:?}",
                    self.cgu, solved.as_ref().and_then(|s| s.get(&key)), g.capsum.get(&key));
            }
            // Nodes: `3i + d` is depth `d` of param `i` (`nocapture::CapNode`).
            if let Some(v) = solved.as_ref().and_then(|s| s.get(&key)) {
                let dn = crate::nocapture::DEPTHS;
                let mut e = self.nocapture.get(sym).cloned().unwrap_or_default();
                e.extend(v.iter().filter(|&&x| x % dn == 0).map(|&x| x / dn));
                hit |= !e.is_empty();
                self.nocapture.insert(sym.clone(), e);
                let mut d = self.freenodes.get(sym).cloned().unwrap_or_default();
                d.extend(v.iter().copied());
                self.freenodes.insert(sym.clone(), d);
            }
            if let Some(v) = g.nowrite(&key) {
                self.nowrite.insert(sym.clone(), v);
                hit = true;
            }
            if let Some(&m) = g.writefx.get(&key) {
                self.writefx.insert(sym.clone(), m);
                hit = true;
            }
            if CguFacts::proven(&g.nnret, &g.copies, &key) {
                self.nnret.insert(sym.clone());
                hit = true;
            }
            if CguFacts::proven(&g.willreturn, &g.copies, &key) {
                self.willreturn.insert(sym.clone());
                hit = true;
            }
            if CguFacts::proven(&g.nounwind, &g.copies, &key) {
                f.nounwind = true;
                hit = true;
            }
            if hit {
                imported += 1;
                if !filt.is_empty() && sym.contains(&filt) {
                    tracing::info!(target: "pliron::stats",
                        "xfacts {} import {sym}", self.cgu);
                }
            }
        }
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::stats",
                "xfacts {}: imported {imported}", self.cgu);
        }
        g
    }
}

// ---------------------------------------------------------------------
// The CGU tier (`PLIRON_CGUCACHE`, the backend's `cgucache.rs`): what a
// cached stage A publishes, and the part of the merged facts a stage B
// reads, both as canonical bytes (sorted, so equal facts are equal bytes).

/// Canonical byte writer for the facts encodings below.
struct FactW(Vec<u8>);

impl FactW {
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, v: &str) {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v.as_bytes());
    }
    fn key(&mut self, k: &CopyKey) {
        self.str(&k.0);
        self.str(&k.1);
    }
    fn set(&mut self, v: &FxHashSet<u32>) {
        let mut e: Vec<u32> = v.iter().copied().collect();
        e.sort_unstable();
        self.u32(e.len() as u32);
        for x in e {
            self.u32(x);
        }
    }
    fn capsum(&mut self, v: &[crate::nocapture::CapSum]) {
        self.u32(v.len() as u32);
        for c in v {
            match c {
                crate::nocapture::CapSum::Captured => self.0.push(0),
                crate::nocapture::CapSum::Deps(d) => {
                    self.0.push(1);
                    self.u32(d.len() as u32);
                    for (a, b, n) in d {
                        self.str(a);
                        self.str(b);
                        self.u32(*n);
                    }
                }
            }
        }
    }
    fn map<V>(&mut self, m: &FxHashMap<CopyKey, V>, mut f: impl FnMut(&mut Self, &V)) {
        let mut e: Vec<(&CopyKey, &V)> = m.iter().collect();
        e.sort_unstable_by(|a, b| a.0.cmp(b.0));
        self.u32(e.len() as u32);
        for (k, v) in e {
            self.key(k);
            f(self, v);
        }
    }
}

/// Reader for [`FactW`]'s output; `None` on any malformed input.
struct FactR<'a>(&'a [u8]);

impl FactR<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn key(&mut self) -> Option<CopyKey> {
        Some((self.str()?, self.str()?))
    }
    fn set(&mut self) -> Option<FxHashSet<u32>> {
        let n = self.u32()?;
        (0..n).map(|_| self.u32()).collect()
    }
    fn capsum(&mut self) -> Option<Vec<crate::nocapture::CapSum>> {
        let n = self.u32()?;
        let mut v = Vec::with_capacity(n as usize);
        for _ in 0..n {
            v.push(match self.u8()? {
                0 => crate::nocapture::CapSum::Captured,
                1 => {
                    let m = self.u32()?;
                    let mut d = Vec::with_capacity(m as usize);
                    for _ in 0..m {
                        d.push((self.str()?, self.str()?, self.u32()?));
                    }
                    crate::nocapture::CapSum::Deps(d)
                }
                _ => return None,
            });
        }
        Some(v)
    }
    fn map<V>(&mut self, mut f: impl FnMut(&mut Self) -> Option<V>) -> Option<FxHashMap<CopyKey, V>> {
        let n = self.u32()?;
        let mut m = FxHashMap::default();
        for _ in 0..n {
            let k = self.key()?;
            let v = f(self)?;
            m.insert(k, v);
        }
        Some(m)
    }
}

impl CguFacts {
    fn encode(&self) -> Vec<u8> {
        let mut w = FactW(Vec::new());
        w.map(&self.copies, |w, v| w.u32(*v));
        w.map(&self.nocapture, |w, v| w.set(v));
        w.map(&self.nowrite_strict, |w, v| w.u32(*v));
        w.map(&self.nowrite_relaxed, |w, v| w.u32(*v));
        w.map(&self.nnret, |w, v| w.u32(*v));
        w.map(&self.willreturn, |w, v| w.u32(*v));
        w.map(&self.nounwind, |w, v| w.u32(*v));
        w.map(&self.capsum, |w, v| w.capsum(v));
        w.map(&self.writefx, |w, v| w.u64(*v));
        let mut xdl: Vec<&String> = self.xdedup_live.iter().collect();
        xdl.sort_unstable();
        w.u32(xdl.len() as u32);
        for s in xdl {
            w.str(s);
        }
        let mut xds: Vec<(&String, &u64)> = self.xdedup_sigs.iter().collect();
        xds.sort_unstable_by(|a, b| a.0.cmp(b.0));
        w.u32(xds.len() as u32);
        for (s, &sig) in xds {
            w.str(s);
            w.u64(sig);
        }
        w.0
    }

    fn decode(b: &[u8]) -> Option<Self> {
        let mut r = FactR(b);
        let cf = CguFacts {
            copies: r.map(|r| r.u32())?,
            nocapture: r.map(|r| r.set())?,
            nowrite_strict: r.map(|r| r.u32())?,
            nowrite_relaxed: r.map(|r| r.u32())?,
            nnret: r.map(|r| r.u32())?,
            willreturn: r.map(|r| r.u32())?,
            nounwind: r.map(|r| r.u32())?,
            capsum: r.map(|r| r.capsum())?,
            writefx: r.map(|r| r.u64())?,
            xdedup_live: {
                let n = r.u32()?;
                (0..n).map(|_| r.str()).collect::<Option<FxHashSet<String>>>()?
            },
            xdedup_sigs: {
                let n = r.u32()?;
                let mut m = FxHashMap::default();
                for _ in 0..n {
                    m.insert(r.str()?, r.u64()?);
                }
                m
            },
        };
        r.0.is_empty().then_some(cf)
    }
}

impl State {
    /// What [`State::facts_publish`] would publish now, as canonical bytes
    /// (the CGU tier stores them with a cached stage A).
    pub fn facts_bytes(&self, ctx: &Context) -> Vec<u8> {
        self.facts_build(ctx).encode()
    }

    /// Publish stored [`State::facts_bytes`] under `ord` (a cached stage A
    /// that ran no IR pass). False, publishing nothing, if they do not
    /// decode.
    pub fn facts_publish_bytes(bytes: &[u8], ord: u32) -> bool {
        let Some(cf) = CguFacts::decode(bytes) else {
            return false;
        };
        let mut g = GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner());
        g.by_ord.insert(ord, cf);
        g.publishes += 1;
        true
    }

    /// The keys [`State::facts_adopt`] looks up: each bodiless function's
    /// `(symbol, type as this CGU declares it)`, in `funcs` order, plus any
    /// live `PLIRON_XDEDUP` candidate (which stage B may erase to an import
    /// and therefore needs both its earlier survival bit and contract facts).
    pub fn adopt_queries(&self, ctx: &Context) -> Vec<(String, String)> {
        self.funcs
            .iter()
            .filter(|(sym, f)| !crate::has_body(ctx, f.op) || self.xdedup_live_one(ctx, sym, f))
            .map(|(sym, f)| (sym.clone(), f.ty.disp(ctx).to_string()))
            .collect()
    }

    /// Canonical bytes of everything [`State::facts_adopt`] (not `_all`)
    /// at `ord` reads from the merged facts for `queries`: adopt writes
    /// to the State a function of these and of the State it starts from.
    /// Call only once the ordinals adopt waits for have published.
    pub fn adopt_digest(queries: &[(String, String)], ord: u32) -> Vec<u8> {
        Self::adopt_digest_since(queries, 0, ord)
    }

    /// [`State::adopt_digest`] for [`State::facts_adopt_since`].
    pub fn adopt_digest_since(queries: &[(String, String)], lo: u32, ord: u32) -> Vec<u8> {
        let mut g = CguFacts::default();
        {
            let global = GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner());
            for (_, cf) in global.by_ord.range(lo..ord.max(lo)) {
                g.merge(cf);
            }
        }
        g.digest(queries)
    }
}

impl State {
    /// Attribution (`PLIRON_CGUCACHE_PARTS=1`): per queried key of
    /// [`State::adopt_digest_since`], a hash of its part of the digest and
    /// the ordinals whose published facts name it.
    pub fn adopt_digest_parts(queries: &[(String, String)], lo: u32, ord: u32) -> Vec<(u64, Vec<u32>)> {
        let global = GLOBAL_FACTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut g = CguFacts::default();
        for (_, cf) in global.by_ord.range(lo..ord.max(lo)) {
            g.merge(cf);
        }
        queries
            .iter()
            .map(|q| {
                let d = g.digest(std::slice::from_ref(q));
                let h = d.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3));
                let from = global
                    .by_ord
                    .range(lo..ord.max(lo))
                    .filter(|(_, cf)| cf.copies.contains_key(q))
                    .map(|(&o, _)| o)
                    .collect();
                (h, from)
            })
            .collect()
    }
}

impl CguFacts {
    /// [`State::adopt_digest`] over already merged facts: per queried key,
    /// each value `facts_adopt_from` (not `all`) reads.
    fn digest(&self, queries: &[(String, String)]) -> Vec<u8> {
        let g = self;
        let mut w = FactW(Vec::new());
        w.u32(queries.len() as u32);
        for key in queries {
            w.key(key);
            if !pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_XDEDUP_NODIGEST") {
                w.0.push(g.xdedup_live.contains(&key.0) as u8);
            }
            if !g.copies.contains_key(key) {
                w.0.push(0);
                continue;
            }
            w.0.push(1);
            match g.nocapture.get(key) {
                Some(v) => {
                    w.0.push(1);
                    w.set(v);
                }
                None => w.0.push(0),
            }
            w.0.push(match g.nowrite(key) {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            });
            match g.writefx.get(key) {
                Some(&m) => {
                    w.0.push(1);
                    w.u64(m);
                }
                None => w.0.push(0),
            }
            w.0.push(CguFacts::proven(&g.nnret, &g.copies, key) as u8);
            w.0.push(CguFacts::proven(&g.willreturn, &g.copies, key) as u8);
            w.0.push(CguFacts::proven(&g.nounwind, &g.copies, key) as u8);
        }
        w.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ck(s: &str) -> CopyKey {
        (s.to_string(), "fn(ptr) -> i32".to_string())
    }

    fn sample(order: bool) -> CguFacts {
        let mut f = CguFacts::default();
        let mut keys = vec![ck("a"), ck("b"), ck("c")];
        if order {
            keys.reverse();
        }
        for (i, k) in keys.iter().enumerate() {
            let n = if order { 2 - i as u32 } else { i as u32 };
            f.copies.insert(k.clone(), n + 1);
            f.nocapture.insert(k.clone(), if order { [2, 0].into_iter().collect() } else { [0, 2].into_iter().collect() });
            f.nowrite_strict.insert(k.clone(), n);
            f.nounwind.insert(k.clone(), 1);
            f.writefx.insert(k.clone(), 0xf0 | n as u64);
            f.capsum.insert(
                k.clone(),
                vec![
                    crate::nocapture::CapSum::Captured,
                    crate::nocapture::CapSum::Deps(vec![("x".into(), "y".into(), n)]),
                ],
            );
        }
        f
    }

    // The CGU tier stores facts as bytes and keys on them: equal facts
    // must be equal bytes whatever the hash maps' insertion order, and the
    // bytes must decode back to the same facts.
    #[test]
    fn cgu_facts_encoding_is_canonical_and_round_trips() {
        let a = sample(false).encode();
        let b = sample(true).encode();
        assert_eq!(a, b);
        let d = CguFacts::decode(&a).expect("decodes");
        assert_eq!(d.encode(), a);
        assert!(CguFacts::decode(&a[..a.len() - 1]).is_none());
        let mut t = a.clone();
        t.push(0);
        assert!(CguFacts::decode(&t).is_none());
    }

    // The adopt digest is key B's view of the merged facts: every value
    // `facts_adopt_from` reads for a queried key changes it, and facts
    // about keys nobody queries do not.
    #[test]
    fn adopt_digest_sees_every_adopted_fact_of_queried_keys_only() {
        let q = vec![ck("a"), ck("b")];
        let base = sample(false);
        let d0 = base.digest(&q);
        assert_eq!(d0, sample(true).digest(&q));
        let edits: Vec<(&str, Box<dyn Fn(&mut CguFacts)>)> = vec![
            ("copies", Box::new(|f| *f.copies.get_mut(&ck("a")).unwrap() += 1)),
            ("nocapture", Box::new(|f| {
                f.nocapture.get_mut(&ck("a")).unwrap().insert(1);
            })),
            ("nowrite_strict", Box::new(|f| *f.nowrite_strict.get_mut(&ck("b")).unwrap() += 1)),
            ("nowrite_relaxed", Box::new(|f| {
                f.nowrite_relaxed.insert(ck("a"), 1);
            })),
            ("nnret", Box::new(|f| {
                f.nnret.insert(ck("a"), 1);
            })),
            ("willreturn", Box::new(|f| {
                f.willreturn.insert(ck("b"), 2);
            })),
            ("nounwind", Box::new(|f| {
                f.nounwind.remove(&ck("a"));
            })),
            ("writefx", Box::new(|f| *f.writefx.get_mut(&ck("a")).unwrap() ^= 1)),
            ("xdedup_live", Box::new(|f| {
                f.xdedup_live.insert("a".to_string());
            })),
        ];
        for (what, e) in &edits {
            let mut f = sample(false);
            e(&mut f);
            assert_ne!(f.digest(&q), d0, "{what} of a queried key must change the digest");
        }
        let mut f = sample(false);
        *f.copies.get_mut(&ck("c")).unwrap() += 5;
        f.nounwind.remove(&ck("c"));
        f.writefx.insert(ck("c"), 7);
        f.xdedup_live.insert("c".to_string());
        assert_eq!(f.digest(&q), d0, "an unqueried key must not change the digest");
    }
    use pliron::builtin::op_interfaces::SymbolOpInterface;
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::op::Op;
    use pliron::parsable::parse_from_str;

    /// Populate `st.funcs` from a parsed module the way `cgupool` does.
    fn state_with(ctx: &mut Context, input: &str) -> State {
        let op =
            parse_from_str(spaced(Operation::top_level_parser()), ctx, input).expect("parse");
        let mop = Operation::get_op::<ModuleOp>(op, ctx).unwrap();
        let mut st = State::default();
        for fop in crate::inline::blocks(ctx, mop.get_operation())
            .into_iter()
            .flat_map(|b| crate::inline::ops(ctx, b))
        {
            let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else {
                continue;
            };
            let sym = f.get_symbol_name(ctx).to_string();
            st.ident_to_sym.insert(sym.clone(), sym.clone());
            st.funcs.insert(
                sym,
                FuncInfo {
                    op: fop,
                    ty: f.get_type(ctx).into(),
                    linkage: Linkage::Local,
                    exts: Exts::default(),
                    no_inline: false,
                    always_inline: false,
                    inline_hint: false,
                    cold: false,
                    nounwind: false,
                    odr: false,
                    sret_ty: None,
                    frozen: Vec::new(),
                    noalias: Vec::new(),
                    nonnull: Vec::new(),
                    ret_nonnull: 0,
                    nparams: 1,
                    tail_cc: false,
                    target_features: 0,
                },
            );
        }
        st
    }

    /// `sret2reg` can emit two copies of one symbol with different
    /// contracts: an internal reg-return copy that is legitimately
    /// `nowrite` (it returns the aggregate) and the sret copy a decl-only
    /// call binds, which writes through its hidden out-pointer. A decl
    /// adopting the reg-return copy's fact lets `callgvn` erase a call
    /// that stores through the sret argument — observed as a stage2
    /// `Sender::release` SIGSEGV. Facts must not cross a type boundary.
    // r[verify par.facts.agree]
    #[test]
    fn xfacts_ignore_type_divergent_copies() {
        reset_facts();
        let ctx = &mut Context::new();

        // CGU A: sret2reg'd copy — returns the result, writes nothing.
        let mut a = state_with(
            ctx,
            r#"
            builtin.module @m {
            ^b():
              llvm.func @f: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {
              ^e(x: builtin.integer i32):
                llvm.return x
              }
            }
            "#,
        );
        a.nowrite.insert("f".to_string(), true);
        a.facts_publish(ctx, 0);

        // CGU C: decl-only sret-form contract (first arg is the
        // out-pointer) — adopts before CGU B's sret copy publishes.
        let mut c = state_with(
            ctx,
            r#"
            builtin.module @m {
            ^b():
              llvm.func @f: llvm.func <llvm.void(llvm.ptr (0), builtin.integer i32) variadic = false> []
            }
            "#,
        );
        c.facts_publish(ctx, 1);
        c.facts_adopt(ctx, 1);
        assert_ne!(
            c.nowrite.get("f"),
            Some(&true),
            "sret-contract decl adopted nowrite from a reg-return copy"
        );

        // CGU B: the sret copy a decl-only call actually binds — writes
        // through arg0, so `nowrite` stays unset. Publishing it late must
        // not let an earlier adopter's fact stand either.
        let mut b = state_with(
            ctx,
            r#"
            builtin.module @m {
            ^b():
              llvm.func @f: llvm.func <llvm.void(llvm.ptr (0), builtin.integer i32) variadic = false> [] {
              ^e(p: llvm.ptr (0), x: builtin.integer i32):
                llvm.store *p <- x ;
                llvm.return
              }
            }
            "#,
        );
        b.facts_publish(ctx, 2);
        reset_facts();
    }

    #[test]
    fn target_feature_closure_and_inline_guard() {
        let avx2 = tf::mask_for_name("avx2");
        assert_ne!(avx2 & tf::AVX2, 0);
        assert_ne!(avx2 & tf::AVX, 0);
        assert_ne!(avx2 & tf::SSE42, 0);
        assert_ne!(avx2 & tf::SSE41, 0);
        assert_ne!(avx2 & tf::SSSE3, 0);
        assert_ne!(avx2 & tf::SSE3, 0);
        assert_eq!(avx2 & tf::OTHER, 0);

        let unknown = tf::mask_for_name("some_future_isa_ext");
        assert_eq!(unknown, tf::OTHER);

        // Baseline caller must not inline AVX2 or unknown-feature callees.
        assert!(tf::inline_ok(0, 0));
        assert!(!tf::inline_ok(0, avx2));
        assert!(!tf::inline_ok(0, unknown));
        assert!(!tf::inline_ok(unknown, unknown));
        // AVX2 caller may inline SSSE3 or AVX2 callees, but not FMA.
        assert!(tf::inline_ok(avx2, tf::mask_for_name("ssse3")));
        assert!(tf::inline_ok(avx2, avx2));
        assert!(!tf::inline_ok(avx2, tf::mask_for_name("fma")));

        let flags = tf::clif_flags(avx2 | tf::mask_for_name("popcnt"), true, false, true);
        assert!(flags.contains(&"has_avx2"));
        assert!(flags.contains(&"has_ssse3"));
        assert!(flags.contains(&"has_popcnt"));
        let flags_novex = tf::clif_flags(avx2, true, false, false);
        assert!(!flags_novex.contains(&"has_avx2"));
        assert!(flags_novex.contains(&"has_sse42"));
        assert_eq!(tf::isa_key(avx2 | tf::OTHER, true, false, true), avx2);
        assert_eq!(tf::isa_key(avx2, true, false, false) & tf::AVX2, 0);
    }

    #[test]
    fn colmap_compact_matches_dense() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        struct K {
            ord: usize,
            ver: u32,
        }
        impl pliron::cols::ColKey for K {
            fn ord(&self) -> usize {
                self.ord
            }
        }
        let mut dense = ColMap::new_dense();
        let mut compact = ColMap::new_compact();

        for &(ord, ver, val) in &[
            (500_000usize, 1u32, 10i32),
            (3, 1, 20),
            (1_000_000, 1, 30),
            (42, 1, 40),
        ] {
            let k = K { ord, ver };
            assert_eq!(dense.insert(k, val), compact.insert(k, val));
        }
        assert!(compact.mem_bytes().0 <= 64, "compact idx should be tiny: {:?}", compact.mem_bytes());
        assert!(dense.mem_bytes().0 > 1_000_000, "dense idx spans max ord: {:?}", dense.mem_bytes());
        assert_eq!(dense.iter().collect::<Vec<_>>(), compact.iter().collect::<Vec<_>>());

        let stale = K { ord: 42, ver: 2 };
        assert_eq!(dense.get(stale), compact.get(stale));
        assert_eq!(dense.remove(stale), compact.remove(stale));
        assert_eq!(dense.insert(stale, 99), compact.insert(stale, 99));
        assert_eq!(compact.get(K { ord: 42, ver: 1 }), None);
        assert_eq!(compact.get(stale), Some(&99));
        assert_eq!(dense.insert(stale, 100), compact.insert(stale, 100));

        for i in 0..2000usize {
            let k = K { ord: i * 17 + 5, ver: 1 };
            assert_eq!(dense.insert(k, i as i32), compact.insert(k, i as i32));
        }
        for i in (0..2000usize).step_by(2) {
            let k = K { ord: i * 17 + 5, ver: 1 };
            assert_eq!(dense.remove(k), compact.remove(k));
            assert_eq!(dense.get(k), compact.get(k));
        }
        for i in (1..2000usize).step_by(2) {
            let k = K { ord: i * 17 + 5, ver: 1 };
            assert_eq!(dense.get(k), compact.get(k));
        }
        assert_eq!(dense.iter().collect::<Vec<_>>(), compact.iter().collect::<Vec<_>>());

        dense.retain(|k| k.ord < 1000);
        compact.retain(|k| k.ord < 1000);
        assert_eq!(dense.iter().collect::<Vec<_>>(), compact.iter().collect::<Vec<_>>());
        assert!(compact.mem_bytes().0 <= 1024, "retain should shrink idx: {:?}", compact.mem_bytes());

        // Drain completely.
        dense.retain(|_| false);
        compact.retain(|_| false);
        assert!(compact.is_empty());
        assert_eq!(compact.mem_bytes().0, 0);
        assert_eq!(compact.get(K { ord: 42, ver: 2 }), None);
    }

    #[test]
    fn compact_loc_operation_and_block_roundtrip() {
        use pliron::basic_block::BasicBlock;
        use pliron::location::{Located, Location};
        use pliron::op::Op;
        use pliron::operation::Operation;

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<Operation>(), 64);
            assert_eq!(std::mem::size_of::<BasicBlock>(), 96);
        }

        let mut ctx = Context::default();
        let blk = BasicBlock::new(&mut ctx, None, vec![]);
        let op = pliron::builtin::ops::ModuleOp::new(&mut ctx, "m".try_into().unwrap()).get_operation();

        let locs = [
            Location::Unknown,
            Location::Dbg(0),
            Location::Dbg(1),
            Location::Dbg(0x7fff_ffff),
            Location::Dbg(0x8000_0000),
            Location::Dbg(u32::MAX),
            Location::Named {
                name: "test".to_string(),
                child_loc: Box::new(Location::Dbg(7)),
            },
        ];
        for loc in &locs {
            blk.deref_mut(&ctx).set_loc(loc.clone());
            assert_eq!(&blk.deref(&ctx).loc(), loc);
            let expected_dbg = match loc {
                Location::Dbg(i) => *i,
                _ => 0,
            };

            op.deref_mut(&ctx).set_loc(loc.clone());
            assert_eq!(&op.deref(&ctx).loc(), loc);
            assert_eq!(op.deref(&ctx).dbg_loc(), expected_dbg);
        }
    }

    #[test]
    fn tf_simd128_inline_compat() {
        let m = tf::mask_for_name("simd128");
        assert_eq!(m, tf::SIMD128);
        assert_eq!(m & tf::OTHER, 0);
        assert!(tf::inline_ok(tf::SIMD128, tf::SIMD128));
        assert!(tf::inline_ok(0, 0));
        assert!(!tf::inline_ok(0, tf::SIMD128));
        assert!(!tf::inline_ok(tf::OTHER, tf::OTHER));
    }
}
