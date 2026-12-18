//! MSVCRT.dll (dynamically linked C runtime used by bass.dll).
//! cdecl functions; doubles are returned in ST0 (Ret::F64).

use super::{boxed, call_guest, Args, Registry, Ret};
use crate::process::{with, Emu};

const C: &str = "MSVCRT.DLL";

fn cmp_ci(a: &[u8], b: &[u8], n: usize) -> i32 {
    for i in 0..n {
        let (x, y) = (a.get(i).copied().unwrap_or(0).to_ascii_lowercase(), b.get(i).copied().unwrap_or(0).to_ascii_lowercase());
        if x != y {
            return x as i32 - y as i32;
        }
        if x == 0 {
            return 0;
        }
    }
    0
}

fn bytes0(e: &Emu, p: u32) -> Vec<u8> {
    let mut v: Vec<u8> = e.g.cstr(p).chars().map(|c| c as u8).collect();
    v.push(0);
    v
}

pub fn register(r: &mut Registry) {
    register_more(r);
    r.cdecl(C, "malloc", |e, a| Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(0), false).unwrap_or(0)));
    r.cdecl(C, "calloc", |e, a| Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(0).wrapping_mul(a.get(1)), true).unwrap_or(0)));
    r.cdecl(C, "free", |e, a| {
        if a.get(0) != 0 {
            e.heap.free(a.get(0));
        }
        Ret::V(0)
    });
    r.cdecl(C, "realloc", |e, a| {
        if a.get(0) == 0 {
            return Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(1), false).unwrap_or(0));
        }
        Ret::V(e.heap.realloc(&e.g, &mut e.vm, a.get(0), a.get(1), false).unwrap_or(0))
    });
    r.cdecl(C, "memmove", |e, a| {
        let v = e.g.slice(a.get(1), a.get(2) as usize).to_vec();
        e.g.write(a.get(0), &v);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "memcpy", |e, a| {
        let v = e.g.slice(a.get(1), a.get(2) as usize).to_vec();
        e.g.write(a.get(0), &v);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "memset", |e, a| {
        e.g.fill(a.get(0), a.get(2), a.get(1) as u8);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "memchr", |e, a| {
        let s = e.g.slice(a.get(0), a.get(2) as usize);
        Ret::V(s.iter().position(|&c| c == a.get(1) as u8).map_or(0, |i| a.get(0) + i as u32))
    });
    r.cdecl(C, "strchr", |e, a| {
        let s = bytes0(e, a.get(0));
        Ret::V(s.iter().position(|&c| c == a.get(1) as u8).map_or(0, |i| a.get(0) + i as u32))
    });
    r.cdecl(C, "strrchr", |e, a| {
        let s = bytes0(e, a.get(0));
        Ret::V(s.iter().rposition(|&c| c == a.get(1) as u8).map_or(0, |i| a.get(0) + i as u32))
    });
    r.cdecl(C, "strstr", |e, a| {
        let h = e.g.cstr(a.get(0));
        let n = e.g.cstr(a.get(1));
        Ret::V(h.find(&n).map_or(0, |i| a.get(0) + i as u32))
    });
    r.cdecl(C, "strlen", |e, a| Ret::V(e.g.cstr(a.get(0)).len() as u32));
    r.cdecl(C, "_strdup", |e, a| {
        let s = e.g.cstr(a.get(0));
        Ret::V(e.alloc_cstr(&s))
    });
    r.cdecl(C, "_wcsdup", |e, a| {
        let s = e.g.wstr(a.get(0));
        let n = s.encode_utf16().count() as u32 + 1;
        let p = e.alloc(2 * n);
        e.g.put_wstr(p, &s, n);
        Ret::V(p)
    });
    r.cdecl(C, "_stricmp", |e, a| {
        let (x, y) = (bytes0(e, a.get(0)), bytes0(e, a.get(1)));
        Ret::V(cmp_ci(&x, &y, x.len().max(y.len())) as u32)
    });
    r.cdecl(C, "_strnicmp", |e, a| {
        let (x, y) = (bytes0(e, a.get(0)), bytes0(e, a.get(1)));
        Ret::V(cmp_ci(&x, &y, a.get(2) as usize) as u32)
    });
    r.cdecl(C, "strtoul", |e, a| {
        let s = e.g.cstr(a.get(0));
        let base = a.get(2);
        let t = s.trim_start();
        let skipped = (s.len() - t.len()) as u32;
        let (radix, body, pre) = match base {
            0 if t.starts_with("0x") || t.starts_with("0X") => (16, &t[2..], 2),
            0 if t.starts_with('0') && t.len() > 1 => (8, &t[1..], 1),
            0 => (10, t, 0),
            16 if t.starts_with("0x") || t.starts_with("0X") => (16, &t[2..], 2),
            b => (b, t, 0),
        };
        let digits: String = body.chars().take_while(|c| c.is_digit(radix)).collect();
        let v = u64::from_str_radix(&digits, radix).unwrap_or(0).min(u32::MAX as u64) as u32;
        if a.get(1) != 0 {
            e.g.w32(a.get(1), a.get(0) + skipped + pre + digits.len() as u32);
        }
        Ret::V(v)
    });
    r.cdecl(C, "sprintf", |e, a| {
        let s = format_c(e, a.get(1), a.addr(2));
        e.g.put_cstr(a.get(0), &s, s.len() as u32 + 1);
        Ret::V(s.len() as u32)
    });
    r.cdecl(C, "rand", |e, _| {
        e.rand_state = e.rand_state.wrapping_mul(214_013).wrapping_add(2_531_011);
        Ret::V((e.rand_state >> 16) & 0x7FFF)
    });
    r.cdecl(C, "srand", |e, a| {
        e.rand_state = a.get(0);
        Ret::V(0)
    });
    r.cdecl(C, "floor", |e, a| Ret::F64(arg_f64(e, a, 0).floor()));
    r.cdecl(C, "ceil", |e, a| Ret::F64(arg_f64(e, a, 0).ceil()));
    r.cdecl(C, "ldexp", |e, a| Ret::F64(arg_f64(e, a, 0) * 2f64.powi(a.i(2))));
    r.cdecl(C, "sqrt", |e, a| Ret::F64(arg_f64(e, a, 0).sqrt()));
    // x87 register calling convention: operands in ST0 (and ST1)
    r.cdecl(C, "_ftol", |e, _| {
        let v = fpu_pop(e);
        let i = v.trunc();
        let r = if i.is_finite() && i.abs() < 9.2e18 { i as i64 } else { i64::MIN };
        Ret::V64(r as u64)
    });
    r.cdecl(C, "_CIpow", |e, _| {
        let y = fpu_pop(e);
        let x = fpu_pop(e);
        Ret::F64(x.powf(y))
    });
    r.cdecl(C, "_CIexp", |e, _| {
        let x = fpu_pop(e);
        Ret::F64(x.exp())
    });
    r.cdecl(C, "_CIsqrt", |e, _| {
        let x = fpu_pop(e);
        Ret::F64(x.sqrt())
    });
    r.cdecl(C, "_CIsin", |e, _| {
        let x = fpu_pop(e);
        Ret::F64(x.sin())
    });
    r.cdecl(C, "_CIcos", |e, _| {
        let x = fpu_pop(e);
        Ret::F64(x.cos())
    });
    r.cdecl(C, "_CIlog", |e, _| {
        let x = fpu_pop(e);
        Ret::F64(x.ln())
    });
    r.cdecl(C, "_CIlog10", |e, _| {
        let x = fpu_pop(e);
        Ret::F64(x.log10())
    });
    r.cdecl(C, "_CIatan2", |e, _| {
        let x = fpu_pop(e);
        let y = fpu_pop(e);
        Ret::F64(y.atan2(x))
    });
    r.cdecl(C, "_beginthread", |e, a| {
        let tid = super::kernel32::create_thread(e, a.get(0), a.get(2), a.get(1).max(0x10_0000), false, false);
        Ret::V(e.objects.add(super::Object::Thread(tid)))
    });
    r.cdecl(C, "_beginthreadex", |e, a| {
        let tid = super::kernel32::create_thread(e, a.get(2), a.get(3), a.get(1).max(0x10_0000), a.get(4) & 4 != 0, false);
        if a.get(5) != 0 {
            e.g.w32(a.get(5), tid);
        }
        Ret::V(e.objects.add(super::Object::Thread(tid)))
    });
    r.cdecl(C, "_endthread", |e, _| {
        e.signal_gen += 1;
        e.thread().exited = Some(0);
        Ret::Stop(x86jit::abi::THREAD_EXIT)
    });
    r.cdecl(C, "_endthreadex", |e, a| {
        e.signal_gen += 1;
        e.thread().exited = Some(a.get(0));
        Ret::Stop(x86jit::abi::THREAD_EXIT)
    });
    r.async_cdecl(C, "_initterm", |a| {
        boxed(async move {
            let (mut p, end) = (a.get(0), a.get(1));
            while p < end {
                let f = with(|e| e.g.u32(p));
                if f != 0 {
                    call_guest(f, vec![]).await;
                }
                p += 4;
            }
            Ret::V(0)
        })
    });
    r.async_cdecl(C, "qsort", |a| boxed(qsort(a)));
    r.cdecl(C, "_adjust_fdiv", |_, _| Ret::V(0)); // data import, see Emu::data_import
}

fn arg_f64(e: &Emu, a: &Args, i: usize) -> f64 {
    e.g.f64(a.addr(i))
}

/// The rest of the commonly used C runtime (older bass.dll builds resolve
/// these by name at load time).
fn register_more(r: &mut Registry) {
    r.cdecl(C, "memcmp", |e, a| {
        let n = a.get(2) as usize;
        let (x, y) = (e.g.slice(a.get(0), n).to_vec(), e.g.slice(a.get(1), n));
        Ret::V(x.as_slice().cmp(y) as i32 as u32)
    });
    r.cdecl(C, "strcmp", |e, a| {
        let (x, y) = (bytes0(e, a.get(0)), bytes0(e, a.get(1)));
        Ret::V(x.cmp(&y) as i32 as u32)
    });
    r.cdecl(C, "strncmp", |e, a| {
        let n = a.get(2) as usize;
        let (x, y) = (bytes0(e, a.get(0)), bytes0(e, a.get(1)));
        let (x, y) = (&x[..x.len().min(n)], &y[..y.len().min(n)]);
        Ret::V(x.cmp(y) as i32 as u32)
    });
    r.cdecl(C, "strcpy", |e, a| {
        let s = bytes0(e, a.get(1));
        e.g.write(a.get(0), &s);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "strncpy", |e, a| {
        let n = a.get(2) as usize;
        let mut s = bytes0(e, a.get(1));
        s.resize(n, 0);
        e.g.write(a.get(0), &s[..n]);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "strcat", |e, a| {
        let d = e.g.cstr(a.get(0)).len() as u32;
        let s = bytes0(e, a.get(1));
        e.g.write(a.get(0) + d, &s);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "_strlwr", |e, a| {
        let s: Vec<u8> = bytes0(e, a.get(0)).iter().map(|c| c.to_ascii_lowercase()).collect();
        e.g.write(a.get(0), &s);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "_strupr", |e, a| {
        let s: Vec<u8> = bytes0(e, a.get(0)).iter().map(|c| c.to_ascii_uppercase()).collect();
        e.g.write(a.get(0), &s);
        Ret::V(a.get(0))
    });
    r.cdecl(C, "tolower", |_, a| Ret::V((a.get(0) as u8).to_ascii_lowercase() as u32 | (a.get(0) & !0xFF)));
    r.cdecl(C, "toupper", |_, a| Ret::V((a.get(0) as u8).to_ascii_uppercase() as u32 | (a.get(0) & !0xFF)));
    r.cdecl(C, "isdigit", |_, a| Ret::V((a.get(0) < 128 && (a.get(0) as u8).is_ascii_digit()) as u32 * 4));
    r.cdecl(C, "isspace", |_, a| Ret::V((a.get(0) < 128 && (a.get(0) as u8 == b' ' || (9..=13).contains(&a.get(0)))) as u32 * 8));
    r.cdecl(C, "isalpha", |_, a| Ret::V((a.get(0) < 128 && (a.get(0) as u8).is_ascii_alphabetic()) as u32 * 0x103));
    r.cdecl(C, "abs", |_, a| Ret::V(a.i(0).wrapping_abs() as u32));
    r.cdecl(C, "labs", |_, a| Ret::V(a.i(0).wrapping_abs() as u32));
    r.cdecl(C, "atoi", |e, a| {
        let s = e.g.cstr(a.get(0));
        let t = s.trim_start();
        let end = t.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+')))).map_or(t.len(), |(i, _)| i);
        Ret::V(t[..end].parse::<i64>().unwrap_or(0) as i32 as u32)
    });
    r.cdecl(C, "atol", |e, a| {
        let s = e.g.cstr(a.get(0));
        let t = s.trim_start();
        let end = t.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+')))).map_or(t.len(), |(i, _)| i);
        Ret::V(t[..end].parse::<i64>().unwrap_or(0) as i32 as u32)
    });
    r.cdecl(C, "atof", |e, a| {
        let s = e.g.cstr(a.get(0));
        let t = s.trim_start();
        let end = t.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || ((i == 0 || t[..i].ends_with(['e', 'E'])) && (c == '-' || c == '+')))).map_or(t.len(), |(i, _)| i);
        Ret::F64(t[..end].parse::<f64>().unwrap_or(0.0))
    });
    // x87 control word: (new & mask) | (old & ~mask); the MSVC "abstract" bits
    // match the hardware for rounding (RC) and precision (PC) in practice
    // enough for these callers, which set 53-bit precision / round-to-nearest.
    fn control87(e: &mut Emu, a: &Args) -> Ret {
        let cpu = e.thread().cpu;
        let p = (cpu + x86jit::abi::FPU_CW) as usize as *mut u32;
        let old = unsafe { *p } & 0xFFFF;
        let (new, mask) = (a.get(0), a.get(1));
        // abstract -> hardware: RC (0x300 <-> 0xC00), PC (0x30000 <-> 0x300)
        let to_hw = |v: u32| ((v & 0x300) << 2) | ((v >> 16) & 0x3) << 8 | (v & 0x3F ^ 0x3F);
        let from_hw = |v: u32| ((v & 0xC00) >> 2) | (((v >> 8) & 3) << 16) | (v & 0x3F ^ 0x3F);
        let cur = from_hw(old);
        let next = (new & mask) | (cur & !mask);
        unsafe { *p = to_hw(next) | 0x40 };
        Ret::V(next)
    }
    r.cdecl(C, "_control87", control87);
    r.cdecl(C, "_controlfp", control87);
    r.cdecl(C, "_clearfp", |_, _| Ret::V(0));
    r.cdecl(C, "_fpreset", |_, _| Ret::V(0));
    r.cdecl(C, "fabs", |e, a| Ret::F64(arg_f64(e, a, 0).abs()));
    r.cdecl(C, "sin", |e, a| Ret::F64(arg_f64(e, a, 0).sin()));
    r.cdecl(C, "cos", |e, a| Ret::F64(arg_f64(e, a, 0).cos()));
    r.cdecl(C, "tan", |e, a| Ret::F64(arg_f64(e, a, 0).tan()));
    r.cdecl(C, "atan", |e, a| Ret::F64(arg_f64(e, a, 0).atan()));
    r.cdecl(C, "atan2", |e, a| Ret::F64(arg_f64(e, a, 0).atan2(arg_f64(e, a, 2))));
    r.cdecl(C, "exp", |e, a| Ret::F64(arg_f64(e, a, 0).exp()));
    r.cdecl(C, "log", |e, a| Ret::F64(arg_f64(e, a, 0).ln()));
    r.cdecl(C, "log10", |e, a| Ret::F64(arg_f64(e, a, 0).log10()));
    r.cdecl(C, "pow", |e, a| Ret::F64(arg_f64(e, a, 0).powf(arg_f64(e, a, 2))));
    r.cdecl(C, "fmod", |e, a| Ret::F64(arg_f64(e, a, 0) % arg_f64(e, a, 2)));
    r.cdecl(C, "_CItan", |e, _| {
        let v = fpu_pop(e);
        Ret::F64(v.tan())
    });
    r.cdecl(C, "_CIatan", |e, _| {
        let v = fpu_pop(e);
        Ret::F64(v.atan())
    });
    r.cdecl(C, "_CIfmod", |e, _| {
        let y = fpu_pop(e);
        let x = fpu_pop(e);
        Ret::F64(x % y)
    });
    r.cdecl(C, "time", |e, a| {
        let t = (e.host.unix_ms() / 1000.0) as u32;
        if a.get(0) != 0 {
            e.g.w32(a.get(0), t);
        }
        Ret::V(t)
    });
    r.cdecl(C, "clock", |e, _| Ret::V(e.host.now_ms() as u32));
    r.cdecl(C, "_purecall", |e, _| {
        e.stop("pure virtual function call".into());
        Ret::V(0)
    });
    r.cdecl(C, "_errno", |e, _| {
        let tag = "crt:errno".to_string();
        let p = match e.string_cache.get(&tag) {
            Some(&p) => p,
            None => {
                let p = e.alloc(4);
                e.string_cache.insert(tag, p);
                p
            }
        };
        Ret::V(p)
    });
}

pub fn fpu_pop(e: &mut Emu) -> f64 {
    let cpu = e.thread().cpu;
    unsafe {
        let top = *((cpu + x86jit::abi::FPU_TOP) as usize as *const u32) & 7;
        let v = *((cpu + x86jit::abi::FPU_ST + 8 * top) as usize as *const f64);
        *((cpu + x86jit::abi::FPU_TOP) as usize as *mut u32) = (top + 1) & 7;
        v
    }
}

pub fn fpu_push(e: &mut Emu, v: f64) {
    let cpu = e.thread().cpu;
    unsafe {
        let top = (*((cpu + x86jit::abi::FPU_TOP) as usize as *const u32)).wrapping_sub(1) & 7;
        *((cpu + x86jit::abi::FPU_TOP) as usize as *mut u32) = top;
        *((cpu + x86jit::abi::FPU_ST + 8 * top) as usize as *mut f64) = v;
    }
}

async fn qsort(a: Args) -> Ret {
    let (base, n, size, cmp) = (a.get(0), a.get(1), a.get(2), a.get(3));
    // insertion sort through a scratch element (keeps the call count small for small arrays)
    let tmp = with(|e| e.alloc(size.max(4)));
    for i in 1..n {
        with(|e| {
            let v = e.g.slice(base + i * size, size as usize).to_vec();
            e.g.write(tmp, &v);
        });
        let mut j = i;
        while j > 0 {
            let prev = base + (j - 1) * size;
            let c = call_guest(cmp, vec![prev, tmp]).await as i32;
            if c <= 0 {
                break;
            }
            with(|e| {
                let v = e.g.slice(prev, size as usize).to_vec();
                e.g.write(prev + size, &v);
            });
            j -= 1;
        }
        with(|e| {
            let v = e.g.slice(tmp, size as usize).to_vec();
            e.g.write(base + j * size, &v);
        });
    }
    with(|e| e.heap.free(tmp));
    Ret::V(0)
}

/// printf formatting including floating point (%f %g %e).
pub fn format_c(e: &Emu, fmt_ptr: u32, mut args: u32) -> String {
    let fmt = e.g.cstr(fmt_ptr);
    let mut out = String::new();
    let mut it = fmt.chars().peekable();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut spec = String::from("%");
        while let Some(&d) = it.peek() {
            if "-+ #0123456789.*lhI".contains(d) {
                spec.push(d);
                it.next();
            } else {
                break;
            }
        }
        let Some(conv) = it.next() else { break };
        let prec: Option<usize> = spec.split('.').nth(1).and_then(|p| p.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok());
        match conv {
            'f' | 'g' | 'e' | 'G' | 'E' => {
                let v = e.g.f64(args);
                args += 8;
                out.push_str(&match conv {
                    'f' => format!("{:.*}", prec.unwrap_or(6), v),
                    'e' | 'E' => format!("{:.*e}", prec.unwrap_or(6), v),
                    _ => format!("{}", v),
                });
            }
            _ => {
                // integer/string conversions: reuse the user32 formatter for one item
                let one = format!("{spec}{conv}");
                let tmp_fmt = one.clone();
                let mut s = String::new();
                let v = e.g.u32(args);
                args += 4;
                let _ = tmp_fmt;
                s.push_str(&match conv {
                    'd' | 'i' => (v as i32).to_string(),
                    'u' => v.to_string(),
                    'x' => format!("{v:x}"),
                    'X' => format!("{v:X}"),
                    'c' => char::from_u32(v & 0xFF).unwrap_or('?').to_string(),
                    's' => e.g.cstr(v),
                    'p' => format!("{v:08X}"),
                    '%' => {
                        args -= 4;
                        "%".into()
                    }
                    _ => one,
                });
                let width: usize = spec.trim_start_matches('%').trim_start_matches(['-', '0', '+', ' ', '#']).split('.').next().unwrap_or("").parse().unwrap_or(0);
                let pad = width.saturating_sub(s.len());
                if spec.contains('-') {
                    out.push_str(&s);
                    out.extend(std::iter::repeat_n(' ', pad));
                } else {
                    let fillc = if spec[1..].starts_with('0') { '0' } else { ' ' };
                    out.extend(std::iter::repeat_n(fillc, pad));
                    out.push_str(&s);
                }
            }
        }
    }
    out
}
