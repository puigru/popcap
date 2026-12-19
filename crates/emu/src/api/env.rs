//! KERNEL32 process environment (Get/SetEnvironmentVariable, the
//! environment block, %VAR% expansion).  SDL keeps settings such as
//! SDL_VIDEODRIVER here.

use std::collections::BTreeMap;

use super::{set_last_error, Registry, Ret};
use crate::process::Emu;

const K: &str = "KERNEL32.DLL";
const ERROR_ENVVAR_NOT_FOUND: u32 = 203;

/// name (upper case) -> (name as set, value)
pub type Env = BTreeMap<String, (String, String)>;

pub fn default_env() -> Env {
    let mut m = Env::new();
    for (k, v) in [
        ("ALLUSERSPROFILE", "C:\\Documents and Settings\\All Users"),
        ("APPDATA", "C:\\Documents and Settings\\Player\\Application Data"),
        ("COMPUTERNAME", "POPCAP"),
        ("ComSpec", "C:\\WINDOWS\\system32\\cmd.exe"),
        ("HOMEDRIVE", "C:"),
        ("HOMEPATH", "\\Documents and Settings\\Player"),
        ("NUMBER_OF_PROCESSORS", "1"),
        ("OS", "Windows_NT"),
        ("PATH", "C:\\WINDOWS\\system32;C:\\WINDOWS"),
        ("PROCESSOR_ARCHITECTURE", "x86"),
        ("ProgramFiles", "C:\\Program Files"),
        ("SystemDrive", "C:"),
        ("SystemRoot", "C:\\WINDOWS"),
        ("TEMP", "C:\\WINDOWS\\Temp"),
        ("TMP", "C:\\WINDOWS\\Temp"),
        ("USERNAME", "Player"),
        ("USERPROFILE", "C:\\Documents and Settings\\Player"),
        ("windir", "C:\\WINDOWS"),
    ] {
        m.insert(k.to_uppercase(), (k.to_string(), v.to_string()));
    }
    m
}

fn get(e: &Emu, name: &str) -> Option<String> {
    e.env.get(&name.to_uppercase()).map(|(_, v)| v.clone())
}

fn set(e: &mut Emu, name: &str, value: Option<String>) {
    if e.trace_api.contains("env") {
        e.log(&format!("SetEnvironmentVariable({name}, {value:?})"));
    }
    match value {
        Some(v) => {
            e.env.insert(name.to_uppercase(), (name.to_string(), v));
        }
        None => {
            e.env.remove(&name.to_uppercase());
        }
    }
}

/// Replace %NAME% with its value (unknown names are kept).
pub fn expand(e: &Emu, s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) => {
                let name = &after[..j];
                match get(e, name) {
                    Some(v) if !name.is_empty() => out.push_str(&v),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[j + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// "NAME=value\0...\0\0" with names sorted case-insensitively.
fn block(e: &Emu) -> String {
    let mut s = String::new();
    for (name, v) in e.env.values() {
        s.push_str(&format!("{name}={v}\0"));
    }
    s.push('\0');
    s
}

fn get_var(e: &mut Emu, name: String, buf: u32, size: u32, wide: bool) -> Ret {
    let Some(v) = get(e, &name) else {
        set_last_error(e, ERROR_ENVVAR_NOT_FOUND);
        return Ret::V(0);
    };
    let n = if wide { v.encode_utf16().count() } else { v.len() } as u32;
    if size <= n || buf == 0 {
        return Ret::V(n + 1);
    }
    if wide {
        e.g.put_wstr(buf, &v, size);
    } else {
        e.g.put_cstr(buf, &v, size);
    }
    Ret::V(n)
}

fn expand_into(e: &mut Emu, s: String, buf: u32, size: u32, wide: bool) -> Ret {
    let x = expand(e, &s);
    let n = if wide { x.encode_utf16().count() } else { x.len() } as u32 + 1;
    if buf != 0 && size >= n {
        if wide {
            e.g.put_wstr(buf, &x, size);
        } else {
            e.g.put_cstr(buf, &x, size);
        }
    }
    Ret::V(n)
}

pub fn register(r: &mut Registry) {
    // MSVCRT: getenv returns a pointer to the value, stable while unchanged
    r.cdecl("MSVCRT.DLL", "getenv", |e, a| {
        let n = e.g.cstr(a.get(0));
        let Some(v) = get(e, &n) else { return Ret::V(0) };
        let key = format!("getenv:{n}={v}");
        if let Some(&p) = e.string_cache.get(&key) {
            return Ret::V(p);
        }
        let p = e.alloc_cstr(&v);
        e.string_cache.insert(key, p);
        Ret::V(p)
    });
    r.cdecl("MSVCRT.DLL", "_wgetenv", |e, a| {
        let n = e.g.wstr(a.get(0));
        let Some(v) = get(e, &n) else { return Ret::V(0) };
        let key = format!("wgetenv:{n}={v}");
        if let Some(&p) = e.string_cache.get(&key) {
            return Ret::V(p);
        }
        let units = v.encode_utf16().count() as u32 + 1;
        let p = e.alloc(2 * units);
        e.g.put_wstr(p, &v, units);
        e.string_cache.insert(key, p);
        Ret::V(p)
    });
    // _putenv("NAME=value"); an empty value removes the variable
    r.cdecl("MSVCRT.DLL", "_putenv", |e, a| {
        let s = e.g.cstr(a.get(0));
        let Some((n, v)) = s.split_once('=') else { return Ret::V(u32::MAX) };
        set(e, n, (!v.is_empty()).then(|| v.to_string()));
        Ret::V(0)
    });
    r.cdecl("MSVCRT.DLL", "_wputenv", |e, a| {
        let s = e.g.wstr(a.get(0));
        let Some((n, v)) = s.split_once('=') else { return Ret::V(u32::MAX) };
        set(e, n, (!v.is_empty()).then(|| v.to_string()));
        Ret::V(0)
    });
    r.sync(K, "GetEnvironmentVariableA", 3, |e, a| {
        let n = e.g.cstr(a.get(0));
        get_var(e, n, a.get(1), a.get(2), false)
    });
    r.sync(K, "GetEnvironmentVariableW", 3, |e, a| {
        let n = e.g.wstr(a.get(0));
        get_var(e, n, a.get(1), a.get(2), true)
    });
    r.sync(K, "SetEnvironmentVariableA", 2, |e, a| {
        let n = e.g.cstr(a.get(0));
        let v = (a.get(1) != 0).then(|| e.g.cstr(a.get(1)));
        set(e, &n, v);
        Ret::V(1)
    });
    r.sync(K, "SetEnvironmentVariableW", 2, |e, a| {
        let n = e.g.wstr(a.get(0));
        let v = (a.get(1) != 0).then(|| e.g.wstr(a.get(1)));
        set(e, &n, v);
        Ret::V(1)
    });
    r.sync(K, "ExpandEnvironmentStringsA", 3, |e, a| {
        let s = e.g.cstr(a.get(0));
        expand_into(e, s, a.get(1), a.get(2), false)
    });
    r.sync(K, "ExpandEnvironmentStringsW", 3, |e, a| {
        let s = e.g.wstr(a.get(0));
        expand_into(e, s, a.get(1), a.get(2), true)
    });
    r.sync(K, "GetEnvironmentStrings", 0, |e, _| {
        let s = block(e);
        let p = e.alloc(s.len() as u32 + 1);
        e.g.write(p, s.as_bytes());
        Ret::V(p)
    });
    r.sync(K, "GetEnvironmentStringsA", 0, |e, _| {
        let s = block(e);
        let p = e.alloc(s.len() as u32 + 1);
        e.g.write(p, s.as_bytes());
        Ret::V(p)
    });
    r.sync(K, "GetEnvironmentStringsW", 0, |e, _| {
        let units: Vec<u16> = block(e).encode_utf16().collect();
        let p = e.alloc(2 * units.len() as u32 + 2);
        for (i, u) in units.iter().enumerate() {
            e.g.w16(p + 2 * i as u32, *u);
        }
        Ret::V(p)
    });
    r.sync(K, "FreeEnvironmentStringsA", 1, |e, a| {
        e.heap.free(a.get(0));
        Ret::V(1)
    });
    r.sync(K, "FreeEnvironmentStringsW", 1, |e, a| {
        e.heap.free(a.get(0));
        Ret::V(1)
    });
}
