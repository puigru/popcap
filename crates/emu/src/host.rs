//! Services the embedding provides.

pub trait Host {
    /// Instantiate a generated module and put its export "f" into the shared
    /// function table; returns the table index.
    fn install_function(&mut self, wasm: &[u8]) -> Result<u32, String>;
    /// Instantiate a thunk module and install exports "t<id>"; returns their indexes.
    fn install_thunks(&mut self, wasm: &[u8], ids: &[u32]) -> Result<Vec<u32>, String>;
    /// Milliseconds since an arbitrary epoch (monotonic, sub-millisecond precision).
    fn now_ms(&self) -> f64;
    /// Wall clock: milliseconds since the Unix epoch.
    fn unix_ms(&self) -> f64;
    fn log(&self, msg: &str);
    /// A new frame is ready (see gfx::Frame).
    fn present(&mut self, frame: &crate::gfx::Frame);
    /// Persist a file written by the game (save games, settings).
    fn persist(&mut self, path: &str, data: &[u8]);
    /// Tier 2: compile LLVM IR for the function at table index "idx" in the
    /// background; the embedding later calls Emu::install_tier2.  "ld_args"
    /// are extra wasm-ld arguments (the module's private data/stack region).
    /// Returns false when no compiler is available.
    fn tier2_compile(&mut self, _addr: u32, _idx: u32, _llvm_ir: &str, _ld_args: &[String]) -> bool {
        false
    }
    /// Instantiate a tier-2 module (wasm-ld output: imports "env".memory and
    /// "env".__indirect_function_table) and put its export "f" at table index "idx".
    fn replace_function(&mut self, _wasm: &[u8], _idx: u32) -> Result<(), String> {
        Err("tier 2 not supported by this host".into())
    }
}
