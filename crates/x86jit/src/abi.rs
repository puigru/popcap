//! Layout of the per-thread CPU state block and the runtime interface shared by
//! generated code and the runtime.  "cpu" points at this block in linear memory.

pub const REG_EAX: u32 = 0x00; // eax ecx edx ebx esp ebp esi edi, 4 bytes each
pub const CPU_EIP: u32 = 0x20;
/// Flags are stored one per u32 (0 or 1).
pub const FLAG_BASE: u32 = 0x24;
pub const CPU_FS_BASE: u32 = 0x40;
pub const CPU_GS_BASE: u32 = 0x44;
/// x87: top-of-stack index (0..7)
pub const FPU_TOP: u32 = 0x48;
pub const FPU_CW: u32 = 0x4C;
/// C0..C3 condition bits kept as a 16-bit status word image (top bits are synthesized on fnstsw).
pub const FPU_SW: u32 = 0x50;
pub const FPU_TAG: u32 = 0x54;
/// Eight physical x87 registers as f64.
pub const FPU_ST: u32 = 0x60;
pub const CPU_XMM: u32 = 0xA0;
pub const CPU_MXCSR: u32 = 0x120;
/// Countdown decremented on backward branches; when it reaches zero the code calls "yield".
pub const CPU_BUDGET: u32 = 0x124;
/// EFLAGS bits without a flag slot that popf/pushf keep: NT (14), AC (18)
/// and ID (21).  Software toggles ID to detect CPUID.
pub const CPU_EFLAGS_EXTRA: u32 = 0x128;
pub const EFLAGS_EXTRA_MASK: u32 = (1 << 14) | (1 << 18) | (1 << 21);
/// Bounded-stack mode (Options::tail_calls off): estimated bytes of native
/// stack the thread's frames use on its current JSPI stack (see STACK_LIMIT).
pub const CPU_STACK: u32 = 0x12C;
/// A call past STACK_LIMIT stores its callee's table index + 1 here and calls
/// "yield_", which runs the callee on a fresh stack and leaves its result in
/// CPU_HOP_RET.
pub const CPU_HOP: u32 = 0x130;
pub const CPU_HOP_RET: u32 = 0x134;
pub const CPU_STATE_SIZE: u32 = 0x200;

/// Bounded-stack mode: estimated native stack (bytes) a thread's frames may
/// use before calls move to a fresh stack and jumps out of a function unwind
/// to the dispatcher. JavaScriptCore gives each JSPI stack about 400 KB; the
/// rest is left for the runtime's own frames below the guest's.
pub const STACK_LIMIT: i32 = 160 << 10;

pub fn reg_offset(r: u8) -> u32 {
    REG_EAX + 4 * r as u32
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Flag {
    CF = 0,
    PF = 1,
    AF = 2,
    ZF = 3,
    SF = 4,
    OF = 5,
    DF = 6,
}

pub const ALL_FLAGS: [Flag; 7] = [Flag::CF, Flag::PF, Flag::AF, Flag::ZF, Flag::SF, Flag::OF, Flag::DF];

impl Flag {
    pub fn offset(self) -> u32 {
        FLAG_BASE + 4 * self as u32
    }
    /// Bit position in EFLAGS.
    pub fn bit(self) -> u32 {
        match self {
            Flag::CF => 0,
            Flag::PF => 2,
            Flag::AF => 4,
            Flag::ZF => 6,
            Flag::SF => 7,
            Flag::OF => 11,
            Flag::DF => 10,
        }
    }
}

/// Imports every generated module receives (module "rt").
pub mod imports {
    /// memory: the runtime's linear memory (guest memory lives at guest_base).
    pub const MEMORY: &str = "memory";
    /// table: funcref table holding every compiled function.
    pub const TABLE: &str = "table";
    /// lookup(addr) -> table index of the compiled function for a guest address (compiles on miss).
    pub const LOOKUP: &str = "lookup";
    /// helper(cpu, id, a, b) -> i32: rare operations implemented by the runtime (cpuid, rdtsc, fpu transcendental, ...).
    pub const HELPER: &str = "helper";
    /// yield_(cpu): called when the instruction budget runs out; may suspend the thread (JSPI).
    pub const YIELD: &str = "yield_";
}

/// Ids for the "helper" import.
pub mod helper {
    pub const CPUID: i32 = 1;
    pub const RDTSC: i32 = 2;
    pub const FSIN: i32 = 3;
    pub const FCOS: i32 = 4;
    pub const FPATAN: i32 = 5;
    pub const FYL2X: i32 = 6;
    pub const F2XM1: i32 = 7;
    pub const FPTAN: i32 = 8;
    pub const FPREM: i32 = 9;
    pub const FSCALE: i32 = 10;
    pub const DIV_ERROR: i32 = 11;
    pub const UNIMPLEMENTED: i32 = 12;
    pub const INT: i32 = 13;
    pub const FXTRACT: i32 = 14;
    pub const FYL2XP1: i32 = 15;
    pub const FPREM1: i32 = 16;
    pub const FSINCOS: i32 = 17;
    pub const FNSAVE: i32 = 18;
    pub const FRSTOR: i32 = 19;
    pub const FNSTENV: i32 = 20;
    pub const FLDENV: i32 = 21;
    pub const FBLD: i32 = 22;
    pub const FBSTP: i32 = 23;
    /// debug tracing: a = block address
    pub const TRACE: i32 = 24;
    /// self-modifying code: a = written address (or range start), b = range end (0 = single store);
    /// returns 1 if translations were invalidated
    pub const SMC: i32 = 25;
    /// tier-up request: a = function entry (its hot counter reached zero)
    pub const TIER_UP: i32 = 26;
}

/// Special next-eip values returned by generated code.
pub const EXIT_UNIMPLEMENTED: u32 = 0xFFFF_FFF0;

/// Results of the "host" import used by API thunks.
pub const HOST_BLOCK: u32 = 0xFFFF_FFFF;
pub const HOST_CALLBACK: u32 = 0xFFFF_FFFE;
/// Set in the id passed to "host" when an API call resumes after a wait or a callback.
pub const HOST_RESUME: u32 = 0x8000_0000;
/// Additionally set when the resume follows a guest callback (CALLBACK_RET reached).
pub const HOST_RESUME_CALLBACK: u32 = 0x4000_0000;
/// Guest return address pushed by the runtime before calling guest callbacks.
pub const CALLBACK_RET: u32 = 0x3FFF_FFF0;
/// Guest return address of a thread's start routine; returning there ends the thread.
pub const THREAD_EXIT: u32 = 0x3FFF_FFE0;
/// Returned by ExitProcess and fatal errors: every frame unwinds to the dispatcher.
pub const PROCESS_EXIT: u32 = 0x3FFF_FFD0;

pub fn is_stop_address(a: u32) -> bool {
    a == THREAD_EXIT || a == PROCESS_EXIT || a == EXIT_UNIMPLEMENTED
}
