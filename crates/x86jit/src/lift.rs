//! x86 -> IR semantics.

use std::collections::BTreeMap;

use iced_x86::{ConditionCode, FlowControl, Instruction, MemorySize, Mnemonic as M, OpKind, Register};

use crate::abi::{self, helper, Flag, ALL_FLAGS};
use crate::cfg::{FunctionCfg, Intrinsic, LongOp};
use crate::ir::*;

mod simd;

const EAX: u8 = 0;
const ECX: u8 = 1;
const EDX: u8 = 2;
const EBX: u8 = 3;
const ESP: u8 = 4;
const EBP: u8 = 5;
const ESI: u8 = 6;
const EDI: u8 = 7;

#[derive(Clone, Copy)]
enum Part {
    R32,
    R16,
    L8,
    H8,
}

fn gpr(r: Register) -> Option<(u8, Part)> {
    let full = r.full_register32();
    if !(Register::EAX..=Register::EDI).contains(&full) {
        return None;
    }
    let idx = (full as u32 - Register::EAX as u32) as u8;
    let part = match r.size() {
        4 => Part::R32,
        2 => Part::R16,
        1 => {
            if matches!(r, Register::AH | Register::CH | Register::DH | Register::BH) {
                Part::H8
            } else {
                Part::L8
            }
        }
        _ => return None,
    };
    Some((idx, part))
}

fn mask(w: u32) -> u32 {
    if w >= 32 { u32::MAX } else { (1u32 << w) - 1 }
}

/// What the last flag-setting instruction in this block computed, so that a
/// following jcc/setcc/cmovcc can use a direct comparison.
#[derive(Clone, Copy)]
enum LastFlags {
    Unknown,
    Sub { a: V, b: V, res: V, w: u32 },
    Logic { res: V, w: u32 },
}

/// (entry TOP, pushes/pops since, cached slots (value, dirty), TOP changed)
type FpuCache = (Option<V>, u32, [Option<(V, bool)>; 8], bool);

pub struct Builder {
    pub types: Vec<Ty>,
    pub insts: Vec<Inst>,
    regs: [Option<V>; 8],
    flags: [Option<V>; 7],
    last: LastFlags,
    /// x87 cache for this block (see Builder::st)
    ftop0: Option<V>,
    fdelta: u32,
    fslots: [Option<(V, bool)>; 8],
    ftop_dirty: bool,
    /// MMX/SSE registers cached in this block: xmm0..7 then mm0..7 as
    /// (value, dirty); dirty ones are stored by vflush (see lift/simd.rs)
    pub(crate) vregs: [Option<(V, bool)>; 16],
    /// TOP is known to be 0 since the last MMX instruction (no x87 since)
    pub(crate) mmx_top0: bool,
    ins_addr: u32,
    /// an operand used a register the lifter does not model (MMX/SSE/...)
    bad_register: Option<Register>,
    /// unsupported instructions met while lifting this block
    unimpl: Vec<u32>,
}

impl Builder {
    fn new(types: Vec<Ty>) -> Self {
        Builder {
            types,
            insts: Vec::new(),
            regs: [None; 8],
            flags: [None; 7],
            last: LastFlags::Unknown,
            ftop0: None,
            fdelta: 0,
            fslots: [None; 8],
            ftop_dirty: false,
            vregs: [None; 16],
            mmx_top0: false,
            ins_addr: 0,
            bad_register: None,
            unimpl: Vec::new(),
        }
    }
    fn val(&mut self, ty: Ty) -> V {
        let v = V(self.types.len() as u32);
        self.types.push(ty);
        v
    }
    fn c(&mut self, x: u32) -> V {
        let v = self.val(Ty::I32);
        self.insts.push(Inst::I32(v, x));
        v
    }
    fn c64(&mut self, x: u64) -> V {
        let v = self.val(Ty::I64);
        self.insts.push(Inst::I64(v, x));
        v
    }
    fn cf(&mut self, x: f64) -> V {
        let v = self.val(Ty::F64);
        self.insts.push(Inst::F64(v, x));
        v
    }
    fn bin(&mut self, op: BinOp, a: V, b: V) -> V {
        let v = self.val(Ty::I32);
        self.insts.push(Inst::Bin(v, op, a, b));
        v
    }
    fn bini(&mut self, op: BinOp, a: V, b: u32) -> V {
        let c = self.c(b);
        self.bin(op, a, c)
    }
    fn bin64(&mut self, op: BinOp, a: V, b: V) -> V {
        let ty = if op.is_compare() { Ty::I32 } else { Ty::I64 };
        let v = self.val(ty);
        self.insts.push(Inst::Bin64(v, op, a, b));
        v
    }
    fn un(&mut self, op: UnOp, a: V) -> V {
        let v = self.val(Ty::I32);
        self.insts.push(Inst::Un(v, op, a));
        v
    }
    fn cvt(&mut self, op: CvtOp, a: V) -> V {
        let ty = match op {
            CvtOp::ExtendU | CvtOp::ExtendS | CvtOp::I64TruncF64S | CvtOp::F64Bits => Ty::I64,
            CvtOp::Wrap => Ty::I32,
            CvtOp::F64FromI32S | CvtOp::F64FromI64S | CvtOp::BitsF64 | CvtOp::RoundF32 => Ty::F64,
        };
        let v = self.val(ty);
        self.insts.push(Inst::Cvt(v, op, a));
        v
    }
    fn fbin(&mut self, op: FBinOp, a: V, b: V) -> V {
        let v = self.val(Ty::F64);
        self.insts.push(Inst::FBin(v, op, a, b));
        v
    }
    fn fun(&mut self, op: FUnOp, a: V) -> V {
        let v = self.val(Ty::F64);
        self.insts.push(Inst::FUn(v, op, a));
        v
    }
    fn fcmp(&mut self, op: FCmpOp, a: V, b: V) -> V {
        let v = self.val(Ty::I32);
        self.insts.push(Inst::FCmp(v, op, a, b));
        v
    }
    fn select(&mut self, ty: Ty, cond: V, a: V, b: V) -> V {
        let v = self.val(ty);
        self.insts.push(Inst::Select(v, ty, cond, a, b));
        v
    }
    fn load(&mut self, ty: MemTy, space: Space, addr: V, off: u32) -> V {
        let v = self.val(ty.value_ty());
        self.insts.push(Inst::Load(v, ty, space, addr, off));
        v
    }
    fn store(&mut self, ty: MemTy, space: Space, addr: V, off: u32, val: V) {
        self.insts.push(Inst::Store(ty, space, addr, off, val));
    }
    fn helper(&mut self, id: i32, a: V, b: V) -> V {
        // helpers read and write the x87 and SIMD state in the CPU block
        self.fflush();
        self.vflush();
        let v = self.val(Ty::I32);
        self.insts.push(Inst::Helper(Some(v), id, a, b));
        self.finvalidate();
        self.vregs = [None; 16];
        v
    }
    fn cpu_load(&mut self, ty: MemTy, off: u32) -> V {
        let z = self.c(0);
        self.load(ty, Space::Cpu, z, off)
    }
    fn cpu_store(&mut self, ty: MemTy, off: u32, val: V) {
        let z = self.c(0);
        self.store(ty, Space::Cpu, z, off, val);
    }

    // -- registers ---------------------------------------------------------
    fn reg(&mut self, r: u8) -> V {
        if let Some(v) = self.regs[r as usize] {
            return v;
        }
        let v = self.val(Ty::I32);
        self.insts.push(Inst::GetReg(v, r));
        self.regs[r as usize] = Some(v);
        v
    }
    fn set_reg(&mut self, r: u8, v: V) {
        self.insts.push(Inst::SetReg(r, v));
        self.regs[r as usize] = Some(v);
    }
    fn invalidate_regs(&mut self) {
        self.regs = [None; 8];
    }
    fn read_gpr(&mut self, r: Register) -> V {
        if r.is_segment_register() {
            // flat Win32 selectors
            let sel = match r {
                Register::CS => 0x1B,
                Register::FS => 0x3B,
                Register::GS => 0,
                _ => 0x23,
            };
            return self.c(sel);
        }
        let Some((idx, part)) = gpr(r) else {
            self.bad_register = Some(r);
            return self.c(0);
        };
        let full = self.reg(idx);
        match part {
            Part::R32 => full,
            Part::R16 => self.bini(BinOp::And, full, 0xFFFF),
            Part::L8 => self.bini(BinOp::And, full, 0xFF),
            Part::H8 => {
                let s = self.bini(BinOp::ShrU, full, 8);
                self.bini(BinOp::And, s, 0xFF)
            }
        }
    }
    fn write_gpr(&mut self, r: Register, v: V) {
        if r.is_segment_register() {
            return; // segment loads are ignored (flat model)
        }
        let Some((idx, part)) = gpr(r) else {
            self.bad_register = Some(r);
            return;
        };
        let new = match part {
            Part::R32 => v,
            Part::R16 | Part::L8 => {
                let m = if matches!(part, Part::R16) { 0xFFFF } else { 0xFF };
                let old = self.reg(idx);
                let hi = self.bini(BinOp::And, old, !m);
                let lo = self.bini(BinOp::And, v, m);
                self.bin(BinOp::Or, hi, lo)
            }
            Part::H8 => {
                let old = self.reg(idx);
                let keep = self.bini(BinOp::And, old, 0xFFFF_00FF);
                let b = self.bini(BinOp::And, v, 0xFF);
                let sh = self.bini(BinOp::Shl, b, 8);
                self.bin(BinOp::Or, keep, sh)
            }
        };
        self.set_reg(idx, new);
    }

    // -- flags -------------------------------------------------------------
    fn flag(&mut self, f: Flag) -> V {
        if let Some(v) = self.flags[f as usize] {
            return v;
        }
        let v = self.val(Ty::I32);
        self.insts.push(Inst::GetFlag(v, f));
        self.flags[f as usize] = Some(v);
        v
    }
    fn set_flag(&mut self, f: Flag, v: V) {
        self.insts.push(Inst::SetFlag(f, v));
        self.flags[f as usize] = Some(v);
        if f != Flag::DF {
            self.last = LastFlags::Unknown;
        }
    }
    fn invalidate_flags(&mut self) {
        self.flags = [None; 7];
        self.last = LastFlags::Unknown;
    }
    fn msb(&mut self, v: V, w: u32) -> V {
        let s = self.bini(BinOp::ShrU, v, w - 1);
        self.bini(BinOp::And, s, 1)
    }
    fn set_szp(&mut self, res: V, w: u32) {
        let m = if w == 32 { res } else { self.bini(BinOp::And, res, mask(w)) };
        let zf = self.un(UnOp::Eqz, m);
        self.set_flag(Flag::ZF, zf);
        let sf = self.msb(m, w);
        self.set_flag(Flag::SF, sf);
        let lo = self.bini(BinOp::And, res, 0xFF);
        let pc = self.un(UnOp::Popcnt, lo);
        let p1 = self.bini(BinOp::And, pc, 1);
        let pf = self.bini(BinOp::Xor, p1, 1);
        self.set_flag(Flag::PF, pf);
    }
    fn set_af(&mut self, a: V, b: V, res: V) {
        let x = self.bin(BinOp::Xor, a, b);
        let y = self.bin(BinOp::Xor, x, res);
        let s = self.bini(BinOp::ShrU, y, 4);
        let af = self.bini(BinOp::And, s, 1);
        self.set_flag(Flag::AF, af);
    }
    fn flags_logic(&mut self, res: V, w: u32) {
        let z = self.c(0);
        self.set_flag(Flag::CF, z);
        self.set_flag(Flag::OF, z);
        self.set_flag(Flag::AF, z);
        self.set_szp(res, w);
        self.last = LastFlags::Logic { res, w };
    }
    /// a + b (+ carry) at width w; a and b are zero-extended to w bits.
    fn flags_add(&mut self, a: V, b: V, res: V, w: u32, carry: Option<V>) {
        let cf = if w < 32 {
            let s = self.bini(BinOp::ShrU, res, w);
            self.bini(BinOp::And, s, 1)
        } else {
            match carry {
                None => self.bin(BinOp::LtU, res, a),
                Some(c) => {
                    let lt = self.bin(BinOp::LtU, res, a);
                    let eq = self.bin(BinOp::Eq, res, a);
                    let ce = self.bin(BinOp::And, eq, c);
                    self.bin(BinOp::Or, lt, ce)
                }
            }
        };
        self.set_flag(Flag::CF, cf);
        let x1 = self.bin(BinOp::Xor, a, res);
        let x2 = self.bin(BinOp::Xor, b, res);
        let x = self.bin(BinOp::And, x1, x2);
        let of = self.msb(x, w);
        self.set_flag(Flag::OF, of);
        self.set_af(a, b, res);
        self.set_szp(res, w);
    }
    /// a - b (- borrow) at width w.
    fn flags_sub(&mut self, a: V, b: V, res: V, w: u32, borrow: Option<V>) {
        let cf = match borrow {
            None => self.bin(BinOp::LtU, a, b),
            Some(c) => {
                let lt = self.bin(BinOp::LtU, a, b);
                let eq = self.bin(BinOp::Eq, a, b);
                let ce = self.bin(BinOp::And, eq, c);
                self.bin(BinOp::Or, lt, ce)
            }
        };
        self.set_flag(Flag::CF, cf);
        let x1 = self.bin(BinOp::Xor, a, b);
        let x2 = self.bin(BinOp::Xor, a, res);
        let x = self.bin(BinOp::And, x1, x2);
        let of = self.msb(x, w);
        self.set_flag(Flag::OF, of);
        self.set_af(a, b, res);
        self.set_szp(res, w);
        if borrow.is_none() {
            self.last = LastFlags::Sub { a, b, res, w };
        }
    }

    fn sext(&mut self, v: V, w: u32) -> V {
        match w {
            8 => self.un(UnOp::Ext8S, v),
            16 => self.un(UnOp::Ext16S, v),
            _ => v,
        }
    }

    /// Evaluate an x86 condition code to an i32 0/1.
    fn cond(&mut self, cc: ConditionCode) -> V {
        use ConditionCode as C;
        match self.last {
            LastFlags::Sub { a, b, res, w } => {
                let (sa, sb) = (self.sext(a, w), self.sext(b, w));
                let op = match cc {
                    C::e => Some((BinOp::Eq, a, b)),
                    C::ne => Some((BinOp::Ne, a, b)),
                    C::b => Some((BinOp::LtU, a, b)),
                    C::ae => Some((BinOp::GeU, a, b)),
                    C::be => Some((BinOp::LeU, a, b)),
                    C::a => Some((BinOp::GtU, a, b)),
                    C::l => Some((BinOp::LtS, sa, sb)),
                    C::ge => Some((BinOp::GeS, sa, sb)),
                    C::le => Some((BinOp::LeS, sa, sb)),
                    C::g => Some((BinOp::GtS, sa, sb)),
                    C::s => {
                        return self.msb(res, w);
                    }
                    C::ns => {
                        let m = self.msb(res, w);
                        return self.bini(BinOp::Xor, m, 1);
                    }
                    _ => None,
                };
                if let Some((op, x, y)) = op {
                    return self.bin(op, x, y);
                }
            }
            LastFlags::Logic { res, w } => {
                let m = if w == 32 { res } else { self.bini(BinOp::And, res, mask(w)) };
                let z = self.c(0);
                match cc {
                    C::e | C::be => return self.un(UnOp::Eqz, m),
                    C::ne | C::a => return self.bin(BinOp::Ne, m, z),
                    C::s | C::l => return self.msb(m, w),
                    C::ns | C::ge => {
                        let s = self.msb(m, w);
                        return self.bini(BinOp::Xor, s, 1);
                    }
                    C::le => {
                        let sm = self.sext(m, w);
                        return self.bin(BinOp::LeS, sm, z);
                    }
                    C::g => {
                        let sm = self.sext(m, w);
                        return self.bin(BinOp::GtS, sm, z);
                    }
                    C::b => return self.c(0),
                    C::ae => return self.c(1),
                    _ => {}
                }
            }
            LastFlags::Unknown => {}
        }
        let not = |b: &mut Builder, v: V| b.bini(BinOp::Xor, v, 1);
        match cc {
            C::o => self.flag(Flag::OF),
            C::no => {
                let f = self.flag(Flag::OF);
                not(self, f)
            }
            C::b => self.flag(Flag::CF),
            C::ae => {
                let f = self.flag(Flag::CF);
                not(self, f)
            }
            C::e => self.flag(Flag::ZF),
            C::ne => {
                let f = self.flag(Flag::ZF);
                not(self, f)
            }
            C::be => {
                let c = self.flag(Flag::CF);
                let z = self.flag(Flag::ZF);
                self.bin(BinOp::Or, c, z)
            }
            C::a => {
                let c = self.flag(Flag::CF);
                let z = self.flag(Flag::ZF);
                let o = self.bin(BinOp::Or, c, z);
                not(self, o)
            }
            C::s => self.flag(Flag::SF),
            C::ns => {
                let f = self.flag(Flag::SF);
                not(self, f)
            }
            C::p => self.flag(Flag::PF),
            C::np => {
                let f = self.flag(Flag::PF);
                not(self, f)
            }
            C::l => {
                let s = self.flag(Flag::SF);
                let o = self.flag(Flag::OF);
                self.bin(BinOp::Ne, s, o)
            }
            C::ge => {
                let s = self.flag(Flag::SF);
                let o = self.flag(Flag::OF);
                self.bin(BinOp::Eq, s, o)
            }
            C::le => {
                let s = self.flag(Flag::SF);
                let o = self.flag(Flag::OF);
                let ne = self.bin(BinOp::Ne, s, o);
                let z = self.flag(Flag::ZF);
                self.bin(BinOp::Or, ne, z)
            }
            C::g => {
                let s = self.flag(Flag::SF);
                let o = self.flag(Flag::OF);
                let eq = self.bin(BinOp::Eq, s, o);
                let z = self.flag(Flag::ZF);
                let nz = not(self, z);
                self.bin(BinOp::And, eq, nz)
            }
            C::None => self.c(1),
        }
    }

    // -- memory operands ---------------------------------------------------
    fn ea(&mut self, ins: &Instruction) -> V {
        let mut acc: Option<V> = None;
        let base = ins.memory_base();
        if base != Register::None {
            acc = Some(self.read_gpr(base));
        }
        let index = ins.memory_index();
        if index != Register::None {
            let iv = self.read_gpr(index);
            let scaled = match ins.memory_index_scale() {
                1 => iv,
                s => self.bini(BinOp::Shl, iv, s.trailing_zeros()),
            };
            acc = Some(match acc {
                Some(a) => self.bin(BinOp::Add, a, scaled),
                None => scaled,
            });
        }
        let disp = ins.memory_displacement32();
        let mut addr = match acc {
            Some(a) if disp != 0 => self.bini(BinOp::Add, a, disp),
            Some(a) => a,
            None => self.c(disp),
        };
        if ins.memory_segment() == Register::FS || ins.memory_segment() == Register::GS {
            let off = if ins.memory_segment() == Register::FS { abi::CPU_FS_BASE } else { abi::CPU_GS_BASE };
            let seg = self.cpu_load(MemTy::I32, off);
            addr = self.bin(BinOp::Add, addr, seg);
        }
        addr
    }
    fn gload(&mut self, w: u32, addr: V) -> V {
        let ty = match w {
            8 => MemTy::U8,
            16 => MemTy::U16,
            _ => MemTy::I32,
        };
        self.load(ty, Space::Guest, addr, 0)
    }
    fn gstore(&mut self, w: u32, addr: V, v: V) {
        let ty = match w {
            8 => MemTy::U8,
            16 => MemTy::U16,
            _ => MemTy::I32,
        };
        self.store(ty, Space::Guest, addr, 0, v);
    }
    fn push(&mut self, v: V) {
        let sp = self.reg(ESP);
        let nsp = self.bini(BinOp::Sub, sp, 4);
        self.gstore(32, nsp, v);
        self.set_reg(ESP, nsp);
    }
    fn push16(&mut self, v: V) {
        let sp = self.reg(ESP);
        let nsp = self.bini(BinOp::Sub, sp, 2);
        self.gstore(16, nsp, v);
        self.set_reg(ESP, nsp);
    }
    fn pop16(&mut self) -> V {
        let sp = self.reg(ESP);
        let v = self.gload(16, sp);
        let nsp = self.bini(BinOp::Add, sp, 2);
        self.set_reg(ESP, nsp);
        v
    }
    fn pop(&mut self) -> V {
        let sp = self.reg(ESP);
        let v = self.gload(32, sp);
        let nsp = self.bini(BinOp::Add, sp, 4);
        self.set_reg(ESP, nsp);
        v
    }

    // -- x87 ---------------------------------------------------------------
    // The register stack lives in the CPU block (FPU_ST + 8 * physical index,
    // TOP at FPU_TOP).  Within a block, slots are cached by their position
    // relative to the TOP at block entry ("ftop0"), which pushes and pops move
    // statically ("fdelta"); dirty slots and TOP are written back by fflush at
    // the block end and before anything that reads the state from memory.
    fn ftop0(&mut self) -> V {
        if let Some(t) = self.ftop0 {
            return t;
        }
        let t = self.cpu_load(MemTy::I32, abi::FPU_TOP);
        self.ftop0 = Some(t);
        t
    }
    /// The current TOP (0..7).
    fn top(&mut self) -> V {
        let t0 = self.ftop0();
        if self.fdelta == 0 {
            return t0;
        }
        let t = self.bini(BinOp::Add, t0, self.fdelta);
        self.bini(BinOp::And, t, 7)
    }
    /// cpu-relative byte offset (minus FPU_ST) of the slot at entry-relative position k
    fn fslot_addr(&mut self, k: u32) -> V {
        let t0 = self.ftop0();
        let p = if k == 0 { t0 } else { self.bini(BinOp::Add, t0, k) };
        let m = self.bini(BinOp::And, p, 7);
        self.bini(BinOp::Shl, m, 3)
    }
    fn st(&mut self, i: u32) -> V {
        let k = (self.fdelta + i) & 7;
        if let Some((v, _)) = self.fslots[k as usize] {
            return v;
        }
        // the slot's memory must hold pending MMX writes (registers alias)
        self.mm_flush();
        let a = self.fslot_addr(k);
        let v = self.load(MemTy::F64, Space::Cpu, a, abi::FPU_ST);
        self.fslots[k as usize] = Some((v, false));
        v
    }
    fn set_st(&mut self, i: u32, v: V) {
        let k = (self.fdelta + i) & 7;
        self.ftop0();
        // an x87 write may land in any MMX register: store pending MMX writes
        // first (this one is stored after them) and forget cached MMX values
        self.mm_flush();
        for r in &mut self.vregs[8..] {
            *r = None;
        }
        self.fslots[k as usize] = Some((v, true));
    }
    fn fpush(&mut self, v: V) {
        self.ftop0();
        self.mmx_top0 = false;
        self.fdelta = (self.fdelta + 7) & 7;
        self.ftop_dirty = true;
        self.set_st(0, v);
    }
    fn fpop(&mut self) {
        self.ftop0();
        self.mmx_top0 = false;
        self.fdelta = (self.fdelta + 1) & 7;
        self.ftop_dirty = true;
    }
    /// Write cached slots and TOP back to the CPU block (the cache stays valid).
    pub fn fflush(&mut self) {
        for k in 0..8u32 {
            if let Some((v, true)) = self.fslots[k as usize] {
                let a = self.fslot_addr(k);
                self.store(MemTy::F64, Space::Cpu, a, abi::FPU_ST, v);
                self.fslots[k as usize] = Some((v, false));
            }
        }
        if self.ftop_dirty {
            let t = self.top();
            self.cpu_store(MemTy::I32, abi::FPU_TOP, t);
            self.ftop_dirty = false;
        }
    }
    /// Forget the cache (after code that may change the x87 state in memory).
    fn finvalidate(&mut self) {
        self.ftop0 = None;
        self.fdelta = 0;
        self.fslots = [None; 8];
        self.ftop_dirty = false;
        self.mmx_top0 = false;
    }
    /// Set TOP to a known value (fninit, MMX): flush, store it, restart the cache.
    fn set_top(&mut self, t: V) {
        self.fflush();
        self.cpu_store(MemTy::I32, abi::FPU_TOP, t);
        self.finvalidate();
        self.ftop0 = Some(t);
    }
    fn fstate(&self) -> FpuCache {
        (self.ftop0, self.fdelta, self.fslots, self.ftop_dirty)
    }
    fn set_fstate(&mut self, s: FpuCache) {
        (self.ftop0, self.fdelta, self.fslots, self.ftop_dirty) = s;
    }
    /// Set C3/C2/C0 from a comparison of a with b (C1 cleared).
    fn fcom_flags(&mut self, a: V, b: V) {
        let lt = self.fcmp(FCmpOp::Lt, a, b);
        let eq = self.fcmp(FCmpOp::Eq, a, b);
        let ord = self.fcmp(FCmpOp::Ord, a, b);
        let un = self.bini(BinOp::Xor, ord, 1);
        let c0 = self.bin(BinOp::Or, lt, un);
        let c3 = self.bin(BinOp::Or, eq, un);
        let sw = self.cpu_load(MemTy::I32, abi::FPU_SW);
        let keep = self.bini(BinOp::And, sw, !0x4700u32);
        let b0 = self.bini(BinOp::Shl, c0, 8);
        let b2 = self.bini(BinOp::Shl, un, 10);
        let b3 = self.bini(BinOp::Shl, c3, 14);
        let x = self.bin(BinOp::Or, keep, b0);
        let x = self.bin(BinOp::Or, x, b2);
        let x = self.bin(BinOp::Or, x, b3);
        self.cpu_store(MemTy::I32, abi::FPU_SW, x);
    }
    /// fcomi: ZF, PF, CF from the comparison (OF/SF/AF cleared).
    fn fcomi_flags(&mut self, a: V, b: V) {
        let lt = self.fcmp(FCmpOp::Lt, a, b);
        let eq = self.fcmp(FCmpOp::Eq, a, b);
        let ord = self.fcmp(FCmpOp::Ord, a, b);
        let un = self.bini(BinOp::Xor, ord, 1);
        let cf = self.bin(BinOp::Or, lt, un);
        let zf = self.bin(BinOp::Or, eq, un);
        let z = self.c(0);
        self.set_flag(Flag::CF, cf);
        self.set_flag(Flag::ZF, zf);
        self.set_flag(Flag::PF, un);
        self.set_flag(Flag::OF, z);
        self.set_flag(Flag::SF, z);
        self.set_flag(Flag::AF, z);
    }
    /// Round to an integral f64 per the x87 control word (RC field); keeps -0.0.
    fn fround(&mut self, v: V) -> V {
        {
            let cw = self.cpu_load(MemTy::I32, abi::FPU_CW);
            let s = self.bini(BinOp::ShrU, cw, 10);
            let rc = self.bini(BinOp::And, s, 3);
            let near = self.fun(FUnOp::Nearest, v);
            let down = self.fun(FUnOp::Floor, v);
            let up = self.fun(FUnOp::Ceil, v);
            let tr = self.fun(FUnOp::Trunc, v);
            let is1 = self.bini(BinOp::Eq, rc, 1);
            let is2 = self.bini(BinOp::Eq, rc, 2);
            let is3 = self.bini(BinOp::Eq, rc, 3);
            let x = self.select(Ty::F64, is3, tr, near);
            let x = self.select(Ty::F64, is2, up, x);
            self.select(Ty::F64, is1, down, x)
        }
    }
    /// Round per the x87 control word (or truncate) and convert to i64.
    fn fround_to_i64(&mut self, v: V, truncate: bool) -> V {
        let r = if truncate { self.fun(FUnOp::Trunc, v) } else { self.fround(v) };
        let i = self.cvt(CvtOp::I64TruncF64S, r);
        // NaN and values outside the i64 range give the "integer indefinite" value
        let lo = self.cf(-9.223_372_036_854_775_808e18);
        let hi = self.cf(9.223_372_036_854_775_808e18);
        let ge = self.fcmp(FCmpOp::Ge, r, lo);
        let lt = self.fcmp(FCmpOp::Lt, r, hi);
        let ok = self.bin(BinOp::And, ge, lt);
        let indef = self.c64(0x8000_0000_0000_0000);
        self.select(Ty::I64, ok, i, indef)
    }
}

/// Lift a discovered function to IR.
pub fn lift_function(cfg: &FunctionCfg, smc: bool) -> Result<Function, String> {
    let mut f = Function {
        entry: cfg.entry,
        blocks: BTreeMap::new(),
        next_value: 0,
        types: Vec::new(),
        flag_return: false,
        unimplemented: Vec::new(),
        flag_entry_calls: Default::default(),
        inlined_ranges: Vec::new(),
    };
    let leaders: Vec<u32> = cfg.leaders.iter().copied().filter(|l| cfg.insns.contains_key(l)).collect();
    for &start in &leaders {
        let mut b = Builder::new(std::mem::take(&mut f.types));
        let mut addr = start;
        let mut count = 0;
        let mut end;
        let term = loop {
            let ins = cfg.insns[&addr];
            count += 1;
            end = ins.next_ip32();
            b.ins_addr = addr;
            let mark = b.insts.len();
            let edi_before = if smc && is_string_store(&ins) { Some(b.reg(EDI)) } else { None };
            let fsave = b.fstate();
            let vsave = (b.vregs, b.mmx_top0);
            let t = lift_insn(&mut b, &ins, cfg);
            if b.bad_register.take().is_some() {
                // drop the partial lifting of this instruction and stop here
                b.insts.truncate(mark);
                b.set_fstate(fsave);
                (b.vregs, b.mmx_top0) = vsave;
                break unimplemented(&mut b, ins.ip32());
            }
            if smc {
                // the check may leave the block
                b.fflush();
                b.vflush();
                let next = ins.next_ip32();
                if let Some(start) = edi_before {
                    let after = b.reg(EDI);
                    b.insts.push(Inst::Smc { start, end: Some(after), next });
                } else {
                    let store = b.insts[mark..].iter().find_map(|i| match i {
                        Inst::Store(_, Space::Guest, a, _, _) => Some(*a),
                        _ => None,
                    });
                    if let Some(a) = store {
                        b.insts.push(Inst::Smc { start: a, end: None, next });
                    }
                }
            }
            if let Some(t) = t {
                break t;
            }
            let next = ins.next_ip32();
            if cfg.leaders.contains(&next) || !cfg.insns.contains_key(&next) {
                break if cfg.insns.contains_key(&next) { Term::Jump(next) } else { Term::Exit(next) };
            }
            addr = next;
        };
        b.fflush();
        b.vflush();
        let term = fix_targets(term, cfg);
        let back_edge = Function::successors(&term).iter().any(|&t| t <= start);
        f.types = std::mem::take(&mut b.types);
        f.unimplemented.append(&mut b.unimpl);
        f.blocks.insert(start, Block { addr: start, end, insts: b.insts, term, guest_insns: count, back_edge });
    }
    f.next_value = f.types.len() as u32;
    Ok(f)
}

/// Branches to addresses that are not blocks of this unit leave the unit.
fn fix_targets(term: Term, cfg: &FunctionCfg) -> Term {
    let inside = |a: u32| cfg.insns.contains_key(&a) && cfg.leaders.contains(&a);
    match term {
        Term::Jump(t) if !inside(t) => Term::Exit(t),
        Term::Branch(c, t, e) if !inside(t) || !inside(e) => {
            // keep it simple: both arms must be inside; otherwise route through Exit blocks
            Term::Branch(c, t, e)
        }
        other => other,
    }
}

fn is_string_store(ins: &Instruction) -> bool {
    matches!(ins.mnemonic(), M::Movsb | M::Movsw | M::Movsd | M::Stosb | M::Stosw | M::Stosd)
        && !(ins.op_count() > 0 && ins.op0_kind() == OpKind::Register && ins.op0_register().is_xmm())
}

fn op_width(ins: &Instruction, i: u32) -> u32 {
    match ins.op_kind(i) {
        OpKind::Register => ins.op_register(i).size() as u32 * 8,
        OpKind::Memory => ins.memory_size().size() as u32 * 8,
        OpKind::Immediate8 => 8,
        OpKind::Immediate16 | OpKind::Immediate8to16 => 16,
        _ => 32,
    }
}

/// Operand access with the effective address computed once per instruction.
struct Ops<'a> {
    ins: &'a Instruction,
    ea: Option<V>,
}

impl<'a> Ops<'a> {
    fn new(ins: &'a Instruction) -> Self {
        Ops { ins, ea: None }
    }
    fn addr(&mut self, b: &mut Builder) -> V {
        if let Some(a) = self.ea {
            return a;
        }
        let a = b.ea(self.ins);
        self.ea = Some(a);
        a
    }
    fn read(&mut self, b: &mut Builder, i: u32, w: u32) -> V {
        match self.ins.op_kind(i) {
            OpKind::Register => b.read_gpr(self.ins.op_register(i)),
            OpKind::Memory => {
                let a = self.addr(b);
                b.gload(w, a)
            }
            OpKind::Immediate8 | OpKind::Immediate16 | OpKind::Immediate32 | OpKind::Immediate8to16
            | OpKind::Immediate8to32 => b.c((self.ins.immediate(i) as u32) & mask(w)),
            // far pointers and the like: the instruction becomes UNIMPLEMENTED
            _ => {
                b.bad_register = Some(Register::None);
                b.c(0)
            }
        }
    }
    fn write(&mut self, b: &mut Builder, i: u32, w: u32, v: V) {
        match self.ins.op_kind(i) {
            OpKind::Register => b.write_gpr(self.ins.op_register(i), v),
            OpKind::Memory => {
                let a = self.addr(b);
                b.gstore(w, a, v)
            }
            _ => b.bad_register = Some(Register::None),
        }
    }
}

fn unimplemented(b: &mut Builder, addr: u32) -> Term {
    b.unimpl.push(addr);
    let a = b.c(addr);
    let z = b.c(0);
    b.helper(helper::UNIMPLEMENTED, a, z);
    let e = b.c(abi::EXIT_UNIMPLEMENTED);
    Term::Return(e)
}

/// A call to one of MSVC's 64-bit helpers (cfg::LongOp), lifted inline with
/// the helper's register results: EDX:EAX, EBX:ECX for the remainder of
/// _alldvrm/_aulldvrm, ECX = the second argument's low dword after _allmul,
/// CL masked to 5 bits by the shifts for counts 32..63. Registers the helpers
/// leave undefined keep their values. Division by zero raises #DE like div;
/// a signed quotient of i64::MIN / -1 wraps as in the CRT.
fn lift_long(b: &mut Builder, op: LongOp, ip: u32) {
    use BinOp::*;
    let join = |b: &mut Builder, lo: V, hi: V| {
        let l = b.cvt(CvtOp::ExtendU, lo);
        let h = b.cvt(CvtOp::ExtendU, hi);
        let k = b.c64(32);
        let hs = b.bin64(Shl, h, k);
        b.bin64(Or, hs, l)
    };
    let split = |b: &mut Builder, v: V| {
        let lo = b.cvt(CvtOp::Wrap, v);
        let k = b.c64(32);
        let s = b.bin64(ShrU, v, k);
        (lo, b.cvt(CvtOp::Wrap, s))
    };
    if matches!(op, LongOp::Shl | LongOp::Shr | LongOp::UShr) {
        let (eax, edx, ecx) = (b.reg(EAX), b.reg(EDX), b.reg(ECX));
        let x = join(b, eax, edx);
        let cl = b.bini(And, ecx, 0xFF);
        let c64 = b.c(64);
        let small = b.bin(LtU, cl, c64);
        // counts of 64 and more: zero, or the sign for the arithmetic shift
        let k63 = b.c(63);
        let n = b.select(Ty::I32, small, cl, k63);
        let n64 = b.cvt(CvtOp::ExtendU, n);
        let r = match op {
            LongOp::Shl => b.bin64(Shl, x, n64),
            LongOp::Shr => b.bin64(ShrS, x, n64),
            _ => b.bin64(ShrU, x, n64),
        };
        let r = if op == LongOp::Shr {
            r
        } else {
            let z = b.c64(0);
            b.select(Ty::I64, small, r, z)
        };
        let (lo, hi) = split(b, r);
        b.set_reg(EAX, lo);
        b.set_reg(EDX, hi);
        let c32 = b.c(32);
        let big = b.bin(GeU, cl, c32);
        let masked = b.bin(And, small, big);
        let low5 = b.bini(And, ecx, 0xFFFF_FF1F);
        let ecx2 = b.select(Ty::I32, masked, low5, ecx);
        b.set_reg(ECX, ecx2);
        return;
    }
    let sp = b.reg(ESP);
    let word = |b: &mut Builder, k: u32| {
        let a = if k == 0 { sp } else { b.bini(Add, sp, k) };
        b.gload(32, a)
    };
    let (alo, ahi, dlo, dhi) = (word(b, 0), word(b, 4), word(b, 8), word(b, 12));
    let a = join(b, alo, ahi);
    let d = join(b, dlo, dhi);
    if op == LongOp::Mul {
        let r = b.bin64(Mul, a, d);
        let (lo, hi) = split(b, r);
        b.set_reg(EAX, lo);
        b.set_reg(EDX, hi);
        b.set_reg(ECX, dlo);
    } else {
        let z = b.c64(0);
        let zero = b.bin64(Eq, d, z);
        b.fflush();
        b.vflush();
        b.insts.push(Inst::Guard(zero, helper::DIV_ERROR, ip));
        let signed = matches!(op, LongOp::Div | LongOp::Rem | LongOp::DivRem);
        let m1 = b.c64(u64::MAX);
        let minus1 = if signed { b.bin64(Eq, d, m1) } else { b.c(0) };
        // a divisor that cannot trap in wasm (0 was guarded, -1 is special)
        let one = b.c64(1);
        let unsafe_ = b.bin(Or, zero, minus1);
        let safe = b.select(Ty::I64, unsafe_, one, d);
        let (q, r) = if signed {
            let q = b.bin64(DivS, a, safe);
            let neg = b.bin64(Sub, z, a);
            let q = b.select(Ty::I64, minus1, neg, q);
            let r = b.bin64(RemS, a, safe);
            let r = b.select(Ty::I64, minus1, z, r);
            (q, r)
        } else {
            (b.bin64(DivU, a, safe), b.bin64(RemU, a, safe))
        };
        let result = if matches!(op, LongOp::Rem | LongOp::URem) { r } else { q };
        let (lo, hi) = split(b, result);
        b.set_reg(EAX, lo);
        b.set_reg(EDX, hi);
        if matches!(op, LongOp::DivRem | LongOp::UDivRem) {
            let (rlo, rhi) = split(b, r);
            b.set_reg(ECX, rlo);
            b.set_reg(EBX, rhi);
        }
    }
    // "ret 16": the arguments are popped
    let nsp = b.bini(Add, sp, 16);
    b.set_reg(ESP, nsp);
}


/// Lift one instruction.  Returns a terminator if the instruction ends the block.
fn lift_insn(b: &mut Builder, ins: &Instruction, cfg: &FunctionCfg) -> Option<Term> {
    // MMX / SSE / SSE2
    if simd::is_simd(ins) {
        return match simd::lift(b, ins) {
            Some(()) => None,
            None => Some(unimplemented(b, ins.ip32())),
        };
    }
    let next = ins.next_ip32();
    let mut o = Ops::new(ins);
    let w0 = if ins.op_count() > 0 { op_width(ins, 0) } else { 32 };
    let m = ins.mnemonic();
    use BinOp::*;
    match m {
        M::Nop | M::Fnop | M::Wait | M::Prefetchnta | M::Prefetcht0 | M::Prefetcht1 | M::Prefetcht2
        | M::Lfence | M::Mfence | M::Sfence | M::Pause | M::Emms | M::Fnclex | M::Fclex | M::Ffree | M::Ffreep => {
            if matches!(m, M::Ffreep) {
                b.fpop();
            }
        }
        M::Mov => {
            let v = o.read(b, 1, w0);
            o.write(b, 0, w0, v);
        }
        M::Movzx | M::Movsx => {
            let ws = op_width(ins, 1);
            let v = o.read(b, 1, ws);
            let v = if m == M::Movsx { b.sext(v, ws) } else { v };
            o.write(b, 0, w0, v);
        }
        M::Xlatb => {
            // al = [ebx + zero-extended al]
            let bx = b.reg(EBX);
            let al = b.read_gpr(Register::AL);
            let a = b.bin(Add, bx, al);
            let v = b.load(MemTy::U8, Space::Guest, a, 0);
            b.write_gpr(Register::AL, v);
        }
        M::Lea => {
            // lea never applies the segment base
            let mut acc: Option<V> = None;
            if ins.memory_base() != Register::None {
                acc = Some(b.read_gpr(ins.memory_base()));
            }
            if ins.memory_index() != Register::None {
                let iv = b.read_gpr(ins.memory_index());
                let s = ins.memory_index_scale();
                let sc = if s == 1 { iv } else { b.bini(Shl, iv, s.trailing_zeros()) };
                acc = Some(match acc {
                    Some(a) => b.bin(Add, a, sc),
                    None => sc,
                });
            }
            let d = ins.memory_displacement32();
            let v = match acc {
                Some(a) if d != 0 => b.bini(Add, a, d),
                Some(a) => a,
                None => b.c(d),
            };
            o.write(b, 0, w0, v);
        }
        M::Xchg => {
            let x = o.read(b, 0, w0);
            let y = o.read(b, 1, w0);
            o.write(b, 0, w0, y);
            o.write(b, 1, w0, x);
        }
        M::Bswap => {
            let v = o.read(b, 0, 32);
            let b0 = b.bini(Shl, v, 24);
            let t = b.bini(Shl, v, 8);
            let b1 = b.bini(And, t, 0x00FF_0000);
            let t = b.bini(ShrU, v, 8);
            let b2 = b.bini(And, t, 0x0000_FF00);
            let b3 = b.bini(ShrU, v, 24);
            let x = b.bin(Or, b0, b1);
            let x = b.bin(Or, x, b2);
            let x = b.bin(Or, x, b3);
            o.write(b, 0, 32, x);
        }
        M::Push => {
            let v = if matches!(ins.op0_kind(), OpKind::Immediate8to32 | OpKind::Immediate32 | OpKind::Immediate8) {
                b.c(ins.immediate(0) as u32)
            } else if matches!(ins.op0_kind(), OpKind::Immediate8to16 | OpKind::Immediate16) {
                b.c(ins.immediate(0) as u32 & 0xFFFF)
            } else {
                o.read(b, 0, w0)
            };
            // push sreg pushes 4 bytes; an operand-size prefix makes it 2
            let size16 = ins.stack_pointer_increment() == -2;
            if size16 {
                b.push16(v);
            } else {
                b.push(v);
            }
        }
        M::Pop => {
            let size16 = ins.stack_pointer_increment() == 2;
            let v = if size16 { b.pop16() } else { b.pop() };
            // memory destination addresses are computed after the increment
            o.write(b, 0, if size16 { 16 } else { 32 }, v);
        }
        M::Pushad | M::Pusha => {
            let w16 = m == M::Pusha;
            let sp = b.reg(ESP);
            for r in [EAX, ECX, EDX, EBX, ESP, EBP, ESI, EDI] {
                let v = if r == ESP { sp } else { b.reg(r) };
                if w16 {
                    b.push16(v);
                } else {
                    b.push(v);
                }
            }
        }
        M::Popad | M::Popa => {
            let w16 = m == M::Popa;
            for r in [EDI, ESI, EBP] {
                if w16 {
                    let v = b.pop16();
                    let reg = [Register::DI, Register::SI, Register::BP][(7 - r) as usize];
                    b.write_gpr(reg, v);
                } else {
                    let v = b.pop();
                    b.set_reg(r, v);
                }
            }
            let _ = if w16 { b.pop16() } else { b.pop() };
            for r in [EBX, EDX, ECX, EAX] {
                if w16 {
                    let v = b.pop16();
                    let reg = [Register::AX, Register::CX, Register::DX, Register::BX][r as usize];
                    b.write_gpr(reg, v);
                } else {
                    let v = b.pop();
                    b.set_reg(r, v);
                }
            }
        }
        M::Pushfd | M::Pushf => {
            let mut acc = b.c(0x202);
            for f in ALL_FLAGS {
                let v = b.flag(f);
                let s = b.bini(Shl, v, f.bit());
                acc = b.bin(Or, acc, s);
            }
            let extra = b.cpu_load(MemTy::I32, abi::CPU_EFLAGS_EXTRA);
            let acc = b.bin(Or, acc, extra);
            if m == M::Pushf {
                b.push16(acc);
            } else {
                b.push(acc);
            }
        }
        M::Popfd | M::Popf => {
            let v = if m == M::Popf { b.pop16() } else { b.pop() };
            // the 16-bit form only reaches NT
            let mask = if m == M::Popf { 1 << 14 } else { abi::EFLAGS_EXTRA_MASK };
            let old = b.cpu_load(MemTy::I32, abi::CPU_EFLAGS_EXTRA);
            let keep = b.bini(And, old, !mask);
            let new = b.bini(And, v, mask);
            let extra = b.bin(Or, keep, new);
            b.cpu_store(MemTy::I32, abi::CPU_EFLAGS_EXTRA, extra);
            for f in ALL_FLAGS {
                let s = b.bini(ShrU, v, f.bit());
                let x = b.bini(And, s, 1);
                b.set_flag(f, x);
            }
        }
        M::Lahf => {
            let mut acc = b.c(0x02);
            for f in [Flag::CF, Flag::PF, Flag::AF, Flag::ZF, Flag::SF] {
                let v = b.flag(f);
                let s = b.bini(Shl, v, f.bit());
                acc = b.bin(Or, acc, s);
            }
            b.write_gpr(Register::AH, acc);
        }
        M::Sahf => {
            let ah = b.read_gpr(Register::AH);
            for f in [Flag::CF, Flag::PF, Flag::AF, Flag::ZF, Flag::SF] {
                let s = b.bini(ShrU, ah, f.bit());
                let x = b.bini(And, s, 1);
                b.set_flag(f, x);
            }
        }
        M::Cwde => {
            let ax = b.read_gpr(Register::AX);
            let v = b.un(UnOp::Ext16S, ax);
            b.set_reg(EAX, v);
        }
        M::Cbw => {
            let al = b.read_gpr(Register::AL);
            let v = b.un(UnOp::Ext8S, al);
            b.write_gpr(Register::AX, v);
        }
        M::Cdq => {
            let a = b.reg(EAX);
            let v = b.bini(ShrS, a, 31);
            b.set_reg(EDX, v);
        }
        M::Cwd => {
            let ax = b.read_gpr(Register::AX);
            let s = b.un(UnOp::Ext16S, ax);
            let v = b.bini(ShrS, s, 31);
            b.write_gpr(Register::DX, v);
        }
        M::Add | M::Sub | M::Cmp | M::Adc | M::Sbb => {
            let a = o.read(b, 0, w0);
            let x = o.read(b, 1, w0);
            let carry = if matches!(m, M::Adc | M::Sbb) { Some(b.flag(Flag::CF)) } else { None };
            let res = match m {
                M::Add | M::Adc => {
                    let r = b.bin(Add, a, x);
                    match carry {
                        Some(c) => b.bin(Add, r, c),
                        None => r,
                    }
                }
                _ => {
                    let r = b.bin(Sub, a, x);
                    match carry {
                        Some(c) => b.bin(Sub, r, c),
                        None => r,
                    }
                }
            };
            if matches!(m, M::Add | M::Adc) {
                b.flags_add(a, x, res, w0, carry);
            } else {
                b.flags_sub(a, x, res, w0, carry);
            }
            if m != M::Cmp {
                o.write(b, 0, w0, res);
            }
        }
        M::And | M::Or | M::Xor | M::Test => {
            let a = o.read(b, 0, w0);
            let x = o.read(b, 1, w0);
            let op = match m {
                M::Or => Or,
                M::Xor => Xor,
                _ => And,
            };
            let res = if m == M::Xor && ins.op0_kind() == OpKind::Register && ins.op1_kind() == OpKind::Register
                && ins.op0_register() == ins.op1_register()
            {
                b.c(0)
            } else {
                b.bin(op, a, x)
            };
            b.flags_logic(res, w0);
            if m != M::Test {
                o.write(b, 0, w0, res);
            }
        }
        M::Inc | M::Dec => {
            let a = o.read(b, 0, w0);
            let one = b.c(1);
            let cf = b.flag(Flag::CF);
            let res = if m == M::Inc { b.bin(Add, a, one) } else { b.bin(Sub, a, one) };
            if m == M::Inc {
                b.flags_add(a, one, res, w0, None);
            } else {
                b.flags_sub(a, one, res, w0, None);
                b.last = LastFlags::Unknown;
            }
            b.set_flag(Flag::CF, cf);
            o.write(b, 0, w0, res);
        }
        M::Neg => {
            let a = o.read(b, 0, w0);
            let z = b.c(0);
            let res = b.bin(Sub, z, a);
            b.flags_sub(z, a, res, w0, None);
            b.last = LastFlags::Unknown;
            o.write(b, 0, w0, res);
        }
        M::Not => {
            let a = o.read(b, 0, w0);
            let res = b.bini(Xor, a, u32::MAX);
            o.write(b, 0, w0, res);
        }
        M::Imul if ins.op_count() >= 2 => {
            let (x, y) = if ins.op_count() == 3 { (o.read(b, 1, w0), o.read(b, 2, w0)) } else { (o.read(b, 0, w0), o.read(b, 1, w0)) };
            let sx = b.sext(x, w0);
            let sy = b.sext(y, w0);
            let x64 = b.cvt(CvtOp::ExtendS, sx);
            let y64 = b.cvt(CvtOp::ExtendS, sy);
            let p = b.bin64(Mul, x64, y64);
            let lo = b.cvt(CvtOp::Wrap, p);
            let slo = b.sext(lo, w0);
            let slo64 = b.cvt(CvtOp::ExtendS, slo);
            let ovf = b.bin64(Ne, p, slo64);
            b.set_flag(Flag::CF, ovf);
            b.set_flag(Flag::OF, ovf);
            b.set_szp(lo, w0);
            o.write(b, 0, w0, lo);
        }
        M::Imul | M::Mul => {
            let src = o.read(b, 0, w0);
            let signed = m == M::Imul;
            match w0 {
                8 => {
                    let al = b.read_gpr(Register::AL);
                    let (x, y) = if signed { (b.sext(al, 8), b.sext(src, 8)) } else { (al, src) };
                    let p = b.bin(Mul, x, y);
                    b.write_gpr(Register::AX, p);
                    let lo = b.bini(And, p, 0xFF);
                    let ext = if signed { b.sext(lo, 8) } else { lo };
                    let pm = b.bini(And, p, 0xFFFF);
                    let em = b.bini(And, ext, 0xFFFF);
                    let ovf = b.bin(Ne, pm, em);
                    b.set_flag(Flag::CF, ovf);
                    b.set_flag(Flag::OF, ovf);
                    b.set_szp(lo, 8);
                }
                16 => {
                    let ax = b.read_gpr(Register::AX);
                    let (x, y) = if signed { (b.sext(ax, 16), b.sext(src, 16)) } else { (ax, src) };
                    let p = b.bin(Mul, x, y);
                    b.write_gpr(Register::AX, p);
                    let hi = b.bini(ShrU, p, 16);
                    b.write_gpr(Register::DX, hi);
                    let lo = b.bini(And, p, 0xFFFF);
                    let ext = if signed { b.sext(lo, 16) } else { lo };
                    let ovf = b.bin(Ne, p, ext);
                    b.set_flag(Flag::CF, ovf);
                    b.set_flag(Flag::OF, ovf);
                    b.set_szp(lo, 16);
                }
                _ => {
                    let a = b.reg(EAX);
                    let op = if signed { CvtOp::ExtendS } else { CvtOp::ExtendU };
                    let x = b.cvt(op, a);
                    let y = b.cvt(op, src);
                    let p = b.bin64(Mul, x, y);
                    let lo = b.cvt(CvtOp::Wrap, p);
                    let c32 = b.c64(32);
                    let h = b.bin64(ShrU, p, c32);
                    let hi = b.cvt(CvtOp::Wrap, h);
                    b.set_reg(EAX, lo);
                    b.set_reg(EDX, hi);
                    let ovf = if signed {
                        let s = b.bini(ShrS, lo, 31);
                        b.bin(Ne, hi, s)
                    } else {
                        let z = b.c(0);
                        b.bin(Ne, hi, z)
                    };
                    b.set_flag(Flag::CF, ovf);
                    b.set_flag(Flag::OF, ovf);
                    b.set_szp(lo, 32);
                }
            }
        }
        M::Div | M::Idiv => {
            let d = o.read(b, 0, w0);
            let signed = m == M::Idiv;
            let (n64, d64) = match w0 {
                32 => {
                    let lo = b.reg(EAX);
                    let hi = b.reg(EDX);
                    let l = b.cvt(CvtOp::ExtendU, lo);
                    let h = b.cvt(CvtOp::ExtendU, hi);
                    let c32 = b.c64(32);
                    let hs = b.bin64(Shl, h, c32);
                    let n = b.bin64(Or, hs, l);
                    let dd = b.cvt(if signed { CvtOp::ExtendS } else { CvtOp::ExtendU }, d);
                    (n, dd)
                }
                16 => {
                    let ax = b.read_gpr(Register::AX);
                    let dx = b.read_gpr(Register::DX);
                    let s = b.bini(Shl, dx, 16);
                    let n = b.bin(Or, s, ax);
                    let n = if signed { n } else { n };
                    let n64 = b.cvt(if signed { CvtOp::ExtendS } else { CvtOp::ExtendU }, n);
                    let dd = if signed { b.sext(d, 16) } else { d };
                    let d64 = b.cvt(if signed { CvtOp::ExtendS } else { CvtOp::ExtendU }, dd);
                    (n64, d64)
                }
                _ => {
                    let ax = b.read_gpr(Register::AX);
                    let n = if signed { b.sext(ax, 16) } else { ax };
                    let n64 = b.cvt(if signed { CvtOp::ExtendS } else { CvtOp::ExtendU }, n);
                    let dd = if signed { b.sext(d, 8) } else { d };
                    let d64 = b.cvt(if signed { CvtOp::ExtendS } else { CvtOp::ExtendU }, dd);
                    (n64, d64)
                }
            };
            // #DE when dividing by zero or when the quotient does not fit
            let z64 = b.c64(0);
            let one = b.c64(1);
            let dz = b.bin64(Eq, d64, z64);
            let bad_ovf = if signed && w0 == 32 {
                let min = b.c64(i64::MIN as u64);
                let m1 = b.c64(u64::MAX);
                let a = b.bin64(Eq, n64, min);
                let c = b.bin64(Eq, d64, m1);
                b.bin(And, a, c)
            } else {
                b.c(0)
            };
            let unsafe_ = b.bin(Or, dz, bad_ovf);
            let sd = b.select(Ty::I64, unsafe_, one, d64);
            let q = b.bin64(if signed { DivS } else { DivU }, n64, sd);
            let r = b.bin64(if signed { RemS } else { RemU }, n64, sd);
            let ql = b.cvt(CvtOp::Wrap, q);
            let fits = if signed {
                let s = b.sext(ql, w0);
                let s64 = b.cvt(CvtOp::ExtendS, s);
                b.bin64(Eq, q, s64)
            } else {
                let mk = b.c64(mask(w0) as u64);
                b.bin64(LeU, q, mk)
            };
            let nf = b.bini(Xor, fits, 1);
            let bad = b.bin(Or, unsafe_, nf);
            b.fflush();
            b.vflush();
            b.insts.push(Inst::Guard(bad, helper::DIV_ERROR, ins.ip32()));
            let rl = b.cvt(CvtOp::Wrap, r);
            match w0 {
                32 => {
                    b.set_reg(EAX, ql);
                    b.set_reg(EDX, rl);
                }
                16 => {
                    b.write_gpr(Register::AX, ql);
                    b.write_gpr(Register::DX, rl);
                }
                _ => {
                    b.write_gpr(Register::AL, ql);
                    b.write_gpr(Register::AH, rl);
                }
            }
        }
        M::Shl | M::Sal | M::Shr | M::Sar | M::Rol | M::Ror | M::Rcl | M::Rcr => {
            return lift_shift(b, &mut o, ins, w0);
        }
        M::Shld | M::Shrd => {
            let dst = o.read(b, 0, w0);
            let src = o.read(b, 1, w0);
            let craw = if ins.op2_kind() == OpKind::Register { b.read_gpr(Register::CL) } else { b.c(ins.immediate8() as u32) };
            let c = b.bini(And, craw, 31);
            if w0 != 32 {
                return Some(unimplemented(b, ins.ip32()));
            }
            if ins.op2_kind() != OpKind::Register && ins.immediate8() & 31 == 0 {
                return None; // count 0: no operation, flags unchanged
            }
            let d64 = b.cvt(CvtOp::ExtendU, dst);
            let s64 = b.cvt(CvtOp::ExtendU, src);
            let c32 = b.c64(32);
            let c64 = b.cvt(CvtOp::ExtendU, c);
            let (res, cf) = if m == M::Shld {
                let hi = b.bin64(Shl, d64, c32);
                let comb = b.bin64(Or, hi, s64);
                let sh = b.bin64(Shl, comb, c64);
                let r = b.bin64(ShrU, sh, c32);
                let res = b.cvt(CvtOp::Wrap, r);
                // CF = bit (32 - c) of dst
                let k = b.c(32);
                let amt = b.bin(Sub, k, c);
                let amt64 = b.cvt(CvtOp::ExtendU, amt);
                let x = b.bin64(ShrU, d64, amt64);
                let x = b.cvt(CvtOp::Wrap, x);
                let cf = b.bini(And, x, 1);
                (res, cf)
            } else {
                let hi = b.bin64(Shl, s64, c32);
                let comb = b.bin64(Or, hi, d64);
                let sh = b.bin64(ShrU, comb, c64);
                let res = b.cvt(CvtOp::Wrap, sh);
                let cm1 = b.bini(Sub, c, 1);
                let x = b.bin(ShrU, dst, cm1);
                let cf = b.bini(And, x, 1);
                (res, cf)
            };
            let z = b.c(0);
            let nz = b.bin(Ne, c, z);
            let old_cf = b.flag(Flag::CF);
            let cf = b.select(Ty::I32, nz, cf, old_cf);
            let res = b.select(Ty::I32, nz, res, dst);
            let ox = b.bin(Xor, res, dst);
            let ofv = b.msb(ox, 32);
            let old_of = b.flag(Flag::OF);
            let of = b.select(Ty::I32, nz, ofv, old_of);
            let zf = b.un(UnOp::Eqz, res);
            let sf = b.msb(res, 32);
            let lo = b.bini(And, res, 0xFF);
            let pc = b.un(UnOp::Popcnt, lo);
            let p1 = b.bini(And, pc, 1);
            let pf = b.bini(Xor, p1, 1);
            for (fl, v) in [(Flag::ZF, zf), (Flag::SF, sf), (Flag::PF, pf)] {
                let old = b.flag(fl);
                let s = b.select(Ty::I32, nz, v, old);
                b.set_flag(fl, s);
            }
            b.set_flag(Flag::CF, cf);
            b.set_flag(Flag::OF, of);
            o.write(b, 0, w0, res);
        }
        M::Bt | M::Bts | M::Btr | M::Btc => {
            let bitpos = o.read(b, 1, w0);
            if ins.op0_kind() == OpKind::Memory && ins.op1_kind() == OpKind::Register {
                // bit string: address += (bitpos >> 5) * 4 (signed)
                let base = o.addr(b);
                let sh = b.bini(ShrS, bitpos, 5);
                let off = b.bini(Shl, sh, 2);
                let a = b.bin(Add, base, off);
                o.ea = Some(a);
            }
            let v = o.read(b, 0, w0);
            let bit = b.bini(And, bitpos, w0 - 1);
            let s = b.bin(ShrU, v, bit);
            let cf = b.bini(And, s, 1);
            b.set_flag(Flag::CF, cf);
            if m != M::Bt {
                let one = b.c(1);
                let mk = b.bin(Shl, one, bit);
                let nv = match m {
                    M::Bts => b.bin(Or, v, mk),
                    M::Btr => {
                        let inv = b.bini(Xor, mk, u32::MAX);
                        b.bin(And, v, inv)
                    }
                    _ => b.bin(Xor, v, mk),
                };
                o.write(b, 0, w0, nv);
            }
        }
        M::Bsf | M::Bsr => {
            let v = o.read(b, 1, w0);
            let old = o.read(b, 0, w0);
            let zf = b.un(UnOp::Eqz, v);
            let r = if m == M::Bsf {
                b.un(UnOp::Ctz, v)
            } else {
                let lz = b.un(UnOp::Clz, v);
                let k = b.c(31);
                b.bin(Sub, k, lz)
            };
            let res = b.select(Ty::I32, zf, old, r);
            b.set_flag(Flag::ZF, zf);
            o.write(b, 0, w0, res);
        }
        M::Cmovo | M::Cmovno | M::Cmovb | M::Cmovae | M::Cmove | M::Cmovne | M::Cmovbe | M::Cmova | M::Cmovs
        | M::Cmovns | M::Cmovp | M::Cmovnp | M::Cmovl | M::Cmovge | M::Cmovle | M::Cmovg => {
            let c = b.cond(ins.condition_code());
            let src = o.read(b, 1, w0);
            let dst = o.read(b, 0, w0);
            let v = b.select(Ty::I32, c, src, dst);
            o.write(b, 0, w0, v);
        }
        M::Seto | M::Setno | M::Setb | M::Setae | M::Sete | M::Setne | M::Setbe | M::Seta | M::Sets | M::Setns
        | M::Setp | M::Setnp | M::Setl | M::Setge | M::Setle | M::Setg => {
            let c = b.cond(ins.condition_code());
            o.write(b, 0, 8, c);
        }
        M::Xadd => {
            let a = o.read(b, 0, w0);
            let x = o.read(b, 1, w0);
            let res = b.bin(Add, a, x);
            b.flags_add(a, x, res, w0, None);
            o.write(b, 1, w0, a);
            o.write(b, 0, w0, res);
        }
        M::Cmpxchg => {
            let dst = o.read(b, 0, w0);
            let acc_reg = match w0 {
                8 => Register::AL,
                16 => Register::AX,
                _ => Register::EAX,
            };
            let acc = b.read_gpr(acc_reg);
            let src = o.read(b, 1, w0);
            let res = b.bin(Sub, acc, dst);
            b.flags_sub(acc, dst, res, w0, None);
            let eq = b.bin(Eq, acc, dst);
            let nv = b.select(Ty::I32, eq, src, dst);
            o.write(b, 0, w0, nv);
            let na = b.select(Ty::I32, eq, acc, dst);
            b.write_gpr(acc_reg, na);
        }
        M::Clc | M::Stc | M::Cmc => {
            let v = match m {
                M::Clc => b.c(0),
                M::Stc => b.c(1),
                _ => {
                    let c = b.flag(Flag::CF);
                    b.bini(Xor, c, 1)
                }
            };
            b.set_flag(Flag::CF, v);
        }
        M::Cld | M::Std => {
            let v = b.c(if m == M::Std { 1 } else { 0 });
            b.set_flag(Flag::DF, v);
        }
        M::Leave => {
            let bp = b.reg(EBP);
            b.set_reg(ESP, bp);
            let v = b.pop();
            b.set_reg(EBP, v);
        }
        M::Enter => {
            let size = ins.immediate16() as u32;
            if ins.immediate8_2nd() != 0 {
                return Some(unimplemented(b, ins.ip32()));
            }
            let bp = b.reg(EBP);
            b.push(bp);
            let sp = b.reg(ESP);
            b.set_reg(EBP, sp);
            let nsp = b.bini(Sub, sp, size);
            b.set_reg(ESP, nsp);
        }
        M::Cpuid => {
            let a = b.reg(EAX);
            let c = b.reg(ECX);
            // helper ids CPUID, CPUID+100, +200, +300 return EAX, EBX, ECX, EDX
            let outs: Vec<V> = (0..4).map(|i| b.helper(helper::CPUID + i * 100, a, c)).collect();
            b.set_reg(EAX, outs[0]);
            b.set_reg(EBX, outs[1]);
            b.set_reg(ECX, outs[2]);
            b.set_reg(EDX, outs[3]);
        }
        M::Rdtsc => {
            let z = b.c(0);
            let lo = b.helper(helper::RDTSC, z, z);
            let one = b.c(1);
            let hi = b.helper(helper::RDTSC, one, z);
            b.set_reg(EAX, lo);
            b.set_reg(EDX, hi);
        }
        M::Movsb | M::Movsw | M::Movsd | M::Stosb | M::Stosw | M::Stosd | M::Lodsb | M::Lodsw | M::Lodsd
        | M::Scasb | M::Scasw | M::Scasd | M::Cmpsb | M::Cmpsw | M::Cmpsd => {
            // (SSE movsd/cmpsd have xmm operands and are handled as unimplemented below)
            if matches!(m, M::Movsd | M::Cmpsd) && ins.op_count() > 0 && ins.op0_kind() == OpKind::Register
                && ins.op0_register().is_xmm()
            {
                return Some(unimplemented(b, ins.ip32()));
            }
            let (kind, width) = match m {
                M::Movsb => (StrKind::Movs, 1),
                M::Movsw => (StrKind::Movs, 2),
                M::Movsd => (StrKind::Movs, 4),
                M::Stosb => (StrKind::Stos, 1),
                M::Stosw => (StrKind::Stos, 2),
                M::Stosd => (StrKind::Stos, 4),
                M::Lodsb => (StrKind::Lods, 1),
                M::Lodsw => (StrKind::Lods, 2),
                M::Lodsd => (StrKind::Lods, 4),
                M::Scasb => (StrKind::Scas, 1),
                M::Scasw => (StrKind::Scas, 2),
                M::Scasd => (StrKind::Scas, 4),
                M::Cmpsb => (StrKind::Cmps, 1),
                M::Cmpsw => (StrKind::Cmps, 2),
                _ => (StrKind::Cmps, 4),
            };
            let rep = if ins.has_repne_prefix() {
                Rep::Repne
            } else if ins.has_rep_prefix() || ins.has_repe_prefix() {
                Rep::Repe
            } else {
                Rep::None
            };
            let fs_src = ins.op_count() > 0 && ins.memory_segment() == Register::FS;
            b.insts.push(Inst::StrOp { kind, width, rep, fs_src });
            b.invalidate_regs();
            if matches!(kind, StrKind::Scas | StrKind::Cmps) {
                b.invalidate_flags();
            }
        }
        // ---- control flow ------------------------------------------------
        M::Jmp => {
            match ins.op0_kind() {
                OpKind::NearBranch32 | OpKind::NearBranch16 => return Some(Term::Jump(ins.near_branch32())),
                _ => {
                    if let Some(targets) = cfg.switches.get(&ins.ip32()) {
                        let idx = b.read_gpr(ins.memory_index());
                        return Some(Term::Switch(idx, targets.clone()));
                    }
                    let t = o.read(b, 0, 32);
                    return Some(Term::JumpInd(t));
                }
            }
        }
        M::Jo | M::Jno | M::Jb | M::Jae | M::Je | M::Jne | M::Jbe | M::Ja | M::Js | M::Jns | M::Jp | M::Jnp | M::Jl
        | M::Jge | M::Jle | M::Jg => {
            let c = b.cond(ins.condition_code());
            return Some(Term::Branch(c, ins.near_branch32(), next));
        }
        M::Jecxz => {
            let c = b.reg(ECX);
            let z = b.un(UnOp::Eqz, c);
            return Some(Term::Branch(z, ins.near_branch32(), next));
        }
        M::Loop | M::Loope | M::Loopne => {
            let c = b.reg(ECX);
            let n = b.bini(Sub, c, 1);
            b.set_reg(ECX, n);
            let z = b.c(0);
            let nz = b.bin(Ne, n, z);
            let cond = match m {
                M::Loope => {
                    let zf = b.flag(Flag::ZF);
                    b.bin(And, nz, zf)
                }
                M::Loopne => {
                    let zf = b.flag(Flag::ZF);
                    let nzf = b.bini(Xor, zf, 1);
                    b.bin(And, nz, nzf)
                }
                _ => nz,
            };
            return Some(Term::Branch(cond, ins.near_branch32(), next));
        }
        M::Call => {
            match cfg.intrinsics.get(&ins.ip32()) {
                Some(&Intrinsic::Ftol2Sse(flag)) => {
                    let v = b.st(0);
                    b.fpop();
                    let i64v = b.fround_to_i64(v, true);
                    let lo = b.cvt(CvtOp::Wrap, i64v);
                    let k32 = b.c64(32);
                    let s = b.bin64(BinOp::ShrU, i64v, k32);
                    let hi = b.cvt(CvtOp::Wrap, s);
                    let i32v = simd::f2i32(b, v, true);
                    let fa = b.c(flag);
                    let g = b.load(MemTy::I32, Space::Guest, fa, 0);
                    let zero = b.c(0);
                    let sse = b.bin(Ne, g, zero);
                    let eax = b.select(Ty::I32, sse, i32v, lo);
                    let old_edx = b.reg(EDX);
                    let edx = b.select(Ty::I32, sse, old_edx, hi);
                    b.set_reg(EAX, eax);
                    b.set_reg(EDX, edx);
                    return None;
                }
                Some(&Intrinsic::Ftol) => {
                    let v = b.st(0);
                    b.fpop();
                    let i64v = b.fround_to_i64(v, true);
                    let lo = b.cvt(CvtOp::Wrap, i64v);
                    let k32 = b.c64(32);
                    let s = b.bin64(BinOp::ShrU, i64v, k32);
                    let hi = b.cvt(CvtOp::Wrap, s);
                    b.set_reg(EAX, lo);
                    b.set_reg(EDX, hi);
                    return None;
                }
                Some(&Intrinsic::Long(op)) => {
                    lift_long(b, op, ins.ip32());
                    return None;
                }
                None => {}
            }
            let target = match ins.op0_kind() {
                OpKind::NearBranch32 => CallTarget::Direct(ins.near_branch32()),
                _ => CallTarget::Indirect(o.read(b, 0, 32)),
            };
            let r = b.c(next);
            b.push(r);
            return Some(Term::Call { target, ret: next });
        }
        M::Ret => {
            let t = b.pop();
            if ins.op_count() > 0 {
                let sp = b.reg(ESP);
                let n = b.bini(Add, sp, ins.immediate16() as u32);
                b.set_reg(ESP, n);
            }
            return Some(Term::Return(t));
        }
        M::Int3 | M::Int | M::Into | M::Int1 | M::Hlt | M::Ud2 | M::Ud0 | M::Ud1 => {
            let a = b.c(ins.ip32());
            let n = b.c(if m == M::Int { ins.immediate8() as u32 } else { 3 });
            let r = b.helper(helper::INT, a, n);
            return Some(Term::Return(r));
        }
        _ if ins.flow_control() != FlowControl::Next => return Some(unimplemented(b, ins.ip32())),
        _ => {
            if is_x87(m) {
                return lift_x87(b, &mut o, ins);
            }
            return Some(unimplemented(b, ins.ip32()));
        }
    }
    None
}

fn lift_shift(b: &mut Builder, o: &mut Ops, ins: &Instruction, w: u32) -> Option<Term> {
    use BinOp::*;
    let m = ins.mnemonic();
    let a = o.read(b, 0, w);
    let raw = match ins.op1_kind() {
        OpKind::Register => b.read_gpr(Register::CL),
        _ => b.c(ins.immediate(1) as u32),
    };
    let c = b.bini(And, raw, 31);
    let static_count = (ins.op1_kind() != OpKind::Register).then(|| (ins.immediate(1) as u32) & 31);
    if static_count == Some(0) {
        return None;
    }
    let (res, cf, of): (V, V, V) = match m {
        M::Shl | M::Sal => {
            let res = b.bin(Shl, a, c);
            let a64 = b.cvt(CvtOp::ExtendU, a);
            let c64 = b.cvt(CvtOp::ExtendU, c);
            let s = b.bin64(Shl, a64, c64);
            let wv = b.c64(w as u64);
            let s = b.bin64(ShrU, s, wv);
            let s = b.cvt(CvtOp::Wrap, s);
            let cf = b.bini(And, s, 1);
            let msb = b.msb(res, w);
            let of = b.bin(Xor, msb, cf);
            (res, cf, of)
        }
        M::Shr => {
            let res = b.bin(ShrU, a, c);
            let cm1 = b.bini(Sub, c, 1);
            let s = b.bin(ShrU, a, cm1);
            let cf = b.bini(And, s, 1);
            let of = b.msb(a, w);
            (res, cf, of)
        }
        M::Sar => {
            let sa = b.sext(a, w);
            let res = b.bin(ShrS, sa, c);
            let cm1 = b.bini(Sub, c, 1);
            let s = b.bin(ShrS, sa, cm1);
            let cf = b.bini(And, s, 1);
            let of = b.c(0);
            (res, cf, of)
        }
        M::Rol | M::Ror => {
            let res = if w == 32 {
                b.bin(if m == M::Rol { Rotl } else { Rotr }, a, c)
            } else {
                let k = b.bini(RemU, c, w);
                let wv = b.c(w);
                let inv = b.bin(Sub, wv, k);
                let (l, r) = if m == M::Rol { (b.bin(Shl, a, k), b.bin(ShrU, a, inv)) } else { (b.bin(ShrU, a, k), b.bin(Shl, a, inv)) };
                let x = b.bin(Or, l, r);
                b.bini(And, x, mask(w))
            };
            let msb = b.msb(res, w);
            if m == M::Rol {
                let cf = b.bini(And, res, 1);
                let of = b.bin(Xor, msb, cf);
                (res, cf, of)
            } else {
                let s = b.bini(ShrU, res, w - 2);
                let n2 = b.bini(And, s, 1);
                let of = b.bin(Xor, msb, n2);
                (res, msb, of)
            }
        }
        _ => {
            // rcl / rcr through CF over w+1 bits, using i64
            let cfo = b.flag(Flag::CF);
            let a64 = b.cvt(CvtOp::ExtendU, a);
            let cf64 = b.cvt(CvtOp::ExtendU, cfo);
            let wv = b.c64(w as u64);
            let cfs = b.bin64(Shl, cf64, wv);
            let comb = b.bin64(BinOp::Or, cfs, a64); // w+1 bits
            let k = b.bini(RemU, c, w + 1);
            let k64 = b.cvt(CvtOp::ExtendU, k);
            let wp1 = b.c64(w as u64 + 1);
            let inv = b.bin64(Sub, wp1, k64);
            let (l, r) = if m == M::Rcl {
                (b.bin64(Shl, comb, k64), b.bin64(ShrU, comb, inv))
            } else {
                (b.bin64(ShrU, comb, k64), b.bin64(Shl, comb, inv))
            };
            let rot = b.bin64(BinOp::Or, l, r);
            let lo = b.cvt(CvtOp::Wrap, rot);
            let res = b.bini(And, lo, mask(w));
            let top = b.bin64(ShrU, rot, wv);
            let top = b.cvt(CvtOp::Wrap, top);
            let cf = b.bini(And, top, 1);
            let msb = b.msb(res, w);
            let of = if m == M::Rcl {
                b.bin(Xor, msb, cf)
            } else {
                let s = b.bini(ShrU, res, w - 2);
                let n2 = b.bini(And, s, 1);
                b.bin(Xor, msb, n2)
            };
            (res, cf, of)
        }
    };
    let is_rot = matches!(m, M::Rol | M::Ror | M::Rcl | M::Rcr);
    match static_count {
        Some(_) => {
            b.set_flag(Flag::CF, cf);
            b.set_flag(Flag::OF, of);
            if !is_rot {
                b.set_szp(res, w);
                let z = b.c(0);
                b.set_flag(Flag::AF, z);
            }
            o.write(b, 0, w, res);
        }
        None => {
            // count may be zero at run time: then nothing (not even flags) changes
            let z = b.c(0);
            let nz = b.bin(Ne, c, z);
            for (f, v) in [(Flag::CF, cf), (Flag::OF, of)] {
                let old = b.flag(f);
                let s = b.select(Ty::I32, nz, v, old);
                b.set_flag(f, s);
            }
            if !is_rot {
                let mres = b.bini(And, res, mask(w));
                let zf = b.un(UnOp::Eqz, mres);
                let sf = b.msb(mres, w);
                let lo = b.bini(And, res, 0xFF);
                let pc = b.un(UnOp::Popcnt, lo);
                let p1 = b.bini(And, pc, 1);
                let pf = b.bini(Xor, p1, 1);
                for (f, v) in [(Flag::ZF, zf), (Flag::SF, sf), (Flag::PF, pf)] {
                    let old = b.flag(f);
                    let s = b.select(Ty::I32, nz, v, old);
                    b.set_flag(f, s);
                }
            }
            o.write(b, 0, w, res);
        }
    }
    None
}

fn is_x87(m: M) -> bool {
    let s = format!("{m:?}");
    s.starts_with('F')
}

fn fmem_load(b: &mut Builder, o: &mut Ops, ins: &Instruction) -> Option<V> {
    let a = o.addr(b);
    Some(match ins.memory_size() {
        MemorySize::Float32 => b.load(MemTy::F32, Space::Guest, a, 0),
        MemorySize::Float64 => b.load(MemTy::F64, Space::Guest, a, 0),
        MemorySize::Int16 => {
            let v = b.load(MemTy::S16, Space::Guest, a, 0);
            b.cvt(CvtOp::F64FromI32S, v)
        }
        MemorySize::Int32 => {
            let v = b.load(MemTy::I32, Space::Guest, a, 0);
            b.cvt(CvtOp::F64FromI32S, v)
        }
        MemorySize::Int64 => {
            let v = b.load(MemTy::I64, Space::Guest, a, 0);
            b.cvt(CvtOp::F64FromI64S, v)
        }
        MemorySize::Float80 => {
            // decode 80-bit extended into f64 bits
            let lo = b.load(MemTy::I64, Space::Guest, a, 0);
            let se = b.load(MemTy::U16, Space::Guest, a, 8);
            return Some(f80_to_f64(b, lo, se));
        }
        _ => return None,
    })
}

fn f80_to_f64(b: &mut Builder, mant: V, se: V) -> V {
    use BinOp::*;
    // f64 = sign | (exp - 16383 + 1023) << 52 | (mant << 1) >> 12   (normal numbers; others -> 0/inf)
    let sign = b.bini(ShrU, se, 15);
    let exp = b.bini(And, se, 0x7FFF);
    let e2 = b.bini(Sub, exp, 16383 - 1023);
    let s64 = b.cvt(CvtOp::ExtendU, sign);
    let c63 = b.c64(63);
    let sbit = b.bin64(Shl, s64, c63);
    let one = b.c64(1);
    let m1 = b.bin64(Shl, mant, one);
    let c12 = b.c64(12);
    let frac = b.bin64(ShrU, m1, c12);
    let e64 = b.cvt(CvtOp::ExtendU, e2);
    let c52 = b.c64(52);
    let ebits = b.bin64(Shl, e64, c52);
    let x = b.bin64(Or, sbit, ebits);
    let x = b.bin64(Or, x, frac);
    // zero exponent -> signed zero; out of range -> infinity
    let z = b.c(0);
    let is_zero = b.bin(Eq, exp, z);
    let too_small = b.bini(LeS, e2, 0);
    let too_big = b.bini(GeS, e2, 0x7FF);
    let inf = b.c64(0x7FF0_0000_0000_0000);
    let infs = b.bin64(Or, sbit, inf);
    let x = b.select(Ty::I64, too_big, infs, x);
    let zs = b.bin(Or, is_zero, too_small);
    let x = b.select(Ty::I64, zs, sbit, x);
    b.cvt(CvtOp::BitsF64, x)
}

fn f64_to_f80(b: &mut Builder, v: V) -> (V, V) {
    use BinOp::*;
    let bits = b.cvt(CvtOp::F64Bits, v);
    let c63 = b.c64(63);
    let s = b.bin64(ShrU, bits, c63);
    let s = b.cvt(CvtOp::Wrap, s);
    let c52 = b.c64(52);
    let e = b.bin64(ShrU, bits, c52);
    let e = b.cvt(CvtOp::Wrap, e);
    let e = b.bini(And, e, 0x7FF);
    let fmask = b.c64((1u64 << 52) - 1);
    let frac = b.bin64(And, bits, fmask);
    let c11 = b.c64(11);
    let m = b.bin64(Shl, frac, c11);
    let ib = b.c64(1u64 << 63);
    let m = b.bin64(Or, m, ib);
    let e80 = b.bini(Add, e, 16383 - 1023);
    let z = b.c(0);
    let ez = b.bin(Eq, e, z);
    let zero64 = b.c64(0);
    let m = b.select(Ty::I64, ez, zero64, m);
    let e80 = b.select(Ty::I32, ez, z, e80);
    let inf = b.bini(Eq, e, 0x7FF);
    let e7 = b.c(0x7FFF);
    let e80 = b.select(Ty::I32, inf, e7, e80);
    let sh = b.bini(Shl, s, 15);
    let se = b.bin(Or, sh, e80);
    (m, se)
}

fn lift_x87(b: &mut Builder, o: &mut Ops, ins: &Instruction) -> Option<Term> {
    use FBinOp as F;
    let m = ins.mnemonic();
    let mem = ins.op_count() > 0 && ins.op0_kind() == OpKind::Memory;
    let sti = |ins: &Instruction, i: u32| -> u32 { (ins.op_register(i) as u32) - (Register::ST0 as u32) };
    match m {
        M::Fld | M::Fild => {
            let v = if mem {
                fmem_load(b, o, ins)?
            } else {
                b.st(sti(ins, 0))
            };
            b.fpush(v);
        }
        M::Fld1 | M::Fldz | M::Fldpi | M::Fldl2e | M::Fldln2 | M::Fldlg2 | M::Fldl2t => {
            let c = match m {
                M::Fld1 => 1.0,
                M::Fldz => 0.0,
                M::Fldpi => std::f64::consts::PI,
                M::Fldl2e => std::f64::consts::LOG2_E,
                M::Fldln2 => std::f64::consts::LN_2,
                M::Fldlg2 => std::f64::consts::LOG10_2,
                _ => std::f64::consts::LOG2_10,
            };
            let v = b.cf(c);
            b.fpush(v);
        }
        M::Fst | M::Fstp => {
            let v = b.st(0);
            if mem {
                let a = o.addr(b);
                match ins.memory_size() {
                    MemorySize::Float32 => b.store(MemTy::F32, Space::Guest, a, 0, v),
                    MemorySize::Float64 => b.store(MemTy::F64, Space::Guest, a, 0, v),
                    MemorySize::Float80 => {
                        let (mant, se) = f64_to_f80(b, v);
                        b.store(MemTy::I64, Space::Guest, a, 0, mant);
                        b.store(MemTy::U16, Space::Guest, a, 8, se);
                    }
                    _ => return Some(unimplemented(b, ins.ip32())),
                }
            } else {
                b.set_st(sti(ins, 0), v);
            }
            if m == M::Fstp {
                b.fpop();
            }
        }
        M::Fist | M::Fistp | M::Fisttp => {
            let v = b.st(0);
            let i64v = b.fround_to_i64(v, m == M::Fisttp);
            let a = o.addr(b);
            match ins.memory_size() {
                MemorySize::Int64 => b.store(MemTy::I64, Space::Guest, a, 0, i64v),
                sz => {
                    // out of range -> "integer indefinite" (0x8000.. / 0x80000000)
                    let w = if sz == MemorySize::Int16 { 16 } else { 32 };
                    let lo = b.cvt(CvtOp::Wrap, i64v);
                    let s = b.sext(lo, w);
                    let s64 = b.cvt(CvtOp::ExtendS, s);
                    let ok = b.bin64(BinOp::Eq, s64, i64v);
                    let indef = b.c(if w == 16 { 0x8000 } else { 0x8000_0000 });
                    let r = b.select(Ty::I32, ok, lo, indef);
                    b.store(if w == 16 { MemTy::U16 } else { MemTy::I32 }, Space::Guest, a, 0, r);
                }
            }
            if m != M::Fist {
                b.fpop();
            }
        }
        M::Fadd | M::Faddp | M::Fiadd | M::Fsub | M::Fsubp | M::Fisub | M::Fsubr | M::Fsubrp | M::Fisubr | M::Fmul
        | M::Fmulp | M::Fimul | M::Fdiv | M::Fdivp | M::Fidiv | M::Fdivr | M::Fdivrp | M::Fidivr => {
            let (op, rev) = match m {
                M::Fadd | M::Faddp | M::Fiadd => (F::Add, false),
                M::Fsub | M::Fsubp | M::Fisub => (F::Sub, false),
                M::Fsubr | M::Fsubrp | M::Fisubr => (F::Sub, true),
                M::Fmul | M::Fmulp | M::Fimul => (F::Mul, false),
                M::Fdiv | M::Fdivp | M::Fidiv => (F::Div, false),
                _ => (F::Div, true),
            };
            let pop = matches!(m, M::Faddp | M::Fsubp | M::Fsubrp | M::Fmulp | M::Fdivp | M::Fdivrp);
            if mem {
                // st0 = st0 op mem
                let x = fmem_load(b, o, ins)?;
                let s0 = b.st(0);
                let r = if rev { b.fbin(op, x, s0) } else { b.fbin(op, s0, x) };
                b.set_st(0, r);
            } else {
                let (d, s) = if ins.op_count() == 2 { (sti(ins, 0), sti(ins, 1)) } else if ins.op_count() == 1 { (0, sti(ins, 0)) } else { (1, 0) };
                // dst = dst op src  (reversed: src op dst)
                let dv = b.st(d);
                let sv = b.st(s);
                let r = if rev { b.fbin(op, sv, dv) } else { b.fbin(op, dv, sv) };
                b.set_st(d, r);
                if pop {
                    b.fpop();
                }
            }
        }
        M::Fchs | M::Fabs | M::Fsqrt | M::Frndint => {
            let v = b.st(0);
            let r = match m {
                M::Fchs => b.fun(FUnOp::Neg, v),
                M::Fabs => b.fun(FUnOp::Abs, v),
                M::Fsqrt => b.fun(FUnOp::Sqrt, v),
                _ => b.fround(v),
            };
            b.set_st(0, r);
        }
        M::Fxch => {
            let i = if ins.op_count() > 0 { sti(ins, if ins.op_count() == 2 { 1 } else { 0 }) } else { 1 };
            let a = b.st(0);
            let c = b.st(i);
            b.set_st(0, c);
            b.set_st(i, a);
        }
        M::Fcom | M::Fcomp | M::Fcompp | M::Fucom | M::Fucomp | M::Fucompp | M::Ficom | M::Ficomp | M::Ftst => {
            let a = b.st(0);
            let x = if m == M::Ftst {
                b.cf(0.0)
            } else if mem {
                fmem_load(b, o, ins)?
            } else if ins.op_count() > 0 {
                b.st(sti(ins, if ins.op_count() == 2 { 1 } else { 0 }))
            } else {
                b.st(1)
            };
            b.fcom_flags(a, x);
            match m {
                M::Fcomp | M::Fucomp | M::Ficomp => b.fpop(),
                M::Fcompp | M::Fucompp => {
                    b.fpop();
                    b.fpop();
                }
                _ => {}
            }
        }
        M::Fcomi | M::Fcomip | M::Fucomi | M::Fucomip => {
            let a = b.st(0);
            let x = b.st(sti(ins, 1));
            b.fcomi_flags(a, x);
            if matches!(m, M::Fcomip | M::Fucomip) {
                b.fpop();
            }
        }
        M::Fcmovb | M::Fcmove | M::Fcmovbe | M::Fcmovu | M::Fcmovnb | M::Fcmovne | M::Fcmovnbe | M::Fcmovnu => {
            use ConditionCode as C;
            let cc = match m {
                M::Fcmovb => C::b,
                M::Fcmove => C::e,
                M::Fcmovbe => C::be,
                M::Fcmovu => C::p,
                M::Fcmovnb => C::ae,
                M::Fcmovne => C::ne,
                M::Fcmovnbe => C::a,
                _ => C::np,
            };
            let c = b.cond(cc);
            let s = b.st(sti(ins, 1));
            let d = b.st(0);
            let r = b.select(Ty::F64, c, s, d);
            b.set_st(0, r);
        }
        M::Fxam => {
            // C1 = sign; class in C3,C2,C0: zero=100, normal=010, nan=001, inf=011
            let v = b.st(0);
            let bits = b.cvt(CvtOp::F64Bits, v);
            let c63 = b.c64(63);
            let s = b.bin64(BinOp::ShrU, bits, c63);
            let s = b.cvt(CvtOp::Wrap, s);
            let z = b.cf(0.0);
            let is_zero = b.fcmp(FCmpOp::Eq, v, z);
            let ord = b.fcmp(FCmpOp::Ord, v, v);
            let is_nan = b.bini(BinOp::Xor, ord, 1);
            let a = b.fun(FUnOp::Abs, v);
            let inf = b.cf(f64::INFINITY);
            let is_inf = b.fcmp(FCmpOp::Eq, a, inf);
            // C0 = nan|inf, C2 = normal|inf (not zero, not nan), C3 = zero
            let c0 = b.bin(BinOp::Or, is_nan, is_inf);
            let zn = b.bin(BinOp::Or, is_zero, is_nan);
            let c2 = b.bini(BinOp::Xor, zn, 1);
            let sw = b.cpu_load(MemTy::I32, abi::FPU_SW);
            let keep = b.bini(BinOp::And, sw, !0x4700u32);
            let b0 = b.bini(BinOp::Shl, c0, 8);
            let b1 = b.bini(BinOp::Shl, s, 9);
            let b2 = b.bini(BinOp::Shl, c2, 10);
            let b3 = b.bini(BinOp::Shl, is_zero, 14);
            let x = b.bin(BinOp::Or, keep, b0);
            let x = b.bin(BinOp::Or, x, b1);
            let x = b.bin(BinOp::Or, x, b2);
            let x = b.bin(BinOp::Or, x, b3);
            b.cpu_store(MemTy::I32, abi::FPU_SW, x);
        }
        M::Fnstsw | M::Fstsw => {
            let sw = b.cpu_load(MemTy::I32, abi::FPU_SW);
            let keep = b.bini(BinOp::And, sw, !0x3800u32);
            let t = b.top();
            let ts = b.bini(BinOp::Shl, t, 11);
            let v = b.bin(BinOp::Or, keep, ts);
            if ins.op0_kind() == OpKind::Register {
                b.write_gpr(Register::AX, v);
            } else {
                let a = o.addr(b);
                b.store(MemTy::U16, Space::Guest, a, 0, v);
            }
        }
        M::Fnstcw | M::Fstcw => {
            let cw = b.cpu_load(MemTy::I32, abi::FPU_CW);
            let a = o.addr(b);
            b.store(MemTy::U16, Space::Guest, a, 0, cw);
        }
        M::Fldcw => {
            let a = o.addr(b);
            let v = b.load(MemTy::U16, Space::Guest, a, 0);
            b.cpu_store(MemTy::I32, abi::FPU_CW, v);
        }
        M::Fninit | M::Finit => {
            let cw = b.c(0x37F);
            b.cpu_store(MemTy::I32, abi::FPU_CW, cw);
            let z = b.c(0);
            b.cpu_store(MemTy::I32, abi::FPU_SW, z);
            b.set_top(z);
        }
        M::Fincstp | M::Fdecstp => {
            if m == M::Fincstp {
                b.fpop();
            } else {
                b.ftop0();
                b.mmx_top0 = false;
                b.fdelta = (b.fdelta + 7) & 7;
                b.ftop_dirty = true;
            }
        }
        M::Fsin | M::Fcos | M::Fpatan | M::Fyl2x | M::F2xm1 | M::Fptan | M::Fprem | M::Fprem1 | M::Fscale | M::Fxtract
        | M::Fyl2xp1 | M::Fsincos | M::Fnsave | M::Frstor | M::Fnstenv | M::Fldenv | M::Fbld | M::Fbstp => {
            let id = match m {
                M::Fsin => helper::FSIN,
                M::Fcos => helper::FCOS,
                M::Fpatan => helper::FPATAN,
                M::Fyl2x => helper::FYL2X,
                M::F2xm1 => helper::F2XM1,
                M::Fptan => helper::FPTAN,
                M::Fprem => helper::FPREM,
                M::Fprem1 => helper::FPREM1,
                M::Fscale => helper::FSCALE,
                M::Fxtract => helper::FXTRACT,
                M::Fyl2xp1 => helper::FYL2XP1,
                M::Fsincos => helper::FSINCOS,
                M::Fnsave => helper::FNSAVE,
                M::Frstor => helper::FRSTOR,
                M::Fnstenv => helper::FNSTENV,
                M::Fldenv => helper::FLDENV,
                M::Fbld => helper::FBLD,
                _ => helper::FBSTP,
            };
            let a = if mem { o.addr(b) } else { b.c(0) };
            let z = b.c(0);
            b.helper(id, a, z);
        }
        _ => return Some(unimplemented(b, ins.ip32())),
    }
    None
}
