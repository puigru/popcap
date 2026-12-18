//! APIs found missing by the compatibility survey (tools/compat-survey.mjs)
//! across the PopCap catalog: string helpers, single-instance checks, window
//! lookups and CRT exit registration.

use super::{set_last_error, Object, Registry, Ret};
use crate::process::Emu;

const K: &str = "KERNEL32.DLL";
const U: &str = "USER32.DLL";
const C: &str = "MSVCRT.DLL";
const M: &str = "WINMM.DLL";
const MMSYSERR_NOERROR: u32 = 0;
const MMSYSERR_NODRIVER: u32 = 6;
const MCIERR_DEVICE_NOT_INSTALLED: u32 = 0x100 + 50;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ALREADY_EXISTS: u32 = 183;

/// A named kernel object; "name" may be empty (anonymous).
fn create_named_str(e: &mut Emu, name: String, obj: Object) -> Ret {
    if !name.is_empty() {
        if let Some(&h) = e.named.get(&name) {
            set_last_error(e, ERROR_ALREADY_EXISTS);
            return Ret::V(h);
        }
    }
    let h = e.objects.add(obj);
    if !name.is_empty() {
        e.named.insert(name, h);
    }
    set_last_error(e, 0);
    Ret::V(h)
}

fn open_named(e: &mut Emu, name: String) -> Ret {
    match e.named.get(&name) {
        Some(&h) => Ret::V(h),
        None => {
            set_last_error(e, ERROR_FILE_NOT_FOUND);
            Ret::V(0)
        }
    }
}

/// A window by class and/or title (case-insensitive), like FindWindow.
fn find_window(e: &Emu, class: Option<String>, title: Option<String>) -> u32 {
    e.user
        .windows
        .values()
        .find(|w| {
            w.parent == 0
                && class.as_ref().is_none_or(|c| w.class.eq_ignore_ascii_case(c))
                && title.as_ref().is_none_or(|t| w.title.eq_ignore_ascii_case(t))
        })
        .map_or(0, |w| w.hwnd)
}

/// Class name argument: a string pointer or an atom (< 0x10000).
fn class_arg(e: &Emu, p: u32, wide: bool) -> Option<String> {
    if p == 0 {
        None
    } else if p < 0x10000 {
        Some(format!("#{p}"))
    } else if wide {
        Some(e.g.wstr(p))
    } else {
        Some(e.g.cstr(p))
    }
}

fn get_class_info(e: &mut Emu, name_ptr: u32, out: u32, ex: bool) -> Ret {
    let Some(name) = class_arg(e, name_ptr, false) else { return Ret::V(0) };
    let Some(c) = e.user.classes.get(&name.to_lowercase()).cloned() else {
        set_last_error(e, 1411); // ERROR_CLASS_DOES_NOT_EXIST
        return Ret::V(0);
    };
    // WNDCLASSA, or WNDCLASSEXA with cbSize first and hIconSm last
    let base = if ex { out + 4 } else { out };
    let vals = [c.style, c.wndproc, c.cls_extra, c.wnd_extra, c.hinstance, 0, c.cursor, c.brush, 0, name_ptr];
    for (i, v) in vals.iter().enumerate() {
        e.g.w32(base + 4 * i as u32, *v);
    }
    if ex {
        e.g.w32(out, 48);
        e.g.w32(out + 44, 0);
    }
    Ret::V(0xC000)
}

pub fn register(r: &mut Registry) {
    // -------------------------------------------------------------- kernel32
    r.sync(K, "DisableThreadLibraryCalls", 1, |_, _| Ret::V(1));
    r.sync(K, "SetCurrentDirectoryW", 1, |e, a| {
        let p = e.g.wstr(a.get(0));
        if e.vfs.exists_dir(&p) {
            e.vfs.cwd = e.vfs.resolve(&p);
            Ret::V(1)
        } else {
            set_last_error(e, ERROR_PATH_NOT_FOUND);
            Ret::V(0)
        }
    });
    r.sync(K, "CreateMutexW", 3, |e, a| {
        let name = if a.get(2) != 0 { e.g.wstr(a.get(2)) } else { String::new() };
        let me = e.current;
        create_named_str(e, name, Object::Mutex { owner: if a.get(1) != 0 { me } else { 0 }, count: (a.get(1) != 0) as u32 })
    });
    r.sync(K, "OpenMutexA", 3, |e, a| {
        let n = e.g.cstr(a.get(2));
        open_named(e, n)
    });
    r.sync(K, "OpenMutexW", 3, |e, a| {
        let n = e.g.wstr(a.get(2));
        open_named(e, n)
    });
    r.sync(K, "OpenEventA", 3, |e, a| {
        let n = e.g.cstr(a.get(2));
        open_named(e, n)
    });
    r.sync(K, "lstrlenA", 1, |e, a| Ret::V(if a.get(0) == 0 { 0 } else { e.g.cstr(a.get(0)).len() as u32 }));
    r.sync(K, "lstrlenW", 1, |e, a| Ret::V(if a.get(0) == 0 { 0 } else { e.g.wstr(a.get(0)).encode_utf16().count() as u32 }));
    r.sync(K, "lstrcpyA", 2, |e, a| {
        let s = e.g.cstr(a.get(1));
        e.g.put_cstr(a.get(0), &s, s.len() as u32 + 1);
        Ret::V(a.get(0))
    });
    r.sync(K, "lstrcpynA", 3, |e, a| {
        let s = e.g.cstr(a.get(1));
        if a.get(2) > 0 {
            e.g.put_cstr(a.get(0), &s, a.get(2));
        }
        Ret::V(a.get(0))
    });
    r.sync(K, "lstrcatA", 2, |e, a| {
        let d = e.g.cstr(a.get(0));
        let s = e.g.cstr(a.get(1));
        let n = d.len() as u32;
        e.g.put_cstr(a.get(0) + n, &s, s.len() as u32 + 1);
        Ret::V(a.get(0))
    });
    r.sync(K, "lstrcmpA", 2, |e, a| {
        let (x, y) = (e.g.cstr(a.get(0)), e.g.cstr(a.get(1)));
        Ret::V(x.cmp(&y) as i32 as u32)
    });
    r.sync(K, "lstrcmpiA", 2, |e, a| {
        let (x, y) = (e.g.cstr(a.get(0)).to_lowercase(), e.g.cstr(a.get(1)).to_lowercase());
        Ret::V(x.cmp(&y) as i32 as u32)
    });
    r.sync(K, "GetSystemInfo", 1, |e, a| {
        let p = a.get(0);
        e.g.fill(p, 36, 0);
        e.g.w32(p + 4, 0x1000); // dwPageSize
        e.g.w32(p + 8, 0x1_0000); // lpMinimumApplicationAddress
        e.g.w32(p + 12, 0x7FFE_FFFF); // lpMaximumApplicationAddress
        e.g.w32(p + 16, 1); // dwActiveProcessorMask
        e.g.w32(p + 20, 1); // dwNumberOfProcessors
        e.g.w32(p + 24, 586); // dwProcessorType
        e.g.w32(p + 28, 0x1_0000); // dwAllocationGranularity
        e.g.w16(p + 32, 6); // wProcessorLevel
        e.g.w16(p + 34, 0x0306); // wProcessorRevision
        Ret::V(0)
    });
    r.sync(K, "GlobalMemoryStatus", 1, |e, a| {
        // MEMORYSTATUS: a 512 MB machine with plenty free
        let p = a.get(0);
        let vals = [32u32, 25, 512 << 20, 384 << 20, 1024 << 20, 896 << 20, 0x7FFE_0000, 0x7000_0000];
        for (i, v) in vals.iter().enumerate() {
            e.g.w32(p + 4 * i as u32, *v);
        }
        Ret::V(0)
    });
    r.sync(K, "GlobalMemoryStatusEx", 1, |e, a| {
        let p = a.get(0);
        e.g.w32(p + 4, 25);
        let q = [512u64 << 20, 384 << 20, 1024 << 20, 896 << 20, 0x7FFE_0000, 0x7000_0000, 0];
        for (i, v) in q.iter().enumerate() {
            e.g.w64(p + 8 + 8 * i as u32, *v);
        }
        Ret::V(1)
    });
    // ----------------------------------------------------------------- winmm
    r.sync(M, "waveOutGetVolume", 2, |e, a| {
        if a.get(1) != 0 {
            e.g.w32(a.get(1), 0xFFFF_FFFF);
        }
        Ret::V(MMSYSERR_NOERROR)
    });
    r.sync(M, "waveOutSetVolume", 2, |_, _| Ret::V(MMSYSERR_NOERROR));
    r.sync(M, "waveOutOpen", 6, |_, _| Ret::V(MMSYSERR_NODRIVER));
    r.sync(M, "waveOutGetDevCapsA", 3, |_, _| Ret::V(MMSYSERR_NODRIVER));
    r.sync(M, "midiOutGetNumDevs", 0, |_, _| Ret::V(0));
    r.sync(M, "auxGetNumDevs", 0, |_, _| Ret::V(0));
    r.sync(M, "joyGetNumDevs", 0, |_, _| Ret::V(0));
    r.sync(M, "mciSendCommandA", 4, |_, _| Ret::V(MCIERR_DEVICE_NOT_INSTALLED));
    r.sync(M, "mciSendStringA", 4, |_, _| Ret::V(MCIERR_DEVICE_NOT_INSTALLED));
    r.sync(M, "mciGetErrorStringA", 3, |e, a| {
        if a.get(1) != 0 && a.get(2) > 0 {
            e.g.put_cstr(a.get(1), "no MCI device", a.get(2));
        }
        Ret::V(1)
    });
    // ---------------------------------------------------------------- user32
    r.sync(U, "FindWindowA", 2, |e, a| {
        let (c, t) = (class_arg(e, a.get(0), false), (a.get(1) != 0).then(|| e.g.cstr(a.get(1))));
        Ret::V(find_window(e, c, t))
    });
    r.sync(U, "FindWindowW", 2, |e, a| {
        let (c, t) = (class_arg(e, a.get(0), true), (a.get(1) != 0).then(|| e.g.wstr(a.get(1))));
        Ret::V(find_window(e, c, t))
    });
    r.sync(U, "GetParent", 1, |e, a| Ret::V(e.user.windows.get(&a.get(0)).map_or(0, |w| w.parent)));
    r.sync(U, "GetClassInfoA", 3, |e, a| get_class_info(e, a.get(1), a.get(2), false));
    r.sync(U, "GetClassInfoExA", 3, |e, a| get_class_info(e, a.get(1), a.get(2), true));
    // ---------------------------------------------------------------- msvcrt
    // exit-time callbacks are never run (the process ends with the page)
    r.cdecl(C, "__dllonexit", |e, a| {
        let _ = e;
        Ret::V(a.get(0))
    });
    r.cdecl(C, "_onexit", |_, a| Ret::V(a.get(0)));
    r.cdecl(C, "atexit", |_, _| Ret::V(0));
    r.cdecl(C, "strtol", |e, a| {
        let s = e.g.cstr(a.get(0));
        let t = s.trim_start();
        let mut skipped = (s.len() - t.len()) as u32;
        let (neg, t) = match t.as_bytes().first() {
            Some(b'-') => (true, &t[1..]),
            Some(b'+') => (false, &t[1..]),
            _ => (false, t),
        };
        if t.len() != s.trim_start().len() {
            skipped += 1;
        }
        let base = a.get(2);
        let (radix, body, pre) = match base {
            0 | 16 if t.starts_with("0x") || t.starts_with("0X") => (16, &t[2..], 2),
            0 if t.starts_with('0') && t.len() > 1 => (8, &t[1..], 1),
            0 => (10, t, 0),
            b => (b, t, 0),
        };
        let digits: String = body.chars().take_while(|c| c.is_digit(radix)).collect();
        let v = i64::from_str_radix(&digits, radix).unwrap_or(0);
        let v = if neg { -v } else { v }.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        if a.get(1) != 0 {
            let consumed = if digits.is_empty() { 0 } else { skipped + pre + digits.len() as u32 };
            e.g.w32(a.get(1), a.get(0) + consumed);
        }
        Ret::V(v as u32)
    });
}
