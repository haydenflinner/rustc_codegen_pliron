//! Binary serialization and whole-program merging of pliron LLVM-dialect IR
//! for real cross-crate fat LTO (`-Clto`).
//!
//! Each CGU compiled with `bitcode_needed` encodes its pre-iropt `(Context,
//! ModuleOp, State)` into a compact postcard [`SerModule`] carried inside
//! [`crate::lto::LtoPayload`]. At `-Clto` link time, [`crate::lto::fat`]
//! decodes every pliron rlib/CGU module, calls [`merge_modules`] to combine
//! them into a single `(Context, ModuleOp, State)` with local-symbol
//! disambiguation, ODR deduplication, and non-exported symbol internalization,
//! then runs the full `pliron-ir-opt` + `abi::sret2reg` + `lower` pipeline
//! once over the merged program.

use std::collections::BTreeMap;
use std::sync::Arc;

use cranelift_codegen::isa::CallConv;
use cranelift_module::Linkage;
use pliron::attribute::{AttrInstId, AttrObj, AttributeDict, attr_get, attr_intern};
use pliron::basic_block::BasicBlock;
use pliron::builtin::attributes::{
    BoolAttr, DictAttr, FPBFloatAttr, FPDoubleAttr, FPHalfAttr, FPSingleAttr, GivenNamesAttr,
    IdentifierAttr, IntegerAttr, OperandSegmentSizesAttr, StringAttr, TypeAttr, UnitAttr, VecAttr,
};
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::type_interfaces::FunctionTypeInterface;
use pliron::builtin::types::{
    BF16Type, FP16Type, FP32Type, FP64Type, FunctionType, IntegerType, Signedness, UnitType,
};
use pliron::context::{Context, Ptr};
use pliron::identifier::Identifier;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::{ConcreteOpInfo, Op};
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed, TypedHandle};
use pliron::utils::apfloat::{BFloat, Double, Float, Half, Single};
use pliron::utils::apint::APInt;
use pliron::value::Value;
use pliron_ir_opt::state::{ArgExt, CallInfo, ConstVal, Exts, FuncInfo, GlobalInfo, State};
use pliron_ir_opt::types::FP128Type;
use pliron_ir_opt::xclone::call_callee_key;
use pliron_llvm::attributes::{
    AddressSpaceAttr, AlignmentAttr, AtomicOrderingAttr, AtomicRmwKindAttr, BytesAttr,
    CaseValuesAttr, FCmpPredicateAttr, FastmathFlags, FastmathFlagsAttr, GepIndexAttr,
    GepIndicesAttr, GepNoWrapFlags, GepNoWrapFlagsAttr, ICmpPredicateAttr,
    InsertExtractValueIndicesAttr, IntegerOverflowFlagsAttr, LinkageAttr, PoisonAttr,
    ShuffleVectorMaskAttr, SyncScopeAttr, UndefAttr, ZeroAttr,
};
use pliron_llvm::llvm_attrs::{LlvmAttrValue, LlvmAttributesAttr};
use pliron_llvm::ops::*;
use pliron_llvm::types::{
    ArrayType, FuncType, PointerType, StructLayout, StructType, VectorType, VectorTypeKind,
    VoidType,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

/// High bit of an encoded operand index marks a module-level constant shell.
const CONST_BIT: u32 = 1 << 31;

/// Magic prefix for streaming deflated [`SerModule`] payloads (`PLIRON_LTO_STREAM=1`).
/// Recognized by [`crate::lto::embedded_payload_with_ir`] so it skips double-compression.
pub const STREAM_MAGIC: &[u8; 8] = b"PLIRSTR\0";

struct StreamEncoder {
    comp: Option<Box<miniz_oxide::deflate::core::CompressorOxide>>,
    out: Vec<u8>,
    scratch: Vec<u8>,
}

impl StreamEncoder {
    fn new(level: Option<u8>) -> Self {
        let mut out = Vec::new();
        out.extend_from_slice(STREAM_MAGIC);
        let comp = level.map(|lvl| {
            let flags = miniz_oxide::deflate::core::create_comp_flags_from_zip_params(
                lvl.into(),
                0,
                0,
            );
            Box::new(miniz_oxide::deflate::core::CompressorOxide::new(flags))
        });
        // Byte flag: 1 = raw deflate, 0 = raw postcard.
        out.push(u8::from(comp.is_some()));
        Self {
            comp,
            out,
            scratch: Vec::new(),
        }
    }

    fn write_val<T: Serialize>(&mut self, v: &T) {
        let mut buf = std::mem::take(&mut self.scratch);
        buf.clear();
        buf = postcard::to_extend(v, buf).expect("stream encode LTO IR");
        if let Some(comp) = self.comp.as_mut() {
            let out = &mut self.out;
            let mut rest = buf.as_slice();
            while !rest.is_empty() {
                let (_status, consumed) = miniz_oxide::deflate::core::compress_to_output(
                    comp,
                    rest,
                    miniz_oxide::deflate::core::TDEFLFlush::None,
                    |chunk| {
                        out.extend_from_slice(chunk);
                        true
                    },
                );
                rest = &rest[consumed..];
            }
        } else {
            self.out.extend_from_slice(&buf);
        }
        self.scratch = buf;
    }

    fn finish(mut self) -> Vec<u8> {
        if let Some(comp) = self.comp.as_mut() {
            let out = &mut self.out;
            loop {
                let (status, _) = miniz_oxide::deflate::core::compress_to_output(
                    comp,
                    &[],
                    miniz_oxide::deflate::core::TDEFLFlush::Finish,
                    |chunk| {
                        out.extend_from_slice(chunk);
                        true
                    },
                );
                if status == miniz_oxide::deflate::core::TDEFLStatus::Done {
                    break;
                }
            }
        }
        self.out
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerModule {
    pub types: Vec<SerType>,
    pub attrs: Vec<SerAttr>,
    pub consts: Vec<(u32, SerConst)>,
    pub globals: Vec<SerGlobal>,
    pub funcs: Vec<SerFunc>,
    pub extern_bytes: Vec<(String, Vec<u8>)>,
    pub fn_align: Vec<(String, u64)>,
    pub eh_personality: String,
    pub panic_abort: bool,
    pub unopt: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum SerType {
    Void,
    Unit,
    Int(u32, u8), // width, signedness (0=Signless, 1=Signed, 2=Unsigned)
    F16,
    BF16,
    F32,
    F64,
    F128,
    Ptr(u32), // addrspace
    Array(u32, u64),
    Vector(u32, u32, bool), // elem, num, scalable
    StructUnnamed(Vec<u32>, bool),
    StructNamed(String, Option<(Vec<u32>, bool)>),
    Func(u32, Vec<u32>, bool),         // llvm.func (res, args, vararg)
    BuiltinFunc(Vec<u32>, Vec<u32>),   // builtin.function
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum SerConst {
    Bits(u128),
    Zero,
    Undef,
    Bytes(Vec<u8>),
    Agg(Vec<u32>),
    Sym { sym: String, off: i64 },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum SerAttr {
    Type(u32),
    Zero(u32),
    Undef(u32),
    Poison(u32),
    Vec(Vec<SerAttr>),
    Dict(Vec<(String, u32)>),
    LlvmAttrs(Vec<(String, SerLlvmAttrVal)>),
    Integer(u32, u128),
    CaseValues(Vec<(u32, u128)>),
    Identifier(String),
    CalleeSym(String), // `llvm_call_callee`: canonical symbol string
    String(String),
    Bool(bool),
    FPHalf(u16),
    FPBFloat(u16),
    FPSingle(u32),
    FPDouble(u64),
    Unit,
    OperandSegmentSizes(Vec<u32>),
    GivenNames(Vec<Option<String>>),
    IntOverflow(bool, bool),
    Fastmath(u8),
    GepNoWrap(u8),
    GepIndices(Vec<SerGepIndex>),
    InsertExtractIndices(Vec<u32>),
    Alignment(u32),
    AddressSpace(u32),
    Bytes(Vec<u8>),
    ShuffleMask(Vec<i32>),
    ICmpPred(u8),
    FCmpPred(u8),
    Linkage(u8),
    AtomicOrd(u8),
    AtomicRmwKind(u8),
    SyncScope(Option<Option<String>>), // None=System, Some(None)=SingleThread, Some(Some(s))=Named
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum SerLlvmAttrVal {
    Unit,
    Int(u64),
    Type(u32),
    Str(String),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum SerGepIndex {
    Constant(u32),
    OperandIdx(u32),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerLinkage {
    Import,
    Local,
    Hidden,
    Export,
    Preemptible,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub enum SerArgExt {
    None,
    Zext,
    Sext,
    SRet,
    ByVal(u32),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerExts {
    pub params: Vec<SerArgExt>,
    pub ret: SerArgExt,
    pub sret_size: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerGlobal {
    pub name: String,
    pub ty: u32,
    pub init: Option<u32>,
    pub align: u64,
    pub mutable: bool,
    pub tls: bool,
    pub linkage: SerLinkage,
    pub used: bool,
    pub section: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerFunc {
    pub name: String,
    pub ty: u32,
    pub linkage: SerLinkage,
    pub exts: SerExts,
    pub no_inline: bool,
    pub always_inline: bool,
    pub inline_hint: bool,
    pub cold: bool,
    pub nounwind: bool,
    pub odr: bool,
    pub sret_ty: Option<u32>,
    pub frozen: Vec<(usize, u64)>,
    pub noalias: Vec<(usize, u64, bool)>,
    pub nonnull: Vec<usize>,
    pub ret_nonnull: u64,
    pub nparams: usize,
    pub tail_cc: bool,
    pub target_features: u64,
    pub body: Option<SerBody>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerBody {
    pub blocks: Vec<SerBlock>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerBlock {
    pub label: Option<String>,
    pub arg_types: Vec<u32>,
    pub attrs: Vec<(String, u32)>,
    pub ops: Vec<SerOp>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerOp {
    /// Serialized as a string either way; borrowed from the op table when
    /// encoding.
    pub opid: std::borrow::Cow<'static, str>,
    pub result_types: Vec<u32>,
    pub operands: Vec<u32>,
    pub successors: Vec<u32>,
    pub attrs: Vec<(String, u32)>,
    // Pre-iropt State side-table annotations attached to this op / its result 0:
    pub alloca: Option<(u64, u64)>,
    pub call: Option<SerCallInfo>,
    pub intrinsic: Option<String>,
    pub rmw: Option<u8>,
    pub invoke: Option<(u32, bool)>,
    pub flags: u8, // bit 0=volatile, 1=nonnull, 2=invariant, 3=inbounds
    pub ne_null: Option<u32>,
    pub eq_null: Option<u32>,
    pub expect: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SerCallInfo {
    pub fn_ty: u32,
    pub exts: SerExts,
    pub foreign: bool,
    pub cc: Option<u8>,
    pub tail: bool,
    pub nocap: Option<Vec<bool>>,
    pub sret_nocap: bool,
    pub arg_extent: Option<Vec<(u64, u64)>>,
    pub arg_noalias: Option<Vec<bool>>,
    pub arg_byval_ro: Option<Vec<bool>>,
    pub arg_ro: Option<Vec<bool>>,
    pub bb: bool,
    pub callee: Option<String>,
    pub noret: bool,
}

// ---- Enum conversions ----

fn ser_linkage(l: Linkage) -> SerLinkage {
    match l {
        Linkage::Import => SerLinkage::Import,
        Linkage::Local => SerLinkage::Local,
        Linkage::Hidden => SerLinkage::Hidden,
        Linkage::Export => SerLinkage::Export,
        Linkage::Preemptible => SerLinkage::Preemptible,
    }
}

fn de_linkage(l: SerLinkage) -> Linkage {
    match l {
        SerLinkage::Import => Linkage::Import,
        SerLinkage::Local => Linkage::Local,
        SerLinkage::Hidden => Linkage::Hidden,
        SerLinkage::Export => Linkage::Export,
        SerLinkage::Preemptible => Linkage::Preemptible,
    }
}

fn linkage_rank(l: SerLinkage) -> u8 {
    match l {
        SerLinkage::Import => 0,
        SerLinkage::Local => 1,
        SerLinkage::Preemptible => 2,
        SerLinkage::Hidden => 3,
        SerLinkage::Export => 4,
    }
}

fn ser_arg_ext(e: ArgExt) -> SerArgExt {
    match e {
        ArgExt::None => SerArgExt::None,
        ArgExt::Zext => SerArgExt::Zext,
        ArgExt::Sext => SerArgExt::Sext,
        ArgExt::SRet => SerArgExt::SRet,
        ArgExt::ByVal(n) => SerArgExt::ByVal(n),
    }
}

fn de_arg_ext(e: SerArgExt) -> ArgExt {
    match e {
        SerArgExt::None => ArgExt::None,
        SerArgExt::Zext => ArgExt::Zext,
        SerArgExt::Sext => ArgExt::Sext,
        SerArgExt::SRet => ArgExt::SRet,
        SerArgExt::ByVal(n) => ArgExt::ByVal(n),
    }
}

fn ser_exts(e: &Exts) -> SerExts {
    SerExts {
        params: e.params.iter().copied().map(ser_arg_ext).collect(),
        ret: ser_arg_ext(e.ret),
        sret_size: e.sret_size,
    }
}

fn de_exts(e: &SerExts) -> Exts {
    Exts {
        params: e.params.iter().copied().map(de_arg_ext).collect(),
        ret: de_arg_ext(e.ret),
        sret_size: e.sret_size,
    }
}

fn ser_cc(cc: CallConv) -> Option<u8> {
    Some(match cc {
        CallConv::Fast => 0,
        CallConv::Tail => 2,
        CallConv::SystemV => 3,
        CallConv::WindowsFastcall => 4,
        CallConv::AppleAarch64 => 5,
        CallConv::PreserveAll => 6,
        _ => return None,
    })
}

fn de_cc(v: u8) -> Option<CallConv> {
    Some(match v {
        0 => CallConv::Fast,
        2 => CallConv::Tail,
        3 => CallConv::SystemV,
        4 => CallConv::WindowsFastcall,
        5 => CallConv::AppleAarch64,
        6 => CallConv::PreserveAll,
        _ => return None,
    })
}

fn ser_icmp(p: &ICmpPredicateAttr) -> u8 {
    match p {
        ICmpPredicateAttr::EQ => 0,
        ICmpPredicateAttr::NE => 1,
        ICmpPredicateAttr::SLT => 2,
        ICmpPredicateAttr::SLE => 3,
        ICmpPredicateAttr::SGT => 4,
        ICmpPredicateAttr::SGE => 5,
        ICmpPredicateAttr::ULT => 6,
        ICmpPredicateAttr::ULE => 7,
        ICmpPredicateAttr::UGT => 8,
        ICmpPredicateAttr::UGE => 9,
    }
}

fn de_icmp(v: u8) -> Option<ICmpPredicateAttr> {
    Some(match v {
        0 => ICmpPredicateAttr::EQ,
        1 => ICmpPredicateAttr::NE,
        2 => ICmpPredicateAttr::SLT,
        3 => ICmpPredicateAttr::SLE,
        4 => ICmpPredicateAttr::SGT,
        5 => ICmpPredicateAttr::SGE,
        6 => ICmpPredicateAttr::ULT,
        7 => ICmpPredicateAttr::ULE,
        8 => ICmpPredicateAttr::UGT,
        9 => ICmpPredicateAttr::UGE,
        _ => return None,
    })
}

fn ser_fcmp(p: &FCmpPredicateAttr) -> u8 {
    match p {
        FCmpPredicateAttr::False => 0,
        FCmpPredicateAttr::OEQ => 1,
        FCmpPredicateAttr::OGT => 2,
        FCmpPredicateAttr::OGE => 3,
        FCmpPredicateAttr::OLT => 4,
        FCmpPredicateAttr::OLE => 5,
        FCmpPredicateAttr::ONE => 6,
        FCmpPredicateAttr::ORD => 7,
        FCmpPredicateAttr::UEQ => 8,
        FCmpPredicateAttr::UGT => 9,
        FCmpPredicateAttr::UGE => 10,
        FCmpPredicateAttr::ULT => 11,
        FCmpPredicateAttr::ULE => 12,
        FCmpPredicateAttr::UNE => 13,
        FCmpPredicateAttr::UNO => 14,
        FCmpPredicateAttr::True => 15,
    }
}

fn de_fcmp(v: u8) -> Option<FCmpPredicateAttr> {
    Some(match v {
        0 => FCmpPredicateAttr::False,
        1 => FCmpPredicateAttr::OEQ,
        2 => FCmpPredicateAttr::OGT,
        3 => FCmpPredicateAttr::OGE,
        4 => FCmpPredicateAttr::OLT,
        5 => FCmpPredicateAttr::OLE,
        6 => FCmpPredicateAttr::ONE,
        7 => FCmpPredicateAttr::ORD,
        8 => FCmpPredicateAttr::UEQ,
        9 => FCmpPredicateAttr::UGT,
        10 => FCmpPredicateAttr::UGE,
        11 => FCmpPredicateAttr::ULT,
        12 => FCmpPredicateAttr::ULE,
        13 => FCmpPredicateAttr::UNE,
        14 => FCmpPredicateAttr::UNO,
        15 => FCmpPredicateAttr::True,
        _ => return None,
    })
}

fn ser_ord(o: &AtomicOrderingAttr) -> u8 {
    match o {
        AtomicOrderingAttr::Monotonic => 0,
        AtomicOrderingAttr::Acquire => 1,
        AtomicOrderingAttr::Release => 2,
        AtomicOrderingAttr::AcqRel => 3,
        AtomicOrderingAttr::SeqCst => 4,
    }
}

fn de_ord(v: u8) -> Option<AtomicOrderingAttr> {
    Some(match v {
        0 => AtomicOrderingAttr::Monotonic,
        1 => AtomicOrderingAttr::Acquire,
        2 => AtomicOrderingAttr::Release,
        3 => AtomicOrderingAttr::AcqRel,
        4 => AtomicOrderingAttr::SeqCst,
        _ => return None,
    })
}

fn ser_rmw(k: &AtomicRmwKindAttr) -> Option<u8> {
    Some(match k {
        AtomicRmwKindAttr::Xchg => 0,
        AtomicRmwKindAttr::Add => 1,
        AtomicRmwKindAttr::Sub => 2,
        AtomicRmwKindAttr::And => 3,
        AtomicRmwKindAttr::Nand => 4,
        AtomicRmwKindAttr::Or => 5,
        AtomicRmwKindAttr::Xor => 6,
        AtomicRmwKindAttr::Max => 7,
        AtomicRmwKindAttr::Min => 8,
        AtomicRmwKindAttr::UMax => 9,
        AtomicRmwKindAttr::UMin => 10,
        AtomicRmwKindAttr::FAdd => 11,
        AtomicRmwKindAttr::FSub => 12,
        AtomicRmwKindAttr::FMax => 13,
        AtomicRmwKindAttr::FMin => 14,
    })
}

fn de_rmw(v: u8) -> Option<AtomicRmwKindAttr> {
    Some(match v {
        0 => AtomicRmwKindAttr::Xchg,
        1 => AtomicRmwKindAttr::Add,
        2 => AtomicRmwKindAttr::Sub,
        3 => AtomicRmwKindAttr::And,
        4 => AtomicRmwKindAttr::Nand,
        5 => AtomicRmwKindAttr::Or,
        6 => AtomicRmwKindAttr::Xor,
        7 => AtomicRmwKindAttr::Max,
        8 => AtomicRmwKindAttr::Min,
        9 => AtomicRmwKindAttr::UMax,
        10 => AtomicRmwKindAttr::UMin,
        11 => AtomicRmwKindAttr::FAdd,
        12 => AtomicRmwKindAttr::FSub,
        13 => AtomicRmwKindAttr::FMax,
        14 => AtomicRmwKindAttr::FMin,
        _ => return None,
    })
}

fn ser_llvm_linkage(l: &LinkageAttr) -> Option<u8> {
    Some(match l {
        LinkageAttr::ExternalLinkage => 0,
        LinkageAttr::AvailableExternallyLinkage => 1,
        LinkageAttr::LinkOnceAnyLinkage => 2,
        LinkageAttr::LinkOnceODRLinkage => 3,
        LinkageAttr::LinkOnceODRAutoHideLinkage => 4,
        LinkageAttr::WeakAnyLinkage => 5,
        LinkageAttr::WeakODRLinkage => 6,
        LinkageAttr::AppendingLinkage => 7,
        LinkageAttr::InternalLinkage => 8,
        LinkageAttr::PrivateLinkage => 9,
        LinkageAttr::DLLImportLinkage => 10,
        LinkageAttr::DLLExportLinkage => 11,
        LinkageAttr::ExternalWeakLinkage => 12,
        LinkageAttr::CommonLinkage => 13,
        _ => return None,
    })
}

fn de_llvm_linkage(v: u8) -> Option<LinkageAttr> {
    Some(match v {
        0 => LinkageAttr::ExternalLinkage,
        1 => LinkageAttr::AvailableExternallyLinkage,
        2 => LinkageAttr::LinkOnceAnyLinkage,
        3 => LinkageAttr::LinkOnceODRLinkage,
        4 => LinkageAttr::LinkOnceODRAutoHideLinkage,
        5 => LinkageAttr::WeakAnyLinkage,
        6 => LinkageAttr::WeakODRLinkage,
        7 => LinkageAttr::AppendingLinkage,
        8 => LinkageAttr::InternalLinkage,
        9 => LinkageAttr::PrivateLinkage,
        10 => LinkageAttr::DLLImportLinkage,
        11 => LinkageAttr::DLLExportLinkage,
        12 => LinkageAttr::ExternalWeakLinkage,
        13 => LinkageAttr::CommonLinkage,
        _ => return None,
    })
}

fn op_info_by_name(name: &str) -> Option<ConcreteOpInfo> {
    op_table().0.get(name).copied()
}

/// The LTO IR name of an op the format carries (`None`: it carries no op
/// of that type), without formatting its `OpId`.
fn op_name(o: Ptr<Operation>, ctx: &Context) -> Option<&'static str> {
    op_table().1.get(&Operation::op_type_id(o, ctx)).copied()
}

/// Every op the LTO IR format carries: by name (decode) and by concrete
/// type (encode). The names are leaked once per process.
#[allow(clippy::type_complexity)]
fn op_table() -> &'static (
    FxHashMap<&'static str, ConcreteOpInfo>,
    FxHashMap<std::any::TypeId, &'static str>,
) {
    static TABLE: std::sync::OnceLock<(
        FxHashMap<&'static str, ConcreteOpInfo>,
        FxHashMap<std::any::TypeId, &'static str>,
    )> = std::sync::OnceLock::new();
    TABLE
        .get_or_init(|| {
            let mut m = FxHashMap::default();
            let mut by_ty = FxHashMap::default();
            macro_rules! ops {
                ($($op:ty),* $(,)?) => {
                    $(
                        let name: &'static str =
                            Box::leak(<$op as Op>::get_opid_static().to_string().into_boxed_str());
                        m.insert(name, <$op as Op>::get_concrete_op_info());
                        by_ty.insert(std::any::TypeId::of::<$op>(), name);
                    )*
                };
            }
            ops!(
                AddOp,
                SubOp,
                MulOp,
                ShlOp,
                UDivOp,
                SDivOp,
                URemOp,
                SRemOp,
                AndOp,
                OrOp,
                XorOp,
                LShrOp,
                AShrOp,
                FAddOp,
                FSubOp,
                FMulOp,
                FDivOp,
                FRemOp,
                FNegOp,
                ICmpOp,
                FCmpOp,
                AllocaOp,
                LoadOp,
                StoreOp,
                GetElementPtrOp,
                BitcastOp,
                IntToPtrOp,
                PtrToIntOp,
                AddrSpaceCastOp,
                SExtOp,
                ZExtOp,
                TruncOp,
                FPExtOp,
                FPTruncOp,
                FPToSIOp,
                FPToUIOp,
                SIToFPOp,
                UIToFPOp,
                SelectOp,
                InsertValueOp,
                ExtractValueOp,
                InsertElementOp,
                ExtractElementOp,
                ShuffleVectorOp,
                AtomicLoadOp,
                AtomicStoreOp,
                AtomicRmwOp,
                AtomicCmpxchgOp,
                FenceOp,
                CallOp,
                CallIntrinsicOp,
                BrOp,
                CondBrOp,
                SwitchOp,
                IndirectBrOp,
                ReturnOp,
                UnreachableOp,
                ConstantOp,
                UndefOp,
                PoisonOp,
                FreezeOp,
                ZeroOp,
                AddressOfOp,
                InlineAsmOp,
                BlockTagOp,
                BlockAddressOp,
                VAArgOp,
            );
            (m, by_ty)
        })
}

// ---- Encoder ----

struct Encoder<'a> {
    ctx: &'a Context,
    st: &'a State,
    types: Vec<SerType>,
    ty_map: FxHashMap<TypeHandle, u32>,
    attrs: Vec<SerAttr>,
    attr_map: FxHashMap<AttrInstId, u32>,
    consts: Vec<(u32, SerConst)>,
    const_map: FxHashMap<Value, u32>,
    callee_key: Identifier,
    /// `-g` for the CGU tier's key only (`encode_module_key`): what the
    /// module's bytes leave out and the object still reads. Per body, each
    /// block's and op's `Location::Dbg` id, then the variable pieces each
    /// local value carries (`Context::dbg_notes`) and its alloca's decl
    /// group (`DbgInfo::alloca_decls`), by local value id.
    side: Option<Vec<u32>>,
    /// The notes of constant operands, by constant id.
    side_consts: std::collections::BTreeMap<u32, Vec<u32>>,
}

impl<'a> Encoder<'a> {
    fn new(ctx: &'a Context, st: &'a State) -> Self {
        Self {
            ctx,
            st,
            types: Vec::new(),
            ty_map: FxHashMap::default(),
            attrs: Vec::new(),
            attr_map: FxHashMap::default(),
            consts: Vec::new(),
            const_map: FxHashMap::default(),
            callee_key: call_callee_key(),
            side: None,
            side_consts: Default::default(),
        }
    }

    fn enc_type(&mut self, ty: TypeHandle) -> Option<u32> {
        if let Some(&id) = self.ty_map.get(&ty) {
            return Some(id);
        }
        let obj = ty.deref(self.ctx);
        let st = if obj.is::<VoidType>() {
            SerType::Void
        } else if obj.is::<UnitType>() {
            SerType::Unit
        } else if let Some(i) = obj.downcast_ref::<IntegerType>() {
            let s = match i.signedness() {
                Signedness::Signless => 0,
                Signedness::Signed => 1,
                Signedness::Unsigned => 2,
            };
            SerType::Int(i.width(), s)
        } else if obj.is::<FP16Type>() {
            SerType::F16
        } else if obj.is::<BF16Type>() {
            SerType::BF16
        } else if obj.is::<FP32Type>() {
            SerType::F32
        } else if obj.is::<FP64Type>() {
            SerType::F64
        } else if obj.is::<FP128Type>() {
            SerType::F128
        } else if let Some(p) = obj.downcast_ref::<PointerType>() {
            SerType::Ptr(p.address_space())
        } else if let Some(a) = obj.downcast_ref::<ArrayType>() {
            let e = self.enc_type(a.elem_type())?;
            SerType::Array(e, a.size())
        } else if let Some(v) = obj.downcast_ref::<VectorType>() {
            let e = self.enc_type(v.elem_type())?;
            SerType::Vector(e, v.num_elements(), matches!(v.kind(), VectorTypeKind::Scalable))
        } else if let Some(f) = obj.downcast_ref::<FuncType>() {
            let r = self.enc_type(f.result_type())?;
            let args: Vec<u32> = f
                .arg_types()
                .into_iter()
                .map(|a| self.enc_type(a))
                .collect::<Option<_>>()?;
            SerType::Func(r, args, f.is_var_arg())
        } else if let Some(f) = obj.downcast_ref::<FunctionType>() {
            let args: Vec<u32> = f
                .arg_types()
                .into_iter()
                .map(|a| self.enc_type(a))
                .collect::<Option<_>>()?;
            let res: Vec<u32> = f
                .res_types()
                .into_iter()
                .map(|a| self.enc_type(a))
                .collect::<Option<_>>()?;
            SerType::BuiltinFunc(args, res)
        } else if let Some(s) = obj.downcast_ref::<StructType>() {
            if let Some(name) = s.name() {
                // Pre-reserve slot so recursive named structs terminate cleanly.
                let id = self.types.len() as u32;
                self.types.push(SerType::StructNamed(name.to_string(), None));
                self.ty_map.insert(ty, id);
                if !s.is_opaque() {
                    let packed = matches!(s.layout(), StructLayout::Packed);
                    let fvec: Vec<TypeHandle> = s.fields().collect();
                    let fs: Vec<u32> = fvec
                        .into_iter()
                        .map(|f| self.enc_type(f))
                        .collect::<Option<_>>()?;
                    self.types[id as usize] = SerType::StructNamed(name.to_string(), Some((fs, packed)));
                }
                return Some(id);
            }
            let packed = matches!(s.layout(), StructLayout::Packed);
            let fvec: Vec<TypeHandle> = s.fields().collect();
            let fs: Vec<u32> = fvec
                .into_iter()
                .map(|f| self.enc_type(f))
                .collect::<Option<_>>()?;
            SerType::StructUnnamed(fs, packed)
        } else {
            return None;
        };
        let id = self.types.len() as u32;
        self.types.push(st);
        self.ty_map.insert(ty, id);
        Some(id)
    }

    fn enc_attr_obj(&mut self, obj: &dyn pliron::attribute::Attribute) -> Option<SerAttr> {
        if let Some(t) = obj.downcast_ref::<TypeAttr>() {
            return Some(SerAttr::Type(self.enc_type(t.clone().into())?));
        }
        if let Some(z) = obj.downcast_ref::<ZeroAttr>() {
            return Some(SerAttr::Zero(self.enc_type(z.0)?));
        }
        if let Some(z) = obj.downcast_ref::<UndefAttr>() {
            return Some(SerAttr::Undef(self.enc_type(z.0)?));
        }
        if let Some(z) = obj.downcast_ref::<PoisonAttr>() {
            return Some(SerAttr::Poison(self.enc_type(z.0)?));
        }
        if let Some(v) = obj.downcast_ref::<VecAttr>() {
            let elems: Vec<SerAttr> = v
                .0
                .iter()
                .map(|e| self.enc_attr_obj(&**e))
                .collect::<Option<_>>()?;
            return Some(SerAttr::Vec(elems));
        }
        if let Some(d) = obj.downcast_ref::<DictAttr>() {
            let entries: Vec<(String, u32)> = d
                .0
                .0
                .iter()
                .map(|(k, &id)| Some((k.to_string(), self.enc_attr(id)?)))
                .collect::<Option<_>>()?;
            return Some(SerAttr::Dict(entries));
        }
        if let Some(la) = obj.downcast_ref::<LlvmAttributesAttr>() {
            let entries: Vec<(String, SerLlvmAttrVal)> = la
                .iter()
                .map(|(name, val)| {
                    let sv = match val {
                        LlvmAttrValue::Unit => SerLlvmAttrVal::Unit,
                        LlvmAttrValue::Int(i) => SerLlvmAttrVal::Int(*i),
                        LlvmAttrValue::Type(ty) => SerLlvmAttrVal::Type(self.enc_type(*ty)?),
                        LlvmAttrValue::Str(s) => SerLlvmAttrVal::Str(s.clone()),
                    };
                    Some((name.to_string(), sv))
                })
                .collect::<Option<_>>()?;
            return Some(SerAttr::LlvmAttrs(entries));
        }
        if let Some(ia) = obj.downcast_ref::<IntegerAttr>() {
            let ty = self.enc_type(ia.get_type().into())?;
            return Some(SerAttr::Integer(ty, ia.value().to_u128()));
        }
        if let Some(cv) = obj.downcast_ref::<CaseValuesAttr>() {
            let vals: Vec<(u32, u128)> = cv
                .0
                .iter()
                .map(|ia| Some((self.enc_type(ia.get_type().into())?, ia.value().to_u128())))
                .collect::<Option<_>>()?;
            return Some(SerAttr::CaseValues(vals));
        }
        if let Some(ia) = obj.downcast_ref::<IdentifierAttr>() {
            return Some(SerAttr::Identifier(ia.as_ref().to_string()));
        }
        if let Some(s) = obj.downcast_ref::<StringAttr>() {
            return Some(SerAttr::String(String::from(s.clone())));
        }
        if let Some(b) = obj.downcast_ref::<BoolAttr>() {
            return Some(SerAttr::Bool(bool::from(b.clone())));
        }
        if let Some(f) = obj.downcast_ref::<FPHalfAttr>() {
            return Some(SerAttr::FPHalf(f.0.to_bits() as u16));
        }
        if let Some(f) = obj.downcast_ref::<FPBFloatAttr>() {
            return Some(SerAttr::FPBFloat(f.0.to_bits() as u16));
        }
        if let Some(f) = obj.downcast_ref::<FPSingleAttr>() {
            return Some(SerAttr::FPSingle(f.0.to_bits() as u32));
        }
        if let Some(f) = obj.downcast_ref::<FPDoubleAttr>() {
            return Some(SerAttr::FPDouble(f.0.to_bits() as u64));
        }
        if obj.downcast_ref::<UnitAttr>().is_some() {
            return Some(SerAttr::Unit);
        }
        if let Some(o) = obj.downcast_ref::<OperandSegmentSizesAttr>() {
            return Some(SerAttr::OperandSegmentSizes(o.0.clone()));
        }
        if obj.downcast_ref::<GivenNamesAttr>().is_some() {
            return Some(SerAttr::GivenNames(Vec::new()));
        }
        if let Some(o) = obj.downcast_ref::<IntegerOverflowFlagsAttr>() {
            return Some(SerAttr::IntOverflow(o.nsw, o.nuw));
        }
        if let Some(f) = obj.downcast_ref::<FastmathFlagsAttr>() {
            return Some(SerAttr::Fastmath(f.0.bits()));
        }
        if let Some(g) = obj.downcast_ref::<GepNoWrapFlagsAttr>() {
            return Some(SerAttr::GepNoWrap(g.0.bits()));
        }
        if let Some(g) = obj.downcast_ref::<GepIndicesAttr>() {
            let idxs = g
                .0
                .iter()
                .map(|gi| match gi {
                    GepIndexAttr::Constant(c) => SerGepIndex::Constant(*c),
                    GepIndexAttr::OperandIdx(i) => SerGepIndex::OperandIdx(*i as u32),
                })
                .collect();
            return Some(SerAttr::GepIndices(idxs));
        }
        if let Some(i) = obj.downcast_ref::<InsertExtractValueIndicesAttr>() {
            return Some(SerAttr::InsertExtractIndices(i.0.clone()));
        }
        if let Some(a) = obj.downcast_ref::<AlignmentAttr>() {
            return Some(SerAttr::Alignment(a.0));
        }
        if let Some(a) = obj.downcast_ref::<AddressSpaceAttr>() {
            return Some(SerAttr::AddressSpace(a.0));
        }
        if let Some(b) = obj.downcast_ref::<BytesAttr>() {
            return Some(SerAttr::Bytes(Vec::from(b.clone())));
        }
        if let Some(m) = obj.downcast_ref::<ShuffleVectorMaskAttr>() {
            return Some(SerAttr::ShuffleMask(m.0.clone()));
        }
        if let Some(p) = obj.downcast_ref::<ICmpPredicateAttr>() {
            return Some(SerAttr::ICmpPred(ser_icmp(p)));
        }
        if let Some(p) = obj.downcast_ref::<FCmpPredicateAttr>() {
            return Some(SerAttr::FCmpPred(ser_fcmp(p)));
        }
        if let Some(l) = obj.downcast_ref::<LinkageAttr>() {
            return Some(SerAttr::Linkage(ser_llvm_linkage(l)?));
        }
        if let Some(o) = obj.downcast_ref::<AtomicOrderingAttr>() {
            return Some(SerAttr::AtomicOrd(ser_ord(o)));
        }
        if let Some(k) = obj.downcast_ref::<AtomicRmwKindAttr>() {
            return Some(SerAttr::AtomicRmwKind(ser_rmw(k)?));
        }
        if let Some(s) = obj.downcast_ref::<SyncScopeAttr>() {
            let v = match s {
                SyncScopeAttr::System => None,
                SyncScopeAttr::SingleThread => Some(None),
                SyncScopeAttr::NamedScope(ns) => Some(Some(String::from(ns.clone()))),
            };
            return Some(SerAttr::SyncScope(v));
        }
        None
    }

    fn enc_attr(&mut self, id: AttrInstId) -> Option<u32> {
        if let Some(&idx) = self.attr_map.get(&id) {
            return Some(idx);
        }
        let sa = self.enc_attr_obj(&**attr_get(self.ctx, id))?;
        let idx = self.attrs.len() as u32;
        self.attrs.push(sa);
        self.attr_map.insert(id, idx);
        Some(idx)
    }

    fn enc_dict(&mut self, dict: &AttributeDict) -> Option<Vec<(String, u32)>> {
        let mut out = Vec::with_capacity(dict.0.len());
        for (k, &id) in dict.0.iter() {
            if *k == self.callee_key
                && let Some(ia) = attr_get(self.ctx, id).downcast_ref::<IdentifierAttr>()
            {
                let ident_str = ia.as_ref().to_string();
                let sym = self
                    .st
                    .ident_to_sym
                    .get(&ident_str)
                    .cloned()
                    .unwrap_or(ident_str);
                let idx = self.attrs.len() as u32;
                self.attrs.push(SerAttr::CalleeSym(sym));
                out.push((k.as_ref().to_owned(), idx));
                continue;
            }
            if attr_get(self.ctx, id).downcast_ref::<GivenNamesAttr>().is_some() {
                continue;
            }
            out.push((k.as_ref().to_owned(), self.enc_attr(id)?));
        }
        Some(out)
    }

    fn enc_const(&mut self, v: Value) -> Option<u32> {
        if let Some(&cid) = self.const_map.get(&v) {
            return Some(cid);
        }
        let c = self.st.consts.get(v)?.clone();
        let ty = self.enc_type(v.get_type(self.ctx))?;
        let sc = match c {
            ConstVal::Bits(b) => SerConst::Bits(b),
            ConstVal::Zero => SerConst::Zero,
            ConstVal::Undef => SerConst::Undef,
            ConstVal::Bytes(bs) => SerConst::Bytes(bs),
            ConstVal::Agg(vs) => {
                let kids: Vec<u32> = vs
                    .into_iter()
                    .map(|k| self.enc_const(k))
                    .collect::<Option<_>>()?;
                SerConst::Agg(kids)
            }
            ConstVal::Sym { sym, off } => SerConst::Sym { sym, off },
        };
        let cid = self.consts.len() as u32;
        self.consts.push((ty, sc));
        self.const_map.insert(v, cid);
        Some(cid)
    }
}

/// Encode a pre-iropt pliron module to postcard bytes. Returns `None` if the
/// module uses features not yet carried by the LTO IR format (inline/global
/// asm, debuginfo, symbol aliases, wasm imports, or an unrecognized attr/op),
/// in which case `lto::fat` seamlessly falls back to its native `.o`.
pub fn encode_module(ctx: &Context, st: &State, module: Ptr<Operation>) -> Option<Vec<u8>> {
    if !st.asm.is_empty()
        || !st.aliases.is_empty()
        || st.dbg.is_some()
        || !st.wasm_imports.is_empty()
    {
        return None;
    }
    if pliron_cfg::env_is("PLIRON_LTO_STREAM", "1") {
        return encode_module_stream(ctx, st);
    }
    encode_module_body(ctx, st, module, false)
}

/// `encode_module` for the CGU cache's key (`cgucache.rs`): the same
/// bytes, but without the refusal of global asm, symbol aliases and wasm
/// imports, which are plain strings the key hashes itself. Under `-g` the
/// bytes go on with what of the debug info hangs off the IR (`Encoder::side`
/// and the pieces constants hold); `DbgInfo` itself is hashed by the key
/// (`DbgInfo::key_hash`).
pub fn encode_module_key(ctx: &Context, st: &State, module: Ptr<Operation>) -> Option<Vec<u8>> {
    // `PLIRON_UNSAFE_CGUCACHE_NODBG=1`: see `cgucache::residue`.
    let dbg = st.dbg.is_some() && !pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_CGUCACHE_NODBG");
    encode_module_body(ctx, st, module, dbg)
}

fn encode_module_body(
    ctx: &Context,
    st: &State,
    _module: Ptr<Operation>,
    with_dbg: bool,
) -> Option<Vec<u8>> {
    let mut enc = Encoder::new(ctx, st);
    if with_dbg {
        enc.side = Some(Vec::new());
    }

    let mut globals = Vec::with_capacity(st.globals.len());
    for (name, g) in &st.globals {
        let ty = enc.enc_type(g.ty)?;
        let init = match g.init {
            Some(v) => Some(enc.enc_const(v)?),
            None => None,
        };
        globals.push(SerGlobal {
            name: name.clone(),
            ty,
            init,
            align: g.align,
            mutable: g.mutable,
            tls: g.tls,
            linkage: ser_linkage(g.linkage),
            used: g.used,
            section: g.section.clone(),
        });
    }

    let mut funcs = Vec::with_capacity(st.funcs.len());
    for (name, f) in &st.funcs {
        let ty = enc.enc_type(f.ty)?;
        let sret_ty = match f.sret_ty {
            Some(t) => Some(enc.enc_type(t)?),
            None => None,
        };
        let body = if pliron_ir_opt::has_body(ctx, f.op) {
            Some(encode_body(&mut enc, f.op)?)
        } else {
            None
        };
        funcs.push(SerFunc {
            name: name.clone(),
            ty,
            linkage: ser_linkage(f.linkage),
            exts: ser_exts(&f.exts),
            no_inline: f.no_inline,
            always_inline: f.always_inline,
            inline_hint: f.inline_hint,
            cold: f.cold,
            nounwind: f.nounwind,
            odr: f.odr,
            sret_ty,
            frozen: f.frozen.clone(),
            noalias: f.noalias.clone(),
            nonnull: f.nonnull.clone(),
            ret_nonnull: f.ret_nonnull,
            nparams: f.nparams,
            tail_cc: f.tail_cc,
            target_features: f.target_features,
            body,
        });
    }

    let mut extern_bytes: Vec<(String, Vec<u8>)> = st
        .extern_bytes
        .iter()
        .map(|(k, v)| (k.clone(), v.to_vec()))
        .collect();
    extern_bytes.sort_by(|a, b| a.0.cmp(&b.0));

    let mut fn_align: Vec<(String, u64)> = st.fn_align.iter().map(|(k, &v)| (k.clone(), v)).collect();
    fn_align.sort_by(|a, b| a.0.cmp(&b.0));

    let side = enc.side.take();
    let side_consts = std::mem::take(&mut enc.side_consts);
    let ser = SerModule {
        types: enc.types,
        attrs: enc.attrs,
        consts: enc.consts,
        globals,
        funcs,
        extern_bytes,
        fn_align,
        eh_personality: st.eh_personality.clone(),
        panic_abort: st.panic_abort,
        unopt: st.unopt,
    };
    let mut out = postcard::to_allocvec(&ser).ok()?;
    if let Some(side) = side {
        // Lowering gives a variable piece a constant's value wherever
        // constants hold it, referenced by a body or not
        // (`lower::dbg_const_pieces`): the set of (piece, bits) pairs is
        // all it reads of those notes.
        let mut cpieces: Vec<(u32, u64)> = Vec::new();
        for (v, ids) in ctx.dbg_notes.borrow().iter() {
            let bits = match st.consts.get(*v) {
                Some(ConstVal::Bits(b)) if *b <= u64::MAX as u128 => *b as u64,
                Some(ConstVal::Zero) => 0,
                _ => continue,
            };
            cpieces.extend(ids.iter().map(|&id| (id, bits)));
        }
        cpieces.sort_unstable();
        cpieces.dedup();
        let sc: Vec<(u32, Vec<u32>)> = side_consts.into_iter().collect();
        out.extend(postcard::to_allocvec(&(side, sc, cpieces)).ok()?);
    }
    Some(out)
}

fn encode_module_stream(ctx: &Context, st: &State) -> Option<Vec<u8>> {
    let level = match pliron_cfg::env_get("PLIRON_LTO_Z") {
        Some("0") | None => None,
        Some("1") => Some(1u8),
        Some(v) => v.parse::<u8>().ok().filter(|&l| (1..=10).contains(&l)),
    };
    let mut se = StreamEncoder::new(level);
    let mut enc = Encoder::new(ctx, st);

    let mut globals = Vec::with_capacity(st.globals.len());
    for (name, g) in &st.globals {
        let ty = enc.enc_type(g.ty)?;
        let init = match g.init {
            Some(v) => Some(enc.enc_const(v)?),
            None => None,
        };
        globals.push(SerGlobal {
            name: name.clone(),
            ty,
            init,
            align: g.align,
            mutable: g.mutable,
            tls: g.tls,
            linkage: ser_linkage(g.linkage),
            used: g.used,
            section: g.section.clone(),
        });
    }
    se.write_val(&globals);
    drop(globals);

    se.write_val(&(st.funcs.len() as u32));
    for (name, f) in &st.funcs {
        let ty = enc.enc_type(f.ty)?;
        let sret_ty = match f.sret_ty {
            Some(t) => Some(enc.enc_type(t)?),
            None => None,
        };
        let body = if pliron_ir_opt::has_body(ctx, f.op) {
            Some(encode_body(&mut enc, f.op)?)
        } else {
            None
        };
        let sf = SerFunc {
            name: name.clone(),
            ty,
            linkage: ser_linkage(f.linkage),
            exts: ser_exts(&f.exts),
            no_inline: f.no_inline,
            always_inline: f.always_inline,
            inline_hint: f.inline_hint,
            cold: f.cold,
            nounwind: f.nounwind,
            odr: f.odr,
            sret_ty,
            frozen: f.frozen.clone(),
            noalias: f.noalias.clone(),
            nonnull: f.nonnull.clone(),
            ret_nonnull: f.ret_nonnull,
            nparams: f.nparams,
            tail_cc: f.tail_cc,
            target_features: f.target_features,
            body,
        };
        se.write_val(&sf);
    }

    se.write_val(&enc.types);
    se.write_val(&enc.attrs);
    se.write_val(&enc.consts);

    let mut extern_bytes: Vec<(String, Vec<u8>)> = st
        .extern_bytes
        .iter()
        .map(|(k, v)| (k.clone(), v.to_vec()))
        .collect();
    extern_bytes.sort_by(|a, b| a.0.cmp(&b.0));
    se.write_val(&extern_bytes);
    drop(extern_bytes);

    let mut fn_align: Vec<(String, u64)> = st.fn_align.iter().map(|(k, &v)| (k.clone(), v)).collect();
    fn_align.sort_by(|a, b| a.0.cmp(&b.0));
    se.write_val(&fn_align);
    drop(fn_align);

    se.write_val(&st.eh_personality);
    se.write_val(&st.panic_abort);
    se.write_val(&st.unopt);
    Some(se.finish())
}

fn encode_body(enc: &mut Encoder<'_>, func_op: Ptr<Operation>) -> Option<SerBody> {
    let ctx = enc.ctx;
    let st = enc.st;
    let region = func_op.deref(ctx).get_region(ctx, 0);
    let raw_blocks: Vec<Ptr<BasicBlock>> = region.deref(ctx).collect_vec(ctx);
    let mut bidx: FxHashMap<Ptr<BasicBlock>, u32> = FxHashMap::default();
    for (i, &b) in raw_blocks.iter().enumerate() {
        bidx.insert(b, i as u32);
    }

    // Assign dense local value IDs to all block args and op results in order.
    let mut vidx: FxHashMap<Value, u32> = FxHashMap::default();
    let mut next_v: u32 = 0;
    for &b in &raw_blocks {
        for a in b.deref(ctx).arguments(ctx) {
            vidx.insert(a, next_v);
            next_v += 1;
        }
    }
    for &b in &raw_blocks {
        for o in b.deref(ctx).iter(ctx) {
            let or = o.deref(ctx);
            if or.num_regions() > 0 {
                return None;
            }
            for r in or.results(ctx) {
                vidx.insert(r, next_v);
                next_v += 1;
            }
        }
    }

    if enc.side.is_some() {
        let notes = ctx.dbg_notes.borrow();
        let decls = st.dbg.as_deref().map(|d| &d.alloca_decls);
        let mut rec: Vec<u32> = vec![u32::MAX - 1];
        let mut vals: Vec<Value> = Vec::with_capacity(next_v as usize);
        for &b in &raw_blocks {
            let br = b.deref(ctx);
            rec.push(match pliron::location::Located::loc(&*br) {
                pliron::location::Location::Dbg(l) => l,
                _ => 0,
            });
            vals.extend(br.arguments(ctx));
        }
        for &b in &raw_blocks {
            for o in b.deref(ctx).iter(ctx) {
                let or = o.deref(ctx);
                rec.push(or.dbg_loc());
                vals.extend(or.results(ctx));
            }
        }
        for (vid, v) in vals.iter().enumerate() {
            let n = notes.get(v);
            let g = decls.and_then(|d| d.get(v)).map_or(0, |&g| g + 1);
            if n.is_none() && g == 0 {
                continue;
            }
            rec.push(vid as u32);
            rec.push(g);
            let ids: &[u32] = n.map_or(&[], |n| &n[..]);
            rec.push(ids.len() as u32);
            rec.extend_from_slice(ids);
        }
        rec.push(u32::MAX);
        enc.side.as_mut().unwrap().extend(rec);
    }

    let enc_val = |enc: &mut Encoder<'_>, v: Value| -> Option<u32> {
        if let Some(&id) = vidx.get(&v) {
            return Some(id);
        }
        let cid = enc.enc_const(v)?;
        if enc.side.is_some()
            && let Some(n) = ctx.dbg_notes.borrow().get(&v)
        {
            enc.side_consts.entry(cid).or_insert_with(|| n.to_vec());
        }
        Some(CONST_BIT | cid)
    };

    let mut blocks = Vec::with_capacity(raw_blocks.len());
    for &b in &raw_blocks {
        let br = b.deref(ctx);
        let label = br.label().map(|i| i.to_string());
        let arg_types: Vec<u32> = br
            .arguments(ctx)
            .map(|a| a.get_type(ctx))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| enc.enc_type(t))
            .collect::<Option<_>>()?;
        let attrs = match br.attributes_opt() {
            Some(d) => enc.enc_dict(d)?,
            None => Vec::new(),
        };
        drop(br);

        let raw_ops: Vec<Ptr<Operation>> = b.deref(ctx).collect_vec(ctx);
        let mut ops = Vec::with_capacity(raw_ops.len());
        for o in raw_ops {
            // An op the decoder can rebuild, by its name in the table.
            let opid = std::borrow::Cow::Borrowed(op_name(o, ctx)?);
            let (rtypes_h, opnds_v, succs_b, attrs_d) = {
                let or = o.deref(ctx);
                (
                    or.result_types(ctx).collect::<Vec<_>>(),
                    or.operands(ctx).collect::<Vec<_>>(),
                    or.successors(ctx).collect::<Vec<_>>(),
                    or.attr_dict(ctx),
                )
            };
            let result_types: Vec<u32> = rtypes_h
                .into_iter()
                .map(|t| enc.enc_type(t))
                .collect::<Option<_>>()?;
            let operands: Vec<u32> = opnds_v
                .into_iter()
                .map(|v| enc_val(enc, v))
                .collect::<Option<_>>()?;
            let successors: Vec<u32> = succs_b
                .into_iter()
                .map(|sb| bidx.get(&sb).copied())
                .collect::<Option<_>>()?;
            let attrs = enc.enc_dict(&attrs_d)?;

            let alloca = if o.deref(ctx).get_num_results() > 0 {
                st.allocas.get(o.deref(ctx).get_result(ctx, 0)).copied()
            } else {
                None
            };
            let call = if let Some(ci) = st.calls.get(o) {
                Some(SerCallInfo {
                    fn_ty: enc.enc_type(ci.fn_ty)?,
                    exts: ser_exts(&ci.exts),
                    foreign: ci.foreign,
                    cc: match ci.cc {
                        Some(cc) => Some(ser_cc(cc)?),
                        None => None,
                    },
                    tail: ci.tail,
                    nocap: ci.nocap.as_ref().map(|b| b.to_vec()),
                    sret_nocap: ci.sret_nocap,
                    arg_extent: ci.arg_extent.as_ref().map(|b| b.to_vec()),
                    arg_noalias: ci.arg_noalias.as_ref().map(|b| b.to_vec()),
                    arg_byval_ro: ci.arg_byval_ro.as_ref().map(|b| b.to_vec()),
                    arg_ro: ci.arg_ro.as_ref().map(|b| b.to_vec()),
                    bb: ci.bb,
                    callee: ci.callee.clone(),
                    noret: ci.noret,
                })
            } else {
                None
            };
            let intrinsic = st.intrinsics.get(o).cloned();
            let rmw = match st.rmw.get(o) {
                Some(k) => Some(ser_rmw(k)?),
                None => None,
            };
            let invoke = match st.invokes.get(o) {
                Some(&(lp, is_catch)) => Some((*bidx.get(&lp)?, is_catch)),
                None => None,
            };
            let mut flags = 0u8;
            if st.volatile.contains(o) {
                flags |= 1;
            }
            if st.nonnull.contains(o) {
                flags |= 2;
            }
            if st.invariant.contains(o) {
                flags |= 4;
            }
            if st.inbounds.contains(o) {
                flags |= 8;
            }
            let ne_null = match st.ne_null.get(o) {
                Some(&v) => Some(enc_val(enc, v)?),
                None => None,
            };
            let eq_null = match st.eq_null.get(o) {
                Some(&v) => Some(enc_val(enc, v)?),
                None => None,
            };
            let expect = st.expect.get(o).copied();

            ops.push(SerOp {
                opid,
                result_types,
                operands,
                successors,
                attrs,
                alloca,
                call,
                intrinsic,
                rmw,
                invoke,
                flags,
                ne_null,
                eq_null,
                expect,
            });
        }
        blocks.push(SerBlock {
            label,
            arg_types,
            attrs,
            ops,
        });
    }
    Some(SerBody { blocks })
}

pub fn decode_module(bytes: &[u8]) -> Result<SerModule, String> {
    if let Some(rest) = bytes.strip_prefix(STREAM_MAGIC) {
        let (&compressed, payload) = rest
            .split_first()
            .ok_or_else(|| "truncated streaming LTO IR".to_string())?;
        let owned;
        let mut cur = if compressed != 0 {
            owned = miniz_oxide::inflate::decompress_to_vec(payload)
                .map_err(|e| format!("decompress streaming LTO IR: {e:?}"))?;
            owned.as_slice()
        } else {
            payload
        };
        fn take<'a, T: for<'de> Deserialize<'de>>(cur: &mut &'a [u8]) -> Result<T, String> {
            let (v, next) = postcard::take_from_bytes(cur)
                .map_err(|e| format!("decode streaming LTO IR: {e}"))?;
            *cur = next;
            Ok(v)
        }
        let globals: Vec<SerGlobal> = take(&mut cur)?;
        let nfuncs: u32 = take(&mut cur)?;
        let mut funcs = Vec::with_capacity(nfuncs as usize);
        for _ in 0..nfuncs {
            funcs.push(take::<SerFunc>(&mut cur)?);
        }
        let types: Vec<SerType> = take(&mut cur)?;
        let attrs: Vec<SerAttr> = take(&mut cur)?;
        let consts: Vec<(u32, SerConst)> = take(&mut cur)?;
        let extern_bytes: Vec<(String, Vec<u8>)> = take(&mut cur)?;
        let fn_align: Vec<(String, u64)> = take(&mut cur)?;
        let eh_personality: String = take(&mut cur)?;
        let panic_abort: bool = take(&mut cur)?;
        let unopt: bool = take(&mut cur)?;
        return Ok(SerModule {
            types,
            attrs,
            consts,
            globals,
            funcs,
            extern_bytes,
            fn_align,
            eh_personality,
            panic_abort,
            unopt,
        });
    }
    postcard::from_bytes(bytes).map_err(|e| format!("decode LTO IR: {e}"))
}

// ---- Merger & Decoder ----

struct ModDecoder<'a> {
    m: &'a SerModule,
    remap: &'a FxHashMap<String, String>,
    types: Vec<Option<TypeHandle>>,
    attrs: Vec<Option<AttrInstId>>,
    consts: Vec<Option<Value>>,
}

impl<'a> ModDecoder<'a> {
    fn new(m: &'a SerModule, remap: &'a FxHashMap<String, String>) -> Self {
        Self {
            m,
            remap,
            types: vec![None; m.types.len()],
            attrs: vec![None; m.attrs.len()],
            consts: vec![None; m.consts.len()],
        }
    }

    fn map_sym<'b>(&'b self, s: &'b str) -> &'b str {
        self.remap.get(s).map(|x| x.as_str()).unwrap_or(s)
    }

    fn dec_type(&mut self, ctx: &Context, idx: u32) -> Result<TypeHandle, String> {
        let i = idx as usize;
        if let Some(t) = self.types.get(i).copied().flatten() {
            return Ok(t);
        }
        let st = self
            .m
            .types
            .get(i)
            .ok_or_else(|| format!("bad type idx {idx}"))?
            .clone();
        let h = match st {
            SerType::Void => VoidType::get(ctx).to_handle(),
            SerType::Unit => UnitType::get(ctx).to_handle(),
            SerType::Int(w, s) => {
                let sg = match s {
                    0 => Signedness::Signless,
                    1 => Signedness::Signed,
                    _ => Signedness::Unsigned,
                };
                IntegerType::get(ctx, w, sg).to_handle()
            }
            SerType::F16 => FP16Type::get(ctx).to_handle(),
            SerType::BF16 => BF16Type::get(ctx).to_handle(),
            SerType::F32 => FP32Type::get(ctx).to_handle(),
            SerType::F64 => FP64Type::get(ctx).to_handle(),
            SerType::F128 => FP128Type::get(ctx).to_handle(),
            SerType::Ptr(aspace) => PointerType::get(ctx, aspace).to_handle(),
            SerType::Array(e, sz) => {
                let eh = self.dec_type(ctx, e)?;
                ArrayType::get(ctx, eh, sz).to_handle()
            }
            SerType::Vector(e, n, scal) => {
                let eh = self.dec_type(ctx, e)?;
                let kind = if scal {
                    VectorTypeKind::Scalable
                } else {
                    VectorTypeKind::Fixed
                };
                VectorType::get(ctx, eh, n, kind).to_handle()
            }
            SerType::StructUnnamed(fs, packed) => {
                let fhs: Vec<TypeHandle> = fs
                    .into_iter()
                    .map(|f| self.dec_type(ctx, f))
                    .collect::<Result<_, _>>()?;
                let layout = if packed {
                    StructLayout::Packed
                } else {
                    StructLayout::Unpacked
                };
                StructType::get_unnamed(ctx, (fhs, layout)).to_handle()
            }
            SerType::StructNamed(name, body) => {
                let id = Identifier::try_new(name.clone())
                    .map_err(|e| format!("bad struct name {name}: {e}"))?;
                let shell = StructType::get_named(ctx, id.clone(), None)
                    .map_err(|e| format!("named struct {name}: {e}"))?
                    .to_handle();
                self.types[i] = Some(shell);
                if let Some((fs, packed)) = body {
                    let fhs: Vec<TypeHandle> = fs
                        .into_iter()
                        .map(|f| self.dec_type(ctx, f))
                        .collect::<Result<_, _>>()?;
                    let layout = if packed {
                        StructLayout::Packed
                    } else {
                        StructLayout::Unpacked
                    };
                    let _ = StructType::get_named(ctx, id, Some((fhs, layout)));
                }
                return Ok(shell);
            }
            SerType::Func(r, args, vararg) => {
                let rh = self.dec_type(ctx, r)?;
                let ahs: Vec<TypeHandle> = args
                    .into_iter()
                    .map(|a| self.dec_type(ctx, a))
                    .collect::<Result<_, _>>()?;
                FuncType::get(ctx, rh, ahs, vararg).to_handle()
            }
            SerType::BuiltinFunc(args, res) => {
                let ahs: Vec<TypeHandle> = args
                    .into_iter()
                    .map(|a| self.dec_type(ctx, a))
                    .collect::<Result<_, _>>()?;
                let rhs: Vec<TypeHandle> = res
                    .into_iter()
                    .map(|r| self.dec_type(ctx, r))
                    .collect::<Result<_, _>>()?;
                FunctionType::get(ctx, ahs, rhs).to_handle()
            }
        };
        self.types[i] = Some(h);
        Ok(h)
    }

    fn dec_attr_obj(
        &mut self,
        ctx: &Context,
        st: &mut State,
        sa: &SerAttr,
    ) -> Result<AttrObj, String> {
        Ok(match sa {
            SerAttr::Type(t) => Box::new(TypeAttr::new(self.dec_type(ctx, *t)?)),
            SerAttr::Zero(t) => Box::new(ZeroAttr(self.dec_type(ctx, *t)?)),
            SerAttr::Undef(t) => Box::new(UndefAttr(self.dec_type(ctx, *t)?)),
            SerAttr::Poison(t) => Box::new(PoisonAttr(self.dec_type(ctx, *t)?)),
            SerAttr::Vec(vs) => {
                let elems: Vec<AttrObj> = vs
                    .iter()
                    .map(|e| self.dec_attr_obj(ctx, st, e))
                    .collect::<Result<_, _>>()?;
                Box::new(VecAttr::new(elems))
            }
            SerAttr::Dict(entries) => {
                let mut d = AttributeDict::default();
                for (k, aid) in entries {
                    let id = Identifier::try_new(k.clone())
                        .map_err(|e| format!("bad attr key {k}: {e}"))?;
                    let a = self.dec_attr(ctx, st, *aid)?;
                    d.0.insert(id, a);
                }
                Box::new(DictAttr(d))
            }
            SerAttr::LlvmAttrs(entries) => {
                let mut la = LlvmAttributesAttr::new();
                for (name, val) in entries {
                    let nv = match val {
                        SerLlvmAttrVal::Unit => LlvmAttrValue::Unit,
                        SerLlvmAttrVal::Int(i) => LlvmAttrValue::Int(*i),
                        SerLlvmAttrVal::Type(t) => LlvmAttrValue::Type(self.dec_type(ctx, *t)?),
                        SerLlvmAttrVal::Str(s) => LlvmAttrValue::Str(s.clone()),
                    };
                    la.set(name, nv);
                }
                Box::new(la)
            }
            SerAttr::Integer(t, bits) => {
                let h = self.dec_type(ctx, *t)?;
                let th = TypedHandle::<IntegerType>::from_handle(h, ctx)
                    .map_err(|_| "int attr type mismatch".to_string())?;
                let w = th.deref(ctx).width();
                let nz = std::num::NonZero::new(w as usize).ok_or("zero int width")?;
                let ap = APInt::from_u128(*bits, nz);
                Box::new(IntegerAttr::new(th, ap))
            }
            SerAttr::CaseValues(vals) => {
                let mut out = Vec::with_capacity(vals.len());
                for (t, bits) in vals {
                    let h = self.dec_type(ctx, *t)?;
                    let th = TypedHandle::<IntegerType>::from_handle(h, ctx)
                        .map_err(|_| "case attr type mismatch".to_string())?;
                    let w = th.deref(ctx).width();
                    let nz = std::num::NonZero::new(w as usize).ok_or("zero int width")?;
                    out.push(IntegerAttr::new(th, APInt::from_u128(*bits, nz)));
                }
                Box::new(CaseValuesAttr(out))
            }
            SerAttr::Identifier(s) => {
                let id = Identifier::try_new(s.clone())
                    .map_err(|e| format!("bad ident attr {s}: {e}"))?;
                Box::new(IdentifierAttr::new(id))
            }
            SerAttr::CalleeSym(sym) => {
                let mapped = self.map_sym(sym).to_string();
                let id = mint_ident(st, &mapped);
                Box::new(IdentifierAttr::new(id))
            }
            SerAttr::String(s) => Box::new(StringAttr::new(s.clone())),
            SerAttr::Bool(b) => Box::new(BoolAttr::new(*b)),
            SerAttr::FPHalf(bits) => Box::new(FPHalfAttr(Half::from_bits(*bits as u128))),
            SerAttr::FPBFloat(bits) => Box::new(FPBFloatAttr(BFloat::from_bits(*bits as u128))),
            SerAttr::FPSingle(bits) => Box::new(FPSingleAttr(Single::from_bits(*bits as u128))),
            SerAttr::FPDouble(bits) => Box::new(FPDoubleAttr(Double::from_bits(*bits as u128))),
            SerAttr::Unit => Box::new(UnitAttr::new()),
            SerAttr::OperandSegmentSizes(v) => Box::new(OperandSegmentSizesAttr(v.clone())),
            SerAttr::GivenNames(_) => Box::new(GivenNamesAttr::default()),
            SerAttr::IntOverflow(nsw, nuw) => Box::new(IntegerOverflowFlagsAttr {
                nsw: *nsw,
                nuw: *nuw,
            }),
            SerAttr::Fastmath(bits) => {
                Box::new(FastmathFlagsAttr(FastmathFlags::from_bits_truncate(*bits)))
            }
            SerAttr::GepNoWrap(bits) => {
                Box::new(GepNoWrapFlagsAttr(GepNoWrapFlags::from_bits_truncate(*bits)))
            }
            SerAttr::GepIndices(idxs) => {
                let gs = idxs
                    .iter()
                    .map(|gi| match gi {
                        SerGepIndex::Constant(c) => GepIndexAttr::Constant(*c),
                        SerGepIndex::OperandIdx(i) => GepIndexAttr::OperandIdx(*i as usize),
                    })
                    .collect();
                Box::new(GepIndicesAttr(gs))
            }
            SerAttr::InsertExtractIndices(v) => Box::new(InsertExtractValueIndicesAttr(v.clone())),
            SerAttr::Alignment(a) => Box::new(AlignmentAttr(*a)),
            SerAttr::AddressSpace(a) => Box::new(AddressSpaceAttr(*a)),
            SerAttr::Bytes(b) => Box::new(BytesAttr::new(b.clone())),
            SerAttr::ShuffleMask(m) => Box::new(ShuffleVectorMaskAttr(m.clone())),
            SerAttr::ICmpPred(v) => Box::new(de_icmp(*v).ok_or("bad icmp pred")?),
            SerAttr::FCmpPred(v) => Box::new(de_fcmp(*v).ok_or("bad fcmp pred")?),
            SerAttr::Linkage(v) => Box::new(de_llvm_linkage(*v).ok_or("bad llvm linkage")?),
            SerAttr::AtomicOrd(v) => Box::new(de_ord(*v).ok_or("bad atomic ord")?),
            SerAttr::AtomicRmwKind(v) => Box::new(de_rmw(*v).ok_or("bad atomic rmw")?),
            SerAttr::SyncScope(s) => Box::new(match s {
                None => SyncScopeAttr::System,
                Some(None) => SyncScopeAttr::SingleThread,
                Some(Some(n)) => SyncScopeAttr::NamedScope(StringAttr::new(n.clone())),
            }),
        })
    }

    fn dec_attr(&mut self, ctx: &Context, st: &mut State, idx: u32) -> Result<AttrInstId, String> {
        let i = idx as usize;
        if let Some(a) = self.attrs.get(i).copied().flatten() {
            return Ok(a);
        }
        let sa = self
            .m
            .attrs
            .get(i)
            .ok_or_else(|| format!("bad attr idx {idx}"))?
            .clone();
        let obj = self.dec_attr_obj(ctx, st, &sa)?;
        let id = attr_intern(ctx, obj);
        self.attrs[i] = Some(id);
        Ok(id)
    }

    fn dec_dict(
        &mut self,
        ctx: &Context,
        st: &mut State,
        entries: &[(String, u32)],
    ) -> Result<AttributeDict, String> {
        let mut d = AttributeDict::default();
        for (k, aid) in entries {
            let id = Identifier::try_new(k.clone()).map_err(|e| format!("bad dict key {k}: {e}"))?;
            let a = self.dec_attr(ctx, st, *aid)?;
            d.0.insert(id, a);
        }
        Ok(d)
    }

    fn dec_const(&mut self, ctx: &mut Context, st: &mut State, idx: u32) -> Result<Value, String> {
        let i = idx as usize;
        if let Some(v) = self.consts.get(i).copied().flatten() {
            return Ok(v);
        }
        let (ty_idx, sc) = self
            .m
            .consts
            .get(i)
            .ok_or_else(|| format!("bad const idx {idx}"))?
            .clone();
        let ty = self.dec_type(ctx, ty_idx)?;
        let cv = match sc {
            SerConst::Bits(b) => ConstVal::Bits(b),
            SerConst::Zero => ConstVal::Zero,
            SerConst::Undef => ConstVal::Undef,
            SerConst::Bytes(bs) => ConstVal::Bytes(bs),
            SerConst::Agg(kids) => {
                let vs: Vec<Value> = kids
                    .into_iter()
                    .map(|k| self.dec_const(ctx, st, k))
                    .collect::<Result<_, _>>()?;
                ConstVal::Agg(vs)
            }
            SerConst::Sym { sym, off } => ConstVal::Sym {
                sym: self.map_sym(&sym).to_string(),
                off,
            },
        };
        let v = UndefOp::new(ctx, ty).get_operation().deref(ctx).get_result(ctx, 0);
        st.consts.insert(v, cv);
        self.consts[i] = Some(v);
        Ok(v)
    }
}

fn mint_ident(st: &mut State, sym: &str) -> Identifier {
    if let Some(id) = st.sym_to_ident.get(sym) {
        return id.clone();
    }
    let n = st.counter;
    st.counter += 1;
    let id = Identifier::try_new(format!("f_{n}")).unwrap();
    st.ident_to_sym.insert(id.to_string(), sym.to_string());
    st.sym_to_ident.insert(sym.to_string(), id.clone());
    id
}

fn should_keep_visible(
    sym: &str,
    exported: &FxHashSet<String>,
    native_undefs: &FxHashSet<String>,
    used_or_section: bool,
) -> bool {
    if used_or_section {
        return true;
    }
    if sym.starts_with('\x01')
        || sym == "main"
        || sym == "rust_eh_personality"
        || sym.starts_with("__rust_")
        || sym.starts_with("__rustc")
        || sym.contains("rust_eh_personality")
    {
        return true;
    }
    exported.contains(sym) || native_undefs.contains(sym)
}

/// Merge multiple decoded pliron LTO modules into a single `(Context, ModuleOp,
/// State)` ready for whole-program `pliron-ir-opt` + lowering.
///
/// Returns `(ctx, module, st, any_tail_cc, stats_summary)`.
pub fn merge_modules(
    modules: &[SerModule],
    exported: &FxHashSet<String>,
    native_undefs: &FxHashSet<String>,
    target: crate::target::Target,
    optimize: bool,
) -> Result<(Context, Ptr<Operation>, State, bool, String), String> {
    // Pass 1: disambiguate per-module `Linkage::Local` symbols so they never
    // collide across CGUs or crates.
    let mut remaps: Vec<FxHashMap<String, String>> = Vec::with_capacity(modules.len());
    for (mi, m) in modules.iter().enumerate() {
        let mut r = FxHashMap::default();
        for g in &m.globals {
            if g.linkage == SerLinkage::Local && !g.name.starts_with('\x01') {
                r.insert(g.name.clone(), format!("__pliron_lto_{mi}_{}", g.name));
            }
        }
        for f in &m.funcs {
            if f.linkage == SerLinkage::Local && !f.name.starts_with('\x01') {
                r.insert(f.name.clone(), format!("__pliron_lto_{mi}_{}", f.name));
            }
        }
        remaps.push(r);
    }

    // Pass 2: resolve winning definitions and merged linkages for globals & funcs.
    struct WinGlobal {
        mi: usize,
        gi: usize,
        has_init: bool,
        linkage: SerLinkage,
        used: bool,
    }
    struct WinFunc {
        mi: usize,
        fi: usize,
        has_body: bool,
        linkage: SerLinkage,
    }
    let mut win_globals: BTreeMap<String, WinGlobal> = BTreeMap::new();
    let mut win_funcs: BTreeMap<String, WinFunc> = BTreeMap::new();
    let mut dup_bodies = 0usize;

    for (mi, m) in modules.iter().enumerate() {
        let r = &remaps[mi];
        for (gi, g) in m.globals.iter().enumerate() {
            let name = r.get(&g.name).cloned().unwrap_or_else(|| g.name.clone());
            let has_init = g.init.is_some();
            match win_globals.get_mut(&name) {
                None => {
                    win_globals.insert(
                        name,
                        WinGlobal {
                            mi,
                            gi,
                            has_init,
                            linkage: g.linkage,
                            used: g.used,
                        },
                    );
                }
                Some(w) => {
                    w.used |= g.used;
                    if !w.has_init && has_init {
                        w.mi = mi;
                        w.gi = gi;
                        w.has_init = true;
                        w.linkage = g.linkage;
                    } else if linkage_rank(g.linkage) > linkage_rank(w.linkage) {
                        w.linkage = g.linkage;
                    }
                }
            }
        }
        for (fi, f) in m.funcs.iter().enumerate() {
            let name = r.get(&f.name).cloned().unwrap_or_else(|| f.name.clone());
            let has_body = f.body.is_some();
            match win_funcs.get_mut(&name) {
                None => {
                    win_funcs.insert(
                        name,
                        WinFunc {
                            mi,
                            fi,
                            has_body,
                            linkage: f.linkage,
                        },
                    );
                }
                Some(w) => {
                    if !w.has_body && has_body {
                        w.mi = mi;
                        w.fi = fi;
                        w.has_body = true;
                        w.linkage = f.linkage;
                    } else if w.has_body && has_body {
                        dup_bodies += 1;
                        if linkage_rank(f.linkage) > linkage_rank(w.linkage) {
                            w.linkage = f.linkage;
                        }
                    } else if linkage_rank(f.linkage) > linkage_rank(w.linkage) {
                        w.linkage = f.linkage;
                    }
                }
            }
        }
    }

    // Internalize non-exported defined symbols at `-O` so cross-crate inlining,
    // sret2reg, tail-CC, IPO, and dead-fn stripping fire across the whole graph.
    let mut internalized_fns = 0usize;
    if optimize {
        for (name, w) in win_funcs.iter_mut() {
            if w.has_body
                && w.linkage != SerLinkage::Local
                && !should_keep_visible(name, exported, native_undefs, false)
            {
                w.linkage = SerLinkage::Local;
                internalized_fns += 1;
            }
        }
        for (name, w) in win_globals.iter_mut() {
            let g = &modules[w.mi].globals[w.gi];
            if w.has_init
                && w.linkage != SerLinkage::Local
                && !should_keep_visible(
                    name,
                    exported,
                    native_undefs,
                    w.used || g.section.is_some() || g.tls,
                )
            {
                w.linkage = SerLinkage::Local;
            }
        }
    }

    // Whole-program reachability pruning from exported/native-referenced/used
    // roots at `-O`: drops unreachable cyclic functions and dead vtables across
    // the merged crate graph BEFORE decoding them into `Context`.
    let mut pruned_fns = 0usize;
    let mut pruned_globals = 0usize;
    if optimize {
        let mut reachable: FxHashSet<String> = FxHashSet::default();
        let mut work: Vec<String> = Vec::new();
        let mark = |sym: &str, reachable: &mut FxHashSet<String>, work: &mut Vec<String>| {
            if reachable.insert(sym.to_string()) {
                work.push(sym.to_string());
            }
        };
        for (name, w) in &win_funcs {
            if w.linkage != SerLinkage::Local {
                mark(name, &mut reachable, &mut work);
            }
        }
        for (name, w) in &win_globals {
            let g = &modules[w.mi].globals[w.gi];
            if w.linkage != SerLinkage::Local || w.used || g.section.is_some() || g.tls {
                mark(name, &mut reachable, &mut work);
            }
        }
        for m in modules {
            if !m.eh_personality.is_empty() {
                mark(&m.eh_personality, &mut reachable, &mut work);
            }
        }

        // Helper: walk a constant index transitively and mark every referenced symbol.
        let scan_const = |m: &SerModule,
                          remap: &FxHashMap<String, String>,
                          cid: u32,
                          seen_c: &mut FxHashSet<u32>,
                          reachable: &mut FxHashSet<String>,
                          work: &mut Vec<String>| {
            let mut cstack = vec![cid];
            while let Some(c) = cstack.pop() {
                if !seen_c.insert(c) {
                    continue;
                }
                if let Some((_, sc)) = m.consts.get(c as usize) {
                    match sc {
                        SerConst::Sym { sym, .. } => {
                            let mapped = remap.get(sym).map(|s| s.as_str()).unwrap_or(sym.as_str());
                            if reachable.insert(mapped.to_string()) {
                                work.push(mapped.to_string());
                            }
                        }
                        SerConst::Agg(kids) => cstack.extend(kids.iter().copied()),
                        _ => {}
                    }
                }
            }
        };

        // Per-module constant scan memo so shared constants aren't re-walked.
        let mut seen_consts: Vec<FxHashSet<u32>> = vec![FxHashSet::default(); modules.len()];

        while let Some(sym) = work.pop() {
            if let Some(w) = win_globals.get(&sym) {
                let m = &modules[w.mi];
                let r = &remaps[w.mi];
                if let Some(cid) = m.globals[w.gi].init {
                    scan_const(m, r, cid, &mut seen_consts[w.mi], &mut reachable, &mut work);
                }
            }
            if let Some(w) = win_funcs.get(&sym)
                && w.has_body
            {
                let m = &modules[w.mi];
                let r = &remaps[w.mi];
                let body = m.funcs[w.fi].body.as_ref().unwrap();
                for sb in &body.blocks {
                    for so in &sb.ops {
                        for &vid in &so.operands {
                            if vid & CONST_BIT != 0 {
                                scan_const(
                                    m,
                                    r,
                                    vid & !CONST_BIT,
                                    &mut seen_consts[w.mi],
                                    &mut reachable,
                                    &mut work,
                                );
                            }
                        }
                        if let Some(vid) = so.ne_null
                            && vid & CONST_BIT != 0
                        {
                            scan_const(
                                m,
                                r,
                                vid & !CONST_BIT,
                                &mut seen_consts[w.mi],
                                &mut reachable,
                                &mut work,
                            );
                        }
                        if let Some(vid) = so.eq_null
                            && vid & CONST_BIT != 0
                        {
                            scan_const(
                                m,
                                r,
                                vid & !CONST_BIT,
                                &mut seen_consts[w.mi],
                                &mut reachable,
                                &mut work,
                            );
                        }
                        if let Some(ci) = &so.call
                            && let Some(csym) = &ci.callee
                        {
                            let mapped = r.get(csym).map(|s| s.as_str()).unwrap_or(csym.as_str());
                            if reachable.insert(mapped.to_string()) {
                                work.push(mapped.to_string());
                            }
                        }
                        for &(_, aid) in &so.attrs {
                            if let Some(SerAttr::CalleeSym(csym)) = m.attrs.get(aid as usize) {
                                let mapped =
                                    r.get(csym).map(|s| s.as_str()).unwrap_or(csym.as_str());
                                if reachable.insert(mapped.to_string()) {
                                    work.push(mapped.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        let before_f = win_funcs.len();
        win_funcs.retain(|name, w| !w.has_body || reachable.contains(name));
        pruned_fns = before_f - win_funcs.len();

        let before_g = win_globals.len();
        win_globals.retain(|name, w| !w.has_init || reachable.contains(name));
        pruned_globals = before_g - win_globals.len();
    }

    // Pass 3: reconstruct into one Context + ModuleOp + State.
    let mut ctx = Context::new();
    let module = ModuleOp::new(&mut ctx, Identifier::try_new("m_pliron_lto".to_string()).unwrap())
        .get_operation();
    let mut st = State {
        target,
        panic_abort: modules.iter().all(|m| m.panic_abort),
        unopt: !optimize,
        deadunopt_on: pliron_cfg::pass_enabled("PLIRON_DEADUNOPT"),
        earlydead: pliron_cfg::pass_enabled("PLIRON_EARLYDEAD")
            && pliron_cfg::env_get("PLIRON_OPT_FNS").is_none(),
        deadfree: pliron_cfg::env_is("PLIRON_DEADFREE", "1"),
        xcgufn_kill: pliron_cfg::env_is("PLIRON_XCGUFN_KILL", "1"),
        cgu: "pliron_lto".to_string(),
        ..State::default()
    };

    for m in modules {
        if st.eh_personality.is_empty() && !m.eh_personality.is_empty() {
            st.eh_personality = m.eh_personality.clone();
        }
    }
    for (mi, m) in modules.iter().enumerate() {
        let r = &remaps[mi];
        for (k, v) in &m.extern_bytes {
            let nk = r.get(k).cloned().unwrap_or_else(|| k.clone());
            st.extern_bytes
                .entry(nk)
                .or_insert_with(|| Arc::from(v.as_slice()));
        }
        for (k, al) in &m.fn_align {
            let nk = r.get(k).cloned().unwrap_or_else(|| k.clone());
            let e = st.fn_align.entry(nk).or_insert(*al);
            if *al > *e {
                *e = *al;
            }
        }
    }

    let mut decoders: Vec<ModDecoder<'_>> = modules
        .iter()
        .zip(&remaps)
        .map(|(m, r)| ModDecoder::new(m, r))
        .collect();

    // 3a. Reconstruct all globals.
    for (name, w) in &win_globals {
        let g = &modules[w.mi].globals[w.gi];
        let dec = &mut decoders[w.mi];
        let ty = dec.dec_type(&ctx, g.ty)?;
        let init = match g.init {
            Some(cid) => Some(dec.dec_const(&mut ctx, &mut st, cid)?),
            None => None,
        };
        st.globals.insert(
            name.clone(),
            GlobalInfo {
                ty,
                init,
                align: g.align,
                mutable: g.mutable,
                tls: g.tls,
                linkage: de_linkage(w.linkage),
                used: w.used,
                section: g.section.clone(),
            },
        );
    }

    // 3b. Declare all functions (FuncOp shells) into the merged ModuleOp.
    let mut any_tail_cc = false;
    let mod_body = ModuleOp::from_operation(module).get_body(&ctx, 0);
    let mut fn_ops: Vec<(String, usize, usize, Ptr<Operation>)> = Vec::with_capacity(win_funcs.len());
    for (name, w) in &win_funcs {
        let f = &modules[w.mi].funcs[w.fi];
        let dec = &mut decoders[w.mi];
        let ty = dec.dec_type(&ctx, f.ty)?;
        let sret_ty = match f.sret_ty {
            Some(t) => Some(dec.dec_type(&ctx, t)?),
            None => None,
        };
        let id = mint_ident(&mut st, name);
        let fty = TypedHandle::<FuncType>::from_handle(ty, &ctx)
            .map_err(|_| format!("func {name} non-FuncType"))?;
        let op = FuncOp::new(&mut ctx, id, fty).get_operation();
        op.insert_at_back(mod_body, &ctx);
        any_tail_cc |= f.tail_cc;
        st.funcs.insert(
            name.clone(),
            FuncInfo {
                op,
                ty,
                linkage: de_linkage(w.linkage),
                exts: de_exts(&f.exts),
                no_inline: f.no_inline,
                always_inline: f.always_inline,
                inline_hint: f.inline_hint,
                cold: f.cold,
                nounwind: f.nounwind,
                odr: f.odr,
                sret_ty,
                frozen: f.frozen.clone(),
                noalias: f.noalias.clone(),
                nonnull: f.nonnull.clone(),
                ret_nonnull: f.ret_nonnull,
                nparams: f.nparams,
                tail_cc: f.tail_cc,
                target_features: f.target_features,
            },
        );
        if w.has_body {
            fn_ops.push((name.clone(), w.mi, w.fi, op));
        }
    }

    // 3c. Reconstruct winning function bodies.
    let total_bodies = fn_ops.len();
    for (_name, mi, fi, dst_func) in fn_ops {
        let body = modules[mi].funcs[fi].body.as_ref().unwrap();
        let dec = &mut decoders[mi];
        decode_body(&mut ctx, &mut st, dec, dst_func, body)?;
    }

    let summary = format!(
        "{} IR mods -> {total_bodies} fns ({internalized_fns} internalized, {pruned_fns} pruned, {dup_bodies} ODR deduped), {} globals ({pruned_globals} pruned)",
        modules.len(),
        win_globals.len()
    );
    Ok((ctx, module, st, any_tail_cc, summary))
}

fn decode_body(
    ctx: &mut Context,
    st: &mut State,
    dec: &mut ModDecoder<'_>,
    dst_func: Ptr<Operation>,
    body: &SerBody,
) -> Result<(), String> {
    let region = if dst_func.deref(ctx).num_regions() == 0 {
        Operation::add_region(dst_func, ctx)
    } else {
        dst_func.deref(ctx).get_region(ctx, 0)
    };

    // Phase 1: create all BasicBlock shells and record block-arg Values.
    let mut blocks: Vec<Ptr<BasicBlock>> = Vec::with_capacity(body.blocks.len());
    let mut vals: Vec<Value> = Vec::new();
    for sb in &body.blocks {
        let arg_types: Vec<TypeHandle> = sb
            .arg_types
            .iter()
            .map(|&t| dec.dec_type(ctx, t))
            .collect::<Result<_, _>>()?;
        let label = sb
            .label
            .as_ref()
            .map(|s| Identifier::try_new(s.clone()).map_err(|e| e.to_string()))
            .transpose()?;
        let attrs = dec.dec_dict(ctx, st, &sb.attrs)?;
        let nb = BasicBlock::new(ctx, label, arg_types);
        nb.insert_at_back(region, ctx);
        nb.deref_mut(ctx).set_attr_dict(attrs);
        for a in nb.deref(ctx).arguments(ctx) {
            vals.push(a);
        }
        blocks.push(nb);
    }

    // Phase 2: create all Operation shells (empty operands) and record results.
    let mut ops_out: Vec<Vec<Ptr<Operation>>> = Vec::with_capacity(body.blocks.len());
    for (bi, sb) in body.blocks.iter().enumerate() {
        let nb = blocks[bi];
        let mut bops = Vec::with_capacity(sb.ops.len());
        for so in &sb.ops {
            let info = op_info_by_name(&so.opid)
                .ok_or_else(|| format!("unknown opid {}", so.opid))?;
            let result_types: Vec<TypeHandle> = so
                .result_types
                .iter()
                .map(|&t| dec.dec_type(ctx, t))
                .collect::<Result<_, _>>()?;
            let successors: Vec<Ptr<BasicBlock>> = so
                .successors
                .iter()
                .map(|&si| {
                    blocks
                        .get(si as usize)
                        .copied()
                        .ok_or_else(|| format!("bad succ {si}"))
                })
                .collect::<Result<_, _>>()?;
            let attrs = dec.dec_dict(ctx, st, &so.attrs)?;
            let new_op = Operation::new(
                ctx,
                info,
                result_types,
                Vec::with_capacity(so.operands.len()),
                successors,
                0,
            );
            new_op.deref_mut(ctx).set_attr_dict(ctx, &attrs);
            new_op.insert_at_back(nb, ctx);
            for r in new_op.deref(ctx).results(ctx) {
                vals.push(r);
            }
            bops.push(new_op);
        }
        ops_out.push(bops);
    }

    // Phase 3: wire operands and restore State side-table annotations.
    let resolve_val = |ctx: &mut Context,
                       st: &mut State,
                       dec: &mut ModDecoder<'_>,
                       vals: &[Value],
                       vid: u32|
     -> Result<Value, String> {
        if vid & CONST_BIT != 0 {
            dec.dec_const(ctx, st, vid & !CONST_BIT)
        } else {
            vals.get(vid as usize)
                .copied()
                .ok_or_else(|| format!("bad val id {vid}"))
        }
    };

    for (bi, sb) in body.blocks.iter().enumerate() {
        for (oi, so) in sb.ops.iter().enumerate() {
            let op = ops_out[bi][oi];
            let operands: Vec<Value> = so
                .operands
                .iter()
                .map(|&vid| resolve_val(ctx, st, dec, &vals, vid))
                .collect::<Result<_, _>>()?;
            Operation::set_operands(op, ctx, operands);
            if let Some((sz, al)) = so.alloca {
                let rv = op.deref(ctx).get_result(ctx, 0);
                st.allocas.insert(rv, (sz, al));
            }
            if let Some(ci) = &so.call {
                let fn_ty = dec.dec_type(ctx, ci.fn_ty)?;
                let cc = match ci.cc {
                    Some(c) => Some(de_cc(c).ok_or("bad callconv")?),
                    None => None,
                };
                let callee = ci.callee.as_ref().map(|s| dec.map_sym(s).to_string());
                st.calls.insert(
                    op,
                    CallInfo {
                        fn_ty,
                        exts: de_exts(&ci.exts),
                        foreign: ci.foreign,
                        cc,
                        tail: ci.tail,
                        nocap: ci.nocap.as_ref().map(|v| v.clone().into_boxed_slice()),
                        sret_nocap: ci.sret_nocap,
                        arg_extent: ci.arg_extent.as_ref().map(|v| v.clone().into_boxed_slice()),
                        arg_noalias: ci.arg_noalias.as_ref().map(|v| v.clone().into_boxed_slice()),
                        arg_byval_ro: ci.arg_byval_ro.as_ref().map(|v| v.clone().into_boxed_slice()),
                        arg_ro: ci.arg_ro.as_ref().map(|v| v.clone().into_boxed_slice()),
                        bb: ci.bb,
                        callee,
                        noret: ci.noret,
                    },
                );
            }
            if let Some(intr) = &so.intrinsic {
                st.intrinsics.insert(op, intr.clone());
            }
            if let Some(k) = so.rmw {
                st.rmw.insert(op, de_rmw(k).ok_or("bad rmw kind")?);
            }
            if let Some((lp_idx, is_catch)) = so.invoke {
                let lp = *blocks
                    .get(lp_idx as usize)
                    .ok_or_else(|| format!("bad invoke lp {lp_idx}"))?;
                st.invokes.insert(ctx, op, (lp, is_catch));
            }
            if so.flags & 1 != 0 {
                st.volatile.insert(op);
            }
            if so.flags & 2 != 0 {
                st.nonnull.insert(op);
            }
            if so.flags & 4 != 0 {
                st.invariant.insert(op);
            }
            if so.flags & 8 != 0 {
                st.inbounds.insert(op);
            }
            if let Some(vid) = so.ne_null {
                let v = resolve_val(ctx, st, dec, &vals, vid)?;
                st.ne_null.insert(op, v);
            }
            if let Some(vid) = so.eq_null {
                let v = resolve_val(ctx, st, dec, &vals, vid)?;
                st.eq_null.insert(op, v);
            }
            if let Some(exp) = so.expect {
                st.expect.insert(op, exp);
            }
        }
    }

    Ok(())
}
