//! Services the embedding provides.

pub trait Host {
    /// Instantiate a generated module and put its export "f" into the shared
    /// function table; returns the table index.
    fn install_function(&mut self, wasm: &[u8]) -> Result<u32, String>;
    /// Instantiate a thunk module and install exports "t<id>"; returns their indexes.
    fn install_thunks(&mut self, wasm: &[u8], ids: &[u32]) -> Result<Vec<u32>, String>;
    /// Milliseconds since an arbitrary epoch (monotonic, sub-millisecond precision).
    fn now_ms(&self) -> f64;
    /// The clock as a guest's polling call reads it (GetTickCount,
    /// QueryPerformanceCounter, timeGetTime, clock, rdtsc).  A virtual clock
    /// advances a little on each read, so busy-wait loops on these see time pass.
    fn poll_ms(&self) -> f64 {
        self.now_ms()
    }
    /// Wall clock: milliseconds since the Unix epoch.
    fn unix_ms(&self) -> f64;
    fn log(&self, msg: &str);
    /// A new frame is ready (see gfx::Frame).
    fn present(&mut self, frame: &crate::gfx::Frame);
    /// Persist a file written by the game (save games, settings).
    fn persist(&mut self, path: &str, data: &[u8]);
    /// Tier 2: compile LLVM IR for the function at table index "idx" in the
    /// background (or find the module in a cache); the embedding later calls
    /// Emu::install_tier2. Returns false when no compiler is available.
    fn tier2_compile(&mut self, _addr: u32, _idx: u32, _key: &str, _llvm_ir: &str) -> bool {
        false
    }
    /// A tier-2 module compiled in an earlier session, by cache key (see
    /// x86jit::llvm::module_key), if the host has it at hand right now.
    fn tier2_lookup(&mut self, _key: &str) -> Option<Vec<u8>> {
        None
    }
    /// Tier-1 code cache (translations from earlier sessions, see
    /// Emu::compile): the entry stored under "key", if at hand right now.
    fn code_cache_get(&mut self, _key: &str) -> Option<Vec<u8>> {
        None
    }
    /// Keep a tier-1 code cache entry for later sessions.
    fn code_cache_put(&mut self, _key: &str, _data: &[u8]) {}
    /// Instantiate a tier-2 module like replace_function, but into a new table slot.
    fn install_tier2_function(&mut self, _wasm: &[u8], _memory_base: u32, _stack_top: u32) -> Result<u32, String> {
        Err("tier 2 not supported by this host".into())
    }
    /// Instantiate a tier-2 module (wasm-ld PIE output, see x86jit::llvm::wasm_ld_args)
    /// with its data at "memory_base" and its stack below "stack_top", then put
    /// its export "x86_*" at table index "idx".
    fn replace_function(&mut self, _wasm: &[u8], _idx: u32, _memory_base: u32, _stack_top: u32) -> Result<(), String> {
        Err("tier 2 not supported by this host".into())
    }

    // ---- GPU Direct3D (see gpu.rs). Textures are RGBA8, top row first; they
    // serve as Direct3D textures and render targets. Pointers are host
    // linear-memory addresses. A host without a GPU keeps the defaults and
    // Direct3D is rasterized on the CPU.

    /// Whether Direct3D runs on the host's GPU.
    fn gpu_available(&self) -> bool {
        false
    }
    /// A new w x h texture; returns its id (non-zero).
    fn gpu_create(&mut self, _w: u32, _h: u32) -> u32 {
        0
    }
    fn gpu_destroy(&mut self, _id: u32) {}
    /// Replace a texture's pixels with w x h RGBA8 pixels at "rgba".
    fn gpu_upload(&mut self, _id: u32, _w: u32, _h: u32, _rgba: u32) {}
    /// Copy a texture's pixels to w x h RGBA8 pixels at "rgba".
    fn gpu_read(&mut self, _id: u32, _w: u32, _h: u32, _rgba: u32) {}
    /// Draw "n" vertices (a triangle list of gpu::VERTEX_FLOATS floats each at
    /// "verts") into texture "target", sampling texture "tex" (0: none), with
    /// the gpu::state words at "state".
    fn gpu_draw(&mut self, _target: u32, _tex: u32, _state: u32, _verts: u32, _n: u32) {}
    /// Fill "n" rectangles (x0, y0, x1, y1 as i32 at "rects") of a texture
    /// with an ARGB colour; the alpha channel only if "alpha".
    fn gpu_clear(&mut self, _target: u32, _rects: u32, _n: u32, _argb: u32, _alpha: bool) {}
    /// Show the w x h region at (x, y) of a texture as the next frame.
    fn gpu_present(&mut self, _id: u32, _x: u32, _y: u32, _w: u32, _h: u32) {}
}
