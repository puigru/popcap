//! x86jit: recompiles 32-bit x86 functions to WebAssembly.
//!
//! Pipeline (per guest function, RPCS3-style):
//!   decode (iced-x86) -> CFG discovery -> lift to IR -> optimize -> backend
//!
//! * [ir] is a small register-transfer IR; every x86 semantic is written once
//!   in [lift] and shared by both backends.
//! * [opt] removes dead values; because every flag is an explicit IR value,
//!   flag computations nobody reads disappear (the main win for x86 code).
//! * [wasm] emits a WebAssembly module directly (tier 1, used at first execution).
//! * [llvm] emits LLVM IR for clang -O2 (tier 2, compiled in the background).
//!
//! Calling convention of generated functions: "(param cpu i32) (result i32)".
//! The result is the guest address to continue at: a "ret" returns the popped
//! return address, and callers check it against the address they pushed.

pub mod abi;
pub mod cfg;
pub mod inline;
pub mod ir;
pub mod lift;
pub mod llvm;
pub mod opt;
pub mod wasm;

pub use abi::*;
pub use cfg::{discover, CodeSource, FunctionCfg};
pub use ir::Function;

/// Hash of this crate's sources (build.rs): cached translations carry it.
pub const SOURCE_HASH: &str = env!("X86JIT_SOURCE_HASH");

/// 64-bit FNV-1a, continued from "h" (start with [HASH_SEED]).
pub fn hash_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}
pub const HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// A code source that records which guest bytes a translation read: the
/// translation depends on exactly these (its blocks, jump tables, inlined
/// callees, the entries of callees checked for flag reads), so a cached copy
/// is valid while they are unchanged.
pub struct RecordingSource<'a> {
    pub inner: &'a dyn CodeSource,
    reads: std::cell::RefCell<Vec<(u32, u32)>>,
}

impl<'a> RecordingSource<'a> {
    pub fn new(inner: &'a dyn CodeSource) -> Self {
        RecordingSource { inner, reads: Default::default() }
    }
    /// The bytes read, as sorted, merged [start, end) ranges.
    pub fn ranges(&self) -> Vec<(u32, u32)> {
        let mut r = self.reads.borrow().clone();
        r.sort_unstable();
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(r.len());
        for (s, e) in r {
            match out.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => out.push((s, e)),
            }
        }
        out
    }
}

impl CodeSource for RecordingSource<'_> {
    fn read(&self, addr: u32, buf: &mut [u8]) -> usize {
        let n = self.inner.read(addr, buf);
        if n > 0 {
            self.reads.borrow_mut().push((addr, addr.saturating_add(n as u32)));
        }
        n
    }
    fn is_code(&self, addr: u32) -> bool {
        self.inner.is_code(addr)
    }
    fn region(&self, addr: u32) -> u32 {
        self.inner.region(addr)
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Offset added to every guest address to reach the host linear memory.
    pub guest_base: u32,
    /// Base address of the code lookup table (see [abi]).
    pub max_blocks: usize,
    /// Debug: call helper TRACE(block address) at the start of every block.
    pub trace_blocks: bool,
    /// The function returns results in the flags: store them at "ret".
    pub flag_return: bool,
    /// Self-modifying-code checks: host address of the per-page "has translated code" bitmap.
    pub smc_bitmap: Option<u32>,
    /// Host address of the runtime's lookup cache (see wasm::lookup_cache_slot):
    /// indirect transfers probe it inline before calling "lookup".
    pub lookup_cache: Option<u32>,
    /// Debug: skip the IR optimizer (dead flag/register elimination).
    pub no_opt: bool,
    /// Host address of this function's hot counter: decremented at entry and
    /// on loop back edges; reaching zero calls helper TIER_UP(entry) once.
    pub tier_counter: Option<u32>,
    /// Inline small leaf functions at direct call sites (see [inline]).
    /// Not used together with self-modifying-code checks.
    pub inline: bool,
    /// Leave a function by tail call (return_call_indirect). Off: bounded-stack
    /// mode for JavaScriptCore, which crashes on tail calls into other module
    /// instances and gives JSPI stacks about 400 KB. Jumps out of a function
    /// then call and return, calls account their frames in CPU_STACK, and past
    /// abi::STACK_LIMIT calls hop to a fresh stack and jumps unwind.
    pub tail_calls: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            guest_base: 0,
            max_blocks: 4096,
            trace_blocks: false,
            flag_return: false,
            smc_bitmap: None,
            lookup_cache: None,
            no_opt: false,
            tier_counter: None,
            inline: true,
            tail_calls: true,
        }
    }
}

/// Lift and optimize the function starting at "entry".
pub fn translate(src: &dyn CodeSource, entry: u32, opts: &Options) -> Result<Function, String> {
    let cfg = discover(src, entry, opts.max_blocks)?;
    let mut f = lift::lift_function(&cfg, opts.smc_bitmap.is_some())?;
    f.flag_return = opts.flag_return;
    for b in f.blocks.values() {
        if let ir::Term::Call { target: ir::CallTarget::Direct(t), .. } = b.term {
            if src.is_code(t) && cfg::reads_flags_at_entry(src, t) {
                f.flag_entry_calls.insert(t);
            }
        }
    }
    if opts.inline && opts.smc_bitmap.is_none() {
        f.inlined_ranges = inline::inline_leaf_calls(&mut f, src);
    }
    if !opts.no_opt {
        opt::optimize(&mut f);
    }
    Ok(f)
}

/// Translate and emit a tier-1 WebAssembly module exporting "f".
pub fn compile_wasm(src: &dyn CodeSource, entry: u32, opts: &Options) -> Result<(Vec<u8>, Function), String> {
    let f = translate(src, entry, opts)?;
    let bytes = wasm::emit_module(&f, opts);
    Ok((bytes, f))
}

/// Debug: the instruction forms (iced "Code" names) of the function at "entry".
pub fn instruction_forms(src: &dyn CodeSource, entry: u32, max_blocks: usize) -> Vec<String> {
    match discover(src, entry, max_blocks) {
        Ok(cfg) => cfg.insns.values().map(|i| format!("{:?}", i.code())).collect(),
        Err(_) => Vec::new(),
    }
}
