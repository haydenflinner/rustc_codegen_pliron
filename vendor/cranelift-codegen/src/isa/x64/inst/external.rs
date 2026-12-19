//! Interface with the external assembler crate.

use super::{
    Amode, Gpr, Inst, LabelUse, MachBuffer, MachLabel, OperandVisitor, OperandVisitorImpl,
    SyntheticAmode, VCodeConstant, WritableGpr, WritableXmm, Xmm, args::FromWritableReg,
};
use crate::{Reg, Writable, ir::TrapCode};
use alloc::string::String;
use cranelift_assembler_x64 as asm;
use regalloc2::{OperandConstraint, OperandKind, OperandPos, PReg, RegClass};

/// Define the types of registers Cranelift will use.
#[derive(Clone, Debug)]
pub struct CraneliftRegisters;
impl asm::Registers for CraneliftRegisters {
    type ReadGpr = Gpr;
    type ReadWriteGpr = PairedGpr;
    type WriteGpr = WritableGpr;
    type ReadXmm = Xmm;
    type ReadWriteXmm = PairedXmm;
    type WriteXmm = WritableXmm;
}

/// Convenience type alias of `asm::inst::Inst` with `R = CraneliftRegisters`
/// filled in.
pub type AsmInst = asm::inst::Inst<CraneliftRegisters>;

/// A pair of registers, one for reading and one for writing.
///
/// Due to how Cranelift's SSA form, we must track the read and write registers
/// separately prior to register allocation. Once register allocation is
/// complete, we expect the hardware encoding for both `read` and `write` to be
/// the same.
#[derive(Clone, Copy, Debug, PartialEq)]
#[expect(missing_docs, reason = "self-describing variants")]
pub struct PairedGpr {
    pub read: Gpr,
    pub write: WritableGpr,
}

impl From<WritableGpr> for PairedGpr {
    fn from(wgpr: WritableGpr) -> Self {
        let read = wgpr.to_reg();
        let write = wgpr;
        Self { read, write }
    }
}

/// For ABI ergonomics.
impl From<WritableGpr> for asm::Gpr<PairedGpr> {
    fn from(wgpr: WritableGpr) -> Self {
        asm::Gpr::new(wgpr.into())
    }
}

// For ABI ergonomics.
impl From<Writable<Reg>> for asm::GprMem<PairedGpr, Gpr> {
    fn from(wgpr: Writable<Reg>) -> Self {
        assert!(wgpr.to_reg().class() == RegClass::Int);
        let wgpr = WritableGpr::from_writable_reg(wgpr).unwrap();
        Self::Gpr(wgpr.into())
    }
}

// For ABI ergonomics.
impl From<Reg> for asm::GprMem<Gpr, Gpr> {
    fn from(gpr: Reg) -> Self {
        assert!(gpr.class() == RegClass::Int);
        let gpr = Gpr::unwrap_new(gpr);
        Self::Gpr(gpr)
    }
}

// For ABI ergonomics.
impl From<Writable<Reg>> for asm::GprMem<Gpr, Gpr> {
    fn from(wgpr: Writable<Reg>) -> Self {
        wgpr.to_reg().into()
    }
}

// For ABI ergonomics.
impl From<Writable<Reg>> for asm::Gpr<PairedGpr> {
    fn from(wgpr: Writable<Reg>) -> Self {
        assert!(wgpr.to_reg().class() == RegClass::Int);
        let wgpr = WritableGpr::from_writable_reg(wgpr).unwrap();
        Self::new(wgpr.into())
    }
}

impl From<Writable<Reg>> for asm::Gpr<WritableGpr> {
    fn from(wgpr: Writable<Reg>) -> Self {
        assert!(wgpr.to_reg().class() == RegClass::Int);
        let wgpr = WritableGpr::from_writable_reg(wgpr).unwrap();
        Self::new(wgpr)
    }
}

impl asm::AsReg for PairedGpr {
    fn enc(&self) -> u8 {
        let PairedGpr { read, write } = self;
        let read = enc_gpr(read);
        let write = enc_gpr(&write.to_reg());
        assert_eq!(read, write);
        write
    }

    fn to_string(&self, size: Option<asm::Size>) -> String {
        if self.read.is_real() {
            asm::gpr::enc::to_string(self.enc(), size.unwrap()).into()
        } else {
            let read = self.read.to_reg();
            let write = self.write.to_reg().to_reg();
            format!("(%{write:?} <- %{read:?})")
        }
    }

    fn new(_: u8) -> Self {
        panic!("disallow creation of new assembler registers")
    }
}

/// A pair of XMM registers, one for reading and one for writing.
#[derive(Clone, Copy, Debug, PartialEq)]
#[expect(missing_docs, reason = "self-describing variants")]
pub struct PairedXmm {
    pub read: Xmm,
    pub write: WritableXmm,
}

impl From<WritableXmm> for PairedXmm {
    fn from(wxmm: WritableXmm) -> Self {
        let read = wxmm.to_reg();
        let write = wxmm;
        Self { read, write }
    }
}

/// For ABI ergonomics.
impl From<WritableXmm> for asm::Xmm<PairedXmm> {
    fn from(wgpr: WritableXmm) -> Self {
        asm::Xmm::new(wgpr.into())
    }
}

// For emission ergonomics.
impl From<Writable<Reg>> for asm::Xmm<PairedXmm> {
    fn from(wxmm: Writable<Reg>) -> Self {
        assert!(wxmm.to_reg().class() == RegClass::Float);
        let wxmm = WritableXmm::from_writable_reg(wxmm).unwrap();
        Self::new(wxmm.into())
    }
}

// For emission ergonomics.
impl From<Reg> for asm::Xmm<Xmm> {
    fn from(xmm: Reg) -> Self {
        assert!(xmm.class() == RegClass::Float);
        let xmm = Xmm::unwrap_new(xmm);
        Self::new(xmm)
    }
}

// For emission ergonomics.
impl From<Reg> for asm::XmmMem<Xmm, Gpr> {
    fn from(xmm: Reg) -> Self {
        assert!(xmm.class() == RegClass::Float);
        let xmm = Xmm::unwrap_new(xmm);
        Self::Xmm(xmm)
    }
}

impl asm::AsReg for PairedXmm {
    fn enc(&self) -> u8 {
        let PairedXmm { read, write } = self;
        let read = enc_xmm(read);
        let write = enc_xmm(&write.to_reg());
        assert_eq!(read, write);
        write
    }

    fn to_string(&self, size: Option<asm::Size>) -> String {
        assert!(size.is_none(), "XMM registers do not have size variants");
        if self.read.is_real() {
            asm::xmm::enc::to_string(self.enc()).into()
        } else {
            let read = self.read.to_reg();
            let write = self.write.to_reg().to_reg();
            format!("(%{write:?} <- %{read:?})")
        }
    }

    fn new(_: u8) -> Self {
        panic!("disallow creation of new assembler registers")
    }
}

/// This bridges the gap between codegen and assembler for general purpose register types.
impl asm::AsReg for Gpr {
    fn enc(&self) -> u8 {
        enc_gpr(self)
    }

    fn to_string(&self, size: Option<asm::Size>) -> String {
        if self.is_real() {
            asm::gpr::enc::to_string(self.enc(), size.unwrap()).into()
        } else {
            format!("%{:?}", self.to_reg())
        }
    }

    fn new(_: u8) -> Self {
        panic!("disallow creation of new assembler registers")
    }
}

/// This bridges the gap between codegen and assembler for xmm register types.
impl asm::AsReg for Xmm {
    fn enc(&self) -> u8 {
        enc_xmm(self)
    }

    fn to_string(&self, size: Option<asm::Size>) -> String {
        assert!(size.is_none(), "XMM registers do not have size variants");
        if self.is_real() {
            asm::xmm::enc::to_string(self.enc()).into()
        } else {
            format!("%{:?}", self.to_reg())
        }
    }

    fn new(_: u8) -> Self {
        panic!("disallow creation of new assembler registers")
    }
}

/// A helper method for extracting the hardware encoding of a general purpose register.
#[inline]
fn enc_gpr(gpr: &Gpr) -> u8 {
    if let Some(real) = gpr.to_reg().to_real_reg() {
        real.hw_enc()
    } else {
        unreachable!()
    }
}

/// A helper method for extracting the hardware encoding of an xmm register.
#[inline]
fn enc_xmm(xmm: &Xmm) -> u8 {
    if let Some(real) = xmm.to_reg().to_real_reg() {
        real.hw_enc()
    } else {
        unreachable!()
    }
}

thread_local! {
    // PLIRON X64_ANYMEM: generated instruction currently being visited.
    static CURRENT_ASM_INST: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

fn current_asm_inst() -> Option<&'static str> {
    CURRENT_ASM_INST.with(|c| c.get())
}

// PLIRON X64_ANYMEM (default on, `PLIRON_X64_ANYMEM=0` off): exact
// instructions whose read-only r/m operand has identical register and memory
// semantics. Shape alone is insufficient: `bt` shares `test`'s shape but its
// memory form indexes a bit string rather than using modulo-register semantics.
fn x64_anymem_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_X64_ANYMEM").as_deref() != Ok("0"))
}

fn x64_anymem_inst() -> bool {
    if !x64_anymem_enabled() {
        return false;
    }
    let Some(inst) = current_asm_inst() else {
        return false;
    };
    if inst.starts_with("cmov") && inst.ends_with("_rm") {
        return true;
    }
    let width_rm = |stem: &str| {
        inst.strip_prefix(stem)
            .is_some_and(|rest| matches!(rest, "b_rm" | "w_rm" | "l_rm" | "q_rm"))
    };
    if ["add", "adc", "and", "or", "sbb", "sub", "xor"]
        .iter()
        .any(|stem| width_rm(stem))
    {
        return true;
    }
    let cmp_test = |stem: &str| {
        inst.strip_prefix(stem).is_some_and(|rest| {
            matches!(
                rest,
                "b_rm" | "w_rm" | "l_rm" | "q_rm" | "b_mr" | "w_mr" | "l_mr" | "q_mr"
            )
        })
    };
    if cmp_test("cmp") || cmp_test("test") {
        return true;
    }
    matches!(
        inst,
        "cmpb_mi"
            | "cmpw_mi"
            | "cmpl_mi"
            | "cmpq_mi"
            | "cmpw_mi_sxb"
            | "cmpl_mi_sxb"
            | "cmpq_mi_sxb"
            | "testb_mi"
            | "testw_mi"
            | "testl_mi"
            | "testq_mi"
            | "imulb_m"
            | "imulw_m"
            | "imull_m"
            | "imulq_m"
            | "imulw_rm"
            | "imull_rm"
            | "imulq_rm"
            | "imulw_rmi"
            | "imull_rmi"
            | "imulq_rmi_sxl"
            | "imulw_rmi_sxb"
            | "imull_rmi_sxb"
            | "imulq_rmi_sxb"
    )
}

// PLIRON X64_ANYMEM_XMM (default on, `PLIRON_X64_ANYMEM_XMM=0` off):
// extension forms over the integer ANYMEM baseline. The XMM whitelist has two
// disjoint parts:
//
// * scalar `ss`/`sd` forms, legacy SSE included: their memory operands are
//   only 4 or 8 bytes and have no 16-byte alignment requirement;
// * VEX-encoded AVX/AVX2 forms: VEX memory operands do not require 16/32-byte
//   alignment.
//
// Legacy SSE 128-bit packed forms (`addps`, `paddd`, `pand`, ...) are
// deliberately absent: their memory operands must be 16-byte aligned, and x64
// spill slots are only word-aligned in leaf/frameless functions (an odd number
// of pushes or a frame without calls can leave RSP at 8 mod 16). Even when a
// particular frame happens to be aligned, allocation-time operand constraints
// are chosen before the final frame layout is known, so there is no sound
// global fold for those forms.
fn x64_anymem_xmm_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    x64_anymem_enabled()
        && *ON.get_or_init(|| std::env::var("PLIRON_X64_ANYMEM_XMM").as_deref() != Ok("0"))
}

fn x64_anymem_gpr_ext_inst() -> bool {
    if !x64_anymem_xmm_enabled() {
        return false;
    }
    let Some(inst) = current_asm_inst() else {
        return false;
    };
    matches!(
        inst,
        // Extending moves read only the exact low 8/16/32 bits of the
        // little-endian 64-bit spill slot.
        "movsbw_rm" | "movsbl_rm" | "movsbq_rm"
            | "movsww_rm" | "movswl_rm" | "movswq_rm" | "movslq_rm"
            | "movzbw_rm" | "movzbl_rm" | "movzbq_rm"
            | "movzww_rm" | "movzwl_rm" | "movzwq_rm"
            // Bit scans and counts have identical register and memory source
            // semantics (including their zero-input behavior).
            | "bsfw_rm" | "bsfl_rm" | "bsfq_rm"
            | "bsrw_rm" | "bsrl_rm" | "bsrq_rm"
            | "tzcntw_a" | "tzcntl_a" | "tzcntq_a"
            | "lzcntw_rm" | "lzcntl_rm" | "lzcntq_rm"
            | "popcntw_rm" | "popcntl_rm" | "popcntq_rm"
            // BMI/BMI2 three-register forms with one read-only r/m source.
            | "mulxl_rvm" | "mulxq_rvm"
            | "andnl_rvm" | "andnq_rvm"
            | "bzhil_rmv" | "bzhiq_rmv"
            | "shlxl_rmv" | "shlxq_rmv"
            | "shrxl_rmv" | "shrxq_rmv"
            | "sarxl_rmv" | "sarxq_rmv"
            | "blsrl_vm" | "blsrq_vm"
            | "blsmskl_vm" | "blsmskq_vm"
            | "blsil_vm" | "blsiq_vm"
            | "rorxl_rmi" | "rorxq_rmi"
            // Integer-to-float conversions read their GPR r/m source only.
            | "cvtsi2ssl_a" | "cvtsi2ssq_a" | "cvtsi2sdl_a" | "cvtsi2sdq_a"
            | "vcvtsi2ssl_b" | "vcvtsi2ssq_b" | "vcvtsi2sdl_b" | "vcvtsi2sdq_b"
            // GPR-to-XMM transfers read only the low 32/64 bits.
            | "movd_a" | "movq_a" | "vmovd_a" | "vmovq_a"
    )
}

fn x64_anymem_xmm_inst() -> bool {
    if !x64_anymem_xmm_enabled() {
        return false;
    }
    let Some(inst) = current_asm_inst() else {
        return false;
    };
    matches!(
        inst,
        // Scalar floating point, both legacy SSE and VEX AVX. These memory
        // operands are dword/qword and never require 16-byte alignment.
        "addss_a" | "addsd_a" | "subss_a" | "subsd_a"
            | "mulss_a" | "mulsd_a" | "divss_a" | "divsd_a"
            | "minss_a" | "minsd_a" | "maxss_a" | "maxsd_a"
            | "sqrtss_a" | "sqrtsd_a" | "ucomiss_a" | "ucomisd_a"
            | "cmpss_a" | "cmpsd_a" | "cvtss2sd_a" | "cvtsd2ss_a"
            | "cvtss2si_a" | "cvtss2si_aq" | "cvtsd2si_a" | "cvtsd2si_aq"
            | "cvttss2si_a" | "cvttss2si_aq" | "cvttsd2si_a" | "cvttsd2si_aq"
            | "vaddss_b" | "vaddsd_b" | "vsubss_b" | "vsubsd_b"
            | "vmulss_b" | "vmulsd_b" | "vdivss_b" | "vdivsd_b"
            | "vminss_b" | "vminsd_b" | "vmaxss_b" | "vmaxsd_b"
            | "vsqrtss_b" | "vsqrtsd_b" | "vucomiss_a" | "vucomisd_a"
            | "vcmpss_b" | "vcmpsd_b" | "vcvtss2sd_b" | "vcvtsd2ss_b"
            | "vcvtss2si_a" | "vcvtss2si_aq" | "vcvtsd2si_a" | "vcvtsd2si_aq"
            | "vcvttss2si_a" | "vcvttss2si_aq" | "vcvttsd2si_a" | "vcvttsd2si_aq"
            // VEX packed floating-point arithmetic/bitwise forms, xmm and ymm.
            | "vaddps_b" | "vaddpd_b" | "vsubps_b" | "vsubpd_b"
            | "vmulps_b" | "vmulpd_b" | "vdivps_b" | "vdivpd_b"
            | "vminps_b" | "vminpd_b" | "vmaxps_b" | "vmaxpd_b"
            | "vsqrtps_b" | "vsqrtpd_b" | "vcmpps_b" | "vcmppd_b"
            | "vandps_b" | "vandpd_b" | "vandnps_b" | "vandnpd_b"
            | "vorps_b" | "vorpd_b" | "vxorps_b" | "vxorpd_b"
            | "vandps_y" | "vandpd_y" | "vandnps_y" | "vandnpd_y"
            | "vorps_y" | "vorpd_y" | "vxorps_y" | "vxorpd_y"
            | "vaddps_y" | "vaddpd_y" | "vsubps_y" | "vsubpd_y"
            | "vmulps_y" | "vmulpd_y" | "vdivps_y" | "vdivpd_y"
            | "vminps_y" | "vminpd_y" | "vmaxps_y" | "vmaxpd_y"
            | "vsqrtps_y" | "vsqrtpd_y"
            // VEX packed integer arithmetic/bitwise/comparison forms, xmm and ymm.
            | "vpaddb_b" | "vpaddw_b" | "vpaddd_b" | "vpaddq_b"
            | "vpaddsb_b" | "vpaddsw_b" | "vpaddusb_b" | "vpaddusw_b"
            | "vpsubb_b" | "vpsubw_b" | "vpsubd_b" | "vpsubq_b"
            | "vpsubsb_b" | "vpsubsw_b" | "vpsubusb_b" | "vpsubusw_b"
            | "vpand_b" | "vpandn_b" | "vpor_b" | "vpxor_b"
            | "vpcmpeqb_b" | "vpcmpeqw_b" | "vpcmpeqd_b" | "vpcmpeqq_b"
            | "vpcmpgtb_b" | "vpcmpgtw_b" | "vpcmpgtd_b" | "vpcmpgtq_b"
            | "vpmullw_b" | "vpmulld_b" | "vpmuldq_b" | "vpmuludq_b"
            | "vpmulhw_b" | "vpmulhuw_b" | "vpmulhrsw_b"
            | "vpminsb_b" | "vpminsw_b" | "vpminsd_b"
            | "vpminub_b" | "vpminuw_b" | "vpminud_b"
            | "vpmaxsb_b" | "vpmaxsw_b" | "vpmaxsd_b"
            | "vpmaxub_b" | "vpmaxuw_b" | "vpmaxud_b"
            | "vpavgb_b" | "vpavgw_b"
            | "vpabsb_a" | "vpabsw_a" | "vpabsd_a"
            | "vpsllw_c" | "vpslld_c" | "vpsllq_c"
            | "vpsrlw_c" | "vpsrld_c" | "vpsrlq_c" | "vpsraw_c" | "vpsrad_c"
            | "vpaddb_y" | "vpaddw_y" | "vpaddd_y" | "vpaddq_y"
            | "vpaddsb_y" | "vpaddsw_y" | "vpaddusb_y" | "vpaddusw_y"
            | "vpsubb_y" | "vpsubw_y" | "vpsubd_y" | "vpsubq_y"
            | "vpsubsb_y" | "vpsubsw_y" | "vpsubusb_y" | "vpsubusw_y"
            | "vpand_y" | "vpandn_y" | "vpor_y" | "vpxor_y"
            | "vpcmpeqb_y" | "vpcmpeqw_y" | "vpcmpeqd_y" | "vpcmpeqq_y"
            | "vpcmpgtb_y" | "vpcmpgtw_y" | "vpcmpgtd_y" | "vpcmpgtq_y"
            | "vpmullw_y" | "vpmulld_y" | "vpmuldq_y" | "vpmuludq_y"
            | "vpmulhw_y" | "vpmulhuw_y"
            | "vpminsb_y" | "vpminsw_y" | "vpminsd_y"
            | "vpminub_y" | "vpminuw_y" | "vpminud_y"
            | "vpmaxsb_y" | "vpmaxsw_y" | "vpmaxsd_y"
            | "vpmaxub_y" | "vpmaxuw_y" | "vpmaxud_y"
            | "vpavgb_y" | "vpavgw_y" | "vpabsb_y" | "vpabsw_y" | "vpabsd_y"
            | "vpsllw_y" | "vpslld_y" | "vpsllq_y"
            | "vpsrlw_y" | "vpsrld_y" | "vpsrlq_y" | "vpsraw_y" | "vpsrad_y"
    )
}

fn x64_anymem_amode(simm32: i32) -> asm::Amode<Gpr> {
    asm::Amode::ImmReg {
        base: Gpr::RSP,
        simm32: asm::AmodeOffsetPlusKnownOffset {
            simm32: simm32.into(),
            offset: Some(offsets::KEY_SPILL_OFFSET),
        },
        trap: None,
    }
}

/// A wrapper to implement the `cranelift-assembler-x64` register allocation trait,
/// `RegallocVisitor`, in terms of the trait used in Cranelift,
/// `OperandVisitor`.
pub(crate) struct RegallocVisitor<'a, T>
where
    T: OperandVisitorImpl,
{
    pub collector: &'a mut T,
}

impl<'a, T: OperandVisitor> asm::RegisterVisitor<CraneliftRegisters> for RegallocVisitor<'a, T> {
    fn start_instruction(&mut self, name: &'static str) {
        CURRENT_ASM_INST.with(|c| c.set(Some(name)));
    }

    fn read_gpr(&mut self, reg: &mut Gpr) {
        self.collector.reg_use(reg);
    }

    fn read_gpr_mem(&mut self, op: &mut asm::GprMem<Gpr, Gpr>) {
        match op {
            asm::GprMem::Gpr(reg) => {
                if (x64_anymem_inst() || x64_anymem_gpr_ext_inst()) && !reg.to_reg().is_real() {
                    self.collector.add_operand(
                        reg.as_mut(),
                        OperandConstraint::Any,
                        OperandKind::Use,
                        OperandPos::Early,
                    );
                } else {
                    self.collector.reg_use(reg);
                }
                // A stack allocation leaves the byte offset in vcode's
                // synchronous side channel; consume it exactly here. GPR
                // spill slots are little-endian word stores, so low-width
                // reads are exact.
                if let Some(off) = crate::machinst::vcode::take_anymem_spill_offset() {
                    let off = i32::try_from(off).expect("x64 anymem spill offset does not fit i32");
                    *op = asm::GprMem::Mem(x64_anymem_amode(off));
                }
            }
            asm::GprMem::Mem(amode) => self.read_amode(amode),
        }
    }

    fn read_write_gpr(&mut self, reg: &mut PairedGpr) {
        let PairedGpr { read, write } = reg;
        self.collector.reg_use(read);
        self.collector.reg_reuse_def(write, 0);
    }

    fn write_gpr(&mut self, reg: &mut WritableGpr) {
        self.collector.reg_def(reg);
    }

    fn fixed_read_gpr(&mut self, reg: &mut Gpr, enc: u8) {
        self.collector
            .reg_fixed_use(reg, fixed_reg(enc, RegClass::Int));
    }

    fn fixed_read_write_gpr(&mut self, reg: &mut PairedGpr, enc: u8) {
        let PairedGpr { read, write } = reg;
        self.collector
            .reg_fixed_use(read, fixed_reg(enc, RegClass::Int));
        self.collector
            .reg_fixed_def(write, fixed_reg(enc, RegClass::Int));
    }

    fn fixed_write_gpr(&mut self, reg: &mut WritableGpr, enc: u8) {
        self.collector
            .reg_fixed_def(reg, fixed_reg(enc, RegClass::Int));
    }

    fn read_xmm(&mut self, reg: &mut Xmm) {
        self.collector.reg_use(reg);
    }

    fn read_xmm_mem(&mut self, op: &mut asm::XmmMem<Xmm, Gpr>) {
        match op {
            asm::XmmMem::Xmm(reg) => {
                if x64_anymem_xmm_inst() && !reg.to_reg().is_real() {
                    self.collector.add_operand(
                        reg.as_mut(),
                        OperandConstraint::Any,
                        OperandKind::Use,
                        OperandPos::Early,
                    );
                } else {
                    self.collector.reg_use(reg);
                }
                // As with GPRs, consume the synchronous spill-offset side
                // channel exactly here. x64 float-class spill slots are at
                // least 16 bytes (32/64 in wide-vector functions) and stores
                // are little-endian lane order, so every whitelisted scalar
                // access and every VEX xmm/ymm access reads the same low bytes
                // that the register form would have used.
                if let Some(off) = crate::machinst::vcode::take_anymem_spill_offset() {
                    let off = i32::try_from(off).expect("x64 anymem spill offset does not fit i32");
                    *op = asm::XmmMem::Mem(x64_anymem_amode(off));
                }
            }
            asm::XmmMem::Mem(amode) => self.read_amode(amode),
        }
    }

    fn read_write_xmm(&mut self, reg: &mut PairedXmm) {
        let PairedXmm { read, write } = reg;
        self.collector.reg_use(read);
        self.collector.reg_reuse_def(write, 0);
    }

    fn write_xmm(&mut self, reg: &mut WritableXmm) {
        self.collector.reg_def(reg);
    }

    fn fixed_read_xmm(&mut self, reg: &mut Xmm, enc: u8) {
        self.collector
            .reg_fixed_use(reg, fixed_reg(enc, RegClass::Float));
    }

    fn fixed_read_write_xmm(&mut self, reg: &mut PairedXmm, enc: u8) {
        let PairedXmm { read, write } = reg;
        self.collector
            .reg_fixed_use(read, fixed_reg(enc, RegClass::Float));
        self.collector
            .reg_fixed_def(write, fixed_reg(enc, RegClass::Float));
    }

    fn fixed_write_xmm(&mut self, reg: &mut WritableXmm, enc: u8) {
        self.collector
            .reg_fixed_def(reg, fixed_reg(enc, RegClass::Float));
    }
}

/// A helper for building a fixed register from its hardware encoding.
fn fixed_reg(enc: u8, class: RegClass) -> Reg {
    let preg = PReg::new(usize::from(enc), class);
    Reg::from_real_reg(preg)
}

impl From<SyntheticAmode> for asm::Amode<Gpr> {
    fn from(amode: SyntheticAmode) -> asm::Amode<Gpr> {
        match amode {
            SyntheticAmode::Real(amode) => amode.into(),
            SyntheticAmode::IncomingArg { offset } => asm::Amode::ImmReg {
                // RSP-relative works both with and without a frame pointer:
                // during the function body FP == RSP + active_size, so the
                // sink's `incoming_arg_offset` term absorbs the difference.
                // (PLIRON: RBP was the base when all functions had frames; it
                // is now an allocatable register and cannot appear here.)
                base: Gpr::RSP,
                simm32: asm::AmodeOffsetPlusKnownOffset {
                    simm32: (-i32::try_from(offset).unwrap()).into(),
                    offset: Some(offsets::KEY_INCOMING_ARG),
                },
                trap: None,
            },
            SyntheticAmode::SlotOffset { simm32 } => asm::Amode::ImmReg {
                base: Gpr::RSP,
                simm32: asm::AmodeOffsetPlusKnownOffset {
                    simm32: simm32.into(),
                    offset: Some(offsets::KEY_SLOT_OFFSET),
                },
                trap: None,
            },
            SyntheticAmode::SpillOffset { simm32 } => asm::Amode::ImmReg {
                base: Gpr::RSP,
                simm32: asm::AmodeOffsetPlusKnownOffset {
                    simm32: simm32.into(),
                    offset: Some(offsets::KEY_SPILL_OFFSET),
                },
                trap: None,
            },
            SyntheticAmode::ConstantOffset(vcode_constant) => asm::Amode::RipRelative {
                target: asm::DeferredTarget::Constant(asm::Constant(vcode_constant.as_u32())),
            },
        }
    }
}

impl From<Amode> for asm::Amode<Gpr> {
    fn from(amode: Amode) -> asm::Amode<Gpr> {
        match amode {
            Amode::ImmReg {
                simm32,
                base,
                flags,
            } => asm::Amode::ImmReg {
                simm32: asm::AmodeOffsetPlusKnownOffset {
                    simm32: simm32.into(),
                    offset: None,
                },
                base: Gpr::unwrap_new(base),
                trap: flags.trap_code().map(Into::into),
            },
            Amode::ImmRegRegShift {
                simm32,
                base,
                index,
                shift,
                flags,
            } => asm::Amode::ImmRegRegShift {
                base,
                index: asm::NonRspGpr::new(index),
                scale: asm::Scale::new(shift),
                simm32: simm32.into(),
                trap: flags.trap_code().map(Into::into),
            },
            Amode::RipRelative { target } => asm::Amode::RipRelative {
                target: asm::DeferredTarget::Label(asm::Label(target.as_u32())),
            },
        }
    }
}

impl<R: asm::AsReg> From<SyntheticAmode> for asm::XmmMem<R, Gpr> {
    fn from(amode: SyntheticAmode) -> Self {
        asm::XmmMem::Mem(amode.into())
    }
}

impl<R: asm::AsReg> From<SyntheticAmode> for asm::GprMem<R, Gpr> {
    fn from(amode: SyntheticAmode) -> Self {
        asm::GprMem::Mem(amode.into())
    }
}

impl<R: asm::AsReg> From<Amode> for asm::XmmMem<R, Gpr> {
    fn from(amode: Amode) -> Self {
        asm::XmmMem::Mem(amode.into())
    }
}

impl<R: asm::AsReg> From<Amode> for asm::GprMem<R, Gpr> {
    fn from(amode: Amode) -> Self {
        asm::GprMem::Mem(amode.into())
    }
}

/// Keep track of the offset slots to fill in during emission; see
/// `KnownOffsetTable`.
#[expect(missing_docs, reason = "self-describing keys")]
pub mod offsets {
    pub const KEY_INCOMING_ARG: u8 = 0;
    pub const KEY_SLOT_OFFSET: u8 = 1;
    pub const KEY_SPILL_OFFSET: u8 = 2;
}

/// Implementor of the [`asm::CodeSink`] trait.
pub struct AsmCodeSink<'a> {
    /// The buffer this is emitting into.
    pub sink: &'a mut MachBuffer<Inst>,
    /// The value of `KEY_INCOMING_ARG`.
    pub incoming_arg_offset: i32,
    /// The value of `KEY_SLOT_OFFSET`.
    pub slot_offset: i32,
    /// The value of `KEY_SPILL_OFFSET`.
    pub spill_offset: i32,
}

impl asm::CodeSink for AsmCodeSink<'_> {
    fn put1(&mut self, value: u8) {
        self.sink.put1(value)
    }

    fn put2(&mut self, value: u16) {
        self.sink.put2(value)
    }

    fn put4(&mut self, value: u32) {
        self.sink.put4(value)
    }

    fn put8(&mut self, value: u64) {
        self.sink.put8(value)
    }

    fn add_trap(&mut self, code: asm::TrapCode) {
        self.sink.add_trap(code.into());
    }

    fn use_target(&mut self, target: asm::DeferredTarget) {
        let offset = self.sink.cur_offset();
        match target {
            asm::DeferredTarget::Label(label) => {
                self.sink
                    .use_label_at_offset(offset, label.into(), LabelUse::JmpRel32);
            }
            asm::DeferredTarget::Constant(constant) => {
                let label = self.sink.get_label_for_constant(constant.into());
                self.sink
                    .use_label_at_offset(offset, label, LabelUse::JmpRel32);
            }
            asm::DeferredTarget::None => {}
        }
    }

    fn known_offset(&self, offset: asm::KnownOffset) -> i32 {
        match offset {
            offsets::KEY_INCOMING_ARG => self.incoming_arg_offset,
            offsets::KEY_SLOT_OFFSET => self.slot_offset,
            offsets::KEY_SPILL_OFFSET => self.spill_offset,
            other => panic!("unknown \"known\" offset {other}"),
        }
    }
}

impl From<asm::TrapCode> for TrapCode {
    fn from(value: asm::TrapCode) -> Self {
        Self::from_raw(value.0)
    }
}

impl From<TrapCode> for asm::TrapCode {
    fn from(value: TrapCode) -> Self {
        Self(value.as_raw())
    }
}

impl From<asm::Label> for MachLabel {
    fn from(value: asm::Label) -> Self {
        Self::from_u32(value.0)
    }
}

impl From<MachLabel> for asm::Label {
    fn from(value: MachLabel) -> Self {
        Self(value.as_u32())
    }
}

impl From<asm::Constant> for VCodeConstant {
    fn from(value: asm::Constant) -> Self {
        Self::from_u32(value.0)
    }
}

// Include code generated by `cranelift-codegen/meta/src/gen_asm.rs`. This file
// contains a `isle_assembler_methods!` macro with Rust implementations of all
// the assembler instructions exposed to ISLE.
include!(concat!(env!("OUT_DIR"), "/assembler-isle-macro.rs"));
pub(crate) use isle_assembler_methods;

#[cfg(test)]
mod tests {
    use super::PairedGpr;
    use super::asm::{AsReg, Size};
    use crate::isa::x64::args::{FromWritableReg, Gpr, WritableGpr, WritableXmm, Xmm};
    use crate::isa::x64::inst::external::PairedXmm;
    use crate::{Reg, Writable};
    use regalloc2::{RegClass, VReg};

    #[test]
    fn pretty_print_registers() {
        // For logging, we need to be able to pretty-print the virtual registers
        // that Cranelift uses before register allocation. This test ensures
        // that these remain printable using the `AsReg::to_string` interface
        // (see issue #10631).

        let v200: Reg = VReg::new(200, RegClass::Int).into();
        let gpr200 = Gpr::new(v200).unwrap();
        assert_eq!(gpr200.to_string(Some(Size::Quadword)), "%v200");

        let v300: Reg = VReg::new(300, RegClass::Int).into();
        let wgpr300 = WritableGpr::from_writable_reg(Writable::from_reg(v300)).unwrap();
        let pair = PairedGpr {
            read: gpr200,
            write: wgpr300,
        };
        assert_eq!(pair.to_string(Some(Size::Quadword)), "(%v300 <- %v200)");

        let v400: Reg = VReg::new(400, RegClass::Float).into();
        let xmm400 = Xmm::new(v400).unwrap();
        assert_eq!(xmm400.to_string(None), "%v400");

        let v500: Reg = VReg::new(500, RegClass::Float).into();
        let wxmm500 = WritableXmm::from_writable_reg(Writable::from_reg(v500)).unwrap();
        let pair = PairedXmm {
            read: xmm400,
            write: wxmm500,
        };
        assert_eq!(pair.to_string(None), "(%v500 <- %v400)");
    }
}
