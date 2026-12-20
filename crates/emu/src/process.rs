//! The emulated process: memory, modules, threads, handles and API dispatch.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use x86jit::abi;

use crate::api::{self, ApiDef, ApiFn, Ret};
use crate::fasthash::FastMap;
use crate::host::Host;
use crate::mem::{Guest, Heap, Vm, GUEST_SIZE, THUNK_BASE, THUNK_END};
use crate::pe::Module;
use crate::thread::Thread;
use crate::vfs::Vfs;

thread_local! {
    static EMU: RefCell<Option<Emu>> = const { RefCell::new(None) };
    /// tier-2 data regions (next, end), reserved before the guest (see Emu::new)
    static TIER2_POOL: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// Room for 4096 tier-2 modules' data and stacks (untouched until used).
const TIER2_POOL_SIZE: u32 = 4096 * x86jit::llvm::MODULE_REGION;

/// Run "f" with the emulator.  Borrows are short: never hold one across guest execution.
pub fn with<R>(f: impl FnOnce(&mut Emu) -> R) -> R {
    EMU.with(|e| f(e.borrow_mut().as_mut().expect("emulator not initialised")))
}

pub fn install(emu: Emu) {
    EMU.with(|e| *e.borrow_mut() = Some(emu));
}

pub fn is_installed() -> bool {
    EMU.with(|e| e.borrow().is_some())
}

pub struct Thunk {
    pub dll: String,
    pub name: String,
    pub def: Option<ApiDef>,
    /// calls so far (statistics)
    pub calls: u64,
}

pub struct Emu {
    pub g: Guest,
    pub vm: Vm,
    pub heap: Heap,
    pub host: Box<dyn Host>,
    pub vfs: Vfs,
    /// guest code address -> function table index
    pub code: FastMap<u32, u32>,
    /// direct-mapped (addr, index) cache probed inline by generated code
    lookup_cache: Box<[u32]>,
    /// per-function hot counters for tiering up (see x86jit::Options::tier_counter)
    tier_counters: Box<[u32]>,
    /// tier 2 enabled (the embedding has a compiler) when > 0: the trigger count
    pub tier2_threshold: u32,
    /// functions that reached tier 2 in earlier sessions: their (cached)
    /// tier-2 code is requested as soon as tier 1 has compiled them
    pub tier2_eager: HashSet<u32>,
    /// entry -> table index of requested tier-2 compiles
    tier2_pending: HashMap<u32, u32>,
    tier2_done: HashSet<u32>,
    pub thunks: Vec<Thunk>,
    pub thunk_by_name: HashMap<(String, String), u32>,
    pending_thunks: Vec<u32>,
    pub modules: Vec<Module>,
    pub threads: BTreeMap<u32, Thread>,
    pub cpu_to_tid: FastMap<u32, u32>,
    pub new_threads: Vec<u32>,
    pub next_tid: u32,
    pub current: u32,
    pub peb: u32,
    pub image_base: u32,
    /// statically imported DLLs whose DllMain runs on the main thread before the exe entry
    pub dll_init_pending: Vec<u32>,
    pub cmdline: String,
    pub objects: api::Objects,
    pub user: api::user32::User,
    pub gdi: api::gdi32::Gdi,
    pub dd: crate::gfx::DirectDraw,
    pub d3d: crate::d3d::D3d,
    pub dinput: crate::dinput::DInput,
    pub ds: crate::sound::DirectSound,
    pub registry: BTreeMap<String, BTreeMap<String, (u32, Vec<u8>)>>,
    pub tls_used: Vec<bool>,
    pub stats: Stats,
    pub stopped: Option<String>,
    pub trace_api: HashSet<String>,
    /// debug ("watch:ADDR" in the trace list): (address, last value) checked at every API call
    pub watch: Option<(u32, u32)>,
    /// debug ("wrap:PATTERN"): logging thunks for guest DLL exports, thunk id -> (name, target)
    pub wraps: HashMap<u32, (String, u32)>,
    pub fatal_unimplemented: bool,
    pub exception_filter: u32,
    pub exit_code: Option<u32>,
    pub heaps_created: u32,
    pub named: HashMap<String, u32>,
    /// incremented whenever a waitable object may have become signalled
    /// (SetEvent, ReleaseMutex/Semaphore, thread exit, I/O completion)
    pub signal_gen: u64,
    pub string_cache: HashMap<String, u32>,
    pub env: api::env::Env,
    pub trace_files: bool,
    pub rand_state: u32,
    pub trace_ring: Vec<(u32, Vec<u32>)>,
    pub trace_blocks: bool,
    /// Generated code leaves functions by tail call (x86jit::Options::tail_calls);
    /// off on JavaScriptCore.
    pub tail_calls: bool,
    /// RAM the machine reports (GlobalMemoryStatus): games choose their art by it
    pub ram_mb: u32,
    /// functions whose callers read the flags they return (hand-written asm)
    pub flag_return: HashSet<u32>,
    /// one byte per guest page: 1 if a translation covers code on it
    pub code_pages: Vec<u8>,
    /// translated code ranges per function entry
    pub fn_ranges: FastMap<u32, Vec<(u32, u32)>>,
    misc_cursor: u32,
    /// bytes used in the native code page
    native_used: u32,
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub functions: u64,
    pub guest_insns: u64,
    pub wasm_bytes: u64,
    pub compile_ms: f64,
    pub api_calls: u64,
    pub api_counts: HashMap<String, u64>,
    /// with trace "codes": instruction forms of every compiled function
    pub codes: HashMap<String, u64>,
    /// tier 2 (LLVM): functions requested, installed, failed; compile time reported by the host
    pub tier2_requested: u64,
    pub tier2_installed: u64,
    /// of those, cached modules installed at first compile (no tier 1)
    pub tier2_eager: u64,
    pub tier2_failed: u64,
    pub tier2_ms: f64,
    /// tier-1 translations reused from the code cache (no lift, no emit)
    pub code_cache_hits: u64,
}

/// Small fixed allocations (PEB, process parameters, strings) live here.
pub const MISC_BASE: u32 = 0x0001_0000;
pub const MISC_END: u32 = 0x0010_0000;
/// One executable page for native x86 API stubs (see api::native_stub).
pub const NATIVE_BASE: u32 = MISC_END - 0x1000;
/// Hot counter slots (functions that can tier up). A function's slot follows
/// from its address, so its code does not depend on the compile order and can
/// be cached; functions sharing a slot only tier up a little earlier.
const TIER_SLOTS: usize = 1 << 16;

fn tier_slot(addr: u32) -> usize {
    (addr.wrapping_mul(0x9E37_79B1) >> 16) as usize & (TIER_SLOTS - 1)
}

/// A tier-1 translation in the code cache: the wasm module plus what the
/// runtime records about a translation, and the guest bytes it was made from
/// (ranges and their hash) to check it still applies.
struct CachedCode {
    code_hash: u64,
    deps: Vec<(u32, u32)>,
    ranges: Vec<(u32, u32)>,
    flag_return: Vec<u32>,
    guest_insns: u32,
    wasm: Vec<u8>,
}

impl CachedCode {
    const MAGIC: u32 = 0x3143_5843; // "CXC1"

    fn encode(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(self.wasm.len() + 64 + 8 * (self.deps.len() + self.ranges.len()));
        let u32s = |o: &mut Vec<u8>, v: u32| o.extend_from_slice(&v.to_le_bytes());
        u32s(&mut o, Self::MAGIC);
        o.extend_from_slice(&self.code_hash.to_le_bytes());
        u32s(&mut o, self.guest_insns);
        for list in [&self.deps, &self.ranges] {
            u32s(&mut o, list.len() as u32);
            for &(s, e) in list.iter() {
                u32s(&mut o, s);
                u32s(&mut o, e);
            }
        }
        u32s(&mut o, self.flag_return.len() as u32);
        for &t in &self.flag_return {
            u32s(&mut o, t);
        }
        u32s(&mut o, self.wasm.len() as u32);
        o.extend_from_slice(&self.wasm);
        o
    }

    fn decode(b: &[u8]) -> Option<CachedCode> {
        let mut at = 0usize;
        let mut u32 = || -> Option<u32> {
            let v = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?);
            at += 4;
            Some(v)
        };
        if u32()? != Self::MAGIC {
            return None;
        }
        let code_hash = u32()? as u64 | (u32()? as u64) << 32;
        let guest_insns = u32()?;
        let mut lists = [Vec::new(), Vec::new()];
        for list in &mut lists {
            let n = u32()? as usize;
            for _ in 0..n {
                list.push((u32()?, u32()?));
            }
        }
        let n = u32()? as usize;
        let flag_return = (0..n).map(|_| u32()).collect::<Option<Vec<_>>>()?;
        let n = u32()? as usize;
        let [deps, ranges] = lists;
        let wasm = b.get(at..at + n)?.to_vec();
        Some(CachedCode { code_hash, deps, ranges, flag_return, guest_insns, wasm })
    }
}

impl Emu {
    pub fn new(host: Box<dyn Host>, vfs: Vfs) -> Emu {
        // tier-2 data regions come from below the guest: JavaScriptCore reads a
        // data segment offset (__memory_base) as signed, so they must stay under 2 GiB
        TIER2_POOL.with(|p| {
            if p.get().0 == 0 {
                let pool: &'static mut [u8] = Box::leak(vec![0u8; TIER2_POOL_SIZE as usize + 16].into_boxed_slice());
                let base = (pool.as_ptr() as usize as u32).div_ceil(16) * 16;
                p.set((base, base + TIER2_POOL_SIZE));
            }
        });
        let g = Guest::allocate_largest();
        let mut vm = Vm { limit: g.size, ..Vm::default() };
        // the null page range (addr 0 in reserve() means "anywhere", so insert it directly)
        vm.regions.insert(0, (MISC_BASE, 0));
        vm.reserve(MISC_BASE, NATIVE_BASE - MISC_BASE, 4).unwrap();
        vm.reserve(NATIVE_BASE, MISC_END - NATIVE_BASE, 0x20).unwrap();
        vm.reserve(THUNK_BASE, THUNK_END - THUNK_BASE, 0x20).unwrap();
        let e = Emu {
            g,
            vm,
            heap: Heap::default(),
            host,
            vfs,
            code: FastMap::default(),
            // empty slots hold an address no code has (a zeroed slot would send a jump to 0 to table entry 0)
            lookup_cache: vec![u32::MAX; 2 * x86jit::wasm::LOOKUP_CACHE_ENTRIES as usize].into_boxed_slice(),
            tier_counters: vec![0u32; TIER_SLOTS].into_boxed_slice(),
            tier2_threshold: 0,
            tier2_eager: HashSet::new(),
            tier2_pending: HashMap::new(),
            tier2_done: HashSet::new(),
            thunks: Vec::new(),
            thunk_by_name: HashMap::new(),
            pending_thunks: Vec::new(),
            modules: Vec::new(),
            threads: BTreeMap::new(),
            cpu_to_tid: FastMap::default(),
            new_threads: Vec::new(),
            next_tid: 0x100,
            current: 0,
            peb: 0,
            image_base: 0,
            dll_init_pending: Vec::new(),
            cmdline: String::new(),
            objects: api::Objects::default(),
            user: api::user32::User::new(),
            gdi: Default::default(),
            dd: Default::default(),
            d3d: Default::default(),
            dinput: Default::default(),
            ds: Default::default(),
            registry: BTreeMap::new(),
            tls_used: vec![false; 64],
            stats: Stats::default(),
            stopped: None,
            trace_api: HashSet::new(),
            watch: None,
            wraps: HashMap::new(),
            fatal_unimplemented: true,
            exception_filter: 0,
            exit_code: None,
            heaps_created: 0,
            named: HashMap::new(),
            signal_gen: 0,
            string_cache: HashMap::new(),
            env: api::env::default_env(),
            trace_files: false,
            rand_state: 1,
            trace_ring: Vec::new(),
            trace_blocks: false,
            tail_calls: true,
            ram_mb: 1024,
            flag_return: HashSet::new(),
            code_pages: vec![0u8; (GUEST_SIZE / 0x1000) as usize],
            fn_ranges: FastMap::default(),
            misc_cursor: MISC_BASE,
            native_used: 0,
        };
        // int3 everywhere in the thunk area so stray execution is visible
        e.g.fill(THUNK_BASE, 0x10_0000, 0xCC);
        if e.g.size < GUEST_SIZE {
            e.log(&format!("guest memory: the browser granted {} MiB (of {} MiB)", e.g.size >> 20, GUEST_SIZE >> 20));
        }
        e
    }

    pub fn log(&self, msg: &str) {
        self.host.log(msg);
    }

    pub fn misc_alloc(&mut self, size: u32) -> u32 {
        let a = self.misc_cursor.div_ceil(16) * 16;
        self.misc_cursor = a + size;
        assert!(self.misc_cursor < NATIVE_BASE, "misc area exhausted");
        a
    }

    pub fn alloc(&mut self, size: u32) -> u32 {
        match self.heap.alloc(&self.g, &mut self.vm, size, true) {
            Some(a) => a,
            None => panic!("guest heap exhausted: {size} bytes wanted, {} MiB in use, {} MiB reserved", self.heap.bytes_in_use >> 20, self.vm.reserved_bytes() >> 20),
        }
    }

    pub fn alloc_cstr(&mut self, s: &str) -> u32 {
        let a = self.alloc(s.len() as u32 + 1);
        self.g.put_cstr(a, s, s.len() as u32 + 1);
        a
    }

    // -- thunks ---------------------------------------------------------------
    pub fn thunk_addr(id: u32) -> u32 {
        THUNK_BASE + 0x100 + id * 8
    }

    /// Address of the thunk for dll!name (created on first use).
    pub fn thunk_for(&mut self, dll: &str, name: &str) -> u32 {
        let dllu = api::normalise_dll(dll);
        // data imports: point at real variables
        if dllu == "MSVCRT.DLL" && name == "_adjust_fdiv" {
            if let Some(&p) = self.string_cache.get("_adjust_fdiv") {
                return p;
            }
            let p = self.alloc(4);
            self.string_cache.insert("_adjust_fdiv".into(), p);
            return p;
        }
        if dllu == "MSVCRT.DLL" && name == "_iob" {
            return api::stdio::iob(self);
        }
        let name = match (dllu.as_str(), name) {
            ("OLEAUT32.DLL", "#2") => "SysAllocString",
            ("OLEAUT32.DLL", "#4") => "SysAllocStringLen",
            ("OLEAUT32.DLL", "#6") => "SysFreeString",
            ("OLEAUT32.DLL", "#7") => "SysStringLen",
            ("OLEAUT32.DLL", "#8") => "VariantInit",
            ("OLEAUT32.DLL", "#9") => "VariantClear",
            // DSOUND.DLL exports by ordinal
            ("DSOUND.DLL", "#1") => "DirectSoundCreate",
            ("DSOUND.DLL", "#2") => "DirectSoundEnumerateA",
            ("DSOUND.DLL", "#6") => "DirectSoundCaptureEnumerateA",
            ("DSOUND.DLL", "#11") => "DirectSoundCreate8",
            _ => name,
        };
        let key = (dllu, name.to_string());
        if let Some(&id) = self.thunk_by_name.get(&key) {
            return Self::thunk_addr(id);
        }
        // trivial, very hot APIs run as x86 code that the recompiler inlines
        if let Some(code) = api::native_stub(&key.0, name) {
            let tag = format!("native:{}!{}", key.0, name);
            return self.native_code(&tag, code);
        }
        // hot APIs whose common case is guest code, with the host for the rest
        // (a traced API keeps the host path so every call is logged)
        if let Some(gen) = crate::native::fast_path(&key.0, name).filter(|_| !self.trace_api.contains(name)) {
            let tag = format!("native:{}!{}", key.0, name);
            if let Some(&p) = self.string_cache.get(&tag) {
                return p;
            }
            let slow = self.host_thunk(&key.0, name);
            let at = self.native_cursor();
            let code = gen(at, slow);
            return self.native_code(&tag, &code);
        }
        // library routines that call back into guest code run as guest code too
        if let Some(gen) = crate::native::routine(&key.0, name) {
            let tag = format!("native:{}!{}", key.0, name);
            if let Some(&p) = self.string_cache.get(&tag) {
                return p;
            }
            let at = self.native_cursor();
            let code = gen(at);
            return self.native_code(&tag, &code);
        }
        let def = api::lookup_api(&key.0, name);
        let id = self.thunks.len() as u32;
        self.thunks.push(Thunk { dll: key.0.clone(), name: name.to_string(), def, calls: 0 });
        self.thunk_by_name.insert(key, id);
        self.pending_thunks.push(id);
        Self::thunk_addr(id)
    }

    /// A thunk for a runtime-provided function (COM methods, callbacks).
    /// Debug: a thunk that logs a call to the stdcall guest function "target"
    /// (nargs arguments) and its result, then returns that result.
    pub fn wrap_export(&mut self, name: &str, target: u32, nargs: u32) -> u32 {
        let def = api::ApiDef { nargs, conv: api::Conv::Stdcall, func: api::ApiFn::Async(|_| api::boxed(async { api::Ret::V(0) })) };
        let id = self.thunks.len() as u32;
        self.thunks.push(Thunk { dll: "EMUWRAP".into(), name: name.to_string(), def: Some(def), calls: 0 });
        self.pending_thunks.push(id);
        self.wraps.insert(id, (name.to_string(), target));
        Self::thunk_addr(id)
    }

    /// Address where the next native code piece will be placed.
    fn native_cursor(&self) -> u32 {
        NATIVE_BASE + self.native_used
    }

    /// Place a piece of x86 code in the executable native page, once per
    /// tag (16-byte aligned); returns its address.
    pub fn native_code(&mut self, tag: &str, code: &[u8]) -> u32 {
        let tag = if tag.starts_with("native:") { tag.to_string() } else { format!("native:{tag}") };
        if let Some(&p) = self.string_cache.get(&tag) {
            return p;
        }
        let p = NATIVE_BASE + self.native_used;
        assert!(p + code.len() as u32 <= MISC_END, "native code page exhausted");
        self.native_used = (self.native_used + code.len() as u32).div_ceil(16) * 16;
        self.g.write(p, code);
        self.string_cache.insert(tag, p);
        p
    }

    /// The host implementation of an API that imports resolve to a native fast
    /// path (native::fast_path): the path jumps here for the uncommon case.
    fn host_thunk(&mut self, dll: &str, name: &str) -> u32 {
        let key = (dll.to_string(), format!("{name}@host"));
        if let Some(&id) = self.thunk_by_name.get(&key) {
            return Self::thunk_addr(id);
        }
        let def = api::lookup_api(dll, name);
        let id = self.thunks.len() as u32;
        self.thunks.push(Thunk { dll: dll.to_string(), name: name.to_string(), def, calls: 0 });
        self.thunk_by_name.insert(key, id);
        self.pending_thunks.push(id);
        Self::thunk_addr(id)
    }

    /// A thunk for a runtime-provided function (COM methods, callbacks).
    pub fn thunk_custom(&mut self, dll: &str, name: &str, def: ApiDef) -> u32 {
        let key = (dll.to_string(), name.to_string());
        if let Some(&id) = self.thunk_by_name.get(&key) {
            return Self::thunk_addr(id);
        }
        let id = self.thunks.len() as u32;
        self.thunks.push(Thunk { dll: dll.into(), name: name.into(), def: Some(def), calls: 0 });
        self.thunk_by_name.insert(key, id);
        self.pending_thunks.push(id);
        Self::thunk_addr(id)
    }

    pub fn thunk_id(addr: u32) -> Option<u32> {
        (addr >= THUNK_BASE + 0x100 && addr < THUNK_BASE + 0x100 + 8 * 0x10000 && addr % 8 == 0)
            .then(|| (addr - THUNK_BASE - 0x100) / 8)
    }

    fn install_pending_thunks(&mut self) -> Result<(), String> {
        if self.pending_thunks.is_empty() {
            return Ok(());
        }
        let ids = std::mem::take(&mut self.pending_thunks);
        let wasm = x86jit::wasm::emit_thunk_module(&ids);
        let idx = self.host.install_thunks(&wasm, &ids)?;
        for (id, ix) in ids.iter().zip(idx) {
            self.code.insert(Self::thunk_addr(*id), ix);
        }
        Ok(())
    }

    // -- code -----------------------------------------------------------------
    /// Table index of the compiled function for "addr", compiling it on a miss.
    pub fn lookup(&mut self, addr: u32) -> u32 {
        let i = self.lookup_slow(addr);
        if self.code.get(&addr) == Some(&i) {
            let s = 2 * x86jit::wasm::lookup_cache_slot(addr) as usize;
            self.lookup_cache[s] = addr;
            self.lookup_cache[s + 1] = i;
        }
        i
    }

    /// Drop every cached lookup (after translations were removed).
    fn clear_lookup_cache(&mut self) {
        self.lookup_cache.fill(u32::MAX);
    }

    fn lookup_slow(&mut self, addr: u32) -> u32 {
        if let Some(&i) = self.code.get(&addr) {
            return i;
        }
        if Self::thunk_id(addr).is_some() {
            if let Err(e) = self.install_pending_thunks() {
                self.stop(format!("installing thunks: {e}"));
            }
            if let Some(&i) = self.code.get(&addr) {
                return i;
            }
        }
        match self.compile(addr) {
            Ok(i) => i,
            Err(e) => {
                // where it came from: the return addresses on the stack
                let bt = self.threads.get(&self.current).map(|t| (t.u32(x86jit::abi::reg_offset(5)), t.u32(x86jit::abi::reg_offset(4))));
                let bt = bt.map(|(ebp, esp)| crate::api::backtrace(self, ebp, esp)).unwrap_or_default();
                let bt: Vec<String> = bt.iter().map(|a| format!("{a:x}")).collect();
                self.stop(format!("cannot compile code at {addr:#010x}: {e} (bt {})", bt.join(" ")));
                // "dumpimage": the DLLs as they are now (packed ones unpacked)
                self.string_cache.remove("dumped");
                crate::api::kernel32::dump_dll_images(self);
                self.stop_function()
            }
        }
    }

    fn stop_function(&mut self) -> u32 {
        // a tiny function returning PROCESS_EXIT
        if let Some(&i) = self.code.get(&abi::PROCESS_EXIT) {
            return i;
        }
        let i = self.compile_stub(abi::PROCESS_EXIT).expect("stub");
        self.code.insert(abi::PROCESS_EXIT, i);
        i
    }

    fn compile_stub(&mut self, ret: u32) -> Result<u32, String> {
        // mov eax, ret ; ret -- expressed as a function returning a constant
        struct Ret1(u32);
        impl x86jit::CodeSource for Ret1 {
            fn read(&self, addr: u32, buf: &mut [u8]) -> usize {
                // push imm32 ; ret  => returns imm32
                let code = [0x68, self.0 as u8, (self.0 >> 8) as u8, (self.0 >> 16) as u8, (self.0 >> 24) as u8, 0xC3];
                let off = (addr - 0x1000) as usize;
                if off >= code.len() {
                    return 0;
                }
                let n = buf.len().min(code.len() - off);
                buf[..n].copy_from_slice(&code[off..off + n]);
                n
            }
            fn is_code(&self, addr: u32) -> bool {
                (0x1000..0x1006).contains(&addr)
            }
        }
        let opts = x86jit::Options { guest_base: 0, tail_calls: self.tail_calls, ..Default::default() };
        let (wasm, _) = x86jit::compile_wasm(&Ret1(ret), 0x1000, &opts)?;
        self.host.install_function(&wasm)
    }

    fn compile(&mut self, addr: u32) -> Result<u32, String> {
        let t0 = self.host.now_ms();
        let mut opts = x86jit::Options {
            guest_base: self.g.host_offset(),
            max_blocks: 6000,
            trace_blocks: self.trace_blocks,
            flag_return: self.flag_return.contains(&addr),
            smc_bitmap: self.writable_code(addr).then(|| self.code_pages.as_ptr() as usize as u32),
            lookup_cache: Some(self.lookup_cache.as_ptr() as usize as u32),
            no_opt: self.no_opt_for(addr),
            tier_counter: None,
            inline: !self.trace_api.contains("noinline"),
            tail_calls: self.tail_calls,
        };
        // hot counter for tiering up (not for self-modifying code or traced runs)
        if self.tier2_threshold > 0 && opts.smc_bitmap.is_none() && !opts.trace_blocks && !self.tier2_done.contains(&addr) {
            let slot = tier_slot(addr);
            self.tier_counters[slot] = self.tier2_threshold;
            opts.tier_counter = Some(&self.tier_counters[slot] as *const u32 as usize as u32);
        }
        // a function that ran in tier 2 in earlier sessions starts there when
        // its module is cached (no tier-1 compile; long first calls run optimized)
        if self.tier2_threshold > 0 && opts.smc_bitmap.is_none() && !opts.trace_blocks && self.tier2_eager.contains(&addr) {
            if self.install_cached_tier2(addr) {
                self.stats.compile_ms += self.host.now_ms() - t0;
                return Ok(self.code[&addr]);
            }
        }
        // the code cache: the same function, compile options and recompiler
        // build, made from the same guest bytes, in an earlier session
        let cache_key = (!opts.trace_blocks).then(|| {
            let fp = x86jit::hash_bytes(x86jit::hash_bytes(x86jit::HASH_SEED, x86jit::SOURCE_HASH.as_bytes()), format!("{opts:?}").as_bytes());
            format!("{addr:08x}-{fp:016x}")
        });
        if let Some(key) = &cache_key {
            if let Some(c) = self.host.code_cache_get(key).as_deref().and_then(CachedCode::decode) {
                if c.code_hash == self.hash_guest_ranges(&c.deps) {
                    // a damaged entry (say, a cache written to a full disk) is compiled again
                    if let Ok(idx) = self.host.install_function(&c.wasm) {
                        self.code.insert(addr, idx);
                        self.stats.wasm_bytes += c.wasm.len() as u64;
                        self.stats.code_cache_hits += 1;
                        self.note_ranges(addr, c.ranges, &c.flag_return, c.guest_insns);
                        if self.tier2_threshold > 0 && opts.smc_bitmap.is_none() && self.tier2_eager.contains(&addr) {
                            self.request_tier2(addr);
                        }
                        self.stats.compile_ms += self.host.now_ms() - t0;
                        return Ok(idx);
                    }
                }
            }
        }
        let guest = GuestCode { emu: self };
        let src = x86jit::RecordingSource::new(&guest);
        let (wasm, f) = x86jit::compile_wasm(&src, addr, &opts)?;
        let deps = src.ranges();
        if self.trace_api.contains("codes") {
            for c in x86jit::instruction_forms(&GuestCode { emu: self }, addr, 6000) {
                *self.stats.codes.entry(c).or_default() += 1;
            }
        }
        let idx = self.host.install_function(&wasm)?;
        self.code.insert(addr, idx);
        self.stats.wasm_bytes += wasm.len() as u64;
        if let Some(key) = &cache_key {
            let c = CachedCode {
                code_hash: self.hash_guest_ranges(&deps),
                deps,
                ranges: Self::translation_ranges(&f),
                flag_return: x86jit::opt::flag_return_targets(&f).into_iter().collect(),
                guest_insns: f.guest_insns() as u32,
                wasm,
            };
            self.host.code_cache_put(key, &c.encode());
        }
        self.note_translation(addr, &f);
        if self.tier2_threshold > 0 && opts.smc_bitmap.is_none() && self.tier2_eager.contains(&addr) {
            self.request_tier2(addr);
        }
        self.stats.compile_ms += self.host.now_ms() - t0;
        Ok(idx)
    }

    /// Code pages, ranges and flag-return bookkeeping of a new translation.
    fn note_translation(&mut self, addr: u32, f: &x86jit::Function) {
        let flag_return: Vec<u32> = x86jit::opt::flag_return_targets(f).into_iter().collect();
        self.note_ranges(addr, Self::translation_ranges(f), &flag_return, f.guest_insns() as u32);
    }

    /// Guest code a translation stands for (its own blocks and inlined callees).
    fn translation_ranges(f: &x86jit::Function) -> Vec<(u32, u32)> {
        f
            .blocks
            .values()
            .filter(|b| b.addr < x86jit::inline::INLINE_BASE)
            .map(|b| (b.addr, b.end))
            .chain(f.inlined_ranges.iter().copied())
            .collect()
    }

    /// Hash of the guest bytes in these ranges (code cache validation).
    fn hash_guest_ranges(&self, ranges: &[(u32, u32)]) -> u64 {
        let src = GuestCode { emu: self };
        let mut h = x86jit::HASH_SEED;
        let mut buf = [0u8; 256];
        for &(s, e) in ranges {
            h = x86jit::hash_bytes(h, &s.to_le_bytes());
            let mut a = s;
            while a < e {
                let n = ((e - a) as usize).min(buf.len());
                let got = x86jit::CodeSource::read(&src, a, &mut buf[..n]);
                h = x86jit::hash_bytes(h, &buf[..got]);
                if got < n {
                    break;
                }
                a += n as u32;
            }
        }
        h
    }

    fn note_ranges(&mut self, addr: u32, ranges: Vec<(u32, u32)>, flag_return: &[u32], guest_insns: u32) {
        for &(s, e) in &ranges {
            for p in (s >> 12)..=((e.max(s + 1) - 1) >> 12) {
                if let Some(x) = self.code_pages.get_mut(p as usize) {
                    *x = 1;
                }
            }
        }
        self.fn_ranges.insert(addr, ranges);
        for &t in flag_return {
            if self.flag_return.insert(t) {
                // already translated without storing flags at "ret": translate again
                if self.code.remove(&t).is_some() {
                    self.clear_lookup_cache();
                    self.log(&format!("{t:#x} returns flags to its callers: recompiling"));
                }
            }
        }
        self.stats.functions += 1;
        self.stats.guest_insns += guest_insns as u64;
    }

    /// Translation options for a tier-2 compile of "addr".
    fn tier2_options(&self, addr: u32) -> x86jit::Options {
        x86jit::Options {
            guest_base: self.g.host_offset(),
            max_blocks: 6000,
            trace_blocks: false,
            flag_return: self.flag_return.contains(&addr),
            smc_bitmap: None,
            lookup_cache: Some(self.lookup_cache.as_ptr() as usize as u32),
            no_opt: self.no_opt_for(addr),
            tier_counter: None,
            inline: !self.trace_api.contains("noinline"),
            tail_calls: self.tail_calls,
        }
    }

    /// The LLVM module of "addr", its cache key, the translated function and
    /// the guest bytes it was made from (see RecordingSource).
    fn tier2_ir(&self, addr: u32) -> Option<(String, String, x86jit::Function, Vec<(u32, u32)>)> {
        let opts = self.tier2_options(addr);
        let guest = GuestCode { emu: self };
        let src = x86jit::RecordingSource::new(&guest);
        let f = x86jit::translate(&src, addr, &opts).ok()?;
        let name = format!("x86_{addr:08x}");
        let ll = x86jit::llvm::emit_module(&[(name.as_str(), &f)], &opts);
        Some((x86jit::llvm::module_key(&ll, self.tail_calls), ll, f, src.ranges()))
    }

    /// A private linear-memory region for a tier-2 module's data and stack.
    fn tier2_region() -> (u32, u32) {
        let size = x86jit::llvm::MODULE_REGION;
        let pooled = TIER2_POOL.with(|p| {
            let (next, end) = p.get();
            (next != 0 && next + size <= end).then(|| {
                p.set((next + size, end));
                next
            })
        });
        if let Some(base) = pooled {
            return (base, base + size);
        }
        let region: &'static mut [u8] = Box::leak(vec![0u8; x86jit::llvm::MODULE_REGION as usize + 16].into_boxed_slice());
        let base = (region.as_ptr() as usize as u32).div_ceil(16) * 16;
        (base, base + x86jit::llvm::MODULE_REGION)
    }

    fn tier2_fits(wasm: &[u8]) -> bool {
        matches!(x86jit::llvm::module_layout(wasm), Some((n, false)) if n + x86jit::llvm::MODULE_STACK + 64 <= x86jit::llvm::MODULE_REGION)
    }

    /// Install the cached tier-2 module of "addr" into a new table slot.
    /// Its module key comes from the code cache when the guest bytes it was
    /// made from are unchanged (no translation at all), else from translating.
    fn install_cached_tier2(&mut self, addr: u32) -> bool {
        let fp = x86jit::hash_bytes(x86jit::hash_bytes(x86jit::HASH_SEED, x86jit::SOURCE_HASH.as_bytes()), format!("{:?}", self.tier2_options(addr)).as_bytes());
        let rec_key = format!("t2-{addr:08x}-{fp:016x}");
        let rec = self.host.code_cache_get(&rec_key).as_deref().and_then(CachedCode::decode).filter(|c| c.code_hash == self.hash_guest_ranges(&c.deps));
        let (key, rec, fresh) = match rec {
            Some(c) => (String::from_utf8_lossy(&c.wasm).into_owned(), c, false),
            None => {
                let (key, _, f, deps) = match self.tier2_ir(addr) {
                    Some(t) => t,
                    None => return false,
                };
                let c = CachedCode {
                    code_hash: self.hash_guest_ranges(&deps),
                    deps,
                    ranges: Self::translation_ranges(&f),
                    flag_return: x86jit::opt::flag_return_targets(&f).into_iter().collect(),
                    guest_insns: f.guest_insns() as u32,
                    wasm: key.clone().into_bytes(),
                };
                (key, c, true)
            }
        };
        let Some(wasm) = self.host.tier2_lookup(&key) else { return false };
        if !Self::tier2_fits(&wasm) {
            return false;
        }
        let (base, top) = Self::tier2_region();
        match self.host.install_tier2_function(&wasm, base, top) {
            Ok(idx) => {
                self.stats.tier2_installed += 1;
                self.stats.tier2_eager += 1;
                if fresh {
                    self.host.code_cache_put(&rec_key, &rec.encode());
                } else {
                    self.stats.code_cache_hits += 1;
                }
                self.code.insert(addr, idx);
                self.tier2_done.insert(addr);
                self.note_ranges(addr, rec.ranges, &rec.flag_return, rec.guest_insns);
                true
            }
            Err(e) => {
                self.log(&format!("tier 2: cached module of {addr:#x} not installed: {e}"));
                false
            }
        }
    }

    /// A hot counter reached zero in the function at "addr": request its tier-2
    /// compile and re-arm the counter (another function may share the slot).
    pub fn tier_up(&mut self, addr: u32) {
        self.tier_counters[tier_slot(addr)] = self.tier2_threshold.max(1);
        self.request_tier2(addr);
    }

    /// Tier 2: a hot function asks to be recompiled through LLVM.  The IR is
    /// produced here (same translation options as tier 1) and handed to the
    /// embedding, which compiles it in the background.
    pub fn request_tier2(&mut self, addr: u32) {
        let Some(&idx) = self.code.get(&addr) else { return };
        if self.tier2_pending.contains_key(&addr) || self.tier2_done.contains(&addr) {
            return;
        }
        // debug: "t2skip:ADDR" keeps a function in tier 1
        if self.trace_api.contains(&format!("t2skip:{addr:x}")) {
            self.tier2_done.insert(addr);
            return;
        }
        let Some((key, ll, _, _)) = self.tier2_ir(addr) else { return };
        if self.host.tier2_compile(addr, idx, &key, &ll) {
            self.tier2_pending.insert(addr, idx);
            self.stats.tier2_requested += 1;
        } else {
            self.tier2_done.insert(addr);
        }
    }

    /// A tier-2 compile finished (wasm = None: it failed).  The new code
    /// replaces the tier-1 function in its table slot, so every caller and
    /// cached lookup picks it up; stale results (the function was dropped or
    /// recompiled meanwhile) are ignored.
    pub fn install_tier2(&mut self, addr: u32, wasm: Option<&[u8]>, ms: f64) {
        let Some(idx) = self.tier2_pending.remove(&addr) else { return };
        self.tier2_done.insert(addr);
        self.stats.tier2_ms += ms;
        let Some(wasm) = wasm else {
            self.stats.tier2_failed += 1;
            return;
        };
        if self.code.get(&addr) != Some(&idx) {
            return;
        }
        // data + stack must fit the region reserved for the module
        if !Self::tier2_fits(wasm) {
            self.stats.tier2_failed += 1;
            self.log(&format!("tier 2: {addr:#x} rejected (data segments, element section: {:?})", x86jit::llvm::module_layout(wasm)));
            return;
        }
        // the module's own data + shadow stack live in a private region
        let (base, top) = Self::tier2_region();
        match self.host.replace_function(wasm, idx, base, top) {
            Ok(()) => {
                self.stats.tier2_installed += 1;
                if self.trace_api.contains("tier2") {
                    self.log(&format!("tier 2: installed {addr:#x} ({} bytes)", wasm.len()));
                }
            }
            Err(e) => {
                self.stats.tier2_failed += 1;
                self.log(&format!("tier 2 install of {addr:#x} failed: {e}"));
            }
        }
    }

    /// Debug switch: trace "noopt" disables the IR optimizer everywhere,
    /// "noopt:LO-HI" (hex) for functions in [LO, HI).
    fn no_opt_for(&self, addr: u32) -> bool {
        self.trace_api.iter().any(|t| {
            if t == "noopt" {
                return true;
            }
            let Some(r) = t.strip_prefix("noopt:") else { return false };
            let Some((lo, hi)) = r.split_once('-') else { return false };
            match (u32::from_str_radix(lo, 16), u32::from_str_radix(hi, 16)) {
                (Ok(lo), Ok(hi)) => addr >= lo && addr < hi,
                _ => false,
            }
        })
    }

    pub fn is_executable(&self, addr: u32) -> bool {
        // Windows XP applications run without DEP: any readable committed
        // memory executes (ATL builds window procedure thunks on the heap).
        // Such code is compiled with self-modifying-code checks.
        self.modules.iter().any(|m| addr >= m.base && addr < m.base + m.size && m.is_code(addr))
            || self.vm.region_of(addr).is_some_and(|(_, _, p)| p & 0xFE != 0)
    }

    /// Code in writable memory (packer stubs, RWX sections, VirtualAlloc'd code)
    /// is compiled with self-modifying-code checks.
    pub fn writable_code(&self, addr: u32) -> bool {
        for m in &self.modules {
            if !m.emulated && addr >= m.base && addr < m.base + m.size {
                let rva = addr - m.base;
                return m.sections.iter().any(|s| rva >= s.va && rva < s.va + s.size.max(1) && s.flags & 0x8000_0000 != 0);
            }
        }
        true
    }

    /// A store hit a page with translated code: drop translations overlapping
    /// [start, end).  Returns whether anything was dropped.
    pub fn smc_write(&mut self, start: u32, end: u32) -> bool {
        let (lo, hi) = (start.min(end), start.max(end).max(start.min(end) + 1));
        if !(lo >> 12..=(hi - 1) >> 12).any(|p| self.code_pages.get(p as usize).copied() == Some(1)) {
            return false;
        }
        let hit: Vec<u32> = self
            .fn_ranges
            .iter()
            .filter(|(_, rs)| rs.iter().any(|&(s, e)| s < hi && lo < e))
            .map(|(&a, _)| a)
            .collect();
        for a in &hit {
            self.fn_ranges.remove(a);
            self.code.remove(a);
        }
        if !hit.is_empty() {
            self.clear_lookup_cache();
        }
        // recompute the touched pages
        for p in lo >> 12..=(hi - 1) >> 12 {
            let (ps, pe) = (p << 12, (p << 12) + 0x1000);
            let still = self.fn_ranges.values().any(|rs| rs.iter().any(|&(s, e)| s < pe && ps < e));
            if let Some(x) = self.code_pages.get_mut(p as usize) {
                *x = still as u8;
            }
        }
        !hit.is_empty()
    }

    /// Record a fatal condition; every thread stops at its next host call.
    pub fn stop(&mut self, why: String) {
        if self.stopped.is_none() {
            self.host.log(&format!("STOP: {why}"));
            self.stopped = Some(why);
        }
    }

    pub fn thread(&mut self) -> &mut Thread {
        let t = self.current;
        self.threads.get_mut(&t).expect("current thread")
    }

    pub fn cpu_reg(&self, cpu: u32, r: u8) -> u32 {
        unsafe { *((cpu + abi::reg_offset(r)) as usize as *const u32) }
    }
    pub fn set_cpu_reg(&self, cpu: u32, r: u8, v: u32) {
        unsafe { *((cpu + abi::reg_offset(r)) as usize as *mut u32) = v }
    }
}

/// Lets x86jit read guest code.
struct GuestCode<'a> {
    emu: &'a Emu,
}

impl x86jit::CodeSource for GuestCode<'_> {
    fn read(&self, addr: u32, buf: &mut [u8]) -> usize {
        let size = self.emu.g.size;
        if (THUNK_BASE..THUNK_END).contains(&addr) || addr as u64 + 1 > size as u64 {
            return 0;
        }
        let end = if addr < THUNK_BASE { THUNK_BASE } else { size };
        let n = buf.len().min((end - addr) as usize);
        self.emu.g.read(addr, &mut buf[..n]);
        n
    }
    fn is_code(&self, addr: u32) -> bool {
        !(THUNK_BASE..THUNK_END).contains(&addr) && addr < self.emu.g.size && self.emu.is_executable(addr)
    }
    fn region(&self, addr: u32) -> u32 {
        for m in &self.emu.modules {
            if addr >= m.base && addr < m.base + m.size {
                for s in &m.sections {
                    if addr - m.base >= s.va && addr - m.base < s.va + s.size.max(1) {
                        return m.base + s.va;
                    }
                }
                return m.base;
            }
        }
        self.emu.vm.region_of(addr).map_or(0, |r| r.0)
    }
}

impl Emu {
    /// Forget translations of code in [start, end) (the code was rewritten).
    pub fn invalidate_code(&mut self, start: u32, end: u32) {
        let before = self.code.len();
        self.code.retain(|&a, _| !(a >= start && a < end) || Self::thunk_id(a).is_some());
        let n = before - self.code.len();
        if n > 0 {
            self.clear_lookup_cache();
        }
        if n > 0 {
            self.log(&format!("invalidated {n} translations in {start:#x}..{end:#x}"));
        }
    }
}

pub use api::Objects;

/// Entry points called by generated code (via the embedding).
pub fn rt_lookup(addr: u32) -> u32 {
    with(|e| e.lookup(addr))
}

pub fn rt_host(cpu: u32, id: u32) -> u32 {
    api::dispatch(cpu, id)
}

pub fn rt_helper(cpu: u32, id: i32, a: u32, b: u32) -> u32 {
    api::helper::helper(cpu, id, a, b)
}

pub fn unused(_: ApiFn, _: Ret) {}
