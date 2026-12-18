//! C printf formatting (MSVCRT semantics) over a guest va_list.

use crate::process::Emu;

fn cstr_bytes(e: &Emu, mut p: u32, max: Option<usize>) -> Vec<u8> {
    let mut v = Vec::new();
    if p == 0 {
        return b"(null)".to_vec();
    }
    while max.is_none_or(|m| v.len() < m) {
        let b = e.g.u8(p);
        if b == 0 {
            break;
        }
        v.push(b);
        p += 1;
    }
    v
}

fn wstr_bytes(e: &Emu, mut p: u32, max: Option<usize>) -> Vec<u8> {
    let mut v = Vec::new();
    if p == 0 {
        return b"(null)".to_vec();
    }
    while max.is_none_or(|m| v.len() < m) {
        let c = e.g.u16(p);
        if c == 0 {
            break;
        }
        v.push(if c < 0x100 { c as u8 } else { b'?' });
        p += 2;
    }
    v
}

/// C-style exponent form: d.ddde+XX
fn fmt_exp(v: f64, prec: usize, upper: bool, alt: bool) -> String {
    let s = format!("{:.*e}", prec, v);
    let (m, ex) = s.split_once('e').unwrap_or((&s, "0"));
    let ex: i32 = ex.parse().unwrap_or(0);
    let mut m = m.to_string();
    if alt && prec == 0 {
        m.push('.');
    }
    // MSVCRT (before the UCRT) prints three exponent digits
    format!("{m}{}{}{:03}", if upper { 'E' } else { 'e' }, if ex < 0 { '-' } else { '+' }, ex.abs())
}

fn strip_zeros(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let (m, ex) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    };
    let m = m.trim_end_matches('0').trim_end_matches('.');
    format!("{m}{ex}")
}

fn fmt_float(v: f64, conv: u8, prec: Option<usize>, alt: bool) -> String {
    if v.is_nan() {
        return "1.#QNAN0".into();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-1.#INF00".into() } else { "1.#INF00".into() };
    }
    let upper = conv.is_ascii_uppercase();
    match conv.to_ascii_lowercase() {
        b'f' => {
            let p = prec.unwrap_or(6);
            let mut s = format!("{:.*}", p, v);
            if alt && p == 0 {
                s.push('.');
            }
            s
        }
        b'e' => fmt_exp(v, prec.unwrap_or(6), upper, alt),
        _ => {
            // %g: precision = significant digits
            let p = match prec {
                Some(0) => 1,
                Some(p) => p,
                None => 6,
            };
            if v == 0.0 {
                return if alt { format!("{:.*}", p - 1, 0.0) } else { "0".into() };
            }
            let e = format!("{:.*e}", p - 1, v);
            let x: i32 = e.split_once('e').map_or(0, |(_, x)| x.parse().unwrap_or(0));
            let s = if x < -4 || x >= p as i32 { fmt_exp(v, p - 1, upper, alt) } else { format!("{:.*}", (p as i32 - 1 - x).max(0) as usize, v) };
            if alt { s } else { strip_zeros(&s) }
        }
    }
}

/// Format "fmt" (a guest C string) with arguments starting at "args".
pub fn format(e: &Emu, fmt_ptr: u32, mut args: u32) -> Vec<u8> {
    let fmt = cstr_bytes(e, fmt_ptr, None);
    let mut out = Vec::new();
    let mut i = 0;
    let mut next = |n: u32| {
        let a = args;
        args += n;
        a
    };
    while i < fmt.len() {
        let c = fmt[i];
        i += 1;
        if c != b'%' {
            out.push(c);
            continue;
        }
        let (mut left, mut plus, mut space, mut alt, mut zero) = (false, false, false, false, false);
        while i < fmt.len() {
            match fmt[i] {
                b'-' => left = true,
                b'+' => plus = true,
                b' ' => space = true,
                b'#' => alt = true,
                b'0' => zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut width = 0usize;
        if i < fmt.len() && fmt[i] == b'*' {
            let w = e.g.u32(next(4)) as i32;
            if w < 0 {
                left = true;
            }
            width = w.unsigned_abs() as usize;
            i += 1;
        } else {
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                width = width * 10 + (fmt[i] - b'0') as usize;
                i += 1;
            }
        }
        let mut prec = None;
        if i < fmt.len() && fmt[i] == b'.' {
            i += 1;
            if i < fmt.len() && fmt[i] == b'*' {
                let p = e.g.u32(next(4)) as i32;
                prec = (p >= 0).then_some(p as usize);
                i += 1;
            } else {
                let mut p = 0;
                while i < fmt.len() && fmt[i].is_ascii_digit() {
                    p = p * 10 + (fmt[i] - b'0') as usize;
                    i += 1;
                }
                prec = Some(p);
            }
        }
        // length modifiers
        let (mut wide64, mut short, mut long) = (false, false, false);
        loop {
            if fmt[i..].starts_with(b"I64") {
                wide64 = true;
                i += 3;
            } else if fmt[i..].starts_with(b"I32") {
                i += 3;
            } else if fmt[i..].starts_with(b"ll") {
                wide64 = true;
                i += 2;
            } else if i < fmt.len() && (fmt[i] == b'l' || fmt[i] == b'w') {
                long = true;
                i += 1;
            } else if i < fmt.len() && fmt[i] == b'h' {
                short = true;
                i += 1;
            } else if i < fmt.len() && (fmt[i] == b'L' || fmt[i] == b'q' || fmt[i] == b'z' || fmt[i] == b't' || fmt[i] == b'j') {
                i += 1;
            } else {
                break;
            }
        }
        let Some(&conv) = fmt.get(i) else { break };
        i += 1;
        let mut sign = Vec::new();
        let body: Vec<u8> = match conv {
            b'%' => {
                out.push(b'%');
                continue;
            }
            b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => {
                let raw: u64 = if wide64 {
                    let a = next(8);
                    e.g.u32(a) as u64 | (e.g.u32(a + 4) as u64) << 32
                } else {
                    e.g.u32(next(4)) as u64
                };
                let signed = matches!(conv, b'd' | b'i');
                let (neg, mag) = if signed {
                    let v = if wide64 {
                        raw as i64
                    } else if short {
                        raw as u16 as i16 as i64
                    } else {
                        raw as u32 as i32 as i64
                    };
                    (v < 0, v.unsigned_abs())
                } else {
                    (false, if short { raw & 0xFFFF } else { raw })
                };
                if neg {
                    sign.push(b'-');
                } else if signed && plus {
                    sign.push(b'+');
                } else if signed && space {
                    sign.push(b' ');
                }
                let mut s = match conv {
                    b'x' => format!("{mag:x}"),
                    b'X' => format!("{mag:X}"),
                    b'o' => format!("{mag:o}"),
                    _ => mag.to_string(),
                };
                if let Some(p) = prec {
                    if p == 0 && mag == 0 {
                        s.clear();
                    }
                    while s.len() < p {
                        s.insert(0, '0');
                    }
                }
                if alt && mag != 0 {
                    match conv {
                        b'x' => sign.extend_from_slice(b"0x"),
                        b'X' => sign.extend_from_slice(b"0X"),
                        b'o' if !s.starts_with('0') => s.insert(0, '0'),
                        _ => {}
                    }
                }
                if prec.is_some() {
                    zero = false;
                }
                s.into_bytes()
            }
            b'p' => {
                let v = e.g.u32(next(4));
                format!("{v:08X}").into_bytes()
            }
            b'c' | b'C' => {
                let v = e.g.u32(next(4));
                let wide = if conv == b'C' { !short } else { long };
                vec![if wide && v > 0xFF { b'?' } else { v as u8 }]
            }
            b's' | b'S' => {
                let p = e.g.u32(next(4));
                // narrow printf: %s/%hs narrow, %S/%ls wide
                let wide = if conv == b'S' { !short } else { long };
                if wide {
                    wstr_bytes(e, p, prec)
                } else {
                    cstr_bytes(e, p, prec)
                }
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
                let v = e.g.f64(next(8));
                if v.is_sign_negative() && !v.is_nan() {
                    sign.push(b'-');
                } else if plus {
                    sign.push(b'+');
                } else if space {
                    sign.push(b' ');
                }
                fmt_float(v.abs(), if conv == b'a' || conv == b'A' { b'e' } else { conv }, prec, alt).into_bytes()
            }
            b'n' => {
                let p = e.g.u32(next(4));
                if p != 0 {
                    e.g.w32(p, out.len() as u32);
                }
                continue;
            }
            other => vec![b'%', other],
        };
        let len = sign.len() + body.len();
        let pad = width.saturating_sub(len);
        if left {
            out.extend_from_slice(&sign);
            out.extend_from_slice(&body);
            out.extend(std::iter::repeat_n(b' ', pad));
        } else if zero && !matches!(conv, b's' | b'S' | b'c' | b'C') {
            out.extend_from_slice(&sign);
            out.extend(std::iter::repeat_n(b'0', pad));
            out.extend_from_slice(&body);
        } else {
            out.extend(std::iter::repeat_n(b' ', pad));
            out.extend_from_slice(&sign);
            out.extend_from_slice(&body);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::fmt_float;
    #[test]
    fn floats_follow_msvcrt() {
        assert_eq!(fmt_float(1.5, b'f', None, false), "1.500000");
        assert_eq!(fmt_float(1234.5, b'e', Some(2), false), "1.23e+003");
        assert_eq!(fmt_float(0.0001, b'g', None, false), "0.0001");
        assert_eq!(fmt_float(0.00001, b'g', None, false), "1e-005");
        assert_eq!(fmt_float(123456.0, b'g', None, false), "123456");
        assert_eq!(fmt_float(1234567.0, b'g', None, false), "1.23457e+006");
        assert_eq!(fmt_float(2.5, b'g', None, false), "2.5");
        assert_eq!(fmt_float(100.0, b'g', Some(2), false), "1e+002");
        assert_eq!(fmt_float(0.0, b'g', None, false), "0");
    }
}
