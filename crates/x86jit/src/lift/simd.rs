//! MMX / SSE / SSE2 lifting onto 128-bit IR vectors.
//!
//! XMM registers live in the CPU block (CPU_XMM + 16 n).  MMX registers
//! alias the x87 registers as on real hardware: mmN is the raw 64 bits of
//! physical x87 register N, and MMX instructions reset the x87 TOP to 0.
//! A 64-bit MMX operand is splatted into both halves of a vector, so lane
//! operations need no special cases; unpack/pack/shuffle forms whose MMX
//! lane mapping differs from the 128-bit one have their own byte shuffles.

use iced_x86::{Instruction, Mnemonic as M, OpKind, Register};

use super::{Builder, Ops};
use crate::abi::{self, Flag};
use crate::ir::*;

#[derive(Clone, Copy, PartialEq)]
enum Loc {
    Xmm(u8),
    Mm(u8),
    Gpr(Register),
    Mem,
    Imm,
}

fn loc(ins: &Instruction, i: u32) -> Loc {
    match ins.op_kind(i) {
        OpKind::Register => {
            let r = ins.op_register(i);
            if r.is_xmm() {
                Loc::Xmm((r as u32 - Register::XMM0 as u32) as u8)
            } else if r.is_mm() {
                Loc::Mm((r as u32 - Register::MM0 as u32) as u8)
            } else {
                Loc::Gpr(r)
            }
        }
        OpKind::Memory => Loc::Mem,
        _ => Loc::Imm,
    }
}

/// Does this instruction use MMX/XMM state (or MXCSR)?
pub fn is_simd(ins: &Instruction) -> bool {
    // the scalar conversions to a GPR can name no vector register (memory source)
    matches!(ins.mnemonic(), M::Ldmxcsr | M::Stmxcsr | M::Cvttss2si | M::Cvtss2si | M::Cvttsd2si | M::Cvtsd2si)
        || (0..ins.op_count()).any(|i| ins.op_kind(i) == OpKind::Register && (ins.op_register(i).is_xmm() || ins.op_register(i).is_mm()))
}

impl Builder {
    fn v(&mut self, inst: impl FnOnce(V) -> Inst) -> V {
        let d = self.val(Ty::V128);
        self.insts.push(inst(d));
        d
    }
    fn vbin(&mut self, op: VOp, a: V, b: V) -> V {
        self.v(|d| Inst::VBin(d, op, a, b))
    }
    fn vconst(&mut self, bytes: [u8; 16]) -> V {
        self.v(|d| Inst::VConst(d, bytes))
    }
    fn vzero(&mut self) -> V {
        self.vconst([0; 16])
    }
    fn vones(&mut self) -> V {
        self.vconst([0xFF; 16])
    }
    fn vsplat(&mut self, lane: Lane, s: V) -> V {
        self.v(|d| Inst::VSplat(d, lane, s))
    }
    fn vshuf(&mut self, lanes: [u8; 16], a: V, b: V) -> V {
        self.v(|d| Inst::VShuffle(d, lanes, a, b))
    }
    fn vreplace(&mut self, lane: Lane, i: u8, a: V, s: V) -> V {
        self.v(|d| Inst::VReplace(d, lane, i, a, s))
    }
    fn vextract(&mut self, lane: Lane, i: u8, a: V) -> V {
        let d = self.val(lane.scalar_ty());
        self.insts.push(Inst::VExtract(d, lane, i, a));
        d
    }
    fn vun(&mut self, op: VUnOp, a: V) -> V {
        self.v(|d| Inst::VUn(d, op, a))
    }
    fn vshift(&mut self, op: VShiftOp, lane: Lane, a: V, c: V) -> V {
        self.v(|d| Inst::VShift(d, op, lane, a, c))
    }
    /// MMX instructions put the x87 unit in MMX mode: TOP = 0 (once per
    /// block while no x87 instruction intervenes)
    fn mmx_touch(&mut self) {
        if self.mmx_top0 {
            return;
        }
        let z = self.c(0);
        self.set_top(z);
        self.mmx_top0 = true;
    }
    // SIMD registers are cached in the block like the x87 slots: reads after
    // the first use the cached value, writes stay pending until vflush (block
    // end, helpers, guards).
    fn read_xmm(&mut self, n: u8) -> V {
        if let Some((v, _)) = self.vregs[n as usize] {
            return v;
        }
        let v = self.cpu_load(MemTy::V128, abi::CPU_XMM + 16 * n as u32);
        self.vregs[n as usize] = Some((v, false));
        v
    }
    fn write_xmm(&mut self, n: u8, v: V) {
        self.vregs[n as usize] = Some((v, true));
    }
    fn read_mm64(&mut self, n: u8) -> V {
        if let Some((v, _)) = self.vregs[8 + n as usize] {
            return v;
        }
        // MMX registers alias the x87 slots: no cached x87 values may be pending
        self.fflush();
        let v = self.cpu_load(MemTy::I64, abi::FPU_ST + 8 * n as u32);
        self.vregs[8 + n as usize] = Some((v, false));
        v
    }
    fn write_mm64(&mut self, n: u8, x: V) {
        // pending x87 writes go first; the x87 view of the slot then reloads
        // (after the MMX value is stored, see Builder::st)
        self.fflush();
        let (keep_top, top0) = (self.ftop0, self.mmx_top0);
        self.finvalidate();
        (self.ftop0, self.mmx_top0) = (keep_top, top0);
        self.vregs[8 + n as usize] = Some((x, true));
    }
    /// Store pending MMX writes (the cache stays valid).
    pub(crate) fn mm_flush(&mut self) {
        for n in 0..8u32 {
            if let Some((v, true)) = self.vregs[8 + n as usize] {
                self.cpu_store(MemTy::I64, abi::FPU_ST + 8 * n, v);
                self.vregs[8 + n as usize] = Some((v, false));
            }
        }
    }
    /// Store pending SIMD writes (the cache stays valid).
    pub(crate) fn vflush(&mut self) {
        for n in 0..8u32 {
            if let Some((v, true)) = self.vregs[n as usize] {
                self.cpu_store(MemTy::V128, abi::CPU_XMM + 16 * n, v);
                self.vregs[n as usize] = Some((v, false));
            }
        }
        self.mm_flush();
    }
}

impl Ops<'_> {
    /// Operand i as a vector.  "bytes" is the access size of a memory
    /// operand; a 64-bit value (mm register or m64) is splatted, a 32-bit
    /// one (m32 or r32) is splatted to all four dwords.
    fn vread(&mut self, b: &mut Builder, i: u32, bytes: u32) -> V {
        match loc(self.ins, i) {
            Loc::Xmm(n) => b.read_xmm(n),
            Loc::Mm(n) => {
                let x = b.read_mm64(n);
                b.vsplat(Lane::I64, x)
            }
            Loc::Gpr(r) => {
                let x = b.read_gpr(r);
                b.vsplat(Lane::I32, x)
            }
            Loc::Mem => {
                let a = self.addr(b);
                match bytes {
                    16 => b.load(MemTy::V128, Space::Guest, a, 0),
                    8 => {
                        let x = b.load(MemTy::I64, Space::Guest, a, 0);
                        b.vsplat(Lane::I64, x)
                    }
                    4 => {
                        let x = b.load(MemTy::I32, Space::Guest, a, 0);
                        b.vsplat(Lane::I32, x)
                    }
                    _ => {
                        let x = b.load(MemTy::U16, Space::Guest, a, 0);
                        b.vsplat(Lane::I16, x)
                    }
                }
            }
            Loc::Imm => {
                let x = b.c(self.ins.immediate(i) as u32);
                b.vsplat(Lane::I32, x)
            }
        }
    }
    /// Write a vector to operand i: xmm (all 128 bits), mm (low 64 bits) or
    /// memory ("bytes" from the low end).
    fn vwrite(&mut self, b: &mut Builder, i: u32, bytes: u32, v: V) {
        match loc(self.ins, i) {
            Loc::Xmm(n) => b.write_xmm(n, v),
            Loc::Mm(n) => {
                let x = b.vextract(Lane::I64, 0, v);
                b.write_mm64(n, x);
            }
            Loc::Gpr(r) => {
                let x = b.vextract(Lane::I32, 0, v);
                b.write_gpr(r, x);
            }
            Loc::Mem => {
                let a = self.addr(b);
                match bytes {
                    16 => b.store(MemTy::V128, Space::Guest, a, 0, v),
                    8 => {
                        let x = b.vextract(Lane::I64, 0, v);
                        b.store(MemTy::I64, Space::Guest, a, 0, x);
                    }
                    _ => {
                        let x = b.vextract(Lane::I32, 0, v);
                        b.store(MemTy::I32, Space::Guest, a, 0, x);
                    }
                }
            }
            Loc::Imm => b.bad_register = Some(Register::None),
        }
    }
    /// Scalar float operand (lane 0 of a register, or a 4/8-byte load) as f64.
    fn fscalar(&mut self, b: &mut Builder, i: u32, lane: Lane) -> V {
        match loc(self.ins, i) {
            Loc::Mem => {
                let a = self.addr(b);
                b.load(if lane == Lane::F32 { MemTy::F32 } else { MemTy::F64 }, Space::Guest, a, 0)
            }
            _ => {
                let v = self.vread(b, i, 16);
                b.vextract(lane, 0, v)
            }
        }
    }
}

/// Byte indexes of a shuffle built from 16-bit lanes.
fn words(w: [u8; 8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, &x) in w.iter().enumerate() {
        out[2 * i] = 2 * x;
        out[2 * i + 1] = 2 * x + 1;
    }
    out
}
fn dwords(d: [u8; 4]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, &x) in d.iter().enumerate() {
        for k in 0..4 {
            out[4 * i + k] = 4 * x + k as u8;
        }
    }
    out
}

/// "low lane from b, the rest from a" for scalar SSE results
fn merge_low(b: &mut Builder, lane: Lane, a: V, r: V) -> V {
    let n = (lane.bits() / 8) as usize;
    let mut idx: [u8; 16] = std::array::from_fn(|i| i as u8);
    for (i, x) in idx.iter_mut().enumerate().take(n) {
        *x = 16 + i as u8;
    }
    b.vshuf(idx, a, r)
}

/// Convert a float scalar (f64) to i32 as cvt(t)ss2si / cvt(t)sd2si:
/// truncating or round-to-nearest-even; NaN and out-of-range give 0x80000000.
pub(super) fn f2i32(b: &mut Builder, f: V, truncate: bool) -> V {
    let r = b.fun(if truncate { FUnOp::Trunc } else { FUnOp::Nearest }, f);
    let lo = b.cf(-2147483648.0);
    let hi = b.cf(2147483648.0);
    let ge = b.fcmp(FCmpOp::Ge, r, lo);
    let lt = b.fcmp(FCmpOp::Lt, r, hi);
    let ok = b.bin(BinOp::And, ge, lt);
    let i = b.cvt(CvtOp::I64TruncF64S, r);
    let i = b.cvt(CvtOp::Wrap, i);
    let indef = b.c(0x8000_0000);
    b.select(Ty::I32, ok, i, indef)
}

/// Lift one MMX/SSE instruction.  None: not supported (the caller emits
/// UNIMPLEMENTED).
pub fn lift(b: &mut Builder, ins: &Instruction) -> Option<()> {
    let m = ins.mnemonic();
    let mut o = Ops::new(ins);
    let mmx = (0..ins.op_count()).any(|i| matches!(loc(ins, i), Loc::Mm(_)));
    if mmx {
        b.mmx_touch();
    }
    let msize = ins.memory_size().size() as u32;
    // width of a full register operand for this instruction
    let full = if mmx { 8 } else { 16 };
    use Lane::*;
    use VOp::*;
    let int_op = match m {
        M::Paddb => Some(Add(I8)),
        M::Paddw => Some(Add(I16)),
        M::Paddd => Some(Add(I32)),
        M::Paddq => Some(Add(I64)),
        M::Psubb => Some(Sub(I8)),
        M::Psubw => Some(Sub(I16)),
        M::Psubd => Some(Sub(I32)),
        M::Psubq => Some(Sub(I64)),
        M::Paddsb => Some(AddSatS(I8)),
        M::Paddsw => Some(AddSatS(I16)),
        M::Paddusb => Some(AddSatU(I8)),
        M::Paddusw => Some(AddSatU(I16)),
        M::Psubsb => Some(SubSatS(I8)),
        M::Psubsw => Some(SubSatS(I16)),
        M::Psubusb => Some(SubSatU(I8)),
        M::Psubusw => Some(SubSatU(I16)),
        M::Pmullw => Some(Mul(I16)),
        M::Pand | M::Andps | M::Andpd => Some(And),
        M::Por | M::Orps | M::Orpd => Some(Or),
        M::Pxor | M::Xorps | M::Xorpd => Some(Xor),
        M::Pcmpeqb => Some(Eq(I8)),
        M::Pcmpeqw => Some(Eq(I16)),
        M::Pcmpeqd => Some(Eq(I32)),
        M::Pcmpgtb => Some(GtS(I8)),
        M::Pcmpgtw => Some(GtS(I16)),
        M::Pcmpgtd => Some(GtS(I32)),
        M::Pavgb => Some(AvgrU(I8)),
        M::Pavgw => Some(AvgrU(I16)),
        M::Pminub => Some(MinU(I8)),
        M::Pmaxub => Some(MaxU(I8)),
        M::Pminsw => Some(MinS(I16)),
        M::Pmaxsw => Some(MaxS(I16)),
        M::Pmaddwd => Some(DotI16),
        M::Addps => Some(Add(F32)),
        M::Addpd => Some(Add(F64)),
        M::Subps => Some(Sub(F32)),
        M::Subpd => Some(Sub(F64)),
        M::Mulps => Some(Mul(F32)),
        M::Mulpd => Some(Mul(F64)),
        M::Divps => Some(Div(F32)),
        M::Divpd => Some(Div(F64)),
        _ => None,
    };
    if let Some(op) = int_op {
        let a = o.vread(b, 0, full);
        let c = o.vread(b, 1, msize.max(1));
        let r = b.vbin(op, a, c);
        o.vwrite(b, 0, full, r);
        return Some(());
    }
    match m {
        // ------------------------------------------------------------- moves
        M::Movdqa | M::Movdqu | M::Movaps | M::Movups | M::Movapd | M::Movupd => {
            let v = o.vread(b, 1, 16);
            o.vwrite(b, 0, 16, v);
        }
        M::Movd => {
            // 32 bits; writes to mm/xmm zero the rest
            let v = o.vread(b, 1, 4);
            match loc(ins, 0) {
                Loc::Xmm(n) => {
                    let x = b.vextract(I32, 0, v);
                    let z = b.vzero();
                    let r = b.vreplace(I32, 0, z, x);
                    b.write_xmm(n, r);
                }
                Loc::Mm(n) => {
                    let x = b.vextract(I32, 0, v);
                    let x = b.cvt(CvtOp::ExtendU, x);
                    b.write_mm64(n, x);
                }
                _ => o.vwrite(b, 0, 4, v),
            }
        }
        M::Movq => {
            let v = o.vread(b, 1, 8);
            match loc(ins, 0) {
                Loc::Xmm(n) => {
                    let x = b.vextract(I64, 0, v);
                    let z = b.vzero();
                    let r = b.vreplace(I64, 0, z, x);
                    b.write_xmm(n, r);
                }
                _ => o.vwrite(b, 0, 8, v),
            }
        }
        M::Movss | M::Movsd => {
            let (lane, bytes) = if m == M::Movss { (F32, 4) } else { (F64, 8) };
            let ilane = if m == M::Movss { I32 } else { I64 };
            match (loc(ins, 0), loc(ins, 1)) {
                (Loc::Xmm(d), Loc::Xmm(s)) => {
                    let a = b.read_xmm(d);
                    let c = b.read_xmm(s);
                    let r = merge_low(b, lane, a, c);
                    b.write_xmm(d, r);
                }
                (Loc::Xmm(d), Loc::Mem) => {
                    // load: the upper lanes become zero
                    let a = o.addr(b);
                    let x = b.load(if bytes == 4 { MemTy::I32 } else { MemTy::I64 }, Space::Guest, a, 0);
                    let z = b.vzero();
                    let r = b.vreplace(ilane, 0, z, x);
                    b.write_xmm(d, r);
                }
                (Loc::Mem, Loc::Xmm(_)) => {
                    let v = o.vread(b, 1, 16);
                    o.vwrite(b, 0, bytes, v);
                }
                _ => return None,
            }
        }
        M::Movlps | M::Movlpd | M::Movhps | M::Movhpd => {
            let high = matches!(m, M::Movhps | M::Movhpd);
            match (loc(ins, 0), loc(ins, 1)) {
                (Loc::Xmm(d), Loc::Mem) => {
                    let a = o.addr(b);
                    let x = b.load(MemTy::I64, Space::Guest, a, 0);
                    let cur = b.read_xmm(d);
                    let r = b.vreplace(I64, high as u8, cur, x);
                    b.write_xmm(d, r);
                }
                (Loc::Mem, Loc::Xmm(s)) => {
                    let v = b.read_xmm(s);
                    let x = b.vextract(I64, high as u8, v);
                    let a = o.addr(b);
                    b.store(MemTy::I64, Space::Guest, a, 0, x);
                }
                _ => return None,
            }
        }
        M::Movhlps | M::Movlhps => {
            let (Loc::Xmm(d), Loc::Xmm(s)) = (loc(ins, 0), loc(ins, 1)) else { return None };
            let a = b.read_xmm(d);
            let c = b.read_xmm(s);
            // movhlps: low = src high; movlhps: high = src low
            let idx = if m == M::Movhlps { dwords([6, 7, 2, 3]) } else { dwords([0, 1, 4, 5]) };
            let r = b.vshuf(idx, a, c);
            b.write_xmm(d, r);
        }
        // ------------------------------------------------------------- logic
        M::Pandn | M::Andnps | M::Andnpd => {
            // dst = !dst & src
            let a = o.vread(b, 0, full);
            let c = o.vread(b, 1, msize.max(1));
            let r = b.vbin(AndNot, c, a);
            o.vwrite(b, 0, full, r);
        }
        // ------------------------------------------------------- multiply high
        M::Pmuludq => {
            // the low unsigned dword of each qword, multiplied to 64 bits
            let a = o.vread(b, 0, full);
            let c = o.vread(b, 1, msize.max(1));
            let sh = b.c(32);
            let a = b.vshift(VShiftOp::Shl, I64, a, sh);
            let a = b.vshift(VShiftOp::ShrU, I64, a, sh);
            let c = b.vshift(VShiftOp::Shl, I64, c, sh);
            let c = b.vshift(VShiftOp::ShrU, I64, c, sh);
            let r = b.vbin(Mul(I64), a, c);
            o.vwrite(b, 0, full, r);
        }
        M::Pmulhw | M::Pmulhuw => {
            let a = o.vread(b, 0, full);
            let c = o.vread(b, 1, msize.max(1));
            let s = m == M::Pmulhw;
            let lo = b.vbin(if s { ExtMulLowS } else { ExtMulLowU }, a, c);
            let hi = b.vbin(if s { ExtMulHighS } else { ExtMulHighU }, a, c);
            let sh = b.c(16);
            let op = if s { VShiftOp::ShrS } else { VShiftOp::ShrU };
            let lo = b.vshift(op, I32, lo, sh);
            let hi = b.vshift(op, I32, hi, sh);
            let r = b.vbin(if s { NarrowS(I32) } else { NarrowU(I32) }, lo, hi);
            o.vwrite(b, 0, full, r);
        }
        // ------------------------------------------------------------ shifts
        M::Psllw | M::Pslld | M::Psllq | M::Psrlw | M::Psrld | M::Psrlq | M::Psraw | M::Psrad => {
            let lane = match m {
                M::Psllw | M::Psrlw | M::Psraw => I16,
                M::Pslld | M::Psrld | M::Psrad => I32,
                _ => I64,
            };
            let op = match m {
                M::Psllw | M::Pslld | M::Psllq => VShiftOp::Shl,
                M::Psraw | M::Psrad => VShiftOp::ShrS,
                _ => VShiftOp::ShrU,
            };
            let bits = lane.bits() as u64;
            let a = o.vread(b, 0, full);
            // the count: an immediate, or the low 64 bits of the source
            let count64 = if ins.op_kind(1) == OpKind::Immediate8 {
                b.c64(ins.immediate8() as u64)
            } else {
                let c = o.vread(b, 1, 8);
                b.vextract(I64, 0, c)
            };
            let lim = b.c64(if op == VShiftOp::ShrS { bits - 1 } else { bits });
            let big = b.bin64(BinOp::GeU, count64, lim);
            let c64 = b.cvt(CvtOp::Wrap, count64);
            let limc = b.c(if op == VShiftOp::ShrS { (bits - 1) as u32 } else { 0 });
            let cnt = b.select(Ty::I32, big, limc, c64);
            let sh = b.vshift(op, lane, a, cnt);
            let r = if op == VShiftOp::ShrS {
                sh
            } else {
                // logical shifts by >= width give zero
                let z = b.vzero();
                b.select(Ty::V128, big, z, sh)
            };
            o.vwrite(b, 0, full, r);
        }
        M::Pslldq | M::Psrldq => {
            let Loc::Xmm(d) = loc(ins, 0) else { return None };
            let n = (ins.immediate8() as u32).min(16) as u8;
            let a = b.read_xmm(d);
            let z = b.vzero();
            let idx: [u8; 16] = std::array::from_fn(|i| {
                let i = i as u8;
                if m == M::Pslldq {
                    if i >= n { i - n } else { 16 }
                } else if i + n < 16 {
                    i + n
                } else {
                    16
                }
            });
            let r = b.vshuf(idx, a, z);
            b.write_xmm(d, r);
        }
        // ---------------------------------------------------- unpack / pack
        M::Punpcklbw | M::Punpcklwd | M::Punpckldq | M::Punpcklqdq | M::Punpckhbw | M::Punpckhwd | M::Punpckhdq
        | M::Punpckhqdq | M::Unpcklps | M::Unpckhps | M::Unpcklpd | M::Unpckhpd => {
            let a = o.vread(b, 0, full);
            let c = o.vread(b, 1, msize.max(1));
            let idx: [u8; 16] = match (m, mmx) {
                (M::Punpcklbw, _) => std::array::from_fn(|i| if i % 2 == 0 { (i / 2) as u8 } else { 16 + (i / 2) as u8 }),
                (M::Punpckhbw, false) => std::array::from_fn(|i| if i % 2 == 0 { 8 + (i / 2) as u8 } else { 24 + (i / 2) as u8 }),
                (M::Punpckhbw, true) => std::array::from_fn(|i| {
                    let k = (i % 8) / 2;
                    if i % 2 == 0 { 4 + k as u8 } else { 20 + k as u8 }
                }),
                (M::Punpcklwd, _) => words([0, 8, 1, 9, 2, 10, 3, 11]),
                (M::Punpckhwd, false) => words([4, 12, 5, 13, 6, 14, 7, 15]),
                (M::Punpckhwd, true) => words([2, 10, 3, 11, 2, 10, 3, 11]),
                (M::Punpckldq | M::Unpcklps, _) => dwords([0, 4, 1, 5]),
                (M::Punpckhdq | M::Unpckhps, false) => dwords([2, 6, 3, 7]),
                (M::Punpckhdq, true) => dwords([1, 5, 1, 5]),
                (M::Punpcklqdq | M::Unpcklpd, _) => dwords([0, 1, 4, 5]),
                _ => dwords([2, 3, 6, 7]),
            };
            let r = b.vshuf(idx, a, c);
            o.vwrite(b, 0, full, r);
        }
        M::Packsswb | M::Packuswb | M::Packssdw => {
            let a = o.vread(b, 0, full);
            let c = o.vread(b, 1, msize.max(1));
            let op = match m {
                M::Packsswb => NarrowS(I16),
                M::Packuswb => NarrowU(I16),
                _ => NarrowS(I32),
            };
            let r = b.vbin(op, a, c);
            // MMX: 4 bytes from the destination's narrowing, then 4 from the source's
            let r = if mmx { b.vshuf(dwords([0, 2, 0, 2]), r, r) } else { r };
            o.vwrite(b, 0, full, r);
        }
        // ---------------------------------------------------------- shuffles
        M::Pshufd | M::Pshufw | M::Pshuflw | M::Pshufhw => {
            let c = o.vread(b, 1, msize.max(1));
            let imm = ins.immediate8();
            let sel = |k: u8| (imm >> (2 * k)) & 3;
            let idx = match m {
                M::Pshufd => dwords([sel(0), sel(1), sel(2), sel(3)]),
                M::Pshufw => words([sel(0), sel(1), sel(2), sel(3), sel(0), sel(1), sel(2), sel(3)]),
                M::Pshuflw => words([sel(0), sel(1), sel(2), sel(3), 4, 5, 6, 7]),
                _ => words([0, 1, 2, 3, 4 + sel(0), 4 + sel(1), 4 + sel(2), 4 + sel(3)]),
            };
            let r = b.vshuf(idx, c, c);
            o.vwrite(b, 0, full, r);
        }
        M::Shufps | M::Shufpd => {
            let a = o.vread(b, 0, 16);
            let c = o.vread(b, 1, 16);
            let imm = ins.immediate8();
            let idx = if m == M::Shufps {
                dwords([imm & 3, (imm >> 2) & 3, 4 + ((imm >> 4) & 3), 4 + ((imm >> 6) & 3)])
            } else {
                let (x, y) = (imm & 1, (imm >> 1) & 1);
                dwords([2 * x, 2 * x + 1, 4 + 2 * y, 5 + 2 * y])
            };
            let r = b.vshuf(idx, a, c);
            o.vwrite(b, 0, 16, r);
        }
        M::Pextrw => {
            let v = o.vread(b, 1, full);
            let lanes = if mmx { 4 } else { 8 };
            let x = b.vextract(I16, ins.immediate8() % lanes, v);
            o_write_gpr(b, ins, x)?;
        }
        M::Pinsrw => {
            let a = o.vread(b, 0, full);
            let x = match loc(ins, 1) {
                Loc::Gpr(r) => b.read_gpr(r),
                Loc::Mem => {
                    let ad = o.addr(b);
                    b.load(MemTy::U16, Space::Guest, ad, 0)
                }
                _ => return None,
            };
            let lanes = if mmx { 4 } else { 8 };
            let r = b.vreplace(I16, ins.immediate8() % lanes, a, x);
            o.vwrite(b, 0, full, r);
        }
        M::Pmovmskb | M::Movmskps | M::Movmskpd => {
            let v = o.vread(b, 1, full);
            let (src, keep) = match m {
                M::Pmovmskb => (v, if mmx { 0xFF } else { 0xFFFF }),
                M::Movmskps => (b.vshuf([3, 7, 11, 15, 3, 7, 11, 15, 3, 7, 11, 15, 3, 7, 11, 15], v, v), 0xF),
                _ => (b.vshuf([7, 15, 7, 15, 7, 15, 7, 15, 7, 15, 7, 15, 7, 15, 7, 15], v, v), 0x3),
            };
            let d = b.val(Ty::I32);
            b.insts.push(Inst::VBitmask(d, src));
            let x = b.bini(BinOp::And, d, keep);
            o_write_gpr(b, ins, x)?;
        }
        // --------------------------------------------------- scalar floats
        M::Addss | M::Subss | M::Mulss | M::Divss | M::Minss | M::Maxss | M::Addsd | M::Subsd | M::Mulsd | M::Divsd
        | M::Minsd | M::Maxsd | M::Sqrtss | M::Sqrtsd => {
            let lane = if matches!(m, M::Addss | M::Subss | M::Mulss | M::Divss | M::Minss | M::Maxss | M::Sqrtss) { F32 } else { F64 };
            let Loc::Xmm(d) = loc(ins, 0) else { return None };
            let a = b.read_xmm(d);
            let s = o.fscalar(b, 1, lane);
            let sv = b.vsplat(lane, s);
            let r = match m {
                M::Addss | M::Addsd => b.vbin(Add(lane), a, sv),
                M::Subss | M::Subsd => b.vbin(Sub(lane), a, sv),
                M::Mulss | M::Mulsd => b.vbin(Mul(lane), a, sv),
                M::Divss | M::Divsd => b.vbin(Div(lane), a, sv),
                M::Minss | M::Minsd => b.vbin(PMin(lane), sv, a),
                M::Maxss | M::Maxsd => b.vbin(PMax(lane), sv, a),
                _ => b.vun(VUnOp::Sqrt(lane), sv),
            };
            let r = merge_low(b, lane, a, r);
            b.write_xmm(d, r);
        }
        M::Minps | M::Maxps | M::Minpd | M::Maxpd | M::Sqrtps | M::Sqrtpd => {
            let lane = if matches!(m, M::Minps | M::Maxps | M::Sqrtps) { F32 } else { F64 };
            let a = o.vread(b, 0, 16);
            let c = o.vread(b, 1, 16);
            // x86 min/max: dst < src ? dst : src (NaN and equal give src)
            let r = match m {
                M::Minps | M::Minpd => b.vbin(PMin(lane), c, a),
                M::Maxps | M::Maxpd => b.vbin(PMax(lane), c, a),
                _ => b.vun(VUnOp::Sqrt(lane), c),
            };
            o.vwrite(b, 0, 16, r);
        }
        // reciprocal approximations: computed exactly (within the 1.5 * 2^-12
        // relative error the hardware guarantees)
        M::Rcpss | M::Rsqrtss | M::Rcpps | M::Rsqrtps => {
            let scalar = matches!(m, M::Rcpss | M::Rsqrtss);
            let c = if scalar {
                let s = o.fscalar(b, 1, F32);
                b.vsplat(F32, s)
            } else {
                o.vread(b, 1, 16)
            };
            let one = b.c(0x3F80_0000);
            let one = b.vsplat(I32, one);
            let den = if matches!(m, M::Rsqrtss | M::Rsqrtps) { b.vun(VUnOp::Sqrt(F32), c) } else { c };
            let r = b.vbin(Div(F32), one, den);
            if scalar {
                let Loc::Xmm(d) = loc(ins, 0) else { return None };
                let a = b.read_xmm(d);
                let r = merge_low(b, F32, a, r);
                b.write_xmm(d, r);
            } else {
                o.vwrite(b, 0, 16, r);
            }
        }
        M::Comiss | M::Ucomiss | M::Comisd | M::Ucomisd => {
            let lane = if matches!(m, M::Comiss | M::Ucomiss) { F32 } else { F64 };
            let a = o.fscalar(b, 0, lane);
            let c = o.fscalar(b, 1, lane);
            let lt = b.fcmp(FCmpOp::Lt, a, c);
            let eq = b.fcmp(FCmpOp::Eq, a, c);
            let ord = b.fcmp(FCmpOp::Ord, a, c);
            let un = b.bini(BinOp::Xor, ord, 1);
            let cf = b.bin(BinOp::Or, lt, un);
            let zf = b.bin(BinOp::Or, eq, un);
            let z = b.c(0);
            b.set_flag(Flag::CF, cf);
            b.set_flag(Flag::ZF, zf);
            b.set_flag(Flag::PF, un);
            b.set_flag(Flag::OF, z);
            b.set_flag(Flag::SF, z);
            b.set_flag(Flag::AF, z);
        }
        M::Cmpss | M::Cmpsd | M::Cmpps | M::Cmppd => {
            let lane = if matches!(m, M::Cmpss | M::Cmpps) { F32 } else { F64 };
            let scalar = matches!(m, M::Cmpss | M::Cmpsd);
            let a = o.vread(b, 0, 16);
            let c = if scalar {
                let s = o.fscalar(b, 1, lane);
                b.vsplat(lane, s)
            } else {
                o.vread(b, 1, 16)
            };
            let pred = ins.immediate8() & 7;
            let unord = |b: &mut Builder| {
                let x = b.vbin(Ne(lane), a, a);
                let y = b.vbin(Ne(lane), c, c);
                b.vbin(Or, x, y)
            };
            let r = match pred {
                0 => b.vbin(Eq(lane), a, c),
                1 => b.vbin(Lt(lane), a, c),
                2 => b.vbin(Le(lane), a, c),
                3 => unord(b),
                4 => b.vbin(Ne(lane), a, c),
                5 | 6 => {
                    let x = b.vbin(if pred == 5 { Lt(lane) } else { Le(lane) }, a, c);
                    let ones = b.vones();
                    b.vbin(Xor, x, ones)
                }
                _ => {
                    let u = unord(b);
                    let ones = b.vones();
                    b.vbin(Xor, u, ones)
                }
            };
            let r = if scalar { merge_low(b, lane, a, r) } else { r };
            o.vwrite(b, 0, 16, r);
        }
        // ------------------------------------------------------ conversions
        M::Cvtsi2ss | M::Cvtsi2sd => {
            let lane = if m == M::Cvtsi2ss { F32 } else { F64 };
            let Loc::Xmm(d) = loc(ins, 0) else { return None };
            let x = match loc(ins, 1) {
                Loc::Gpr(r) => b.read_gpr(r),
                Loc::Mem => {
                    let ad = o.addr(b);
                    b.load(MemTy::I32, Space::Guest, ad, 0)
                }
                _ => return None,
            };
            let f = b.cvt(CvtOp::F64FromI32S, x);
            let a = b.read_xmm(d);
            let r = b.vreplace(lane, 0, a, f);
            b.write_xmm(d, r);
        }
        M::Cvttss2si | M::Cvtss2si | M::Cvttsd2si | M::Cvtsd2si => {
            let lane = if matches!(m, M::Cvttss2si | M::Cvtss2si) { F32 } else { F64 };
            let f = o.fscalar(b, 1, lane);
            let x = f2i32(b, f, matches!(m, M::Cvttss2si | M::Cvttsd2si));
            o_write_gpr(b, ins, x)?;
        }
        M::Cvtss2sd | M::Cvtsd2ss => {
            let (from, to) = if m == M::Cvtss2sd { (F32, F64) } else { (F64, F32) };
            let Loc::Xmm(d) = loc(ins, 0) else { return None };
            let f = o.fscalar(b, 1, from);
            let a = b.read_xmm(d);
            let r = b.vreplace(to, 0, a, f);
            b.write_xmm(d, r);
        }
        M::Cvtps2pd | M::Cvtpd2ps | M::Cvtdq2ps | M::Cvttps2dq | M::Cvtdq2pd | M::Cvttpd2dq => {
            let c = o.vread(b, 1, msize.max(8));
            let op = match m {
                M::Cvtps2pd => VUnOp::PromoteLowF32,
                M::Cvtpd2ps => VUnOp::DemoteF64Zero,
                M::Cvtdq2ps => VUnOp::ConvertI32ToF32,
                M::Cvttps2dq => VUnOp::TruncSatF32ToI32,
                M::Cvtdq2pd => VUnOp::ConvertLowI32ToF64,
                _ => VUnOp::TruncSatF64ToI32Zero,
            };
            let r = b.vun(op, c);
            o.vwrite(b, 0, 16, r);
        }
        // ------------------------------------------------------------ MXCSR
        M::Ldmxcsr => {
            let a = o.addr(b);
            let x = b.load(MemTy::I32, Space::Guest, a, 0);
            b.cpu_store(MemTy::I32, abi::CPU_MXCSR, x);
        }
        M::Stmxcsr => {
            let x = b.cpu_load(MemTy::I32, abi::CPU_MXCSR);
            let a = o.addr(b);
            b.store(MemTy::I32, Space::Guest, a, 0, x);
        }
        _ => return None,
    }
    Some(())
}

/// Write an i32 result to the general register destination of "ins".
fn o_write_gpr(b: &mut Builder, ins: &Instruction, x: V) -> Option<()> {
    match loc(ins, 0) {
        Loc::Gpr(r) => {
            b.write_gpr(r, x);
            Some(())
        }
        _ => None,
    }
}
