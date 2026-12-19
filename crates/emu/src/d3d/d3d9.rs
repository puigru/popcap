//! Direct3D 9 (fixed function) on top of the Direct3D 7 renderer.
//!
//! d3d9.dll exists so games whose 3D renderer needs Direct3D 8 or 9 (Zuma's
//! Revenge, Bejeweled 3, Bejeweled Twist) can turn 3D on, and with it their
//! hi-res modes. Surfaces, textures and the back buffer are DirectDraw
//! surfaces of the emulator, so the same rasterizer (or the GPU path), clear
//! and present serve both APIs; a Direct3D 9 device is a Direct3D 7 device
//! (same render/texture-stage state numbering) plus what version 9 moved
//! elsewhere: sampler states, FVF and stream state, index buffers and
//! primitive counts instead of vertex counts.

use std::collections::HashMap;

use super::{clear, default_device, layout, read_matrix, Device, D3D_OK};
use crate::api::{Args, Ret};
use crate::gfx::{new_object, vtable_in, Method, PixFmt, Surface};
use crate::process::Emu;

const D3DERR_INVALIDCALL: u32 = 0x8876_086C;
const D3DERR_NOTAVAILABLE: u32 = 0x8876_086A;
const E_NOINTERFACE: u32 = 0x8000_4002;
const DLL: &str = "D3D9.DLL";

// D3DFORMAT
const FMT_A8R8G8B8: u32 = 21;
const FMT_X8R8G8B8: u32 = 22;
const FMT_R5G6B5: u32 = 23;
const FMT_X1R5G5B5: u32 = 24;
const FMT_A1R5G5B5: u32 = 25;
const FMT_A4R4G4B4: u32 = 26;
const FMT_D16: u32 = 80;
const FMT_D24S8: u32 = 75;
const FMT_D24X8: u32 = 77;
const FMT_D32: u32 = 71;
const FMT_INDEX16: u32 = 101;
const FMT_INDEX32: u32 = 102;

/// Display modes offered by EnumAdapterModes (both 32- and 16-bit).
const MODES: [(u32, u32); 10] =
    [(640, 480), (800, 600), (1024, 768), (1280, 720), (1280, 800), (1280, 960), (1280, 1024), (1600, 1200), (1920, 1080), (1920, 1200)];

/// Bytes per pixel and layout of a colour or depth format.
fn pixel_format(fmt: u32) -> Option<(u32, PixFmt)> {
    Some(match fmt {
        FMT_A8R8G8B8 => (4, PixFmt::Argb8888),
        FMT_X8R8G8B8 => (4, PixFmt::Native),
        FMT_R5G6B5 => (2, PixFmt::Native),
        FMT_X1R5G5B5 => (2, PixFmt::Xrgb1555),
        FMT_A1R5G5B5 => (2, PixFmt::Argb1555),
        FMT_A4R4G4B4 => (2, PixFmt::Argb4444),
        FMT_D16 | FMT_D24S8 | FMT_D24X8 | FMT_D32 => (2, PixFmt::Z16),
        _ => return None,
    })
}

/// What Direct3D 9 knows about a surface beyond the DirectDraw surface.
#[derive(Clone, Copy, Default)]
pub struct SurfInfo {
    pub format: u32,
    pub usage: u32,
    pub pool: u32,
    /// the texture this surface is a level of (0: none)
    pub container: u32,
}

#[derive(Clone, Default)]
pub struct Buffer {
    pub bits: u32,
    pub size: u32,
    pub usage: u32,
    pub pool: u32,
    /// FVF (vertex buffers) or index format (index buffers)
    pub format: u32,
}

#[derive(Clone, Default)]
pub struct Dev9 {
    pub d3d: u32,
    pub hwnd: u32,
    pub params: [u32; 14],
    pub backbuffer: u32,
    /// the bound depth buffer, and the automatic one the device made
    pub depth: u32,
    pub auto_depth: u32,
    pub fvf: u32,
    /// stream 0: vertex buffer, offset, stride
    pub stream: (u32, u32, u32),
    pub indices: u32,
    pub samplers: [[u32; 14]; 8],
    pub scissor: [u32; 4],
    /// textures bound with SetTexture (the device holds a reference to each)
    pub textures: [u32; 8],
    /// the vertex declaration in use (one made from the FVF after SetFVF)
    pub decl: u32,
}

#[derive(Default)]
pub struct State {
    pub devices: HashMap<u32, Dev9>,
    pub surfaces: HashMap<u32, SurfInfo>,
    /// texture object -> its level surfaces
    pub textures: HashMap<u32, Vec<u32>>,
    pub buffers: HashMap<u32, Buffer>,
    pub swapchains: HashMap<u32, u32>,
    /// reference counts of textures, buffers and declarations (surfaces count
    /// in their DirectDraw surface; texture levels count in their texture)
    pub refs: HashMap<u32, u32>,
    pub decls: HashMap<u32, Decl>,
}

/// A vertex declaration: its elements (stream 0) and the FVF with the same
/// contents, with each element's offset in that FVF's own vertex layout.
#[derive(Clone, Default)]
pub struct Decl {
    /// D3DVERTEXELEMENT9 words as given (to hand back in GetDeclaration)
    pub raw: Vec<[u8; 8]>,
    pub fvf: u32,
    /// (source offset, size, offset in the FVF layout)
    pub moves: Vec<(u32, u32, u32)>,
    /// true when the elements already sit where the FVF puts them
    pub natural: bool,
}

fn invalid(e: &mut Emu, a: &Args) -> Ret {
    let ret = e.g.u32(a.esp);
    e.log(&format!("Direct3D 9: unimplemented method called from {ret:#x}"));
    Ret::V(D3DERR_INVALIDCALL)
}
fn ok(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(D3D_OK)
}
fn one(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(1)
}
fn zero(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(0)
}

/// QueryInterface: every object answers for itself (the games ask only for
/// the interface they hold).
fn query(e: &mut Emu, a: &Args) -> Ret {
    if a.get(2) == 0 {
        return Ret::V(E_NOINTERFACE);
    }
    e.g.w32(a.get(2), a.get(0));
    Ret::V(D3D_OK)
}

// ---------------------------------------------------------------- IDirect3D9 -

pub fn direct3d_create9(e: &mut Emu, a: &Args) -> Ret {
    let vt = d3d9_vtable(e);
    let o = new_object(e, vt, 16);
    e.log(&format!("Direct3DCreate9(sdk {}) -> {o:#x}", a.get(0)));
    Ret::V(o)
}

fn write_mode(e: &Emu, p: u32, w: u32, h: u32, fmt: u32) {
    e.g.w32(p, w);
    e.g.w32(p + 4, h);
    e.g.w32(p + 8, 60);
    e.g.w32(p + 12, fmt);
}

fn desktop(e: &Emu) -> (u32, u32, u32) {
    if e.dd.fullscreen && e.dd.mode.0 != 0 {
        (e.dd.mode.0, e.dd.mode.1, if e.dd.mode.2 == 16 { FMT_R5G6B5 } else { FMT_X8R8G8B8 })
    } else {
        (crate::api::user32::SCREEN_W, crate::api::user32::SCREEN_H, FMT_X8R8G8B8)
    }
}

/// D3DADAPTER_IDENTIFIER9: the same adapter DirectDraw's GetDeviceIdentifier
/// reports (see there): a card of the era when Direct3D runs on the GPU, and
/// one games do not pick for 3D when it would be rasterized in software.
fn write_identifier(e: &Emu, p: u32) {
    e.g.fill(p, 1100, 0);
    e.g.put_cstr(p + 1024, "\\\\.\\DISPLAY1", 32);
    if !crate::gpu::enabled(e) && !e.trace_api.contains("gpuid") {
        e.g.put_cstr(p, "display", 512);
        e.g.put_cstr(p + 512, "WebGPU", 512);
        e.g.w32(p + 1064, 0x10DE);
        e.g.w32(p + 1068, 0x0001);
        return;
    }
    e.g.put_cstr(p, "nv4_disp.dll", 512);
    e.g.put_cstr(p + 512, crate::gfx::ADAPTER_NAME, 512);
    // driver 6.14.10.9371
    e.g.w32(p + 1056, (10 << 16) | 9371);
    e.g.w32(p + 1060, (6 << 16) | 14);
    e.g.w32(p + 1064, 0x10DE);
    e.g.w32(p + 1068, 0x00F3);
    e.g.write(p + 1080, &crate::gfx::ADAPTER_GUID);
    e.g.w32(p + 1096, 1);
}

/// D3DCAPS9 of a fixed-function HAL device that does what the rasterizer does.
fn write_caps(e: &Emu, p: u32) {
    e.g.fill(p, 308, 0);
    let w = |off: u32, v: u32| e.g.w32(p + off, v);
    w(0, 1); // HAL
    w(8, 0x0002_0000); // Caps: READ_SCANLINE
    w(12, 0x2000_0000 | 0x4000_0000); // Caps2: DYNAMICTEXTURES, CANAUTOGENMIPMAP
    w(16, 0x20); // Caps3: COPY_TO_VIDMEM
    w(20, 0x8000_0001); // PresentationIntervals: ONE | IMMEDIATE
    w(28, 0x0001_0000 | 0x0002_0000 | 0x0000_0200 | 0x0010_0000 | 0x0008_0000); // DevCaps: HWTRANSFORMANDLIGHT, DRAWPRIMITIVES2(EX), HWRASTERIZATION, ...
    w(32, 0x2 | 0x10 | 0x20 | 0x40 | 0x100); // PrimitiveMiscCaps: MASKZ, CULLNONE, CULLCW, CULLCCW, COLORWRITEENABLE
    w(36, 0x1 | 0x10 | 0x4000_0000 | 0x0200_0000); // RasterCaps: DITHER, ZTEST, SCISSORTEST, ...
    w(40, 0xFF); // ZCmpCaps: all
    w(44, 0x1FFF); // SrcBlendCaps
    w(48, 0x1FFF); // DestBlendCaps
    w(52, 0xFF); // AlphaCmpCaps
    w(56, 0x8 | 0x200 | 0x4000 | 0x80000); // ShadeCaps: GOURAUD colour/alpha/specular/fog
    w(60, 0x1 | 0x4 | 0x2 | 0x20 | 0x100 | 0x4000); // TextureCaps: PERSPECTIVE, ALPHA, POW2 (conditional), ALPHAPALETTE, NONPOW2CONDITIONAL, MIPMAP
    w(64, 0x0100 | 0x0200 | 0x0001_0000 | 0x0002_0000 | 0x0100_0000 | 0x0200_0000); // TextureFilterCaps: MIN/MAG/MIP point+linear
    w(76, 0x1 | 0x2 | 0x4 | 0x8 | 0x20); // TextureAddressCaps: WRAP MIRROR CLAMP BORDER INDEPENDENTUV
    w(84, 0x2 | 0x4 | 0x8 | 0x10); // LineCaps
    w(88, 4096);
    w(92, 4096);
    w(100, 8192);
    w(104, 8192);
    w(108, 1);
    w(112, 1e10f32.to_bits());
    w(116, (-1e8f32).to_bits());
    w(120, (-1e8f32).to_bits());
    w(124, 1e8f32.to_bits());
    w(128, 1e8f32.to_bits());
    w(140, 0x0008_0000 | 8); // FVFCaps: PSIZE, 8 texture coordinate sets
    w(144, 0x3FF_FFFF); // TextureOpCaps: all
    w(148, 8);
    w(152, 2);
    w(156, 0x8 | 0x10); // VertexProcessingCaps: DIRECTIONALLIGHTS, LOCALVIEWER
    w(160, 8);
    w(176, 1.0f32.to_bits());
    w(180, 0x0010_0000);
    w(184, 0x00FF_FFFF);
    w(188, 1);
    w(192, 255);
    w(196, 0xFFFE_0000); // no vertex shaders
    w(204, 0xFFFF_0000); // no pixel shaders
    w(240, 1);
    w(244, 0x0100 | 0x0200 | 0x0100_0000 | 0x0200_0000); // StretchRectFilterCaps
}

fn d3d9_vtable(e: &mut Emu) -> u32 {
    let m: &[Method] = &[
        ("QueryInterface", 3, query),
        ("AddRef", 1, one),
        ("Release", 1, zero),
        ("RegisterSoftwareDevice", 2, invalid),
        ("GetAdapterCount", 1, one),
        ("GetAdapterIdentifier", 4, |e, a| {
            if a.get(1) != 0 {
                return Ret::V(D3DERR_INVALIDCALL);
            }
            write_identifier(e, a.get(3));
            Ret::V(D3D_OK)
        }),
        ("GetAdapterModeCount", 3, |_, a| Ret::V(if matches!(a.get(2), FMT_X8R8G8B8 | FMT_R5G6B5) { MODES.len() as u32 } else { 0 })),
        // EnumAdapterModes(adapter, format, index, mode)
        ("EnumAdapterModes", 5, |e, a| {
            let Some(&(w, h)) = MODES.get(a.get(3) as usize) else { return Ret::V(D3DERR_INVALIDCALL) };
            write_mode(e, a.get(4), w, h, a.get(2));
            Ret::V(D3D_OK)
        }),
        ("GetAdapterDisplayMode", 3, |e, a| {
            let (w, h, f) = desktop(e);
            write_mode(e, a.get(2), w, h, f);
            Ret::V(D3D_OK)
        }),
        ("CheckDeviceType", 6, ok),
        // CheckDeviceFormat(adapter, type, adapter format, usage, resource type, format)
        ("CheckDeviceFormat", 7, |_, a| Ret::V(if pixel_format(a.get(6)).is_some() { D3D_OK } else { D3DERR_NOTAVAILABLE })),
        ("CheckDeviceMultiSampleType", 7, |e, a| {
            if a.get(6) != 0 {
                e.g.w32(a.get(6), 1);
            }
            Ret::V(if a.get(5) == 0 { D3D_OK } else { D3DERR_NOTAVAILABLE })
        }),
        ("CheckDepthStencilMatch", 6, ok),
        ("CheckDeviceFormatConversion", 5, ok),
        ("GetDeviceCaps", 4, |e, a| {
            write_caps(e, a.get(3));
            Ret::V(D3D_OK)
        }),
        ("GetAdapterMonitor", 2, one),
        // CreateDevice(adapter, type, focus window, behaviour, params, device)
        ("CreateDevice", 7, |e, a| {
            let pp = a.get(5);
            let vt = device9_vtable(e);
            let o = new_object(e, vt, 16);
            let mut d = Dev9 { d3d: a.get(0), hwnd: a.get(3), ..Default::default() };
            if !reset(e, o, &mut d, pp) {
                e.heap.free(o);
                return Ret::V(D3DERR_INVALIDCALL);
            }
            e.d3d.d9.devices.insert(o, d);
            e.g.w32(a.get(6), o);
            Ret::V(D3D_OK)
        }),
    ];
    vtable_in(e, DLL, "IDirect3D9", m)
}


// ------------------------------------------------------- reference counts ---
//
// As in Direct3D: a texture's levels share the texture's count, Get* methods
// add a reference to what they return, and the device holds one on whatever is
// bound to it (render target, depth buffer, textures, streams, indices), so an
// object the game releases after binding it lives on until it is unbound.

/// The object whose count a surface uses (its texture, or itself).
fn counted(e: &Emu, obj: u32) -> u32 {
    e.d3d.d9.surfaces.get(&obj).map(|i| i.container).filter(|&c| c != 0).unwrap_or(obj)
}

pub(crate) fn add_ref(e: &mut Emu, obj: u32) -> u32 {
    if obj == 0 {
        return 0;
    }
    let o = counted(e, obj);
    if let Some(r) = e.d3d.d9.refs.get_mut(&o) {
        *r += 1;
        return *r;
    }
    match e.dd.surfaces.get_mut(&o) {
        Some(s) => {
            s.refs += 1;
            s.refs
        }
        None => 0,
    }
}

pub(crate) fn release(e: &mut Emu, obj: u32) -> u32 {
    if obj == 0 {
        return 0;
    }
    let o = counted(e, obj);
    if let Some(r) = e.d3d.d9.refs.get_mut(&o) {
        *r = r.saturating_sub(1);
        let left = *r;
        if left == 0 {
            e.d3d.d9.refs.remove(&o);
            if let Some(levels) = e.d3d.d9.textures.remove(&o) {
                for l in levels {
                    free_surface(e, l);
                }
                e.heap.free(o);
            } else if let Some(b) = e.d3d.d9.buffers.remove(&o) {
                e.heap.free(b.bits);
                e.heap.free(o);
            } else if e.d3d.d9.decls.remove(&o).is_some() {
                e.heap.free(o);
            }
        }
        return left;
    }
    let Some(s) = e.dd.surfaces.get_mut(&o) else { return 0 };
    s.refs = s.refs.saturating_sub(1);
    let left = s.refs;
    if left == 0 && e.d3d.d9.surfaces.contains_key(&o) {
        free_surface(e, o);
    }
    left
}

/// Bind "new" in place of "old": the device's reference moves.
fn rebind(e: &mut Emu, old: u32, new: u32) {
    if old != new {
        add_ref(e, new);
        release(e, old);
    }
}

// ---------------------------------------------------------------- surfaces ---

/// A new surface (texture level, render target, depth buffer, back buffer).
fn make_surface(e: &mut Emu, w: u32, h: u32, format: u32, usage: u32, pool: u32, container: u32) -> Option<u32> {
    let (bpp, fmt) = pixel_format(format)?;
    if w == 0 || h == 0 || w as u64 * h as u64 * bpp as u64 > 64 << 20 {
        return None;
    }
    let vt = surface9_vtable(e);
    let obj = new_object(e, vt, 16);
    let pitch = (w * bpp).div_ceil(4) * 4;
    let bits = e.alloc(pitch * h);
    // render targets and the back buffer count as video memory (the GPU path keys off this)
    let caps = 0x4000 | 0x0800 | if usage & 1 != 0 { 0x2000 } else { 0x1000 };
    e.dd.surfaces.insert(obj, Surface { obj, width: w, height: h, pitch, bits, caps, refs: 1, bpp, fmt, ..Default::default() });
    e.d3d.d9.surfaces.insert(obj, SurfInfo { format, usage, pool, container });
    Some(obj)
}

fn free_surface(e: &mut Emu, obj: u32) {
    e.d3d.d9.surfaces.remove(&obj);
    if let Some(s) = e.dd.surfaces.remove(&obj) {
        crate::gpu::release(e, s.gpu);
        e.heap.free(s.bits);
        e.heap.free(obj);
    }
    e.d3d.zdata.remove(&obj);
}

/// (Re)create the back buffer and automatic depth buffer from presentation parameters.
fn reset(e: &mut Emu, devobj: u32, d: &mut Dev9, pp: u32) -> bool {
    let mut p = [0u32; 14];
    for (i, v) in p.iter_mut().enumerate() {
        *v = e.g.u32(pp + 4 * i as u32);
    }
    let windowed = p[8] != 0;
    let hwnd = if p[7] != 0 { p[7] } else { d.hwnd };
    let (mut w, mut h) = (p[0], p[1]);
    if w == 0 || h == 0 {
        let win = e.user.windows.get(&hwnd).map(|w| (w.w.max(1) as u32, w.h.max(1) as u32)).unwrap_or((800, 600));
        (w, h) = win;
        e.g.w32(pp, w);
        e.g.w32(pp + 4, h);
    }
    let format = match p[2] {
        0 => desktop(e).2,
        FMT_A8R8G8B8 => FMT_X8R8G8B8,
        f => f,
    };
    if !matches!(format, FMT_X8R8G8B8 | FMT_R5G6B5 | FMT_X1R5G5B5) {
        e.log(&format!("Direct3D 9: back buffer format {format} not supported"));
        return false;
    }
    if d.depth != d.auto_depth {
        release(e, d.depth);
    }
    for old in [d.backbuffer, d.auto_depth] {
        if old != 0 {
            free_surface(e, old);
        }
    }
    let Some(bb) = make_surface(e, w, h, format, 1, 0, 0) else { return false };
    d.depth = if p[9] != 0 { make_surface(e, w, h, FMT_D16, 2, 0, 0).unwrap_or(0) } else { 0 };
    d.auto_depth = d.depth;
    // one reference held by the swap chain (or the automatic depth buffer
    // itself), one for being bound to the device
    for s in [bb, d.depth] {
        if let Some(s) = e.dd.surfaces.get_mut(&s) {
            s.refs = 2;
        }
    }
    e.dd.surfaces.get_mut(&bb).unwrap().zbuf = d.depth;
    d.backbuffer = bb;
    d.hwnd = hwnd;
    d.params = p;
    d.params[0] = w;
    d.params[1] = h;
    d.params[2] = format;
    // the window and mode DirectDraw presents with
    e.dd.hwnd = hwnd;
    e.dd.fullscreen = !windowed;
    if !windowed {
        e.dd.mode = (w, h, if format == FMT_R5G6B5 { 16 } else { 32 });
    }
    let mut dev = default_device(d.d3d, bb, w, h);
    // version 9 defaults that differ from 7
    dev.rs[super::RS_ZENABLE as usize] = (d.depth != 0) as u32;
    e.d3d.devices.insert(devobj, dev);
    d.samplers = [[0; 14]; 8];
    for s in d.samplers.iter_mut() {
        (s[1], s[2], s[3], s[5], s[6]) = (1, 1, 1, 1, 1);
    }
    e.log(&format!("Direct3D 9: device {devobj:#x} {w}x{h} format {format} {} (depth {:#x})", if windowed { "windowed" } else { "fullscreen" }, d.depth));
    true
}

fn surface_info(e: &Emu, obj: u32) -> Option<(Surface, SurfInfo)> {
    Some((e.dd.surfaces.get(&obj)?.clone(), *e.d3d.d9.surfaces.get(&obj)?))
}

/// D3DSURFACE_DESC { format, type (D3DRTYPE_SURFACE), usage, pool, multisample type and quality, width, height }
fn write_surface_desc(e: &Emu, p: u32, s: &Surface, i: &SurfInfo) {
    for (k, v) in [i.format, 1, i.usage, i.pool, 0, 0, s.width, s.height].into_iter().enumerate() {
        e.g.w32(p + 4 * k as u32, v);
    }
}

/// LockRect(locked rect, rect, flags) of a surface: D3DLOCKED_RECT { pitch, bits }.
fn lock_surface(e: &mut Emu, obj: u32, out: u32, rect: u32, flags: u32) -> Ret {
    if flags & 0x10 != 0 {
        crate::gpu::need_cpu(e, obj, "LockRect (read only)");
    } else {
        crate::gpu::cpu_write(e, obj, "LockRect");
    }
    let Some(s) = e.dd.surfaces.get(&obj).cloned() else { return Ret::V(D3DERR_INVALIDCALL) };
    let mut bits = s.bits;
    if rect != 0 {
        let (l, t) = (e.g.u32(rect), e.g.u32(rect + 4));
        bits += t * s.pitch + l * s.bpp;
    }
    e.g.w32(out, s.pitch);
    e.g.w32(out + 4, bits);
    Ret::V(D3D_OK)
}

fn rect_or(e: &Emu, p: u32, w: u32, h: u32) -> (i32, i32, i32, i32) {
    if p == 0 {
        (0, 0, w as i32, h as i32)
    } else {
        (e.g.u32(p) as i32, e.g.u32(p + 4) as i32, e.g.u32(p + 8) as i32, e.g.u32(p + 12) as i32)
    }
}

/// Copy (and scale, nearest or bilinear) a rectangle between surfaces of any formats.
fn copy_rect(e: &mut Emu, src: u32, sr: (i32, i32, i32, i32), dst: u32, dr: (i32, i32, i32, i32)) -> bool {
    crate::gpu::need_cpu(e, src, "StretchRect source");
    crate::gpu::cpu_write(e, dst, "StretchRect");
    let (Some(s), Some(d)) = (e.dd.surfaces.get(&src).cloned(), e.dd.surfaces.get(&dst).cloned()) else { return false };
    let (sw, sh) = ((sr.2 - sr.0).max(0), (sr.3 - sr.1).max(0));
    let (dw, dh) = ((dr.2 - dr.0).max(0), (dr.3 - dr.1).max(0));
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return true;
    }
    let smem = e.g.slice(s.bits, (s.pitch * s.height) as usize).to_vec();
    let dmem = e.g.slice_mut(d.bits, (d.pitch * d.height) as usize);
    let same = s.bpp == d.bpp && s.fmt == d.fmt && sw == dw && sh == dh;
    for y in 0..dh {
        let ty = dr.1 + y;
        if ty < 0 || ty >= d.height as i32 {
            continue;
        }
        let sy = sr.1 + y * sh / dh;
        if sy < 0 || sy >= s.height as i32 {
            continue;
        }
        if same && dr.0 >= 0 && sr.0 >= 0 && (dr.0 + dw) as u32 <= d.width && (sr.0 + sw) as u32 <= s.width {
            let so = (sy as u32 * s.pitch + sr.0 as u32 * s.bpp) as usize;
            let doff = (ty as u32 * d.pitch + dr.0 as u32 * d.bpp) as usize;
            let n = (dw as u32 * d.bpp) as usize;
            dmem[doff..doff + n].copy_from_slice(&smem[so..so + n]);
            continue;
        }
        for x in 0..dw {
            let tx = dr.0 + x;
            let sx = sr.0 + x * sw / dw;
            if tx < 0 || tx >= d.width as i32 || sx < 0 || sx >= s.width as i32 {
                continue;
            }
            let c = super::decode(&smem, (sy as u32 * s.pitch + sx as u32 * s.bpp) as usize, s.bpp, s.fmt);
            super::encode(dmem, (ty as u32 * d.pitch + tx as u32 * d.bpp) as usize, d.bpp, d.fmt, c);
        }
    }
    true
}

fn surface9_vtable(e: &mut Emu) -> u32 {
    let m: &[Method] = &[
        ("QueryInterface", 3, query),
        ("AddRef", 1, |e, a| Ret::V(add_ref(e, a.get(0)))),
        ("Release", 1, |e, a| Ret::V(release(e, a.get(0)))),
        ("GetDevice", 2, |e, a| {
            let d = e.d3d.d9.devices.keys().next().copied().unwrap_or(0);
            e.g.w32(a.get(1), d);
            Ret::V(D3D_OK)
        }),
        ("SetPrivateData", 5, ok),
        ("GetPrivateData", 4, invalid),
        ("FreePrivateData", 2, ok),
        ("SetPriority", 2, zero),
        ("GetPriority", 1, zero),
        ("PreLoad", 1, ok),
        ("GetType", 1, one),
        ("GetContainer", 3, |e, a| {
            let c = e.d3d.d9.surfaces.get(&a.get(0)).map_or(0, |i| i.container);
            if c == 0 {
                return Ret::V(E_NOINTERFACE);
            }
            add_ref(e, c);
            e.g.w32(a.get(2), c);
            Ret::V(D3D_OK)
        }),
        ("GetDesc", 2, |e, a| {
            let Some((s, i)) = surface_info(e, a.get(0)) else { return Ret::V(D3DERR_INVALIDCALL) };
            write_surface_desc(e, a.get(1), &s, &i);
            Ret::V(D3D_OK)
        }),
        ("LockRect", 4, |e, a| lock_surface(e, a.get(0), a.get(1), a.get(2), a.get(3))),
        ("UnlockRect", 1, ok),
        ("GetDC", 2, invalid),
        ("ReleaseDC", 2, ok),
    ];
    vtable_in(e, DLL, "IDirect3DSurface9", m)
}

// ---------------------------------------------------------------- textures ---

fn texture9_vtable(e: &mut Emu) -> u32 {
    let m: &[Method] = &[
        ("QueryInterface", 3, query),
        ("AddRef", 1, |e, a| Ret::V(add_ref(e, a.get(0)))),
        ("Release", 1, |e, a| Ret::V(release(e, a.get(0)))),
        ("GetDevice", 2, |e, a| {
            let d = e.d3d.d9.devices.keys().next().copied().unwrap_or(0);
            e.g.w32(a.get(1), d);
            Ret::V(D3D_OK)
        }),
        ("SetPrivateData", 5, ok),
        ("GetPrivateData", 4, invalid),
        ("FreePrivateData", 2, ok),
        ("SetPriority", 2, zero),
        ("GetPriority", 1, zero),
        ("PreLoad", 1, ok),
        ("GetType", 1, |_, _| Ret::V(3)),
        ("SetLOD", 2, zero),
        ("GetLOD", 1, zero),
        ("GetLevelCount", 1, |e, a| Ret::V(e.d3d.d9.textures.get(&a.get(0)).map_or(0, |l| l.len() as u32))),
        ("SetAutoGenFilterType", 2, ok),
        ("GetAutoGenFilterType", 1, |_, _| Ret::V(2)),
        ("GenerateMipSubLevels", 1, ok),
        ("GetLevelDesc", 3, |e, a| {
            let Some(l) = e.d3d.d9.textures.get(&a.get(0)).and_then(|l| l.get(a.get(1) as usize).copied()) else { return Ret::V(D3DERR_INVALIDCALL) };
            let Some((s, i)) = surface_info(e, l) else { return Ret::V(D3DERR_INVALIDCALL) };
            write_surface_desc(e, a.get(2), &s, &i);
            Ret::V(D3D_OK)
        }),
        ("GetSurfaceLevel", 3, |e, a| {
            let Some(l) = e.d3d.d9.textures.get(&a.get(0)).and_then(|l| l.get(a.get(1) as usize).copied()) else { return Ret::V(D3DERR_INVALIDCALL) };
            add_ref(e, l);
            e.g.w32(a.get(2), l);
            Ret::V(D3D_OK)
        }),
        // LockRect(level, locked rect, rect, flags)
        ("LockRect", 5, |e, a| {
            let Some(l) = e.d3d.d9.textures.get(&a.get(0)).and_then(|l| l.get(a.get(1) as usize).copied()) else { return Ret::V(D3DERR_INVALIDCALL) };
            lock_surface(e, l, a.get(2), a.get(3), a.get(4))
        }),
        ("UnlockRect", 2, ok),
        ("AddDirtyRect", 2, ok),
    ];
    vtable_in(e, DLL, "IDirect3DTexture9", m)
}

/// The surface a texture samples from (level 0).
fn texture_surface(e: &Emu, t: u32) -> u32 {
    if t == 0 {
        return 0;
    }
    match e.d3d.d9.textures.get(&t) {
        Some(l) => l.first().copied().unwrap_or(0),
        // a plain surface used as a texture
        None => t,
    }
}

// ----------------------------------------------------------------- buffers ---

fn buffer9_vtable(e: &mut Emu, index: bool) -> u32 {
    let m: &[Method] = &[
        ("QueryInterface", 3, query),
        ("AddRef", 1, |e, a| Ret::V(add_ref(e, a.get(0)))),
        ("Release", 1, |e, a| Ret::V(release(e, a.get(0)))),
        ("GetDevice", 2, |e, a| {
            let d = e.d3d.d9.devices.keys().next().copied().unwrap_or(0);
            e.g.w32(a.get(1), d);
            Ret::V(D3D_OK)
        }),
        ("SetPrivateData", 5, ok),
        ("GetPrivateData", 4, invalid),
        ("FreePrivateData", 2, ok),
        ("SetPriority", 2, zero),
        ("GetPriority", 1, zero),
        ("PreLoad", 1, ok),
        ("GetType", 1, |e, a| Ret::V(if e.d3d.d9.buffers.get(&a.get(0)).is_some_and(|b| b.format >= FMT_INDEX16 && b.format <= FMT_INDEX32) { 7 } else { 6 })),
        // Lock(offset, size, data pointer, flags)
        ("Lock", 5, |e, a| {
            let Some(b) = e.d3d.d9.buffers.get(&a.get(0)) else { return Ret::V(D3DERR_INVALIDCALL) };
            let p = b.bits + a.get(1).min(b.size);
            e.g.w32(a.get(3), p);
            Ret::V(D3D_OK)
        }),
        ("Unlock", 1, ok),
        // GetDesc: D3DVERTEXBUFFER_DESC { format, type, usage, pool, size, fvf } / D3DINDEXBUFFER_DESC { format, type, usage, pool, size }
        ("GetDesc", 2, |e, a| {
            let Some(b) = e.d3d.d9.buffers.get(&a.get(0)).cloned() else { return Ret::V(D3DERR_INVALIDCALL) };
            let ib = b.format >= FMT_INDEX16 && b.format <= FMT_INDEX32;
            let p = a.get(1);
            let words = if ib { vec![b.format, 7, b.usage, b.pool, b.size] } else { vec![100, 6, b.usage, b.pool, b.size, b.format] };
            for (k, v) in words.into_iter().enumerate() {
                e.g.w32(p + 4 * k as u32, v);
            }
            Ret::V(D3D_OK)
        }),
    ];
    vtable_in(e, DLL, if index { "IDirect3DIndexBuffer9" } else { "IDirect3DVertexBuffer9" }, m)
}

fn make_buffer(e: &mut Emu, len: u32, usage: u32, format: u32, pool: u32, index: bool) -> u32 {
    let vt = buffer9_vtable(e, index);
    let o = new_object(e, vt, 16);
    let bits = e.alloc(len.max(4));
    e.d3d.d9.buffers.insert(o, Buffer { bits, size: len, usage, pool, format });
    e.d3d.d9.refs.insert(o, 1);
    o
}


// ------------------------------------------------------------ declarations ---

const DECLTYPE_SIZES: [u32; 5] = [4, 8, 12, 16, 4]; // FLOAT1..4, D3DCOLOR

/// The FVF holding a declaration's elements (positions, colours, texture
/// coordinates), or None for one the fixed-function rasterizer cannot draw.
fn decl_from_elements(raw: Vec<[u8; 8]>) -> Option<Decl> {
    // (usage, index) -> (source offset, type)
    let mut pos = None;
    let mut rhw = false;
    let (mut normal, mut diffuse, mut specular) = (None, None, None);
    let mut tex: Vec<(u8, u32, u8)> = Vec::new();
    for el in &raw {
        let (stream, off, ty, usage, index) = (u16::from_le_bytes([el[0], el[1]]), u16::from_le_bytes([el[2], el[3]]) as u32, el[4], el[6], el[7]);
        if stream != 0 {
            continue;
        }
        match (usage, index) {
            (0, 0) if ty == 2 => pos = Some(off),
            (9, 0) if ty == 3 => {
                pos = Some(off);
                rhw = true;
            }
            (3, 0) if ty == 2 => normal = Some(off),
            (10, 0) if ty == 4 => diffuse = Some(off),
            (10, 1) if ty == 4 => specular = Some(off),
            (5, i) if ty <= 3 => tex.push((i, off, ty)),
            _ => return None,
        }
    }
    let pos = pos?;
    tex.sort_by_key(|t| t.0);
    let mut fvf = if rhw { 0x4 } else { 0x2 };
    let mut moves = vec![(pos, if rhw { 16 } else { 12 }, 0)];
    let mut o = if rhw { 16 } else { 12 };
    if let Some(n) = normal {
        fvf |= 0x10;
        moves.push((n, 12, o));
        o += 12;
    }
    if let Some(d) = diffuse {
        fvf |= 0x40;
        moves.push((d, 4, o));
        o += 4;
    }
    if let Some(s) = specular {
        fvf |= 0x80;
        moves.push((s, 4, o));
        o += 4;
    }
    for (k, &(_, off, ty)) in tex.iter().enumerate() {
        let size = DECLTYPE_SIZES[ty as usize];
        // D3DFVF_TEXCOORDSIZE: 0 = 2 floats, 1 = 3, 2 = 4, 3 = 1
        let code = match ty {
            1 => 0,
            2 => 1,
            3 => 2,
            _ => 3,
        };
        fvf |= code << (16 + 2 * k);
        moves.push((off, size, o));
        o += size;
    }
    fvf |= (tex.len() as u32) << 8;
    let natural = moves.iter().all(|&(s, _, d)| s == d);
    Some(Decl { raw, fvf, moves, natural })
}

/// The declaration equivalent to an FVF (what GetVertexDeclaration returns after SetFVF).
fn elements_of_fvf(fvf: u32) -> Vec<[u8; 8]> {
    let l = layout(fvf);
    let el = |off: u32, ty: u8, usage: u8, index: u8| -> [u8; 8] {
        let o = (off as u16).to_le_bytes();
        [0, 0, o[0], o[1], ty, 0, usage, index]
    };
    let mut v = vec![if l.rhw { el(0, 3, 9, 0) } else { el(0, 2, 0, 0) }];
    if fvf & 0x10 != 0 {
        v.push(el(if l.rhw { 16 } else { 12 }, 2, 3, 0));
    }
    if let Some(d) = l.diffuse {
        v.push(el(d, 4, 10, 0));
    }
    if let Some(s) = l.specular {
        v.push(el(s, 4, 10, 1));
    }
    for (i, &o) in l.tex.iter().enumerate() {
        let ty = match (fvf >> (16 + 2 * i)) & 3 {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 0,
        };
        v.push(el(o, ty, 5, i as u8));
    }
    v
}

fn make_decl(e: &mut Emu, d: Decl) -> u32 {
    let vt = decl9_vtable(e);
    let o = new_object(e, vt, 16);
    e.d3d.d9.decls.insert(o, d);
    e.d3d.d9.refs.insert(o, 1);
    o
}

fn decl9_vtable(e: &mut Emu) -> u32 {
    let m: &[Method] = &[
        ("QueryInterface", 3, query),
        ("AddRef", 1, |e, a| Ret::V(add_ref(e, a.get(0)))),
        ("Release", 1, |e, a| Ret::V(release(e, a.get(0)))),
        ("GetDevice", 2, |e, a| {
            let d = e.d3d.d9.devices.keys().next().copied().unwrap_or(0);
            e.g.w32(a.get(1), d);
            Ret::V(D3D_OK)
        }),
        // GetDeclaration(elements, count): the elements plus the end marker
        ("GetDeclaration", 3, |e, a| {
            let Some(d) = e.d3d.d9.decls.get(&a.get(0)).cloned() else { return Ret::V(D3DERR_INVALIDCALL) };
            let n = d.raw.len() as u32 + 1;
            if a.get(1) != 0 {
                for (i, el) in d.raw.iter().enumerate() {
                    e.g.write(a.get(1) + 8 * i as u32, el);
                }
                e.g.write(a.get(1) + 8 * d.raw.len() as u32, &[0xFF, 0, 0, 0, 17, 0, 0, 0]);
            }
            e.g.w32(a.get(2), n);
            Ret::V(D3D_OK)
        }),
    ];
    vtable_in(e, DLL, "IDirect3DVertexDeclaration9", m)
}

// ------------------------------------------------------------------ device ---

fn dev9<'a>(e: &'a mut Emu, a: &Args) -> Option<&'a mut Dev9> {
    e.d3d.d9.devices.get_mut(&a.get(0))
}
fn dev7<'a>(e: &'a mut Emu, a: &Args) -> Option<&'a mut Device> {
    e.d3d.devices.get_mut(&a.get(0))
}

/// Vertices used by "count" primitives of a kind (1 points, 2 lines, 3 line
/// strip, 4 triangles, 5 strip, 6 fan).
fn vertex_count(kind: u32, count: u32) -> u32 {
    match kind {
        1 => count,
        2 => count * 2,
        3 => count + 1,
        4 => count * 3,
        5 | 6 => count + 2,
        _ => 0,
    }
}

/// Draw "n" vertices at "p" with this stride (repacked when it is not the
/// FVF's own) and optional indices (address, count, 32-bit).
fn draw9(e: &mut Emu, devobj: u32, kind: u32, p: u32, stride: u32, n: u32, indices: Option<(u32, u32, bool)>) -> Ret {
    let Some((fvf, decl)) = e.d3d.d9.devices.get(&devobj).map(|d| (d.fvf, d.decl)) else { return Ret::V(D3DERR_INVALIDCALL) };
    if n == 0 || fvf == 0 {
        return Ret::V(D3D_OK);
    }
    let natural = layout(fvf).stride;
    let mut temps = Vec::new();
    let mut vp = p;
    let moves = e.d3d.d9.decls.get(&decl).filter(|d| !d.natural).map(|d| d.moves.clone());
    if let Some(moves) = moves {
        vp = e.alloc(natural * n);
        temps.push(vp);
        for i in 0..n {
            for &(src, size, dst) in &moves {
                let v = e.g.slice(p + i * stride + src, size as usize).to_vec();
                e.g.write(vp + i * natural + dst, &v);
            }
        }
    } else if stride != natural && stride != 0 {
        vp = e.alloc(natural * n);
        temps.push(vp);
        for i in 0..n {
            let row = e.g.slice(p + i * stride, natural.min(stride) as usize).to_vec();
            e.g.write(vp + i * natural, &row);
        }
    }
    let idx = match indices {
        Some((ip, count, true)) => {
            let t = e.alloc(2 * count.max(1));
            temps.push(t);
            for i in 0..count {
                let v = e.g.u32(ip + 4 * i);
                e.g.w16(t + 2 * i, v.min(0xFFFF) as u16);
            }
            Some((t, count))
        }
        Some((ip, count, false)) => Some((ip, count)),
        None => None,
    };
    let r = super::draw_primitive(e, devobj, kind, fvf, vp, n, idx);
    for t in temps {
        e.heap.free(t);
    }
    r
}

fn device9_vtable(e: &mut Emu) -> u32 {
    let m: &[Method] = &[
        ("QueryInterface", 3, query),
        ("AddRef", 1, one),
        ("Release", 1, zero),
        ("TestCooperativeLevel", 1, ok),
        ("GetAvailableTextureMem", 1, |_, _| Ret::V(256 << 20)),
        ("EvictManagedResources", 1, ok),
        ("GetDirect3D", 2, |e, a| {
            let d = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.d3d);
            e.g.w32(a.get(1), d);
            Ret::V(D3D_OK)
        }),
        ("GetDeviceCaps", 2, |e, a| {
            write_caps(e, a.get(1));
            Ret::V(D3D_OK)
        }),
        ("GetDisplayMode", 3, |e, a| {
            let (w, h, f) = match e.d3d.d9.devices.get(&a.get(0)) {
                Some(d) if d.params[8] == 0 => (d.params[0], d.params[1], d.params[2]),
                _ => desktop(e),
            };
            write_mode(e, a.get(2), w, h, f);
            Ret::V(D3D_OK)
        }),
        // D3DDEVICE_CREATION_PARAMETERS { adapter, type, focus window, behaviour }
        ("GetCreationParameters", 2, |e, a| {
            let hwnd = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.hwnd);
            for (k, v) in [0, 1, hwnd, 0x40].into_iter().enumerate() {
                e.g.w32(a.get(1) + 4 * k as u32, v);
            }
            Ret::V(D3D_OK)
        }),
        ("SetCursorProperties", 4, ok),
        ("SetCursorPosition", 4, ok),
        ("ShowCursor", 2, zero),
        ("CreateAdditionalSwapChain", 3, invalid),
        ("GetSwapChain", 3, |e, a| {
            let vt = swapchain9_vtable(e);
            let dev = a.get(0);
            let sc = match e.d3d.d9.swapchains.iter().find(|(_, &d)| d == dev).map(|(&s, _)| s) {
                Some(s) => s,
                None => {
                    let s = new_object(e, vt, 16);
                    e.d3d.d9.swapchains.insert(s, dev);
                    s
                }
            };
            e.g.w32(a.get(2), sc);
            Ret::V(D3D_OK)
        }),
        ("GetNumberOfSwapChains", 1, one),
        ("Reset", 2, |e, a| {
            let o = a.get(0);
            let Some(mut d) = e.d3d.d9.devices.get(&o).cloned() else { return Ret::V(D3DERR_INVALIDCALL) };
            // the device lets go of everything bound to it
            let target = e.d3d.devices.get(&o).map_or(0, |d| d.target);
            if target != d.backbuffer {
                release(e, target);
            }
            for t in d.textures {
                release(e, t);
            }
            release(e, d.stream.0);
            release(e, d.indices);
            d.textures = [0; 8];
            if !reset(e, o, &mut d, a.get(1)) {
                return Ret::V(D3DERR_INVALIDCALL);
            }
            d.fvf = 0;
            d.stream = (0, 0, 0);
            d.indices = 0;
            e.d3d.d9.devices.insert(o, d);
            Ret::V(D3D_OK)
        }),
        ("Present", 5, |e, a| present9(e, a.get(0))),
        // GetBackBuffer(swap chain, index, type, surface)
        ("GetBackBuffer", 5, |e, a| {
            let bb = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.backbuffer);
            add_ref(e, bb);
            e.g.w32(a.get(4), bb);
            Ret::V(if bb == 0 { D3DERR_INVALIDCALL } else { D3D_OK })
        }),
        // D3DRASTER_STATUS { in vblank, scan line }
        ("GetRasterStatus", 3, |e, a| {
            e.g.w32(a.get(2), 0);
            e.g.w32(a.get(2) + 4, 0);
            Ret::V(D3D_OK)
        }),
        ("SetDialogBoxMode", 2, ok),
        ("SetGammaRamp", 4, |_, _| Ret::V(0)),
        ("GetGammaRamp", 3, |e, a| {
            for c in 0..3u32 {
                for i in 0..256u32 {
                    e.g.w16(a.get(2) + c * 512 + 2 * i, (i * 257) as u16);
                }
            }
            Ret::V(0)
        }),
        // CreateTexture(w, h, levels, usage, format, pool, texture, handle)
        ("CreateTexture", 9, |e, a| {
            let (w, h, mut levels, usage, format, pool) = (a.get(1), a.get(2), a.get(3), a.get(4), a.get(5), a.get(6));
            if pixel_format(format).is_none() {
                e.log(&format!("Direct3D 9: texture format {format} not supported"));
                return Ret::V(D3DERR_INVALIDCALL);
            }
            let full = 32 - w.max(h).max(1).leading_zeros();
            if levels == 0 || levels > full {
                levels = full;
            }
            let vt = texture9_vtable(e);
            let t = new_object(e, vt, 16);
            let mut list = Vec::new();
            for l in 0..levels {
                match make_surface(e, (w >> l).max(1), (h >> l).max(1), format, usage, pool, t) {
                    Some(s) => list.push(s),
                    None => {
                        for s in list {
                            free_surface(e, s);
                        }
                        e.heap.free(t);
                        return Ret::V(D3DERR_INVALIDCALL);
                    }
                }
            }
            e.d3d.d9.textures.insert(t, list);
            e.d3d.d9.refs.insert(t, 1);
            e.g.w32(a.get(7), t);
            Ret::V(D3D_OK)
        }),
        ("CreateVolumeTexture", 10, invalid),
        ("CreateCubeTexture", 8, invalid),
        // CreateVertexBuffer(length, usage, fvf, pool, vb, handle)
        ("CreateVertexBuffer", 7, |e, a| {
            let o = make_buffer(e, a.get(1), a.get(2), a.get(3), a.get(4), false);
            e.g.w32(a.get(5), o);
            Ret::V(D3D_OK)
        }),
        // CreateIndexBuffer(length, usage, format, pool, ib, handle)
        ("CreateIndexBuffer", 7, |e, a| {
            let o = make_buffer(e, a.get(1), a.get(2), a.get(3), a.get(4), true);
            e.g.w32(a.get(5), o);
            Ret::V(D3D_OK)
        }),
        // CreateRenderTarget(w, h, format, multisample, quality, lockable, surface, handle)
        ("CreateRenderTarget", 9, |e, a| match make_surface(e, a.get(1), a.get(2), a.get(3), 1, 0, 0) {
            Some(s) => {
                e.g.w32(a.get(7), s);
                Ret::V(D3D_OK)
            }
            None => Ret::V(D3DERR_INVALIDCALL),
        }),
        // CreateDepthStencilSurface(w, h, format, multisample, quality, discard, surface, handle)
        ("CreateDepthStencilSurface", 9, |e, a| match make_surface(e, a.get(1), a.get(2), FMT_D16, 2, 0, 0) {
            Some(s) => {
                e.g.w32(a.get(7), s);
                Ret::V(D3D_OK)
            }
            None => Ret::V(D3DERR_INVALIDCALL),
        }),
        // UpdateSurface(source, source rect, destination, destination point)
        ("UpdateSurface", 5, |e, a| {
            let (Some(s), Some(d)) = (e.dd.surfaces.get(&a.get(1)).cloned(), e.dd.surfaces.get(&a.get(3)).cloned()) else { return Ret::V(D3DERR_INVALIDCALL) };
            let sr = rect_or(e, a.get(2), s.width, s.height);
            let (dx, dy) = if a.get(4) == 0 { (0, 0) } else { (e.g.u32(a.get(4)) as i32, e.g.u32(a.get(4) + 4) as i32) };
            let dr = (dx, dy, dx + sr.2 - sr.0, dy + sr.3 - sr.1);
            let _ = d;
            copy_rect(e, a.get(1), sr, a.get(3), dr);
            Ret::V(D3D_OK)
        }),
        ("UpdateTexture", 3, |e, a| {
            let (Some(sl), Some(dl)) = (e.d3d.d9.textures.get(&a.get(1)).cloned(), e.d3d.d9.textures.get(&a.get(2)).cloned()) else { return Ret::V(D3DERR_INVALIDCALL) };
            for (s, d) in sl.into_iter().zip(dl) {
                let (sw, sh) = e.dd.surfaces.get(&s).map_or((0, 0), |x| (x.width, x.height));
                let (dw, dh) = e.dd.surfaces.get(&d).map_or((0, 0), |x| (x.width, x.height));
                copy_rect(e, s, (0, 0, sw as i32, sh as i32), d, (0, 0, dw as i32, dh as i32));
            }
            Ret::V(D3D_OK)
        }),
        ("GetRenderTargetData", 3, |e, a| {
            let (Some(s), Some(d)) = (e.dd.surfaces.get(&a.get(1)).cloned(), e.dd.surfaces.get(&a.get(2)).cloned()) else { return Ret::V(D3DERR_INVALIDCALL) };
            copy_rect(e, s.obj, (0, 0, s.width as i32, s.height as i32), d.obj, (0, 0, d.width as i32, d.height as i32));
            Ret::V(D3D_OK)
        }),
        ("GetFrontBufferData", 3, |e, a| {
            let bb = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.backbuffer);
            let (Some(s), Some(d)) = (e.dd.surfaces.get(&bb).cloned(), e.dd.surfaces.get(&a.get(2)).cloned()) else { return Ret::V(D3DERR_INVALIDCALL) };
            copy_rect(e, s.obj, (0, 0, s.width as i32, s.height as i32), d.obj, (0, 0, s.width as i32, s.height as i32));
            Ret::V(D3D_OK)
        }),
        // StretchRect(source, source rect, destination, destination rect, filter)
        ("StretchRect", 6, |e, a| {
            let (Some(s), Some(d)) = (e.dd.surfaces.get(&a.get(1)).cloned(), e.dd.surfaces.get(&a.get(3)).cloned()) else { return Ret::V(D3DERR_INVALIDCALL) };
            let sr = rect_or(e, a.get(2), s.width, s.height);
            let dr = rect_or(e, a.get(4), d.width, d.height);
            copy_rect(e, s.obj, sr, d.obj, dr);
            Ret::V(D3D_OK)
        }),
        // ColorFill(surface, rect, colour)
        ("ColorFill", 4, |e, a| {
            let Some(s) = e.dd.surfaces.get(&a.get(1)).cloned() else { return Ret::V(D3DERR_INVALIDCALL) };
            crate::gpu::cpu_write(e, s.obj, "ColorFill");
            let (l, t, r, b) = rect_or(e, a.get(2), s.width, s.height);
            let c = super::argb(a.get(3));
            let mem = e.g.slice_mut(s.bits, (s.pitch * s.height) as usize);
            for y in t.max(0)..b.min(s.height as i32) {
                for x in l.max(0)..r.min(s.width as i32) {
                    super::encode(mem, (y as u32 * s.pitch + x as u32 * s.bpp) as usize, s.bpp, s.fmt, c);
                }
            }
            Ret::V(D3D_OK)
        }),
        // CreateOffscreenPlainSurface(w, h, format, pool, surface, handle)
        ("CreateOffscreenPlainSurface", 7, |e, a| match make_surface(e, a.get(1), a.get(2), a.get(3), 0, a.get(4), 0) {
            Some(s) => {
                e.g.w32(a.get(5), s);
                Ret::V(D3D_OK)
            }
            None => Ret::V(D3DERR_INVALIDCALL),
        }),
        // SetRenderTarget(index, surface)
        ("SetRenderTarget", 3, |e, a| {
            if a.get(1) != 0 {
                return Ret::V(if a.get(2) == 0 { D3D_OK } else { D3DERR_INVALIDCALL });
            }
            let t = a.get(2);
            let Some((w, h)) = e.dd.surfaces.get(&t).map(|s| (s.width, s.height)) else { return Ret::V(D3DERR_INVALIDCALL) };
            let depth = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.depth);
            if let Some(s) = e.dd.surfaces.get_mut(&t) {
                s.zbuf = depth;
            }
            let old = e.d3d.devices.get(&a.get(0)).map_or(0, |d| d.target);
            rebind(e, old, t);
            if let Some(d) = dev7(e, a) {
                d.target = t;
                d.vp = [0., 0., w as f32, h as f32, 0., 1.];
            }
            Ret::V(D3D_OK)
        }),
        ("GetRenderTarget", 3, |e, a| {
            let t = e.d3d.devices.get(&a.get(0)).map_or(0, |d| d.target);
            add_ref(e, t);
            e.g.w32(a.get(2), t);
            Ret::V(D3D_OK)
        }),
        ("SetDepthStencilSurface", 2, |e, a| {
            let z = a.get(1);
            let t = e.d3d.devices.get(&a.get(0)).map_or(0, |d| d.target);
            let old = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.depth);
            rebind(e, old, z);
            if let Some(d) = dev9(e, a) {
                d.depth = z;
            }
            if let Some(s) = e.dd.surfaces.get_mut(&t) {
                s.zbuf = z;
            }
            Ret::V(D3D_OK)
        }),
        ("GetDepthStencilSurface", 2, |e, a| {
            let z = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.depth);
            add_ref(e, z);
            e.g.w32(a.get(1), z);
            Ret::V(if z == 0 { 0x8876_0827 } else { D3D_OK }) // D3DERR_NOTFOUND
        }),
        ("BeginScene", 1, ok),
        ("EndScene", 1, ok),
        ("Clear", 7, clear),
        ("SetTransform", 3, |e, a| {
            let m = read_matrix(e, a.get(2));
            if let Some(d) = dev7(e, a) {
                match a.get(1) {
                    2 => d.view = m,
                    3 => d.proj = m,
                    256 => d.world = m,
                    _ => {}
                }
            }
            Ret::V(D3D_OK)
        }),
        ("GetTransform", 3, |e, a| {
            let m = match e.d3d.devices.get(&a.get(0)) {
                Some(d) => match a.get(1) {
                    2 => d.view,
                    3 => d.proj,
                    256 => d.world,
                    _ => super::IDENTITY,
                },
                None => return Ret::V(D3DERR_INVALIDCALL),
            };
            for (i, v) in m.iter().enumerate() {
                e.g.w32(a.get(2) + 4 * i as u32, v.to_bits());
            }
            Ret::V(D3D_OK)
        }),
        ("MultiplyTransform", 3, ok),
        // D3DVIEWPORT9 { x, y, w, h, min z, max z }
        ("SetViewport", 2, |e, a| {
            let p = a.get(1);
            let v = [e.g.u32(p) as f32, e.g.u32(p + 4) as f32, e.g.u32(p + 8) as f32, e.g.u32(p + 12) as f32, f32::from_bits(e.g.u32(p + 16)), f32::from_bits(e.g.u32(p + 20))];
            if let Some(d) = dev7(e, a) {
                d.vp = v;
            }
            Ret::V(D3D_OK)
        }),
        ("GetViewport", 2, |e, a| {
            let Some(v) = e.d3d.devices.get(&a.get(0)).map(|d| d.vp) else { return Ret::V(D3DERR_INVALIDCALL) };
            let p = a.get(1);
            for (k, x) in v[..4].iter().enumerate() {
                e.g.w32(p + 4 * k as u32, *x as u32);
            }
            e.g.w32(p + 16, v[4].to_bits());
            e.g.w32(p + 20, v[5].to_bits());
            Ret::V(D3D_OK)
        }),
        ("SetMaterial", 2, ok),
        ("GetMaterial", 2, ok),
        ("SetLight", 3, ok),
        ("GetLight", 3, ok),
        ("LightEnable", 3, ok),
        ("GetLightEnable", 3, |e, a| {
            e.g.w32(a.get(2), 0);
            Ret::V(D3D_OK)
        }),
        ("SetClipPlane", 3, ok),
        ("GetClipPlane", 3, ok),
        ("SetRenderState", 3, |e, a| {
            let (s, v) = (a.get(1) as usize, a.get(2));
            if let Some(d) = dev7(e, a) {
                if s < d.rs.len() {
                    d.rs[s] = v;
                }
            }
            Ret::V(D3D_OK)
        }),
        ("GetRenderState", 3, |e, a| {
            let v = e.d3d.devices.get(&a.get(0)).and_then(|d| d.rs.get(a.get(1) as usize).copied()).unwrap_or(0);
            e.g.w32(a.get(2), v);
            Ret::V(D3D_OK)
        }),
        ("CreateStateBlock", 3, |e, a| {
            e.g.w32(a.get(2), 0);
            Ret::V(D3DERR_INVALIDCALL)
        }),
        ("BeginStateBlock", 1, invalid),
        ("EndStateBlock", 2, invalid),
        ("SetClipStatus", 2, ok),
        ("GetClipStatus", 2, ok),
        ("GetTexture", 3, |e, a| {
            let t = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.textures[(a.get(1) & 7) as usize]);
            add_ref(e, t);
            e.g.w32(a.get(2), t);
            Ret::V(D3D_OK)
        }),
        ("SetTexture", 3, |e, a| {
            let (stage, t) = ((a.get(1) & 7) as usize, a.get(2));
            let old = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.textures[stage]);
            rebind(e, old, t);
            if let Some(d) = dev9(e, a) {
                d.textures[stage] = t;
            }
            let s = texture_surface(e, t);
            if let Some(d) = dev7(e, a) {
                d.tex[stage] = s;
            }
            Ret::V(D3D_OK)
        }),
        ("GetTextureStageState", 4, |e, a| {
            let v = e.d3d.devices.get(&a.get(0)).map_or(0, |d| d.tss[(a.get(1) & 7) as usize][(a.get(2) & 31) as usize]);
            e.g.w32(a.get(3), v);
            Ret::V(D3D_OK)
        }),
        ("SetTextureStageState", 4, |e, a| {
            let (s, k, v) = ((a.get(1) & 7) as usize, (a.get(2) & 31) as usize, a.get(3));
            // 12..=17 are sampler states in version 9; the stage keeps its own
            if !(12..=17).contains(&k) {
                if let Some(d) = dev7(e, a) {
                    d.tss[s][k] = v;
                }
            }
            Ret::V(D3D_OK)
        }),
        ("GetSamplerState", 4, |e, a| {
            let v = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.samplers[(a.get(1) & 7) as usize][(a.get(2) as usize).min(13)]);
            e.g.w32(a.get(3), v);
            Ret::V(D3D_OK)
        }),
        // sampler states map onto the version 7 texture stage states the rasterizer reads
        ("SetSamplerState", 4, |e, a| {
            let (s, k, v) = ((a.get(1) & 7) as usize, a.get(2) as usize, a.get(3));
            if let Some(d) = dev9(e, a) {
                if k < 14 {
                    d.samplers[s][k] = v;
                }
            }
            let tss = match k {
                1 => Some(super::TSS_ADDRESSU),
                2 => Some(super::TSS_ADDRESSV),
                5 => Some(super::TSS_MAGFILTER),
                6 => Some(super::TSS_MINFILTER),
                7 => Some(18),
                _ => None,
            };
            if let (Some(t), Some(d)) = (tss, dev7(e, a)) {
                d.tss[s][t] = v;
            }
            Ret::V(D3D_OK)
        }),
        ("ValidateDevice", 2, |e, a| {
            e.g.w32(a.get(1), 1);
            Ret::V(D3D_OK)
        }),
        ("SetPaletteEntries", 3, ok),
        ("GetPaletteEntries", 3, invalid),
        ("SetCurrentTexturePalette", 2, ok),
        ("GetCurrentTexturePalette", 2, invalid),
        ("SetScissorRect", 2, |e, a| {
            let p = a.get(1);
            let r = [e.g.u32(p), e.g.u32(p + 4), e.g.u32(p + 8), e.g.u32(p + 12)];
            if let Some(d) = dev9(e, a) {
                d.scissor = r;
            }
            Ret::V(D3D_OK)
        }),
        ("GetScissorRect", 2, |e, a| {
            let r = e.d3d.d9.devices.get(&a.get(0)).map_or([0; 4], |d| d.scissor);
            for (k, v) in r.into_iter().enumerate() {
                e.g.w32(a.get(1) + 4 * k as u32, v);
            }
            Ret::V(D3D_OK)
        }),
        ("SetSoftwareVertexProcessing", 2, ok),
        ("GetSoftwareVertexProcessing", 1, zero),
        ("SetNPatchMode", 2, ok),
        ("GetNPatchMode", 1, zero),
        // DrawPrimitive(type, start vertex, primitive count): stream 0
        ("DrawPrimitive", 4, |e, a| {
            let Some((vb, off, stride)) = e.d3d.d9.devices.get(&a.get(0)).map(|d| d.stream) else { return Ret::V(D3DERR_INVALIDCALL) };
            let Some(bits) = e.d3d.d9.buffers.get(&vb).map(|b| b.bits) else { return Ret::V(D3DERR_INVALIDCALL) };
            let n = vertex_count(a.get(1), a.get(3));
            draw9(e, a.get(0), a.get(1), bits + off + a.get(2) * stride, stride, n, None)
        }),
        // DrawIndexedPrimitive(type, base vertex, min index, vertex count, start index, primitive count)
        ("DrawIndexedPrimitive", 7, |e, a| {
            let Some((vb, off, stride, ib)) = e.d3d.d9.devices.get(&a.get(0)).map(|d| (d.stream.0, d.stream.1, d.stream.2, d.indices)) else { return Ret::V(D3DERR_INVALIDCALL) };
            let (Some(vbits), Some(ibuf)) = (e.d3d.d9.buffers.get(&vb).map(|b| b.bits), e.d3d.d9.buffers.get(&ib).cloned()) else { return Ret::V(D3DERR_INVALIDCALL) };
            let wide = ibuf.format == FMT_INDEX32;
            let count = vertex_count(a.get(1), a.get(6));
            let n = a.get(3) + a.get(4);
            let base = vbits + off + (a.get(2) as i32 * stride as i32) as u32;
            draw9(e, a.get(0), a.get(1), base, stride, n, Some((ibuf.bits + a.get(5) * if wide { 4 } else { 2 }, count, wide)))
        }),
        // DrawPrimitiveUP(type, primitive count, vertices, stride)
        ("DrawPrimitiveUP", 5, |e, a| {
            let n = vertex_count(a.get(1), a.get(2));
            draw9(e, a.get(0), a.get(1), a.get(3), a.get(4), n, None)
        }),
        // DrawIndexedPrimitiveUP(type, min index, vertex count, primitive count, indices, index format, vertices, stride)
        ("DrawIndexedPrimitiveUP", 9, |e, a| {
            let count = vertex_count(a.get(1), a.get(4));
            let n = a.get(2) + a.get(3);
            draw9(e, a.get(0), a.get(1), a.get(7), a.get(8), n, Some((a.get(5), count, a.get(6) == FMT_INDEX32)))
        }),
        ("ProcessVertices", 7, invalid),
        // CreateVertexDeclaration(elements, declaration)
        ("CreateVertexDeclaration", 3, |e, a| {
            let mut raw = Vec::new();
            for i in 0..64u32 {
                let mut el = [0u8; 8];
                e.g.read(a.get(1) + 8 * i, &mut el);
                if el[0] == 0xFF {
                    break;
                }
                raw.push(el);
            }
            let Some(d) = decl_from_elements(raw) else {
                e.log("Direct3D 9: a vertex declaration without a fixed-function equivalent");
                return Ret::V(D3DERR_INVALIDCALL);
            };
            let o = make_decl(e, d);
            e.g.w32(a.get(2), o);
            Ret::V(D3D_OK)
        }),
        ("SetVertexDeclaration", 2, |e, a| {
            let decl = a.get(1);
            let old = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.decl);
            rebind(e, old, decl);
            let fvf = e.d3d.d9.decls.get(&decl).map(|d| d.fvf);
            if let Some(d) = dev9(e, a) {
                d.decl = decl;
                if let Some(f) = fvf {
                    d.fvf = f;
                }
            }
            Ret::V(D3D_OK)
        }),
        ("GetVertexDeclaration", 2, |e, a| {
            let Some((fvf, mut decl)) = e.d3d.d9.devices.get(&a.get(0)).map(|d| (d.fvf, d.decl)) else { return Ret::V(D3DERR_INVALIDCALL) };
            // after SetFVF: the declaration Direct3D makes for that FVF
            if decl == 0 && fvf != 0 {
                if let Some(d) = decl_from_elements(elements_of_fvf(fvf)) {
                    decl = make_decl(e, d);
                    if let Some(d) = dev9(e, a) {
                        d.decl = decl;
                    }
                }
            }
            add_ref(e, decl);
            e.g.w32(a.get(1), decl);
            Ret::V(D3D_OK)
        }),
        ("SetFVF", 2, |e, a| {
            let v = a.get(1);
            let old = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.decl);
            release(e, old);
            if let Some(d) = dev9(e, a) {
                d.fvf = v;
                d.decl = 0;
            }
            Ret::V(D3D_OK)
        }),
        ("GetFVF", 2, |e, a| {
            let v = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.fvf);
            e.g.w32(a.get(1), v);
            Ret::V(D3D_OK)
        }),
        ("CreateVertexShader", 3, invalid),
        ("SetVertexShader", 2, |_, a| Ret::V(if a.get(1) == 0 { D3D_OK } else { D3DERR_INVALIDCALL })),
        ("GetVertexShader", 2, |e, a| {
            e.g.w32(a.get(1), 0);
            Ret::V(D3D_OK)
        }),
        ("SetVertexShaderConstantF", 4, ok),
        ("GetVertexShaderConstantF", 4, invalid),
        ("SetVertexShaderConstantI", 4, ok),
        ("GetVertexShaderConstantI", 4, invalid),
        ("SetVertexShaderConstantB", 4, ok),
        ("GetVertexShaderConstantB", 4, invalid),
        // SetStreamSource(stream, vb, offset, stride)
        ("SetStreamSource", 5, |e, a| {
            if a.get(1) == 0 {
                let s = (a.get(2), a.get(3), a.get(4));
                let old = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.stream.0);
                rebind(e, old, s.0);
                if let Some(d) = dev9(e, a) {
                    d.stream = s;
                }
            }
            Ret::V(D3D_OK)
        }),
        ("GetStreamSource", 5, |e, a| {
            let (vb, off, stride) = e.d3d.d9.devices.get(&a.get(0)).map_or((0, 0, 0), |d| d.stream);
            add_ref(e, vb);
            e.g.w32(a.get(2), vb);
            e.g.w32(a.get(3), off);
            e.g.w32(a.get(4), stride);
            Ret::V(D3D_OK)
        }),
        ("SetStreamSourceFreq", 3, ok),
        ("GetStreamSourceFreq", 3, |e, a| {
            e.g.w32(a.get(2), 1);
            Ret::V(D3D_OK)
        }),
        ("SetIndices", 2, |e, a| {
            let ib = a.get(1);
            let old = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.indices);
            rebind(e, old, ib);
            if let Some(d) = dev9(e, a) {
                d.indices = ib;
            }
            Ret::V(D3D_OK)
        }),
        ("GetIndices", 2, |e, a| {
            let ib = e.d3d.d9.devices.get(&a.get(0)).map_or(0, |d| d.indices);
            add_ref(e, ib);
            e.g.w32(a.get(1), ib);
            Ret::V(D3D_OK)
        }),
        ("CreatePixelShader", 3, invalid),
        ("SetPixelShader", 2, |_, a| Ret::V(if a.get(1) == 0 { D3D_OK } else { D3DERR_INVALIDCALL })),
        ("GetPixelShader", 2, |e, a| {
            e.g.w32(a.get(1), 0);
            Ret::V(D3D_OK)
        }),
        ("SetPixelShaderConstantF", 4, ok),
        ("GetPixelShaderConstantF", 4, invalid),
        ("SetPixelShaderConstantI", 4, ok),
        ("GetPixelShaderConstantI", 4, invalid),
        ("SetPixelShaderConstantB", 4, ok),
        ("GetPixelShaderConstantB", 4, invalid),
        ("DrawRectPatch", 4, invalid),
        ("DrawTriPatch", 4, invalid),
        ("DeletePatch", 2, invalid),
        ("CreateQuery", 3, |e, a| {
            // queries are optional: null query pointer asks whether the type is supported
            if a.get(2) != 0 {
                e.g.w32(a.get(2), 0);
            }
            Ret::V(D3DERR_NOTAVAILABLE)
        }),
    ];
    debug_assert_eq!(m.len(), 119);
    vtable_in(e, DLL, "IDirect3DDevice9", m)
}

/// Show the back buffer (DirectDraw's present: paces the game to the display).
fn present9(e: &mut Emu, devobj: u32) -> Ret {
    let Some(bb) = e.d3d.d9.devices.get(&devobj).map(|d| d.backbuffer) else { return Ret::V(D3DERR_INVALIDCALL) };
    crate::gfx::present(e, bb);
    Ret::V(D3D_OK)
}

fn swapchain9_vtable(e: &mut Emu) -> u32 {
    let m: &[Method] = &[
        ("QueryInterface", 3, query),
        ("AddRef", 1, one),
        ("Release", 1, zero),
        ("Present", 6, |e, a| {
            let d = e.d3d.d9.swapchains.get(&a.get(0)).copied().unwrap_or(0);
            present9(e, d)
        }),
        ("GetFrontBufferData", 2, invalid),
        ("GetBackBuffer", 4, |e, a| {
            let d = e.d3d.d9.swapchains.get(&a.get(0)).copied().unwrap_or(0);
            let bb = e.d3d.d9.devices.get(&d).map_or(0, |d| d.backbuffer);
            add_ref(e, bb);
            e.g.w32(a.get(3), bb);
            Ret::V(D3D_OK)
        }),
        ("GetRasterStatus", 2, |e, a| {
            e.g.w32(a.get(1), 0);
            e.g.w32(a.get(1) + 4, 0);
            Ret::V(D3D_OK)
        }),
        ("GetDisplayMode", 2, |e, a| {
            let (w, h, f) = desktop(e);
            write_mode(e, a.get(1), w, h, f);
            Ret::V(D3D_OK)
        }),
        ("GetDevice", 2, |e, a| {
            let d = e.d3d.d9.swapchains.get(&a.get(0)).copied().unwrap_or(0);
            e.g.w32(a.get(1), d);
            Ret::V(D3D_OK)
        }),
        ("GetPresentParameters", 2, |e, a| {
            let d = e.d3d.d9.swapchains.get(&a.get(0)).copied().unwrap_or(0);
            let p = e.d3d.d9.devices.get(&d).map_or([0; 14], |d| d.params);
            for (k, v) in p.into_iter().enumerate() {
                e.g.w32(a.get(1) + 4 * k as u32, v);
            }
            Ret::V(D3D_OK)
        }),
    ];
    vtable_in(e, DLL, "IDirect3DSwapChain9", m)
}
