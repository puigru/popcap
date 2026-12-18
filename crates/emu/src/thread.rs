//! Guest threads: CPU state block, stack, TEB and the API continuation.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;

use x86jit::abi;

use crate::api::Ret;

pub type ApiFuture = Pin<Box<dyn Future<Output = Ret>>>;

/// An API call that is waiting (for a guest callback or a wake-up).
pub struct Pending {
    pub id: u32,
    pub fut: Option<ApiFuture>,
    /// registers saved while a guest callback issued by this call runs
    pub saved: Option<[u32; 8]>,
    /// guest stack address holding the CALLBACK_RET of that callback
    pub slot: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Wait {
    /// runnable (yielded)
    None,
    /// until the host clock reaches this time
    Until(f64),
    /// until a message arrives (GetMessage/WaitMessage) or the time passes
    Message(Option<f64>),
    /// until one of the objects is signalled or the time passes
    Objects(Option<f64>),
    /// until the next display frame (after presenting)
    Frame,
}

/// What a pending API future wants from the dispatcher.
#[derive(Debug, Clone)]
pub enum Request {
    /// call guest code at "target" with these stdcall/cdecl arguments
    Call { target: u32, args: Vec<u32> },
    /// suspend the thread
    Block(Wait),
}

pub struct Thread {
    pub tid: u32,
    /// address (host linear memory) of the CPU state block
    pub cpu: u32,
    _cpu_storage: Box<[u8]>,
    pub teb: u32,
    pub stack_base: u32,
    pub stack_size: u32,
    pub start: u32,
    pub exited: Option<u32>,
    pub wait: Wait,
    /// API calls in progress (async handlers), innermost last
    pub pending: Vec<Pending>,
    pub request: Option<Request>,
    /// result of the last guest callback (EAX)
    pub callback_result: Option<u32>,
    /// esp and callee-saved registers before a callback
    pub saved: Vec<[u32; 8]>,
    pub last_error: u32,
    pub messages: VecDeque<crate::api::user32::Msg>,
    pub suspend_count: u32,
    pub priority: i32,
    /// deadline of the blocking call in progress (Sleep/WaitFor...)
    pub deadline: Option<f64>,
    /// a frame was presented: the next PeekMessage waits for the display
    pub frame_pending: bool,
    /// queued user APCs (function, data)
    pub apcs: VecDeque<(u32, u32)>,
    /// Emu::signal_gen when the thread blocked: a Wait::Objects waiter is
    /// retried only after some object changed state (or its deadline passed)
    pub wait_gen: u64,
}

impl Thread {
    pub fn new(tid: u32, teb: u32, stack_base: u32, stack_size: u32, start: u32) -> Thread {
        let mut storage = vec![0u8; abi::CPU_STATE_SIZE as usize + 64].into_boxed_slice();
        let addr = storage.as_mut_ptr() as usize;
        let cpu = (addr.div_ceil(64) * 64) as u32;
        let t = Thread {
            tid,
            cpu,
            _cpu_storage: storage,
            teb,
            stack_base,
            stack_size,
            start,
            exited: None,
            wait: Wait::None,
            pending: Vec::new(),
            request: None,
            callback_result: None,
            saved: Vec::new(),
            last_error: 0,
            messages: VecDeque::new(),
            suspend_count: 0,
            priority: 0,
            deadline: None,
            frame_pending: false,
            apcs: VecDeque::new(),
            wait_gen: 0,
        };
        t.set_u32(abi::FPU_CW, 0x27F);
        t.set_u32(abi::CPU_MXCSR, 0x1F80);
        t.set_u32(abi::CPU_BUDGET, 100_000);
        t.set_u32(abi::CPU_FS_BASE, teb);
        t
    }
    pub fn u32(&self, off: u32) -> u32 {
        unsafe { *((self.cpu + off) as usize as *const u32) }
    }
    pub fn set_u32(&self, off: u32, v: u32) {
        unsafe { *((self.cpu + off) as usize as *mut u32) = v }
    }
    pub fn reg(&self, r: u8) -> u32 {
        self.u32(abi::reg_offset(r))
    }
    pub fn set_reg(&self, r: u8, v: u32) {
        self.set_u32(abi::reg_offset(r), v)
    }
    pub fn regs(&self) -> [u32; 8] {
        let mut r = [0; 8];
        for (i, x) in r.iter_mut().enumerate() {
            *x = self.reg(i as u8);
        }
        r
    }
}

pub const EAX: u8 = 0;
pub const ECX: u8 = 1;
pub const EDX: u8 = 2;
pub const EBX: u8 = 3;
pub const ESP: u8 = 4;
pub const EBP: u8 = 5;
pub const ESI: u8 = 6;
pub const EDI: u8 = 7;
