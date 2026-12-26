use crate::dsl::{Feature::*, Inst, Length::*, Location::*};
use crate::dsl::{align, fmt, inst, r, rex, rw, vex, w};

#[rustfmt::skip] // Keeps instructions on a single line.
pub fn list() -> Vec<Inst> {
    vec![
        // PLIRON: CLMUL (`pclmulqdq` / AVX `vpclmulqdq`). Dispatched in
        // `inst.isle` rather than via `.alt(avx, ...)` because `pclmulqdq`
        // is not in `Features::is_sse()`.
        inst("pclmulqdq", fmt("RMI", [rw(xmm1), r(align(xmm_m128)), r(imm8)]), rex([0x66, 0x0F, 0x3A, 0x44]).r().ib(), (_64b | compat) & pclmulqdq),
        inst("vpclmulqdq", fmt("RVMI", [w(xmm1), r(xmm2), r(xmm_m128), r(imm8)]), vex(L128)._66()._0f3a().w0().op(0x44).r().ib(), (_64b | compat) & avx & pclmulqdq),
    ]
}
