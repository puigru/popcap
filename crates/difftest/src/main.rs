//! Differential tester: random x86 snippets run in Unicorn and as x86jit-generated
//! wasm (wasmtime); registers, defined flags and memory must match exactly.

use std::collections::HashMap;

use iced_x86::code_asm::*;
use iced_x86::{Decoder, DecoderOptions, RflagsBits};
use unicorn_engine::unicorn_const::{Arch, Mode, Prot};
use unicorn_engine::{RegisterX86, Unicorn};
use wasmtime::{Config, Engine, Func, Global, GlobalType, Linker, Memory, MemoryType, Module, Mutability, Ref, RefType, Store, Table, TableType, Val, ValType};
use x86jit::{abi, CodeSource, Options};

const CODE: u32 = 0x10000;
const DATA: u32 = 0x20000;
const DATA_SIZE: u32 = 0x400;
const STACK: u32 = 0x30000;
const STACK_SIZE: u32 = 0x1000;
const SENTINEL: u32 = 0xDEAD_0000;
const GUEST_BASE: u32 = 0x10_0000;
const CPU_AT: u32 = 0x1000;
const FLAG_MASK: u32 = 0x8D5; // CF PF AF ZF SF OF

// ---------------------------------------------------------------- random ---
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn u32(&mut self) -> u32 {
        self.next() as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        (self.next() % n as u64) as u32
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u32) as usize]
    }
    /// interesting 32-bit values
    fn val(&mut self) -> u32 {
        match self.below(6) {
            0 => self.pick(&[0, 1, 2, 0x7F, 0x80, 0xFF, 0x7FFF, 0x8000, 0xFFFF, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF_FFFF, 31, 32, 33]),
            1 => self.below(64),
            2 => (self.u32() as i32 >> self.below(31)) as u32,
            _ => self.u32(),
        }
    }
}

const R32: [AsmRegister32; 6] = [eax, ecx, edx, ebx, esi, edi];
const R16: [AsmRegister16; 6] = [ax, cx, dx, bx, si, di];
const R8: [AsmRegister8; 8] = [al, cl, dl, bl, ah, ch, dh, bh];

fn m32(r: &mut Rng) -> AsmMemoryOperand {
    dword_ptr(ebp + r.below(0x100) as i32)
}
fn m16(r: &mut Rng) -> AsmMemoryOperand {
    word_ptr(ebp + r.below(0x100) as i32)
}
fn m8(r: &mut Rng) -> AsmMemoryOperand {
    byte_ptr(ebp + r.below(0x100) as i32)
}

type Gen = fn(&mut CodeAssembler, &mut Rng) -> Result<(), IcedError>;

macro_rules! alu {
    ($name:ident, $op:ident) => {
        fn $name(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
            match r.below(12) {
                0 => a.$op(r.pick(&R32), r.pick(&R32)),
                1 => a.$op(r.pick(&R32), r.val() as i32),
                2 => a.$op(r.pick(&R16), r.pick(&R16)),
                3 => a.$op(r.pick(&R8), r.pick(&R8)),
                4 => a.$op(m32(r), r.pick(&R32)),
                5 => a.$op(r.pick(&R32), m32(r)),
                6 => a.$op(m8(r), r.val() as i32 & 0x7F),
                7 => a.$op(r.pick(&R8), r.val() as i32 & 0x7F),
                // immediates with the top bit set (imm8 >= 0x80, imm16 >= 0x8000, sign-extended imm8)
                8 => a.$op(r.pick(&R8), (r.val() as i32 & 0x7F) - 0x80),
                9 => a.$op(r.pick(&R16), (r.val() as i32 & 0x7FFF) - 0x8000),
                10 => a.$op(r.pick(&R32), (r.val() as i32 & 0x7F) - 0x80),
                _ => a.$op(r.pick(&R16), (r.val() as i32) & 0x7FFF),
            }
        }
    };
}
alu!(g_add, add);
alu!(g_or, or);
alu!(g_adc, adc);
alu!(g_sbb, sbb);
alu!(g_and, and);
alu!(g_sub, sub);
alu!(g_xor, xor);
alu!(g_cmp, cmp);

fn g_test(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    match r.below(4) {
        0 => a.test(r.pick(&R32), r.pick(&R32)),
        1 => a.test(r.pick(&R32), r.val() as i32),
        2 => a.test(r.pick(&R8), r.pick(&R8)),
        _ => a.test(m32(r), r.pick(&R32)),
    }
}
macro_rules! unary {
    ($name:ident, $op:ident) => {
        fn $name(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
            match r.below(4) {
                0 => a.$op(r.pick(&R32)),
                1 => a.$op(r.pick(&R16)),
                2 => a.$op(r.pick(&R8)),
                _ => a.$op(m32(r)),
            }
        }
    };
}
unary!(g_inc, inc);
unary!(g_dec, dec);
unary!(g_neg, neg);
unary!(g_not, not);

macro_rules! shift {
    ($name:ident, $op:ident) => {
        fn $name(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
            let n = r.pick(&[0, 1, 1, 2, 3, 7, 8, 15, 16, 17, 31, 32, 33]);
            match r.below(6) {
                0 => a.$op(r.pick(&R32), n),
                1 => a.$op(r.pick(&R32), cl),
                2 => a.$op(r.pick(&R8), n),
                3 => a.$op(r.pick(&R16), cl),
                4 => a.$op(m32(r), n),
                _ => a.$op(r.pick(&R8), cl),
            }
        }
    };
}
shift!(g_shl, shl);
shift!(g_shr, shr);
shift!(g_sar, sar);
shift!(g_rol, rol);
shift!(g_ror, ror);
shift!(g_rcl, rcl);
shift!(g_rcr, rcr);

fn g_shld(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let n = r.pick(&[0, 1, 4, 16, 31]) as u32;
    match r.below(4) {
        0 => a.shld(r.pick(&R32), r.pick(&R32), n),
        1 => a.shrd(r.pick(&R32), r.pick(&R32), n),
        2 => a.shld(r.pick(&R32), r.pick(&R32), cl),
        _ => a.shrd(r.pick(&R32), r.pick(&R32), cl),
    }
}
fn g_mul(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    match r.below(8) {
        0 => a.imul_2(r.pick(&R32), r.pick(&R32)),
        1 => a.imul_3(r.pick(&R32), r.pick(&R32), r.val() as i32),
        2 => a.imul(r.pick(&R32)),
        3 => a.mul(r.pick(&R32)),
        4 => a.mul(r.pick(&R8)),
        5 => a.imul(r.pick(&R16)),
        6 => a.imul_2(r.pick(&R16), r.pick(&R16)),
        _ => a.imul_2(r.pick(&R32), m32(r)),
    }
}
fn g_div(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    // keep the quotient in range: small high part, non-zero divisor
    let d = r.val() | 1;
    a.mov(ecx, d as i32)?;
    match r.below(4) {
        0 => {
            a.xor(edx, edx)?;
            a.div(ecx)
        }
        1 => {
            a.cdq()?;
            a.idiv(ecx)
        }
        2 => {
            a.and(eax, 0xFFFF)?;
            a.mov(cl, (d | 0x80) as i32 & 0xFF)?;
            a.div(cl)
        }
        _ => {
            a.mov(edx, 0)?;
            a.mov(dword_ptr(ebp + 0x40), ecx)?;
            a.div(dword_ptr(ebp + 0x40))
        }
    }
}
fn g_move(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    match r.below(15) {
        0 => a.movzx(r.pick(&R32), r.pick(&R8)),
        1 => a.movsx(r.pick(&R32), r.pick(&R8)),
        2 => a.movzx(r.pick(&R32), r.pick(&R16)),
        3 => a.movsx(r.pick(&R32), m16(r)),
        4 => a.mov(r.pick(&R8), r.pick(&R8)),
        5 => a.xchg(r.pick(&R32), r.pick(&R32)),
        6 => a.bswap(r.pick(&R32)),
        7 => a.lea(r.pick(&R32), dword_ptr(r.pick(&R32) + r.pick(&R32) * r.pick(&[1, 2, 4, 8]) + r.val() as i32)),
        8 => a.cdq(),
        9 => a.cwde(),
        10 => a.cbw(),
        11 => a.cwd(),
        12 => a.mov(m16(r), r.pick(&R16)),
        13 => {
            // keep the table inside the mapped data area
            a.lea(ebx, dword_ptr(ebp + r.below(0x80) as i32))?;
            a.xlatb()
        }
        _ => a.xchg(m32(r), r.pick(&R32)),
    }
}
fn g_cc(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    // a compare followed by a condition consumer (tests the direct-compare fast path)
    if r.below(2) == 0 {
        let x = r.pick(&R32);
        let y = r.pick(&R32);
        if r.below(2) == 0 { a.cmp(x, y)?; } else { a.test(x, y)?; }
    }
    let k = r.below(16);
    let d = r.pick(&R8);
    let (dst, src) = (r.pick(&R32), r.pick(&R32));
    if r.below(2) == 0 {
        match k {
            0 => a.seto(d), 1 => a.setno(d), 2 => a.setb(d), 3 => a.setae(d), 4 => a.sete(d), 5 => a.setne(d),
            6 => a.setbe(d), 7 => a.seta(d), 8 => a.sets(d), 9 => a.setns(d), 10 => a.setp(d), 11 => a.setnp(d),
            12 => a.setl(d), 13 => a.setge(d), 14 => a.setle(d), _ => a.setg(d),
        }
    } else {
        match k {
            0 => a.cmovo(dst, src), 1 => a.cmovno(dst, src), 2 => a.cmovb(dst, src), 3 => a.cmovae(dst, src),
            4 => a.cmove(dst, src), 5 => a.cmovne(dst, src), 6 => a.cmovbe(dst, src), 7 => a.cmova(dst, src),
            8 => a.cmovs(dst, src), 9 => a.cmovns(dst, src), 10 => a.cmovp(dst, src), 11 => a.cmovnp(dst, src),
            12 => a.cmovl(dst, src), 13 => a.cmovge(dst, src), 14 => a.cmovle(dst, src), _ => a.cmovg(dst, src),
        }
    }
}
fn g_jcc(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let mut skip = a.create_label();
    if r.below(2) == 0 {
        a.cmp(r.pick(&R32), r.pick(&R32))?;
    }
    match r.below(18) {
        0 => a.jo(skip), 1 => a.jno(skip), 2 => a.jb(skip), 3 => a.jae(skip), 4 => a.je(skip), 5 => a.jne(skip),
        6 => a.jbe(skip), 7 => a.ja(skip), 8 => a.js(skip), 9 => a.jns(skip), 10 => a.jp(skip), 11 => a.jnp(skip),
        12 => a.jl(skip), 13 => a.jge(skip), 14 => a.jle(skip), _ => a.jg(skip),
    }?;
    a.xor(r.pick(&R32), r.val() as i32)?;
    a.set_label(&mut skip)?;
    a.nop()
}
fn g_loop(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let mut top = a.create_label();
    a.mov(ecx, (r.below(5) + 1) as i32)?;
    a.set_label(&mut top)?;
    a.add(eax, ebx)?;
    a.rol(edx, 3)?;
    if r.below(2) == 0 { a.loop_(top) } else { a.dec(ecx)?; a.jnz(top) }
}
fn g_bits(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    match r.below(9) {
        0 => a.bt(r.pick(&R32), r.pick(&R32)),
        1 => a.bts(r.pick(&R32), r.below(32)),
        2 => a.btr(r.pick(&R32), r.pick(&R32)),
        3 => a.btc(m32(r), r.below(32)),
        4 => a.bsf(r.pick(&R32), r.pick(&R32)),
        5 => a.bsr(r.pick(&R32), r.pick(&R32)),
        6 => {
            a.and(ecx, 0x3FF)?;
            a.bts(dword_ptr(ebp + 0x10), ecx)
        }
        7 => a.xadd(r.pick(&R32), r.pick(&R32)),
        _ => a.cmpxchg(m32(r), r.pick(&R32)),
    }
}
fn g_flags(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    match r.below(7) {
        0 => a.clc(),
        1 => a.stc(),
        2 => a.cmc(),
        3 => { a.lahf()?; a.xor(ah, 0x41)?; a.sahf() }
        4 => { a.pushfd()?; a.pop(r.pick(&R32)) }
        // user mode cannot change IF or IOPL; Unicorn runs at ring 0, so keep IF set and IOPL 0
        5 => { a.push(((r.val() & !0x3000) | 0x200) as i32)?; a.popfd() }
        _ => { a.push(r.pick(&R32))?; a.pop(r.pick(&R32)) }
    }
}
fn g_stack(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    match r.below(7) {
        0 => { a.pushad()?; a.xor(eax, eax)?; a.popad() }
        1 => { a.push(m32(r))?; a.pop(m32(r)) }
        2 => { a.push(ebp)?; a.mov(ebp, esp)?; a.sub(esp, 16)?; a.mov(dword_ptr(ebp - 8), r.pick(&R32))?; a.leave() }
        3 => { a.pushf()?; a.push(r.pick(&R16))?; a.pop(r.pick(&R16))?; a.popf() }
        4 => { a.pusha()?; a.xor(ecx, ecx)?; a.popa() }
        5 => { a.push(word_ptr(ebp + 0x20))?; a.mov(eax, dword_ptr(esp))?; a.pop(word_ptr(ebp + 0x30)) }
        _ => { a.push(r.val() as i32)?; a.pop(r.pick(&R32)) }
    }
}
// ------------------------------------------------------------- MMX / SSE
// Vectors are loaded from the data area (16-byte aligned offsets), one
// instruction runs, and results are stored back at DATA+0x300.. where the
// harness compares them.
fn xm(r: &mut Rng) -> AsmMemoryOperand {
    xmmword_ptr(ebp + 16 * r.below(16) as i32)
}
fn qm(r: &mut Rng) -> AsmMemoryOperand {
    qword_ptr(ebp + 8 * r.below(32) as i32)
}
fn out_x(a: &mut CodeAssembler, k: i32) -> Result<(), IcedError> {
    a.movdqu(xmmword_ptr(ebp + 0x300 + 16 * k), xmm0)
}
fn out_m(a: &mut CodeAssembler, k: i32) -> Result<(), IcedError> {
    a.movq(qword_ptr(ebp + 0x300 + 8 * k), mm0)?;
    a.emms()?;
    // the fpu generator pops one more value than it pushes and expects the
    // empty register to read as zero; clear the MMX bits out of the x87 file
    for _ in 0..8 {
        a.fldz()?;
    }
    for _ in 0..8 {
        a.fstp(st0)?;
    }
    Ok(())
}

macro_rules! vec_ops {
    ($a:expr, $op:expr, $dst:expr, $src:expr, [$($name:ident),*]) => {{
        let names: &[&str] = &[$(stringify!($name)),*];
        match names[$op % names.len()] {
            $(stringify!($name) => $a.$name($dst, $src),)*
            _ => unreachable!(),
        }
    }};
}

/// packed integer arithmetic / logic / compares, XMM and MMX forms
fn g_simd_int(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let op = r.below(64) as usize;
    if r.below(2) == 0 {
        a.movdqu(xmm0, xm(r))?;
        a.movdqu(xmm1, xm(r))?;
        vec_ops!(a, op, xmm0, xmm1, [paddb, paddw, paddd, paddq, psubb, psubw, psubd, psubq, paddsb, paddsw, paddusb, paddusw, psubsb, psubsw,
            psubusb, psubusw, pmullw, pmulhw, pmulhuw, pmuludq, pmaddwd, pand, pandn, por, pxor, pcmpeqb, pcmpeqw, pcmpeqd, pcmpgtb, pcmpgtw,
            pcmpgtd, pavgb, pavgw, pminub, pmaxub, pminsw, pmaxsw, packsswb, packuswb, packssdw, punpcklbw, punpcklwd, punpckldq,
            punpcklqdq, punpckhbw, punpckhwd, punpckhdq, punpckhqdq])?;
        out_x(a, 0)
    } else {
        a.movq(mm0, qm(r))?;
        a.movq(mm1, qm(r))?;
        vec_ops!(a, op, mm0, mm1, [paddb, paddw, paddd, paddq, psubb, psubw, psubd, psubq, paddsb, paddsw, paddusb, paddusw, psubsb, psubsw,
            psubusb, psubusw, pmullw, pmulhw, pmulhuw, pmuludq, pmaddwd, pand, pandn, por, pxor, pcmpeqb, pcmpeqw, pcmpeqd, pcmpgtb, pcmpgtw,
            pcmpgtd, pavgb, pavgw, pminub, pmaxub, pminsw, pmaxsw, packsswb, packuswb, packssdw, punpcklbw, punpcklwd, punpckldq,
            punpckhbw, punpckhwd, punpckhdq])?;
        out_m(a, 0)
    }
}

/// shifts (immediate and register counts, including counts >= the lane width)
fn g_simd_shift(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let op = r.below(16) as usize;
    let n = r.pick(&[0u32, 1, 3, 7, 8, 15, 16, 31, 32, 33, 63, 64, 200]);
    match r.below(4) {
        0 => {
            a.movdqu(xmm0, xm(r))?;
            vec_ops!(a, op, xmm0, n, [psllw, pslld, psllq, psrlw, psrld, psrlq, psraw, psrad, pslldq, psrldq])?;
            out_x(a, 0)
        }
        1 => {
            a.movdqu(xmm0, xm(r))?;
            a.mov(eax, n as i32)?;
            a.movd(xmm1, eax)?;
            vec_ops!(a, op, xmm0, xmm1, [psllw, pslld, psllq, psrlw, psrld, psrlq, psraw, psrad])?;
            out_x(a, 0)
        }
        2 => {
            a.movq(mm0, qm(r))?;
            vec_ops!(a, op, mm0, n, [psllw, pslld, psllq, psrlw, psrld, psrlq, psraw, psrad])?;
            out_m(a, 0)
        }
        _ => {
            a.movq(mm0, qm(r))?;
            a.mov(eax, n as i32)?;
            a.movd(mm1, eax)?;
            vec_ops!(a, op, mm0, mm1, [psllw, pslld, psllq, psrlw, psrld, psrlq, psraw, psrad])?;
            out_m(a, 0)
        }
    }
}

/// moves between registers and memory, shuffles, extracts, masks
fn g_simd_move(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    a.movdqu(xmm0, xm(r))?;
    a.movdqu(xmm1, xm(r))?;
    a.movq(mm0, qm(r))?;
    let imm = r.below(256);
    match r.below(22) {
        0 => a.pshufd(xmm0, xmm1, imm)?,
        1 => a.pshuflw(xmm0, xmm1, imm)?,
        2 => a.pshufhw(xmm0, xmm1, imm)?,
        3 => a.shufps(xmm0, xmm1, imm)?,
        4 => a.shufpd(xmm0, xmm1, imm & 3)?,
        5 => a.pshufw(mm0, qm(r), imm)?,
        6 => a.pextrw(ecx, xmm1, imm & 7)?,
        7 => a.pinsrw(xmm0, ecx, imm & 7)?,
        8 => a.pmovmskb(edx, xmm1)?,
        9 => a.movmskps(edx, xmm1)?,
        10 => a.movmskpd(edx, xmm1)?,
        11 => a.movd(ecx, xmm1)?,
        12 => a.movd(xmm0, ecx)?,
        13 => a.movq(xmm0, xmm1)?,
        14 => a.movq(xmm0, qm(r))?,
        15 => a.movss(xmm0, xmm1)?,
        16 => a.movsd_2(xmm0, qm(r))?,
        17 => a.movhlps(xmm0, xmm1)?,
        18 => a.movlhps(xmm0, xmm1)?,
        19 => a.movhps(xmm0, qm(r))?,
        20 => {
            a.pextrw(esi, mm0, imm & 3)?;
            a.pinsrw(mm0, edx, (imm >> 2) & 3)?;
        }
        _ => {
            a.movd(ecx, mm0)?;
            a.movd(mm0, edx)?;
        }
    }
    out_x(a, 1)?;
    out_m(a, 0)
}

/// "nice" single and double precision values (no NaN inputs)
fn nice(r: &mut Rng) -> f64 {
    r.pick(&[0.0, -0.0, 1.0, -1.0, 0.5, 2.5, -3.75, 100.0, 1e6, -2e-3, 7.125, 65536.5]) * if r.below(4) == 0 { 3.0 } else { 1.0 }
}
fn set_f32(a: &mut CodeAssembler, off: i32, v: f64) -> Result<(), IcedError> {
    a.mov(dword_ptr(ebp + off), (v as f32).to_bits() as i32)
}
fn set_f64(a: &mut CodeAssembler, off: i32, v: f64) -> Result<(), IcedError> {
    let b = v.to_bits();
    a.mov(dword_ptr(ebp + off), b as u32 as i32)?;
    a.mov(dword_ptr(ebp + off + 4), (b >> 32) as u32 as i32)
}

/// SSE / SSE2 floating point: packed and scalar arithmetic, compares, conversions
fn g_simd_float(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    for k in 0..4 {
        set_f32(a, 0x380 + 4 * k, nice(r))?;
        set_f32(a, 0x390 + 4 * k, nice(r))?;
    }
    for k in 0..2 {
        set_f64(a, 0x3A0 + 8 * k, nice(r))?;
        set_f64(a, 0x3B0 + 8 * k, nice(r))?;
    }
    let double = r.below(2) == 1;
    let (x, y) = if double { (0x3A0, 0x3B0) } else { (0x380, 0x390) };
    a.movdqu(xmm0, xmmword_ptr(ebp + x))?;
    a.movdqu(xmm1, xmmword_ptr(ebp + y))?;
    let op = r.below(64) as usize;
    if double {
        match r.below(5) {
            0 => vec_ops!(a, op, xmm0, xmm1, [addpd, subpd, mulpd, divpd, minpd, maxpd, sqrtpd, andpd, orpd, xorpd, andnpd, unpcklpd, unpckhpd])?,
            1 => vec_ops!(a, op, xmm0, xmm1, [addsd, subsd, mulsd, divsd, minsd, maxsd, sqrtsd, movsd_2, cvtsd2ss, cvtpd2ps, cvttpd2dq])?,
            2 => {
                a.comisd(xmm0, xmm1)?;
                a.setb(cl)?;
                a.setz(dl)?;
                a.setp(bl)?;
            }
            3 => a.cmppd(xmm0, xmm1, r.below(8))?,
            _ => {
                a.cvttsd2si(ecx, xmm1)?;
                a.cvtsd2si(edx, xmm0)?;
                // memory sources (no XMM register operand at all)
                a.cvttsd2si(eax, qword_ptr(ebp + 0x3B8))?;
                a.cvtsi2sd(xmm0, edx)?;
            }
        }
    } else {
        match r.below(5) {
            0 => vec_ops!(a, op, xmm0, xmm1, [addps, subps, mulps, divps, minps, maxps, sqrtps, rcpps, rsqrtps, andps, orps, xorps, andnps, unpcklps, unpckhps])?,
            1 => vec_ops!(a, op, xmm0, xmm1, [addss, subss, mulss, divss, minss, maxss, sqrtss, rcpss, rsqrtss, movss, cvtss2sd, cvtps2pd, cvttps2dq, cvtdq2ps])?,
            2 => {
                a.ucomiss(xmm0, xmm1)?;
                a.setb(cl)?;
                a.setz(dl)?;
                a.setp(bl)?;
            }
            3 => a.cmpss(xmm0, xmm1, r.below(8))?,
            _ => {
                a.cvttss2si(ecx, xmm1)?;
                a.cvtss2si(edx, xmm0)?;
                a.cvttss2si(eax, dword_ptr(ebp + 0x394))?;
                a.cvtss2si(esi, dword_ptr(ebp + 0x398))?;
                a.cvtsi2ss(xmm0, edx)?;
                a.stmxcsr(dword_ptr(ebp + 0x3F0))?;
            }
        }
    }
    out_x(a, 2)
}


/// Calls to small leaf helpers placed after the snippet code (the harness
/// can only run them if the translator inlines the call).
fn g_call(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let mut f = a.create_label();
    let mut done = a.create_label();
    let kind = r.below(7);
    match kind {
        0 => {
            // stdcall with two stack arguments
            a.push(r.pick(&R32))?;
            a.push(r.val() as i32)?;
            a.call(f)?;
        }
        1 => {
            // the MSVC _allmul helper: (a_lo, a_hi, b_lo, b_hi), ret 16
            for _ in 0..4 {
                a.push(r.pick(&R32))?;
            }
            a.call(f)?;
        }
        2 => {
            // flags produced by the callee are read by the caller
            a.call(f)?;
            a.setb(dl)?;
            a.setz(bl)?;
        }
        5 => {
            // the direction flag is preserved across calls (a packer wipes
            // its loader with std; call x; x: pop edi; rep stosb)
            a.lea(edi, dword_ptr(ebp + 0xC0))?;
            a.mov(ecx, 1 + r.below(8) as i32)?;
            a.std()?;
            a.call(f)?;
            a.cld()?;
        }
        6 => {
            // ... and set by a callee for its caller
            a.call(f)?;
            a.lea(edi, dword_ptr(ebp + 0xC0))?;
            a.mov(ecx, 1 + r.below(8) as i32)?;
            a.rep().stosb()?;
            a.cld()?;
        }
        _ => a.call(f)?,
    }
    a.jmp(done)?;
    a.set_label(&mut f)?;
    match kind {
        0 => {
            a.mov(eax, dword_ptr(esp + 4))?;
            a.add(eax, dword_ptr(esp + 8))?;
            a.ret_1(8)?;
        }
        1 => {
            let mut big = a.create_label();
            a.mov(eax, dword_ptr(esp + 8))?;
            a.mov(ecx, dword_ptr(esp + 0x10))?;
            a.or(ecx, eax)?;
            a.mov(ecx, dword_ptr(esp + 0xc))?;
            a.jne(big)?;
            a.mov(eax, dword_ptr(esp + 4))?;
            a.mul(ecx)?;
            a.ret_1(0x10)?;
            a.set_label(&mut big)?;
            a.push(ebx)?;
            a.mul(ecx)?;
            a.mov(ebx, eax)?;
            a.mov(eax, dword_ptr(esp + 8))?;
            a.mul(dword_ptr(esp + 0x14))?;
            a.add(ebx, eax)?;
            a.mov(eax, dword_ptr(esp + 8))?;
            a.mul(ecx)?;
            a.add(edx, ebx)?;
            a.pop(ebx)?;
            a.ret_1(0x10)?;
        }
        2 => {
            a.cmp(eax, ecx)?;
            a.ret()?;
        }
        3 => {
            let mut skip = a.create_label();
            a.test(ecx, ecx)?;
            a.jz(skip)?;
            a.neg(eax)?;
            a.set_label(&mut skip)?;
            a.lea(eax, dword_ptr(eax + ecx * 2 + 7))?;
            a.ret()?;
        }
        5 => {
            a.rep().stosb()?;
            a.ret()?;
        }
        6 => {
            a.std()?;
            a.ret()?;
        }
        _ => {
            // a loop inside the callee
            let mut top = a.create_label();
            a.and(ecx, 7)?;
            a.inc(ecx)?;
            a.set_label(&mut top)?;
            a.add(eax, ecx)?;
            a.dec(ecx)?;
            a.jnz(top)?;
            a.ret()?;
        }
    }
    a.set_label(&mut done)?;
    a.nop()
}

fn g_string(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    a.lea(esi, dword_ptr(ebp + r.below(0x40) as i32))?;
    a.lea(edi, dword_ptr(ebp + 0x80 + r.below(0x40) as i32))?;
    a.mov(ecx, r.below(9) as i32)?;
    if r.below(4) == 0 { a.std()?; a.add(esi, 0x60)?; a.add(edi, 0x60)?; }
    let res = match r.below(12) {
        0 => a.rep().movsb(),
        1 => a.rep().movsd(),
        2 => a.rep().stosb(),
        3 => a.rep().stosd(),
        4 => a.lodsb(),
        5 => a.lodsd(),
        6 => a.repe().cmpsb(),
        7 => a.repne().scasb(),
        8 => a.movsw(),
        9 => a.repe().cmpsd(),
        10 => { a.lea(edi, dword_ptr(esi + 2))?; a.rep().movsb() } // overlapping forward copy
        _ => { a.mov(eax, 0)?; a.rep().stosd() }
    };
    res?;
    a.cld()
}

// x87: values come from a table of doubles at DATA+0x200
fn fpu_m64(r: &mut Rng) -> AsmMemoryOperand {
    qword_ptr(ebp + 0x200 + 8 * r.below(16) as i32)
}
fn g_fpu(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    a.fld(fpu_m64(r))?;
    a.fld(fpu_m64(r))?;
    match r.below(16) {
        0 => a.faddp(st1, st0)?,
        1 => a.fsubp(st1, st0)?,
        2 => a.fsubrp(st1, st0)?,
        3 => a.fmulp(st1, st0)?,
        4 => a.fdivp(st1, st0)?,
        5 => a.fdivrp(st1, st0)?,
        6 => { a.fadd(fpu_m64(r))?; a.fxch(st0, st1)?; a.fstp(st0)? }
        7 => { a.fcompp()?; a.fnstsw(ax)?; a.fld1()? }
        8 => { a.fucomip(st0, st1)?; a.setb(al)?; a.sete(cl)?; a.setp(dl)? }
        9 => { a.fxch(st0, st1)?; a.fsub_2(st0, st1)?; a.fstp(st1)? }
        10 => { a.fabs()?; a.fsqrt()?; a.faddp(st1, st0)? }
        11 => { a.fchs()?; a.fmul_2(st0, st1)?; a.fstp(st1)? }
        12 => { a.fistp(dword_ptr(ebp + 0x100))?; a.fild(dword_ptr(ebp + 0x100))? }
        13 => { a.frndint()?; a.fxch(st0, st1)?; a.fstp(st0)? }
        14 => { a.fstp(dword_ptr(ebp + 0x108))?; a.fld(dword_ptr(ebp + 0x108))?; a.faddp(st1, st0)? }
        // 80-bit round trip, then the CRT's 80-bit 2*pi constant
        15 => { a.fstp(tword_ptr(ebp + 0x120))?; a.fld(tword_ptr(ebp + 0x120))?; a.faddp(st1, st0)? }
        16 => {
            a.mov(dword_ptr(ebp + 0x130), 0x2168_C235u32 as i32)?;
            a.mov(dword_ptr(ebp + 0x134), 0xC90F_DAA2u32 as i32)?;
            a.mov(word_ptr(ebp + 0x138), 0x4001)?;
            a.fld(tword_ptr(ebp + 0x130))?;
            a.fmulp(st1, st0)?
        }
        _ => { a.fcom_2(st0, st1)?; a.fnstsw(ax)?; a.sahf()?; a.fstp(st0)?; a.fldz()? }
    }
    a.fstp(qword_ptr(ebp + 0x110))?;
    a.fstp(qword_ptr(ebp + 0x118))
}

/// x87 with a deep register stack: five values, then st(i) operands as
/// x87 arithmetic with memory operands (m32fp, m64fp, m16int, m32int, m64int),
/// compares, and the remaining register forms.
fn g_fpu_mem(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    // a float32 and an int32/int16 copy of table values next to the doubles
    a.fld(fpu_m64(r))?;
    a.fst(dword_ptr(ebp + 0x180))?;
    a.fld(fpu_m64(r))?;
    a.fld(fpu_m64(r))?;
    let m32 = dword_ptr(ebp + 0x180);
    let i32m = dword_ptr(ebp + 0x188);
    let i16m = word_ptr(ebp + 0x18c);
    a.mov(i32m, (r.val() as i32) % 100_000 + 1)?;
    a.mov(i16m, (r.below(2000) as i32) - 1000 | 1)?;
    match r.below(26) {
        0 => a.fadd(m32)?,
        1 => a.fsub(m32)?,
        2 => a.fsubr(m32)?,
        3 => a.fmul(m32)?,
        4 => a.fdiv(m32)?,
        5 => a.fdivr(m32)?,
        6 => a.fsub(fpu_m64(r))?,
        7 => a.fsubr(fpu_m64(r))?,
        8 => a.fmul(fpu_m64(r))?,
        9 => a.fdiv(fpu_m64(r))?,
        10 => a.fdivr(fpu_m64(r))?,
        11 => a.fiadd(i32m)?,
        12 => a.fisub(i32m)?,
        13 => a.fisubr(i32m)?,
        14 => a.fimul(i32m)?,
        15 => a.fidiv(i32m)?,
        16 => a.fidivr(i16m)?,
        17 => { a.fcom(m32)?; a.fnstsw(ax)?; a.and(eax, 0x4500)? }
        18 => { a.fcomp(fpu_m64(r))?; a.fnstsw(ax)?; a.and(eax, 0x4500)?; a.fldz()? }
        19 => { a.fcomp_2(st0, st2)?; a.fnstsw(ax)?; a.and(eax, 0x4500)?; a.fldz()? }
        20 => a.fdivr_2(st0, st2)?,
        21 => a.fmul_2(st2, st0)?,
        22 => { a.fild(i16m)?; a.faddp(st1, st0)? }
        23 => {
            // 64-bit integer round trip (as _ftol does)
            a.fistp(qword_ptr(ebp + 0x190))?;
            a.fild(qword_ptr(ebp + 0x190))?
        }
        24 => { a.fst(qword_ptr(ebp + 0x1a0))?; a.fst(dword_ptr(ebp + 0x1a8))? }
        // (transcendentals go through runtime helpers, which this harness stubs out)
        _ => { a.fldln2()?; a.fmulp(st1, st0)? }
    }
    a.fstp(qword_ptr(ebp + 0x110))?;
    a.fstp(qword_ptr(ebp + 0x118))?;
    a.fstp(qword_ptr(ebp + 0x120))
}

/// Integer forms compilers use that the other generators do not produce.
fn g_misc(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    match r.below(16) {
        0 => a.movsx(r.pick(&R16), r.pick(&R8)),
        1 => a.movzx(r.pick(&R16), m8(r)),
        2 => a.imul(r.pick(&R8)),
        3 => a.imul(m8(r)),
        4 => a.xchg(m8(r), r.pick(&R8)),
        5 => a.bt(r.pick(&R32), r.below(32)),
        6 => a.btr(m32(r), r.below(32)),
        7 => a.bts(r.pick(&R32), r.below(32)),
        8 => a.shr(word_ptr(ebp + r.below(0x80) as i32), r.below(17)),
        9 => a.test(m16(r), r.pick(&R16)),
        10 => a.test(m8(r), r.below(256) as i32),
        11 => a.test(al, r.below(256) as i32),
        12 => a.xor(r.pick(&R16), m16(r)),
        13 => a.cmp(r.pick(&R8), m8(r)),
        14 => a.mov(r.pick(&R16), m16(r)),
        _ => a.sbb(r.pick(&R8), m8(r)),
    }
}

/// x87 with a deep register stack: five values, then st(i) operands as
/// compilers emit them for matrix and interpolation code.
fn g_fpu_deep(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let sti = |i: u32| [st0, st1, st2, st3, st4, st5, st6, st7][i as usize];
    for _ in 0..5 {
        a.fld(fpu_m64(r))?;
    }
    for _ in 0..4 {
        let i = 1 + r.below(4);
        match r.below(13) {
            0 => a.fadd_2(st0, sti(i))?,
            1 => a.fadd_2(sti(i), st0)?,
            2 => a.fmul_2(st0, sti(i))?,
            3 => a.fsub_2(sti(i), st0)?,
            4 => a.fsubr_2(st0, sti(i))?,
            5 => a.fdivr_2(sti(i), st0)?,
            6 => a.fxch(st0, sti(i))?,
            7 => {
                a.fld(sti(i))?;
                a.faddp(sti(1 + r.below(4)), st0)?
            }
            8 => a.fst(sti(i))?,
            9 => {
                a.fld(sti(i))?;
                a.fstp(sti(1 + r.below(4)))?
            }
            10 => {
                a.fld1()?;
                a.fsubrp(sti(1 + r.below(4)), st0)?
            }
            11 => {
                a.fld(sti(i))?;
                a.fmulp(sti(1 + r.below(4)), st0)?
            }
            _ => a.fdiv_2(st0, sti(i))?,
        }
    }
    for k in 0..5 {
        a.fstp(qword_ptr(ebp + 0x140 + 8 * k))?;
    }
    Ok(())
}

const GENS: &[(&str, Gen)] = &[
    ("fpumem", g_fpu_mem), ("misc", g_misc),
    ("call", g_call),
    ("simdint", g_simd_int), ("simdshift", g_simd_shift), ("simdmove", g_simd_move), ("simdfloat", g_simd_float),
    ("add", g_add), ("or", g_or), ("adc", g_adc), ("sbb", g_sbb), ("and", g_and), ("sub", g_sub), ("xor", g_xor),
    ("cmp", g_cmp), ("test", g_test), ("inc", g_inc), ("dec", g_dec), ("neg", g_neg), ("not", g_not),
    ("shl", g_shl), ("shr", g_shr), ("sar", g_sar), ("rol", g_rol), ("ror", g_ror), ("rcl", g_rcl), ("rcr", g_rcr),
    ("shld", g_shld), ("mul", g_mul), ("div", g_div), ("move", g_move), ("cc", g_cc), ("jcc", g_jcc),
    ("loop", g_loop), ("bits", g_bits), ("flags", g_flags), ("stack", g_stack), ("string", g_string), ("fpu", g_fpu),
    ("fpudeep", g_fpu_deep),
    ("ftol", g_ftol),
    ("crt64", g_crt64),
];

// ------------------------------------------------------------- execution ---
#[derive(Clone, Debug, PartialEq)]
struct State {
    regs: [u32; 8],
    flags: u32,
    data: Vec<u8>,
    stack: Vec<u8>,
}

struct Case {
    code: Vec<u8>,
    init: State,
    fpu_table: Vec<u8>,
}

struct Src<'a>(&'a [u8]);
impl CodeSource for Src<'_> {
    fn read(&self, addr: u32, buf: &mut [u8]) -> usize {
        let off = addr.wrapping_sub(CODE) as usize;
        if off >= self.0.len() {
            return 0;
        }
        let n = buf.len().min(self.0.len() - off);
        buf[..n].copy_from_slice(&self.0[off..off + n]);
        n
    }
    fn is_code(&self, addr: u32) -> bool {
        addr >= CODE && ((addr - CODE) as usize) < self.0.len()
    }
}

fn run_unicorn(c: &Case) -> Option<State> {
    let mut uc = Unicorn::new(Arch::X86, Mode::MODE_32).ok()?;
    uc.mem_map(CODE as u64, 0x1000, Prot::ALL).ok()?;
    uc.mem_map(DATA as u64, 0x1000, Prot::ALL).ok()?;
    uc.mem_map(STACK as u64, STACK_SIZE as u64, Prot::ALL).ok()?;
    uc.mem_write(CODE as u64, &c.code).ok()?;
    uc.mem_write(DATA as u64, &c.init.data).ok()?;
    uc.mem_write(DATA as u64 + 0x200, &c.fpu_table).ok()?;
    uc.mem_write(STACK as u64, &c.init.stack).ok()?;
    let regs = [RegisterX86::EAX, RegisterX86::ECX, RegisterX86::EDX, RegisterX86::EBX, RegisterX86::ESP, RegisterX86::EBP, RegisterX86::ESI, RegisterX86::EDI];
    for (r, v) in regs.iter().zip(c.init.regs) {
        uc.reg_write(*r, v as u64).ok()?;
    }
    uc.reg_write(RegisterX86::EFLAGS, (c.init.flags | 0x202) as u64).ok()?;
    uc.reg_write(RegisterX86::FPCW, 0x27F).ok()?;
    uc.reg_write(RegisterX86::MXCSR, 0x1F80).ok()?;
    uc.emu_start(CODE as u64, SENTINEL as u64, 0, 100_000).ok()?;
    if uc.reg_read(RegisterX86::EIP).ok()? as u32 != SENTINEL {
        return None;
    }
    let mut out = [0u32; 8];
    for (i, r) in regs.iter().enumerate() {
        out[i] = uc.reg_read(*r).ok()? as u32;
    }
    Some(State {
        regs: out,
        flags: uc.reg_read(RegisterX86::EFLAGS).ok()? as u32,
        data: uc.mem_read_as_vec(DATA as u64, (DATA_SIZE + 0x80) as usize).ok()?,
        stack: uc.mem_read_as_vec(STACK as u64, STACK_SIZE as usize).ok()?,
    })
}

struct Jit {
    engine: Engine,
}

impl Jit {
    fn new() -> Self {
        let mut cfg = Config::new();
        cfg.wasm_tail_call(true);
        Jit { engine: Engine::new(&cfg).unwrap() }
    }
    fn run(&self, c: &Case, wasm: &[u8]) -> anyhow::Result<State> {
        let module = Module::new(&self.engine, wasm)?;
        self.run_module(c, &module, "f")
    }
    /// Run export "name" of a module that imports either the tier-1 names
    /// ("rt".*) or the wasm-ld names ("env".memory, "env".__indirect_function_table).
    fn run_module(&self, c: &Case, module: &Module, name: &str) -> anyhow::Result<State> {
        let mut store = Store::new(&self.engine, ());
        let memory = Memory::new(&mut store, MemoryType::new(32, None))?;
        let table = Table::new(&mut store, TableType::new(RefType::FUNCREF, 4, None), Ref::Func(None))?;
        let lookup = Func::wrap(&mut store, |addr: i32| -> i32 { if addr as u32 == CODE { 1 } else { 2 } });
        let helper = Func::wrap(&mut store, |_cpu: i32, id: i32, _a: i32, _b: i32| -> i32 {
            if id == abi::helper::UNIMPLEMENTED { 0 } else { 0 }
        });
        let yield_ = Func::wrap(&mut store, |_cpu: i32| {});
        let mut linker = Linker::new(&self.engine);
        linker.define(&store, "rt", "lookup", lookup)?;
        linker.define(&store, "rt", "helper", helper)?;
        linker.define(&store, "rt", "yield_", yield_)?;
        linker.define(&store, "rt", "memory", memory)?;
        linker.define(&store, "rt", "table", table)?;
        linker.define(&store, "env", "memory", memory)?;
        linker.define(&store, "env", "__indirect_function_table", table)?;
        // tier-2 modules are position independent: data at 0x8000, stack below 0xF000
        // (between the CPU block and the guest memory)
        let base = Global::new(&mut store, GlobalType::new(ValType::I32, Mutability::Const), Val::I32(0x8000))?;
        let tbase = Global::new(&mut store, GlobalType::new(ValType::I32, Mutability::Const), Val::I32(0))?;
        let stack_ptr = Global::new(&mut store, GlobalType::new(ValType::I32, Mutability::Var), Val::I32(0xF000))?;
        linker.define(&store, "env", "__memory_base", base)?;
        linker.define(&store, "env", "__table_base", tbase)?;
        linker.define(&store, "env", "__stack_pointer", stack_ptr)?;
        let inst = linker.instantiate(&mut store, module)?;
        if let Some(relocs) = inst.get_func(&mut store, "__wasm_apply_data_relocs") {
            relocs.call(&mut store, &[], &mut [])?;
        }
        let f = inst.get_func(&mut store, name).ok_or_else(|| anyhow::anyhow!("no export {name}"))?;
        table.set(&mut store, 1, Ref::Func(Some(f)))?;
        // index 2: "stop" function returning a marker (exits from the snippet)
        let stop = Func::wrap(&mut store, |_cpu: i32| -> i32 { 0xBAD0_BAD0u32 as i32 });
        table.set(&mut store, 2, Ref::Func(Some(stop)))?;

        let m = memory.data_mut(&mut store);
        let g = GUEST_BASE as usize;
        m[g + DATA as usize..g + DATA as usize + c.init.data.len()].copy_from_slice(&c.init.data);
        m[g + DATA as usize + 0x200..g + DATA as usize + 0x200 + c.fpu_table.len()].copy_from_slice(&c.fpu_table);
        m[g + STACK as usize..g + (STACK + STACK_SIZE) as usize].copy_from_slice(&c.init.stack);
        let cpu = CPU_AT as usize;
        for (i, v) in c.init.regs.iter().enumerate() {
            m[cpu + 4 * i..cpu + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        for f in abi::ALL_FLAGS {
            let bit = (c.init.flags >> f.bit()) & 1;
            let o = cpu + f.offset() as usize;
            m[o..o + 4].copy_from_slice(&bit.to_le_bytes());
        }
        let put = |m: &mut [u8], off: u32, v: u32| m[cpu + off as usize..cpu + off as usize + 4].copy_from_slice(&v.to_le_bytes());
        put(m, abi::FPU_CW, 0x27F);
        put(m, abi::FPU_TOP, 0);
        put(m, abi::CPU_MXCSR, 0x1F80);
        put(m, abi::CPU_BUDGET, 1_000_000);

        let mut res = [Val::I32(0)];
        f.call(&mut store, &[Val::I32(CPU_AT as i32)], &mut res)?;
        let next = res[0].unwrap_i32() as u32;
        anyhow::ensure!(next == SENTINEL, "returned 0x{next:08x}");
        let m = memory.data(&store);
        let rd = |off: usize| u32::from_le_bytes(m[off..off + 4].try_into().unwrap());
        let mut regs = [0u32; 8];
        for (i, r) in regs.iter_mut().enumerate() {
            *r = rd(cpu + 4 * i);
        }
        // the generated code keeps flags in locals; final values are reconstructed by
        // writing them back is not part of the ABI at "ret", so read them via a probe below
        let mut flags = 0;
        for f in abi::ALL_FLAGS {
            flags |= (rd(cpu + f.offset() as usize) & 1) << f.bit();
        }
        Ok(State {
            regs,
            flags,
            data: m[g + DATA as usize..g + (DATA + DATA_SIZE + 0x80) as usize].to_vec(),
            stack: m[g + STACK as usize..g + (STACK + STACK_SIZE) as usize].to_vec(),
        })
    }
}

/// Flags that are architecturally defined after the snippet, or None if the
/// snippet consumes an undefined flag (then the result itself is undefined).
fn defined_flags(code: &[u8]) -> Option<u32> {
    use iced_x86::{Mnemonic as M, OpKind};
    let mut d = Decoder::with_ip(32, code, CODE as u64, DecoderOptions::NONE);
    let mut defined = FLAG_MASK;
    let mut maybe_skipped = false;
    for ins in &mut d {
        let mut undef = ins.rflags_undefined();
        let mut written = ins.rflags_modified() & !undef;
        if maybe_skipped {
            // the instruction after a jcc may not run: it cannot make flags defined
            written = 0;
        }
        maybe_skipped = ins.flow_control() == iced_x86::FlowControl::ConditionalBranch && ins.near_branch32() > ins.next_ip32();
        if (ins.has_rep_prefix() || ins.has_repe_prefix() || ins.has_repne_prefix())
            && matches!(ins.mnemonic(), M::Scasb | M::Scasw | M::Scasd | M::Cmpsb | M::Cmpsw | M::Cmpsd)
        {
            written = 0; // ECX may be zero: flags kept
        }
        let shift = matches!(ins.mnemonic(), M::Shl | M::Sal | M::Shr | M::Sar | M::Rol | M::Ror | M::Rcl | M::Rcr | M::Shld | M::Shrd);
        if shift {
            let last = ins.op_count() - 1;
            let one = ins.op_kind(last) != OpKind::Register && ins.immediate(last) & 31 == 1;
            if !one {
                undef |= RflagsBits::OF;
                written &= !RflagsBits::OF;
            }
            if ins.op_kind(last) == OpKind::Register {
                // run-time count may be zero (flags kept) or not: only flags kept either way stay defined
                written = 0;
            }
        }
        if matches!(ins.mnemonic(), M::Fcomi | M::Fcomip | M::Fucomi | M::Fucomip) {
            // SDM: OF/SF/AF cleared; QEMU (Unicorn) leaves them unchanged
            undef |= RflagsBits::OF | RflagsBits::SF | RflagsBits::AF;
            written &= !(RflagsBits::OF | RflagsBits::SF | RflagsBits::AF);
        }
        let to_x86 = |b: u32| -> u32 {
            let mut x = 0;
            if b & RflagsBits::CF != 0 { x |= 1 << 0; }
            if b & RflagsBits::PF != 0 { x |= 1 << 2; }
            if b & RflagsBits::AF != 0 { x |= 1 << 4; }
            if b & RflagsBits::ZF != 0 { x |= 1 << 6; }
            if b & RflagsBits::SF != 0 { x |= 1 << 7; }
            if b & RflagsBits::OF != 0 { x |= 1 << 11; }
            x
        };
        let read = ins.rflags_read();
        if to_x86(read) & !defined & FLAG_MASK != 0 {
            return None;
        }
        defined &= !to_x86(undef);
        defined |= to_x86(written);
    }
    Some(defined & FLAG_MASK)
}

fn make_case(rng: &mut Rng, gens: &[(&'static str, Gen)], len: usize) -> (Case, Vec<&'static str>) {
    let mut a = CodeAssembler::new(32).unwrap();
    let mut names = Vec::new();
    for _ in 0..len {
        let (n, g) = gens[rng.below(gens.len() as u32) as usize];
        names.push(n);
        g(&mut a, rng).unwrap();
    }
    // make the final flags observable in memory: the ABI does not keep flags across "ret"
    a.pushfd().unwrap();
    a.pop(dword_ptr(ebp + DATA_SIZE as i32)).unwrap();
    a.ret().unwrap();
    let code = a.assemble(CODE as u64).unwrap();
    let mut regs = [0u32; 8];
    for r in regs.iter_mut() {
        *r = rng.val();
    }
    regs[4] = STACK + STACK_SIZE - 0x100;
    regs[5] = DATA;
    let mut stack = vec![0u8; STACK_SIZE as usize];
    let top = (regs[4] - STACK) as usize;
    stack[top..top + 4].copy_from_slice(&SENTINEL.to_le_bytes());
    let data: Vec<u8> = (0..DATA_SIZE + 0x80).map(|_| rng.u32() as u8).collect();
    let mut fpu_table = Vec::new();
    for _ in 0..16 {
        let v: f64 = match rng.below(6) {
            0 => rng.pick(&[0.0, -0.0, 1.0, -1.0, 0.5, 2.5, -2.5, 3.5, 1e300, -1e-300]),
            1 => rng.below(1000) as f64,
            2 => (rng.u32() as i32) as f64 / 7.0,
            _ => f64::from_bits(((rng.u32() as u64) << 32 | rng.u32() as u64) & 0x43FF_FFFF_FFFF_FFFF),
        };
        // keep clear of the denormal range, where x87 double rounding differs from f64 (documented)
        let v = if v != 0.0 && v.abs() < 1e-200 { v * 1e250 } else { v };
        fpu_table.extend_from_slice(&v.to_le_bytes());
    }
    let flags = rng.u32() & FLAG_MASK;
    (Case { code, init: State { regs, flags, data, stack }, fpu_table }, names)
}

/// Translate a batch of cases, emit one LLVM module (functions f<i>), compile
/// it with the system clang/wasm-ld and run every case.
fn tier2_batch(jit: &Jit, batch: &[(usize, Case, Vec<&'static str>)]) -> Vec<(usize, anyhow::Result<State>)> {
    let opts = Options { guest_base: GUEST_BASE, ..Options::default() };
    let mut funcs = Vec::new();
    let mut out = Vec::new();
    for (i, case, _) in batch {
        match x86jit::translate(&Src(&case.code), CODE, &opts) {
            Ok(f) => funcs.push((format!("f{i}"), f, *i)),
            Err(e) => out.push((*i, Err(anyhow::anyhow!(e)))),
        }
    }
    let refs: Vec<(&str, &x86jit::Function)> = funcs.iter().map(|(n, f, _)| (n.as_str(), f)).collect();
    let ll = x86jit::llvm::emit_module(&refs, &opts);
    let dir = std::env::temp_dir().join(format!("difftest-tier2-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let (llp, op, wp) = (dir.join("b.ll"), dir.join("b.o"), dir.join("b.wasm"));
    std::fs::write(&llp, &ll).unwrap();
    let compile = || -> anyhow::Result<Module> {
        let st = std::process::Command::new("clang-18").args(x86jit::llvm::CLANG_ARGS).arg(&llp).arg("-o").arg(&op).status()?;
        anyhow::ensure!(st.success(), "clang failed (module kept at {})", llp.display());
        let exports: Vec<String> = funcs.iter().map(|(n, _, _)| n.clone()).collect();
        let st = std::process::Command::new("wasm-ld-18").args(x86jit::llvm::wasm_ld_args(&exports)).arg(&op).arg("-o").arg(&wp).status()?;
        anyhow::ensure!(st.success(), "wasm-ld failed");
        Module::new(&jit.engine, std::fs::read(&wp)?)
    };
    match compile() {
        Ok(module) => {
            for (name, _, i) in &funcs {
                let case = &batch.iter().find(|(k, _, _)| k == i).unwrap().1;
                out.push((*i, jit.run_module(case, &module, name)));
            }
        }
        Err(e) => {
            let msg = format!("{e:#}");
            for (_, _, i) in &funcs {
                out.push((*i, Err(anyhow::anyhow!(msg.clone()))));
            }
        }
    }
    out
}

/// "difftest qsort N": the guest-code qsort of emu::native runs in Unicorn on
/// random arrays (several element widths) and must sort like Rust does.
fn qsort_check(n_cases: usize) {
    let gen = emu::native::routine("MSVCRT.DLL", "qsort").expect("qsort routine");
    const Q: u32 = 0x40000;
    const CMP: u32 = 0x41000;
    const DRV: u32 = 0x42000;
    const ARR: u32 = 0x50000;
    const STK: u32 = 0x60000;
    let mut rng = Rng(99);
    let mut ok = 0;
    for case in 0..n_cases {
        let w = rng.pick(&[1u32, 2, 4, 8, 12]);
        let n = rng.below(200);
        // comparator: compare the first byte / word / signed dword of each element
        let mut c = CodeAssembler::new(32).unwrap();
        let (mut pos, mut neg) = (c.create_label(), c.create_label());
        c.mov(eax, dword_ptr(esp + 4)).unwrap();
        c.mov(ecx, dword_ptr(esp + 8)).unwrap();
        match w {
            1 => {
                c.movzx(eax, byte_ptr(eax)).unwrap();
                c.movzx(ecx, byte_ptr(ecx)).unwrap();
            }
            2 => {
                c.movzx(eax, word_ptr(eax)).unwrap();
                c.movzx(ecx, word_ptr(ecx)).unwrap();
            }
            _ => {
                c.mov(eax, dword_ptr(eax)).unwrap();
                c.mov(ecx, dword_ptr(ecx)).unwrap();
            }
        }
        c.cmp(eax, ecx).unwrap();
        c.jg(pos).unwrap();
        c.jl(neg).unwrap();
        c.xor(eax, eax).unwrap();
        c.ret().unwrap();
        c.set_label(&mut pos).unwrap();
        c.mov(eax, 1).unwrap();
        c.ret().unwrap();
        c.set_label(&mut neg).unwrap();
        c.mov(eax, -1).unwrap();
        c.ret().unwrap();
        let cmp_code = c.assemble(CMP as u64).unwrap();
        let mut d = CodeAssembler::new(32).unwrap();
        d.push(CMP as i32).unwrap();
        d.push(w as i32).unwrap();
        d.push(n as i32).unwrap();
        d.push(ARR as i32).unwrap();
        d.call(Q as u64).unwrap();
        d.add(esp, 16).unwrap();
        d.nop().unwrap();
        let drv = d.assemble(DRV as u64).unwrap();
        let data: Vec<u8> = (0..n * w).map(|_| rng.u32() as u8).collect();
        let mut uc = Unicorn::new(Arch::X86, Mode::MODE_32).unwrap();
        uc.mem_map(Q as u64, 0x30000, Prot::ALL).unwrap();
        uc.mem_write(Q as u64, &gen(Q)).unwrap();
        uc.mem_write(CMP as u64, &cmp_code).unwrap();
        uc.mem_write(DRV as u64, &drv).unwrap();
        uc.mem_write(ARR as u64, &data).unwrap();
        uc.reg_write(RegisterX86::ESP, (STK + 0x8000) as u64).unwrap();
        let end = DRV as u64 + drv.len() as u64 - 1;
        uc.emu_start(DRV as u64, end, 0, 50_000_000).unwrap();
        let out = uc.mem_read_as_vec(ARR as u64, (n * w) as usize).unwrap();
        let key = |e: &[u8]| -> i64 {
            match w {
                1 => e[0] as i64,
                2 => u16::from_le_bytes([e[0], e[1]]) as i64,
                _ => i32::from_le_bytes([e[0], e[1], e[2], e[3]]) as i64,
            }
        };
        let mut want: Vec<&[u8]> = data.chunks(w as usize).collect();
        want.sort_by_key(|e| key(e));
        let got: Vec<&[u8]> = out.chunks(w as usize).collect();
        let keys_ok = got.iter().map(|e| key(e)).eq(want.iter().map(|e| key(e)));
        let mut a: Vec<&[u8]> = got.clone();
        let mut b: Vec<&[u8]> = data.chunks(w as usize).collect();
        a.sort();
        b.sort();
        if keys_ok && a == b {
            ok += 1;
        } else {
            println!("case {case}: width {w} count {n}: wrong order");
        }
    }
    println!("qsort: {ok} of {n_cases} arrays sorted correctly");
}


fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(2000);
    let seed: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0x1234_5678);
    let only: Option<&str> = args.get(3).map(|s| s.as_str()).filter(|s| !s.is_empty() && !s.starts_with("--"));
    if args.get(1).map(|s| s.as_str()) == Some("qsort") {
        qsort_check(args.get(2).and_then(|s| s.parse().ok()).unwrap_or(500));
        return;
    }
    if args.get(1).map(|s| s.as_str()) == Some("codes") {
        // the instruction forms the generators produce
        let mut rng = Rng(7);
        let mut set = std::collections::BTreeSet::new();
        for _ in 0..20000 {
            let (case, _) = make_case(&mut rng, GENS, 3);
            let mut d = iced_x86::Decoder::with_ip(32, &case.code, CODE as u64, iced_x86::DecoderOptions::NONE);
            for i in d.iter() {
                set.insert(format!("{:?}", i.code()));
            }
        }
        println!("{}", set.into_iter().collect::<Vec<_>>().join(" "));
        return;
    }
    let gens: Vec<(&'static str, Gen)> = GENS.iter().copied().filter(|(name, _)| only.is_none_or(|o| o.split(',').any(|x| x == *name))).collect();
    let tier2 = args.iter().any(|a| a == "--tier2");
    let brief = args.iter().any(|a| a == "--brief");
    let fixed_len: Option<usize> = args.iter().find_map(|a| a.strip_prefix("--len=")).and_then(|s| s.parse().ok());
    let jit = Jit::new();
    let mut rng = Rng(seed | 1);
    let mut cases = Vec::new();
    for i in 0..n {
        let len = fixed_len.unwrap_or_else(|| 1 + rng.below(6) as usize);
        let (case, names) = make_case(&mut rng, &gens, len);
        cases.push((i, case, names));
    }
    // tier 2: every case's function goes through LLVM (batched per module)
    let mut tier2_results: HashMap<usize, anyhow::Result<State>> = HashMap::new();
    if tier2 {
        let t0 = std::time::Instant::now();
        for batch in cases.chunks(250) {
            for (i, r) in tier2_batch(&jit, batch) {
                tier2_results.insert(i, r);
            }
        }
        println!("tier 2: compiled {} cases with clang -O2 + wasm-ld in {:.1} s", cases.len(), t0.elapsed().as_secs_f64());
    }
    let (mut pass, mut skip) = (0, 0);
    let mut fails: HashMap<String, usize> = HashMap::new();
    let mut shown = 0;
    for (i, case, names) in cases {
        let Some(expect) = run_unicorn(&case) else {
            skip += 1;
            continue;
        };
        let result = if tier2 {
            tier2_results.remove(&i).unwrap_or_else(|| Err(anyhow::anyhow!("not compiled")))
        } else {
            let opts = Options { guest_base: GUEST_BASE, ..Options::default() };
            x86jit::compile_wasm(&Src(&case.code), CODE, &opts).map_err(anyhow::Error::msg).and_then(|(w, _)| jit.run(&case, &w))
        };
        let got = match result {
            Ok(s) => s,
            Err(e) => {
                *fails.entry(names.join("+")).or_default() += 1;
                if shown < 8 {
                    shown += 1;
                    println!("case {i} [{}] ERROR {e:#}", names.join(" "));
                    disasm(&case.code);
                }
                continue;
            }
        };
        // compare (flags via the pushfd image stored at DATA+DATA_SIZE)
        // body without the "pushfd; pop [ebp+disp32]; ret" epilogue (1 + 6 + 1 bytes)
        let Some(defined) = defined_flags(&case.code[..case.code.len() - 8]) else {
            skip += 1;
            continue;
        };
        let fl = |s: &State| u32::from_le_bytes(s.data[DATA_SIZE as usize..DATA_SIZE as usize + 4].try_into().unwrap()) & defined;
        let mut diffs = Vec::new();
        for r in 0..8 {
            if expect.regs[r] != got.regs[r] {
                diffs.push(format!("{}: expected {:08x} got {:08x}", ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"][r], expect.regs[r], got.regs[r]));
            }
        }
        if fl(&expect) != fl(&got) {
            diffs.push(format!("flags (mask {defined:03x}): expected {:03x} got {:03x}", fl(&expect), fl(&got)));
        }
        for (k, (x, y)) in expect.data[..DATA_SIZE as usize].iter().zip(&got.data[..DATA_SIZE as usize]).enumerate() {
            // MXCSR sticky exception flags (bits 0-5) are not modelled
            let m = if k == 0x3F0 { 0xC0 } else { 0xFF };
            if x & m != y & m {
                let q = k & !7;
                let f = |s: &State| f64::from_le_bytes(s.data[q..q + 8].try_into().unwrap());
                diffs.push(format!("data+{k:#x}: expected {x:02x} got {y:02x} (as f64 at +{q:#x}: expected {:e} got {:e})", f(&expect), f(&got)));
                break;
            }
        }
        // memory below the final esp holds dead values (e.g. the pushfd image with undefined flags)
        let sp_lo = (expect.regs[4].min(got.regs[4]).saturating_sub(STACK)) as usize;
        for (k, (x, y)) in expect.stack[sp_lo..].iter().zip(&got.stack[sp_lo..]).enumerate() {
            if x != y {
                diffs.push(format!("stack+{:#x}: expected {x:02x} got {y:02x}", sp_lo + k));
                break;
            }
        }
        if diffs.is_empty() {
            pass += 1;
        } else {
            *fails.entry(names.join("+")).or_default() += 1;
            if brief {
                println!("case {i}: {}  | {}", diffs[0], insns(&case.code));
            } else if shown < 12 {
                shown += 1;
                println!("case {i} [{}] MISMATCH", names.join(" "));
                for d in &diffs {
                    println!("    {d}");
                }
                disasm(&case.code);
            }
        }
    }
    let failed: usize = fails.values().sum();
    println!("\n{pass} passed, {failed} failed, {skip} skipped (Unicorn fault) out of {n}");
    let mut by: HashMap<&str, usize> = HashMap::new();
    for (k, v) in &fails {
        for part in k.split('+') {
            *by.entry(part).or_default() += v;
        }
    }
    let mut v: Vec<_> = by.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    if !v.is_empty() {
        println!("generators involved in failures: {v:?}");
    }
    std::process::exit(if failed == 0 { 0 } else { 1 });
}

/// the interesting instructions of a case (setup stores and the epilogue left out)
fn insns(code: &[u8]) -> String {
    use iced_x86::Formatter;
    let mut f = iced_x86::NasmFormatter::new();
    let d = Decoder::with_ip(32, &code[..code.len() - 8], CODE as u64, DecoderOptions::NONE);
    let mut out = Vec::new();
    for ins in d {
        let mut s = String::new();
        f.format(&ins, &mut s);
        if !(s.starts_with("mov dword [ebp") || s.starts_with("movdqu") || s.starts_with("movq mm") && s.contains("[ebp")) {
            out.push(s);
        }
    }
    out.join("; ")
}

fn disasm(code: &[u8]) {
    use iced_x86::Formatter;
    let mut f = iced_x86::NasmFormatter::new();
    let mut d = Decoder::with_ip(32, code, CODE as u64, DecoderOptions::NONE);
    for ins in &mut d {
        let mut s = String::new();
        f.format(&ins, &mut s);
        println!("      {:05x}  {s}", ins.ip32());
    }
}

/// The C runtime's float-to-integer routines, byte for byte (x86jit lifts
/// calls to them inline): MSVC 2005+ _ftol2_sse with __sse2_available at
/// DATA+0x3E0 (set), and the MSVC 6 _ftol.
/// a call to one of MSVC's 64-bit helpers (_allmul, _alldiv, _allshr, ...):
/// Unicorn runs the CRT code, the JIT its inline intrinsic
fn g_crt64(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    use x86jit::cfg::{unhex, LongOp, LONG_HELPERS};
    let (op, hex) = LONG_HELPERS[r.below(LONG_HELPERS.len() as u32) as usize];
    let mut f = a.create_label();
    let mut done = a.create_label();
    let wide = |r: &mut Rng| -> u64 {
        let v = match r.below(4) {
            0 => r.val() as u64,
            1 => (r.val() as i32) as i64 as u64,
            2 => r.next() >> r.below(64),
            _ => r.next(),
        };
        if r.below(4) == 0 { v.wrapping_neg() } else { v }
    };
    if matches!(op, LongOp::Shl | LongOp::Shr | LongOp::UShr) {
        let x = wide(r);
        a.mov(eax, x as u32)?;
        a.mov(edx, (x >> 32) as u32)?;
        let c = r.pick(&[0u32, 1, 7, 31, 32, 33, 47, 63, 64, 65, 100, 255]);
        a.mov(ecx, r.u32() & 0xFFFF_FF00 | c)?;
    } else {
        let (x, mut d) = (wide(r), wide(r));
        if d == 0 {
            d = 3;
        }
        a.push(((d >> 32) as u32) as i32)?;
        a.push((d as u32) as i32)?;
        a.push(((x >> 32) as u32) as i32)?;
        a.push((x as u32) as i32)?;
    }
    a.call(f)?;
    // registers the helper leaves undefined, then flags (undefined after a call)
    if matches!(op, LongOp::Div | LongOp::UDiv | LongOp::Rem | LongOp::URem) {
        a.mov(ecx, 0)?;
    }
    a.add(ecx, 0)?;
    a.jmp(done)?;
    a.set_label(&mut f)?;
    a.db(&unhex(hex))?;
    a.set_label(&mut done)?;
    a.nop()
}

fn g_ftol(a: &mut CodeAssembler, r: &mut Rng) -> Result<(), IcedError> {
    let mut f = a.create_label();
    let mut done = a.create_label();
    let sse = r.below(2) == 0;
    a.mov(dword_ptr(ebp + 0x3E0), 1)?;
    a.fld(fpu_m64(r))?;
    a.call(f)?;
    // flags after a call are undefined in C code; define them all
    a.add(ecx, 0)?;
    a.mov(dword_ptr(ebp + 0x3E4), eax)?;
    a.mov(dword_ptr(ebp + 0x3E8), edx)?;
    a.jmp(done)?;
    a.set_label(&mut f)?;
    let body: &[u8] = if sse {
        let flag = (DATA + 0x3E0).to_le_bytes();
        &[
            0x83, 0x3D, flag[0], flag[1], flag[2], flag[3], 0x00, 0x74, 0x13, 0x55, 0x8B, 0xEC, 0x83, 0xEC, 0x08, 0x83, 0xE4, 0xF8, 0xDD, 0x1C, 0x24, 0xF2,
            0x0F, 0x2C, 0x04, 0x24, 0xC9, 0xC3, 0xCC,
        ]
    } else {
        &[
            0x55, 0x8B, 0xEC, 0x83, 0xC4, 0xF4, 0x9B, 0xD9, 0x7D, 0xFE, 0x9B, 0x66, 0x8B, 0x45, 0xFE, 0x80, 0xCC, 0x0C, 0x66, 0x89, 0x45, 0xFC, 0xD9, 0x6D,
            0xFC, 0xDF, 0x7D, 0xF4, 0xD9, 0x6D, 0xFE, 0x8B, 0x45, 0xF4, 0x8B, 0x55, 0xF8, 0xC9, 0xC3,
        ]
    };
    a.db(&body.to_vec())?;
    a.set_label(&mut done)?;
    a.nop()
}
