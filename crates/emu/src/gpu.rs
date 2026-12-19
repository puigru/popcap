//! Direct3D on the host's GPU: where a DirectDraw surface's pixels are current.
//!
//! A surface's pixels live in guest memory, which is what Lock, GetDC and
//! DirectDraw blits see, and, once Direct3D uses the surface, also in a host
//! texture (RGBA8, top row first). "cpu_valid" and "gpu_valid" say which
//! copies are current. Drawing with Direct3D makes the texture current and the
//! guest copy stale; CPU access reads the texture back first and, when it
//! writes, makes the texture stale. Frames rendered on the GPU are presented
//! from the texture without a read-back.

use crate::d3d::fast::{lut, pack16};
use crate::gfx::PixFmt;
use crate::process::Emu;

/// Floats per vertex in gpu_draw: x, y, z, rhw, u, v, r, g, b, a.
pub const VERTEX_FLOATS: usize = 10;

/// Words of the draw state passed to gpu_draw.
pub mod state {
    pub const TARGET_W: usize = 0;
    pub const TARGET_H: usize = 1;
    pub const FLAGS: usize = 2;
    pub const SRC_BLEND: usize = 3;
    pub const DST_BLEND: usize = 4;
    pub const ALPHA_FUNC: usize = 5;
    pub const ALPHA_REF: usize = 6;
    pub const COLOR_OP: usize = 7;
    pub const COLOR_ARG1: usize = 8;
    pub const COLOR_ARG2: usize = 9;
    pub const ALPHA_OP: usize = 10;
    pub const ALPHA_ARG1: usize = 11;
    pub const ALPHA_ARG2: usize = 12;
    /// colour key range as RGB (0xRRGGBB, as the texture's texels convert)
    pub const KEY_LO: usize = 13;
    pub const KEY_HI: usize = 14;
    pub const TEX_W: usize = 15;
    pub const TEX_H: usize = 16;
    /// scissor rectangle: pixels x0..x1, y0..y1 (exclusive ends)
    pub const CLIP_X0: usize = 17;
    pub const CLIP_Y0: usize = 18;
    pub const CLIP_X1: usize = 19;
    pub const CLIP_Y1: usize = 20;
    /// texture factor (ARGB)
    pub const TFACTOR: usize = 21;
    /// mirrored addressing: bit 0 for u, bit 1 for v
    pub const MIRROR: usize = 22;
    pub const WORDS: usize = 23;

    pub const F_BLEND: u32 = 1;
    pub const F_ALPHA_TEST: u32 = 2;
    pub const F_LINEAR: u32 = 4;
    pub const F_CLAMP_U: u32 = 8;
    pub const F_CLAMP_V: u32 = 16;
    /// keyed texels read as transparent black
    pub const F_KEYED: u32 = 32;
    /// a transparent point-sampled texel drops the pixel
    pub const F_KILL: u32 = 64;
    /// flat shading: the diffuse colour of each triangle's first vertex
    pub const F_FLAT: u32 = 128;
    pub const F_TEXTURE: u32 = 256;
    /// the target keeps alpha (otherwise it stays opaque)
    pub const F_TARGET_ALPHA: u32 = 512;
}

/// GPU copy of a surface.
#[derive(Clone, Copy, Debug)]
pub struct GpuSurf {
    /// host texture (0: none yet)
    pub id: u32,
    pub cpu_valid: bool,
    pub gpu_valid: bool,
}

impl Default for GpuSurf {
    fn default() -> Self {
        GpuSurf { id: 0, cpu_valid: true, gpu_valid: false }
    }
}

/// Whether Direct3D can render on the host's GPU.
pub fn enabled(e: &Emu) -> bool {
    e.host.gpu_available() && !e.trace_api.contains("nogpu")
}

/// ARGB8888 of a surface pixel value (16-bit formats through lookup tables).
pub fn to_argb(bpp: u32, fmt: PixFmt, raw: u32) -> u32 {
    if bpp == 4 {
        if fmt == PixFmt::Argb8888 { raw } else { raw | 0xFF00_0000 }
    } else {
        lut(fmt)[(raw & 0xFFFF) as usize]
    }
}

/// Guest memory of surface "obj" is current (the texture is read back if needed).
pub fn need_cpu(e: &mut Emu, obj: u32, why: &str) {
    crate::gfx::settle_view(e, obj);
    let Some(s) = e.dd.surfaces.get(&obj).cloned() else { return };
    if s.gpu.cpu_valid {
        return;
    }
    if e.trace_api.contains("gpusync") {
        e.log(&format!("gpu: read back {obj:#x} ({}x{}) for {why}", s.width, s.height));
    }
    let (w, h) = (s.width, s.height);
    let mut buf = std::mem::take(&mut e.dd.gpu_buf);
    buf.resize((w * h * 4) as usize, 0);
    e.host.gpu_read(s.gpu.id, w, h, buf.as_ptr() as usize as u32);
    let mem = e.g.slice_mut(s.bits, (s.pitch * h) as usize);
    for y in 0..h as usize {
        let src = &buf[y * w as usize * 4..(y + 1) * w as usize * 4];
        let row = &mut mem[y * s.pitch as usize..];
        if s.bpp == 4 {
            for (x, p) in src.chunks_exact(4).enumerate() {
                let a = if s.fmt == PixFmt::Argb8888 { p[3] } else { 0xFF };
                row[x * 4..x * 4 + 4].copy_from_slice(&[p[2], p[1], p[0], a]);
            }
        } else {
            for (x, p) in src.chunks_exact(4).enumerate() {
                let argb = (p[3] as u32) << 24 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32;
                row[x * 2..x * 2 + 2].copy_from_slice(&pack16(s.fmt, argb).to_le_bytes());
            }
        }
    }
    e.dd.gpu_buf = buf;
    if let Some(s) = e.dd.surfaces.get_mut(&obj) {
        s.gpu.cpu_valid = true;
    }
}

/// The CPU is about to change the surface's pixels: the texture goes stale.
pub fn cpu_write(e: &mut Emu, obj: u32, why: &str) {
    need_cpu(e, obj, why);
    if let Some(s) = e.dd.surfaces.get_mut(&obj) {
        s.gpu.gpu_valid = false;
    }
}

/// The surface's texture is current (created and uploaded if needed); its
/// id, or 0 when the host could not create one.
pub fn need_gpu(e: &mut Emu, obj: u32) -> u32 {
    crate::gfx::settle_view(e, obj);
    let Some(s) = e.dd.surfaces.get(&obj).cloned() else { return 0 };
    if s.gpu.gpu_valid && s.gpu.id != 0 {
        return s.gpu.id;
    }
    let id = if s.gpu.id != 0 { s.gpu.id } else { e.host.gpu_create(s.width, s.height) };
    if id == 0 {
        return 0;
    }
    if e.trace_api.contains("gpusync") {
        e.log(&format!("gpu: upload {obj:#x} ({}x{})", s.width, s.height));
    }
    let (w, h) = (s.width, s.height);
    let mut buf = std::mem::take(&mut e.dd.gpu_buf);
    buf.resize((w * h * 4) as usize, 0);
    let mem = e.g.slice(s.bits, (s.pitch * h) as usize);
    for y in 0..h as usize {
        let row = &mem[y * s.pitch as usize..];
        let out = &mut buf[y * w as usize * 4..(y + 1) * w as usize * 4];
        for (x, o) in out.chunks_exact_mut(4).enumerate() {
            let raw = if s.bpp == 4 {
                u32::from_le_bytes([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]])
            } else {
                u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) as u32
            };
            let c = to_argb(s.bpp, s.fmt, raw);
            o.copy_from_slice(&[(c >> 16) as u8, (c >> 8) as u8, c as u8, (c >> 24) as u8]);
        }
    }
    e.host.gpu_upload(id, w, h, buf.as_ptr() as usize as u32);
    e.dd.gpu_buf = buf;
    if let Some(s) = e.dd.surfaces.get_mut(&obj) {
        s.gpu = GpuSurf { id, cpu_valid: s.gpu.cpu_valid, gpu_valid: true };
    }
    id
}

/// Direct3D is about to draw into the surface: the guest copy goes stale.
/// Returns the texture id (0: no GPU copy, draw on the CPU).
pub fn gpu_write(e: &mut Emu, obj: u32) -> u32 {
    let id = need_gpu(e, obj);
    if id != 0 {
        if let Some(s) = e.dd.surfaces.get_mut(&obj) {
            s.gpu.cpu_valid = false;
        }
    }
    id
}

/// The surface is gone: free its texture.
pub fn release(e: &mut Emu, gpu: GpuSurf) {
    if gpu.id != 0 {
        e.host.gpu_destroy(gpu.id);
    }
}

