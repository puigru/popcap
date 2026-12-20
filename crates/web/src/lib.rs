//! wasm-bindgen embedding of the emulator for browsers and Node.
//!
//! Threads: every guest thread runs "dispatcher.run(cpu, eip)" through
//! WebAssembly.promising, so it has its own suspendable stack (JSPI).  When an
//! API blocks, generated code calls the imported "wait" (a WebAssembly.Suspending
//! wrapper around rt_wait) which returns a promise; the scheduler below resolves
//! it when the thread may continue.

use std::cell::RefCell;
use std::collections::HashMap;

use emu::host::Host;
use emu::thread::Wait;
use emu::{with, Emu};
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array, WebAssembly};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console)]
    fn log(s: &str);
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn perf_now() -> f64;
    #[wasm_bindgen(js_namespace = Date, js_name = now)]
    fn date_now() -> f64;
    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(f: &Function, ms: f64) -> JsValue;
    #[wasm_bindgen(js_name = clearTimeout)]
    fn clear_timeout(id: &JsValue);
}

struct Glue {
    imports: Object,
    table: WebAssembly::Table,
    run: Function,
    promising: Function,
    resolvers: HashMap<u32, Function>,
    running: Option<u32>,
    tick_pending: bool,
    /// the pending tick is a timer (id, due time): a sooner wake-up replaces it
    pending_timer: Option<(JsValue, f64)>,
    /// the timer callback (one closure for every setTimeout: cancelled timers leak nothing)
    timer_tick: JsValue,
    /// how ticks ended: resumed a thread, picked one without a resolver, armed a timer, idle
    tick_stats: [u64; 4],
    /// slice length (ms) while other threads are ready to run
    shared_quantum: f64,
    slice_start: f64,
    callbacks: Object,
    finished: bool,
    /// WebAssembly.promising(dispatcher.call): bounded-stack mode's hop to a fresh stack
    hop_call: Function,
    /// MessageChannel port: posting to it runs tick() as an unclamped macrotask
    wake_port: JsValue,
    /// when the scheduler last went through setTimeout (let timers, input,
    /// rendering and audio run)
    last_macrotask: f64,
}

thread_local! {
    static GLUE: RefCell<Option<Glue>> = const { RefCell::new(None) };
    /// x86jit::Options::tail_calls for the next process (rt_set_tail_calls)
    static TAIL_CALLS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// RAM the next process reports to the game (rt_set_ram_mb)
    static RAM_MB: std::cell::Cell<u32> = const { std::cell::Cell::new(1024) };
    /// Deterministic capture (rt_virtual_clock): the guest's clock, released one
    /// display frame at a time by the embedding (rt_vframe)
    static VIRTUAL: std::cell::Cell<Option<Virtual>> = const { std::cell::Cell::new(None) };
}

/// A virtual clock.  Guest code runs in no time except for a fixed cost per
/// instruction budget (and a microsecond per clock read, see Host::poll_ms);
/// when every thread waits, the clock jumps to the earliest deadline.  Time
/// never passes "target", the end of the display frame the embedding released:
/// there the scheduler stops and calls the "vframe" callback.  Runs are then
/// independent of the machine's speed and reproduce exactly (with tier 2 off:
/// its modules arrive asynchronously).
#[derive(Clone, Copy)]
struct Virtual {
    now: f64,
    target: f64,
    /// the embedding waits for this frame's "vframe" callback
    waiting: bool,
}

/// virtual CPU speed: instruction-budget units per millisecond
const VIRTUAL_UNITS_PER_MS: f64 = 2_000_000.0;
/// what one read of the clock costs (busy-wait loops move time forward)
const VIRTUAL_POLL_MS: f64 = 0.001;
/// what resuming a thread costs: a thread that waits with Sleep(0) or a zero
/// timeout for another one that sleeps must see time pass, as on a real machine
const VIRTUAL_SWITCH_MS: f64 = 0.005;
/// the virtual clock's calendar: 2010-01-01 12:00 UTC at clock 0
const VIRTUAL_EPOCH_MS: f64 = 1_262_347_200_000.0;

fn virtual_clock() -> Option<Virtual> {
    VIRTUAL.with(|v| v.get())
}

fn update_virtual(f: impl FnOnce(&mut Virtual)) {
    VIRTUAL.with(|v| {
        if let Some(mut x) = v.get() {
            f(&mut x);
            v.set(Some(x));
        }
    })
}

/// The guest's clock: the virtual clock when capturing, else performance.now().
fn clock_now() -> f64 {
    virtual_clock().map_or_else(perf_now, |v| v.now)
}

/// The released frame is over: hand control back to the embedding.
fn virtual_frame_end() {
    let waiting = virtual_clock().is_some_and(|v| v.waiting);
    if !waiting {
        return;
    }
    update_virtual(|v| {
        v.now = v.now.max(v.target);
        v.waiting = false;
    });
    let cb = glue(|g| get(&g.callbacks, "vframe"));
    if let Some(f) = cb.dyn_ref::<Function>() {
        let _ = f.call0(&JsValue::NULL);
    }
}

fn glue<R>(f: impl FnOnce(&mut Glue) -> R) -> R {
    GLUE.with(|g| f(g.borrow_mut().as_mut().expect("glue not initialised")))
}

fn get(o: &JsValue, k: &str) -> JsValue {
    Reflect::get(o, &JsValue::from_str(k)).unwrap_or(JsValue::UNDEFINED)
}

struct WebHost;

impl WebHost {
    fn instantiate(&self, wasm: &[u8]) -> Result<JsValue, String> {
        let bytes = Uint8Array::from(wasm);
        let module = WebAssembly::Module::new(&bytes).map_err(|e| format!("{e:?}"))?;
        let imports = glue(|g| g.imports.clone());
        let inst = WebAssembly::Instance::new(&module, &imports).map_err(|e| format!("{e:?}"))?;
        Ok(inst.exports().into())
    }
    fn add_to_table(&self, f: &JsValue) -> Result<u32, String> {
        glue(|g| {
            let idx = g.table.grow(1).map_err(|e| format!("table.grow: {e:?}"))?;
            g.table.set(idx, f.unchecked_ref()).map_err(|e| format!("table.set: {e:?}"))?;
            Ok(idx)
        })
    }
}

/// Instantiate a tier-2 module (wasm-ld PIE: see x86jit::llvm::wasm_ld_args)
/// with its data at "memory_base" and its stack below "stack_top"; returns
/// its exported function.
fn instantiate_tier2(wasm: &[u8], memory_base: u32, stack_top: u32) -> Result<JsValue, String> {
    let base_imports = glue(|g| g.imports.clone());
    let imports = Object::new();
    for k in Object::keys(&base_imports).iter() {
        let _ = Reflect::set(&imports, &k, &Reflect::get(&base_imports, &k).unwrap_or(JsValue::UNDEFINED));
    }
    let env = Object::assign(&Object::new(), &get(&base_imports, "env").unchecked_into());
    let global = |v: u32, mutable: bool| -> Result<JsValue, String> {
        let desc = Object::new();
        let _ = Reflect::set(&desc, &"value".into(), &"i32".into());
        let _ = Reflect::set(&desc, &"mutable".into(), &mutable.into());
        WebAssembly::Global::new(&desc, &JsValue::from(v as i32)).map(Into::into).map_err(|e| format!("{e:?}"))
    };
    let _ = Reflect::set(&env, &"__memory_base".into(), &global(memory_base, false)?);
    let _ = Reflect::set(&env, &"__table_base".into(), &global(0, false)?);
    let _ = Reflect::set(&env, &"__stack_pointer".into(), &global(stack_top, true)?);
    let _ = Reflect::set(&imports, &"env".into(), &env);
    let module = WebAssembly::Module::new(&Uint8Array::from(wasm)).map_err(|e| format!("{e:?}"))?;
    let inst = WebAssembly::Instance::new(&module, &imports).map_err(|e| format!("{e:?}"))?;
    let exports: JsValue = inst.exports().into();
    if let Some(f) = get(&exports, "__wasm_apply_data_relocs").dyn_ref::<Function>() {
        f.call0(&JsValue::NULL).map_err(|e| format!("data relocations: {e:?}"))?;
    }
    let names = Object::keys(exports.unchecked_ref());
    let name = names.iter().filter_map(|n| n.as_string()).find(|n| n.starts_with("x86_")).ok_or("no x86_ export")?;
    Ok(get(&exports, &name))
}


impl Host for WebHost {
    fn tier2_compile(&mut self, addr: u32, idx: u32, key: &str, llvm_ir: &str) -> bool {
        let cb = glue(|g| get(&g.callbacks, "tier2"));
        match cb.dyn_ref::<Function>() {
            Some(f) => f
                .apply(&JsValue::NULL, &Array::of4(&addr.into(), &idx.into(), &JsValue::from_str(key), &JsValue::from_str(llvm_ir)))
                .map(|r| r.is_truthy())
                .unwrap_or(false),
            None => false,
        }
    }
    fn tier2_lookup(&mut self, key: &str) -> Option<Vec<u8>> {
        let cb = glue(|g| get(&g.callbacks, "tier2Lookup"));
        let f = cb.dyn_ref::<Function>()?;
        let r = f.call1(&JsValue::NULL, &JsValue::from_str(key)).ok()?;
        r.dyn_ref::<Uint8Array>().map(|a| a.to_vec())
    }
    fn code_cache_get(&mut self, key: &str) -> Option<Vec<u8>> {
        let cb = glue(|g| get(&g.callbacks, "codeGet"));
        let f = cb.dyn_ref::<Function>()?;
        let r = f.call1(&JsValue::NULL, &JsValue::from_str(key)).ok()?;
        r.dyn_ref::<Uint8Array>().map(|a| a.to_vec())
    }
    fn code_cache_put(&mut self, key: &str, data: &[u8]) {
        let cb = glue(|g| get(&g.callbacks, "codePut"));
        if let Some(f) = cb.dyn_ref::<Function>() {
            let _ = f.call2(&JsValue::NULL, &JsValue::from_str(key), &Uint8Array::from(data));
        }
    }
    fn install_tier2_function(&mut self, wasm: &[u8], memory_base: u32, stack_top: u32) -> Result<u32, String> {
        let f = instantiate_tier2(wasm, memory_base, stack_top)?;
        WebHost.add_to_table(&f)
    }
    fn replace_function(&mut self, wasm: &[u8], idx: u32, memory_base: u32, stack_top: u32) -> Result<(), String> {
        let f = instantiate_tier2(wasm, memory_base, stack_top)?;
        glue(|g| g.table.set(idx, f.unchecked_ref()).map_err(|e| format!("table.set: {e:?}")))
    }
    fn install_function(&mut self, wasm: &[u8]) -> Result<u32, String> {
        let exports = self.instantiate(wasm)?;
        self.add_to_table(&get(&exports, "f"))
    }
    fn install_thunks(&mut self, wasm: &[u8], ids: &[u32]) -> Result<Vec<u32>, String> {
        let exports = self.instantiate(wasm)?;
        ids.iter().map(|id| self.add_to_table(&get(&exports, &format!("t{id}")))).collect()
    }
    fn now_ms(&self) -> f64 {
        clock_now()
    }
    fn poll_ms(&self) -> f64 {
        update_virtual(|v| v.now += VIRTUAL_POLL_MS);
        clock_now()
    }
    fn unix_ms(&self) -> f64 {
        virtual_clock().map_or_else(date_now, |v| VIRTUAL_EPOCH_MS + v.now)
    }
    fn log(&self, msg: &str) {
        let cb = glue(|g| get(&g.callbacks, "log"));
        match cb.dyn_ref::<Function>() {
            Some(f) => {
                let _ = f.call1(&JsValue::NULL, &JsValue::from_str(msg));
            }
            None => log(msg),
        }
    }
    fn present(&mut self, frame: &emu::gfx::Frame) {
        let cb = glue(|g| get(&g.callbacks, "present"));
        if let Some(f) = cb.dyn_ref::<Function>() {
            let args = Array::of4(&frame.width.into(), &frame.height.into(), &frame.pixels.into(), &frame.pitch.into());
            let _ = f.apply(&JsValue::NULL, &args);
        }
    }
    fn persist(&mut self, path: &str, data: &[u8]) {
        let cb = glue(|g| get(&g.callbacks, "persist"));
        if let Some(f) = cb.dyn_ref::<Function>() {
            let _ = f.call2(&JsValue::NULL, &JsValue::from_str(path), &Uint8Array::from(data));
        }
    }
    // GPU Direct3D: callbacks.gpu = { create(w, h), destroy(id), upload(id, w, h, ptr),
    // read(id, w, h, ptr), draw(target, tex, statePtr, vertsPtr, n),
    // clear(target, rectsPtr, n, argb, alpha), present(id, x, y, w, h) } (see web/js/gpu3d.js)
    fn gpu_available(&self) -> bool {
        glue(|g| get(&g.callbacks, "gpu")).is_object()
    }
    fn gpu_create(&mut self, w: u32, h: u32) -> u32 {
        gpu_call("create", &[w.into(), h.into()]).as_f64().unwrap_or(0.0) as u32
    }
    fn gpu_destroy(&mut self, id: u32) {
        gpu_call("destroy", &[id.into()]);
    }
    fn gpu_upload(&mut self, id: u32, w: u32, h: u32, rgba: u32) {
        gpu_call("upload", &[id.into(), w.into(), h.into(), rgba.into()]);
    }
    fn gpu_read(&mut self, id: u32, w: u32, h: u32, rgba: u32) {
        gpu_call("read", &[id.into(), w.into(), h.into(), rgba.into()]);
    }
    fn gpu_draw(&mut self, target: u32, tex: u32, state: u32, verts: u32, n: u32) {
        gpu_call("draw", &[target.into(), tex.into(), state.into(), verts.into(), n.into()]);
    }
    fn gpu_clear(&mut self, target: u32, rects: u32, n: u32, argb: u32, alpha: bool) {
        gpu_call("clear", &[target.into(), rects.into(), n.into(), argb.into(), alpha.into()]);
    }
    fn gpu_present(&mut self, id: u32, x: u32, y: u32, w: u32, h: u32) {
        gpu_call("present", &[id.into(), x.into(), y.into(), w.into(), h.into()]);
    }
}

/// Call method "name" of callbacks.gpu.
fn gpu_call(name: &str, args: &[JsValue]) -> JsValue {
    let gpu = glue(|g| get(&g.callbacks, "gpu"));
    match get(&gpu, name).dyn_ref::<Function>() {
        Some(f) => f.apply(&gpu, &args.iter().collect::<Array>()).unwrap_or(JsValue::UNDEFINED),
        None => JsValue::UNDEFINED,
    }
}

// --------------------------------------------------------------- exports ---

/// Imported by generated code: guest address -> function table index.
#[wasm_bindgen]
pub fn rt_lookup(addr: u32) -> u32 {
    emu::process::rt_lookup(addr)
}

/// Imported by API thunks.
#[wasm_bindgen]
pub fn rt_host(cpu: u32, id: u32) -> u32 {
    emu::process::rt_host(cpu, id)
}

#[wasm_bindgen]
pub fn rt_helper(cpu: u32, id: i32, a: u32, b: u32) -> u32 {
    emu::process::rt_helper(cpu, id, a, b)
}

/// Wrapped in WebAssembly.Suspending by the bootstrap: block the calling thread.
#[wasm_bindgen]
pub fn rt_wait(cpu: u32) -> Promise {
    let tid = with(|e| *e.cpu_to_tid.get(&cpu).unwrap_or(&0));
    let p = Promise::new(&mut |resolve, _| {
        glue(|g| {
            g.resolvers.insert(tid, resolve);
        });
    });
    glue(|g| g.running = None);
    schedule(0.0);
    p
}

/// Wrapped in WebAssembly.Suspending: the instruction budget ran out.
#[wasm_bindgen]
pub fn rt_yield(cpu: u32) -> JsValue {
    // bounded-stack mode: a call past the stack limit (x86jit::abi::CPU_HOP)
    // runs on a fresh stack. It starts from a microtask, off the suspended
    // stack: JavaScriptCore would otherwise keep using that stack.
    let hop_ptr = (cpu + x86jit::abi::CPU_HOP) as usize as *mut u32;
    let hop = unsafe { *hop_ptr };
    if hop != 0 {
        unsafe { *hop_ptr = 0 };
        let call = glue(|g| g.hop_call.clone());
        let start = Closure::once_into_js(move |_: JsValue| call.call2(&JsValue::NULL, &cpu.into(), &(hop - 1).into()).unwrap_or(JsValue::UNDEFINED));
        // Promise.then with the JS function (once_into_js frees it after the call)
        let p: JsValue = Promise::resolve(&JsValue::UNDEFINED).into();
        let then: Function = get(&p, "then").unchecked_into();
        return then.call1(&p, &start).unwrap_or(JsValue::UNDEFINED);
    }
    let now = clock_now();
    let (start, shared_quantum) = glue(|g| (g.slice_start, g.shared_quantum));
    // Alone, a thread runs 12 ms slices. When other threads are ready too
    // (on the native machine they would run on other cores), slices shrink so
    // no thread sees long gaps: a game loop that yields with Sleep(0) while a
    // loading thread works must not lose 12 ms each time (it would fall behind
    // and stop drawing).
    let contended = with(|e| {
        let me = e.cpu_to_tid.get(&cpu).copied().unwrap_or(0);
        let gen = e.signal_gen;
        e.threads.iter().any(|(&tid, t)| tid != me && t.wait != Wait::Frame && thread_ready(t, now, gen))
    });
    let (quantum, budget) = if contended { (shared_quantum, 20_000) } else { (12.0, 200_000) };
    unsafe { *((cpu + x86jit::abi::CPU_BUDGET) as usize as *mut i32) = budget };
    // virtual clock: the budget that ran out cost its time; the slice ends at
    // the end of the released frame too
    update_virtual(|v| v.now += budget as f64 / VIRTUAL_UNITS_PER_MS);
    let now = clock_now();
    let frame_over = virtual_clock().is_some_and(|v| now >= v.target);
    if now - start < quantum && !frame_over {
        return JsValue::UNDEFINED; // keep running without suspending
    }
    with(|e| {
        if let Some(t) = e.threads.get_mut(e.cpu_to_tid.get(&cpu).unwrap_or(&0)) {
            t.wait = Wait::None;
        }
    });
    rt_wait(cpu).into()
}

fn schedule(delay: f64) {
    if virtual_clock().is_some() {
        // virtual clock: tick() moves time itself; wake up right away
        if glue(|g| std::mem::replace(&mut g.tick_pending, true)) {
            return;
        }
        let port = glue(|g| g.wake_port.clone());
        if let Ok(post) = Reflect::get(&port, &"postMessage".into()).and_then(|p| p.dyn_into::<Function>()) {
            if post.call1(&port, &JsValue::NULL).is_ok() {
                return;
            }
        }
        let f = glue(|g| g.timer_tick.clone());
        set_timeout(f.unchecked_ref(), 0.0);
        return;
    }
    let now = perf_now();
    let due = now + delay.max(0.0);
    // a tick is already on its way: keep it unless it is a timer for later
    // (all threads waiting for a deadline) and this wake-up is sooner (a
    // display frame, input, a yield), which must not wait for that deadline
    let proceed = glue(|g| {
        if !std::mem::replace(&mut g.tick_pending, true) {
            return true;
        }
        match &g.pending_timer {
            Some((id, pdue)) if due + 0.5 < *pdue => {
                clear_timeout(id);
                g.pending_timer = None;
                true
            }
            _ => false,
        }
    });
    if !proceed {
        return;
    }
    if delay <= 0.0 && now - glue(|g| g.last_macrotask) < 50.0 {
        // Thread switches are frequent (Sleep(0), short waits, slice ends):
        // setTimeout(0) would add >= 1 ms (4 ms in browsers) of idle each time.
        // Rendering, input and the audio timer run between message tasks;
        // timers could starve in a stream of messages, so every 50 ms one
        // wake-up goes through setTimeout (every 8 ms cost PvZ 12% of its
        // loading time).
        let port = glue(|g| g.wake_port.clone());
        if let Ok(post) = Reflect::get(&port, &"postMessage".into()).and_then(|p| p.dyn_into::<Function>()) {
            if post.call1(&port, &JsValue::NULL).is_ok() {
                return;
            }
        }
    }
    let f = glue(|g| g.timer_tick.clone());
    let id = set_timeout(f.unchecked_ref(), delay.max(0.0));
    glue(|g| g.pending_timer = Some((id, due)));
}

fn timer_tick() {
    glue(|g| {
        g.last_macrotask = perf_now();
        g.pending_timer = None;
    });
    tick()
}

fn thread_ready(t: &emu::thread::Thread, now: f64, gen: u64) -> bool {
    if t.exited.is_some() || t.suspend_count > 0 {
        return false;
    }
    match t.wait {
        Wait::None | Wait::Frame => true,
        Wait::Until(d) => now >= d,
        Wait::Message(d) => !t.messages.is_empty() || d.is_some_and(|d| now >= d),
        // retry the wait only once an object changed state or the time is up
        Wait::Objects(d) => t.wait_gen != gen || d.is_some_and(|d| now >= d),
    }
}

/// Resume one runnable thread (round robin), start new threads, or sleep.
fn tick() {
    glue(|g| g.tick_pending = false);
    if glue(|g| g.running.is_some() || g.finished) {
        return;
    }
    if virtual_clock().is_some_and(|v| v.now >= v.target) {
        virtual_frame_end();
        return;
    }
    // start the oldest thread created since the last tick; starting runs it,
    // so the others stay queued for the following ticks.  Threads created
    // suspended wait in the queue for ResumeThread.
    let new = with(|e| {
        let i = e.new_threads.iter().position(|t| e.threads.get(t).is_some_and(|t| t.suspend_count == 0))?;
        let t = e.new_threads.remove(i);
        Some((t, e.threads[&t].cpu, e.threads[&t].start))
    });
    if let Some((tid, cpu, start)) = new {
        start_thread(tid, cpu, start);
        return;
    }
    let now = clock_now();
    let (pick, earliest) = with(|e| {
        let mut earliest = f64::INFINITY;
        let mut pick = None;
        // round robin starting after the last thread that ran
        let last = e.current;
        let order: Vec<u32> = e.threads.keys().copied().filter(|t| *t > last).chain(e.threads.keys().copied().filter(|t| *t <= last)).collect();
        for tid in order {
            let t = &e.threads[&tid];
            if t.exited.is_some() {
                continue;
            }
            if thread_ready(t, now, e.signal_gen) && pick.is_none() {
                pick = Some(tid);
            }
            match t.wait {
                Wait::Until(d) | Wait::Message(Some(d)) => earliest = earliest.min(d),
                Wait::Objects(Some(d)) => earliest = earliest.min(d),
                _ => {}
            }
        }
        (pick, earliest)
    });
    match pick {
        Some(tid) => {
            let resolve = glue(|g| g.resolvers.remove(&tid));
            if let Some(r) = resolve {
                update_virtual(|v| v.now += VIRTUAL_SWITCH_MS);
                glue(|g| {
                    g.tick_stats[0] += 1;
                    g.running = Some(tid);
                    g.slice_start = clock_now();
                });
                with(|e| e.current = tid);
                let _ = r.call0(&JsValue::NULL);
            } else {
                glue(|g| g.tick_stats[1] += 1);
                schedule(1.0);
            }
        }
        None if earliest.is_finite() => {
            glue(|g| g.tick_stats[2] += 1);
            match virtual_clock() {
                // every thread waits: jump to the first deadline within the frame
                Some(v) if earliest < v.target => {
                    update_virtual(|v| v.now = v.now.max(earliest));
                    schedule(0.0)
                }
                Some(_) => virtual_frame_end(),
                None => schedule((earliest - now).max(0.0)),
            }
        }
        None => {
            glue(|g| g.tick_stats[3] += 1); // everything waits for messages: input wakes us up
            virtual_frame_end();
        }
    }
}

fn start_thread(tid: u32, cpu: u32, eip: u32) {
    let (run, promising) = glue(|g| (g.run.clone(), g.promising.clone()));
    let runner: Function = promising.call1(&JsValue::NULL, &run).expect("WebAssembly.promising").unchecked_into();
    glue(|g| {
        g.running = Some(tid);
        g.slice_start = clock_now();
    });
    with(|e| e.current = tid);
    let p: Promise = runner.call2(&JsValue::NULL, &cpu.into(), &eip.into()).expect("run").unchecked_into();
    let done: Closure<dyn FnMut(JsValue)> = Closure::once(move |code: JsValue| {
        let code = code.as_f64().unwrap_or(0.0) as u32;
        thread_finished(tid, code);
    });
    let fail: Closure<dyn FnMut(JsValue)> = Closure::once(move |err: JsValue| {
        // logged first: a trap inside the runtime can leave its state borrowed
        log(&format!("thread {tid:#x} trapped: {err:?}"));
        if let Some(stack) = get(&err, "stack").as_string() {
            log(&stack);
        }
        with(|e| e.stop(format!("thread {tid:#x} trapped: {err:?}")));
        thread_finished(tid, x86jit::abi::PROCESS_EXIT);
    });
    let _ = p.then2(&done, &fail);
    done.forget();
    fail.forget();
}

fn thread_finished(tid: u32, code: u32) {
    let process_exit = with(|e| {
        if let Some(t) = e.threads.get_mut(&tid) {
            if t.exited.is_none() {
                t.exited = Some(0);
            }
        }
        e.signal_gen += 1;
        if code != x86jit::abi::THREAD_EXIT && e.stopped.is_none() {
            e.stop(format!("thread {tid:#x} ended with {code:#x}"));
        }
        e.log(&format!("thread {tid:#x} finished ({code:#x})"));
        e.stopped.is_some() || tid == e.threads.keys().next().copied().unwrap_or(0)
    });
    glue(|g| {
        if g.running == Some(tid) {
            g.running = None;
        }
    });
    if process_exit {
        glue(|g| g.finished = true);
        let cb = glue(|g| get(&g.callbacks, "exit"));
        if let Some(f) = cb.dyn_ref::<Function>() {
            let why = with(|e| e.stopped.clone().unwrap_or_default());
            let _ = f.call1(&JsValue::NULL, &JsValue::from_str(&why));
        }
    } else {
        schedule(0.0);
    }
}

// ------------------------------------------------------------ public API ---

/// Set up the runtime.  "suspenders" = { yield_, wait } (WebAssembly.Suspending
/// wrappers of rt_yield / rt_wait); "callbacks" = { log, present, persist, exit }.
#[wasm_bindgen]
pub fn rt_init(suspenders: JsValue, callbacks: JsValue) -> Result<(), JsValue> {
    std::panic::set_hook(Box::new(|info| {
        log(&format!("PANIC: {info}"));
    }));
    let exports = wasm_bindgen::exports();
    let rt = Object::new();
    Reflect::set(&rt, &"lookup".into(), &get(&exports, "rt_lookup"))?;
    Reflect::set(&rt, &"helper".into(), &get(&exports, "rt_helper"))?;
    Reflect::set(&rt, &"host".into(), &get(&exports, "rt_host"))?;
    Reflect::set(&rt, &"yield_".into(), &get(&suspenders, "yield_"))?;
    Reflect::set(&rt, &"wait".into(), &get(&suspenders, "wait"))?;
    Reflect::set(&rt, &"memory".into(), &wasm_bindgen::memory())?;
    Reflect::set(&rt, &"table".into(), &wasm_bindgen::function_table())?;
    let imports = Object::new();
    Reflect::set(&imports, &"rt".into(), &rt)?;
    // tier-2 modules (wasm-ld output) import the same memory and table under these names
    let env = Object::new();
    Reflect::set(&env, &"memory".into(), &wasm_bindgen::memory())?;
    Reflect::set(&env, &"__indirect_function_table".into(), &wasm_bindgen::function_table())?;
    Reflect::set(&imports, &"env".into(), &env)?;
    let wasm_ns = get(&js_sys::global(), "WebAssembly");
    let promising: Function = get(&wasm_ns, "promising").dyn_into()?;
    let table: WebAssembly::Table = wasm_bindgen::function_table().dyn_into()?;
    GLUE.with(|g| {
        *g.borrow_mut() = Some(Glue {
            imports: imports.clone(),
            table,
            run: Function::new_no_args(""),
            promising,
            resolvers: HashMap::new(),
            running: None,
            tick_pending: false,
            pending_timer: None,
            timer_tick: JsValue::UNDEFINED,
            tick_stats: [0; 4],
            shared_quantum: 3.0,
            slice_start: 0.0,
            callbacks: callbacks.unchecked_into(),
            finished: false,
            hop_call: Function::new_no_args(""),
            wake_port: JsValue::UNDEFINED,
            last_macrotask: 0.0,
        })
    });
    let t: Closure<dyn FnMut()> = Closure::new(timer_tick);
    glue(|g| g.timer_tick = t.as_ref().clone());
    t.forget();
    // the wake-up channel for schedule(0)
    if let Ok(ctor) = Reflect::get(&js_sys::global(), &"MessageChannel".into()).and_then(|c| c.dyn_into::<Function>()) {
        if let Ok(ch) = Reflect::construct(&ctor, &Array::new()) {
            let (p1, p2) = (get(&ch, "port1"), get(&ch, "port2"));
            let on: Closure<dyn FnMut(JsValue)> = Closure::new(|_| tick());
            let _ = Reflect::set(&p1, &"onmessage".into(), on.as_ref());
            on.forget();
            // Node: a MessagePort keeps the process alive unless unref'd
            if let Ok(unref) = Reflect::get(&p1, &"unref".into()).and_then(|u| u.dyn_into::<Function>()) {
                let _ = unref.call0(&p1);
            }
            glue(|g| g.wake_port = p2);
        }
    }
    // the per-thread dispatcher
    let exports = WebHost.instantiate(&x86jit::wasm::emit_dispatcher_module()).map_err(|e| JsValue::from_str(&e))?;
    let run: Function = get(&exports, "run").dyn_into()?;
    let call: JsValue = get(&exports, "call");
    let hop_call: Function = glue(|g| g.promising.call1(&JsValue::NULL, &call)).map_err(|e| e)?.dyn_into()?;
    glue(|g| {
        g.run = run;
        g.hop_call = hop_call;
    });
    Ok(())
}

/// Create the emulated process for a game folder (files are added with rt_add_file).
#[wasm_bindgen]
pub fn rt_new_process(game_dir: &str) {
    emu::process::install(Emu::new(Box::new(WebHost), emu::vfs::Vfs::new(game_dir)));
    with(|e| {
        e.tail_calls = TAIL_CALLS.with(|t| t.get());
        e.ram_mb = RAM_MB.with(|r| r.get());
    });
}

/// RAM the game is told the machine has (default 1024 MB). Games choose their
/// art by it; a phone tab cannot hold the high-resolution sets. Call before
/// rt_new_process.
#[wasm_bindgen]
pub fn rt_set_ram_mb(mb: u32) {
    RAM_MB.with(|r| r.set(mb.clamp(64, 2048)));
}

/// Off on JavaScriptCore (Safari, every iOS browser): generated code then
/// leaves functions without tail calls and bounds its native stack (see
/// x86jit::Options::tail_calls). Call before rt_new_process.
#[wasm_bindgen]
pub fn rt_set_tail_calls(on: bool) {
    TAIL_CALLS.with(|t| t.set(on));
}

#[wasm_bindgen]
pub fn rt_add_file(rel_path: &str, data: &[u8]) {
    with(|e| {
        let p = format!("{}\\{}", e.vfs.game_dir, rel_path.replace('/', "\\"));
        e.vfs.add_file(&p, data.to_vec());
    });
}

/// Restore a file the game saved earlier (absolute Windows path).
#[wasm_bindgen]
pub fn rt_restore_file(path: &str, data: &[u8]) {
    with(|e| {
        if path == "registry.tsv" {
            emu::api::advapi32::load(e, &String::from_utf8_lossy(data));
        } else {
            e.vfs.add_file(path, data.to_vec());
        }
    });
}

/// The desktop size in pixels (call before rt_start): the player's screen,
/// so fullscreen games and display modes can use all of it.
#[wasm_bindgen]
pub fn rt_set_screen(width: u32, height: u32) {
    with(|e| e.user.screen = (width.clamp(640, 8192), height.clamp(480, 8192)));
}

/// Load the executable and start the main thread.
#[wasm_bindgen]
pub fn rt_start(exe: &str, trace: &str) -> Result<(), JsValue> {
    let res = with(|e| -> Result<(), String> {
        e.trace_api = trace.split(',').filter(|s| !s.is_empty()).map(String::from).collect();
        e.trace_blocks = e.trace_api.contains("blocks");
        e.watch = e.trace_api.iter().find_map(|t| t.strip_prefix("watch:")).and_then(|a| u32::from_str_radix(a, 16).ok()).map(|a| (a, 0));
        let path = format!("{}\\{}", e.vfs.game_dir, exe);
        let key = e.vfs.file_key(&path);
        let data = e.vfs.data(&key).ok_or(format!("{path} not found"))?.to_vec();
        let loaded = emu::pe::load(e, &data, exe, &path)?;
        e.log(&format!("loaded {exe} at {:#x}, {} API thunks", loaded.base, e.thunks.len()));
        emu::api::kernel32::setup_process(e, loaded.base, &path, loaded.new_dlls);
        Ok(())
    });
    res.map_err(|e| JsValue::from_str(&e))?;
    schedule(0.0);
    Ok(())
}

#[wasm_bindgen]
pub fn rt_stats() -> String {
    with(|e| {
        let s = &e.stats;
        // per-thunk call counts, merged by name, plus the callback/resume counters
        let mut counts: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
        for t in &e.thunks {
            if t.calls > 0 {
                *counts.entry(t.name.as_str()).or_default() += t.calls;
            }
        }
        for (k, v) in &s.api_counts {
            *counts.entry(k.as_str()).or_default() += v;
        }
        let mut top: Vec<(&str, u64)> = counts.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        let top: Vec<String> = top.iter().take(12).map(|(k, v)| format!("{k}={v}")).collect();
        let codes = if s.codes.is_empty() {
            String::new()
        } else {
            let mut c: Vec<String> = s.codes.keys().cloned().collect();
            c.sort();
            format!("\ncodes: {}", c.join(" "))
        };
        format!(
            "functions compiled: {} ({} from the code cache), guest instructions: {}, wasm: {} KiB, compile time: {:.0} ms, API calls: {}, heap: {} KiB\ntier 2 (LLVM): {} requested, {} installed ({} cached at first compile), {} failed, {:.0} ms compiling\ntop APIs: {}{}",
            s.functions,
            s.code_cache_hits,
            s.guest_insns,
            s.wasm_bytes / 1024,
            s.compile_ms,
            s.api_calls,
            e.heap.bytes_in_use / 1024,
            s.tier2_requested,
            s.tier2_installed,
            s.tier2_eager,
            s.tier2_failed,
            s.tier2_ms,
            top.join(", "),
            codes
        )
    })
}

/// Debug: scheduler state (which thread runs, what every thread waits for).
#[wasm_bindgen]
pub fn rt_threads() -> String {
    let (running, pending, ts) = glue(|g| (g.running, g.tick_pending, g.tick_stats));
    let now = clock_now();
    with(|e| {
        let mut s = format!("running {running:x?}, tick pending {pending}, now {now:.0}, signal_gen {}, ticks {ts:?}\n", e.signal_gen);
        for (tid, t) in &e.threads {
            s.push_str(&format!("  thread {tid:#x}: wait {:?} gen {} suspend {} exited {:?} eip {:#x}\n", t.wait, t.wait_gen, t.suspend_count, t.exited, t.u32(x86jit::abi::CPU_EIP)));
        }
        s
    })
}

/// Debug: the last traced blocks (with "blocks" in the trace list).
#[wasm_bindgen]
pub fn rt_trace_dump(n: usize) -> String {
    with(|e| {
        let start = e.trace_ring.len().saturating_sub(n);
        e.trace_ring[start..]
            .iter()
            .map(|(a, r)| format!("{a:08x}  eax={:08x} ecx={:08x} edx={:08x} ebx={:08x} esp={:08x} ebp={:08x} esi={:08x} edi={:08x}", r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// Input events: kind 0 move, 1 button down, 2 button up, 3 wheel, 4 key down, 5 key up, 6 char.
#[wasm_bindgen]
pub fn rt_input(kind: u32, a: i32, b: i32, c: i32) {
    use emu::api::user32::{input, Input};
    with(|e| {
        let ev = match kind {
            0 => Input::MouseMove(a, b),
            1 | 2 => Input::Button { right: c != 0, down: kind == 1, x: a, y: b },
            3 => Input::Wheel(c, a, b),
            4 | 5 => Input::Key { vk: a as u32, down: kind == 4 },
            _ => Input::Char(a as u32),
        };
        input(e, ev);
    });
    schedule(0.0);
}

/// Called by the embedding at each display frame (vsync).
#[wasm_bindgen]
pub fn rt_frame() {
    with(|e| {
        emu::api::gdi32::frame(e);
        for t in e.threads.values_mut() {
            if t.wait == Wait::Frame {
                t.wait = Wait::None;
            }
        }
    });
    schedule(0.0);
}

/// Deterministic capture: from now on the guest's clock is virtual and starts
/// at "start_ms"; it stands still until the first rt_vframe.  Call before rt_start.
#[wasm_bindgen]
pub fn rt_virtual_clock(start_ms: f64) {
    VIRTUAL.with(|v| v.set(Some(Virtual { now: start_ms, target: start_ms, waiting: false })));
}

/// Deterministic capture: release the display frame that ends at "target_ms"
/// on the virtual clock (a display refresh, then the game runs until the
/// clock reaches the target).  The "vframe" callback reports the end.
#[wasm_bindgen]
pub fn rt_vframe(target_ms: f64) {
    update_virtual(|v| {
        v.target = target_ms;
        v.waiting = true;
    });
    rt_frame();
}

/// Call a guest function as the game would (forced state for captures): a
/// stub loads registers, pushes the stack arguments, calls "target" and
/// returns; it runs as a new guest thread, which the scheduler starts before
/// any other thread resumes.  "regs" = [mask, eax, ecx, edx, ebx, esi, edi]
/// (mask bit i: load register i; game code often passes "this" in ecx, esi or
/// edi).  "args" are pushed so that args[0] is the first stack argument.
/// Returns the thread id.
#[wasm_bindgen]
pub fn rt_call(target: u32, regs: &[u32], args: &[u32]) -> u32 {
    let tid = with(|e| {
        let stub = e.alloc(64 + 5 * args.len() as u32);
        // push ebp; mov ebp, esp (the callee may or may not pop its arguments)
        let mut code = vec![0x55, 0x89, 0xE5];
        // mov r32, imm32 (B8+r: eax 0, ecx 1, edx 2, ebx 3, esi 6, edi 7)
        for (i, op) in [0xB8u8, 0xB9, 0xBA, 0xBB, 0xBE, 0xBF].iter().enumerate() {
            if regs.first().is_some_and(|m| m & (1 << i) != 0) {
                code.push(*op);
                code.extend_from_slice(&regs[1 + i].to_le_bytes());
            }
        }
        for a in args.iter().rev() {
            code.push(0x68);
            code.extend_from_slice(&a.to_le_bytes());
        }
        let at = stub + code.len() as u32;
        code.push(0xE8);
        code.extend_from_slice(&target.wrapping_sub(at + 5).to_le_bytes());
        // mov esp, ebp; pop ebp; ret 4 (the thread's entry has one parameter)
        code.extend_from_slice(&[0x89, 0xEC, 0x5D, 0xC2, 0x04, 0x00]);
        for (i, b) in code.iter().enumerate() {
            e.g.w8(stub + i as u32, *b);
        }
        let tid = emu::api::kernel32::create_thread(e, stub, 0, 0x10_0000, false, false);
        e.log(&format!("rt_call {target:#x} regs={regs:x?} args={args:x?} on thread {tid:#x}"));
        tid
    });
    schedule(0.0);
    tid
}

/// The virtual clock's time (ms), or performance.now() without one.
#[wasm_bindgen]
pub fn rt_clock() -> f64 {
    clock_now()
}

/// Version of the tier-1 code cache entries this build makes (the recompiler's
/// source hash): embeddings keep one cache per game executable and version.
#[wasm_bindgen]
pub fn rt_code_cache_version() -> String {
    let mode = if TAIL_CALLS.with(|t| t.get()) { "" } else { "-bounded" };
    format!("{}{mode}", x86jit::SOURCE_HASH)
}

/// Changes whenever the game may have changed its cursor: poll it each frame
/// and call rt_cursor when it moved on.
#[wasm_bindgen]
pub fn rt_cursor_gen() -> u32 {
    // exclusive DirectInput mouse acquisition also changes the look (cursor_look)
    with(|e| e.user.cursor_gen.wrapping_mul(2) | emu::dinput::mouse_exclusive(e) as u32)
}

/// The cursor the game shows: { css } with a CSS cursor keyword ("none" while
/// it is hidden or the game draws its own), or { id, w, h, hx, hy, rgba } for
/// a cursor the game made (CreateCursor).
#[wasm_bindgen]
pub fn rt_cursor() -> JsValue {
    use emu::api::user32::{cursor_look, CursorLook};
    let o = Object::new();
    with(|e| match cursor_look(e) {
        CursorLook::Css(css) => {
            let _ = Reflect::set(&o, &"css".into(), &css.into());
        }
        CursorLook::Image(id, img) => {
            for (k, v) in [("id", id), ("w", img.w), ("h", img.h), ("hx", img.hx), ("hy", img.hy)] {
                let _ = Reflect::set(&o, &k.into(), &v.into());
            }
            let _ = Reflect::set(&o, &"rgba".into(), &Uint8Array::from(&img.rgba[..]));
        }
    });
    o.into()
}

/// Slice length (ms) while several threads are ready (default 3; tuning knob).
#[wasm_bindgen]
pub fn rt_set_shared_quantum(ms: f64) {
    glue(|g| g.shared_quantum = ms);
}

/// Audio: the output sample rate of the embedding's audio device (call before rt_start).
#[wasm_bindgen]
pub fn rt_audio_init(rate: u32) {
    with(|e| e.ds.out_rate = rate);
}

/// Audio: mix the next "frames" stereo frames (interleaved f32, L R) from the
/// game's DirectSound buffers; this also advances their play cursors.
#[wasm_bindgen]
pub fn rt_audio_render(frames: usize) -> Vec<f32> {
    let mut out = Vec::new();
    with(|e| emu::sound::render(e, frames, &mut out));
    out
}

/// Enable tier 2: functions whose hot counter reaches "threshold" (entries +
/// loop iterations) are handed to the "tier2" callback as LLVM IR.
#[wasm_bindgen]
pub fn rt_enable_tier2(threshold: u32, eager: &[u32]) {
    with(|e| {
        e.tier2_threshold = threshold;
        e.tier2_eager = eager.iter().copied().collect();
    });
}

/// The embedding finished a tier-2 compile (wasm empty = failed).
#[wasm_bindgen]
pub fn rt_tier2_done(addr: u32, module_bytes: &[u8], ms: f64) {
    with(|e| e.install_tier2(addr, (!module_bytes.is_empty()).then_some(module_bytes), ms));
}

/// clang and wasm-ld arguments for tier-2 modules: { clang: [...], ld: [...] }.
#[wasm_bindgen]
pub fn tier2_toolchain() -> JsValue {
    let o = Object::new();
    let clang = Array::new();
    for a in x86jit::llvm::clang_args(TAIL_CALLS.with(|t| t.get())) {
        clang.push(&JsValue::from_str(a));
    }
    let ld = Array::new();
    for a in x86jit::llvm::wasm_ld_args(&[]) {
        ld.push(&JsValue::from_str(&a));
    }
    let _ = Reflect::set(&o, &"clang".into(), &clang);
    let _ = Reflect::set(&o, &"ld".into(), &ld);
    o.into()
}

/// Guest memory view for the embedding (e.g. to copy frames).
#[wasm_bindgen]
pub fn rt_guest_base() -> u32 {
    with(|e| e.g.host_offset())
}

// ----------------------------------------------------------- installers ---

/// Extract a two-stage installer; returns { gameDir, gameExe, sha256, files: [[path, Uint8Array]...] }.
#[wasm_bindgen]
pub fn extract_installer(bytes: &[u8]) -> Result<JsValue, JsValue> {
    let inst = popcap_installer::Installer::parse(bytes).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let game = inst.extract(false).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let out = Object::new();
    Reflect::set(&out, &"gameDir".into(), &game.layout.game_dir.clone().into())?;
    Reflect::set(&out, &"gameExe".into(), &game.layout.game_exe.clone().into())?;
    let sha: String = game.exe_sha256.iter().map(|b| format!("{b:02x}")).collect();
    Reflect::set(&out, &"sha256".into(), &sha.into())?;
    let files = Array::new();
    for f in game.files {
        files.push(&Array::of2(&f.path.into(), &Uint8Array::from(f.data.as_slice())));
    }
    Reflect::set(&out, &"files".into(), &files)?;
    Ok(out.into())
}
