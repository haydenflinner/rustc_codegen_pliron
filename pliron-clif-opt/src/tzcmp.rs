//! Compares of a multiple of `2^t` against a constant `K <= 2^t`
//! (`PLIRON_TZCMP`, step `tzcmp` after `ivmerge`).
//!
//! `x >=u K` with `1 <= K <= 2^t` and `x` a multiple of `2^t` is `x != 0`
//! (the multiples below `K` are only 0); `x <u K` is `x == 0`, and
//! `x >u K` / `x <=u K` the same for `K < 2^t`. png's `chunks_exact(32)`
//! zips test every stream's remaining length `len & -32`, stepped by -32,
//! against 32 on each trip (`cmp x, #32; b.lo`); as `x != 0` the test is
//! one `cbz` (LLVM's form of the same loop counts each stream up to 0).
//!
//! Known trailing zeros are a forward analysis over the function: constants,
//! `band` (max of the operands), `iadd`/`isub`/`bor`/`bxor`/`select` (min),
//! `imul` (sum), `ishl` by a constant, extends and reductions; a block
//! parameter has the min over every edge's argument, found by an optimistic
//! fixpoint (all parameters start at the type width and only go down). Its
//! rounds are budgeted: a fixpoint that does not settle changes nothing.

use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{
    BlockArg, Function, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};
use rustc_hash::FxHashMap;

const MAX_ROUNDS: usize = 16;
const MAX_DEPTH: u32 = 24;

struct Tz<'a> {
    func: &'a Function,
    /// Block parameters' current (optimistic) trailing zeros.
    param: &'a FxHashMap<Value, u32>,
    memo: FxHashMap<Value, u32>,
}

impl Tz<'_> {
    fn bits(&self, v: Value) -> u32 {
        self.func.dfg.value_type(v).bits()
    }

    fn of(&mut self, v: Value, depth: u32) -> u32 {
        let v = self.func.dfg.resolve_aliases(v);
        if let Some(&t) = self.memo.get(&v) {
            return t;
        }
        let t = self.eval(v, depth).min(self.bits(v));
        self.memo.insert(v, t);
        t
    }

    fn eval(&mut self, v: Value, depth: u32) -> u32 {
        if !self.func.dfg.value_type(v).is_int() {
            return 0;
        }
        let i = match self.func.dfg.value_def(v) {
            ValueDef::Param(..) => return self.param.get(&v).copied().unwrap_or(0),
            ValueDef::Result(i, 0) => i,
            _ => return 0,
        };
        if depth > MAX_DEPTH {
            return 0;
        }
        let d = depth + 1;
        let w = self.bits(v);
        match self.func.dfg.insts[i] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => {
                let k = imm.bits() as u64;
                let k = if w >= 64 { k } else { k & ((1u64 << w) - 1) };
                if k == 0 { w } else { k.trailing_zeros() }
            }
            InstructionData::Binary { opcode, args: [a, b] } => match opcode {
                Opcode::Band => self.of(a, d).max(self.of(b, d)),
                Opcode::Iadd | Opcode::Isub | Opcode::Bor | Opcode::Bxor => self.of(a, d).min(self.of(b, d)),
                Opcode::Imul => self.of(a, d).saturating_add(self.of(b, d)),
                Opcode::Ishl => match crate::loopidiom::iconst(self.func, b) {
                    Some(k) if (0..w as i64).contains(&k) => self.of(a, d).saturating_add(k as u32),
                    _ => 0,
                },
                _ => 0,
            },
            InstructionData::Unary { opcode: Opcode::Uextend | Opcode::Sextend | Opcode::Ireduce, arg } => {
                self.of(arg, d)
            }
            InstructionData::Ternary { opcode: Opcode::Select, args: [_, a, b] } => self.of(a, d).min(self.of(b, d)),
            _ => 0,
        }
    }
}

/// Known trailing zeros of every block parameter, or `None` when the
/// fixpoint did not settle within its budget.
fn params(func: &Function) -> Option<FxHashMap<Value, u32>> {
    let entry = func.layout.entry_block()?;
    let mut param: FxHashMap<Value, u32> = FxHashMap::default();
    for b in func.layout.blocks() {
        if b == entry {
            continue;
        }
        for &p in func.dfg.block_params(b) {
            if func.dfg.value_type(p).is_int() {
                param.insert(p, func.dfg.value_type(p).bits());
            }
        }
    }
    if param.is_empty() {
        return Some(param);
    }
    for _ in 0..MAX_ROUNDS {
        let mut next = param.clone();
        let mut tz = Tz { func, param: &param, memo: FxHashMap::default() };
        for b in func.layout.blocks() {
            let Some(t) = func.layout.last_inst(b) else { continue };
            for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                let dest = bc.block(&func.dfg.value_lists);
                let ps = func.dfg.block_params(dest);
                for (k, a) in bc.args(&func.dfg.value_lists).enumerate() {
                    let Some(&p) = ps.get(k) else { continue };
                    let Some(cur) = next.get_mut(&p) else { continue };
                    let t = match a {
                        BlockArg::Value(v) => tz.of(v, 0),
                        _ => 0,
                    };
                    *cur = (*cur).min(t);
                }
            }
        }
        if next == param {
            return Some(param);
        }
        param = next;
    }
    None
}

pub fn run(func: &mut Function) -> usize {
    // Candidates first: an unsigned compare of an integer with a constant.
    let mut cands = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare { cond, args: [x, y], .. } = func.dfg.insts[i] else { continue };
            let (x, k, cc) = match (crate::loopidiom::iconst(func, x), crate::loopidiom::iconst(func, y)) {
                (None, Some(k)) => (x, k, cond),
                (Some(k), None) => (y, k, cond.swap_args()),
                _ => continue,
            };
            if matches!(
                cc,
                IntCC::UnsignedGreaterThanOrEqual
                    | IntCC::UnsignedLessThan
                    | IntCC::UnsignedGreaterThan
                    | IntCC::UnsignedLessThanOrEqual
            ) {
                cands.push((i, x, k, cc));
            }
        }
    }
    if cands.is_empty() {
        return 0;
    }
    let Some(param) = params(func) else { return 0 };
    let mut tz = Tz { func, param: &param, memo: FxHashMap::default() };
    let mut edits = Vec::new();
    for (i, x, k, cc) in cands {
        let w = func.dfg.value_type(x).bits();
        let t = tz.of(x, 0);
        if t == 0 || t >= 64 {
            continue;
        }
        let k = if w >= 64 { k as u64 } else { (k as u64) & ((1u64 << w) - 1) };
        let lim = 1u64 << t;
        // `x >= K` for `1 <= K <= 2^t` (`x > K` is `x >= K + 1`).
        let ne = match cc {
            IntCC::UnsignedGreaterThanOrEqual if (1..=lim).contains(&k) => true,
            IntCC::UnsignedLessThan if (1..=lim).contains(&k) => false,
            IntCC::UnsignedGreaterThan if k < lim => true,
            IntCC::UnsignedLessThanOrEqual if k < lim => false,
            _ => continue,
        };
        edits.push((i, x, ne));
    }
    let mut n = 0;
    for (i, x, ne) in edits {
        if !pliron_cfg::bisect("tzcmp") {
            continue;
        }
        let r = func.dfg.first_result(i);
        let ty = func.dfg.value_type(x);
        let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(i);
        use cranelift_codegen::cursor::Cursor;
        let z = pos.ins().iconst(ty, 0);
        let nv = pos.ins().icmp(if ne { IntCC::NotEqual } else { IntCC::Equal }, x, z);
        let func = pos.func;
        func.dfg.clear_results(i);
        func.dfg.change_to_alias(r, nv);
        func.layout.remove_inst(i);
        n += 1;
    }
    n
}
