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

fn open(e: &mut Emu, parent: u32, sub: u32, out: u32, create: bool) -> Ret {
    let Some(base) = key_path(e, parent) else { return Ret::V(6) };
    let sub = e.g.cstr(sub);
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
}

pub fn register(r: &mut Registry) {
    r.sync(A, "RegOpenKeyExA", 5, |e, a| open(e, a.get(0), a.get(1), a.get(4), false));
    r.sync(A, "RegOpenKeyA", 3, |e, a| open(e, a.get(0), a.get(1), a.get(2), false));
    r.sync(A, "RegCreateKeyExA", 9, |e, a| {
        let r = open(e, a.get(0), a.get(1), a.get(7), true);
        if a.get(8) != 0 {
            e.g.w32(a.get(8), 2);
        }
        r
    });
    r.sync(A, "RegCreateKeyA", 3, |e, a| open(e, a.get(0), a.get(1), a.get(2), true));
    r.sync(A, "RegCloseKey", 1, |e, a| {
        e.objects.remove(a.get(0));
        Ret::V(0)
    });
    r.sync(A, "RegQueryValueExA", 6, |e, a| {
        let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
        let name = e.g.cstr(a.get(1));
        let Some((ty, data)) = e.registry.get(&k.to_lowercase()).and_then(|v| v.get(&name.to_lowercase())).cloned() else {
            return Ret::V(ERROR_FILE_NOT_FOUND);
        };
        if a.get(2) != 0 {
            e.g.w32(a.get(2), ty);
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
    });
    r.sync(A, "RegSetValueExA", 6, |e, a| {
        let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
        let name = e.g.cstr(a.get(1)).to_lowercase();
        let data = e.g.slice(a.get(4), a.get(5) as usize).to_vec();
        e.registry.entry(k.to_lowercase()).or_default().insert(name, (a.get(3), data));
        persist(e);
        Ret::V(0)
    });
    r.sync(A, "RegDeleteValueA", 2, |e, a| {
        let Some(k) = key_path(e, a.get(0)) else { return Ret::V(6) };
        let name = e.g.cstr(a.get(1)).to_lowercase();
        let found = e.registry.get_mut(&k.to_lowercase()).and_then(|v| v.remove(&name)).is_some();
        persist(e);
        if !found {
            set_last_error(e, ERROR_FILE_NOT_FOUND);
        }
        Ret::V(if found { 0 } else { ERROR_FILE_NOT_FOUND })
    });
    r.sync(A, "RegDeleteKeyA", 2, |_, _| Ret::V(0));
}
