//! KERNEL32.dll

use x86jit::abi;

use super::{boxed, call_guest, set_last_error, Object, Registry, Ret};
use crate::pe;
use crate::process::{with, Emu};
use crate::thread::{Thread, Wait};
use crate::vfs::{FindState, OpenFile};

const K: &str = "KERNEL32.DLL";
pub const INVALID_HANDLE: u32 = 0xFFFF_FFFF;
const STD_IN: u32 = 0xFFFF_FFF6;
const STD_OUT: u32 = 0xFFFF_FFF5;
const STD_ERR: u32 = 0xFFFF_FFF4;
pub const PROCESS_HEAP: u32 = 0x0015_0000;
const CURRENT_PROCESS: u32 = 0xFFFF_FFFF;
const CURRENT_THREAD: u32 = 0xFFFF_FFFE;
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
pub const ERROR_NO_MORE_FILES: u32 = 18;
pub const ERROR_ALREADY_EXISTS: u32 = 183;
const WAIT_TIMEOUT: u32 = 0x102;

pub fn now(e: &Emu) -> f64 {
    e.host.now_ms()
}

// ---------------------------------------------------------------- process ---

/// Create PEB/TEB/process parameters and the main thread; returns its tid.
/// Create the main thread.  DLLs the exe imports (`init_dlls`, dependencies
/// first) get DllMain(PROCESS_ATTACH) on that thread before the exe entry
/// runs; packed DLLs (bass.dll) unpack themselves there.
pub fn setup_process(e: &mut Emu, exe_base: u32, exe_path: &str, init_dlls: Vec<u32>) -> u32 {
    e.image_base = exe_base;
    e.cmdline = format!("\"{exe_path}\"");
    let peb = e.misc_alloc(0x400);
    e.peb = peb;
    e.g.w32(peb + 0x08, exe_base);
    e.g.w32(peb + 0x18, PROCESS_HEAP);
    e.g.w32(peb + 0xA4, 5); // OSMajorVersion (XP)
    e.g.w32(peb + 0xA8, 1);
    let m = &e.modules[pe::find_module(e, &exe_path.rsplit('\\').next().unwrap_or(exe_path).to_string()).unwrap_or(0)];
    let entry = m.entry;
    let stack = m.stack_reserve.max(0x10_0000);
    if init_dlls.is_empty() {
        return create_thread(e, entry, 0, stack, false, true);
    }
    e.dll_init_pending = init_dlls;
    // start in the init thunk, which returns into the exe entry
    let init = e.thunk_for("KERNEL32.DLL", "__InitStaticDlls");
    let tid = create_thread(e, init, 0, stack, false, true);
    let t = &e.threads[&tid];
    let sp = t.reg(4) - 4;
    t.set_reg(4, sp);
    e.g.w32(sp, entry);
    tid
}

/// Create a thread object.  The embedding starts it (see Emu::new_threads).
pub fn create_thread(e: &mut Emu, start: u32, param: u32, stack_size: u32, suspended: bool, main: bool) -> u32 {
    let stack_size = stack_size.max(0x4_0000).div_ceil(0x1_0000) * 0x1_0000;
    let stack = e.vm.reserve(0, stack_size, 4).expect("no space for a thread stack");
    let teb = e.misc_alloc(0x1000);
    let tid = e.next_tid;
    e.next_tid += 4;
    let t = Thread::new(tid, teb, stack, stack_size, start);
    e.g.w32(teb, 0xFFFF_FFFF);
    e.g.w32(teb + 0x04, stack + stack_size);
    e.g.w32(teb + 0x08, stack);
    e.g.w32(teb + 0x18, teb);
    e.g.w32(teb + 0x20, 0x10);
    e.g.w32(teb + 0x24, tid);
    e.g.w32(teb + 0x2C, teb + 0xE10);
    e.g.w32(teb + 0x30, e.peb);
    // initial stack: [param] [THREAD_EXIT]
    let mut sp = stack + stack_size - 0x10;
    if !main {
        sp -= 4;
        e.g.w32(sp, param);
    }
    sp -= 4;
    e.g.w32(sp, abi::THREAD_EXIT);
    t.set_reg(4, sp);
    t.set_u32(abi::CPU_EIP, start);
    let mut t = t;
    if suspended {
        t.suspend_count = 1;
    }
    e.cpu_to_tid.insert(t.cpu, tid);
    e.threads.insert(tid, t);
    e.new_threads.push(tid);
    tid
}

fn thread_handle(e: &mut Emu, tid: u32) -> u32 {
    e.objects.add(Object::Thread(tid))
}

// ---------------------------------------------------------------- helpers ---

fn ret_str_a(e: &mut Emu, buf: u32, cap: u32, s: &str) -> Ret {
    // returns length without NUL, or the required size when the buffer is too small
    if (s.len() as u32) >= cap {
        if cap > 0 && buf != 0 {
            e.g.put_cstr(buf, s, cap);
        }
        return Ret::V(s.len() as u32 + 1);
    }
    e.g.put_cstr(buf, s, cap);
    Ret::V(s.len() as u32)
}

fn ret_str_w(e: &mut Emu, buf: u32, cap: u32, s: &str) -> Ret {
    let n = s.encode_utf16().count() as u32;
    if n >= cap {
        return Ret::V(n + 1);
    }
    e.g.put_wstr(buf, s, cap);
    Ret::V(n)
}

pub fn filetime(unix_ms: f64) -> u64 {
    ((unix_ms + 11_644_473_600_000.0) * 10_000.0) as u64
}

/// (year, month, day, weekday, hour, min, sec, ms) from Unix milliseconds.
pub fn civil(unix_ms: f64) -> [u16; 8] {
    let ms = unix_ms as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let wd = (days + 4).rem_euclid(7);
    [y as u16, m as u16, d as u16, wd as u16, (rem / 3_600_000) as u16, (rem / 60_000 % 60) as u16, (rem / 1000 % 60) as u16, (rem % 1000) as u16]
}

fn write_systemtime(e: &Emu, p: u32, t: [u16; 8]) {
    // wYear wMonth wDayOfWeek wDay wHour wMinute wSecond wMilliseconds
    for (i, v) in [t[0], t[1], t[3], t[2], t[4], t[5], t[6], t[7]].iter().enumerate() {
        e.g.w16(p + 2 * i as u32, *v);
    }
}

fn deadline(e: &mut Emu, ms: u32) -> Option<f64> {
    if ms == 0xFFFF_FFFF {
        return None;
    }
    let t = now(e);
    let tid = e.current;
    let th = e.threads.get_mut(&tid).unwrap();
    Some(*th.deadline.get_or_insert(t + ms as f64))
}

fn clear_deadline(e: &mut Emu) {
    e.thread().deadline = None;
}

// -------------------------------------------------------------- registry ---

pub fn register(r: &mut Registry) {
    // modules
    r.sync(K, "GetModuleHandleA", 1, |e, a| get_module_handle(e, e.g.cstr(a.get(0)), a.get(0)));
    r.sync(K, "GetModuleHandleW", 1, |e, a| get_module_handle(e, e.g.wstr(a.get(0)), a.get(0)));
    r.sync(K, "GetModuleFileNameA", 3, |e, a| {
        let p = module_path(e, a.get(0));
        ret_str_a(e, a.get(1), a.get(2), &p)
    });
    r.sync(K, "GetModuleFileNameW", 3, |e, a| {
        let p = module_path(e, a.get(0));
        ret_str_w(e, a.get(1), a.get(2), &p)
    });
    r.sync(K, "GetProcAddress", 2, |e, a| get_proc_address(e, a.get(0), a.get(1)).into());
    r.asynch(K, "LoadLibraryA", 1, |a| boxed(load_library(a.get(0), false)));
    r.asynch(K, "LoadLibraryW", 1, |a| boxed(load_library(a.get(0), true)));
    r.asynch(K, "__InitStaticDlls", 0, |_| boxed(async {
        let dlls = with(|e| std::mem::take(&mut e.dll_init_pending));
        run_dll_mains(dlls).await;
        Ret::V(0)
    }));
    r.sync(K, "FreeLibrary", 1, |_, _| Ret::V(1));
    r.sync(K, "FindResourceA", 3, |e, a| match pe::find_resource(e, if a.get(0) == 0 { e.image_base } else { a.get(0) }, a.get(2), a.get(1)) {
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
    });
    r.sync(K, "LoadResource", 2, |_, a| Ret::V(a.get(1)));
    r.sync(K, "SizeofResource", 2, |e, a| Ret::V(if a.get(1) != 0 { e.g.u32(a.get(1) + 4) } else { 0 }));
    r.sync(K, "LockResource", 1, |e, a| Ret::V(if a.get(0) != 0 { e.g.u32(a.get(0)) } else { 0 }));

    // process information
    r.sync(K, "GetCommandLineA", 0, |e, _| {
        let s = e.cmdline.clone();
        cached_str(e, "cmdline", &s, false).into()
    });
    r.sync(K, "GetCommandLineW", 0, |e, _| {
        let s = e.cmdline.clone();
        cached_str(e, "cmdlineW", &s, true).into()
    });
    r.sync(K, "GetStartupInfoA", 1, |e, a| {
        let p = a.get(0);
        e.g.fill(p, 68, 0);
        e.g.w32(p, 68);
        Ret::V(0)
    });
    r.sync(K, "GetVersionExA", 1, |e, a| {
        let p = a.get(0);
        let size = e.g.u32(p);
        e.g.w32(p + 4, 5);
        e.g.w32(p + 8, 1);
        e.g.w32(p + 12, 2600);
        e.g.w32(p + 16, 2); // VER_PLATFORM_WIN32_NT
        e.g.put_cstr(p + 20, "Service Pack 3", 128);
        if size >= 156 {
            e.g.w16(p + 148, 3);
        }
        Ret::V(1)
    });
    r.sync(K, "GetCurrentProcess", 0, |_, _| Ret::V(CURRENT_PROCESS));
    r.sync(K, "GetVersion", 0, |_, _| Ret::V(0x0A28_0105));
    r.sync(K, "DeviceIoControl", 8, |_, _| Ret::V(0));
    r.sync(K, "QueueUserAPC", 3, |e, a| {
        let tid = handle_tid(e, a.get(1));
        match e.threads.get_mut(&tid) {
            Some(t) => {
                t.apcs.push_back((a.get(0), a.get(2)));
                e.signal_gen += 1;
                Ret::V(1)
            }
            None => Ret::V(0),
        }
    });
    r.asynch(K, "WaitForSingleObjectEx", 3, |a| boxed(alertable_wait(Some(a.get(0)), a.get(1), a.get(2) != 0)));
    r.sync(K, "GetCurrentProcessId", 0, |_, _| Ret::V(0x10));
    r.sync(K, "GetCurrentThread", 0, |_, _| Ret::V(CURRENT_THREAD));
    r.sync(K, "GetCurrentThreadId", 0, |e, _| Ret::V(e.current));
    r.sync(K, "SetThreadPriority", 2, |e, a| {
        let tid = handle_tid(e, a.get(0));
        if let Some(t) = e.threads.get_mut(&tid) {
            t.priority = a.i(1);
        }
        Ret::V(1)
    });
    r.sync(K, "GetThreadPriority", 1, |e, a| {
        let tid = handle_tid(e, a.get(0));
        Ret::V(e.threads.get(&tid).map_or(0, |t| t.priority as u32))
    });
    r.sync(K, "IsDebuggerPresent", 0, |_, _| Ret::V(0));
    r.sync(K, "OutputDebugStringA", 1, |e, a| {
        let s = e.g.cstr(a.get(0));
        e.log(&format!("OutputDebugString: {}", s.trim_end()));
        Ret::V(0)
    });
    r.sync(K, "SetErrorMode", 1, |_, _| Ret::V(0));
    r.sync(K, "SetUnhandledExceptionFilter", 1, |e, a| {
        let old = e.exception_filter;
        e.exception_filter = a.get(0);
        Ret::V(old)
    });
    r.sync(K, "UnhandledExceptionFilter", 1, |_, _| Ret::V(1));
    r.sync(K, "SetHandleCount", 1, |_, a| Ret::V(a.get(0)));
    r.sync(K, "GetLastError", 0, |e, _| {
        let teb = e.thread().teb;
        Ret::V(e.g.u32(teb + 0x34))
    });
    r.sync(K, "SetLastError", 1, |e, a| {
        set_last_error(e, a.get(0));
        Ret::V(0)
    });
    r.sync(K, "ExitProcess", 1, |e, a| {
        e.log(&format!("ExitProcess({})", a.get(0)));
        e.exit_code = Some(a.get(0));
        e.stop(format!("process exited with code {}", a.get(0)));
        Ret::Stop(abi::PROCESS_EXIT)
    });
    r.sync(K, "TerminateProcess", 2, |e, a| {
        e.exit_code = Some(a.get(1));
        e.stop(format!("process terminated with code {}", a.get(1)));
        Ret::Stop(abi::PROCESS_EXIT)
    });
    r.sync(K, "WinExec", 2, |e, a| {
        let s = e.g.cstr(a.get(0));
        e.log(&format!("WinExec({s}) ignored"));
        Ret::V(2)
    });
    r.sync(K, "MulDiv", 3, |_, a| {
        if a.get(2) == 0 {
            return Ret::V(u32::MAX);
        }
        let v = (a.i(0) as i64 * a.i(1) as i64) as f64 / a.i(2) as f64;
        Ret::V(v.round() as i64 as i32 as u32)
    });
    r.sync(K, "IsBadWritePtr", 2, |_, a| Ret::V((a.get(0) == 0) as u32));
    r.sync(K, "IsBadReadPtr", 2, |_, a| Ret::V((a.get(0) == 0) as u32));

    // heap
    r.sync(K, "HeapCreate", 3, |e, _| {
        e.heaps_created += 1;
        Ret::V(PROCESS_HEAP + 0x1000 * e.heaps_created)
    });
    r.sync(K, "HeapDestroy", 1, |_, _| Ret::V(1));
    r.sync(K, "GetProcessHeap", 0, |_, _| Ret::V(PROCESS_HEAP));
    r.sync(K, "HeapAlloc", 3, |e, a| Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(2), a.get(1) & 8 != 0).unwrap_or(0)));
    r.sync(K, "HeapFree", 3, |e, a| Ret::V((a.get(2) == 0 || e.heap.free(a.get(2))) as u32));
    r.sync(K, "HeapReAlloc", 4, |e, a| Ret::V(e.heap.realloc(&e.g, &mut e.vm, a.get(2), a.get(3), a.get(1) & 8 != 0).unwrap_or(0)));
    r.sync(K, "HeapSize", 3, |e, a| Ret::V(e.heap.size(a.get(2)).unwrap_or(u32::MAX)));
    r.sync(K, "HeapValidate", 3, |_, _| Ret::V(1));
    r.sync(K, "GlobalAlloc", 2, |e, a| Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(1), a.get(0) & 0x40 != 0).unwrap_or(0)));
    r.sync(K, "GlobalFree", 1, |e, a| {
        e.heap.free(a.get(0));
        Ret::V(0)
    });
    r.sync(K, "GlobalLock", 1, |_, a| Ret::V(a.get(0)));
    r.sync(K, "GlobalUnlock", 1, |_, _| Ret::V(1));
    r.sync(K, "LocalAlloc", 2, |e, a| Ret::V(e.heap.alloc(&e.g, &mut e.vm, a.get(1), a.get(0) & 0x40 != 0).unwrap_or(0)));
    r.sync(K, "LocalFree", 1, |e, a| {
        e.heap.free(a.get(0));
        Ret::V(0)
    });

    // virtual memory
    r.sync(K, "VirtualAlloc", 4, |e, a| {
        let (addr, size, ty, prot) = (a.get(0), a.get(1), a.get(2), a.get(3));
        if addr != 0 {
            if let Some((b, s, _)) = e.vm.region_of(addr) {
                if addr + size <= b + s {
                    return Ret::V(addr & !0xFFF); // commit inside a reservation
                }
            }
        }
        let _ = ty;
        let r = e.vm.reserve(addr & !0xFFFF, size, prot).unwrap_or(0);
        if r != 0 {
            e.g.zero(r, size.div_ceil(0x1000) * 0x1000);
        }
        Ret::V(r)
    });
    r.sync(K, "VirtualFree", 3, |e, a| {
        if a.get(2) & 0x8000 != 0 {
            e.vm.release(a.get(0));
        }
        Ret::V(1)
    });
    r.sync(K, "VirtualProtect", 4, |e, a| {
        if a.get(3) != 0 {
            let old = e.vm.region_of(a.get(0)).map(|r| r.2).unwrap_or(0x40);
            e.g.w32(a.get(3), old);
        }
        // packers call VirtualProtect after writing code: drop stale translations
        e.invalidate_code(a.get(0), a.get(0).wrapping_add(a.get(1)));
        Ret::V(1)
    });
    r.sync(K, "FlushInstructionCache", 3, |e, a| {
        e.invalidate_code(a.get(1), a.get(1).wrapping_add(a.get(2)));
        Ret::V(1)
    });
    r.sync(K, "VirtualQuery", 3, |e, a| {
        let p = a.get(1);
        let addr = a.get(0);
        e.g.fill(p, 28, 0);
        let (base, size, prot, state) = match e.vm.region_of(addr) {
            Some((b, s, p)) => (b, s, if p == 0 { 4 } else { p }, 0x1000),
            None => (addr & !0xFFF, 0x1000, 1, 0x10000),
        };
        e.g.w32(p, addr & !0xFFF);
        e.g.w32(p + 4, base);
        e.g.w32(p + 8, prot);
        e.g.w32(p + 12, base + size - (addr & !0xFFF));
        e.g.w32(p + 16, state);
        e.g.w32(p + 20, prot);
        e.g.w32(p + 24, 0x20000);
        Ret::V(28)
    });

    // TLS
    r.sync(K, "TlsAlloc", 0, |e, _| match e.tls_used.iter().position(|u| !u) {
        Some(i) => {
            e.tls_used[i] = true;
            Ret::V(i as u32)
        }
        None => Ret::V(0xFFFF_FFFF),
    });
    r.sync(K, "TlsFree", 1, |e, a| {
        if let Some(u) = e.tls_used.get_mut(a.get(0) as usize) {
            *u = false;
        }
        Ret::V(1)
    });
    r.sync(K, "TlsGetValue", 1, |e, a| {
        let teb = e.thread().teb;
        set_last_error(e, 0);
        Ret::V(e.g.u32(teb + 0xE10 + 4 * (a.get(0) & 63)))
    });
    r.sync(K, "TlsSetValue", 2, |e, a| {
        let teb = e.thread().teb;
        e.g.w32(teb + 0xE10 + 4 * (a.get(0) & 63), a.get(1));
        Ret::V(1)
    });

    // synchronisation
    r.sync(K, "InitializeCriticalSection", 1, |e, a| {
        init_cs(e, a.get(0));
        Ret::V(0)
    });
    r.sync(K, "InitializeCriticalSectionAndSpinCount", 2, |e, a| {
        init_cs(e, a.get(0));
        Ret::V(1)
    });
    r.sync(K, "DeleteCriticalSection", 1, |_, _| Ret::V(0));
    r.sync(K, "EnterCriticalSection", 1, |e, a| {
        let cs = a.get(0);
        let owner = e.g.u32(cs + 12);
        let me = e.current;
        if owner == 0 || owner == me || !e.threads.get(&owner).is_some_and(|t| t.exited.is_none()) {
            e.g.w32(cs + 12, me);
            let n = e.g.u32(cs + 8);
            e.g.w32(cs + 8, n + 1);
            e.g.w32(cs + 4, (e.g.u32(cs + 4) as i32 + 1) as u32);
            Ret::V(0)
        } else {
            Ret::Block(Wait::None)
        }
    });
    r.sync(K, "TryEnterCriticalSection", 1, |e, a| {
        let cs = a.get(0);
        let owner = e.g.u32(cs + 12);
        if owner == 0 || owner == e.current {
            e.g.w32(cs + 12, e.current);
            e.g.w32(cs + 8, e.g.u32(cs + 8) + 1);
            Ret::V(1)
        } else {
            Ret::V(0)
        }
    });
    r.sync(K, "LeaveCriticalSection", 1, |e, a| {
        let cs = a.get(0);
        let n = e.g.u32(cs + 8).saturating_sub(1);
        e.g.w32(cs + 8, n);
        e.g.w32(cs + 4, (e.g.u32(cs + 4) as i32 - 1) as u32);
        if n == 0 {
            e.g.w32(cs + 12, 0);
        }
        Ret::V(0)
    });
    r.sync(K, "InterlockedIncrement", 1, |e, a| {
        let v = e.g.u32(a.get(0)).wrapping_add(1);
        e.g.w32(a.get(0), v);
        Ret::V(v)
    });
    r.sync(K, "InterlockedDecrement", 1, |e, a| {
        let v = e.g.u32(a.get(0)).wrapping_sub(1);
        e.g.w32(a.get(0), v);
        Ret::V(v)
    });
    r.sync(K, "InterlockedExchange", 2, |e, a| {
        let old = e.g.u32(a.get(0));
        e.g.w32(a.get(0), a.get(1));
        Ret::V(old)
    });
    r.sync(K, "InterlockedCompareExchange", 3, |e, a| {
        let old = e.g.u32(a.get(0));
        if old == a.get(2) {
            e.g.w32(a.get(0), a.get(1));
        }
        Ret::V(old)
    });
    r.sync(K, "InterlockedExchangeAdd", 2, |e, a| {
        let old = e.g.u32(a.get(0));
        e.g.w32(a.get(0), old.wrapping_add(a.get(1)));
        Ret::V(old)
    });
    r.sync(K, "CreateEventA", 4, |e, a| create_named(e, a.get(3), Object::Event { manual: a.get(1) != 0, signaled: a.get(2) != 0 }));
    r.sync(K, "CreateEventW", 4, |e, a| create_named(e, 0, Object::Event { manual: a.get(1) != 0, signaled: a.get(2) != 0 }));
    r.sync(K, "SetEvent", 1, |e, a| {
        if let Some(Object::Event { signaled, .. }) = e.objects.get(a.get(0)) {
            *signaled = true;
        }
        e.signal_gen += 1;
        Ret::V(1)
    });
    r.sync(K, "ResetEvent", 1, |e, a| {
        if let Some(Object::Event { signaled, .. }) = e.objects.get(a.get(0)) {
            *signaled = false;
        }
        Ret::V(1)
    });
    r.sync(K, "CreateMutexA", 3, |e, a| {
        let me = e.current;
        create_named(e, a.get(2), Object::Mutex { owner: if a.get(1) != 0 { me } else { 0 }, count: (a.get(1) != 0) as u32 })
    });
    r.sync(K, "ReleaseMutex", 1, |e, a| {
        if let Some(Object::Mutex { owner, count }) = e.objects.get(a.get(0)) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                *owner = 0;
            }
        }
        e.signal_gen += 1;
        Ret::V(1)
    });
    r.sync(K, "CreateSemaphoreA", 4, |e, a| Ret::V(e.objects.add(Object::Semaphore { count: a.i(1), max: a.i(2) })));
    r.sync(K, "ReleaseSemaphore", 3, |e, a| {
        e.signal_gen += 1;
        if let Some(Object::Semaphore { count, max }) = e.objects.get(a.get(0)) {
            let prev = *count;
            *count = (*count + a.i(1)).min(*max);
            return Ret::V(1).max_with_prev(e, a.get(2), prev as u32);
        }
        Ret::V(0)
    });
    r.sync(K, "WaitForSingleObject", 2, |e, a| wait_objects(e, &[a.get(0)], false, a.get(1)));
    r.sync(K, "WaitForMultipleObjects", 4, |e, a| {
        let hs: Vec<u32> = (0..a.get(0)).map(|i| e.g.u32(a.get(1) + 4 * i)).collect();
        wait_objects(e, &hs, a.get(2) != 0, a.get(3))
    });
    r.sync(K, "Sleep", 1, |e, a| sleep(e, a.get(0)));
    r.asynch(K, "SleepEx", 2, |a| boxed(alertable_wait(None, a.get(0), a.get(1) != 0)));
    r.sync(K, "CloseHandle", 1, |e, a| {
        let h = a.get(0);
        if let Some(Object::File(f)) = e.objects.map.get(&h) {
            if f.write {
                let k = f.key.clone();
                if let (Some(d), Some(data)) = (e.vfs.files.get(&k), e.vfs.data(&k)) {
                    let (path, data) = (d.0.clone(), data.to_vec());
                    e.host.persist(&path, &data);
                }
            }
        }
        e.objects.remove(h);
        // a closed mutex or event gives up its name: creating it again makes a new one
        e.named.retain(|_, v| *v != h);
        Ret::V(1)
    });
    r.sync(K, "DuplicateHandle", 7, |e, a| {
        if a.get(3) != 0 {
            e.g.w32(a.get(3), a.get(1));
        }
        Ret::V(1)
    });

    // threads
    r.sync(K, "CreateThread", 6, |e, a| {
        let tid = create_thread(e, a.get(2), a.get(3), a.get(1).max(0x10_0000), a.get(4) & 4 != 0, false);
        if a.get(5) != 0 {
            e.g.w32(a.get(5), tid);
        }
        e.log(&format!("CreateThread start={:#x} tid={tid:#x}", a.get(2)));
        Ret::V(thread_handle(e, tid))
    });
    r.sync(K, "ResumeThread", 1, |e, a| {
        let tid = handle_tid(e, a.get(0));
        match e.threads.get_mut(&tid) {
            Some(t) => {
                let prev = t.suspend_count;
                t.suspend_count = t.suspend_count.saturating_sub(1);
                Ret::V(prev)
            }
            None => Ret::V(u32::MAX),
        }
    });
    r.sync(K, "SuspendThread", 1, |e, a| {
        let tid = handle_tid(e, a.get(0));
        match e.threads.get_mut(&tid) {
            Some(t) => {
                let prev = t.suspend_count;
                t.suspend_count += 1;
                Ret::V(prev)
            }
            None => Ret::V(u32::MAX),
        }
    });
    r.sync(K, "ExitThread", 1, |e, a| {
        e.signal_gen += 1;
        e.thread().exited = Some(a.get(0));
        Ret::Stop(abi::THREAD_EXIT)
    });
    r.sync(K, "GetExitCodeThread", 2, |e, a| {
        let tid = handle_tid(e, a.get(0));
        let code = e.threads.get(&tid).map_or(0, |t| t.exited.unwrap_or(259));
        e.g.w32(a.get(1), code);
        Ret::V(1)
    });

    // time
    r.sync(K, "GetTickCount", 0, |e, _| Ret::V(e.host.poll_ms() as u64 as u32));
    r.sync(K, "QueryPerformanceFrequency", 1, |e, a| {
        e.g.w64(a.get(0), 1_000_000);
        Ret::V(1)
    });
    r.sync(K, "QueryPerformanceCounter", 1, |e, a| {
        let t = (e.host.poll_ms() * 1000.0) as u64;
        e.g.w64(a.get(0), t);
        Ret::V(1)
    });
    r.sync(K, "GetSystemTimeAsFileTime", 1, |e, a| {
        let t = filetime(e.host.unix_ms());
        e.g.w64(a.get(0), t);
        Ret::V(0)
    });
    r.sync(K, "GetLocalTime", 1, |e, a| {
        let t = civil(e.host.unix_ms());
        write_systemtime(e, a.get(0), t);
        Ret::V(0)
    });
    r.sync(K, "GetSystemTime", 1, |e, a| {
        let t = civil(e.host.unix_ms());
        write_systemtime(e, a.get(0), t);
        Ret::V(0)
    });
    r.sync(K, "FileTimeToSystemTime", 2, |e, a| {
        let ft = u64::from_le_bytes(e.g.slice(a.get(0), 8).try_into().unwrap());
        let ms = ft as f64 / 10_000.0 - 11_644_473_600_000.0;
        write_systemtime(e, a.get(1), civil(ms));
        Ret::V(1)
    });
    r.sync(K, "FileTimeToLocalFileTime", 2, |e, a| {
        let v = e.g.slice(a.get(0), 8).to_vec();
        e.g.write(a.get(1), &v);
        Ret::V(1)
    });
    r.sync(K, "GetTimeZoneInformation", 1, |e, a| {
        e.g.fill(a.get(0), 172, 0);
        Ret::V(0)
    });
    r.sync(K, "GetTimeFormatA", 6, |e, a| {
        let t = if a.get(2) != 0 { read_systemtime(e, a.get(2)) } else { civil(e.host.unix_ms()) };
        let s = format!("{:02}:{:02}:{:02}", t[4], t[5], t[6]);
        fmt_ret(e, a.get(4), a.get(5), &s)
    });
    r.sync(K, "GetDateFormatA", 6, |e, a| {
        let t = if a.get(2) != 0 { read_systemtime(e, a.get(2)) } else { civil(e.host.unix_ms()) };
        let s = format!("{}/{}/{}", t[1], t[2], t[0]);
        fmt_ret(e, a.get(4), a.get(5), &s)
    });

    // files
    r.sync(K, "CreateFileA", 7, |e, a| {
        let p = e.g.cstr(a.get(0));
        create_file(e, &p, a.get(1), a.get(4))
    });
    r.sync(K, "CreateFileW", 7, |e, a| {
        let p = e.g.wstr(a.get(0));
        create_file(e, &p, a.get(1), a.get(4))
    });
    r.sync(K, "ReadFile", 5, |e, a| {
        let (h, buf, n, out, ov) = (a.get(0), a.get(1), a.get(2), a.get(3), a.get(4));
        // OVERLAPPED: the position comes from the request
        if ov != 0 {
            let off = e.g.u32(ov + 8) as u64 | (e.g.u32(ov + 12) as u64) << 32;
            if let Some(Object::File(f)) = e.objects.map.get_mut(&h) {
                f.pos = off;
            }
        }
        let Some(Object::File(f)) = e.objects.map.get_mut(&h) else { return Ret::V(0) };
        let (key, pos) = (f.key.clone(), f.pos);
        let data = e.vfs.data(&key).unwrap_or(&[]);
        let start = (pos as usize).min(data.len());
        let end = (start + n as usize).min(data.len());
        let chunk = data[start..end].to_vec();
        e.g.write(buf, &chunk);
        if let Some(Object::File(f)) = e.objects.map.get_mut(&h) {
            f.pos += chunk.len() as u64;
        }
        if out != 0 {
            e.g.w32(out, chunk.len() as u32);
        }
        if ov != 0 {
            complete_overlapped(e, ov, chunk.len() as u32);
        }
        Ret::V(1)
    });
    r.sync(K, "WriteFile", 5, |e, a| {
        let (h, buf, n, out, ov) = (a.get(0), a.get(1), a.get(2), a.get(3), a.get(4));
        let bytes = e.g.slice(buf, n as usize).to_vec();
        if out != 0 {
            e.g.w32(out, n);
        }
        if ov != 0 {
            let off = e.g.u32(ov + 8) as u64 | (e.g.u32(ov + 12) as u64) << 32;
            if let Some(Object::File(f)) = e.objects.map.get_mut(&h) {
                f.pos = off;
            }
            complete_overlapped(e, ov, n);
        }
        if h == STD_OUT || h == STD_ERR {
            e.log(&format!("stdout: {}", String::from_utf8_lossy(&bytes).trim_end()));
            return Ret::V(1);
        }
        let Some(Object::File(f)) = e.objects.map.get_mut(&h) else { return Ret::V(0) };
        let (key, pos) = (f.key.clone(), f.pos as usize);
        f.pos += n as u64;
        if let Some(d) = e.vfs.data_mut(&key) {
            if d.len() < pos + bytes.len() {
                d.resize(pos + bytes.len(), 0);
            }
            d[pos..pos + bytes.len()].copy_from_slice(&bytes);
        }
        e.vfs.dirty.insert(key);
        Ret::V(1)
    });
    r.sync(K, "SetFilePointer", 4, |e, a| {
        let (h, dist, hi_p, method) = (a.get(0), a.i(1) as i64, a.get(2), a.get(3));
        let dist = if hi_p != 0 { ((e.g.u32(hi_p) as i64) << 32) | (a.get(1) as i64) } else { dist };
        let Some(Object::File(f)) = e.objects.map.get_mut(&h) else { return Ret::V(INVALID_HANDLE) };
        let len = e.vfs.data(&f.key).map_or(0, |d| d.len()) as i64;
        let base = match method {
            0 => 0,
            1 => f.pos as i64,
            _ => len,
        };
        f.pos = (base + dist).max(0) as u64;
        let pos = f.pos;
        if hi_p != 0 {
            e.g.w32(hi_p, (pos >> 32) as u32);
        }
        Ret::V(pos as u32)
    });
    r.sync(K, "SetEndOfFile", 1, |e, a| {
        let Some(Object::File(f)) = e.objects.map.get(&a.get(0)) else { return Ret::V(0) };
        let (k, pos) = (f.key.clone(), f.pos as usize);
        if let Some(d) = e.vfs.data_mut(&k) {
            d.resize(pos, 0);
        }
        Ret::V(1)
    });
    r.sync(K, "GetFileSize", 2, |e, a| {
        let Some(Object::File(f)) = e.objects.map.get(&a.get(0)) else { return Ret::V(INVALID_HANDLE) };
        let len = e.vfs.data(&f.key).map_or(0, |d| d.len()) as u64;
        if a.get(1) != 0 {
            e.g.w32(a.get(1), (len >> 32) as u32);
        }
        Ret::V(len as u32)
    });
    r.sync(K, "GetFileTime", 4, |e, a| {
        let t = filetime(e.host.unix_ms() - 86_400_000.0);
        for i in 1..4 {
            if a.get(i) != 0 {
                e.g.w64(a.get(i), t);
            }
        }
        Ret::V(1)
    });
    r.sync(K, "GetFileType", 1, |_, a| Ret::V(if matches!(a.get(0), STD_IN | STD_OUT | STD_ERR) { 2 } else { 1 }));
    r.sync(K, "FlushFileBuffers", 1, |_, _| Ret::V(1));
    r.sync(K, "DeleteFileA", 1, |e, a| {
        let p = e.g.cstr(a.get(0));
        let ok = e.vfs.remove(&p);
        if ok {
            let rp = e.vfs.resolve(&p);
            e.host.persist(&rp, &[]);
        } else {
            set_last_error(e, ERROR_FILE_NOT_FOUND);
        }
        Ret::V(ok as u32)
    });
    r.sync(K, "CreateDirectoryA", 2, |e, a| {
        let p = e.g.cstr(a.get(0));
        if e.vfs.exists_dir(&p) {
            set_last_error(e, ERROR_ALREADY_EXISTS);
            return Ret::V(0);
        }
        e.vfs.mkdirs(&p);
        Ret::V(1)
    });
    r.sync(K, "RemoveDirectoryA", 1, |_, _| Ret::V(1));
    r.sync(K, "GetFileAttributesA", 1, |e, a| {
        let p = e.g.cstr(a.get(0));
        if e.vfs.exists_file(&p) {
            Ret::V(0x20)
        } else if e.vfs.exists_dir(&p) {
            Ret::V(0x10)
        } else {
            set_last_error(e, ERROR_FILE_NOT_FOUND);
            Ret::V(INVALID_HANDLE)
        }
    });
    r.sync(K, "SetFileAttributesA", 2, |_, _| Ret::V(1));
    r.sync(K, "FindFirstFileA", 2, |e, a| {
        let p = e.g.cstr(a.get(0));
        let entries = e.vfs.find(&p);
        if entries.is_empty() {
            set_last_error(e, ERROR_FILE_NOT_FOUND);
            return Ret::V(INVALID_HANDLE);
        }
        let h = e.objects.add(Object::Find(FindState { entries, next: 0 }));
        find_next(e, h, a.get(1));
        Ret::V(h)
    });
    r.sync(K, "FindNextFileA", 2, |e, a| Ret::V(find_next(e, a.get(0), a.get(1)) as u32));
    r.sync(K, "FindClose", 1, |e, a| {
        e.objects.remove(a.get(0));
        Ret::V(1)
    });
    r.sync(K, "GetFullPathNameA", 4, |e, a| {
        let p = e.g.cstr(a.get(0));
        let full = e.vfs.resolve(&p);
        let r = ret_str_a(e, a.get(2), a.get(1), &full);
        if a.get(3) != 0 {
            let slash = full.rfind('\\').map_or(0, |i| i + 1) as u32;
            e.g.w32(a.get(3), a.get(2) + slash);
        }
        r
    });
    r.sync(K, "GetCurrentDirectoryA", 2, |e, a| {
        let c = e.vfs.cwd.clone();
        ret_str_a(e, a.get(1), a.get(0), &c)
    });
    r.sync(K, "GetCurrentDirectoryW", 2, |e, a| {
        let c = e.vfs.cwd.clone();
        ret_str_w(e, a.get(1), a.get(0), &c)
    });
    r.sync(K, "SetCurrentDirectoryA", 1, |e, a| {
        let p = e.g.cstr(a.get(0));
        if e.vfs.exists_dir(&p) {
            e.vfs.cwd = e.vfs.resolve(&p);
            Ret::V(1)
        } else {
            set_last_error(e, ERROR_PATH_NOT_FOUND);
            Ret::V(0)
        }
    });
    r.sync(K, "GetDriveTypeA", 1, |_, _| Ret::V(3));
    r.sync(K, "GetSystemDirectoryA", 2, |e, a| ret_str_a(e, a.get(0), a.get(1), "C:\\WINDOWS\\system32"));
    r.sync(K, "GetWindowsDirectoryA", 2, |e, a| ret_str_a(e, a.get(0), a.get(1), "C:\\WINDOWS"));
    r.sync(K, "GetTempPathA", 2, |e, a| ret_str_a(e, a.get(1), a.get(0), "C:\\WINDOWS\\Temp\\"));
    r.sync(K, "GetStdHandle", 1, |_, a| Ret::V(a.get(0)));
    r.sync(K, "SetStdHandle", 2, |_, _| Ret::V(1));
    r.sync(K, "GetConsoleCP", 0, |_, _| Ret::V(437));
    r.sync(K, "GetConsoleOutputCP", 0, |_, _| Ret::V(437));
    r.sync(K, "GetConsoleMode", 2, |_, _| Ret::V(0));
    r.sync(K, "WriteConsoleA", 5, |e, a| {
        let s = e.g.cstr_n(a.get(1), a.get(2));
        e.log(&format!("console: {s}"));
        if a.get(3) != 0 {
            e.g.w32(a.get(3), a.get(2));
        }
        Ret::V(1)
    });
    r.sync(K, "WriteConsoleW", 5, |e, a| {
        if a.get(3) != 0 {
            e.g.w32(a.get(3), a.get(2));
        }
        Ret::V(1)
    });
    r.sync(K, "CreateFileMappingA", 6, |e, a| {
        let name = e.g.cstr(a.get(5));
        if !name.is_empty() {
            if let Some(&h) = e.named.get(&name) {
                set_last_error(e, ERROR_ALREADY_EXISTS);
                return Ret::V(h);
            }
        }
        // file-backed mappings get the file's contents (read-only use is all games need)
        let file_key = match e.objects.map.get(&a.get(0)) {
            Some(Object::File(f)) => Some(f.key.clone()),
            _ => None,
        };
        let file_len = file_key.as_ref().and_then(|k| e.vfs.data(k)).map_or(0, |d| d.len() as u32);
        let size = if a.get(4) != 0 { a.get(4) } else { file_len }.max(0x1000);
        let Some(view) = e.vm.reserve(0, size, 4) else {
            set_last_error(e, 8);
            return Ret::V(0);
        };
        let mut n = 0;
        if let Some(k) = &file_key {
            if let Some(data) = e.vfs.data(k) {
                n = data.len().min(size as usize);
                e.g.write(view, &data[..n]);
            }
            // a read-only mapping of the whole file: the view becomes the file's
            // only copy (games map their 100 MB resource archives)
            let read_only = matches!(a.get(2) & 0xFF, 0x02 | 0x20);
            if read_only && n as u32 == file_len && file_len > 0 && !e.vfs.dirty.contains(k) {
                let at = e.g.slice(view, n).as_ptr();
                e.vfs.back_with(k, at, n);
            }
        }
        e.g.zero(view + n as u32, size.div_ceil(0x1000) * 0x1000 - n as u32);
        let h = e.objects.add(Object::Mapping { file: (a.get(0) != INVALID_HANDLE).then_some(a.get(0)), size, view });
        if !name.is_empty() {
            e.named.insert(name, h);
        }
        set_last_error(e, 0);
        Ret::V(h)
    });
    r.sync(K, "OpenFileMappingA", 3, |e, a| {
        let name = e.g.cstr(a.get(2));
        match e.named.get(&name) {
            Some(&h) => Ret::V(h),
            None => {
                set_last_error(e, ERROR_FILE_NOT_FOUND);
                Ret::V(0)
            }
        }
    });
    r.sync(K, "MapViewOfFile", 5, |e, a| match e.objects.get(a.get(0)) {
        Some(Object::Mapping { view, .. }) => Ret::V(*view + a.get(3)),
        _ => Ret::V(0),
    });
    r.sync(K, "UnmapViewOfFile", 1, |_, _| Ret::V(1));

    // code pages and locale
    r.sync(K, "GetACP", 0, |_, _| Ret::V(1252));
    r.sync(K, "GetOEMCP", 0, |_, _| Ret::V(437));
    r.sync(K, "IsValidCodePage", 1, |_, _| Ret::V(1));
    r.sync(K, "GetCPInfo", 2, |e, a| {
        let p = a.get(1);
        e.g.fill(p, 20, 0);
        e.g.w32(p, 1);
        e.g.w8(p + 4, b'?');
        Ret::V(1)
    });
    r.sync(K, "MultiByteToWideChar", 6, |e, a| {
        let (src, n, dst, cap) = (a.get(2), a.i(3), a.get(4), a.get(5));
        let bytes: Vec<u8> = if n < 0 {
            let s = e.g.cstr(src);
            let mut v: Vec<u8> = s.chars().map(|c| c as u8).collect();
            v.push(0);
            v
        } else {
            e.g.slice(src, n as usize).to_vec()
        };
        if cap == 0 {
            return Ret::V(bytes.len() as u32);
        }
        let n = bytes.len().min(cap as usize);
        for (i, b) in bytes[..n].iter().enumerate() {
            e.g.w16(dst + 2 * i as u32, cp1252_to_unicode(*b));
        }
        Ret::V(n as u32)
    });
    r.sync(K, "WideCharToMultiByte", 8, |e, a| {
        let (src, n, dst, cap) = (a.get(2), a.i(3), a.get(4), a.get(5));
        let units: Vec<u16> = if n < 0 {
            let mut v: Vec<u16> = e.g.wstr(src).encode_utf16().collect();
            v.push(0);
            v
        } else {
            (0..n as u32).map(|i| e.g.u16(src + 2 * i)).collect()
        };
        if cap == 0 {
            return Ret::V(units.len() as u32);
        }
        let n = units.len().min(cap as usize);
        for (i, u) in units[..n].iter().enumerate() {
            e.g.w8(dst + i as u32, if *u < 256 { *u as u8 } else { b'?' });
        }
        Ret::V(n as u32)
    });
    r.sync(K, "GetUserDefaultLCID", 0, |_, _| Ret::V(0x409));
    r.sync(K, "GetUserDefaultLangID", 0, |_, _| Ret::V(0x409));
    r.sync(K, "GetSystemDefaultLangID", 0, |_, _| Ret::V(0x409));
    r.sync(K, "GetThreadLocale", 0, |_, _| Ret::V(0x409));
    r.sync(K, "IsValidLocale", 2, |_, _| Ret::V(1));
    r.asynch(K, "EnumSystemLocalesA", 2, |a| {
        boxed(async move {
            // one installed locale: en-US
            let s = with(|e| e.alloc_cstr("00000409"));
            call_guest(a.get(0), vec![s]).await;
            Ret::V(1)
        })
    });
    r.sync(K, "GetLocaleInfoA", 4, |e, a| {
        let s = locale_info(a.get(1));
        if a.get(3) == 0 {
            return Ret::V(s.len() as u32 + 1);
        }
        e.g.put_cstr(a.get(2), &s, a.get(3));
        Ret::V(s.len() as u32 + 1)
    });
    r.sync(K, "GetLocaleInfoW", 4, |e, a| {
        let s = locale_info(a.get(1));
        if a.get(3) == 0 {
            return Ret::V(s.len() as u32 + 1);
        }
        e.g.put_wstr(a.get(2), &s, a.get(3));
        Ret::V(s.len() as u32 + 1)
    });
    r.sync(K, "GetStringTypeA", 5, |e, a| {
        let (src, n, out) = (a.get(2), a.i(3), a.get(4));
        let n = if n < 0 { e.g.cstr(src).len() as u32 + 1 } else { n as u32 };
        for i in 0..n {
            let c = e.g.u8(src + i);
            e.g.w16(out + 2 * i, ctype1(cp1252_to_unicode(c)));
        }
        Ret::V(1)
    });
    r.sync(K, "GetStringTypeW", 4, |e, a| {
        let (src, n, out) = (a.get(1), a.i(2), a.get(3));
        let n = if n < 0 { e.g.wstr(src).encode_utf16().count() as u32 + 1 } else { n as u32 };
        for i in 0..n {
            let c = e.g.u16(src + 2 * i);
            e.g.w16(out + 2 * i, if a.get(0) == 1 { ctype1(c) } else { 0 });
        }
        Ret::V(1)
    });
    r.sync(K, "LCMapStringA", 6, |e, a| {
        let (flags, src, n, dst, cap) = (a.get(1), a.get(2), a.i(3), a.get(4), a.get(5));
        let mut bytes: Vec<u8> = if n < 0 { let mut v: Vec<u8> = e.g.cstr(src).chars().map(|c| c as u8).collect(); v.push(0); v } else { e.g.slice(src, n as usize).to_vec() };
        for b in bytes.iter_mut() {
            if flags & 0x100 != 0 {
                *b = b.to_ascii_lowercase();
            } else if flags & 0x200 != 0 {
                *b = b.to_ascii_uppercase();
            }
        }
        if cap == 0 {
            return Ret::V(bytes.len() as u32);
        }
        let n = bytes.len().min(cap as usize);
        e.g.write(dst, &bytes[..n]);
        Ret::V(n as u32)
    });
    r.sync(K, "LCMapStringW", 6, |e, a| {
        let (flags, src, n, dst, cap) = (a.get(1), a.get(2), a.i(3), a.get(4), a.get(5));
        let n = if n < 0 { e.g.wstr(src).encode_utf16().count() as u32 + 1 } else { n as u32 };
        let mut units: Vec<u16> = (0..n).map(|i| e.g.u16(src + 2 * i)).collect();
        for u in units.iter_mut() {
            if *u < 128 {
                let c = *u as u8;
                *u = if flags & 0x100 != 0 { c.to_ascii_lowercase() as u16 } else if flags & 0x200 != 0 { c.to_ascii_uppercase() as u16 } else { *u };
            }
        }
        if cap == 0 {
            return Ret::V(units.len() as u32);
        }
        let n = units.len().min(cap as usize);
        for (i, u) in units[..n].iter().enumerate() {
            e.g.w16(dst + 2 * i as u32, *u);
        }
        Ret::V(n as u32)
    });
    r.sync(K, "CompareStringA", 6, |e, a| {
        let read = |p: u32, n: i32| -> Vec<u8> { if n < 0 { e.g.cstr(p).chars().map(|c| c as u8).collect() } else { e.g.slice(p, n as usize).to_vec() } };
        let (mut x, mut y) = (read(a.get(2), a.i(3)), read(a.get(4), a.i(5)));
        if a.get(1) & 1 != 0 {
            x.make_ascii_lowercase();
            y.make_ascii_lowercase();
        }
        Ret::V(match x.cmp(&y) {
            std::cmp::Ordering::Less => 1,
            std::cmp::Ordering::Equal => 2,
            std::cmp::Ordering::Greater => 3,
        })
    });
    r.sync(K, "CompareStringW", 6, |e, a| {
        let read = |p: u32, n: i32| -> Vec<u16> { if n < 0 { e.g.wstr(p).encode_utf16().collect() } else { (0..n as u32).map(|i| e.g.u16(p + 2 * i)).collect() } };
        let (x, y) = (read(a.get(2), a.i(3)), read(a.get(4), a.i(5)));
        Ret::V(match x.cmp(&y) {
            std::cmp::Ordering::Less => 1,
            std::cmp::Ordering::Equal => 2,
            std::cmp::Ordering::Greater => 3,
        })
    });

    // structured exception handling
    r.asynch(K, "RaiseException", 4, |a| boxed(raise_exception(a)));
    r.asynch(K, "RtlUnwind", 4, |a| boxed(rtl_unwind(a)));
}

const EXCEPTION_UNWINDING: u32 = 2;
const EXCEPTION_EXIT_UNWIND: u32 = 4;

/// Build EXCEPTION_RECORD and CONTEXT for an exception raised by the current call.
fn exception_frame(e: &mut Emu, code: u32, flags: u32, params: &[u32], esp: u32) -> (u32, u32, u32) {
    let rec = e.alloc(80);
    e.g.w32(rec, code);
    e.g.w32(rec + 4, flags);
    e.g.w32(rec + 12, e.g.u32(esp)); // ExceptionAddress: the caller of RaiseException
    e.g.w32(rec + 16, params.len().min(15) as u32);
    for (i, p) in params.iter().take(15).enumerate() {
        e.g.w32(rec + 20 + 4 * i as u32, *p);
    }
    let ctx = e.alloc(0x2CC);
    let regs = e.thread().regs();
    e.g.w32(ctx, 0x1_0007); // CONTEXT_FULL
    // Edi Esi Ebx Edx Ecx Eax at 0x9C..; Ebp Eip SegCs EFlags Esp SegSs at 0xB4..
    for (off, r) in [(0x9C, 7), (0xA0, 6), (0xA4, 3), (0xA8, 2), (0xAC, 1), (0xB0, 0), (0xB4, 5)] {
        e.g.w32(ctx + off, regs[r]);
    }
    e.g.w32(ctx + 0xB8, e.g.u32(esp));
    e.g.w32(ctx + 0xC0, 0x202);
    e.g.w32(ctx + 0xC4, esp + 4);
    let dispatcher = e.alloc(16);
    (rec, ctx, dispatcher)
}

/// Call an exception handler the way ntdll's ExecuteHandler does: with its own
/// SEH registration node pushed on the stack (MSVC's _JumpToContinuation
/// unlinks exactly this node).
async fn execute_handler(handler: u32, rec: u32, frame: u32, ctx: u32, dc: u32) -> u32 {
    let node = with(|e| {
        let nested = e.thunk_custom(
            "NTDLL.DLL",
            "ExecuteHandlerNested",
            crate::api::ApiDef { nargs: 4, conv: crate::api::Conv::Cdecl, func: crate::api::ApiFn::Sync(|_, _| Ret::V(1)) },
        );
        let teb = e.thread().teb;
        let esp = e.thread().reg(4) - 8;
        e.g.w32(esp, e.g.u32(teb));
        e.g.w32(esp + 4, nested);
        e.g.w32(teb, esp);
        e.thread().set_reg(4, esp);
        esp
    });
    let r = call_guest(handler, vec![rec, frame, ctx, dc]).await;
    with(|e| {
        let teb = e.thread().teb;
        if e.g.u32(teb) == node {
            e.g.w32(teb, e.g.u32(node));
        }
        let esp = e.thread().reg(4);
        e.thread().set_reg(4, esp + 8);
    });
    r
}

async fn raise_exception(a: crate::api::Args) -> Ret {
    let (code, flags, n, params_p) = (a.get(0), a.get(1), a.get(2), a.get(3));
    if code == 0x406D_1388 {
        return Ret::V(0); // MS_VC_EXCEPTION (SetThreadName)
    }
    let (rec, ctx, dc, mut frame) = with(|e| {
        let params: Vec<u32> = (0..n.min(15)).map(|i| e.g.u32(params_p + 4 * i)).collect();
        if e.trace_api.contains("seh") {
            let what = cxx_exception_type(e, code, params_p, n);
            e.log(&format!("RaiseException {code:#x}{what}"));
        }
        let (rec, ctx, dc) = exception_frame(e, code, flags & 1, &params, a.esp);
        let teb = e.thread().teb;
        (rec, ctx, dc, e.g.u32(teb))
    });
    while frame != 0xFFFF_FFFF && frame != 0 {
        let handler = with(|e| e.g.u32(frame + 4));
        let disposition = execute_handler(handler, rec, frame, ctx, dc).await;
        with(|e| {
            if e.trace_api.contains("seh") {
                e.log(&format!("SEH: code {code:#x} frame {frame:#x} handler {handler:#x} -> {disposition} next {:#x}", e.g.u32(frame)));
            }
        });
        match disposition {
            0 => return Ret::V(0), // ExceptionContinueExecution
            _ => frame = with(|e| e.g.u32(frame)),
        }
    }
    with(|e| {
        let filter = e.exception_filter;
        let what = cxx_exception_type(e, code, params_p, n);
        let ebp = e.thread().reg(5);
        let bt = crate::api::backtrace(e, ebp, a.esp);
        e.stop(format!("unhandled exception {code:#010x}{what} raised from {:#010x} (filter {filter:#x}) stack {bt:x?}", e.g.u32(a.esp)));
    });
    Ret::Stop(abi::PROCESS_EXIT)
}

/// For MSVC C++ exceptions: the RTTI name of the thrown type, and what() for std::exception.
fn cxx_exception_type(e: &Emu, code: u32, params_p: u32, n: u32) -> String {
    if code != 0xE06D_7363 || n < 3 {
        return String::new();
    }
    let obj = e.g.u32(params_p + 4);
    let throw_info = e.g.u32(params_p + 8);
    if throw_info == 0 {
        return " (rethrow)".into();
    }
    let cta = e.g.u32(throw_info + 12);
    let mut names = Vec::new();
    for i in 0..e.g.u32(cta).min(4) {
        let ct = e.g.u32(cta + 4 + 4 * i);
        let td = e.g.u32(ct + 4);
        names.push(e.g.cstr(td + 8));
    }
    // std::exception: vtable, then const char* _m_what
    let what = e.g.cstr(e.g.u32(obj + 4));
    let what = if what.len() > 2 && what.len() < 200 && what.chars().all(|c| c.is_ascii_graphic() || c == ' ') { format!(" what=\"{what}\"") } else { String::new() };
    format!(" C++ {names:?}{what}")
}

async fn rtl_unwind(a: crate::api::Args) -> Ret {
    let (target, rec_in, retval) = (a.get(0), a.get(2), a.get(3));
    let (rec, ctx, dc) = with(|e| {
        let (rec, ctx, dc) = exception_frame(e, 0xC000_0027, 0, &[], a.esp);
        if rec_in != 0 {
            let v = e.g.slice(rec_in, 80).to_vec();
            e.g.write(rec, &v);
        }
        let f = e.g.u32(rec + 4) | EXCEPTION_UNWINDING | if target == 0 { EXCEPTION_EXIT_UNWIND } else { 0 };
        e.g.w32(rec + 4, f);
        (rec, ctx, dc)
    });
    loop {
        let (frame, teb) = with(|e| {
            let teb = e.thread().teb;
            (e.g.u32(teb), teb)
        });
        if frame == target || frame == 0xFFFF_FFFF || frame == 0 {
            break;
        }
        let handler = with(|e| e.g.u32(frame + 4));
        execute_handler(handler, rec, frame, ctx, dc).await;
        with(|e| {
            let next = e.g.u32(frame);
            e.g.w32(teb, next);
        });
    }
    Ret::V(retval)
}

trait PrevOut {
    fn max_with_prev(self, e: &mut Emu, out: u32, prev: u32) -> Ret;
}
impl PrevOut for Ret {
    fn max_with_prev(self, e: &mut Emu, out: u32, prev: u32) -> Ret {
        if out != 0 {
            e.g.w32(out, prev);
        }
        self
    }
}

fn read_systemtime(e: &Emu, p: u32) -> [u16; 8] {
    let v: Vec<u16> = (0..8).map(|i| e.g.u16(p + 2 * i)).collect();
    [v[0], v[1], v[3], v[2], v[4], v[5], v[6], v[7]]
}

fn fmt_ret(e: &mut Emu, buf: u32, cap: u32, s: &str) -> Ret {
    if cap == 0 {
        return Ret::V(s.len() as u32 + 1);
    }
    e.g.put_cstr(buf, s, cap);
    Ret::V(s.len() as u32 + 1)
}

fn cached_str(e: &mut Emu, key: &str, s: &str, wide: bool) -> u32 {
    if let Some(&p) = e.string_cache.get(key) {
        return p;
    }
    let p = if wide {
        let units: Vec<u16> = s.encode_utf16().collect();
        let p = e.alloc(2 * units.len() as u32 + 4);
        for (i, u) in units.iter().enumerate() {
            e.g.w16(p + 2 * i as u32, *u);
        }
        p
    } else {
        let p = e.alloc(s.len() as u32 + 2);
        let bytes: Vec<u8> = s.chars().map(|c| c as u8).collect();
        e.g.write(p, &bytes);
        p
    };
    e.string_cache.insert(key.to_string(), p);
    p
}

fn init_cs(e: &mut Emu, cs: u32) {
    e.g.fill(cs, 24, 0);
    e.g.w32(cs + 4, 0xFFFF_FFFF);
}

/// I/O completes synchronously: fill OVERLAPPED.Internal/InternalHigh and
/// signal its event.
fn complete_overlapped(e: &mut Emu, ov: u32, n: u32) {
    e.g.w32(ov, 0);
    e.g.w32(ov + 4, n);
    let ev = e.g.u32(ov + 16);
    if let Some(Object::Event { signaled, .. }) = e.objects.get(ev) {
        *signaled = true;
    }
    e.signal_gen += 1;
}

fn create_named(e: &mut Emu, name_ptr: u32, obj: Object) -> Ret {
    let name = e.g.cstr(name_ptr);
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

fn handle_tid(e: &mut Emu, h: u32) -> u32 {
    if h == CURRENT_THREAD {
        return e.current;
    }
    match e.objects.get(h) {
        Some(Object::Thread(t)) => *t,
        _ => 0,
    }
}

/// Is the object signalled (and consume it for auto-reset events / mutexes)?
fn try_acquire(e: &mut Emu, h: u32, consume: bool) -> bool {
    let me = e.current;
    let tid_exited = |e: &Emu, t: u32| e.threads.get(&t).is_none_or(|t| t.exited.is_some());
    match e.objects.map.get(&h) {
        Some(Object::Thread(t)) => {
            let t = *t;
            tid_exited(e, t)
        }
        Some(_) => match e.objects.get(h) {
            Some(Object::Event { manual, signaled }) => {
                let s = *signaled;
                if s && consume && !*manual {
                    *signaled = false;
                }
                s
            }
            Some(Object::Mutex { owner, count }) => {
                if *owner == 0 || *owner == me {
                    if consume {
                        *owner = me;
                        *count += 1;
                    }
                    true
                } else {
                    false
                }
            }
            Some(Object::Semaphore { count, .. }) => {
                if *count > 0 {
                    if consume {
                        *count -= 1;
                    }
                    true
                } else {
                    false
                }
            }
            _ => true,
        },
        None => h == CURRENT_PROCESS && false,
    }
}

fn wait_objects(e: &mut Emu, hs: &[u32], all: bool, ms: u32) -> Ret {
    if all {
        if hs.iter().all(|&h| try_acquire(e, h, false)) {
            for &h in hs {
                try_acquire(e, h, true);
            }
            clear_deadline(e);
            return Ret::V(0);
        }
    } else {
        for (i, &h) in hs.iter().enumerate() {
            if try_acquire(e, h, true) {
                clear_deadline(e);
                return Ret::V(i as u32);
            }
        }
    }
    if ms == 0 {
        return Ret::V(WAIT_TIMEOUT);
    }
    let dl = deadline(e, ms);
    if let Some(d) = dl {
        if now(e) >= d {
            clear_deadline(e);
            return Ret::V(WAIT_TIMEOUT);
        }
    }
    Ret::Block(Wait::Objects(dl))
}

/// SleepEx / WaitForSingleObjectEx: alertable waits run queued APCs.
async fn alertable_wait(handle: Option<u32>, ms: u32, alertable: bool) -> Ret {
    let start = with(|e| now(e));
    loop {
        if alertable {
            let apcs: Vec<(u32, u32)> = with(|e| e.thread().apcs.drain(..).collect());
            if !apcs.is_empty() {
                for (f, data) in apcs {
                    call_guest(f, vec![data]).await;
                }
                return Ret::V(0xC0); // WAIT_IO_COMPLETION
            }
        }
        let (signalled, t) = with(|e| (handle.is_some_and(|h| try_acquire(e, h, true)), now(e)));
        if signalled {
            return Ret::V(0);
        }
        if ms != 0xFFFF_FFFF && t - start >= ms as f64 {
            return Ret::V(if handle.is_some() { WAIT_TIMEOUT } else { 0 });
        }
        let wake = if ms == 0xFFFF_FFFF { None } else { Some(start + ms as f64) };
        crate::api::block(if handle.is_some() { Wait::Objects(wake) } else { Wait::Until(wake.unwrap_or(t + 10.0)) }).await;
    }
}

fn sleep(e: &mut Emu, ms: u32) -> Ret {
    if ms == 0 {
        // yield once: the retry after resuming completes
        let t = e.thread();
        if t.deadline.take().is_some() {
            return Ret::V(0);
        }
        t.deadline = Some(0.0);
        return Ret::Block(Wait::None);
    }
    let d = deadline(e, ms).unwrap_or(f64::INFINITY);
    if now(e) >= d {
        clear_deadline(e);
        return Ret::V(0);
    }
    Ret::Block(Wait::Until(d))
}

pub(crate) fn create_file(e: &mut Emu, path: &str, access: u32, disposition: u32) -> Ret {
    let r = create_file_inner(e, path, access, disposition);
    if e.trace_api.contains("files") {
        e.log(&format!("CreateFile({path:?}, access {access:#x}, disposition {disposition}) -> {r:?}"));
    }
    r
}

fn create_file_inner(e: &mut Emu, path: &str, access: u32, disposition: u32) -> Ret {
    let write = access & 0x4000_0000 != 0;
    let exists = e.vfs.exists_file(path);
    // 1 CREATE_NEW 2 CREATE_ALWAYS 3 OPEN_EXISTING 4 OPEN_ALWAYS 5 TRUNCATE_EXISTING
    let key = match disposition {
        3 | 5 if !exists => {
            set_last_error(e, if e.vfs.exists_dir(path.rsplit_once(['\\', '/']).map_or(".", |p| p.0)) { ERROR_FILE_NOT_FOUND } else { ERROR_PATH_NOT_FOUND });
            return Ret::V(INVALID_HANDLE);
        }
        1 if exists => {
            set_last_error(e, 80);
            return Ret::V(INVALID_HANDLE);
        }
        2 | 5 => {
            let parent = e.vfs.resolve(path);
            if let Some((d, _)) = parent.rsplit_once('\\') {
                if !e.vfs.exists_dir(d) {
                    set_last_error(e, ERROR_PATH_NOT_FOUND);
                    return Ret::V(INVALID_HANDLE);
                }
            }
            e.vfs.create(path, true)
        }
        1 | 4 => {
            let parent = e.vfs.resolve(path);
            if let Some((d, _)) = parent.rsplit_once('\\') {
                if !e.vfs.exists_dir(d) {
                    set_last_error(e, ERROR_PATH_NOT_FOUND);
                    return Ret::V(INVALID_HANDLE);
                }
            }
            e.vfs.create(path, false)
        }
        _ => e.vfs.file_key(path),
    };
    if e.trace_files {
        e.log(&format!("CreateFile({path}, write={write}) -> ok"));
    }
    set_last_error(e, if exists && matches!(disposition, 2 | 4) { ERROR_ALREADY_EXISTS } else { 0 });
    Ret::V(e.objects.add(Object::File(OpenFile { key, pos: 0, write, console: false })))
}

fn find_next(e: &mut Emu, h: u32, out: u32) -> bool {
    find_next_ex(e, h, out, false)
}

/// Fill WIN32_FIND_DATAA, or WIN32_FIND_DATAW (wide = true: UTF-16 names).
pub fn find_next_ex(e: &mut Emu, h: u32, out: u32, wide: bool) -> bool {
    let Some(Object::Find(st)) = e.objects.get(h) else { return false };
    if st.next >= st.entries.len() {
        set_last_error(e, ERROR_NO_MORE_FILES);
        return false;
    }
    let (name, dir, size) = st.entries[st.next].clone();
    st.next += 1;
    e.g.fill(out, if wide { 592 } else { 320 }, 0);
    e.g.w32(out, if dir { 0x10 } else { 0x20 });
    e.g.w32(out + 28, (size >> 32) as u32);
    e.g.w32(out + 32, size as u32);
    if wide {
        e.g.put_wstr(out + 44, &name, 260);
    } else {
        e.g.put_cstr(out + 44, &name, 260);
    }
    true
}

/// FindFirstFile with an already decoded pattern.
pub fn find_first(e: &mut Emu, pattern: &str, out: u32, wide: bool) -> Ret {
    let entries = e.vfs.find(pattern);
    if entries.is_empty() {
        set_last_error(e, ERROR_FILE_NOT_FOUND);
        return Ret::V(INVALID_HANDLE);
    }
    let h = e.objects.add(Object::Find(FindState { entries, next: 0 }));
    find_next_ex(e, h, out, wide);
    Ret::V(h)
}

/// MsgWaitForMultipleObjects: objects as WaitForMultipleObjects, plus
/// WAIT_OBJECT_0 + n when the thread has queued messages.
pub fn msg_wait(e: &mut Emu, hs: &[u32], all: bool, ms: u32) -> Ret {
    if !e.thread().messages.is_empty() {
        clear_deadline(e);
        return Ret::V(hs.len() as u32);
    }
    match wait_objects(e, hs, all, 0) {
        Ret::V(WAIT_TIMEOUT) => {}
        other => return other,
    }
    if ms == 0 {
        return Ret::V(WAIT_TIMEOUT);
    }
    let dl = deadline(e, ms);
    let t = now(e);
    if dl.is_some_and(|d| t >= d) {
        clear_deadline(e);
        return Ret::V(WAIT_TIMEOUT);
    }
    // wake on a message, or poll the objects every few milliseconds
    let poll = t + 4.0;
    Ret::Block(Wait::Message(Some(dl.map_or(poll, |d| d.min(poll)))))
}

fn get_module_handle(e: &mut Emu, name: String, ptr: u32) -> Ret {
    if ptr == 0 {
        return Ret::V(e.image_base);
    }
    match pe::find_module(e, &name) {
        Some(i) => Ret::V(e.modules[i].base),
        None if super::is_emulated_dll(&name) => Ret::V(pe::emulated_module(e, &name)),
        None => {
            set_last_error(e, 126);
            Ret::V(0)
        }
    }
}

/// Debug ("dumpimage" in the trace list): save the images of loaded DLLs once.
pub fn dump_dll_images(e: &mut Emu) {
    if !e.trace_api.contains("dumpimage") || e.string_cache.contains_key("dumped") {
        return;
    }
    let mods: Vec<(u32, u32)> = e.modules.iter().filter(|m| !m.emulated && m.is_dll).map(|m| (m.base, m.size)).collect();
    if mods.is_empty() {
        return;
    }
    e.string_cache.insert("dumped".into(), 0);
    for (base, size) in mods {
        let img = e.g.slice(base, size as usize).to_vec();
        e.host.persist(&format!("image-{base:x}.bin"), &img);
    }
}

fn module_path(e: &Emu, h: u32) -> String {
    let base = if h == 0 { e.image_base } else { h };
    e.modules.iter().find(|m| m.base == base).map(|m| m.path.clone()).unwrap_or_default()
}

fn get_proc_address(e: &mut Emu, h: u32, name_ptr: u32) -> u32 {
    dump_dll_images(e);
    let Some(m) = e.modules.iter().find(|m| m.base == h).cloned() else { return 0 };
    let name = if name_ptr < 0x10000 { format!("#{name_ptr}") } else { e.g.cstr(name_ptr) };
    if m.emulated {
        if super::lookup_api(&m.name, &name).is_some() {
            return e.thunk_for(&m.name, &name);
        }
        e.log(&format!("GetProcAddress({}, {name}): not emulated", m.name));
        // Hand out a thunk that reports the missing API only if it is ever
        // called: packed DLLs (UPX, bass) resolve their whole import list
        // this way and give up on the first failure.  KERNEL32 functions that
        // Windows XP lacks stay absent: runtimes probe for them (FlsAlloc,
        // EncodePointer, ...) and fall back.
        let probe = m.name == "KERNEL32.DLL" && is_post_xp_kernel32(&name);
        if !probe && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '@' || c == '#') {
            return e.thunk_for(&m.name, &name);
        }
        set_last_error(e, 127);
        return 0;
    }
    let r = if name_ptr < 0x10000 { m.ordinals.get(&name_ptr).copied() } else { m.exports.get(&name).copied() };
    if e.trace_api.contains("gpa") {
        e.log(&format!("GetProcAddress({}, {name}) -> {:#x}", m.name, r.unwrap_or(0)));
    }
    // debug: "wrap:PATTERN" logs calls of matching stdcall exports (name@N)
    if let Some(target) = r {
        let pat = e.trace_api.iter().find_map(|t| t.strip_prefix("wrap:")).map(str::to_string);
        if pat.is_some_and(|p| name.contains(p.as_str())) {
            if let Some(n) = name.rsplit_once('@').and_then(|(_, n)| n.parse::<u32>().ok()) {
                return e.wrap_export(&name, target, n / 4);
            }
        }
    }
    r.unwrap_or_else(|| {
        set_last_error(e, 127);
        0
    })
}

async fn load_library(name_ptr: u32, wide: bool) -> Ret {
    let name = with(|e| if wide { e.g.wstr(name_ptr) } else { e.g.cstr(name_ptr) });
    enum Step {
        Done(u32),
        Init(Vec<u32>, u32),
    }
    let step = with(|e| {
        if let Some(i) = pe::find_module(e, &name) {
            return Step::Done(e.modules[i].base);
        }
        if let Some((path, bytes)) = e.vfs.read_module_file(&name) {
            let short = crate::api::normalise_dll(&name);
            match pe::load(e, &bytes, &short, &path) {
                Ok(l) => {
                    e.log(&format!("LoadLibrary({name}) -> loaded image at {:#x}", l.base));
                    let mut init = l.new_dlls;
                    init.push(l.base);
                    return Step::Init(init, l.base);
                }
                Err(err) => {
                    e.log(&format!("LoadLibrary({name}) failed: {err}"));
                    return Step::Done(0);
                }
            }
        }
        if super::is_emulated_dll(&name) {
            let b = pe::emulated_module(e, &name);
            return Step::Done(b);
        }
        e.log(&format!("LoadLibrary({name}) -> not available"));
        set_last_error(e, 126);
        Step::Done(0)
    });
    match step {
        Step::Done(b) => Ret::V(b),
        Step::Init(dlls, base) => {
            run_dll_mains(dlls).await;
            Ret::V(base)
        }
    }
}

/// DllMain(hinst, DLL_PROCESS_ATTACH, 0) for each image, in order.
async fn run_dll_mains(dlls: Vec<u32>) {
    for b in dlls {
        let entry = with(|e| e.modules.iter().find(|m| m.base == b).map_or(0, |m| m.entry));
        if entry != 0 {
            let ok = call_guest(entry, vec![b, 1, 0]).await;
            with(|e| e.log(&format!("DllMain({b:#x}) -> {ok}")));
        }
    }
}

pub fn cp1252_to_unicode(b: u8) -> u16 {
    const HIGH: [u16; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D, 0x017D, 0x8F,
        0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    if (0x80..0xA0).contains(&b) { HIGH[(b - 0x80) as usize] } else { b as u16 }
}

fn ctype1(c: u16) -> u16 {
    let ch = char::from_u32(c as u32).unwrap_or('\0');
    let mut t = 0;
    if ch.is_uppercase() {
        t |= 0x1;
    }
    if ch.is_lowercase() {
        t |= 0x2;
    }
    if ch.is_ascii_digit() {
        t |= 0x4;
    }
    if ch.is_whitespace() {
        t |= 0x8;
    }
    if ch.is_ascii_punctuation() {
        t |= 0x10;
    }
    if ch.is_control() {
        t |= 0x20;
    }
    if ch == ' ' || ch == '\t' {
        t |= 0x40;
    }
    if ch.is_ascii_hexdigit() {
        t |= 0x80;
    }
    if ch.is_alphabetic() {
        t |= 0x100;
    }
    t
}

fn locale_info(lctype: u32) -> String {
    match lctype & 0xFFFF {
        0x1 => "0409",
        0x3 => "ENU",
        0x5 | 0x6 => "United States",
        0x7 => "USA",
        0xB => "437",
        0x1004 => "1252",
        0xE => ".",
        0xF => ",",
        0x14 => "$",
        0x59 => "en",
        0x5A => "US",
        0x1001 => "English",
        0x1002 => "United States",
        0x2 => "English (United States)",
        0x4 => "English",
        0x8 => "United States",
        0x9 => "1",
        0xA => "1",
        0x5C => "English (United States)",
        _ => "",
    }
    .to_string()
}

/// KERNEL32 exports added after Windows XP SP3 that runtimes probe for with
/// GetProcAddress (and work without).
fn is_post_xp_kernel32(name: &str) -> bool {
    name.starts_with("Fls")
        || name.ends_with("Ex") && (name.starts_with("InitializeCriticalSection") || name.starts_with("CreateEvent") || name.starts_with("CreateSemaphore") || name.starts_with("CreateMutex") || name.starts_with("GetLocaleInfo") || name.starts_with("LCMapString") || name.starts_with("CompareString"))
        || name.starts_with("InitOnce")
        || name.starts_with("CreateThreadpool")
        || name.contains("Threadpool")
        || name.contains("SRWLock")
        || name.contains("ConditionVariable")
        || matches!(
            name,
            "EncodePointer"
                | "DecodePointer"
                | "EncodeSystemPointer"
                | "DecodeSystemPointer"
                | "SetThreadStackGuarantee"
                | "GetTickCount64"
                | "FlushProcessWriteBuffers"
                | "GetCurrentProcessorNumber"
                | "GetLogicalProcessorInformation"
                | "GetLogicalProcessorInformationEx"
                | "CreateSymbolicLinkW"
                | "CreateSymbolicLinkA"
                | "SetDefaultDllDirectories"
                | "AddDllDirectory"
                | "GetFileInformationByHandleEx"
                | "SetFileInformationByHandle"
                | "GetSystemTimePreciseAsFileTime"
                | "SetThreadPreferredUILanguages"
                | "GetThreadPreferredUILanguages"
                | "GetUserDefaultLocaleName"
                | "LocaleNameToLCID"
                | "LCIDToLocaleName"
                | "IsValidLocaleName"
                | "EnumSystemLocalesEx"
                | "GetDateFormatEx"
                | "GetTimeFormatEx"
                | "GetDynamicTimeZoneInformation"
                | "QueryFullProcessImageNameW"
                | "QueryFullProcessImageNameA"
                | "Wow64DisableWow64FsRedirection"
                | "Wow64RevertWow64FsRedirection"
                | "IsWow64Process"
                | "GetNativeSystemInfo"
                | "SetProcessDEPPolicy"
                | "GetProcessDEPPolicy"
                | "RegisterApplicationRestart"
                | "RegisterApplicationRecoveryCallback"
                | "GetErrorMode"
                | "SetSearchPathMode"
                | "AppPolicyGetProcessTerminationMethod"
        )
}
