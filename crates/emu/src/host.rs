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
}
