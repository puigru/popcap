//! ADVAPI32.dll: an in-memory registry persisted through the host.

use super::{set_last_error, Object, Registry, Ret};
use crate::process::Emu;

const A: &str = "ADVAPI32.DLL";
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_MORE_DATA: u32 = 234;

fn root_name(h: u32) -> Option<&'static str> {
    Some(match h {
        0x8000_0000 => "HKEY_CLASSES_ROOT",
        0x8000_0001 => "HKEY_CURRENT_USER",
        0x8000_0002 => "HKEY_LOCAL_MACHINE",
        0x8000_0003 => "HKEY_USERS",
        _ => return None,
    })
}

fn key_path(e: &mut Emu, h: u32) -> Option<String> {
    if let Some(r) = root_name(h) {
        return Some(r.to_string());
    }
    match e.objects.get(h) {
        Some(Object::RegKey(p)) => Some(p.clone()),
        _ => None,
    }
}

/// String argument in the A (cp1252) or W (UTF-16) flavour of an API.
fn s(e: &Emu, p: u32, wide: bool) -> String {
    if p == 0 {
        String::new()
    } else if wide {
        e.g.wstr(p)
    } else {
        e.g.cstr(p)
    }
}

const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const REG_MULTI_SZ: u32 = 7;

fn is_string(ty: u32) -> bool {
    matches!(ty, REG_SZ | REG_EXPAND_SZ | REG_MULTI_SZ)
}

/// Values are stored in the A form (8-bit strings); W calls convert.
fn to_wide(data: &[u8]) -> Vec<u8> {
    data.iter().flat_map(|&b| [b, 0]).collect()
}
fn from_wide(data: &[u8]) -> Vec<u8> {
    data.chunks(2).map(|c| {
        let u = u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]);
        if u < 256 { u as u8 } else { b'?' }
    }).collect()
}

fn open(e: &mut Emu, parent: u32, sub: u32, out: u32, create: bool, wide: bool) -> Ret {
    let Some(base) = key_path(e, parent) else { return Ret::V(6) };
    let sub = s(e, sub, wide);
    let path = if sub.is_empty() { base } else { format!("{base}\\{}", sub.trim_matches('\\')) };
    let k = path.to_lowercase();
    if !e.registry.contains_key(&k) {
        if !create {
            return Ret::V(ERROR_FILE_NOT_FOUND);
        }
        e.registry.insert(k.clone(), Default::default());
    }
    let h = e.objects.add(Object::RegKey(k));
    if out != 0 {
        e.g.w32(out, h);
    }
    Ret::V(0)
}

pub fn persist(e: &mut Emu) {
    let mut s = Vec::new();
    for (k, vals) in &e.registry {
        for (name, (ty, data)) in vals {
            s.extend_from_slice(format!("{k}\t{name}\t{ty}\t").as_bytes());
            for b in data {
                s.extend_from_slice(format!("{b:02x}").as_bytes());
            }
            s.push(b'\n');
        }
        if vals.is_empty() {
            s.extend_from_slice(format!("{k}\n").as_bytes());
        }
    }
    e.host.persist("registry.tsv", &s);
}

pub fn load(e: &mut Emu, text: &str) {
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let entry = e.registry.entry(f[0].to_string()).or_default();
        if f.len() == 4 {
            let data = (0..f[3].len() / 2).map(|i| u8::from_str_radix(&f[3][2 * i..2 * i + 2], 16).unwrap_or(0)).collect();
            entry.insert(f[1].to_string(), (f[2].parse().unwrap_or(3), data));
        }
    }
    clear_crash_markers(e);
}

/// PopCap games set HKCU\Software\PopCap\<game>\InProgress at start and clear
/// it when they exit, and treat a set marker as a crash in the previous
/// session: they then turn off 3D and hi-res. In the browser a session ends
/// when the tab closes, without a clean exit, so the marker is cleared when the
/// saved registry is restored. Saved 3D test results that failed only because
/// older runtimes had no Direct3D 9 are dropped, so the games test again.
fn clear_crash_markers(e: &mut Emu) {
    for (k, vals) in e.registry.iter_mut() {
        if k.starts_with("hkey_current_user\\software\\popcap\\") {
            if let Some((_, data)) = vals.get_mut("inprogress") {
                data.iter_mut().for_each(|b| *b = 0);
            }
        }
    }
    e.registry.retain(|k, vals| {
        !(k.starts_with("hkey_current_user\\software\\popcap\\")
            && k.ends_with("\\test3d")
            && vals.get("failurereason").is_some_and(|(_, d)| d.starts_with(b"Direct3D 8 and 9 unavailable")))
    });
}

fn query_value(e: &mut Emu, a: &super::Args, wide: bool) -> Ret {
    let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
    let name = s(e, a.get(1), wide);
    let found = e.registry.get(&k.to_lowercase()).and_then(|v| v.get(&name.to_lowercase())).cloned();
    if e.trace_api.contains("regv") {
        e.log(&format!("RegQueryValueEx({k}\\{name}) -> {:?}", found.as_ref().map(|(t, d)| (t, d.len()))));
    }
    let Some((ty, data)) = found else {
        return Ret::V(ERROR_FILE_NOT_FOUND);
    };
    let data = if wide && is_string(ty) { to_wide(&data) } else { data };
    // RegQueryValueEx(key, name, reserved, lpType, lpData, lpcbData)
    if a.get(3) != 0 {
        e.g.w32(a.get(3), ty);
    }
    let (buf, size_p) = (a.get(4), a.get(5));
    if size_p != 0 {
        let cap = e.g.u32(size_p);
        e.g.w32(size_p, data.len() as u32);
        if buf != 0 {
            if cap < data.len() as u32 {
                return Ret::V(ERROR_MORE_DATA);
            }
            e.g.write(buf, &data);
        }
    }
    Ret::V(0)
}

fn set_value(e: &mut Emu, a: &super::Args, wide: bool) -> Ret {
    let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
    let name = s(e, a.get(1), wide).to_lowercase();
    let ty = a.get(3);
    let raw = e.g.slice(a.get(4), a.get(5) as usize).to_vec();
    let data = if wide && is_string(ty) { from_wide(&raw) } else { raw };
    e.registry.entry(k.to_lowercase()).or_default().insert(name, (ty, data));
    persist(e);
    Ret::V(0)
}

fn delete_value(e: &mut Emu, a: &super::Args, wide: bool) -> Ret {
    let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
    let name = s(e, a.get(1), wide).to_lowercase();
    let found = e.registry.get_mut(&k.to_lowercase()).and_then(|v| v.remove(&name)).is_some();
    persist(e);
    if !found {
        set_last_error(e, ERROR_FILE_NOT_FOUND);
    }
    Ret::V(if found { 0 } else { ERROR_FILE_NOT_FOUND })
}

fn delete_key(e: &mut Emu, a: &super::Args, wide: bool) -> Ret {
    let Some(base) = key_path(e, a.get(0)) else { return Ret::V(6) };
    let sub = s(e, a.get(1), wide);
    let k = format!("{base}\\{}", sub.trim_matches('\\')).to_lowercase();
    let n = e.registry.len();
    e.registry.retain(|key, _| key != &k && !key.starts_with(&format!("{k}\\")));
    if e.registry.len() == n {
        return Ret::V(ERROR_FILE_NOT_FOUND);
    }
    persist(e);
    Ret::V(0)
}

/// Direct subkey names of a key (registry keys are stored flat by full path).
fn subkeys(e: &Emu, k: &str) -> Vec<String> {
    let prefix = format!("{}\\", k.to_lowercase());
    let mut out: Vec<String> = e
        .registry
        .keys()
        .filter_map(|key| key.strip_prefix(&prefix))
        .map(|rest| rest.split('\\').next().unwrap_or("").to_string())
        .collect();
    out.dedup();
    out
}

const ERROR_NO_MORE_ITEMS: u32 = 259;

fn put_name(e: &Emu, buf: u32, cap_chars: u32, name: &str, wide: bool) -> bool {
    if (name.len() as u32) >= cap_chars {
        return false;
    }
    if wide {
        e.g.put_wstr(buf, name, cap_chars);
    } else {
        e.g.put_cstr(buf, name, cap_chars);
    }
    true
}

/// RegEnumKey(hkey, index, name, cch) and RegEnumKeyEx(hkey, index, name, &cch, ...)
fn enum_key(e: &mut Emu, a: &super::Args, wide: bool, ex: bool) -> Ret {
    let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
    let keys = subkeys(e, &k);
    let Some(name) = keys.get(a.get(1) as usize).cloned() else { return Ret::V(ERROR_NO_MORE_ITEMS) };
    let cap = if ex { e.g.u32(a.get(3)) } else { a.get(3) };
    if !put_name(e, a.get(2), cap, &name, wide) {
        return Ret::V(ERROR_MORE_DATA);
    }
    if ex {
        e.g.w32(a.get(3), name.len() as u32);
    }
    Ret::V(0)
}

/// RegEnumValue(hkey, index, name, &cch, reserved, &type, data, &cb)
fn enum_value(e: &mut Emu, a: &super::Args, wide: bool) -> Ret {
    let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
    let Some((name, (ty, data))) = e.registry.get(&k.to_lowercase()).and_then(|v| v.iter().nth(a.get(1) as usize)).map(|(n, v)| (n.clone(), v.clone())) else {
        return Ret::V(ERROR_NO_MORE_ITEMS);
    };
    let cap = e.g.u32(a.get(3));
    if !put_name(e, a.get(2), cap, &name, wide) {
        return Ret::V(ERROR_MORE_DATA);
    }
    e.g.w32(a.get(3), name.len() as u32);
    if a.get(5) != 0 {
        e.g.w32(a.get(5), ty);
    }
    let data = if wide && is_string(ty) { to_wide(&data) } else { data };
    if a.get(7) != 0 {
        let cap = e.g.u32(a.get(7));
        e.g.w32(a.get(7), data.len() as u32);
        if a.get(6) != 0 {
            if cap < data.len() as u32 {
                return Ret::V(ERROR_MORE_DATA);
            }
            e.g.write(a.get(6), &data);
        }
    }
    Ret::V(0)
}

pub fn register(r: &mut Registry) {
    for (suffix, wide) in [("A", false), ("W", true)] {
        let name = |n: &str| format!("{n}{suffix}");
        macro_rules! reg {
            ($n:expr, $args:expr, $f:expr) => {
                if wide {
                    r.sync(A, &name($n), $args, |e, a| ($f)(e, a, true));
                } else {
                    r.sync(A, &name($n), $args, |e, a| ($f)(e, a, false));
                }
            };
        }
        reg!("RegOpenKeyEx", 5, |e: &mut Emu, a: &super::Args, w| open(e, a.get(0), a.get(1), a.get(4), false, w));
        reg!("RegOpenKey", 3, |e: &mut Emu, a: &super::Args, w| open(e, a.get(0), a.get(1), a.get(2), false, w));
        reg!("RegCreateKeyEx", 9, |e: &mut Emu, a: &super::Args, w| {
            let r = open(e, a.get(0), a.get(1), a.get(7), true, w);
            if a.get(8) != 0 {
                e.g.w32(a.get(8), 2);
            }
            r
        });
        reg!("RegCreateKey", 3, |e: &mut Emu, a: &super::Args, w| open(e, a.get(0), a.get(1), a.get(2), true, w));
        reg!("RegQueryValueEx", 6, query_value);
        reg!("RegSetValueEx", 6, set_value);
        reg!("RegDeleteValue", 2, delete_value);
        reg!("RegDeleteKey", 2, delete_key);
        reg!("RegEnumKey", 4, |e: &mut Emu, a: &super::Args, w| enum_key(e, a, w, false));
        reg!("RegEnumKeyEx", 8, |e: &mut Emu, a: &super::Args, w| enum_key(e, a, w, true));
        reg!("RegEnumValue", 8, enum_value);
    }
    r.sync(A, "RegCloseKey", 1, |e, a| {
        e.objects.remove(a.get(0));
        Ret::V(0)
    });
    r.sync(A, "RegFlushKey", 1, |_, _| Ret::V(0));
    register_security(r);
}

/// Security descriptors: games (PopCap's save-folder code among them) grant
/// "Everyone" access to their data files. The virtual file system has no
/// permissions, so the structures are built faithfully in guest memory (the
/// caller frees them with FreeSid / LocalFree) and applying them succeeds.
fn register_security(r: &mut Registry) {
    // AllocateAndInitializeSid(authority, count, sub0..sub7, out)
    r.sync(A, "AllocateAndInitializeSid", 11, |e, a| {
        let count = a.get(1).min(8);
        let Some(sid) = e.heap.alloc(&e.g, &mut e.vm, 8 + 4 * count, true) else {
            set_last_error(e, 8);
            return Ret::V(0);
        };
        let mut auth = [0u8; 6];
        e.g.read(a.get(0), &mut auth);
        e.g.w8(sid, 1);
        e.g.w8(sid + 1, count as u8);
        e.g.write(sid + 2, &auth);
        for i in 0..count {
            e.g.w32(sid + 8 + 4 * i, a.get(2 + i as usize));
        }
        e.g.w32(a.get(10), sid);
        Ret::V(1)
    });
    r.sync(A, "FreeSid", 1, |e, a| {
        e.heap.free(a.get(0));
        Ret::V(0)
    });
    r.sync(A, "GetLengthSid", 1, |e, a| Ret::V(8 + 4 * e.g.u8(a.get(0) + 1) as u32));
    r.sync(A, "IsValidSid", 1, |e, a| Ret::V((a.get(0) != 0 && e.g.u8(a.get(0)) == 1 && e.g.u8(a.get(0) + 1) <= 15) as u32));
    // InitializeSecurityDescriptor(sd, revision): SECURITY_DESCRIPTOR is 20 bytes
    r.sync(A, "InitializeSecurityDescriptor", 2, |e, a| {
        e.g.fill(a.get(0), 20, 0);
        e.g.w8(a.get(0), a.get(1) as u8);
        Ret::V(1)
    });
    // SetSecurityDescriptorDacl(sd, present, acl, defaulted)
    r.sync(A, "SetSecurityDescriptorDacl", 4, |e, a| {
        let sd = a.get(0);
        let mut control = e.g.u16(sd + 2) & !(0x4 | 0x8);
        if a.get(1) != 0 {
            control |= 0x4 | if a.get(3) != 0 { 0x8 } else { 0 };
        }
        e.g.w16(sd + 2, control);
        e.g.w32(sd + 16, if a.get(1) != 0 { a.get(2) } else { 0 });
        Ret::V(1)
    });
    // InitializeAcl(acl, size, revision) / AddAccessAllowedAce(acl, rev, mask, sid)
    r.sync(A, "InitializeAcl", 3, |e, a| {
        write_acl(e, a.get(0), a.get(1) as u16, a.get(2) as u8);
        Ret::V(1)
    });
    r.sync(A, "AddAccessAllowedAce", 4, |_, _| Ret::V(1));
    // SetEntriesInAcl(count, entries, old, out): an empty ACL in LocalAlloc memory
    for name in ["SetEntriesInAclA", "SetEntriesInAclW"] {
        r.sync(A, name, 4, |e, a| {
            let Some(acl) = e.heap.alloc(&e.g, &mut e.vm, 8, true) else {
                return Ret::V(8);
            };
            write_acl(e, acl, 8, 2);
            e.g.w32(a.get(3), acl);
            Ret::V(0)
        });
    }
    for name in ["SetFileSecurityA", "SetFileSecurityW"] {
        r.sync(A, name, 3, |_, _| Ret::V(1));
    }
    for name in ["SetNamedSecurityInfoA", "SetNamedSecurityInfoW"] {
        r.sync(A, name, 7, |_, _| Ret::V(0));
    }
}

fn write_acl(e: &Emu, acl: u32, size: u16, revision: u8) {
    e.g.w8(acl, revision);
    e.g.w8(acl + 1, 0);
    e.g.w16(acl + 2, size);
    e.g.w32(acl + 4, 0);
}
