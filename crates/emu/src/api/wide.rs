//! UTF-16 ("W") variants of APIs that are implemented in their ANSI form.
//!
//! Most W functions differ from their A twin only in string arguments; they
//! are routed to the A implementation with those arguments converted
//! (w2a!).  Functions without string arguments are plain aliases, and the
//! few with string or struct outputs are written out here.

use super::{lookup_api, set_last_error, ApiFn, Args, Registry, Ret};
use crate::process::Emu;

const K: &str = "KERNEL32.DLL";
const U: &str = "USER32.DLL";
const G: &str = "GDI32.DLL";
const SH: &str = "SHELL32.DLL";
const M: &str = "WINMM.DLL";

/// Call the A implementation of "a_name" with the UTF-16 strings at the given
/// argument positions converted to 8-bit strings (values below 0x10000 are
/// resource ids/atoms and pass through).
pub fn call_a(e: &mut Emu, a: &Args, dll: &str, a_name: &str, strings: &[usize]) -> Ret {
    let Some(def) = lookup_api(dll, a_name) else {
        e.stop(format!("{dll}!{a_name} is missing (needed by its W variant)"));
        return Ret::V(0);
    };
    let ApiFn::Sync(f) = def.func else {
        e.stop(format!("{dll}!{a_name} is asynchronous; no W adapter"));
        return Ret::V(0);
    };
    let mut args = Args { esp: a.esp, v: a.v.clone() };
    let mut temps = Vec::new();
    for &i in strings {
        let p = a.get(i);
        if p >= 0x10000 {
            let s = e.g.wstr(p);
            let t = e.alloc_cstr(&s);
            temps.push(t);
            args.v[i] = t;
        }
    }
    let r = f(e, &args);
    for t in temps {
        e.heap.free(t);
    }
    r
}

/// Register W as A with these string arguments converted.
macro_rules! w2a {
    ($r:expr, $dll:expr, $w:literal, $a:literal, [$($i:expr),*]) => {
        $r.like($dll, $w, $a, |e, a| call_a(e, a, $dll, $a, &[$($i),*]))
    };
}

/// Copy a Rust string to a W output buffer of "cap" characters; returns the
/// length without the terminator, or the required size if it does not fit.
fn ret_w(e: &Emu, buf: u32, cap: u32, s: &str) -> Ret {
    let n = s.encode_utf16().count() as u32;
    if n >= cap || buf == 0 {
        return Ret::V(n + 1);
    }
    e.g.put_wstr(buf, s, cap);
    Ret::V(n)
}

pub fn register(r: &mut Registry) {
    // ------------------------------------------------- user32: no strings
    for (w, a) in [
        ("GetMessageW", "GetMessageA"),
        ("PeekMessageW", "PeekMessageA"),
        ("DispatchMessageW", "DispatchMessageA"),
        ("PostMessageW", "PostMessageA"),
        ("PostThreadMessageW", "PostThreadMessageA"),
        ("CallWindowProcW", "CallWindowProcA"),
        ("IsDialogMessageW", "IsDialogMessageA"),
        ("SystemParametersInfoW", "SystemParametersInfoA"),
        ("LoadIconW", "LoadIconA"),
        ("LoadCursorW", "LoadCursorA"),
        ("LoadImageW", "LoadImageA"),
        ("DrawTextW", "DrawTextA"),
        ("DrawTextExW", "DrawTextExA"),
        ("ChangeDisplaySettingsW", "ChangeDisplaySettingsA"),
        ("GetClassLongW", "GetClassLongA"),
        ("SetClassLongW", "SetClassLongA"),
    ] {
        if lookup_registered(r, U, a) {
            r.alias(U, w, a);
        }
    }
    // --------------------------------------------- user32: string arguments
    w2a!(r, U, "SetWindowTextW", "SetWindowTextA", [1]);
    w2a!(r, U, "RegisterWindowMessageW", "RegisterWindowMessageA", [0]);
    w2a!(r, U, "UnregisterClassW", "UnregisterClassA", [0]);
    w2a!(r, U, "GetClassInfoW", "GetClassInfoA", [1]);
    w2a!(r, U, "GetClassInfoExW", "GetClassInfoExA", [1]);
    r.sync(U, "GetWindowTextW", 3, |e, a| {
        let t = e.user.windows.get(&a.get(0)).map(|w| w.title.clone()).unwrap_or_default();
        if a.get(2) == 0 {
            return Ret::V(0);
        }
        e.g.put_wstr(a.get(1), &t, a.get(2));
        Ret::V((t.encode_utf16().count() as u32).min(a.get(2) - 1))
    });
    r.sync(U, "GetWindowTextLengthW", 1, |e, a| Ret::V(e.user.windows.get(&a.get(0)).map_or(0, |w| w.title.encode_utf16().count() as u32)));
    // DEVMODEW: the 32-character device and form names are 64 bytes each, so
    // dmSpecVersion..dmCollate move by 32 bytes and dmLogPixels.. by 64
    r.sync(U, "EnumDisplaySettingsW", 3, |e, a| {
        let tmp = e.alloc(220);
        let args = Args { esp: a.esp, v: vec![0, a.get(1), tmp] };
        let Some(def) = lookup_api(U, "EnumDisplaySettingsA") else { return Ret::V(0) };
        let ApiFn::Sync(f) = def.func else { return Ret::V(0) };
        let r = f(e, &args);
        if r == Ret::V(1) {
            let p = a.get(2);
            let head = e.g.slice(tmp + 32, 38).to_vec();
            let tail = e.g.slice(tmp + 102, 54).to_vec();
            e.g.fill(p, 220, 0);
            e.g.write(p + 64, &head);
            e.g.write(p + 166, &tail);
            e.g.w16(p + 68, 220);
        }
        e.heap.free(tmp);
        r
    });
    r.cdecl(U, "wsprintfW", |e, a| {
        let fmt = e.g.wstr(a.get(1));
        let f8 = e.alloc_cstr(&fmt);
        let s = super::user32::format_printf(e, f8, a.addr(2), true);
        e.heap.free(f8);
        e.g.put_wstr(a.get(0), &s, 1025);
        Ret::V(s.encode_utf16().count() as u32)
    });
    // ----------------------------------------------------- kernel32: files
    w2a!(r, K, "DeleteFileW", "DeleteFileA", [0]);
    w2a!(r, K, "CreateDirectoryW", "CreateDirectoryA", [0]);
    w2a!(r, K, "RemoveDirectoryW", "RemoveDirectoryA", [0]);
    w2a!(r, K, "GetDriveTypeW", "GetDriveTypeA", [0]);
    w2a!(r, K, "GetFileAttributesW", "GetFileAttributesA", [0]);
    w2a!(r, K, "SetFileAttributesW", "SetFileAttributesA", [0]);
    w2a!(r, K, "CopyFileW", "CopyFileA", [0, 1]);
    w2a!(r, K, "MoveFileW", "MoveFileA", [0, 1]);
    w2a!(r, K, "MoveFileExW", "MoveFileExA", [0, 1]);
    w2a!(r, K, "CreateFileMappingW", "CreateFileMappingA", [5]);
    w2a!(r, K, "OutputDebugStringW", "OutputDebugStringA", [0]);
    w2a!(r, K, "CreateSemaphoreW", "CreateSemaphoreA", [3]);
    w2a!(r, K, "FindResourceW", "FindResourceA", [1, 2]);
    w2a!(r, K, "FindResourceExW", "FindResourceExA", [1, 2]);
    r.sync(K, "FindFirstFileW", 2, |e, a| {
        let p = e.g.wstr(a.get(0));
        super::kernel32::find_first(e, &p, a.get(1), true)
    });
    r.sync(K, "FindNextFileW", 2, |e, a| Ret::V(super::kernel32::find_next_ex(e, a.get(0), a.get(1), true) as u32));
    r.sync(K, "GetTempPathW", 2, |e, a| ret_w(e, a.get(1), a.get(0), "C:\\WINDOWS\\Temp\\"));
    r.sync(K, "GetTempFileNameW", 4, |e, a| {
        let dir = e.g.wstr(a.get(0));
        let pre: String = e.g.wstr(a.get(1)).chars().take(3).collect();
        let n = if a.get(2) != 0 { a.get(2) } else { 1 + (e.host.now_ms() as u32 & 0xFFF) };
        let name = format!("{}\\{pre}{n:X}.tmp", dir.trim_end_matches('\\'));
        e.g.put_wstr(a.get(3), &name, 260);
        Ret::V(n)
    });
    // OSVERSIONINFOW(EX): Windows XP SP3
    r.sync(K, "GetVersionExW", 1, |e, a| {
        let p = a.get(0);
        let size = e.g.u32(p);
        e.g.w32(p + 4, 5);
        e.g.w32(p + 8, 1);
        e.g.w32(p + 12, 2600);
        e.g.w32(p + 16, 2);
        e.g.put_wstr(p + 20, "Service Pack 3", 128);
        if size >= 284 {
            e.g.w16(p + 276, 3);
        }
        Ret::V(1)
    });
    // -------------------------------------------------------- gdi / shell
    if lookup_registered(r, G, "CreateFontA") {
        w2a!(r, G, "CreateFontW", "CreateFontA", [13]);
    }
    if lookup_registered(r, G, "TextOutA") {
        r.sync(G, "TextOutW", 5, |_, _| Ret::V(1));
    }
    r.sync(G, "GetTextExtentPoint32W", 4, |e, a| {
        // an 8x16 cell font: enough for layout code that only needs a size
        e.g.w32(a.get(3), 8 * a.get(2));
        e.g.w32(a.get(3) + 4, 16);
        Ret::V(1)
    });
    w2a!(r, SH, "ShellExecuteW", "ShellExecuteA", [1, 2, 3, 4]);
    r.sync(M, "mciSendCommandW", 4, |_, _| Ret::V(0x100 + 50)); // MCIERR_DEVICE_NOT_INSTALLED
    r.sync(M, "mciSendStringW", 4, |_, _| Ret::V(0x100 + 50));
    let _ = set_last_error;
}

fn lookup_registered(r: &Registry, dll: &str, name: &str) -> bool {
    r.contains(dll, name)
}
