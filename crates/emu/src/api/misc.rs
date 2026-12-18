//! Small DLLs: ole32, oleaut32, shell32, wininet, wsock32, msacm32, msvcrt, version.

use super::{set_last_error, Registry, Ret};

pub fn register(r: &mut Registry) {
    let ole = "OLE32.DLL";
    r.sync(ole, "CoInitialize", 1, |_, _| Ret::V(0));
    r.sync(ole, "CoInitializeEx", 2, |_, _| Ret::V(0));
    r.sync(ole, "CoUninitialize", 0, |_, _| Ret::V(0));
    r.sync(ole, "CoCreateInstance", 5, |e, a| {
        let clsid = crate::gfx::guid_str(&crate::gfx::guid(e, a.get(0)));
        if crate::sound::is_directsound_clsid(&clsid) && a.get(4) != 0 {
            let obj = crate::sound::create_object(e);
            e.g.w32(a.get(4), obj);
            return Ret::V(0);
        }
        if a.get(4) != 0 {
            e.g.w32(a.get(4), 0);
        }
        e.log(&format!("CoCreateInstance({clsid}): class not registered"));
        Ret::V(0x8004_0154) // REGDB_E_CLASSNOTREG
    });
    let oa = "OLEAUT32.DLL";
    r.sync(oa, "SysAllocString", 1, |e, a| {
        let s = e.g.wstr(a.get(0));
        let units: Vec<u16> = s.encode_utf16().collect();
        let p = e.alloc(4 + 2 * units.len() as u32 + 2);
        e.g.w32(p, 2 * units.len() as u32);
        for (i, u) in units.iter().enumerate() {
            e.g.w16(p + 4 + 2 * i as u32, *u);
        }
        Ret::V(p + 4)
    });
    r.sync(oa, "SysFreeString", 1, |e, a| {
        if a.get(0) != 0 {
            e.heap.free(a.get(0) - 4);
        }
        Ret::V(0)
    });
    r.sync(oa, "VariantClear", 1, |e, a| {
        e.g.fill(a.get(0), 16, 0);
        Ret::V(0)
    });
    let sh = "SHELL32.DLL";
    r.sync(sh, "ShellExecuteA", 6, |e, a| {
        let f = e.g.cstr(a.get(2));
        e.log(&format!("ShellExecute({f}) ignored"));
        Ret::V(42)
    });
    r.sync(sh, "SHGetFolderPathA", 5, |e, a| {
        e.g.put_cstr(a.get(4), "C:\\Documents and Settings\\All Users\\Application Data", 260);
        Ret::V(0)
    });
    let shf = "SHFOLDER.DLL";
    r.sync(shf, "SHGetFolderPathA", 5, |e, a| {
        e.g.put_cstr(a.get(4), "C:\\Documents and Settings\\All Users\\Application Data", 260);
        Ret::V(0)
    });
    let inet = "WININET.DLL";
    for (name, n) in [("InternetOpenA", 5), ("InternetConnectA", 8), ("HttpOpenRequestA", 8), ("HttpSendRequestA", 5), ("HttpQueryInfoA", 5), ("InternetReadFile", 4), ("InternetCloseHandle", 1), ("InternetOpenUrlA", 6)] {
        r.sync(inet, name, n, |e, _| {
            set_last_error(e, 12029); // ERROR_INTERNET_CANNOT_CONNECT
            Ret::V(0)
        });
    }
    let ws = "WSOCK32.DLL";
    r.sync(ws, "WSAStartup", 2, |_, _| Ret::V(10091)); // WSASYSNOTREADY: no networking
    r.sync(ws, "WSACleanup", 0, |_, _| Ret::V(0));
    r.sync(ws, "WSAGetLastError", 0, |_, _| Ret::V(10091));
    for (name, n) in [("socket", 3), ("connect", 3), ("send", 4), ("recv", 4), ("select", 5), ("ioctlsocket", 3), ("gethostbyname", 1), ("closesocket", 1), ("inet_addr", 1)] {
        r.sync(ws, name, n, |_, _| Ret::V(u32::MAX));
    }
    r.sync(ws, "htons", 1, |_, a| Ret::V((a.get(0) as u16).swap_bytes() as u32));
    r.sync(ws, "__WSAFDIsSet", 2, |_, _| Ret::V(0));
    let acm = "MSACM32.DLL";
    r.sync(acm, "acmStreamSize", 4, |_, _| Ret::V(0x2B)); // MMSYSERR_NOTSUPPORTED-ish
    let ver = "VERSION.DLL";
    r.sync(ver, "GetFileVersionInfoSizeA", 2, |_, _| Ret::V(0));
    let acm = "MSACM32.DLL";
    for (name, n) in [("acmStreamOpen", 8), ("acmStreamClose", 2), ("acmStreamPrepareHeader", 3), ("acmStreamUnprepareHeader", 3), ("acmStreamConvert", 3)] {
        r.sync(acm, name, n, |_, _| Ret::V(512)); // ACMERR_NOTPOSSIBLE
    }
}
