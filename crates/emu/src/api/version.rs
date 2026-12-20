//! VERSION.DLL: file version resources read straight from PE files in the VFS.

use super::{set_last_error, Registry, Ret};
use crate::process::Emu;

const V: &str = "VERSION.DLL";
const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
const ERROR_FILE_NOT_FOUND: u32 = 2;

fn u16_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?) as u32)
}
fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

/// The first RT_VERSION resource of a PE image (file layout).
pub fn version_resource(d: &[u8]) -> Option<Vec<u8>> {
    let nt = u32_at(d, 0x3C)? as usize;
    if u32_at(d, nt)? != 0x4550 {
        return None;
    }
    let nsec = u16_at(d, nt + 6)? as usize;
    let opt = nt + 24;
    let opt_size = u16_at(d, nt + 20)? as usize;
    let rsrc_rva = u32_at(d, opt + 96 + 8 * 2)?;
    if rsrc_rva == 0 {
        return None;
    }
    let to_off = |rva: u32| -> Option<usize> {
        (0..nsec).find_map(|i| {
            let s = opt + opt_size + 40 * i;
            let (vsize, va, raw, ptr) = (u32_at(d, s + 8)?, u32_at(d, s + 12)?, u32_at(d, s + 16)?, u32_at(d, s + 20)?);
            (rva >= va && rva < va + vsize.max(raw)).then(|| (ptr + rva - va) as usize)
        })
    };
    let root = to_off(rsrc_rva)?;
    // first entry of a directory, or the one with id "want"
    let entry = |dir: usize, want: Option<u32>| -> Option<u32> {
        let n = u16_at(d, dir + 12)? + u16_at(d, dir + 14)?;
        (0..n as usize).find_map(|i| {
            let e = dir + 16 + 8 * i;
            let id = u32_at(d, e)?;
            want.is_none_or(|w| id == w).then(|| u32_at(d, e + 4)).flatten()
        })
    };
    let t = entry(root, Some(16))?;
    let n = entry(root + (t & 0x7FFF_FFFF) as usize, None)?;
    let l = entry(root + (n & 0x7FFF_FFFF) as usize, None)?;
    let leaf = root + (l & 0x7FFF_FFFF) as usize;
    let (rva, size) = (u32_at(d, leaf)?, u32_at(d, leaf + 4)?);
    let o = to_off(rva)?;
    d.get(o..o + size as usize).map(|s| s.to_vec())
}

fn file_bytes(e: &Emu, path: &str) -> Option<Vec<u8>> {
    let key = e.vfs.file_key(path);
    if let Some(d) = e.vfs.data(&key) {
        return Some(d.to_vec());
    }
    e.vfs.read_module_file(path).map(|(_, d)| d)
}

fn info_size(e: &mut Emu, path: &str, handle: u32) -> Ret {
    if handle != 0 {
        e.g.w32(handle, 0);
    }
    let Some(d) = file_bytes(e, path) else {
        set_last_error(e, ERROR_FILE_NOT_FOUND);
        return Ret::V(0);
    };
    match version_resource(&d) {
        // room for the ANSI copies VerQueryValueA hands out
        Some(v) => Ret::V(v.len() as u32 * 2),
        None => {
            set_last_error(e, ERROR_RESOURCE_TYPE_NOT_FOUND);
            Ret::V(0)
        }
    }
}

fn info(e: &mut Emu, path: &str, len: u32, buf: u32) -> Ret {
    let Some(v) = file_bytes(e, path).and_then(|d| version_resource(&d)) else {
        set_last_error(e, ERROR_RESOURCE_TYPE_NOT_FOUND);
        return Ret::V(0);
    };
    let n = v.len().min(len as usize);
    e.g.write(buf, &v[..n]);
    Ret::V(1)
}

/// Walk the VS_VERSIONINFO tree at "block" along "sub" (e.g.
/// "\StringFileInfo\040904b0\ProductVersion").  Returns (value address,
/// wValueLength, wType).
fn query(e: &Emu, block: u32, sub: &str) -> Option<(u32, u32, u32)> {
    let align = |x: u32| (x + 3) & !3;
    let mut node = block;
    for part in sub.split('\\').filter(|p| !p.is_empty()) {
        let len = e.g.u16(node) as u32;
        let key_end = {
            let mut k = node + 6;
            while e.g.u16(k) != 0 {
                k += 2;
            }
            k + 2
        };
        let mut child = align(align(key_end) + value_bytes(e, node));
        let end = node + len;
        let mut found = None;
        while child + 6 < end {
            let clen = e.g.u16(child) as u32;
            if clen == 0 {
                break;
            }
            if e.g.wstr(child + 6).eq_ignore_ascii_case(part) {
                found = Some(child);
                break;
            }
            child = align(child + clen);
        }
        node = found?;
    }
    let mut k = node + 6;
    while e.g.u16(k) != 0 {
        k += 2;
    }
    Some((align(k + 2), e.g.u16(node + 2) as u32, e.g.u16(node + 4) as u32))
}

/// Size in bytes of a node's value (text values count characters).
fn value_bytes(e: &Emu, node: u32) -> u32 {
    let (vl, ty) = (e.g.u16(node + 2) as u32, e.g.u16(node + 4) as u32);
    if ty == 1 { vl * 2 } else { vl }
}

fn query_value(e: &mut Emu, block: u32, sub: &str, out_ptr: u32, out_len: u32, ansi: bool) -> Ret {
    let Some((v, vl, ty)) = query(e, block, sub) else {
        return Ret::V(0);
    };
    let (p, n) = if ty == 1 && ansi {
        // VerQueryValueA: an ANSI copy of the text
        let s = e.g.wstr(v);
        let key = format!("ver:{block:x}:{sub}");
        let p = match e.string_cache.get(&key) {
            Some(&p) => p,
            None => {
                let p = e.alloc_cstr(&s);
                e.string_cache.insert(key, p);
                p
            }
        };
        (p, s.chars().count() as u32 + 1)
    } else {
        (v, vl)
    };
    if out_ptr != 0 {
        e.g.w32(out_ptr, p);
    }
    if out_len != 0 {
        e.g.w32(out_len, n);
    }
    Ret::V(1)
}

pub fn register(r: &mut Registry) {
    r.sync(V, "GetFileVersionInfoSizeA", 2, |e, a| {
        let p = e.g.cstr(a.get(0));
        info_size(e, &p, a.get(1))
    });
    r.sync(V, "GetFileVersionInfoSizeW", 2, |e, a| {
        let p = e.g.wstr(a.get(0));
        info_size(e, &p, a.get(1))
    });
    r.sync(V, "GetFileVersionInfoA", 4, |e, a| {
        let p = e.g.cstr(a.get(0));
        info(e, &p, a.get(2), a.get(3))
    });
    r.sync(V, "GetFileVersionInfoW", 4, |e, a| {
        let p = e.g.wstr(a.get(0));
        info(e, &p, a.get(2), a.get(3))
    });
    r.sync(V, "VerQueryValueA", 4, |e, a| {
        let s = e.g.cstr(a.get(1));
        query_value(e, a.get(0), &s, a.get(2), a.get(3), true)
    });
    r.sync(V, "VerQueryValueW", 4, |e, a| {
        let s = e.g.wstr(a.get(1));
        query_value(e, a.get(0), &s, a.get(2), a.get(3), false)
    });
}
