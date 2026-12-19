//! Register-transfer IR.  Values are numbered and assigned exactly once.

use crate::abi::Flag;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct V(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    I32,
    I64,
    F64,
    /// 128-bit vector (SSE/SSE2 registers; MMX values in the low 64 bits)
    V128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    DivS,
    DivU,
    RemS,
    RemU,
    And,
    Or,
    Xor,
    Shl,
    ShrU,
    ShrS,
    Rotl,
    Rotr,
    Eq,
    Ne,
    LtS,
    LtU,
    LeS,
    LeU,
    GtS,
    GtU,
    GeS,
    GeU,
}

impl BinOp {
    pub fn is_compare(self) -> bool {
        matches!(self, BinOp::Eq | BinOp::Ne | BinOp::LtS | BinOp::LtU | BinOp::LeS | BinOp::LeU | BinOp::GtS | BinOp::GtU | BinOp::GeS | BinOp::GeU)
    }
    pub fn may_trap(self) -> bool {
        matches!(self, BinOp::DivS | BinOp::DivU | BinOp::RemS | BinOp::RemU)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Clz,
    Ctz,
    Popcnt,
    Eqz,
    Ext8S,
    Ext16S,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CvtOp {
    /// i32 -> i64
    ExtendU,
    ExtendS,
    /// i64 -> i32
    Wrap,
    /// i32 -> f64
    F64FromI32S,
    /// i64 -> f64
    F64FromI64S,
    /// f64 -> i64 (saturating, round toward zero)
    I64TruncF64S,
    /// f64 bits <-> i64
    F64Bits,
    BitsF64,
    /// f64 -> f32 -> f64 rounding (for storing/loading floats)
    RoundF32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FUnOp {
    Neg,
    Abs,
    Sqrt,
    Nearest,
    Floor,
    Ceil,
    Trunc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FCmpOp {
    Eq,
    Lt,
    Gt,
    Le,
    Ge,
    Ne,
    /// both operands ordered (not NaN)
    Ord,
}

/// Width and interpretation of a memory access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemTy {
    U8,
    S8,
    U16,
    S16,
    I32,
    I64,
    F32,
    F64,
    /// 16 bytes
    V128,
}

impl MemTy {
    pub fn value_ty(self) -> Ty {
        match self {
            MemTy::I64 => Ty::I64,
            MemTy::F32 | MemTy::F64 => Ty::F64,
            MemTy::V128 => Ty::V128,
            _ => Ty::I32,
        }
    }
}

/// Lane shape of a vector operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl Lane {
    pub fn count(self) -> u8 {
        match self {
            Lane::I8 => 16,
            Lane::I16 => 8,
            Lane::I32 | Lane::F32 => 4,
            Lane::I64 | Lane::F64 => 2,
        }
    }
    pub fn bits(self) -> u32 {
        128 / self.count() as u32
    }
    /// type of one lane as a scalar IR value (f32 lanes are carried as f64)
    pub fn scalar_ty(self) -> Ty {
        match self {
            Lane::I8 | Lane::I16 | Lane::I32 => Ty::I32,
            Lane::I64 => Ty::I64,
            Lane::F32 | Lane::F64 => Ty::F64,
        }
    }
}

/// Binary vector operations (they map one-to-one onto WebAssembly SIMD).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VOp {
    And,
    Or,
    Xor,
    /// a & !b
    AndNot,
    Add(Lane),
    Sub(Lane),
    /// lane-wise multiply (I16, I32, F32, F64)
    Mul(Lane),
    Div(Lane),
    AddSatS(Lane),
    AddSatU(Lane),
    SubSatS(Lane),
    SubSatU(Lane),
    /// rounding average of unsigned lanes (I8, I16)
    AvgrU(Lane),
    MinS(Lane),
    MinU(Lane),
    MaxS(Lane),
    MaxU(Lane),
    /// float lanes: b < a ? b : a  /  a < b ? b : a  (WebAssembly pmin/pmax)
    PMin(Lane),
    PMax(Lane),
    /// all-ones lanes where the comparison holds
    Eq(Lane),
    Ne(Lane),
    GtS(Lane),
    Lt(Lane),
    Le(Lane),
    /// narrow lanes of the wider shape "Lane" from a then b, saturating
    NarrowS(Lane),
    NarrowU(Lane),
    /// i32x4 products of the low/high i16 halves
    ExtMulLowS,
    ExtMulHighS,
    ExtMulLowU,
    ExtMulHighU,
    /// pmaddwd: i32x4 sums of adjacent i16 products
    DotI16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VUnOp {
    Sqrt(Lane),
    /// i32x4 -> f32x4 / f64x2 (low two lanes)
    ConvertI32ToF32,
    ConvertLowI32ToF64,
    /// f32x4 -> f64x2 (low two lanes), f64x2 -> f32x4 (high lanes zero)
    PromoteLowF32,
    DemoteF64Zero,
    /// f32x4 / f64x2 -> i32x4 truncating, saturating (NaN -> 0)
    TruncSatF32ToI32,
    TruncSatF64ToI32Zero,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VShiftOp {
    Shl,
    ShrU,
    ShrS,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    /// guest memory: address + guest_base
    Guest,
    /// the CPU state block: address + cpu
    Cpu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrKind {
    Movs,
    Stos,
    Lods,
    Scas,
    Cmps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rep {
    None,
    /// rep / repe / repz
    Repe,
    /// repne / repnz
    Repne,
}

#[derive(Clone, Debug)]
pub enum Inst {
    I32(V, u32),
    I64(V, u64),
    F64(V, f64),
    GetReg(V, u8),
    SetReg(u8, V),
    GetFlag(V, Flag),
    SetFlag(Flag, V),
    Bin(V, BinOp, V, V),
    Bin64(V, BinOp, V, V),
    Un(V, UnOp, V),
    Cvt(V, CvtOp, V),
    FBin(V, FBinOp, V, V),
    FUn(V, FUnOp, V),
    /// i32 result
    FCmp(V, FCmpOp, V, V),
    Select(V, Ty, V, V, V), // dst, ty, cond, if_true, if_false
    Load(V, MemTy, Space, V, u32),
    Store(MemTy, Space, V, u32, V), // ty, space, addr, offset, value
    /// helper(cpu, id, a, b) -> i32
    Helper(Option<V>, i32, V, V),
    /// If cond != 0: store state, call helper(cpu, id, addr, 0) and leave the
    /// function continuing at its result (used for #DE and similar faults).
    Guard(V, i32, u32),
    /// x86 string instruction.  Implicitly reads/writes ESI, EDI, ECX, EAX and
    /// DF; Scas/Cmps also define the arithmetic flags.
    StrOp { kind: StrKind, width: u8, rep: Rep, fs_src: bool },
    /// Self-modifying code check after a guest store to [start, end) (end None:
    /// single store at start).  If the page holds translated code, the runtime
    /// discards those translations and execution continues at "next".
    Smc { start: V, end: Option<V>, next: u32 },
    /// 128-bit constant
    VConst(V, [u8; 16]),
    VBin(V, VOp, V, V),
    VUn(V, VUnOp, V),
    /// every lane = scalar (I8/I16/I32 lanes from an i32, I64 from i64, F32/F64 from f64)
    VSplat(V, Lane, V),
    /// one lane as a scalar (I8/I16 zero-extended; F32 promoted to f64)
    VExtract(V, Lane, u8, V),
    /// copy of the vector with one lane replaced by a scalar
    VReplace(V, Lane, u8, V, V),
    /// bytes picked from the 32-byte concatenation a ++ b
    VShuffle(V, [u8; 16], V, V),
    /// lane shift by an i32 count taken modulo the lane width
    VShift(V, VShiftOp, Lane, V, V),
    /// most significant bit of each byte -> i32
    VBitmask(V, V),
}

impl Inst {
    pub fn def(&self) -> Option<V> {
        use Inst::*;
        match self {
            I32(d, _) | I64(d, _) | F64(d, _) | GetReg(d, _) | GetFlag(d, _) | Bin(d, ..) | Bin64(d, ..) | Un(d, ..)
            | Cvt(d, ..) | FBin(d, ..) | FUn(d, ..) | FCmp(d, ..) | Select(d, ..) | Load(d, ..) => Some(*d),
            VConst(d, _) | VBin(d, ..) | VUn(d, ..) | VSplat(d, ..) | VExtract(d, ..) | VReplace(d, ..) | VShuffle(d, ..)
            | VShift(d, ..) | VBitmask(d, _) => Some(*d),
            Helper(d, ..) => *d,
            SetReg(..) | SetFlag(..) | Store(..) | Guard(..) | StrOp { .. } | Smc { .. } => None,
        }
    }

    /// Values read by the instruction (no allocation: compilation calls this a lot).
    pub fn uses(&self) -> Uses {
        use Inst::*;
        let u = Uses::of;
        match self {
            I32(..) | I64(..) | F64(..) | GetReg(..) | GetFlag(..) | StrOp { .. } | VConst(..) => u(&[]),
            SetReg(_, v) | SetFlag(_, v) | Un(_, _, v) | Cvt(_, _, v) | FUn(_, _, v) => u(&[*v]),
            Bin(_, _, a, b) | Bin64(_, _, a, b) | FBin(_, _, a, b) | FCmp(_, _, a, b) => u(&[*a, *b]),
            Select(_, _, c, a, b) => u(&[*c, *a, *b]),
            Load(_, _, _, a, _) => u(&[*a]),
            Store(_, _, a, _, v) => u(&[*a, *v]),
            Helper(_, _, a, b) => u(&[*a, *b]),
            Guard(c, ..) => u(&[*c]),
            Smc { start, end, .. } => match end {
                Some(e) => u(&[*start, *e]),
                None => u(&[*start]),
            },
            VBin(_, _, a, b) | VShuffle(_, _, a, b) => u(&[*a, *b]),
            VUn(_, _, a) | VSplat(_, _, a) | VExtract(_, _, _, a) | VBitmask(_, a) => u(&[*a]),
            VReplace(_, _, _, a, s) => u(&[*a, *s]),
            VShift(_, _, _, a, c) => u(&[*a, *c]),
        }
    }

    /// Instructions that must stay even if their result is unused.
    pub fn has_side_effect(&self) -> bool {
        use Inst::*;
        match self {
            SetReg(..) | SetFlag(..) | Store(..) | Helper(..) | Guard(..) | StrOp { .. } | Smc { .. } => true,
            // A guest load may fault on real hardware; dropping an unused one is fine.
            Bin(_, op, ..) | Bin64(_, op, ..) => op.may_trap(),
            _ => false,
        }
    }

    /// Rewrite every value (defined or used) through "f".
    pub fn map_values(&mut self, f: &impl Fn(V) -> V) {
        use Inst::*;
        match self {
            I32(d, _) | I64(d, _) | F64(d, _) | GetReg(d, _) | GetFlag(d, _) => *d = f(*d),
            SetReg(_, v) | SetFlag(_, v) => *v = f(*v),
            Un(d, _, v) | Cvt(d, _, v) | FUn(d, _, v) => {
                *d = f(*d);
                *v = f(*v);
            }
            Bin(d, _, a, b) | Bin64(d, _, a, b) | FBin(d, _, a, b) | FCmp(d, _, a, b) => {
                *d = f(*d);
                *a = f(*a);
                *b = f(*b);
            }
            Select(d, _, c, a, b) => {
                *d = f(*d);
                *c = f(*c);
                *a = f(*a);
                *b = f(*b);
            }
            Load(d, _, _, a, _) => {
                *d = f(*d);
                *a = f(*a);
            }
            Store(_, _, a, _, v) => {
                *a = f(*a);
                *v = f(*v);
            }
            Helper(d, _, a, b) => {
                if let Some(d) = d {
                    *d = f(*d);
                }
                *a = f(*a);
                *b = f(*b);
            }
            Guard(c, ..) => *c = f(*c),
            StrOp { .. } => {}
            Smc { start, end, .. } => {
                *start = f(*start);
                if let Some(e) = end {
                    *e = f(*e);
                }
            }
            VConst(d, _) => *d = f(*d),
            VBin(d, _, a, b) | VShuffle(d, _, a, b) | VReplace(d, _, _, a, b) | VShift(d, _, _, a, b) => {
                *d = f(*d);
                *a = f(*a);
                *b = f(*b);
            }
            VUn(d, _, a) | VSplat(d, _, a) | VExtract(d, _, _, a) | VBitmask(d, a) => {
                *d = f(*d);
                *a = f(*a);
            }
        }
    }
}

impl Term {
    /// Rewrite the values a terminator uses through "f".
    pub fn map_values(&mut self, f: &impl Fn(V) -> V) {
        match self {
            Term::Branch(c, ..) => *c = f(*c),
            Term::Call { target: CallTarget::Indirect(v), .. } => *v = f(*v),
            Term::Return(v) | Term::JumpInd(v) | Term::Switch(v, _) => *v = f(*v),
            _ => {}
        }
    }
    /// Rewrite the guest block addresses a terminator branches to.
    pub fn map_targets(&mut self, f: &impl Fn(u32) -> u32) {
        match self {
            Term::Jump(a) => *a = f(*a),
            Term::Branch(_, a, b) => {
                *a = f(*a);
                *b = f(*b);
            }
            Term::Call { ret, .. } => *ret = f(*ret),
            Term::Switch(_, t) => t.iter_mut().for_each(|a| *a = f(*a)),
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
pub enum CallTarget {
    Direct(u32),
    Indirect(V),
}

#[derive(Clone, Debug)]
pub enum Term {
    Jump(u32),
    Branch(V, u32, u32),
    /// Call another guest function; "ret" is the block after the call (also the pushed return address).
    Call { target: CallTarget, ret: u32 },
    /// Leave the function, continuing at the value (the popped return address for "ret").
    Return(V),
    /// Indirect jump: dispatched inside the function when it hits a known block, else tail-called.
    JumpInd(V),
    /// Jump table recovered from "jmp [table + reg*4]": index -> block address.
    Switch(V, Vec<u32>),
    /// Tail jump to code outside this translation unit.
    Exit(u32),
}

#[derive(Clone, Debug)]
pub struct Block {
    pub addr: u32,
    /// address after the last guest instruction
    pub end: u32,
    pub insts: Vec<Inst>,
    pub term: Term,
    /// Number of guest instructions (for budgets and statistics).
    pub guest_insns: u32,
    /// The block ends with a backward edge (loop): charge the yield budget.
    pub back_edge: bool,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub entry: u32,
    pub blocks: BTreeMap<u32, Block>,
    pub next_value: u32,
    pub types: Vec<Ty>,
    /// the function returns results in the flags (its callers read them)
    pub flag_return: bool,
    /// addresses of instructions the lifter does not support (they raise UNIMPLEMENTED)
    pub unimplemented: Vec<u32>,
    /// Direct call targets that read incoming flags before setting them
    /// (hand-written CRT code: "call check; call next" where "next" starts
    /// with a conditional jump).  Flags are live across calls to these.
    pub flag_entry_calls: std::collections::BTreeSet<u32>,
    /// guest code copied into this function by the inliner: (start, end) ranges
    pub inlined_ranges: Vec<(u32, u32)>,
}

impl Function {
    pub fn ty(&self, v: V) -> Ty {
        self.types[v.0 as usize]
    }

    pub fn successors(term: &Term) -> Vec<u32> {
        match term {
            Term::Jump(a) => vec![*a],
            Term::Branch(_, a, b) => vec![*a, *b],
            Term::Call { ret, .. } => vec![*ret],
            Term::Switch(_, t) => t.clone(),
            Term::Return(_) | Term::JumpInd(_) | Term::Exit(_) => vec![],
        }
    }

    pub fn term_uses(term: &Term) -> Vec<V> {
        match term {
            Term::Branch(c, ..) => vec![*c],
            Term::Call { target: CallTarget::Indirect(v), .. } => vec![*v],
            Term::Return(v) | Term::JumpInd(v) | Term::Switch(v, _) => vec![*v],
            _ => vec![],
        }
    }

    pub fn guest_insns(&self) -> u32 {
        self.blocks.values().map(|b| b.guest_insns).sum()
    }

    pub fn ir_insts(&self) -> usize {
        self.blocks.values().map(|b| b.insts.len()).sum()
    }
}

/// Up to three operand values (see Inst::uses).
#[derive(Clone, Copy)]
pub struct Uses {
    v: [V; 3],
    n: u8,
    i: u8,
}

impl Uses {
    fn of(vals: &[V]) -> Uses {
        let mut v = [V(0); 3];
        v[..vals.len()].copy_from_slice(vals);
        Uses { v, n: vals.len() as u8, i: 0 }
    }
}

impl Iterator for Uses {
    type Item = V;
    fn next(&mut self) -> Option<V> {
        (self.i < self.n).then(|| {
            self.i += 1;
            self.v[self.i as usize - 1]
        })
    }
}
