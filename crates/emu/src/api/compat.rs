//! APIs found missing by the compatibility survey (tools/compat-survey.mjs)
//! across the PopCap catalog: string helpers, single-instance checks, window
//! lookups and CRT exit registration.

use super::{set_last_error, Object, Registry, Ret};
use crate::api::kernel32::create_thread;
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

/// Multimedia timer thread (x86, runs in the guest like the real timer
/// thread).  Argument: a block { delay, proc, user, id, flags, active, Sleep }.
///   push esi; mov esi,[esp+8]
/// l: cmp dword [esi+20],0; je done
///   push dword [esi]; call [esi+24]            ; Sleep(delay)
///   push 0; push 0; push dword [esi+8]; push 0; push dword [esi+12]
///   call [esi+4]                               ; proc(id, 0, user, 0, 0)
///   test byte [esi+16],1; jne l                ; TIME_PERIODIC
/// done: pop esi; ret 4
const TIMER_THREAD: &[u8] = &[
    0x56, 0x8B, 0x74, 0x24, 0x08, 0x83, 0x7E, 0x14, 0x00, 0x74, 0x1A, 0xFF, 0x36, 0xFF, 0x56, 0x18, 0x6A, 0x00, 0x6A, 0x00, 0xFF, 0x76, 0x08,
    0x6A, 0x00, 0xFF, 0x76, 0x0C, 0xFF, 0x56, 0x04, 0xF6, 0x46, 0x10, 0x01, 0x75, 0xE0, 0x5E, 0xC2, 0x04, 0x00,
];

fn time_set_event(e: &mut Emu, delay: u32, proc_: u32, user: u32, flags: u32) -> u32 {
    let code = e.native_code("mmtimer", TIMER_THREAD);
    let sleep = e.thunk_for("KERNEL32.DLL", "Sleep");
    let id = 0x100 + e.string_cache.keys().filter(|k| k.starts_with("mmtimer:id")).count() as u32;
    let blk = e.alloc(28);
    for (i, v) in [delay.max(1), proc_, user, id, flags, 1, sleep].iter().enumerate() {
        e.g.w32(blk + 4 * i as u32, *v);
    }
    e.string_cache.insert(format!("mmtimer:id{id}"), blk);
    create_thread(e, code, blk, 0x1_0000, false, false);
    id
}

pub fn register(r: &mut Registry) {
    register_more(r);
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
    r.sync(K, "SetEnvironmentVariableW", 2, |_, _| Ret::V(1));
    // WIN32_FILE_ATTRIBUTE_DATA: attributes, three FILETIMEs, size high/low
    fn attributes_ex(e: &mut Emu, p: String, out: u32) -> Ret {
        let attr = if e.vfs.exists_file(&p) {
            0x20
        } else if e.vfs.exists_dir(&p) {
            0x10
        } else {
            set_last_error(e, ERROR_FILE_NOT_FOUND);
            return Ret::V(0);
        };
        let len = if attr == 0x20 {
            let k = e.vfs.file_key(&p);
            e.vfs.data(&k).map_or(0, |d| d.len() as u64)
        } else {
            0
        };
        // a day before now, in 100 ns ticks since 1601
        let t = ((e.host.unix_ms() - 86_400_000.0) * 10_000.0) as u64 + 116_444_736_000_000_000;
        e.g.w32(out, attr);
        for i in 0..3 {
            e.g.w64(out + 4 + 8 * i, t);
        }
        e.g.w32(out + 28, (len >> 32) as u32);
        e.g.w32(out + 32, len as u32);
        Ret::V(1)
    }
    r.sync(K, "GetFileAttributesExA", 3, |e, a| {
        let p = e.g.cstr(a.get(0));
        attributes_ex(e, p, a.get(2))
    });
    r.sync(K, "GetFileAttributesExW", 3, |e, a| {
        let p = e.g.wstr(a.get(0));
        attributes_ex(e, p, a.get(2))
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
    r.sync(M, "timeSetEvent", 5, |e, a| Ret::V(time_set_event(e, a.get(0), a.get(2), a.get(3), a.get(4))));
    r.sync(M, "timeKillEvent", 1, |e, a| {
        match e.string_cache.get(&format!("mmtimer:id{}", a.get(0))) {
            Some(&blk) => {
                e.g.w32(blk + 20, 0);
                Ret::V(0)
            }
            None => Ret::V(97), // TIMERR_NOCANDO
        }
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

/// SYSTEMTIME -> days since 1970 (proleptic Gregorian, as civil_from_days inverted).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// One string from an RT_STRING table (blocks of 16 counted UTF-16 strings).
fn load_string(e: &Emu, module: u32, id: u32) -> Option<String> {
    let base = if module == 0 { e.image_base } else { module };
    let (addr, _) = crate::pe::find_resource(e, base, 6, id / 16 + 1)?;
    let mut p = addr;
    for _ in 0..id % 16 {
        p += 2 + 2 * e.g.u16(p) as u32;
    }
    let n = e.g.u16(p) as u32;
    let units: Vec<u16> = (0..n).map(|i| e.g.u16(p + 2 + 2 * i)).collect();
    Some(String::from_utf16_lossy(&units))
}

fn register_more(r: &mut Registry) {
    // ---------------------------------------------- shell folders, version info
    const APPDATA: &str = "C:\\Documents and Settings\\All Users\\Application Data";
    for dll in ["SHELL32.DLL", "SHFOLDER.DLL"] {
        r.sync(dll, "SHGetFolderPathW", 5, |e, a| {
            e.g.put_wstr(a.get(4), APPDATA, 260);
            Ret::V(0)
        });
    }
    r.sync("SHELL32.DLL", "SHGetSpecialFolderPathA", 4, |e, a| {
        e.g.put_cstr(a.get(1), APPDATA, 260);
        Ret::V(1)
    });
    // no version resources are reported (callers fall back to defaults)
    r.sync("VERSION.DLL", "GetFileVersionInfoSizeW", 2, |e, _| {
        set_last_error(e, 1813); // ERROR_RESOURCE_TYPE_NOT_FOUND
        Ret::V(0)
    });
    r.sync("VERSION.DLL", "GetFileVersionInfoA", 4, |_, _| Ret::V(0));
    r.sync("VERSION.DLL", "GetFileVersionInfoW", 4, |_, _| Ret::V(0));
    r.sync("VERSION.DLL", "VerQueryValueA", 4, |_, _| Ret::V(0));
    r.sync("VERSION.DLL", "VerQueryValueW", 4, |_, _| Ret::V(0));
    // -------------------------------------------------------- OLE / automation
    r.sync("OLE32.DLL", "RegisterDragDrop", 2, |_, _| Ret::V(0));
    r.sync("OLE32.DLL", "RevokeDragDrop", 1, |_, _| Ret::V(0));
    r.sync("OLEAUT32.DLL", "VariantInit", 1, |e, a| {
        e.g.fill(a.get(0), 16, 0);
        Ret::V(0)
    });
    // ------------------------------------------------------ user32 char case
    fn map_chars(e: &mut Emu, p: u32, n: Option<u32>, upper: bool) -> u32 {
        // a pointer below 0x10000 is a single character in the low word
        if p < 0x10000 && n.is_none() {
            let c = p as u8;
            return if upper { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() } as u32;
        }
        let len = n.unwrap_or_else(|| e.g.cstr(p).len() as u32);
        for i in 0..len {
            let c = e.g.u8(p + i);
            e.g.w8(p + i, if upper { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() });
        }
        if n.is_some() { len } else { p }
    }
    r.sync(U, "CharLowerA", 1, |e, a| Ret::V(map_chars(e, a.get(0), None, false)));
    r.sync(U, "CharUpperA", 1, |e, a| Ret::V(map_chars(e, a.get(0), None, true)));
    r.sync(U, "CharLowerBuffA", 2, |e, a| Ret::V(map_chars(e, a.get(0), Some(a.get(1)), false)));
    r.sync(U, "CharUpperBuffA", 2, |e, a| Ret::V(map_chars(e, a.get(0), Some(a.get(1)), true)));
    // ----------------------------------------------------- kernel32 file I/O
    // all file I/O completes synchronously: report the request's size
    r.sync(K, "GetOverlappedResult", 4, |e, a| {
        let ov = a.get(1);
        if a.get(2) != 0 {
            let n = if ov != 0 { e.g.u32(ov + 4) } else { 0 };
            e.g.w32(a.get(2), n);
        }
        Ret::V(1)
    });
    // ---------------------------------------------------------------- user32
    r.sync(U, "SetMenu", 2, |_, _| Ret::V(1));
    r.sync(U, "GetMenu", 1, |_, _| Ret::V(0));
    r.sync(U, "DrawMenuBar", 1, |_, _| Ret::V(1));
    r.sync(U, "DestroyMenu", 1, |_, _| Ret::V(1));
    r.sync(U, "RegisterClipboardFormatA", 1, |e, a| {
        let n = e.g.cstr(a.get(0));
        let next = 0xC100 + e.user.reg_messages.len() as u32;
        Ret::V(*e.user.reg_messages.entry(format!("clip:{n}")).or_insert(next))
    });
    r.sync(U, "LoadStringA", 4, |e, a| {
        let s = load_string(e, a.get(0), a.get(1)).unwrap_or_default();
        if a.get(3) == 0 {
            return Ret::V(0);
        }
        let n = (s.len() as u32).min(a.get(3) - 1);
        e.g.put_cstr(a.get(2), &s, n + 1);
        Ret::V(n)
    });
    r.sync(U, "LoadStringW", 4, |e, a| {
        let s = load_string(e, a.get(0), a.get(1)).unwrap_or_default();
        if a.get(3) == 0 {
            return Ret::V(0);
        }
        let n = (s.encode_utf16().count() as u32).min(a.get(3) - 1);
        e.g.put_wstr(a.get(2), &s, n + 1);
        Ret::V(n)
    });
    // DISPLAY_DEVICEA: one attached primary adapter
    r.sync(U, "EnumDisplayDevicesA", 4, |e, a| {
        if a.get(1) != 0 {
            return Ret::V(0);
        }
        let p = a.get(2);
        e.g.fill(p + 4, 420, 0);
        e.g.put_cstr(p + 4, "\\\\.\\DISPLAY1", 32);
        e.g.put_cstr(p + 36, "WebGPU Display Adapter", 128);
        e.g.w32(p + 164, 0x1 | 0x4); // ATTACHED_TO_DESKTOP | PRIMARY_DEVICE
        e.g.put_cstr(p + 168, "PCI\\VEN_0000&DEV_0000", 128);
        Ret::V(1)
    });
    // ------------------------------------------------------------- kernel32
    r.sync(K, "SystemTimeToFileTime", 2, |e, a| {
        let p = a.get(0);
        let f = |i: u32| e.g.u16(p + 2 * i) as i64;
        let days = days_from_civil(f(0), f(1), f(3));
        let ms = ((days * 24 + f(4)) * 60 + f(5)) * 60_000 + f(6) * 1000 + f(7);
        let ft = (ms as i128 * 10_000 + 116_444_736_000_000_000) as u64;
        e.g.w64(a.get(1), ft);
        Ret::V(1)
    });
    r.sync(K, "LocalFileTimeToFileTime", 2, |e, a| {
        let v = e.g.slice(a.get(0), 8).to_vec();
        e.g.write(a.get(1), &v);
        Ret::V(1)
    });
    r.sync(K, "CompareFileTime", 2, |e, a| {
        let x = u64::from_le_bytes(e.g.slice(a.get(0), 8).try_into().unwrap());
        let y = u64::from_le_bytes(e.g.slice(a.get(1), 8).try_into().unwrap());
        Ret::V(x.cmp(&y) as i32 as u32)
    });
    // ------------------------------------------------------------------ ole32
    r.sync("OLE32.DLL", "OleInitialize", 1, |_, _| Ret::V(0));
    r.sync("OLE32.DLL", "OleUninitialize", 0, |_, _| Ret::V(0));
    // ------------------------------------------------- msvcrt (C++ new/delete)
    for name in ["??2@YAPAXI@Z", "??_U@YAPAXI@Z"] {
        r.cdecl(C, name, |e, a| Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(0), false).unwrap_or(0)));
    }
    for name in ["??3@YAXPAX@Z", "??_V@YAXPAX@Z"] {
        r.cdecl(C, name, |e, a| {
            if a.get(0) != 0 {
                e.heap.free(a.get(0));
            }
            Ret::V(0)
        });
    }
    // ---------------------------------------------------------------- shlwapi
    let s = "SHLWAPI.DLL";
    let relative = |p: &str| !(p.starts_with('\\') || p.starts_with('/') || p.as_bytes().get(1) == Some(&b':'));
    let _ = relative;
    r.sync(s, "PathIsRelativeA", 1, |e, a| {
        let p = e.g.cstr(a.get(0));
        Ret::V(!(p.starts_with('\\') || p.starts_with('/') || p.as_bytes().get(1) == Some(&b':')) as u32)
    });
    r.sync(s, "PathFileExistsA", 1, |e, a| {
        let p = e.g.cstr(a.get(0));
        Ret::V((e.vfs.exists_file(&p) || e.vfs.exists_dir(&p)) as u32)
    });
    r.sync(s, "PathRemoveFileSpecA", 1, |e, a| {
        let p = e.g.cstr(a.get(0));
        match p.rfind(['\\', '/']) {
            Some(i) => {
                let keep = if i == 2 && p.as_bytes().get(1) == Some(&b':') { 3 } else { i };
                e.g.w8(a.get(0) + keep as u32, 0);
                Ret::V(1)
            }
            None => Ret::V(0),
        }
    });
    r.sync(s, "PathAppendA", 2, |e, a| {
        let (mut p, m) = (e.g.cstr(a.get(0)), e.g.cstr(a.get(1)));
        if !p.is_empty() && !p.ends_with('\\') {
            p.push('\\');
        }
        p.push_str(m.trim_start_matches('\\'));
        e.g.put_cstr(a.get(0), &p, 260);
        Ret::V(1)
    });
    r.sync(s, "PathAddBackslashA", 1, |e, a| {
        let mut p = e.g.cstr(a.get(0));
        if !p.ends_with('\\') {
            p.push('\\');
        }
        e.g.put_cstr(a.get(0), &p, 260);
        Ret::V(a.get(0) + p.len() as u32)
    });
}
