//! MSVCRT stdio and low-level I/O: FILE streams and descriptors over
//! kernel32 file handles (the VFS).  A FILE is a guest _iobuf whose _file
//! field holds the handle; descriptors are the handles themselves, except
//! 0/1/2 for the standard streams.

use super::{Object, Registry, Ret};
use crate::api::kernel32;
use crate::api::printf;
use crate::process::Emu;

const C: &str = "MSVCRT.DLL";
const STD_IN: u32 = 0xFFFF_FFF6;
const STD_OUT: u32 = 0xFFFF_FFF5;
const STD_ERR: u32 = 0xFFFF_FFF4;
const INVALID: u32 = u32::MAX;
const EOF: u32 = u32::MAX;

// _iobuf: 0 _ptr, 4 _cnt, 8 _base, 12 _flag, 16 _file, 20 _charbuf, 24 _bufsiz, 28 _tmpfname
const FILE_SIZE: u32 = 32;
const F_FLAG: u32 = 12;
const F_FILE: u32 = 16;
const IOREAD: u32 = 0x1;
const IOWRT: u32 = 0x2;
const IOEOF: u32 = 0x10;
const IOERR: u32 = 0x20;
const IORW: u32 = 0x80;
// private bits above the CRT's own
const TEXT: u32 = 0x1_0000;
const APPEND: u32 = 0x2_0000;

// ------------------------------------------------------------ handle I/O

fn fd_handle(fd: u32) -> u32 {
    match fd {
        0 => STD_IN,
        1 => STD_OUT,
        2 => STD_ERR,
        h => h,
    }
}

fn file_data_len(e: &Emu, h: u32) -> Option<usize> {
    match e.objects.map.get(&h) {
        Some(Object::File(f)) => Some(e.vfs.data(&f.key).map_or(0, |d| d.len())),
        _ => None,
    }
}

fn pos(e: &Emu, h: u32) -> Option<u64> {
    match e.objects.map.get(&h) {
        Some(Object::File(f)) => Some(f.pos),
        _ => None,
    }
}

fn set_pos(e: &mut Emu, h: u32, p: u64) {
    if let Some(Object::File(f)) = e.objects.map.get_mut(&h) {
        f.pos = p;
    }
}

/// Read up to n bytes; text mode drops the CR of CR LF pairs.
fn h_read(e: &mut Emu, h: u32, n: usize, text: bool) -> Vec<u8> {
    let Some(Object::File(f)) = e.objects.map.get(&h) else { return Vec::new() };
    let (key, start) = (f.key.clone(), f.pos as usize);
    let data = e.vfs.data(&key).map(|d| d.as_slice()).unwrap_or(&[]);
    let mut p = start.min(data.len());
    let mut out = Vec::with_capacity(n.min(data.len() - p));
    while out.len() < n && p < data.len() {
        let b = data[p];
        p += 1;
        if text && b == b'\r' && data.get(p) == Some(&b'\n') {
            continue;
        }
        out.push(b);
    }
    set_pos(e, h, p as u64);
    out
}

fn h_write(e: &mut Emu, h: u32, bytes: &[u8], text: bool, append: bool) -> usize {
    let bytes: Vec<u8> = if text {
        let mut v = Vec::with_capacity(bytes.len());
        for &b in bytes {
            if b == b'\n' {
                v.push(b'\r');
            }
            v.push(b);
        }
        v
    } else {
        bytes.to_vec()
    };
    if h == STD_OUT || h == STD_ERR {
        e.log(&format!("stdout: {}", String::from_utf8_lossy(&bytes).trim_end()));
        return bytes.len();
    }
    let Some(Object::File(f)) = e.objects.map.get(&h) else { return 0 };
    let key = f.key.clone();
    let len = e.vfs.data(&key).map_or(0, |d| d.len());
    let p = if append { len } else { f.pos as usize };
    if let Some(d) = e.vfs.data_mut(&key) {
        if d.len() < p + bytes.len() {
            d.resize(p + bytes.len(), 0);
        }
        d[p..p + bytes.len()].copy_from_slice(&bytes);
    }
    e.vfs.dirty.insert(key);
    set_pos(e, h, (p + bytes.len()) as u64);
    bytes.len()
}

fn h_seek(e: &mut Emu, h: u32, off: i64, origin: u32) -> Option<u64> {
    let len = file_data_len(e, h)? as i64;
    let base = match origin {
        0 => 0,
        1 => pos(e, h)? as i64,
        2 => len,
        _ => return None,
    };
    let p = base + off;
    if p < 0 {
        return None;
    }
    set_pos(e, h, p as u64);
    Some(p as u64)
}

/// Open a file the way the CRT does; returns the handle or INVALID.
/// mode: (read, write, disposition, append)
fn open(e: &mut Emu, path: &str, read: bool, write: bool, disposition: u32) -> u32 {
    let access = if read { 0x8000_0000 } else { 0 } | if write { 0x4000_0000 } else { 0 };
    match kernel32::create_file(e, path, access, disposition) {
        Ret::V(h) => h,
        _ => INVALID,
    }
}

// ----------------------------------------------------------------- FILE

fn new_file(e: &mut Emu, h: u32, flags: u32) -> u32 {
    let f = e.alloc(FILE_SIZE);
    e.g.fill(f, FILE_SIZE, 0);
    e.g.w32(f + F_FLAG, flags);
    e.g.w32(f + F_FILE, h);
    f
}

/// fopen-style mode string -> (read, write, disposition, FILE flags)
fn parse_mode(mode: &str) -> Option<(bool, bool, u32, u32)> {
    let plus = mode.contains('+');
    let text = !mode.contains('b');
    let (read, write, disp, mut flags) = match mode.chars().next()? {
        'r' => (true, plus, 3, if plus { IORW } else { IOREAD }),
        'w' => (plus, true, 2, if plus { IORW } else { IOWRT }),
        'a' => (plus, true, 4, (if plus { IORW } else { IOWRT }) | APPEND),
        _ => return None,
    };
    if text {
        flags |= TEXT;
    }
    Some((read, write, disp, flags))
}

fn fopen(e: &mut Emu, path: &str, mode: &str) -> Ret {
    let Some((read, write, disp, flags)) = parse_mode(mode) else { return Ret::V(0) };
    let h = open(e, path, read, write, disp);
    if h == INVALID {
        set_errno(e, 2);
        return Ret::V(0);
    }
    Ret::V(new_file(e, h, flags))
}

fn set_errno(e: &mut Emu, v: u32) {
    let p = errno_ptr(e);
    e.g.w32(p, v);
}

fn errno_ptr(e: &mut Emu) -> u32 {
    if let Some(&p) = e.string_cache.get("errno") {
        return p;
    }
    let p = e.alloc(4);
    e.string_cache.insert("errno".into(), p);
    p
}

/// The CRT's _iob array (stdin, stdout, stderr).
pub fn iob(e: &mut Emu) -> u32 {
    if let Some(&p) = e.string_cache.get("_iob") {
        return p;
    }
    let p = e.alloc(FILE_SIZE * 3);
    e.g.fill(p, FILE_SIZE * 3, 0);
    for (i, (h, fl)) in [(STD_IN, IOREAD), (STD_OUT, IOWRT), (STD_ERR, IOWRT)].into_iter().enumerate() {
        e.g.w32(p + FILE_SIZE * i as u32 + F_FLAG, fl | TEXT);
        e.g.w32(p + FILE_SIZE * i as u32 + F_FILE, h);
    }
    e.string_cache.insert("_iob".into(), p);
    p
}

fn ff(e: &Emu, f: u32) -> (u32, u32) {
    (e.g.u32(f + F_FILE), e.g.u32(f + F_FLAG))
}

fn set_flag(e: &mut Emu, f: u32, set: u32, clear: u32) {
    let v = e.g.u32(f + F_FLAG);
    e.g.w32(f + F_FLAG, (v | set) & !clear);
}

fn fread(e: &mut Emu, buf: u32, size: u32, count: u32, f: u32) -> Ret {
    let total = size as usize * count as usize;
    if total == 0 || f == 0 {
        return Ret::V(0);
    }
    let (h, fl) = ff(e, f);
    let data = h_read(e, h, total, fl & TEXT != 0);
    e.g.write(buf, &data);
    if data.len() < total {
        set_flag(e, f, IOEOF, 0);
    }
    Ret::V((data.len() / size as usize) as u32)
}

fn fwrite(e: &mut Emu, buf: u32, size: u32, count: u32, f: u32) -> Ret {
    let total = size as usize * count as usize;
    if total == 0 || f == 0 {
        return Ret::V(0);
    }
    let (h, fl) = ff(e, f);
    let bytes = e.g.slice(buf, total).to_vec();
    h_write(e, h, &bytes, fl & TEXT != 0, fl & APPEND != 0);
    Ret::V(count)
}

fn fputs_bytes(e: &mut Emu, f: u32, bytes: &[u8]) -> usize {
    let (h, fl) = ff(e, f);
    h_write(e, h, bytes, fl & TEXT != 0, fl & APPEND != 0);
    bytes.len()
}

fn fgetc(e: &mut Emu, f: u32) -> u32 {
    let (h, fl) = ff(e, f);
    match h_read(e, h, 1, fl & TEXT != 0).first() {
        Some(&b) => b as u32,
        None => {
            set_flag(e, f, IOEOF, 0);
            EOF
        }
    }
}

pub fn register(r: &mut Registry) {
    r.cdecl(C, "fopen", |e, a| {
        let (p, m) = (e.g.cstr(a.get(0)), e.g.cstr(a.get(1)));
        fopen(e, &p, &m)
    });
    r.cdecl(C, "_fsopen", |e, a| {
        let (p, m) = (e.g.cstr(a.get(0)), e.g.cstr(a.get(1)));
        fopen(e, &p, &m)
    });
    r.cdecl(C, "_wfopen", |e, a| {
        let (p, m) = (e.g.wstr(a.get(0)), e.g.wstr(a.get(1)));
        fopen(e, &p, &m)
    });
    r.cdecl(C, "_wfsopen", |e, a| {
        let (p, m) = (e.g.wstr(a.get(0)), e.g.wstr(a.get(1)));
        fopen(e, &p, &m)
    });
    r.cdecl(C, "_fdopen", |e, a| {
        let m = e.g.cstr(a.get(1));
        let Some((_, _, _, flags)) = parse_mode(&m) else { return Ret::V(0) };
        let h = fd_handle(a.get(0));
        Ret::V(new_file(e, h, flags))
    });
    r.cdecl(C, "fclose", |e, a| {
        let f = a.get(0);
        if f == 0 {
            return Ret::V(EOF);
        }
        let (h, _) = ff(e, f);
        if !matches!(h, STD_IN | STD_OUT | STD_ERR) {
            e.objects.map.remove(&h);
            e.heap.free(f);
        }
        Ret::V(0)
    });
    r.cdecl(C, "fread", |e, a| fread(e, a.get(0), a.get(1), a.get(2), a.get(3)));
    r.cdecl(C, "fwrite", |e, a| fwrite(e, a.get(0), a.get(1), a.get(2), a.get(3)));
    r.cdecl(C, "fseek", |e, a| {
        let f = a.get(0);
        let (h, _) = ff(e, f);
        set_flag(e, f, 0, IOEOF);
        Ret::V(if h_seek(e, h, a.i(1) as i64, a.get(2)).is_some() { 0 } else { u32::MAX })
    });
    r.cdecl(C, "_fseeki64", |e, a| {
        let f = a.get(0);
        let (h, _) = ff(e, f);
        set_flag(e, f, 0, IOEOF);
        let off = (a.get(1) as u64 | (a.get(2) as u64) << 32) as i64;
        Ret::V(if h_seek(e, h, off, a.get(3)).is_some() { 0 } else { u32::MAX })
    });
    r.cdecl(C, "ftell", |e, a| {
        let (h, _) = ff(e, a.get(0));
        Ret::V(pos(e, h).map_or(u32::MAX, |p| p as u32))
    });
    r.cdecl(C, "rewind", |e, a| {
        let f = a.get(0);
        let (h, _) = ff(e, f);
        set_flag(e, f, 0, IOEOF | IOERR);
        h_seek(e, h, 0, 0);
        Ret::V(0)
    });
    r.cdecl(C, "fgetpos", |e, a| {
        let (h, _) = ff(e, a.get(0));
        e.g.w64(a.get(1), pos(e, h).unwrap_or(0));
        Ret::V(0)
    });
    r.cdecl(C, "fsetpos", |e, a| {
        let f = a.get(0);
        let (h, _) = ff(e, f);
        let p = e.g.u32(a.get(1)) as i64;
        set_flag(e, f, 0, IOEOF);
        h_seek(e, h, p, 0);
        Ret::V(0)
    });
    r.cdecl(C, "feof", |e, a| Ret::V((ff(e, a.get(0)).1 & IOEOF != 0) as u32));
    r.cdecl(C, "ferror", |e, a| Ret::V((ff(e, a.get(0)).1 & IOERR != 0) as u32));
    r.cdecl(C, "clearerr", |e, a| {
        set_flag(e, a.get(0), 0, IOEOF | IOERR);
        Ret::V(0)
    });
    r.cdecl(C, "fflush", |_, _| Ret::V(0));
    r.cdecl(C, "setvbuf", |_, _| Ret::V(0));
    r.cdecl(C, "setbuf", |_, _| Ret::V(0));
    r.cdecl(C, "_fileno", |e, a| {
        let (h, _) = ff(e, a.get(0));
        Ret::V(match h {
            STD_IN => 0,
            STD_OUT => 1,
            STD_ERR => 2,
            h => h,
        })
    });
    r.cdecl(C, "fgetc", |e, a| Ret::V(fgetc(e, a.get(0))));
    r.cdecl(C, "getc", |e, a| Ret::V(fgetc(e, a.get(0))));
    r.cdecl(C, "_getw", |e, a| {
        let (h, _) = ff(e, a.get(0));
        let d = h_read(e, h, 4, false);
        if d.len() < 4 {
            set_flag(e, a.get(0), IOEOF, 0);
            return Ret::V(EOF);
        }
        Ret::V(u32::from_le_bytes([d[0], d[1], d[2], d[3]]))
    });
    r.cdecl(C, "ungetc", |e, a| {
        let (c, f) = (a.get(0), a.get(1));
        if c == EOF {
            return Ret::V(EOF);
        }
        let (h, _) = ff(e, f);
        if let Some(p) = pos(e, h).filter(|&p| p > 0) {
            set_pos(e, h, p - 1);
        }
        set_flag(e, f, 0, IOEOF);
        Ret::V(c & 0xFF)
    });
    r.cdecl(C, "fgets", |e, a| {
        let (buf, n, f) = (a.get(0), a.i(1), a.get(2));
        if n <= 0 {
            return Ret::V(0);
        }
        let mut line = Vec::new();
        while (line.len() as i32) < n - 1 {
            let c = fgetc(e, f);
            if c == EOF {
                break;
            }
            line.push(c as u8);
            if c == b'\n' as u32 {
                break;
            }
        }
        if line.is_empty() {
            return Ret::V(0);
        }
        line.push(0);
        e.g.write(buf, &line);
        Ret::V(buf)
    });
    r.cdecl(C, "fputc", |e, a| {
        fputs_bytes(e, a.get(1), &[a.get(0) as u8]);
        Ret::V(a.get(0) & 0xFF)
    });
    r.cdecl(C, "putc", |e, a| {
        fputs_bytes(e, a.get(1), &[a.get(0) as u8]);
        Ret::V(a.get(0) & 0xFF)
    });
    r.cdecl(C, "_putw", |e, a| {
        fputs_bytes(e, a.get(1), &a.get(0).to_le_bytes());
        Ret::V(a.get(0))
    });
    r.cdecl(C, "fputs", |e, a| {
        let s: Vec<u8> = e.g.cstr(a.get(0)).chars().map(|c| c as u8).collect();
        fputs_bytes(e, a.get(1), &s);
        Ret::V(0)
    });
    r.cdecl(C, "puts", |e, a| {
        let s = e.g.cstr(a.get(0));
        e.log(&format!("stdout: {s}"));
        Ret::V(0)
    });
    r.cdecl(C, "fprintf", |e, a| {
        let s = printf::format(e, a.get(1), a.addr(2));
        Ret::V(fputs_bytes(e, a.get(0), &s) as u32)
    });
    r.cdecl(C, "vfprintf", |e, a| {
        let s = printf::format(e, a.get(1), a.get(2));
        Ret::V(fputs_bytes(e, a.get(0), &s) as u32)
    });
    r.cdecl(C, "printf", |e, a| {
        let s = printf::format(e, a.get(0), a.addr(1));
        e.log(&format!("stdout: {}", String::from_utf8_lossy(&s).trim_end()));
        Ret::V(s.len() as u32)
    });
    r.cdecl(C, "vprintf", |e, a| {
        let s = printf::format(e, a.get(0), a.get(1));
        e.log(&format!("stdout: {}", String::from_utf8_lossy(&s).trim_end()));
        Ret::V(s.len() as u32)
    });
    r.cdecl(C, "vsprintf", |e, a| {
        let mut s = printf::format(e, a.get(1), a.get(2));
        let n = s.len() as u32;
        s.push(0);
        e.g.write(a.get(0), &s);
        Ret::V(n)
    });
    r.cdecl(C, "_vsnprintf", |e, a| {
        let s = printf::format(e, a.get(2), a.get(3));
        Ret::V(snprintf_out(e, a.get(0), a.get(1), &s))
    });
    r.cdecl(C, "_snprintf", |e, a| {
        let s = printf::format(e, a.get(2), a.addr(3));
        Ret::V(snprintf_out(e, a.get(0), a.get(1), &s))
    });
    r.cdecl(C, "__iob_func", |e, _| Ret::V(iob(e)));
    r.cdecl(C, "_errno", |e, _| Ret::V(errno_ptr(e)));
    r.cdecl(C, "strerror", |e, a| {
        let msg = match a.get(0) {
            0 => "No error",
            2 => "No such file or directory",
            9 => "Bad file descriptor",
            12 => "Not enough space",
            13 => "Permission denied",
            17 => "File exists",
            22 => "Invalid argument",
            _ => "Unknown error",
        };
        let key = format!("strerror:{msg}");
        if let Some(&p) = e.string_cache.get(&key) {
            return Ret::V(p);
        }
        let p = e.alloc_cstr(msg);
        e.string_cache.insert(key, p);
        Ret::V(p)
    });
    // ------------------------------------------------- descriptors (io.h)
    r.cdecl(C, "_open", |e, a| {
        let p = e.g.cstr(a.get(0));
        Ret::V(open_fd(e, &p, a.get(1)))
    });
    r.cdecl(C, "_wopen", |e, a| {
        let p = e.g.wstr(a.get(0));
        Ret::V(open_fd(e, &p, a.get(1)))
    });
    r.cdecl(C, "_sopen", |e, a| {
        let p = e.g.cstr(a.get(0));
        Ret::V(open_fd(e, &p, a.get(1)))
    });
    r.cdecl(C, "_wsopen", |e, a| {
        let p = e.g.wstr(a.get(0));
        Ret::V(open_fd(e, &p, a.get(1)))
    });
    r.cdecl(C, "_close", |e, a| {
        let h = fd_handle(a.get(0));
        Ret::V(if e.objects.map.remove(&h).is_some() { 0 } else { u32::MAX })
    });
    r.cdecl(C, "_read", |e, a| {
        let h = fd_handle(a.get(0));
        let d = h_read(e, h, a.get(2) as usize, false);
        e.g.write(a.get(1), &d);
        Ret::V(d.len() as u32)
    });
    r.cdecl(C, "_write", |e, a| {
        let h = fd_handle(a.get(0));
        let bytes = e.g.slice(a.get(1), a.get(2) as usize).to_vec();
        Ret::V(h_write(e, h, &bytes, false, false) as u32)
    });
    r.cdecl(C, "_lseek", |e, a| {
        let h = fd_handle(a.get(0));
        Ret::V(h_seek(e, h, a.i(1) as i64, a.get(2)).map_or(u32::MAX, |p| p as u32))
    });
    r.cdecl(C, "_lseeki64", |e, a| {
        let h = fd_handle(a.get(0));
        let off = (a.get(1) as u64 | (a.get(2) as u64) << 32) as i64;
        match h_seek(e, h, off, a.get(3)) {
            Some(p) => Ret::V64(p),
            None => Ret::V64(u64::MAX),
        }
    });
    r.cdecl(C, "_tell", |e, a| Ret::V(pos(e, fd_handle(a.get(0))).map_or(u32::MAX, |p| p as u32)));
    r.cdecl(C, "_filelength", |e, a| Ret::V(file_data_len(e, fd_handle(a.get(0))).map_or(u32::MAX, |n| n as u32)));
    r.cdecl(C, "_eof", |e, a| {
        let h = fd_handle(a.get(0));
        Ret::V(match (pos(e, h), file_data_len(e, h)) {
            (Some(p), Some(n)) => (p as usize >= n) as u32,
            _ => u32::MAX,
        })
    });
    r.cdecl(C, "_chsize", |e, a| {
        let h = fd_handle(a.get(0));
        let Some(Object::File(f)) = e.objects.map.get(&h) else { return Ret::V(u32::MAX) };
        let key = f.key.clone();
        if let Some(d) = e.vfs.data_mut(&key) {
            d.resize(a.get(1) as usize, 0);
        }
        e.vfs.dirty.insert(key);
        Ret::V(0)
    });
    r.cdecl(C, "_get_osfhandle", |_, a| Ret::V(fd_handle(a.get(0))));
    r.cdecl(C, "_open_osfhandle", |_, a| Ret::V(a.get(0)));
    r.cdecl(C, "_access", |e, a| {
        let p = e.g.cstr(a.get(0));
        Ret::V(if e.vfs.exists_file(&p) || e.vfs.exists_dir(&p) { 0 } else { u32::MAX })
    });
    r.cdecl(C, "_waccess", |e, a| {
        let p = e.g.wstr(a.get(0));
        Ret::V(if e.vfs.exists_file(&p) || e.vfs.exists_dir(&p) { 0 } else { u32::MAX })
    });
}

/// MSVC _snprintf: no terminator and -1 when the output does not fit.
fn snprintf_out(e: &mut Emu, buf: u32, n: u32, s: &[u8]) -> u32 {
    let n = n as usize;
    if s.len() < n {
        e.g.write(buf, s);
        e.g.w8(buf + s.len() as u32, 0);
        s.len() as u32
    } else {
        e.g.write(buf, &s[..n]);
        if s.len() == n {
            n as u32
        } else {
            u32::MAX
        }
    }
}

/// _open flags: _O_WRONLY 1, _O_RDWR 2, _O_APPEND 8, _O_CREAT 0x100, _O_TRUNC 0x200, _O_EXCL 0x400
fn open_fd(e: &mut Emu, path: &str, oflag: u32) -> u32 {
    let (read, write) = match oflag & 3 {
        0 => (true, false),
        1 => (false, true),
        _ => (true, true),
    };
    let disp = match (oflag & 0x100 != 0, oflag & 0x200 != 0, oflag & 0x400 != 0) {
        (true, _, true) => 1,
        (true, true, _) => 2,
        (true, false, _) => 4,
        (false, true, _) => 5,
        _ => 3,
    };
    let h = open(e, path, read, write, disp);
    if h == INVALID {
        set_errno(e, 2);
    }
    h
}
