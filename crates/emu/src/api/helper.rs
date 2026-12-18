//! Runtime helpers called from generated code ("helper" import).

use x86jit::abi::{self, helper as h};

use crate::process::with;

fn fpu(cpu: u32) -> Fpu {
    Fpu { cpu }
}

struct Fpu {
    cpu: u32,
}

impl Fpu {
    fn top(&self) -> u32 {
        unsafe { *((self.cpu + abi::FPU_TOP) as usize as *const u32) & 7 }
    }
    fn set_top(&self, t: u32) {
        unsafe { *((self.cpu + abi::FPU_TOP) as usize as *mut u32) = t & 7 }
    }
    fn addr(&self, i: u32) -> usize {
        (self.cpu + abi::FPU_ST + 8 * ((self.top() + i) & 7)) as usize
    }
    fn st(&self, i: u32) -> f64 {
        unsafe { *(self.addr(i) as *const f64) }
    }
    fn set(&self, i: u32, v: f64) {
        unsafe { *(self.addr(i) as *mut f64) = v }
    }
    fn push(&self, v: f64) {
        self.set_top(self.top().wrapping_sub(1));
        self.set(0, v);
    }
    fn pop(&self) {
        self.set_top(self.top() + 1);
    }
    fn sw(&self) -> u32 {
        unsafe { *((self.cpu + abi::FPU_SW) as usize as *const u32) }
    }
    fn set_sw(&self, v: u32) {
        unsafe { *((self.cpu + abi::FPU_SW) as usize as *mut u32) = v }
    }
    fn u32(&self, off: u32) -> u32 {
        unsafe { *((self.cpu + off) as usize as *const u32) }
    }
}

pub fn helper(cpu: u32, id: i32, a: u32, b: u32) -> u32 {
    let f = fpu(cpu);
    match id {
        // cpuid: id CPUID + 100*k returns register k (eax, ebx, ecx, edx)
        x if x % 100 == h::CPUID && x < 400 => {
            let k = x / 100;
            let leaf = a;
            let regs: [u32; 4] = match leaf {
                0 => [1, u32::from_le_bytes(*b"Genu"), u32::from_le_bytes(*b"ntel"), u32::from_le_bytes(*b"ineI")],
                // family 6 model 3; FPU, TSC, CX8, CMOV.  No MMX/SSE: games take their x87 paths.
                1 => [0x0000_0633, 0, 0, 0x0000_8111],
                _ => [0, 0, 0, 0],
            };
            let _ = b;
            regs[k as usize]
        }
        h::RDTSC => {
            let t = with(|e| e.host.now_ms()) * 1.0e6;
            let v = t as u64;
            if a == 0 { v as u32 } else { (v >> 32) as u32 }
        }
        // fsin/fcos/fsincos/fptan: C2 = 1 (operand unchanged) when |x| >= 2^63,
        // else C2 = 0.  The CRT tests C2 right after these instructions and runs
        // an fprem1 range reduction when it is set, so it must not stay stale.
        h::FSIN | h::FCOS | h::FSINCOS | h::FPTAN => {
            let x = f.st(0);
            if !(x.abs() < 9.223_372_036_854_775_808e18) && x.is_finite() {
                f.set_sw(f.sw() | 0x0400);
                return 0;
            }
            f.set_sw(f.sw() & !0x0400);
            match id {
                h::FSIN => f.set(0, x.sin()),
                h::FCOS => f.set(0, x.cos()),
                h::FSINCOS => {
                    f.set(0, x.sin());
                    f.push(x.cos());
                }
                _ => {
                    f.set(0, x.tan());
                    f.push(1.0);
                }
            }
            0
        }
        h::FPATAN => {
            let r = f.st(1).atan2(f.st(0));
            f.pop();
            f.set(0, r);
            0
        }
        h::FYL2X => {
            let r = f.st(1) * f.st(0).log2();
            f.pop();
            f.set(0, r);
            0
        }
        h::FYL2XP1 => {
            let r = f.st(1) * (f.st(0) + 1.0).log2();
            f.pop();
            f.set(0, r);
            0
        }
        h::F2XM1 => {
            f.set(0, f.st(0).exp2() - 1.0);
            0
        }
        h::FSCALE => {
            f.set(0, f.st(0) * 2f64.powf(f.st(1).trunc()));
            0
        }
        h::FPREM | h::FPREM1 => {
            let (x, y) = (f.st(0), f.st(1));
            let r = if id == h::FPREM { x % y } else { x - (x / y).round_ties_even() * y };
            f.set(0, r);
            f.set_sw(f.sw() & !0x0400); // C2 = 0: reduction complete
            0
        }
        h::FXTRACT => {
            let x = f.st(0);
            if x == 0.0 {
                f.set(0, f64::NEG_INFINITY);
                f.push(x);
            } else {
                let e = x.abs().log2().floor();
                f.set(0, e);
                f.push(x / 2f64.powf(e));
            }
            0
        }
        h::FNSTENV | h::FNSAVE => {
            with(|e| {
                let cw = f.u32(abi::FPU_CW);
                let sw = (f.sw() & !0x3800) | (f.top() << 11);
                e.g.w32(a, cw | 0xFFFF_0000);
                e.g.w32(a + 4, sw | 0xFFFF_0000);
                e.g.w32(a + 8, 0xFFFF_FFFF);
                for k in 3..7 {
                    e.g.w32(a + 4 * k, 0);
                }
                if id == h::FNSAVE {
                    for i in 0..8u32 {
                        let (m, se) = to_f80(f.st(i));
                        e.g.w64(a + 28 + 10 * i, m);
                        e.g.w16(a + 28 + 10 * i + 8, se);
                    }
                }
            });
            if id == h::FNSAVE {
                unsafe { *((cpu + abi::FPU_CW) as usize as *mut u32) = 0x37F };
                f.set_sw(0);
                f.set_top(0);
            }
            0
        }
        h::FLDENV | h::FRSTOR => {
            with(|e| {
                let cw = e.g.u32(a) & 0xFFFF;
                let sw = e.g.u32(a + 4) & 0xFFFF;
                unsafe { *((cpu + abi::FPU_CW) as usize as *mut u32) = cw };
                f.set_sw(sw & !0x3800);
                f.set_top((sw >> 11) & 7);
                if id == h::FRSTOR {
                    for i in 0..8u32 {
                        let m = u64::from_le_bytes(e.g.slice(a + 28 + 10 * i, 8).try_into().unwrap());
                        let se = e.g.u16(a + 28 + 10 * i + 8);
                        f.set(i, from_f80(m, se));
                    }
                }
            });
            0
        }
        h::DIV_ERROR => with(|e| {
            e.stop(format!("integer divide error at {a:#010x}"));
            abi::PROCESS_EXIT
        }),
        h::INT => with(|e| {
            e.stop(format!("int {b} at {a:#010x}"));
            abi::PROCESS_EXIT
        }),
        h::UNIMPLEMENTED => with(|e| {
            let mut bytes = [0u8; 8];
            if a < crate::mem::GUEST_SIZE - 8 {
                e.g.read(a, &mut bytes);
            }
            e.stop(format!("unimplemented instruction at {a:#010x}: {bytes:02x?}"));
            abi::PROCESS_EXIT
        }),
        h::TRACE => with(|e| {
            let n = e.trace_ring.len();
            if n >= 4096 {
                e.trace_ring.remove(0);
            }
            let regs: Vec<u32> = (0..8).map(|r| e.cpu_reg(cpu, r)).collect();
            e.trace_ring.push((a, regs));
            0
        }),
        h::SMC => with(|e| {
            let end = if b == 0 { a + 4 } else { b };
            e.smc_write(a, end) as u32
        }),
        h::TIER_UP => with(|e| {
            e.request_tier2(a);
            0
        }),
        other => with(|e| {
            e.stop(format!("unknown helper {other}"));
            abi::PROCESS_EXIT
        }),
    }
}

pub fn to_f80(v: f64) -> (u64, u16) {
    let bits = v.to_bits();
    let sign = ((bits >> 63) as u16) << 15;
    let exp = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1 << 52) - 1);
    if exp == 0 && frac == 0 {
        return (0, sign);
    }
    if exp == 0x7FF {
        return ((1 << 63) | (frac << 11), sign | 0x7FFF);
    }
    ((1 << 63) | (frac << 11), sign | (exp - 1023 + 16383) as u16)
}

pub fn from_f80(m: u64, se: u16) -> f64 {
    let sign = if se & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = (se & 0x7FFF) as i32;
    if exp == 0 && m == 0 {
        return 0.0 * sign;
    }
    if exp == 0x7FFF {
        return if m << 1 == 0 { f64::INFINITY * sign } else { f64::NAN };
    }
    sign * (m as f64) * 2f64.powi(exp - 16383 - 63)
}
