//! URL monikers over the virtual file system (URLMON.DLL, OLE32.DLL).
//!
//! Flash.ocx loads its movies through CreateBindCtx, RegisterBindStatusCallback,
//! CreateURLMoniker and IMoniker::BindToStorage, then reads the data from the
//! IStream handed to IBindStatusCallback::OnDataAvailable. Objects live in
//! guest memory as [vtable, refs, ...]. Like urlmon, an asynchronous bind
//! returns MK_S_ASYNCHRONOUS and delivers its notifications later from the
//! calling thread's message loop (a posted WM_TIMER whose callback is a
//! runtime thunk).

use super::user32::{Msg, WM_TIMER};
use super::{boxed, call_guest, ApiDef, ApiFn, Args, Conv, Registry, Ret};
use crate::gfx::{guid, new_object, vtable_in, Method};
use crate::process::{with, Emu};

const S_OK: u32 = 0;
const S_FALSE: u32 = 1;
const E_NOTIMPL: u32 = 0x8000_4001;
const E_NOINTERFACE: u32 = 0x8000_4002;
const E_POINTER: u32 = 0x8000_4003;
const STG_E_ACCESSDENIED: u32 = 0x8003_0005;
const MK_E_NOSTORAGE: u32 = 0x8004_01ED;
const MK_S_ASYNCHRONOUS: u32 = 0x0004_01E8;
const INET_E_RESOURCE_NOT_FOUND: u32 = 0x800C_0005;

const BINDF_ASYNCHRONOUS: u32 = 1;
const BINDSTATUS_BEGINDOWNLOADDATA: u32 = 4;
const BINDSTATUS_ENDDOWNLOADDATA: u32 = 6;
const BSCF_FIRST_LAST_FULL: u32 = 1 | 4 | 8;
const TYMED_ISTREAM: u32 = 4;

// IBindStatusCallback vtable slots
const BSC_ADDREF: u32 = 1;
const BSC_RELEASE: u32 = 2;
const BSC_ON_START_BINDING: u32 = 3;
const BSC_ON_PROGRESS: u32 = 6;
const BSC_ON_STOP_BINDING: u32 = 7;
const BSC_GET_BIND_INFO: u32 = 8;
const BSC_ON_DATA_AVAILABLE: u32 = 9;

/// OLE's own interfaces share the suffix C000-000000000046.
fn is_ole_iid(g: &[u8; 16], data1: u32) -> bool {
    g[..4] == data1.to_le_bytes() && g[4..8] == [0; 4] && g[8..] == [0xC0, 0, 0, 0, 0, 0, 0, 0x46]
}
const IID_ISEQUENTIALSTREAM: [u8; 16] = [0x30, 0x3A, 0x73, 0x0C, 0x1C, 0x2A, 0xCE, 0x11, 0xAD, 0xE5, 0x00, 0xAA, 0x00, 0x44, 0x77, 0x3D];
const IID_IBINDING: [u8; 16] = [0xC0, 0xC9, 0xEA, 0x79, 0xF9, 0xBA, 0xCE, 0x11, 0x8C, 0x82, 0x00, 0xAA, 0x00, 0x4B, 0xA9, 0x0B];
const CLSID_STDURLMONIKER: [u8; 16] = [0xE0, 0xC9, 0xEA, 0x79, 0xF9, 0xBA, 0xCE, 0x11, 0x8C, 0x82, 0x00, 0xAA, 0x00, 0x4B, 0xA9, 0x0B];

/// Kinds of objects, telling QueryInterface which IIDs each one answers.
#[derive(Clone, Copy)]
enum Kind {
    BindCtx,
    Moniker,
    Stream,
    Binding,
}

fn answers(kind: Kind, g: &[u8; 16]) -> bool {
    is_ole_iid(g, 0)
        || match kind {
            Kind::BindCtx => is_ole_iid(g, 0xE),
            // IMoniker, IPersistStream, IPersist
            Kind::Moniker => is_ole_iid(g, 0xF) || is_ole_iid(g, 0x109) || is_ole_iid(g, 0x10C),
            Kind::Stream => is_ole_iid(g, 0xC) || *g == IID_ISEQUENTIALSTREAM,
            Kind::Binding => *g == IID_IBINDING,
        }
}

fn query(e: &mut Emu, a: &Args, kind: Kind) -> Ret {
    let out = a.get(2);
    if out == 0 {
        return Ret::V(E_POINTER);
    }
    if answers(kind, &guid(e, a.get(1))) {
        add_ref(e, a);
        e.g.w32(out, a.get(0));
        Ret::V(S_OK)
    } else {
        e.g.w32(out, 0);
        Ret::V(E_NOINTERFACE)
    }
}

fn add_ref(e: &mut Emu, a: &Args) -> Ret {
    Ret::V(add_ref_obj(e, a.get(0)))
}

fn add_ref_obj(e: &mut Emu, o: u32) -> u32 {
    let n = e.g.u32(o + 4) + 1;
    e.g.w32(o + 4, n);
    n
}

fn release(e: &mut Emu, a: &Args) -> Ret {
    Ret::V(release_obj(e, a.get(0)))
}

/// Drops one reference; the last one frees the object (and a stream's data).
fn release_obj(e: &mut Emu, o: u32) -> u32 {
    let n = e.g.u32(o + 4).saturating_sub(1);
    e.g.w32(o + 4, n);
    if n == 0 {
        if e.dd.vtables.get("IStream") == Some(&e.g.u32(o)) {
            e.heap.free(e.g.u32(o + 8));
        }
        e.heap.free(o);
    }
    n
}

fn not_impl(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(E_NOTIMPL)
}
fn ok(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(S_OK)
}

/// A COM method table with the given asynchronous slots patched in.
fn table(e: &mut Emu, iface: &'static str, methods: &[Method], asynch: &[(u32, &str, u32, fn(Args) -> super::ApiFuture)]) -> u32 {
    let fresh = !e.dd.vtables.contains_key(iface);
    let vt = vtable_in(e, "URLMON.DLL", iface, methods);
    if fresh {
        for &(slot, name, nargs, f) in asynch {
            // a distinct name: the synchronous placeholder already owns "{iface}::{name}"
            let t = e.thunk_custom("URLMON.DLL", &format!("{iface}::{name} (async)"), ApiDef { nargs, conv: Conv::Stdcall, func: ApiFn::Async(f) });
            e.g.w32(vt + 4 * slot, t);
        }
    }
    vt
}

// ------------------------------------------------------------- IBindCtx ---

fn bind_ctx_vtable(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| query(e, a, Kind::BindCtx)),
        ("AddRef", 1, add_ref),
        ("Release", 1, release),
        ("RegisterObjectBound", 2, ok),
        ("RevokeObjectBound", 2, ok),
        ("ReleaseBoundObjects", 1, ok),
        ("SetBindOptions", 2, ok),
        ("GetBindOptions", 2, not_impl),
        ("GetRunningObjectTable", 2, not_impl),
        ("RegisterObjectParam", 3, ok),
        ("GetObjectParam", 3, |e, a| {
            if a.get(2) != 0 {
                e.g.w32(a.get(2), 0);
            }
            Ret::V(E_NOTIMPL)
        }),
        ("EnumObjectParam", 2, not_impl),
        ("RevokeObjectParam", 2, ok),
    ];
    table(e, "IBindCtx", M, &[])
}

/// The bind status callback registered on a bind context of ours (+8).
fn registered_callback(e: &Emu, pbc: u32) -> u32 {
    if pbc != 0 && e.dd.vtables.get("IBindCtx") == Some(&e.g.u32(pbc)) {
        e.g.u32(pbc + 8)
    } else {
        0
    }
}

// ------------------------------------------------------------- IMoniker ---

fn moniker_vtable(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| query(e, a, Kind::Moniker)),
        ("AddRef", 1, add_ref),
        ("Release", 1, release),
        ("GetClassID", 2, |e, a| {
            e.g.write(a.get(1), &CLSID_STDURLMONIKER);
            Ret::V(S_OK)
        }),
        ("IsDirty", 1, |_, _| Ret::V(S_FALSE)),
        ("Load", 2, not_impl),
        ("Save", 3, not_impl),
        ("GetSizeMax", 2, not_impl),
        ("BindToObject", 5, not_impl),
        ("BindToStorage", 5, not_impl),
        ("Reduce", 5, |_, _| Ret::V(0x0004_01E2)), // MK_S_REDUCED_TO_SELF
        ("ComposeWith", 4, not_impl),
        ("Enum", 3, |e, a| {
            e.g.w32(a.get(2), 0);
            Ret::V(S_OK)
        }),
        ("IsEqual", 2, |e, a| {
            let other = a.get(1);
            let same = other != 0 && e.g.u32(other) == e.g.u32(a.get(0)) && moniker_url(e, other) == moniker_url(e, a.get(0));
            Ret::V(if same { S_OK } else { S_FALSE })
        }),
        ("Hash", 2, |e, a| {
            let h = moniker_url(e, a.get(0)).to_ascii_lowercase().bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
            e.g.w32(a.get(1), h);
            Ret::V(S_OK)
        }),
        ("IsRunning", 4, |_, _| Ret::V(S_FALSE)),
        ("GetTimeOfLastChange", 4, not_impl),
        ("Inverse", 2, not_impl),
        ("CommonPrefixWith", 3, not_impl),
        ("RelativePathTo", 3, not_impl),
        ("GetDisplayName", 4, |e, a| {
            let url = moniker_url(e, a.get(0));
            let p = wide_alloc(e, &url);
            e.g.w32(a.get(3), p);
            Ret::V(S_OK)
        }),
        ("ParseDisplayName", 6, not_impl),
        ("IsSystemMoniker", 2, |e, a| {
            e.g.w32(a.get(1), 6); // MKSYS_URLMONIKER
            Ret::V(S_OK)
        }),
    ];
    table(e, "IMoniker", M, &[(9, "BindToStorage", 5, |a| boxed(bind_to_storage(a)))])
}

fn wide_alloc(e: &mut Emu, s: &str) -> u32 {
    let n = s.encode_utf16().count() as u32 + 1;
    let p = e.alloc(2 * n);
    e.g.put_wstr(p, s, n);
    p
}

fn moniker_url(e: &Emu, m: u32) -> String {
    e.g.wstr(e.g.u32(m + 8))
}

fn new_moniker(e: &mut Emu, url: &str) -> u32 {
    let vt = moniker_vtable(e);
    let m = new_object(e, vt, 12);
    e.g.w32(m + 4, 1);
    let s = wide_alloc(e, url);
    e.g.w32(m + 8, s);
    m
}

/// "file:///C:/dir/a%20b.swf", "file://C|\dir" or a plain path -> a DOS path.
fn url_to_path(url: &str) -> String {
    let mut s = url.trim();
    if s.len() >= 5 && s[..5].eq_ignore_ascii_case("file:") {
        s = s[5..].trim_start_matches(['/', '\\']);
    }
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v as char);
                i += 3;
                continue;
            }
        }
        out.push(match b[i] {
            b'/' => '\\',
            b'|' if i == 1 => ':',
            c => c as char,
        });
        i += 1;
    }
    out
}

/// Resolves "url" against the context moniker's URL when it is relative.
fn combine(base: Option<String>, url: &str) -> String {
    let absolute = url.contains(':') || url.starts_with(['\\', '/']);
    match base {
        Some(b) if !absolute => {
            let b = url_to_path(&b);
            match b.rfind('\\') {
                Some(i) => format!("{}\\{}", &b[..i], url_to_path(url)),
                None => url.to_string(),
            }
        }
        _ => url.to_string(),
    }
}

// -------------------------------------------------------------- IStream ---

fn stream_vtable(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| query(e, a, Kind::Stream)),
        ("AddRef", 1, add_ref),
        ("Release", 1, release),
        ("Read", 4, |e, a| {
            let s = a.get(0);
            let (data, size, pos) = (e.g.u32(s + 8), e.g.u32(s + 12), e.g.u32(s + 16));
            let n = a.get(2).min(size.saturating_sub(pos));
            if n > 0 {
                let mut buf = vec![0u8; n as usize];
                e.g.read(data + pos, &mut buf);
                e.g.write(a.get(1), &buf);
            }
            e.g.w32(s + 16, pos + n);
            if a.get(3) != 0 {
                e.g.w32(a.get(3), n);
            }
            Ret::V(if n == a.get(2) { S_OK } else { S_FALSE })
        }),
        ("Write", 4, |_, _| Ret::V(STG_E_ACCESSDENIED)),
        ("Seek", 5, |e, a| {
            let s = a.get(0);
            let off = ((a.get(2) as u64) << 32 | a.get(1) as u64) as i64;
            let base = match a.get(3) {
                0 => 0,
                1 => e.g.u32(s + 16) as i64,
                _ => e.g.u32(s + 12) as i64,
            };
            let pos = (base + off).clamp(0, u32::MAX as i64) as u32;
            e.g.w32(s + 16, pos);
            if a.get(4) != 0 {
                e.g.w64(a.get(4), pos as u64);
            }
            Ret::V(S_OK)
        }),
        ("SetSize", 3, |_, _| Ret::V(STG_E_ACCESSDENIED)),
        ("CopyTo", 6, not_impl),
        ("Commit", 2, ok),
        ("Revert", 1, ok),
        ("LockRegion", 6, not_impl),
        ("UnlockRegion", 6, not_impl),
        ("Stat", 3, |e, a| {
            let p = a.get(1);
            e.g.fill(p, 72, 0);
            e.g.w32(p + 4, 2); // STGTY_STREAM
            e.g.w64(p + 8, e.g.u32(a.get(0) + 12) as u64);
            Ret::V(S_OK)
        }),
        ("Clone", 2, not_impl),
    ];
    table(e, "IStream", M, &[])
}

fn new_stream(e: &mut Emu, data: &[u8]) -> u32 {
    let vt = stream_vtable(e);
    let s = new_object(e, vt, 20);
    let buf = e.alloc(data.len().max(1) as u32);
    e.g.write(buf, data);
    e.g.w32(s + 4, 1);
    e.g.w32(s + 8, buf);
    e.g.w32(s + 12, data.len() as u32);
    e.g.w32(s + 16, 0);
    s
}

// ------------------------------------------------------------- IBinding ---

fn new_binding(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| query(e, a, Kind::Binding)),
        ("AddRef", 1, add_ref),
        ("Release", 1, release),
        ("Abort", 1, ok),
        ("Suspend", 1, ok),
        ("Resume", 1, ok),
        ("SetPriority", 2, ok),
        ("GetPriority", 2, |e, a| {
            e.g.w32(a.get(1), 0);
            Ret::V(S_OK)
        }),
        ("GetBindResult", 5, |e, a| {
            if a.get(2) != 0 {
                e.g.w32(a.get(2), 0);
            }
            if a.get(3) != 0 {
                e.g.w32(a.get(3), 0);
            }
            Ret::V(S_OK)
        }),
    ];
    let vt = table(e, "IBinding", M, &[]);
    let b = new_object(e, vt, 8);
    e.g.w32(b + 4, 1);
    b
}

// -------------------------------------------------------------- binding ---

/// Calls method "slot" of the guest COM object "obj".
async fn call_method(obj: u32, slot: u32, args: &[u32]) -> u32 {
    let f = with(|e| e.g.u32(e.g.u32(obj) + 4 * slot));
    let mut v = vec![obj];
    v.extend_from_slice(args);
    call_guest(f, v).await
}

/// IMoniker::BindToStorage(this, pbc, pmkToLeft, riid, ppv)
async fn bind_to_storage(a: Args) -> Ret {
    let prep = with(|e| {
        let ppv = a.get(4);
        if ppv == 0 {
            return Err(E_POINTER);
        }
        e.g.w32(ppv, 0);
        let iid = guid(e, a.get(3));
        if !is_ole_iid(&iid, 0xC) && iid != IID_ISEQUENTIALSTREAM {
            return Err(MK_E_NOSTORAGE);
        }
        let url = moniker_url(e, a.get(0));
        let path = url_to_path(&url);
        let key = e.vfs.file_key(&path);
        let Some(data) = e.vfs.data(&key).map(|d| d.to_vec()) else {
            e.log(&format!("BindToStorage({url}): not found"));
            return Err(INET_E_RESOURCE_NOT_FOUND);
        };
        e.log(&format!("BindToStorage({url}): {} bytes", data.len()));
        let stream = new_stream(e, &data);
        Ok((stream, registered_callback(e, a.get(1)), data.len() as u32, e.g.u32(a.get(0) + 8)))
    });
    let (stream, cb, size, url) = match prep {
        Ok(v) => v,
        Err(hr) => return Ret::V(hr),
    };
    if cb == 0 {
        with(|e| e.g.w32(a.get(4), stream));
        return Ret::V(S_OK);
    }
    // the binding keeps the callback alive until OnStopBinding
    call_method(cb, BSC_ADDREF, &[]).await;
    let (pflags, info) = with(|e| {
        let pflags = e.alloc(4);
        let info = e.alloc(84);
        e.g.w32(info, 84);
        (pflags, info)
    });
    call_method(cb, BSC_GET_BIND_INFO, &[pflags, info]).await;
    let flags = with(|e| {
        let f = e.g.u32(pflags);
        e.heap.free(pflags);
        e.heap.free(info);
        f
    });
    // the delivery record: [callback, stream, url, size]
    let rec = with(|e| {
        let rec = e.alloc(16);
        for (i, v) in [cb, stream, url, size].into_iter().enumerate() {
            e.g.w32(rec + 4 * i as u32, v);
        }
        rec
    });
    if flags & BINDF_ASYNCHRONOUS != 0 {
        with(|e| {
            let thunk = e.thunk_custom(
                "URLMON.DLL",
                "deliver binding (async)",
                ApiDef { nargs: 4, conv: Conv::Stdcall, func: ApiFn::Async(|a| boxed(deliver(a.get(2)))) },
            );
            let time = e.host.now_ms() as u32;
            let tid = e.current;
            if let Some(t) = e.threads.get_mut(&tid) {
                t.messages.push_back(Msg { hwnd: 0, message: WM_TIMER, wparam: rec, lparam: thunk, time });
            }
        });
        return Ret::V(MK_S_ASYNCHRONOUS);
    }
    // synchronous: the caller also gets the stream
    with(|e| add_ref_obj(e, stream));
    deliver(rec).await;
    with(|e| e.g.w32(a.get(4), stream));
    Ret::V(S_OK)
}

/// Runs a binding's notifications: start, progress, all data, stop.
async fn deliver(rec: u32) -> Ret {
    let (cb, stream, url, size, binding, fmt, med) = with(|e| {
        let r = |i: u32| e.g.u32(rec + 4 * i);
        let (cb, stream, url, size) = (r(0), r(1), r(2), r(3));
        let binding = new_binding(e);
        // FORMATETC { cf 0, ptd 0, DVASPECT_CONTENT, lindex -1, TYMED_ISTREAM }
        let fmt = e.alloc(20);
        e.g.w32(fmt + 8, 1);
        e.g.w32(fmt + 12, u32::MAX);
        e.g.w32(fmt + 16, TYMED_ISTREAM);
        // STGMEDIUM { TYMED_ISTREAM, stream, no release object }
        let med = e.alloc(12);
        e.g.w32(med, TYMED_ISTREAM);
        e.g.w32(med + 4, stream);
        (cb, stream, url, size, binding, fmt, med)
    });
    call_method(cb, BSC_ON_START_BINDING, &[0, binding]).await;
    call_method(cb, BSC_ON_PROGRESS, &[0, size, BINDSTATUS_BEGINDOWNLOADDATA, url]).await;
    call_method(cb, BSC_ON_PROGRESS, &[size, size, BINDSTATUS_ENDDOWNLOADDATA, url]).await;
    call_method(cb, BSC_ON_DATA_AVAILABLE, &[BSCF_FIRST_LAST_FULL, size, fmt, med]).await;
    call_method(cb, BSC_ON_STOP_BINDING, &[S_OK, 0]).await;
    call_method(cb, BSC_RELEASE, &[]).await;
    with(|e| {
        e.heap.free(fmt);
        e.heap.free(med);
        e.heap.free(rec);
        release_obj(e, binding);
        release_obj(e, stream);
    });
    Ret::V(0)
}

pub fn register(r: &mut Registry) {
    r.sync("OLE32.DLL", "CreateBindCtx", 2, |e, a| {
        let vt = bind_ctx_vtable(e);
        let b = new_object(e, vt, 12);
        e.g.w32(b + 4, 1);
        e.g.w32(a.get(1), b);
        Ret::V(S_OK)
    });
    // RegisterBindStatusCallback(pbc, pbsc, ppbscPrevious, reserved)
    r.sync("URLMON.DLL", "RegisterBindStatusCallback", 4, |e, a| {
        let pbc = a.get(0);
        if a.get(2) != 0 {
            e.g.w32(a.get(2), registered_callback(e, pbc));
        }
        if registered_callback(e, pbc) != 0 || e.dd.vtables.get("IBindCtx") == Some(&e.g.u32(pbc)) {
            e.g.w32(pbc + 8, a.get(1));
        }
        Ret::V(S_OK)
    });
    r.sync("URLMON.DLL", "RevokeBindStatusCallback", 2, |e, a| {
        if registered_callback(e, a.get(0)) == a.get(1) && a.get(1) != 0 {
            e.g.w32(a.get(0) + 8, 0);
        }
        Ret::V(S_OK)
    });
    // CreateURLMoniker(pmkContext, szURL, ppmk) / CreateURLMonikerEx(..., flags)
    fn create(e: &mut Emu, a: &Args) -> Ret {
        let base = (a.get(0) != 0 && e.dd.vtables.get("IMoniker") == Some(&e.g.u32(a.get(0)))).then(|| moniker_url(e, a.get(0)));
        let url = combine(base, &e.g.wstr(a.get(1)));
        let m = new_moniker(e, &url);
        e.g.w32(a.get(2), m);
        Ret::V(S_OK)
    }
    r.sync("URLMON.DLL", "CreateURLMoniker", 3, create);
    r.sync("URLMON.DLL", "CreateURLMonikerEx", 4, create);
    // task memory is the process heap
    r.sync("OLE32.DLL", "CoTaskMemAlloc", 1, |e, a| Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(0), false).unwrap_or(0)));
    r.sync("OLE32.DLL", "CoTaskMemRealloc", 2, |e, a| {
        Ret::V(if a.get(0) == 0 { e.heap.alloc(&e.g, &mut e.vm, a.get(1), false) } else { e.heap.realloc(&e.g, &mut e.vm, a.get(0), a.get(1), false) }.unwrap_or(0))
    });
    r.sync("OLE32.DLL", "CoTaskMemFree", 1, |e, a| {
        if a.get(0) != 0 {
            e.heap.free(a.get(0));
        }
        Ret::V(0)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_become_paths() {
        assert_eq!(url_to_path("file:///C:/Games/Heavy%20Weapon/images/intro.swf"), "C:\\Games\\Heavy Weapon\\images\\intro.swf");
        assert_eq!(url_to_path("file://C|\\x\\y.swf"), "C:\\x\\y.swf");
        assert_eq!(url_to_path("images\\intro.swf"), "images\\intro.swf");
        assert_eq!(combine(Some("file:///C:/Games/a.swf".into()), "b.swf"), "C:\\Games\\b.swf");
        assert_eq!(combine(Some("C:\\Games\\a.swf".into()), "D:\\c.swf"), "D:\\c.swf");
    }
}
