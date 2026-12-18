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
pub mod ir;
pub mod lift;
pub mod llvm;
pub mod opt;
pub mod wasm;

pub use abi::*;
pub use cfg::{discover, CodeSource, FunctionCfg};
pub use ir::Function;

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
}

impl Default for Options {
    fn default() -> Self {
        Options { guest_base: 0, max_blocks: 4096, trace_blocks: false, flag_return: false, smc_bitmap: None }
    }
}

/// Lift and optimize the function starting at "entry".
pub fn translate(src: &dyn CodeSource, entry: u32, opts: &Options) -> Result<Function, String> {
    let cfg = discover(src, entry, opts.max_blocks)?;
    let mut f = lift::lift_function(&cfg, opts.smc_bitmap.is_some())?;
    f.flag_return = opts.flag_return;
    opt::optimize(&mut f);
    Ok(f)
}

/// Translate and emit a tier-1 WebAssembly module exporting "f".
pub fn compile_wasm(src: &dyn CodeSource, entry: u32, opts: &Options) -> Result<(Vec<u8>, Function), String> {
    let f = translate(src, entry, opts)?;
    let bytes = wasm::emit_module(&f, opts);
    Ok((bytes, f))
}
