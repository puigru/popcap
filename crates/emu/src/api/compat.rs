//! APIs found missing by the compatibility survey (tools/compat-survey.mjs)
//! across the PopCap catalog: string helpers, single-instance checks, window
//! lookups and CRT exit registration.

use super::{set_last_error, Args, Object, Registry, Ret};
use crate::api::kernel32::create_thread;
use crate::process::Emu;

const K: &str = "KERNEL32.DLL";
const U: &str = "USER32.DLL";
const C: &str = "MSVCRT.DLL";
const M: &str = "WINMM.DLL";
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
    let Some(c) = e.user.classes.get(&e.user.class_key(&name)).cloned() else {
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

/// PathCompactPathEx: fit "path" into "cch" characters (with the NUL) by
/// replacing the middle with "...", keeping the file name when possible.
fn compact_path(path: &str, cch: usize) -> String {
    let chars: Vec<char> = path.chars().collect();
    if cch == 0 || chars.len() < cch {
        return path.to_string();
    }
    let max = cch - 1;
    let sep = |c: &char| *c == '\\' || *c == '/';
    let name_at = chars.iter().rposition(sep).unwrap_or(0);
    let name_len = chars.len() - name_at;
    if name_at > 0 && max >= 3 + name_len {
        let keep = max - 3 - name_len;
        return format!("{}...{}", chars[..keep].iter().collect::<String>(), chars[name_at..].iter().collect::<String>());
    }
    let name: Vec<char> = chars[name_at..].iter().copied().skip_while(|c| sep(c)).collect();
    if max <= 3 {
        return ".".repeat(max);
    }
    format!("{}...", name[..(max - 3).min(name.len())].iter().collect::<String>())
}

/// RECT helpers: read/write (l, t, r, b)
fn rd_rect(e: &Emu, p: u32) -> [i32; 4] {
    [e.g.u32(p) as i32, e.g.u32(p + 4) as i32, e.g.u32(p + 8) as i32, e.g.u32(p + 12) as i32]
}
fn wr_rect(e: &Emu, p: u32, r: [i32; 4]) {
    for (i, v) in r.iter().enumerate() {
        e.g.w32(p + 4 * i as u32, *v as u32);
    }
}
fn rect_empty(r: [i32; 4]) -> bool {
    r[0] >= r[2] || r[1] >= r[3]
}

fn register_rects(r: &mut Registry) {
    r.sync(U, "IntersectRect", 3, |e, a| {
        let (x, y) = (rd_rect(e, a.get(1)), rd_rect(e, a.get(2)));
        let o = [x[0].max(y[0]), x[1].max(y[1]), x[2].min(y[2]), x[3].min(y[3])];
        let o = if rect_empty(o) { [0; 4] } else { o };
        wr_rect(e, a.get(0), o);
        Ret::V(!rect_empty(o) as u32)
    });
    r.sync(U, "UnionRect", 3, |e, a| {
        let (x, y) = (rd_rect(e, a.get(1)), rd_rect(e, a.get(2)));
        let o = match (rect_empty(x), rect_empty(y)) {
            (true, true) => [0; 4],
            (true, false) => y,
            (false, true) => x,
            _ => [x[0].min(y[0]), x[1].min(y[1]), x[2].max(y[2]), x[3].max(y[3])],
        };
        wr_rect(e, a.get(0), o);
        Ret::V(!rect_empty(o) as u32)
    });
    r.sync(U, "InflateRect", 3, |e, a| {
        let x = rd_rect(e, a.get(0));
        wr_rect(e, a.get(0), [x[0] - a.i(1), x[1] - a.i(2), x[2] + a.i(1), x[3] + a.i(2)]);
        Ret::V(1)
    });
    r.sync(U, "IsRectEmpty", 1, |e, a| Ret::V(rect_empty(rd_rect(e, a.get(0))) as u32));
    r.sync(U, "EqualRect", 2, |e, a| Ret::V((rd_rect(e, a.get(0)) == rd_rect(e, a.get(1))) as u32));
    r.sync(U, "SetRect", 5, |e, a| {
        wr_rect(e, a.get(0), [a.i(1), a.i(2), a.i(3), a.i(4)]);
        Ret::V(1)
    });
    r.sync(U, "SetRectEmpty", 1, |e, a| {
        wr_rect(e, a.get(0), [0; 4]);
        Ret::V(1)
    });
    // the difference is a rectangle only when y covers x fully along one axis
    r.sync(U, "SubtractRect", 3, |e, a| {
        let (x, y) = (rd_rect(e, a.get(1)), rd_rect(e, a.get(2)));
        let mut o = x;
        if y[1] <= x[1] && y[3] >= x[3] {
            if y[0] <= x[0] && y[2] > x[0] {
                o[0] = y[2].min(x[2]);
            } else if y[2] >= x[2] && y[0] < x[2] {
                o[2] = y[0].max(x[0]);
            }
        } else if y[0] <= x[0] && y[2] >= x[2] {
            if y[1] <= x[1] && y[3] > x[1] {
                o[1] = y[3].min(x[3]);
            } else if y[3] >= x[3] && y[1] < x[3] {
                o[3] = y[1].max(x[1]);
            }
        }
        let o = if rect_empty(o) { [0; 4] } else { o };
        wr_rect(e, a.get(0), o);
        Ret::V(!rect_empty(o) as u32)
    });
}

fn volume_information(e: &mut Emu, a: &Args, wide: bool) -> Ret {
    let put = |e: &mut Emu, p: u32, cap: u32, s: &str| {
        if p != 0 && cap != 0 {
            if wide {
                e.g.put_wstr(p, s, cap);
            } else {
                e.g.put_cstr(p, s, cap);
            }
        }
    };
    put(e, a.get(1), a.get(2), "");
    for (p, v) in [(a.get(3), 0x1234_ABCD), (a.get(4), 255), (a.get(5), 0x0002_00FF)] {
        if p != 0 {
            e.g.w32(p, v);
        }
    }
    put(e, a.get(6), a.get(7), "NTFS");
    Ret::V(1)
}

pub fn register(r: &mut Registry) {
    register_more(r);
    register_rects(r);
    // -------------------------------------------------------------- kernel32
    r.sync(K, "DisableThreadLibraryCalls", 1, |_, _| Ret::V(1));
    r.sync(K, "AreFileApisANSI", 0, |_, _| Ret::V(1));
    // no paging: locked memory is just memory
    r.sync(K, "VirtualLock", 2, |_, _| Ret::V(1));
    r.sync(K, "VirtualUnlock", 2, |_, _| Ret::V(1));
    r.sync(K, "GetUserDefaultUILanguage", 0, |_, _| Ret::V(0x409));
    r.sync(K, "GetSystemDefaultUILanguage", 0, |_, _| Ret::V(0x409));
    // OpenFile(name, OFSTRUCT*, style): the 16-bit era file API
    r.sync(K, "OpenFile", 3, |e, a| {
        let (path, of, style) = (e.g.cstr(a.get(0)), a.get(1), a.get(2));
        let full = e.vfs.resolve(&path);
        if of != 0 {
            e.g.fill(of, 136, 0);
            e.g.w8(of, 136);
            e.g.put_cstr(of + 8, &full, 128);
        }
        let exists = e.vfs.exists_file(&path);
        let fail = |e: &mut Emu| {
            if of != 0 {
                e.g.w16(of + 2, 2); // nErrCode: file not found
            }
            Ret::V(u32::MAX)
        };
        if style & 0x4000 != 0 {
            // OF_EXIST
            return if exists { Ret::V(1) } else { fail(e) };
        }
        if style & 0x200 != 0 {
            // OF_DELETE
            return if e.vfs.remove(&path) { Ret::V(1) } else { fail(e) };
        }
        let write = style & 3 != 0;
        let disp = if style & 0x1000 != 0 { 2 } else { 3 }; // OF_CREATE: CREATE_ALWAYS
        let access = if write { 0xC000_0000 } else { 0x8000_0000 };
        match crate::api::kernel32::create_file(e, &path, access, disp) {
            Ret::V(h) if h != u32::MAX => Ret::V(h),
            _ => fail(e),
        }
    });
    r.sync(K, "SetFileApisToANSI", 0, |_, _| Ret::V(0));
    r.sync(K, "SetFileApisToOEM", 0, |_, _| Ret::V(0));
    // matches CPUID: MMX, SSE, SSE2, RDTSC, CMPXCHG8B
    r.sync(K, "IsProcessorFeaturePresent", 1, |_, a| Ret::V(matches!(a.get(0), 2 | 3 | 6 | 8 | 10) as u32));
    // LASTINPUTINFO { cbSize, dwTime }: the user is always active
    r.sync(U, "GetLastInputInfo", 1, |e, a| {
        let t = e.host.now_ms() as u64 as u32;
        e.g.w32(a.get(0) + 4, t);
        Ret::V(1)
    });
    // one emulated CPU: every mask is 1
    r.sync(K, "SetThreadAffinityMask", 2, |_, _| Ret::V(1));
    r.sync(K, "SetProcessAffinityMask", 2, |_, _| Ret::V(1));
    r.sync(K, "GetProcessAffinityMask", 3, |e, a| {
        e.g.w32(a.get(1), 1);
        e.g.w32(a.get(2), 1);
        Ret::V(1)
    });
    // drive C: is a fixed NTFS volume with a stable serial number
    r.sync(K, "GetVolumeInformationA", 8, |e, a| volume_information(e, a, false));
    r.sync(K, "GetVolumeInformationW", 8, |e, a| volume_information(e, a, true));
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
    // (waveOut/waveIn: see winmm.rs)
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

/// Copy file "src" to "dst" in the VFS (and persist it like a written file).
fn copy_file(e: &mut Emu, src: &str, dst: &str, fail_if_exists: bool, remove_src: bool) -> Ret {
    let k = e.vfs.file_key(src);
    let Some(data) = e.vfs.data(&k).cloned() else {
        set_last_error(e, ERROR_FILE_NOT_FOUND);
        return Ret::V(0);
    };
    if fail_if_exists && e.vfs.exists_file(dst) {
        set_last_error(e, 80); // ERROR_FILE_EXISTS
        return Ret::V(0);
    }
    let key = e.vfs.create(dst, true);
    if let Some(d) = e.vfs.data_mut(&key) {
        *d = data.clone();
    }
    let full = e.vfs.resolve(dst);
    e.host.persist(&full, &data);
    if remove_src {
        e.vfs.remove(src);
        let rs = e.vfs.resolve(src);
        e.host.persist(&rs, &[]);
    }
    Ret::V(1)
}

/// FormatMessage text for FORMAT_MESSAGE_FROM_SYSTEM codes.
fn system_message(code: u32) -> String {
    let s = match code {
        0 => "The operation completed successfully.".to_string(),
        2 => "The system cannot find the file specified.".to_string(),
        3 => "The system cannot find the path specified.".to_string(),
        5 => "Access is denied.".to_string(),
        _ => format!("Error {code}."),
    };
    s + "\r\n"
}

/// FormatMessage(flags, source, id, lang, buffer, size, args): system messages
/// and FORMAT_MESSAGE_FROM_STRING without inserts.
fn format_message(e: &mut Emu, a: &Args, wide: bool) -> Ret {
    let flags = a.get(0);
    let text = if flags & 0x1000 != 0 {
        system_message(a.get(2))
    } else if flags & 0x400 != 0 {
        if wide { e.g.wstr(a.get(1)) } else { e.g.cstr(a.get(1)) }
    } else {
        format!("Message {}.\r\n", a.get(2))
    };
    let n = if wide { text.encode_utf16().count() } else { text.len() } as u32;
    let unit = if wide { 2 } else { 1 };
    let buf = if flags & 0x100 != 0 {
        // FORMAT_MESSAGE_ALLOCATE_BUFFER: allocated, pointer stored at lpBuffer
        let p = e.alloc((n + 1) * unit);
        e.g.w32(a.get(4), p);
        p
    } else {
        if n + 1 > a.get(5) {
            set_last_error(e, 122); // ERROR_INSUFFICIENT_BUFFER
            return Ret::V(0);
        }
        a.get(4)
    };
    if wide {
        e.g.put_wstr(buf, &text, n + 1);
    } else {
        e.g.put_cstr(buf, &text, n + 1);
    }
    Ret::V(n)
}

fn register_batch2(r: &mut Registry) {
    // ------------------------------------------------------------- kernel32
    r.sync(K, "FindResourceExA", 4, |e, a| {
        let base = if a.get(0) == 0 { e.image_base } else { a.get(0) };
        match crate::pe::find_resource(e, base, a.get(1), a.get(2)) {
            Some((addr, size)) => {
                let h = e.alloc(8);
                e.g.w32(h, addr);
                e.g.w32(h + 4, size);
                Ret::V(h)
            }
            None => {
                set_last_error(e, 1814);
                Ret::V(0)
            }
        }
    });
    r.sync(K, "CopyFileA", 3, |e, a| {
        let (s, d) = (e.g.cstr(a.get(0)), e.g.cstr(a.get(1)));
        copy_file(e, &s, &d, a.get(2) != 0, false)
    });
    r.sync(K, "MoveFileA", 2, |e, a| {
        let (s, d) = (e.g.cstr(a.get(0)), e.g.cstr(a.get(1)));
        copy_file(e, &s, &d, true, true)
    });
    r.sync(K, "MoveFileExA", 3, |e, a| {
        let (s, d) = (e.g.cstr(a.get(0)), e.g.cstr(a.get(1)));
        if a.get(1) == 0 {
            // delete (possibly "on reboot"): just delete now
            return Ret::V(e.vfs.remove(&s) as u32);
        }
        copy_file(e, &s, &d, a.get(2) & 1 == 0, true)
    });
    r.sync(K, "GetTempFileNameA", 4, |e, a| {
        let dir = e.g.cstr(a.get(0));
        let pre: String = e.g.cstr(a.get(1)).chars().take(3).collect();
        let n = if a.get(2) != 0 { a.get(2) } else { 1 + (e.host.now_ms() as u32 & 0xFFF) };
        let name = format!("{}\\{pre}{n:X}.tmp", dir.trim_end_matches('\\'));
        e.g.put_cstr(a.get(3), &name, 260);
        Ret::V(n)
    });
    r.sync(K, "FormatMessageA", 7, |e, a| format_message(e, a, false));
    r.sync(K, "FormatMessageW", 7, |e, a| format_message(e, a, true));
    r.sync(K, "IsDBCSLeadByte", 1, |_, _| Ret::V(0));
    r.sync(K, "IsDBCSLeadByteEx", 2, |_, _| Ret::V(0));
    r.sync(K, "IsBadCodePtr", 1, |e, a| Ret::V(!e.is_executable(a.get(0)) as u32));
    r.sync(K, "TerminateThread", 2, |e, a| {
        let tid = match e.objects.get(a.get(0)) {
            Some(Object::Thread(t)) => *t,
            _ => return Ret::V(0),
        };
        if let Some(t) = e.threads.get_mut(&tid) {
            t.exited = Some(a.get(1));
        }
        e.signal_gen += 1;
        Ret::V(1)
    });
    r.sync(K, "SetConsoleCtrlHandler", 2, |_, _| Ret::V(1));
    r.sync(K, "SetPriorityClass", 2, |_, _| Ret::V(1));
    r.sync(K, "GetPriorityClass", 1, |_, _| Ret::V(0x20)); // NORMAL_PRIORITY_CLASS
    r.sync(K, "Beep", 2, |_, _| Ret::V(1));
    r.sync(K, "DebugBreak", 0, |e, _| {
        e.log("DebugBreak ignored");
        Ret::V(0)
    });
    r.sync(K, "FatalAppExitA", 2, |e, a| {
        let m = e.g.cstr(a.get(1));
        e.stop(format!("FatalAppExit: {m}"));
        Ret::V(0)
    });
    r.sync(K, "GlobalSize", 1, |e, a| Ret::V(e.heap.size(a.get(0)).unwrap_or(0)));
    r.sync(K, "GetNumberFormatA", 6, |e, a| {
        let s = e.g.cstr(a.get(2));
        if a.get(5) == 0 {
            return Ret::V(s.len() as u32 + 1);
        }
        e.g.put_cstr(a.get(4), &s, a.get(5));
        Ret::V(s.len() as u32 + 1)
    });
    r.sync(K, "GetDiskFreeSpaceA", 5, |e, a| {
        for (i, v) in [8u32, 512, 0x10_0000, 0x20_0000].iter().enumerate() {
            if a.get(i + 1) != 0 {
                e.g.w32(a.get(i + 1), *v);
            }
        }
        Ret::V(1)
    });
    r.sync(K, "GetComputerNameA", 2, |e, a| {
        let cap = e.g.u32(a.get(1));
        e.g.put_cstr(a.get(0), "WEBPLAYER", cap);
        e.g.w32(a.get(1), 9);
        Ret::V(1)
    });
    r.sync(K, "CreateProcessA", 10, |e, _| {
        set_last_error(e, 2);
        Ret::V(0)
    });
    r.sync(K, "GetExitCodeProcess", 2, |e, a| {
        e.g.w32(a.get(1), 0);
        Ret::V(1)
    });
    r.sync("ADVAPI32.DLL", "GetUserNameA", 2, |e, a| {
        let cap = e.g.u32(a.get(1));
        e.g.put_cstr(a.get(0), "Player", cap);
        e.g.w32(a.get(1), 7);
        Ret::V(1)
    });
    // --------------------------------------------------------------- user32
    r.sync(U, "UnregisterClassA", 2, |e, a| {
        let n = if a.get(0) < 0x10000 { format!("#{}", a.get(0)) } else { e.g.cstr(a.get(0)) };
        let k = e.user.class_key(&n);
        Ret::V(e.user.classes.remove(&k).is_some() as u32)
    });
    r.sync(U, "MsgWaitForMultipleObjects", 5, |e, a| {
        let hs: Vec<u32> = (0..a.get(0)).map(|i| e.g.u32(a.get(1) + 4 * i)).collect();
        super::kernel32::msg_wait(e, &hs, a.get(2) != 0, a.get(3))
    });
    r.sync(U, "MsgWaitForMultipleObjectsEx", 5, |e, a| {
        let hs: Vec<u32> = (0..a.get(0)).map(|i| e.g.u32(a.get(1) + 4 * i)).collect();
        super::kernel32::msg_wait(e, &hs, a.get(4) & 1 != 0, a.get(2))
    });
    r.sync(U, "GetKeyboardState", 1, |e, a| {
        let bytes: Vec<u8> = e.user.keys.iter().map(|&k| if k { 0x80 } else { 0 }).collect();
        e.g.write(a.get(0), &bytes[..256]);
        Ret::V(1)
    });
    // MapVirtualKey: VK <-> scan code for the US layout (letters, digits, common keys)
    fn map_vk(code: u32, ty: u32) -> u32 {
        const SC: &[(u32, u32)] = &[
            (0x1B, 1), (0x31, 2), (0x32, 3), (0x33, 4), (0x34, 5), (0x35, 6), (0x36, 7), (0x37, 8), (0x38, 9), (0x39, 10), (0x30, 11),
            (0x08, 14), (0x09, 15), (0x51, 16), (0x57, 17), (0x45, 18), (0x52, 19), (0x54, 20), (0x59, 21), (0x55, 22), (0x49, 23),
            (0x4F, 24), (0x50, 25), (0x0D, 28), (0x11, 29), (0x41, 30), (0x53, 31), (0x44, 32), (0x46, 33), (0x47, 34), (0x48, 35),
            (0x4A, 36), (0x4B, 37), (0x4C, 38), (0x10, 42), (0x5A, 44), (0x58, 45), (0x43, 46), (0x56, 47), (0x42, 48), (0x4E, 49),
            (0x4D, 50), (0x20, 57), (0x25, 75), (0x27, 77), (0x26, 72), (0x28, 80),
        ];
        match ty {
            0 => SC.iter().find(|&&(v, _)| v == code).map_or(0, |&(_, s)| s),
            1 | 3 => SC.iter().find(|&&(_, s)| s == code).map_or(0, |&(v, _)| v),
            2 => match code {
                0x30..=0x39 | 0x41..=0x5A | 0x20 | 0x08 | 0x09 | 0x0D | 0x1B => code,
                _ => 0,
            },
            _ => 0,
        }
    }
    for name in ["MapVirtualKeyA", "MapVirtualKeyW"] {
        r.sync(U, name, 2, |_, a| Ret::V(map_vk(a.get(0), a.get(1))));
    }
    for name in ["MapVirtualKeyExA", "MapVirtualKeyExW"] {
        r.sync(U, name, 3, |_, a| Ret::V(map_vk(a.get(0), a.get(1))));
    }
    r.sync(U, "GetKeyboardLayout", 1, |_, _| Ret::V(0x0409_0409));
    r.sync(U, "LoadKeyboardLayoutW", 2, |_, _| Ret::V(0x0409_0409));
    r.sync(U, "LoadKeyboardLayoutA", 2, |_, _| Ret::V(0x0409_0409));
    r.sync(U, "GetKeyboardLayoutNameW", 1, |e, a| {
        e.g.put_wstr(a.get(0), "00000409", 9);
        Ret::V(1)
    });
    r.sync(U, "GetKeyboardLayoutNameA", 1, |e, a| {
        e.g.put_cstr(a.get(0), "00000409", 9);
        Ret::V(1)
    });
    // ToAscii(Ex)/ToUnicode: printable keys only (the games also get WM_CHAR)
    fn vk_char(vk: u32, keys: &[bool]) -> Option<u16> {
        let shift = keys[0x10];
        match vk {
            0x41..=0x5A => Some(if shift { vk } else { vk + 32 } as u16),
            0x30..=0x39 if !shift => Some(vk as u16),
            0x20 | 0x0D | 0x08 => Some(vk as u16),
            _ => None,
        }
    }
    r.sync(U, "ToAsciiEx", 6, |e, a| match vk_char(a.get(0), &e.user.keys) {
        Some(c) => {
            e.g.w16(a.get(3), c);
            Ret::V(1)
        }
        None => Ret::V(0),
    });
    r.sync(U, "ToAscii", 5, |e, a| match vk_char(a.get(0), &e.user.keys) {
        Some(c) => {
            e.g.w16(a.get(3), c);
            Ret::V(1)
        }
        None => Ret::V(0),
    });
    r.sync(U, "ToUnicode", 6, |e, a| match vk_char(a.get(0), &e.user.keys) {
        Some(c) if a.get(4) > 0 => {
            e.g.w16(a.get(3), c);
            Ret::V(1)
        }
        _ => Ret::V(0),
    });
    r.sync(U, "ToUnicodeEx", 7, |e, a| match vk_char(a.get(0), &e.user.keys) {
        Some(c) if a.get(4) > 0 => {
            e.g.w16(a.get(3), c);
            Ret::V(1)
        }
        _ => Ret::V(0),
    });
    r.sync(U, "PtInRect", 3, |e, a| {
        let p = a.get(0);
        let (l, t, rr, b) = (e.g.u32(p) as i32, e.g.u32(p + 4) as i32, e.g.u32(p + 8) as i32, e.g.u32(p + 12) as i32);
        let (x, y) = (a.i(1), a.i(2));
        Ret::V((x >= l && x < rr && y >= t && y < b) as u32)
    });
    r.sync(U, "CopyRect", 2, |e, a| {
        let v = e.g.slice(a.get(1), 16).to_vec();
        e.g.write(a.get(0), &v);
        Ret::V(1)
    });
    // windows sit at the screen origin: client, window and screen coordinates coincide
    r.sync(U, "MapWindowPoints", 4, |_, _| Ret::V(0));
    r.sync(U, "GetCursor", 0, |e, _| Ret::V(e.user.cursor_handle));
    r.sync(U, "DestroyIcon", 1, |_, _| Ret::V(1));
    r.sync(U, "CreateIconFromResourceEx", 7, |_, _| Ret::V(0x0003_1000));
    r.sync(U, "CreateIconFromResource", 4, |_, _| Ret::V(0x0003_1000));
    r.sync(U, "DrawIcon", 4, |_, _| Ret::V(1));
    r.sync(U, "CloseWindow", 1, |_, _| Ret::V(1));
    r.sync(U, "OpenIcon", 1, |_, _| Ret::V(1));
    r.sync(U, "MessageBeep", 1, |_, _| Ret::V(1));
    r.sync(U, "IsWindowUnicode", 1, |_, _| Ret::V(0));
    r.sync(U, "GetDlgCtrlID", 1, |_, _| Ret::V(0));
    r.sync(U, "IsClipboardFormatAvailable", 1, |_, _| Ret::V(0));
    r.sync(U, "EnumChildWindows", 3, |_, _| Ret::V(1));
    r.sync(U, "GetClassNameA", 3, |e, a| {
        let c = e.user.windows.get(&a.get(0)).map(|w| w.class.clone()).unwrap_or_default();
        Ret::V(e.g.put_cstr(a.get(1), &c, a.get(2)))
    });
    r.sync(U, "GetClassLongA", 2, |_, _| Ret::V(0));
    r.sync(U, "SetClassLongA", 3, |_, _| Ret::V(0));
    // ---------------------------------------------------------------- winmm
    const JOYERR_UNPLUGGED: u32 = 167;
    for (name, n) in [("joyGetPosEx", 2), ("joyGetPos", 2), ("joyGetDevCapsA", 3), ("joyGetDevCapsW", 3)] {
        r.sync(M, name, n, |_, _| Ret::V(JOYERR_UNPLUGGED));
    }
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
    register_batch2(r);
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
    // -------------------------------------------------------- OLE / automation
    r.sync("OLE32.DLL", "RegisterDragDrop", 2, |_, _| Ret::V(0));
    // no URL monikers: callers (Flash.ocx loading a movie) see the failure
    r.sync("OLE32.DLL", "CreateBindCtx", 2, |e, a| {
        if a.get(1) != 0 {
            e.g.w32(a.get(1), 0);
        }
        Ret::V(0x8007_000E) // E_OUTOFMEMORY
    });
    r.sync("URLMON.DLL", "CreateURLMoniker", 3, |e, a| {
        if a.get(2) != 0 {
            e.g.w32(a.get(2), 0);
        }
        Ret::V(0x8004_01E4) // MK_E_SYNTAX
    });
    r.sync("URLMON.DLL", "CreateURLMonikerEx", 4, |e, a| {
        if a.get(2) != 0 {
            e.g.w32(a.get(2), 0);
        }
        Ret::V(0x8004_01E4)
    });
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
    // menus are never shown: handles exist, edits succeed, items are unchecked and enabled
    r.sync(U, "CreateMenu", 0, |_, _| Ret::V(0x0009_0000));
    r.sync(U, "CreatePopupMenu", 0, |_, _| Ret::V(0x0009_0004));
    r.sync(U, "LoadMenuA", 2, |_, _| Ret::V(0x0009_0008));
    r.sync(U, "LoadMenuW", 2, |_, _| Ret::V(0x0009_0008));
    r.sync(U, "GetSubMenu", 2, |_, _| Ret::V(0x0009_000C));
    r.sync(U, "GetSystemMenu", 2, |_, _| Ret::V(0x0009_0010));
    r.sync(U, "GetMenuItemCount", 1, |_, _| Ret::V(0));
    r.sync(U, "GetMenuItemID", 2, |_, _| Ret::V(u32::MAX));
    r.sync(U, "GetMenuState", 3, |_, _| Ret::V(0));
    r.sync(U, "CheckMenuItem", 3, |_, _| Ret::V(0)); // previous state: MF_UNCHECKED
    r.sync(U, "EnableMenuItem", 3, |_, _| Ret::V(0)); // previous state: MF_ENABLED
    r.sync(U, "CheckMenuRadioItem", 5, |_, _| Ret::V(1));
    for (name, n) in [("AppendMenuA", 4), ("AppendMenuW", 4), ("InsertMenuA", 5), ("InsertMenuW", 5), ("ModifyMenuA", 5), ("ModifyMenuW", 5), ("DeleteMenu", 3), ("RemoveMenu", 3), ("SetMenuItemInfoA", 4), ("SetMenuItemInfoW", 4), ("InsertMenuItemA", 4), ("InsertMenuItemW", 4)] {
        r.sync(U, name, n, |_, _| Ret::V(1));
    }
    for (name, n) in [("GetMenuItemInfoA", 4), ("GetMenuItemInfoW", 4), ("GetMenuStringA", 5), ("GetMenuStringW", 5)] {
        r.sync(U, name, n, |_, _| Ret::V(0));
    }
    r.sync(U, "TrackPopupMenu", 7, |_, _| Ret::V(0));
    r.sync(U, "TrackPopupMenuEx", 6, |_, _| Ret::V(0));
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
    r.sync(s, "PathCompactPathExA", 4, |e, a| {
        let p = compact_path(&e.g.cstr(a.get(1)), a.get(2) as usize);
        e.g.put_cstr(a.get(0), &p, a.get(2));
        Ret::V(1)
    });
    r.sync(s, "PathCompactPathExW", 4, |e, a| {
        let p = compact_path(&e.g.wstr(a.get(1)), a.get(2) as usize);
        e.g.put_wstr(a.get(0), &p, a.get(2));
        Ret::V(1)
    });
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
