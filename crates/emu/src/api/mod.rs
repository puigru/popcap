//! Win32 API emulation: registry, argument access and the dispatcher that
//! runs API implementations (synchronous or async continuations).

pub mod advapi32;
pub mod compat;
pub mod crt;
pub mod env;
pub mod gdi32;
pub mod helper;
pub mod kernel32;
pub mod misc;
pub mod msacm;
pub mod printf;
pub mod stdio;
pub mod urlmon;
pub mod user32;
pub mod version;
pub mod wide;
pub mod winmm;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use x86jit::abi;

use crate::process::{with, Emu};
use crate::thread::{ApiFuture, Pending, Request, Wait};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ret {
    V(u32),
    V64(u64),
    /// floating point result in ST0 (cdecl/x87 convention)
    F64(f64),
    /// suspend and call the API again later (synchronous handlers only)
    Block(Wait),
    /// leave the thread (THREAD_EXIT) or the process (PROCESS_EXIT)
    Stop(u32),
}

impl From<u32> for Ret {
    fn from(v: u32) -> Ret {
        Ret::V(v)
    }
}
impl From<bool> for Ret {
    fn from(v: bool) -> Ret {
        Ret::V(v as u32)
    }
}
impl From<i32> for Ret {
    fn from(v: i32) -> Ret {
        Ret::V(v as u32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Conv {
    Stdcall,
    Cdecl,
}

pub type SyncFn = fn(&mut Emu, &Args) -> Ret;
pub type AsyncFn = fn(Args) -> ApiFuture;

#[derive(Clone, Copy)]
pub enum ApiFn {
    Sync(SyncFn),
    Async(AsyncFn),
}

#[derive(Clone, Copy)]
pub struct ApiDef {
    pub nargs: u32,
    pub conv: Conv,
    pub func: ApiFn,
}

/// Arguments of the current call: [esp] is the return address.
#[derive(Clone, Debug)]
pub struct Args {
    pub esp: u32,
    /// the first 16 argument words (no API takes more; read without
    /// allocating, millions of calls per minute)
    pub v: [u32; 16],
}

impl Args {
    /// Arguments given directly (adapters that call another API).
    pub fn new(esp: u32, args: &[u32]) -> Args {
        let mut v = [0u32; 16];
        v[..args.len()].copy_from_slice(args);
        Args { esp, v }
    }
    pub fn get(&self, i: usize) -> u32 {
        self.v.get(i).copied().unwrap_or(0)
    }
    pub fn i(&self, i: usize) -> i32 {
        self.get(i) as i32
    }
    /// address of argument i (for varargs)
    pub fn addr(&self, i: usize) -> u32 {
        self.esp + 4 + 4 * i as u32
    }
}

pub struct Registry {
    map: HashMap<(String, String), ApiDef>,
}

impl Registry {
    pub fn sync(&mut self, dll: &str, name: &str, nargs: u32, f: SyncFn) {
        self.map.insert((dll.to_string(), name.to_string()), ApiDef { nargs, conv: Conv::Stdcall, func: ApiFn::Sync(f) });
    }
    pub fn cdecl(&mut self, dll: &str, name: &str, f: SyncFn) {
        self.map.insert((dll.to_string(), name.to_string()), ApiDef { nargs: 0, conv: Conv::Cdecl, func: ApiFn::Sync(f) });
    }
    pub fn asynch(&mut self, dll: &str, name: &str, nargs: u32, f: AsyncFn) {
        self.map.insert((dll.to_string(), name.to_string()), ApiDef { nargs, conv: Conv::Stdcall, func: ApiFn::Async(f) });
    }
    pub fn async_cdecl(&mut self, dll: &str, name: &str, f: AsyncFn) {
        self.map.insert((dll.to_string(), name.to_string()), ApiDef { nargs: 8, conv: Conv::Cdecl, func: ApiFn::Async(f) });
    }
    pub fn has(&self, dll: &str) -> bool {
        self.map.keys().any(|(d, _)| d == dll)
    }
    pub fn contains(&self, dll: &str, name: &str) -> bool {
        self.map.contains_key(&(dll.to_string(), name.to_string()))
    }
    /// Register "name" as the same implementation as the already registered "existing".
    pub fn alias(&mut self, dll: &str, name: &str, existing: &str) {
        let def = *self.map.get(&(dll.to_string(), existing.to_string())).unwrap_or_else(|| panic!("alias: {dll}!{existing} not registered"));
        self.map.insert((dll.to_string(), name.to_string()), def);
    }
    /// Register "name" with "f", taking argument count and convention from "existing".
    pub fn like(&mut self, dll: &str, name: &str, existing: &str, f: SyncFn) {
        let def = *self.map.get(&(dll.to_string(), existing.to_string())).unwrap_or_else(|| panic!("like: {dll}!{existing} not registered"));
        self.map.insert((dll.to_string(), name.to_string()), ApiDef { func: ApiFn::Sync(f), ..def });
    }
}

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| {
        let mut r = Registry { map: HashMap::new() };
        kernel32::register(&mut r);
        user32::register(&mut r);
        gdi32::register(&mut r);
        advapi32::register(&mut r);
        winmm::register(&mut r);
        misc::register(&mut r);
        msacm::register(&mut r);
        urlmon::register(&mut r);
        crt::register(&mut r);
        stdio::register(&mut r);
        compat::register(&mut r);
        version::register(&mut r);
        env::register(&mut r);
        wide::register(&mut r);
        crate::gfx::register(&mut r);
        r
    })
}

pub fn normalise_dll(dll: &str) -> String {
    let base = dll.rsplit(['\\', '/']).next().unwrap_or(dll).to_ascii_uppercase();
    if base.contains('.') { base } else { format!("{base}.DLL") }
}

pub fn lookup_api(dll: &str, name: &str) -> Option<ApiDef> {
    registry().map.get(&(normalise_dll(dll), name.to_string())).copied()
}

/// x86 implementations of APIs that only touch the TEB.  They are called
/// millions of times (the CRT's per-thread data goes through TlsGetValue and
/// Get/SetLastError), so a host round trip per call would dominate; as guest
/// code they are recompiled and run at native speed.
/// TEB layout: LastErrorValue at fs:[0x34], TlsSlots[64] at fs:[0xE10].
pub fn native_stub(dll: &str, name: &str) -> Option<&'static [u8]> {
    if dll != "KERNEL32.DLL" {
        return None;
    }
    Some(match name {
        // mov eax, fs:[0x34]; ret
        "GetLastError" => &[0x64, 0xA1, 0x34, 0, 0, 0, 0xC3],
        // mov eax, [esp+4]; mov fs:[0x34], eax; ret 4
        "SetLastError" => &[0x8B, 0x44, 0x24, 0x04, 0x64, 0xA3, 0x34, 0, 0, 0, 0xC2, 0x04, 0x00],
        // mov eax, [esp+4]; and eax, 63; mov eax, fs:[eax*4+0xE10]; mov dword fs:[0x34], 0; ret 4
        "TlsGetValue" => &[
            0x8B, 0x44, 0x24, 0x04, 0x83, 0xE0, 0x3F, 0x64, 0x8B, 0x04, 0x85, 0x10, 0x0E, 0, 0, 0x64, 0xC7, 0x05, 0x34, 0, 0, 0, 0, 0, 0,
            0, 0xC2, 0x04, 0x00,
        ],
        // mov eax, [esp+4]; and eax, 63; mov ecx, [esp+8]; mov fs:[eax*4+0xE10], ecx; mov eax, 1; ret 8
        "TlsSetValue" => &[
            0x8B, 0x44, 0x24, 0x04, 0x83, 0xE0, 0x3F, 0x8B, 0x4C, 0x24, 0x08, 0x64, 0x89, 0x0C, 0x85, 0x10, 0x0E, 0, 0, 0xB8, 1, 0, 0, 0,
            0xC2, 0x08, 0x00,
        ],
        _ => return None,
    })
}

/// DLLs emulated by the runtime (LoadLibrary succeeds without a file).
pub fn is_emulated_dll(dll: &str) -> bool {
    registry().has(&normalise_dll(dll))
}

/// Names of every function implemented for an emulated DLL (sorted).
pub fn exports_of(dll: &str) -> Vec<String> {
    let d = normalise_dll(dll);
    let mut v: Vec<String> = registry().map.keys().filter(|(k, _)| *k == d).map(|(_, n)| n.clone()).collect();
    v.sort();
    v
}

// ---------------------------------------------------------------------------
// handles

pub enum Object {
    File(crate::vfs::OpenFile),
    Find(crate::vfs::FindState),
    Event { manual: bool, signaled: bool },
    Mutex { owner: u32, count: u32 },
    Semaphore { count: i32, max: i32 },
    Thread(u32),
    Mapping { file: Option<u32>, size: u32, view: u32 },
    RegKey(String),
    /// WINMM mmio file: contents at guest `base`; `owned` when we allocated it
    Mmio { base: u32, size: u32, pos: u32, owned: bool },
    /// MSACM32 conversion stream
    Acm(Box<msacm::Stream>),
    Internet,
    Other(&'static str),
}

#[derive(Default)]
pub struct Objects {
    pub map: HashMap<u32, Object>,
    next: u32,
}

impl Objects {
    pub fn add(&mut self, o: Object) -> u32 {
        if self.next == 0 {
            self.next = 0x100;
        }
        let h = self.next;
        self.next += 4;
        self.map.insert(h, o);
        h
    }
    pub fn get(&mut self, h: u32) -> Option<&mut Object> {
        self.map.get_mut(&h)
    }
    pub fn remove(&mut self, h: u32) -> Option<Object> {
        self.map.remove(&h)
    }
}

// ---------------------------------------------------------------------------
// async helpers used by API implementations

struct CallGuest {
    target: u32,
    args: Vec<u32>,
    issued: bool,
}

impl Future for CallGuest {
    type Output = u32;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<u32> {
        if !self.issued {
            self.issued = true;
            let (target, args) = (self.target, std::mem::take(&mut self.args));
            with(|e| e.thread().request = Some(Request::Call { target, args }));
            return Poll::Pending;
        }
        match with(|e| e.thread().callback_result.take()) {
            Some(v) => Poll::Ready(v),
            None => Poll::Pending,
        }
    }
}

/// Call guest code (stdcall or cdecl: the stack pointer is restored afterwards).
pub fn call_guest(target: u32, args: Vec<u32>) -> impl Future<Output = u32> {
    CallGuest { target, args, issued: false }
}

struct BlockOnce {
    wait: Wait,
    done: bool,
}

impl Future for BlockOnce {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.done {
            return Poll::Ready(());
        }
        self.done = true;
        let w = self.wait;
        with(|e| e.thread().request = Some(Request::Block(w)));
        Poll::Pending
    }
}

/// Suspend the thread once (the scheduler resumes it when "wait" may be satisfied).
pub fn block(wait: Wait) -> impl Future<Output = ()> {
    BlockOnce { wait, done: false }
}

fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

// ---------------------------------------------------------------------------
// dispatcher

fn read_args(e: &Emu, esp: u32, n: u32) -> Args {
    debug_assert!(n <= 16);
    let mut v = [0u32; 16];
    for (i, w) in v.iter_mut().enumerate() {
        *w = e.g.u32(esp + 4 + 4 * i as u32);
    }
    Args { esp, v }
}

/// Complete an API call: set EAX/EDX, pop the return address (and stdcall
/// arguments) and return the guest address to continue at.
fn finish(e: &mut Emu, cpu: u32, def: &ApiDef, ret: Ret) -> u32 {
    let esp = e.cpu_reg(cpu, 4);
    match ret {
        Ret::V(v) => e.set_cpu_reg(cpu, 0, v),
        Ret::V64(v) => {
            e.set_cpu_reg(cpu, 0, v as u32);
            e.set_cpu_reg(cpu, 2, (v >> 32) as u32);
        }
        Ret::F64(v) => crt::fpu_push(e, v),
        Ret::Stop(code) => return code,
        Ret::Block(_) => unreachable!(),
    }
    let ret_addr = e.g.u32(esp);
    let pop = if def.conv == Conv::Stdcall { 4 * def.nargs } else { 0 };
    e.set_cpu_reg(cpu, 4, esp + 4 + pop);
    ret_addr
}

/// The "host" import: run API thunk "id" for the thread owning "cpu".
pub fn dispatch(cpu: u32, raw_id: u32) -> u32 {
    let resume = raw_id & abi::HOST_RESUME != 0;
    let after_callback = raw_id & abi::HOST_RESUME_CALLBACK != 0;
    let id = raw_id & !(abi::HOST_RESUME | abi::HOST_RESUME_CALLBACK);
    let setup = with(|e| -> Result<(ApiDef, Option<ApiFuture>), u32> {
        if e.stopped.is_some() {
            return Err(abi::PROCESS_EXIT);
        }
        let tid = *e.cpu_to_tid.get(&cpu).expect("unknown cpu block");
        e.current = tid;
        let thunk = &e.thunks[id as usize];
        let Some(def) = thunk.def else {
            let msg = format!("unimplemented API {}!{}", thunk.dll, thunk.name);
            let ret = e.g.u32(e.cpu_reg(cpu, 4));
            if e.fatal_unimplemented {
                e.stop(format!("{msg} (called from {ret:#010x})"));
                return Err(abi::PROCESS_EXIT);
            }
            e.log(&msg);
            e.set_cpu_reg(cpu, 0, 0);
            let esp = e.cpu_reg(cpu, 4);
            e.set_cpu_reg(cpu, 4, esp + 4);
            return Err(ret);
        };
        e.stats.api_calls += 1;
        if after_callback {
            // A guest callback returned to CALLBACK_RET.  Find the API call that
            // issued it by its return slot; calls above it were abandoned by a
            // non-local exit (exception unwinding) and are dropped.
            let t = e.thread();
            let esp = t.reg(4);
            // the callback that returned is the one whose slot lies closest below esp
            let pos = t
                .pending
                .iter()
                .enumerate()
                .filter(|(_, p)| p.saved.is_some() && p.slot < esp)
                .max_by_key(|(_, p)| p.slot)
                .map(|(i, _)| i);
            let Some(pos) = pos else {
                e.stop(format!("callback returned (esp {esp:#x}) but no API call is waiting for it"));
                return Err(abi::PROCESS_EXIT);
            };
            t.pending.truncate(pos + 1);
            let p = t.pending.last_mut().unwrap();
            let saved = p.saved.take().unwrap();
            let pid = p.id;
            let fut = p.fut.take();
            let eax = t.reg(0);
            for r in 0..8 {
                t.set_reg(r, saved[r as usize]);
            }
            t.callback_result = Some(eax);
            t.wait = Wait::None;
            let Some(def) = e.thunks[pid as usize].def else { return Err(abi::PROCESS_EXIT) };
            if e.trace_api.contains("resumes") {
                *e.stats.api_counts.entry(format!("callback:{}", e.thunks[pid as usize].name)).or_default() += 1;
            }
            return Ok((def, fut));
        }
        if resume {
            // returning from a wait: continue the innermost pending call
            if e.trace_api.contains("resumes") {
                *e.stats.api_counts.entry(format!("resume:{}", e.thunks[id as usize].name)).or_default() += 1;
            }
            let t = e.thread();
            t.wait = Wait::None;
            if let Some(p) = t.pending.last_mut() {
                if p.id == id && p.saved.is_none() {
                    let fut = p.fut.take();
                    return Ok((def, fut));
                }
            }
            if !matches!(def.func, ApiFn::Sync(_)) {
                e.stop(format!("resume of {}!{} without a pending call", e.thunks[id as usize].dll, e.thunks[id as usize].name));
                return Err(abi::PROCESS_EXIT);
            }
        }
        if let Some((addr, last)) = e.watch {
            let v = e.g.u32(addr);
            if v != last {
                e.watch = Some((addr, v));
                let esp = e.cpu_reg(cpu, 4);
                let msg = format!("watch {addr:#x}: {last:#x} -> {v:#x} before {}!{} from {:#x}", e.thunks[id as usize].dll, e.thunks[id as usize].name, e.g.u32(esp));
                e.log(&msg);
            }
        }
        let name = &e.thunks[id as usize].name;
        if !e.trace_api.is_empty() && (e.trace_api.contains(name) || e.trace_api.contains("*")) {
            let esp = e.cpu_reg(cpu, 4);
            let a = read_args(e, esp, 4);
            let mut msg = format!("[{:x}] {}!{}({:x?}) from {:#x}", e.current, e.thunks[id as usize].dll, name, &a.v[..4.min(a.v.len())], e.g.u32(esp));
            if e.trace_api.contains("bt") {
                msg.push_str(&format!(" bt {:x?}", backtrace(e, e.cpu_reg(cpu, 5), esp)));
            }
            e.log(&msg);
        }
        e.thunks[id as usize].calls += 1;
        match def.func {
            ApiFn::Sync(f) => {
                let esp = e.cpu_reg(cpu, 4);
                let args = read_args(e, esp, def.nargs);
                let r = f(e, &args);
                if let Ret::Block(w) = r {
                    let g = e.signal_gen;
                    e.thread().wait_gen = g;
                    e.thread().wait = w;
                    return Err(abi::HOST_BLOCK);
                }
                Err(finish(e, cpu, &def, r))
            }
            ApiFn::Async(f) => {
                let esp = e.cpu_reg(cpu, 4);
                let args = read_args(e, esp, def.nargs);
                let fut = match e.wraps.get(&id).cloned() {
                    Some((name, target)) => boxed(wrapped_call(name, target, args)),
                    None => f(args),
                };
                e.thread().pending.push(Pending { id, fut: None, saved: None, slot: 0 });
                Ok((def, Some(fut)))
            }
        }
    });
    let (def, fut) = match setup {
        Ok(x) => x,
        Err(code) => return code,
    };
    let Some(mut fut) = fut else { return abi::PROCESS_EXIT };
    // poll without holding the emulator borrow (the future borrows it briefly)
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let poll = fut.as_mut().poll(&mut cx);
    with(|e| match poll {
        Poll::Ready(r) => {
            e.thread().pending.pop();
            if let Ret::Block(_) = r {
                e.stop("async API returned Block".into());
                return abi::PROCESS_EXIT;
            }
            finish(e, cpu, &def, r)
        }
        Poll::Pending => {
            let gen = e.signal_gen;
            let t = e.thread();
            if let Some(p) = t.pending.last_mut() {
                p.fut = Some(fut);
            }
            match t.request.take() {
                Some(Request::Call { target, args }) => {
                    let regs = t.regs();
                    if let Some(p) = t.pending.last_mut() {
                        p.saved = Some(regs);
                    }
                    let mut esp = regs[4];
                    for a in args.iter().rev() {
                        esp -= 4;
                        e.g.w32(esp, *a);
                    }
                    esp -= 4;
                    e.g.w32(esp, abi::CALLBACK_RET);
                    let t = e.thread();
                    if let Some(p) = t.pending.last_mut() {
                        p.slot = esp;
                    }
                    t.set_reg(4, esp);
                    t.set_u32(abi::CPU_EIP, target);
                    abi::HOST_CALLBACK
                }
                Some(Request::Block(w)) => {
                    t.wait = w;
                    t.wait_gen = gen;
                    abi::HOST_BLOCK
                }
                None => {
                    // pending on nothing: treat as a yield
                    t.wait = Wait::None;
                    abi::HOST_BLOCK
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// small helpers shared by API modules

pub fn set_last_error(e: &mut Emu, code: u32) {
    let teb = e.thread().teb;
    e.thread().last_error = code;
    e.g.w32(teb + 0x34, code);
}

/// Return addresses: the words above esp that point into code, plus the EBP chain.
pub fn backtrace(e: &Emu, mut ebp: u32, esp: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for i in 0..48 {
        let v = e.g.u32(esp + 4 * i);
        if e.modules.iter().any(|m| !m.emulated && v >= m.base && v < m.base + m.size && m.is_code(v)) {
            out.push(v);
        }
    }
    out.push(0);
    for _ in 0..16 {
        if ebp == 0 || ebp >= crate::mem::GUEST_SIZE - 8 {
            break;
        }
        out.push(e.g.u32(ebp + 4));
        ebp = e.g.u32(ebp);
    }
    out
}

pub fn boxed<F: Future<Output = Ret> + 'static>(f: F) -> ApiFuture {
    Box::pin(f)
}

/// Debug wrapper (see Emu::wrap_export): log, call the guest function, log the result.
async fn wrapped_call(name: String, target: u32, a: Args) -> Ret {
    let args: Vec<u32> = a.v.to_vec();
    let ret = with(|e| e.g.u32(a.esp));
    with(|e| e.log(&format!("-> {name}({args:x?}) from {ret:#x}")));
    let r = call_guest(target, args).await;
    with(|e| e.log(&format!("<- {name} = {r:#x}")));
    if name.contains("J2K_Decode") && r != 0 {
        let opts = with(|e| e.g.cstr(a.v[3]));
        with(|e| e.log(&format!("   options {opts:?}")));
        let (gle, ges) = with(|e| {
            let m = e.modules.iter().find(|m| m.name.contains("J2K")).cloned();
            m.map_or((0, 0), |m| (m.exports.get("_J2K_getLastError@0").copied().unwrap_or(0), m.exports.get("_J2K_getErrorStr@4").copied().unwrap_or(0)))
        });
        let code = call_guest(gle, vec![]).await;
        let s = call_guest(ges, vec![code]).await;
        with(|e| e.log(&format!("   J2K error {code}: {}", e.g.cstr(s))));
    }
    Ret::V(r)
}
