//! DirectDraw 7 emulation.  COM objects live in guest memory: [vtable, id].
//! Surfaces are 32-bit X8R8G8B8 pixel buffers in guest memory, so Lock hands
//! the game a real pointer; Blt/BltFast are implemented in software here.
//! Presenting (Blt or Flip to the primary surface) hands a frame to the host.

use std::collections::HashMap;

use crate::api::{ApiDef, ApiFn, Args, Conv, Registry, Ret};
use crate::process::{with, Emu};

pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// host linear-memory address of 32-bit BGRX pixels
    pub pixels: u32,
    pub pitch: u32,
}

const DD_OK: u32 = 0;
const E_NOINTERFACE: u32 = 0x8000_4002;
const DDERR_INVALIDPARAMS: u32 = 0x8007_0057;
const DDERR_UNSUPPORTED: u32 = 0x8000_4001;
const DDERR_NOTFOUND: u32 = 0x8876_00FF;

const DDSCAPS_BACKBUFFER: u32 = 0x4;
const DDSCAPS_COMPLEX: u32 = 0x8;
const DDSCAPS_FLIP: u32 = 0x10;
const DDSCAPS_FRONTBUFFER: u32 = 0x20;
const DDSCAPS_OFFSCREENPLAIN: u32 = 0x40;
const DDSCAPS_PRIMARYSURFACE: u32 = 0x200;
const DDSCAPS_SYSTEMMEMORY: u32 = 0x800;
const DDSCAPS_VIDEOMEMORY: u32 = 0x4000;
const DDSCAPS_LOCALVIDMEM: u32 = 0x1000_0000;

#[derive(Clone, Debug, Default)]
pub struct Surface {
    pub obj: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bits: u32,
    /// the pixels this surface allocated (0 once SetSurfaceDesc pointed it
    /// at memory of the application, which stays the application's)
    pub own_bits: u32,
    pub caps: u32,
    pub ck_src: Option<(u32, u32)>,
    pub ck_dst: Option<(u32, u32)>,
    pub back: u32,
    pub clipper: u32,
    pub refs: u32,
    pub primary: bool,
    pub dc: u32,
    /// bytes per pixel: 4 (X8R8G8B8) or 2 (R5G6B5)
    pub bpp: u32,
    /// pixel layout (textures may carry alpha); Native = R5G6B5 or X8R8G8B8 by bpp
    pub fmt: PixFmt,
    /// attached Z-buffer surface (Direct3D)
    pub zbuf: u32,
    /// the copy in a host texture (Direct3D on the GPU)
    pub gpu: crate::gpu::GpuSurf,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PixFmt {
    #[default]
    Native,
    Argb8888,
    Argb1555,
    Argb4444,
    Xrgb1555,
    Z16,
}

#[derive(Default)]
pub struct DirectDraw {
    pub surfaces: HashMap<u32, Surface>,
    pub vtables: HashMap<&'static str, u32>,
    pub hwnd: u32,
    pub coop: u32,
    pub mode: (u32, u32, u32),
    pub fullscreen: bool,
    pub frames: u64,
    pub clippers: HashMap<u32, u32>,
    /// 32-bit staging copy of a 16-bit primary surface for the host
    pub present_buf: Vec<u8>,
    /// RGBA8 staging pixels for texture uploads and read-backs
    pub gpu_buf: Vec<u8>,
    /// screen surfaces that show a whole frame stretched onto them, not
    /// drawn yet (see StretchView), by destination surface
    pub views: HashMap<u32, StretchView>,
    /// the last frame shown is a frame of this size that covers this
    /// rectangle of the display: input maps back to display coordinates
    pub input_map: Option<(u32, u32, Rect)>,
}

/// A game on a widescreen desktop draws a 640x480 frame and stretches all of
/// it onto the screen (or the screen's back buffer) every frame. On Windows
/// the video card does that; here the host scales the frame for free when
/// it shows it, so the stretch is remembered and only done when the game
/// reads or draws on the destination (gpu::need_cpu and need_gpu settle it).
#[derive(Clone, Copy, Debug)]
pub struct StretchView {
    pub src: u32,
    sr: Rect,
    dr: Rect,
}

const DDERR_VERTICALBLANKINPROGRESS: u32 = 0x8876_0219;

/// The display adapter reported to games (DirectDraw and EnumDisplayDevices).
pub(crate) const ADAPTER_NAME: &str = "NVIDIA GeForce 6600";
pub(crate) const ADAPTER_GUID: [u8; 16] = [0xD7, 0xB7, 0x1E, 0x3E, 0x40, 0xB3, 0x11, 0xCF, 0x8C, 0x6E, 0x0F, 0x3A, 0x47, 0x9C, 0x6A, 0x21];

/// A 60 Hz beam derived from the clock: (scanline, in vertical blank).
/// Games that time their drawing by polling the scanline need it to move.
fn beam(e: &Emu) -> (u32, bool) {
    let h = if e.dd.mode.1 > 0 { e.dd.mode.1 } else { 600 };
    let total = h + h / 20 + 8;
    let period = 1000.0 / 60.0;
    let phase = (e.host.now_ms() % period) / period;
    let line = (phase * total as f64) as u32;
    (line.min(total - 1), line >= h)
}

// ------------------------------------------------------------------ COM ---

pub(crate) type Method = (&'static str, u32, fn(&mut Emu, &Args) -> Ret);

fn vtable(e: &mut Emu, iface: &'static str, methods: &[Method]) -> u32 {
    vtable_in(e, "DDRAW.DLL", iface, methods)
}

/// A COM vtable whose methods are runtime-implemented thunks (built once per interface).
pub(crate) fn vtable_in(e: &mut Emu, dll: &'static str, iface: &'static str, methods: &[Method]) -> u32 {
    if let Some(&v) = e.dd.vtables.get(iface) {
        return v;
    }
    let v = e.alloc(4 * methods.len() as u32);
    for (i, (name, nargs, f)) in methods.iter().enumerate() {
        let t = e.thunk_custom(dll, &format!("{iface}::{name}"), ApiDef { nargs: *nargs, conv: Conv::Stdcall, func: ApiFn::Sync(*f) });
        e.g.w32(v + 4 * i as u32, t);
    }
    e.dd.vtables.insert(iface, v);
    v
}

pub(crate) fn new_object(e: &mut Emu, vt: u32, size: u32) -> u32 {
    let o = e.alloc(size.max(16));
    e.g.w32(o, vt);
    o
}

fn unimpl(e: &mut Emu, a: &Args) -> Ret {
    let ret = e.g.u32(a.esp);
    e.log(&format!("DirectDraw: unimplemented COM method called from {ret:#x}"));
    Ret::V(DDERR_UNSUPPORTED)
}
fn ok(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(DD_OK)
}
fn add_ref(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(1)
}

pub(crate) fn guid(e: &Emu, p: u32) -> [u8; 16] {
    let mut g = [0u8; 16];
    e.g.read(p, &mut g);
    g
}

pub(crate) fn guid_str(g: &[u8; 16]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{}",
        u32::from_le_bytes(g[0..4].try_into().unwrap()),
        u16::from_le_bytes(g[4..6].try_into().unwrap()),
        u16::from_le_bytes(g[6..8].try_into().unwrap()),
        g[8],
        g[9],
        g[10..].iter().map(|b| format!("{b:02X}")).collect::<String>()
    )
}

// ------------------------------------------------------------ IDirectDraw7 --

fn dd7_vtable(e: &mut Emu) -> u32 {
    let fresh = !e.dd.vtables.contains_key("IDirectDraw7");
    let v = dd7_vtable_base(e);
    if fresh {
        patch_async_methods(e, v, "IDirectDraw7");
    }
    v
}

fn dd7_vtable_base(e: &mut Emu) -> u32 {
    vtable(
        e,
        "IDirectDraw7",
        &[
            ("QueryInterface", 3, dd_query_interface),
            ("AddRef", 1, add_ref),
            ("Release", 1, |_, _| Ret::V(0)),
            ("Compact", 1, ok),
            ("CreateClipper", 4, dd_create_clipper),
            ("CreatePalette", 5, unimpl),
            ("CreateSurface", 4, dd_create_surface),
            ("DuplicateSurface", 3, unimpl),
            ("EnumDisplayModes", 5, dd_enum_display_modes),
            ("EnumSurfaces", 5, unimpl),
            ("FlipToGDISurface", 1, ok),
            ("GetCaps", 3, dd_get_caps),
            ("GetDisplayMode", 2, dd_get_display_mode),
            ("GetFourCCCodes", 3, unimpl),
            ("GetGDISurface", 2, unimpl),
            ("GetMonitorFrequency", 2, |e, a| {
                e.g.w32(a.get(1), 60);
                Ret::V(DD_OK)
            }),
            ("GetScanLine", 2, |e, a| {
                let (line, blank) = beam(e);
                e.g.w32(a.get(1), line);
                Ret::V(if blank { DDERR_VERTICALBLANKINPROGRESS } else { DD_OK })
            }),
            ("GetVerticalBlankStatus", 2, |e, a| {
                let (_, blank) = beam(e);
                e.g.w32(a.get(1), blank as u32);
                Ret::V(DD_OK)
            }),
            ("Initialize", 2, ok),
            ("RestoreDisplayMode", 1, |e, _| {
                e.dd.mode = (0, 0, 0);
                Ret::V(DD_OK)
            }),
            ("SetCooperativeLevel", 3, |e, a| {
                e.dd.hwnd = a.get(1);
                e.dd.coop = a.get(2);
                e.dd.fullscreen = a.get(2) & 1 != 0;
                e.log(&format!("DirectDraw::SetCooperativeLevel(hwnd {:#x}, flags {:#x})", a.get(1), a.get(2)));
                Ret::V(DD_OK)
            }),
            ("SetDisplayMode", 6, |e, a| {
                e.log(&format!("DirectDraw::SetDisplayMode({}x{}x{})", a.get(1), a.get(2), a.get(3)));
                e.dd.mode = (a.get(1), a.get(2), a.get(3));
                Ret::V(DD_OK)
            }),
            ("WaitForVerticalBlank", 3, ok),
            ("GetAvailableVidMem", 4, |e, a| {
                if a.get(2) != 0 {
                    e.g.w32(a.get(2), 256 << 20);
                }
                if a.get(3) != 0 {
                    e.g.w32(a.get(3), 200 << 20);
                }
                Ret::V(DD_OK)
            }),
            ("GetSurfaceFromDC", 3, unimpl),
            ("RestoreAllSurfaces", 1, ok),
            ("TestCooperativeLevel", 1, ok),
            ("GetDeviceIdentifier", 3, |e, a| {
                // With Direct3D on the GPU: a plausible adapter of the era, as
                // Wine reports one (PopCap's D3DTester enables 3D only for
                // descriptions naming nvidia or radeon; a non-zero GUID makes
                // saved test results re-run). Without it, an adapter games do
                // not use for 3D: software rasterized Direct3D is slower than
                // their own 2D renderers.
                let p = a.get(1);
                e.g.fill(p, 1072, 0);
                // debug: "gpuid" reports the GPU adapter without a GPU (to test 3D paths)
                if !crate::gpu::enabled(e) && !e.trace_api.contains("gpuid") {
                    e.g.put_cstr(p, "display", 512);
                    e.g.put_cstr(p + 512, "WebGPU", 512);
                    e.g.w32(p + 1032, 0x10DE);
                    e.g.w32(p + 1036, 0x0001);
                    return Ret::V(DD_OK);
                }
                e.g.put_cstr(p, "nv4_disp.dll", 512);
                e.g.put_cstr(p + 512, ADAPTER_NAME, 512);
                // driver 6.14.10.9371
                e.g.w32(p + 1024, (10 << 16) | 9371);
                e.g.w32(p + 1028, (6 << 16) | 14);
                e.g.w32(p + 1032, 0x10DE);
                e.g.w32(p + 1036, 0x00F3); // GeForce 6600
                e.g.write(p + 1048, &ADAPTER_GUID);
                Ret::V(DD_OK)
            }),
            ("StartModeTest", 4, unimpl),
            ("EvaluateMode", 3, unimpl),
        ],
    )
}

fn dd_query_interface(e: &mut Emu, a: &Args) -> Ret {
    let g = guid_str(&guid(e, a.get(1)));
    let obj = match g.as_str() {
        // IDirectDraw (v1): SetDisplayMode(w, h, bpp)
        "6C14DB80-A733-11CE-A521-0020AF0BE560" => {
            let vt = dd1_vtable(e);
            Some(new_object(e, vt, 16))
        }
        // IDirectDraw2/4/7 share the method layout of their common prefix
        // (SetDisplayMode(w, h, bpp, refresh, flags))
        "B3A6F3E0-2B43-11CF-A2DE-00AA00B93356" | "9C59509A-39BD-11D1-8C4A-00C04FD930C5" | "15E65EC0-3B9C-11D2-B92F-00609797EA5B" => {
            let vt = dd7_vtable(e);
            Some(new_object(e, vt, 16))
        }
        // IDirect3D7: software Direct3D (see d3d.rs)
        "F5049E77-4861-11D2-A407-00A0C90629A8" => Some(crate::d3d::d3d7_object(e, a.get(0))),
        _ => None,
    };
    if let Some(o) = obj {
        e.g.w32(a.get(2), o);
        return Ret::V(DD_OK);
    }
    e.log(&format!("IDirectDraw::QueryInterface({g}) -> E_NOINTERFACE"));
    if a.get(2) != 0 {
        e.g.w32(a.get(2), 0);
    }
    Ret::V(E_NOINTERFACE)
}

/// IDirectDraw (v1): same methods, but SetDisplayMode(w, h, bpp).
fn dd1_vtable(e: &mut Emu) -> u32 {
    if let Some(&v) = e.dd.vtables.get("IDirectDraw") {
        return v;
    }
    let v7 = dd7_vtable(e);
    let v = e.alloc(4 * 24);
    for i in 0..24 {
        let m = e.g.u32(v7 + 4 * i);
        e.g.w32(v + 4 * i, m);
    }
    let sdm = e.thunk_custom(
        "DDRAW.DLL",
        "IDirectDraw::SetDisplayMode",
        ApiDef {
            nargs: 4,
            conv: Conv::Stdcall,
            func: ApiFn::Sync(|e, a| {
                e.log(&format!("DirectDraw::SetDisplayMode({}x{}x{})", a.get(1), a.get(2), a.get(3)));
                e.dd.mode = (a.get(1), a.get(2), a.get(3));
                Ret::V(DD_OK)
            }),
        },
    );
    e.g.w32(v + 4 * 21, sdm);
    e.dd.vtables.insert("IDirectDraw", v);
    v
}

fn display_size(e: &Emu) -> (u32, u32) {
    crate::api::user32::display(e)
}

/// DDPIXELFORMAT for 4 (X8R8G8B8) or 2 (R5G6B5) bytes per pixel.
fn write_pixel_format(e: &Emu, p: u32, bpp: u32) {
    write_pixel_format_fmt(e, p, bpp, PixFmt::Native);
}

/// DDPIXELFORMAT for a surface's layout.
pub(crate) fn write_pixel_format_fmt(e: &Emu, p: u32, bpp: u32, fmt: PixFmt) {
    e.g.fill(p, 32, 0);
    e.g.w32(p, 32);
    let (flags, bits, masks): (u32, u32, [u32; 4]) = match fmt {
        PixFmt::Argb8888 => (0x41, 32, [0x00FF_0000, 0xFF00, 0xFF, 0xFF00_0000]),
        PixFmt::Argb1555 => (0x41, 16, [0x7C00, 0x03E0, 0x001F, 0x8000]),
        PixFmt::Argb4444 => (0x41, 16, [0x0F00, 0x00F0, 0x000F, 0xF000]),
        PixFmt::Xrgb1555 => (0x40, 16, [0x7C00, 0x03E0, 0x001F, 0]),
        // DDPF_ZBUFFER: depth 16, Z mask
        PixFmt::Z16 => (0x400, 16, [0, 0xFFFF, 0, 0]),
        PixFmt::Native => (0x40, 0, [0; 4]),
    };
    if fmt != PixFmt::Native {
        e.g.w32(p + 4, flags);
        e.g.w32(p + 12, bits);
        for (i, m) in masks.iter().enumerate() {
            e.g.w32(p + 16 + 4 * i as u32, *m);
        }
        return;
    }
    e.g.w32(p + 4, 0x40); // DDPF_RGB
    if bpp == 2 {
        e.g.w32(p + 12, 16);
        e.g.w32(p + 16, 0xF800);
        e.g.w32(p + 20, 0x07E0);
        e.g.w32(p + 24, 0x001F);
    } else {
        e.g.w32(p + 12, 32);
        e.g.w32(p + 16, 0x00FF_0000);
        e.g.w32(p + 20, 0x0000_FF00);
        e.g.w32(p + 24, 0x0000_00FF);
    }
}

/// Bytes per pixel of new surfaces in the current display mode.
fn mode_bpp(e: &Emu) -> u32 {
    if e.dd.mode.2 == 16 {
        2
    } else {
        4
    }
}

fn dd_get_display_mode(e: &mut Emu, a: &Args) -> Ret {
    let p = a.get(1);
    let (w, h) = display_size(e);
    e.g.fill(p + 4, 120, 0);
    e.g.w32(p + 4, 0x1 | 0x2 | 0x4 | 0x8 | 0x1000 | 0x40000);
    e.g.w32(p + 8, h);
    e.g.w32(p + 12, w);
    e.g.w32(p + 16, w * mode_bpp(e));
    e.g.w32(p + 24, 60);
    write_pixel_format(e, p + 72, mode_bpp(e));
    Ret::V(DD_OK)
}

fn dd_get_caps(e: &mut Emu, a: &Args) -> Ret {
    for p in [a.get(1), a.get(2)] {
        if p == 0 {
            continue;
        }
        let size = e.g.u32(p).clamp(4, 380);
        e.g.fill(p + 4, size - 4, 0);
        // DDCAPS_BLT | BLTCOLORFILL | BLTSTRETCH | COLORKEY | CANBLTSYSMEM
        e.g.w32(p + 4, 0x40 | 0x0400_0000 | 0x200 | 0x40_0000 | 0x8000_0000);
        e.g.w32(p + 12, 0x200); // DDCKEYCAPS_SRCBLT
        if size >= 68 {
            e.g.w32(p + 60, 256 << 20);
            e.g.w32(p + 64, 200 << 20);
        }
    }
    Ret::V(DD_OK)
}

fn dd_enum_display_modes(e: &mut Emu, a: &Args) -> Ret {
    let _ = a;
    e.log("IDirectDraw7::EnumDisplayModes: replaced by the asynchronous version");
    Ret::V(DD_OK)
}

/// EnumDisplayModes(this, flags, desc filter, context, callback): one
/// DDSURFACEDESC2 per mode the presenter can show, until the callback
/// returns DDENUMRET_CANCEL.
async fn enum_display_modes(a: Args) -> Ret {
    use crate::api::call_guest;
    let (ctx, cb) = (a.get(3), a.get(4));
    let modes = crate::process::with(|e| crate::api::user32::display_modes(e));
    for &(w, h) in &modes {
        for bpp in [16u32, 32] {
            let desc = crate::process::with(|e| {
                let p = e.alloc(124);
                e.g.fill(p, 124, 0);
                e.g.w32(p, 124);
                e.g.w32(p + 4, 0x1 | 0x2 | 0x4 | 0x8 | 0x1000 | 0x40000);
                e.g.w32(p + 8, h);
                e.g.w32(p + 12, w);
                e.g.w32(p + 16, w * bpp / 8);
                e.g.w32(p + 24, 60);
                write_pixel_format(e, p + 72, bpp / 8);
                p
            });
            let r = call_guest(cb, vec![desc, ctx]).await;
            crate::process::with(|e| e.heap.free(desc));
            if r == 0 {
                return Ret::V(DD_OK);
            }
        }
    }
    Ret::V(DD_OK)
}

/// Methods that call back into the guest are asynchronous thunks.
fn patch_async_methods(e: &mut Emu, vt: u32, iface: &str) {
    let t = e.thunk_custom(
        "DDRAW.DLL",
        &format!("{iface}::EnumDisplayModes (async)"),
        ApiDef { nargs: 5, conv: Conv::Stdcall, func: ApiFn::Async(|a| crate::api::boxed(enum_display_modes(a))) },
    );
    e.g.w32(vt + 4 * 8, t);
}

fn dd_create_clipper(e: &mut Emu, a: &Args) -> Ret {
    let vt = vtable(
        e,
        "IDirectDrawClipper",
        &[
            ("QueryInterface", 3, unimpl),
            ("AddRef", 1, add_ref),
            ("Release", 1, |_, _| Ret::V(0)),
            ("GetClipList", 4, unimpl),
            ("GetHWnd", 2, |e, a| {
                let h = e.dd.clippers.get(&a.get(0)).copied().unwrap_or(0);
                e.g.w32(a.get(1), h);
                Ret::V(DD_OK)
            }),
            ("Initialize", 3, ok),
            ("IsClipListChanged", 2, |e, a| {
                e.g.w32(a.get(1), 0);
                Ret::V(DD_OK)
            }),
            ("SetClipList", 3, ok),
            ("SetHWnd", 3, |e, a| {
                e.dd.clippers.insert(a.get(0), a.get(2));
                Ret::V(DD_OK)
            }),
        ],
    );
    let o = new_object(e, vt, 16);
    e.g.w32(a.get(2), o);
    Ret::V(DD_OK)
}

// ---------------------------------------------------------------- surfaces --

fn surf_vtable(e: &mut Emu) -> u32 {
    vtable(
        e,
        "IDirectDrawSurface7",
        &[
            ("QueryInterface", 3, |e, a| {
                let g = guid_str(&guid(e, a.get(1)));
                const SURFACE_IIDS: [&str; 5] = [
                    "6C14DB81-A733-11CE-A521-0020AF0BE560",
                    "57805885-6EEC-11CF-9441-A82303C10E27",
                    "DA044E00-69B2-11D0-A1D5-00AA00B8DFBB",
                    "0B2B8630-AD35-11D0-8EA6-00609797EA5B",
                    "06675A80-3B9B-11D2-B92F-00609797EA5B",
                ];
                if SURFACE_IIDS.contains(&g.as_str()) {
                    // every IDirectDrawSurface version is a prefix of the v7 vtable
                    if let Some(s) = e.dd.surfaces.get_mut(&a.get(0)) {
                        s.refs += 1;
                    }
                    e.g.w32(a.get(2), a.get(0));
                    return Ret::V(DD_OK);
                }
                e.log(&format!("IDirectDrawSurface7::QueryInterface({g}) -> E_NOINTERFACE"));
                Ret::V(E_NOINTERFACE)
            }),
            ("AddRef", 1, |e, a| {
                let s = e.dd.surfaces.get_mut(&a.get(0));
                Ret::V(s.map_or(1, |s| {
                    s.refs += 1;
                    s.refs
                }))
            }),
            ("Release", 1, surf_release),
            ("AddAttachedSurface", 2, |e, a| {
                // Direct3D: a Z-buffer attached to a render target
                let att = a.get(1);
                if e.dd.surfaces.get(&att).is_some_and(|s| s.fmt == PixFmt::Z16) {
                    if let Some(s) = e.dd.surfaces.get_mut(&a.get(0)) {
                        s.zbuf = att;
                    }
                }
                Ret::V(DD_OK)
            }),
            ("AddOverlayDirtyRect", 2, unimpl),
            ("Blt", 6, surf_blt),
            ("BltBatch", 4, unimpl),
            ("BltFast", 6, surf_blt_fast),
            ("DeleteAttachedSurface", 3, ok),
            ("EnumAttachedSurfaces", 3, unimpl),
            ("EnumOverlayZOrders", 4, unimpl),
            ("Flip", 3, surf_flip),
            ("GetAttachedSurface", 3, |e, a| {
                let want_z = e.g.u32(a.get(1)) & 0x2_0000 != 0;
                let back = e.dd.surfaces.get(&a.get(0)).map_or(0, |s| if want_z { s.zbuf } else { s.back });
                if back == 0 {
                    return Ret::V(DDERR_NOTFOUND);
                }
                e.g.w32(a.get(2), back);
                Ret::V(DD_OK)
            }),
            ("GetBltStatus", 2, ok),
            ("GetCaps", 2, |e, a| {
                let caps = e.dd.surfaces.get(&a.get(0)).map_or(0, |s| s.caps);
                // DDSCAPS (interfaces 1-3) is one dword, DDSCAPS2 four: write
                // only dwCaps (the others stay as the caller initialised them)
                e.g.w32(a.get(1), caps);
                Ret::V(DD_OK)
            }),
            ("GetClipper", 2, unimpl),
            ("GetColorKey", 3, |e, a| {
                let ck = e.dd.surfaces.get(&a.get(0)).and_then(|s| if a.get(1) & 8 != 0 { s.ck_src } else { s.ck_dst });
                match ck {
                    Some((lo, hi)) => {
                        e.g.w32(a.get(2), lo);
                        e.g.w32(a.get(2) + 4, hi);
                        Ret::V(DD_OK)
                    }
                    None => Ret::V(0x8876_0302), // DDERR_NOCOLORKEY
                }
            }),
            ("GetDC", 2, |e, a| {
                crate::gpu::cpu_write(e, a.get(0), "GetDC");
                let dc = crate::api::gdi32::surface_dc(e, a.get(0));
                if let Some(s) = e.dd.surfaces.get_mut(&a.get(0)) {
                    s.dc = dc;
                }
                e.g.w32(a.get(1), dc);
                Ret::V(DD_OK)
            }),
            ("GetFlipStatus", 2, ok),
            ("GetOverlayPosition", 3, unimpl),
            ("GetPalette", 2, |_, _| Ret::V(0x8876_0367)),
            ("GetPixelFormat", 2, |e, a| {
                let (bpp, fmt) = e.dd.surfaces.get(&a.get(0)).map_or((4, PixFmt::Native), |s| (s.bpp, s.fmt));
                write_pixel_format_fmt(e, a.get(1), bpp, fmt);
                Ret::V(DD_OK)
            }),
            ("GetSurfaceDesc", 2, |e, a| {
                let Some(s) = e.dd.surfaces.get(&a.get(0)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
                write_desc(e, a.get(1), &s, false);
                Ret::V(DD_OK)
            }),
            ("Initialize", 3, ok),
            ("IsLost", 1, ok),
            ("Lock", 5, |e, a| {
                // DDLOCK_READONLY leaves the GPU copy current; PopCap's
                // pipeline flush (unlocked again at once) reads nothing
                if a.get(3) & 0x10 != 0 && lock_released_at_once(e, e.g.u32(a.esp)) {
                    // no read-back: the guest copy stays stale
                } else if a.get(3) & 0x10 != 0 {
                    crate::gpu::need_cpu(e, a.get(0), "Lock (read only)");
                } else {
                    // a stretched frame not drawn yet stays: the PopCap
                    // framework locks the screen after the stretch only to
                    // paint the letterbox bars beside it
                    let view = e.dd.views.remove(&a.get(0));
                    crate::gpu::cpu_write(e, a.get(0), "Lock");
                    if let Some(v) = view {
                        e.dd.views.insert(a.get(0), v);
                    }
                }
                let Some(s) = e.dd.surfaces.get(&a.get(0)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
                write_desc(e, a.get(2), &s, true);
                if a.get(1) != 0 {
                    let (l, t) = (e.g.u32(a.get(1)), e.g.u32(a.get(1) + 4));
                    e.g.w32(a.get(2) + 36, s.bits + t * s.pitch + l * s.bpp);
                }
                Ret::V(DD_OK)
            }),
            ("ReleaseDC", 2, ok),
            ("Restore", 1, ok),
            ("SetClipper", 2, |e, a| {
                if let Some(s) = e.dd.surfaces.get_mut(&a.get(0)) {
                    s.clipper = a.get(1);
                }
                Ret::V(DD_OK)
            }),
            ("SetColorKey", 3, |e, a| {
                let key = if a.get(2) != 0 { Some((e.g.u32(a.get(2)), e.g.u32(a.get(2) + 4))) } else { None };
                if let Some(s) = e.dd.surfaces.get_mut(&a.get(0)) {
                    if a.get(1) & 8 != 0 {
                        s.ck_src = key;
                    } else {
                        s.ck_dst = key;
                    }
                }
                Ret::V(DD_OK)
            }),
            ("SetOverlayPosition", 3, unimpl),
            ("SetPalette", 2, ok),
            ("Unlock", 2, |e, a| {
                let primary = e.dd.surfaces.get(&a.get(0)).is_some_and(|s| s.primary);
                if primary {
                    present(e, a.get(0));
                }
                Ret::V(DD_OK)
            }),
            ("UpdateOverlay", 6, unimpl),
            ("UpdateOverlayDisplay", 2, unimpl),
            ("UpdateOverlayZOrder", 3, unimpl),
            ("GetDDInterface", 2, unimpl),
            ("PageLock", 2, ok),
            ("PageUnlock", 2, ok),
            // point the surface at client memory (DDSD_LPSURFACE) with new
            // dimensions, pitch and pixel format
            ("SetSurfaceDesc", 3, |e, a| {
                let d = a.get(1);
                let flags = e.g.u32(d + 4);
                let (h, w, pitch, bits) = (e.g.u32(d + 8), e.g.u32(d + 12), e.g.u32(d + 16), e.g.u32(d + 36));
                let bpp = e.g.u32(d + 72 + 12) / 8;
                let Some(s) = e.dd.surfaces.get_mut(&a.get(0)) else { return Ret::V(DDERR_INVALIDPARAMS) };
                if flags & 0x2 != 0 {
                    s.height = h;
                }
                if flags & 0x4 != 0 {
                    s.width = w;
                }
                if flags & 0x1000 != 0 && (bpp == 2 || bpp == 4) {
                    s.bpp = bpp;
                }
                if flags & 0x8 != 0 {
                    s.pitch = pitch;
                }
                let mut give_back = 0;
                if flags & 0x800 != 0 {
                    s.bits = bits;
                    // the memory is the application's now: ours goes back to the heap
                    give_back = std::mem::take(&mut s.own_bits);
                }
                // the guest memory is the surface now
                s.gpu.cpu_valid = true;
                s.gpu.gpu_valid = false;
                if give_back != 0 {
                    e.heap.free(give_back);
                }
                Ret::V(DD_OK)
            }),
            ("SetPrivateData", 5, unimpl),
            ("GetPrivateData", 4, unimpl),
            ("FreePrivateData", 2, unimpl),
            ("GetUniquenessValue", 2, |e, a| {
                e.g.w32(a.get(1), 1);
                Ret::V(DD_OK)
            }),
            ("ChangeUniquenessValue", 1, ok),
            ("SetPriority", 2, ok),
            ("GetPriority", 2, unimpl),
            ("SetLOD", 2, ok),
            ("GetLOD", 2, unimpl),
        ],
    )
}

/// Whether the code at "ret" (after a read-only Lock) releases the lock with
/// its next COM call, IDirectDrawSurface7::Unlock (vtable offset 0x80),
/// doing nothing but pushes, register loads and a success check before it.
/// That is the idiom PopCap uses to make the driver finish drawing
/// ("Lock(READONLY); Unlock"): no pixel is read, so a GPU frame need not be
/// read back for it.
fn lock_released_at_once(e: &Emu, ret: u32) -> bool {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};
    let mut code = [0u8; 96];
    e.g.read(ret, &mut code);
    let mut d = Decoder::with_ip(32, &code, ret as u64, DecoderOptions::NONE);
    let mut unlock_in = None;
    let slot = |ins: &iced_x86::Instruction| ins.memory_displacement32() == 0x80 && ins.memory_index() == Register::None && ins.memory_base() != Register::None;
    for _ in 0..16 {
        let ins = d.decode();
        match ins.mnemonic() {
            Mnemonic::Push | Mnemonic::Test | Mnemonic::Cmp | Mnemonic::Jl | Mnemonic::Js | Mnemonic::Jne | Mnemonic::Je => {}
            Mnemonic::Mov if ins.op0_kind() == OpKind::Register => {
                if ins.op1_kind() == OpKind::Memory && slot(&ins) {
                    unlock_in = Some(ins.op0_register());
                }
            }
            Mnemonic::Call => {
                return match ins.op0_kind() {
                    OpKind::Register => unlock_in == Some(ins.op0_register()),
                    OpKind::Memory => slot(&ins),
                    _ => false,
                };
            }
            _ => return false,
        }
    }
    false
}


fn write_desc(e: &Emu, p: u32, s: &Surface, with_ptr: bool) {
    let size = e.g.u32(p).clamp(108, 124);
    e.g.fill(p + 4, size - 4, 0);
    e.g.w32(p, size);
    e.g.w32(p + 4, 0x1 | 0x2 | 0x4 | 0x8 | 0x1000 | if with_ptr { 0x800 } else { 0 });
    e.g.w32(p + 8, s.height);
    e.g.w32(p + 12, s.width);
    e.g.w32(p + 16, s.pitch);
    if s.back != 0 {
        e.g.w32(p + 20, 1);
    }
    if with_ptr {
        e.g.w32(p + 36, s.bits);
    }
    if let Some((lo, hi)) = s.ck_src {
        e.g.w32(p + 64, lo);
        e.g.w32(p + 68, hi);
    }
    write_pixel_format_fmt(e, p + 72, s.bpp, s.fmt);
    e.g.w32(p + 104, s.caps);
}

fn make_surface(e: &mut Emu, w: u32, h: u32, caps: u32, primary: bool, bpp: u32) -> u32 {
    let vt = surf_vtable(e);
    let obj = new_object(e, vt, 16);
    let pitch = (w * bpp).div_ceil(4) * 4;
    let bits = e.alloc(pitch * h.max(1));
    e.dd.surfaces.insert(obj, Surface { obj, width: w, height: h, pitch, bits, own_bits: bits, caps, refs: 1, primary, bpp, ..Default::default() });
    obj
}

fn dd_create_surface(e: &mut Emu, a: &Args) -> Ret {
    let d = a.get(1);
    let flags = e.g.u32(d + 4);
    let mut caps = if flags & 1 != 0 { e.g.u32(d + 104) } else { 0 };
    let (mut w, mut h) = (e.g.u32(d + 12), e.g.u32(d + 8));
    let primary = caps & DDSCAPS_PRIMARYSURFACE != 0;
    let zbuffer = caps & 0x2_0000 != 0;
    if primary {
        (w, h) = display_size(e);
        caps |= DDSCAPS_VIDEOMEMORY | DDSCAPS_LOCALVIDMEM | DDSCAPS_FRONTBUFFER;
    } else if caps & DDSCAPS_SYSTEMMEMORY == 0 {
        caps |= DDSCAPS_VIDEOMEMORY | DDSCAPS_LOCALVIDMEM;
    }
    if caps & 0xFF00_0000 == 0 && caps & (DDSCAPS_OFFSCREENPLAIN | 0x1000 | 0x2000) == 0 && !primary && !zbuffer {
        caps |= DDSCAPS_OFFSCREENPLAIN;
    }
    if w == 0 || h == 0 {
        return Ret::V(DDERR_INVALIDPARAMS);
    }
    // pixel format: requested (DDSD_PIXELFORMAT) or the display mode's
    let (bpp, fmt) = if zbuffer {
        (2, PixFmt::Z16)
    } else if flags & 0x1000 != 0 && !primary {
        let pf = d + 72;
        let (pflags, bits) = (e.g.u32(pf + 4), e.g.u32(pf + 12));
        let (r, a_mask) = (e.g.u32(pf + 16), if e.g.u32(pf + 4) & 1 != 0 { e.g.u32(pf + 28) } else { 0 });
        let _ = pflags;
        match (bits, r, a_mask) {
            (16, 0x7C00, 0x8000) => (2, PixFmt::Argb1555),
            (16, 0x7C00, _) => (2, PixFmt::Xrgb1555),
            (16, 0x0F00, _) => (2, PixFmt::Argb4444),
            (16, _, _) => (2, PixFmt::Native),
            (32, _, 0xFF00_0000) => (4, PixFmt::Argb8888),
            (32, _, _) => (4, PixFmt::Native),
            (other, _, _) => {
                e.log(&format!("CreateSurface: {other}-bit pixel format not supported"));
                return Ret::V(DDERR_UNSUPPORTED);
            }
        }
    } else {
        (mode_bpp(e), PixFmt::Native)
    };
    if w as u64 * h as u64 * bpp as u64 > 64 << 20 {
        e.log(&format!("CreateSurface: {w}x{h} (flags {flags:#x}, caps {caps:#x}) is too large"));
        return Ret::V(0x8007_000E); // DDERR_OUTOFMEMORY
    }
    let obj = make_surface(e, w, h, caps, primary, bpp);
    e.dd.surfaces.get_mut(&obj).unwrap().fmt = fmt;
    if flags & 0x20 != 0 && caps & (DDSCAPS_FLIP | DDSCAPS_COMPLEX) != 0 {
        let back = make_surface(e, w, h, (caps & !(DDSCAPS_FRONTBUFFER | DDSCAPS_PRIMARYSURFACE)) | DDSCAPS_BACKBUFFER, false, bpp);
        e.dd.surfaces.get_mut(&obj).unwrap().back = back;
    }
    if flags & 0x10000 != 0 {
        let ck = (e.g.u32(d + 64), e.g.u32(d + 68));
        e.dd.surfaces.get_mut(&obj).unwrap().ck_src = Some(ck);
    }
    let bits = e.dd.surfaces.get(&obj).map_or(0, |s| s.bits);
    e.log(&format!("CreateSurface({w}x{h}x{}, caps {caps:#x}{}) -> {obj:#x} (pixels at {bits:#x})", bpp * 8, if primary { ", primary" } else { "" }));
    e.g.w32(a.get(2), obj);
    Ret::V(DD_OK)
}

fn surf_release(e: &mut Emu, a: &Args) -> Ret {
    let o = a.get(0);
    let free = match e.dd.surfaces.get_mut(&o) {
        Some(s) => {
            s.refs = s.refs.saturating_sub(1);
            (s.refs == 0).then_some((s.own_bits, s.back))
        }
        None => None,
    };
    if let Some((bits, back)) = free {
        e.dd.views.retain(|d, v| *d != o && *d != back && v.src != o);
        if let Some(s) = e.dd.surfaces.remove(&o) {
            crate::gpu::release(e, s.gpu);
        }
        // only memory the surface allocated (not the application's, see SetSurfaceDesc)
        if bits != 0 {
            e.heap.free(bits);
        }
        e.heap.free(o);
        if back != 0 {
            if let Some(b) = e.dd.surfaces.remove(&back) {
                crate::gpu::release(e, b.gpu);
                if b.own_bits != 0 {
                    e.heap.free(b.own_bits);
                }
                e.heap.free(back);
            }
        }
        return Ret::V(0);
    }
    Ret::V(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    l: i32,
    t: i32,
    r: i32,
    b: i32,
}

fn read_rect(e: &Emu, p: u32, s: &Surface) -> Rect {
    if p == 0 {
        return Rect { l: 0, t: 0, r: s.width as i32, b: s.height as i32 };
    }
    Rect { l: e.g.u32(p) as i32, t: e.g.u32(p + 4) as i32, r: e.g.u32(p + 8) as i32, b: e.g.u32(p + 12) as i32 }
}

/// Copy/scale src_rect of src into dst_rect of dst, optionally skipping colour-keyed pixels.
fn blit(e: &Emu, dst: &Surface, dr: Rect, src: &Surface, sr: Rect, key: Option<(u32, u32)>) {
    let (dw, dh) = (dr.r - dr.l, dr.b - dr.t);
    let (sw, sh) = (sr.r - sr.l, sr.b - sr.t);
    if dw <= 0 || dh <= 0 || sw <= 0 || sh <= 0 {
        return;
    }
    if src.bpp != dst.bpp {
        // the games blit between surfaces of one format; do not mix
        return;
    }
    let bp = dst.bpp as i32;
    let kmask: u32 = if bp == 2 { 0xFFFF } else { 0x00FF_FFFF };
    let same_size = dw == sw && dh == sh;
    let sbuf = e.g.slice(src.bits, (src.pitch * src.height) as usize).to_vec();
    for y in 0..dh {
        let ty = dr.t + y;
        if ty < 0 || ty >= dst.height as i32 {
            continue;
        }
        let sy = if same_size { sr.t + y } else { sr.t + y * sh / dh };
        if sy < 0 || sy >= src.height as i32 {
            continue;
        }
        let row = e.g.slice_mut(dst.bits + ty as u32 * dst.pitch, dst.pitch as usize);
        let srow = &sbuf[(sy as u32 * src.pitch) as usize..((sy as u32 + 1) * src.pitch) as usize];
        if same_size && key.is_none() {
            // fast path: clip and copy the whole row
            let x0 = dr.l.max(0);
            let x1 = dr.r.min(dst.width as i32);
            let sx0 = sr.l + (x0 - dr.l);
            if x1 > x0 && sx0 >= 0 && sx0 + (x1 - x0) <= src.width as i32 {
                row[(x0 * bp) as usize..(x1 * bp) as usize].copy_from_slice(&srow[(sx0 * bp) as usize..((sx0 + x1 - x0) * bp) as usize]);
                continue;
            }
        }
        for x in 0..dw {
            let tx = dr.l + x;
            if tx < 0 || tx >= dst.width as i32 {
                continue;
            }
            let sx = if same_size { sr.l + x } else { sr.l + x * sw / dw };
            if sx < 0 || sx >= src.width as i32 {
                continue;
            }
            let px = &srow[(sx * bp) as usize..(sx * bp + bp) as usize];
            if let Some((lo, hi)) = key {
                let v = if bp == 2 { u16::from_le_bytes([px[0], px[1]]) as u32 } else { u32::from_le_bytes(px.try_into().unwrap()) } & kmask;
                if v >= lo & kmask && v <= hi & kmask {
                    continue;
                }
            }
            row[(tx * bp) as usize..(tx * bp + bp) as usize].copy_from_slice(px);
        }
    }
}

fn fill(e: &Emu, dst: &Surface, r: Rect, color: u32) {
    let x0 = r.l.max(0);
    let x1 = r.r.min(dst.width as i32);
    if x1 <= x0 {
        return;
    }
    let px = color.to_le_bytes();
    let bp = dst.bpp as usize;
    for y in r.t.max(0)..r.b.min(dst.height as i32) {
        let row = e.g.slice_mut(dst.bits + y as u32 * dst.pitch + x0 as u32 * bp as u32, (x1 - x0) as usize * bp);
        for c in row.chunks_exact_mut(bp) {
            c.copy_from_slice(&px[..bp]);
        }
    }
}

/// A blit with the host's GPU when either surface's current pixels are in a
/// texture (a Direct3D frame copied to another surface): a textured quad,
/// point sampled like the CPU blitter, colour key as Direct3D's. False: blit
/// on the CPU.
fn blt_gpu(e: &mut Emu, dst: &Surface, dr: Rect, src: &Surface, sr: Rect, key: Option<(u32, u32)>) -> bool {
    use crate::gpu::state::*;
    let on_gpu = |s: &Surface| !s.gpu.cpu_valid;
    if !crate::gpu::enabled(e) || src.obj == dst.obj || !(on_gpu(src) || on_gpu(dst)) || matches!(src.fmt, PixFmt::Z16) || matches!(dst.fmt, PixFmt::Z16) {
        return false;
    }
    if dr.r <= dr.l || dr.b <= dr.t || sr.r <= sr.l || sr.b <= sr.t {
        return true;
    }
    let tex = crate::gpu::need_gpu(e, src.obj);
    let target = if tex != 0 { crate::gpu::gpu_write(e, dst.obj) } else { 0 };
    if target == 0 {
        return false;
    }
    let mut s = vec![0u32; WORDS];
    s[TARGET_W] = dst.width;
    s[TARGET_H] = dst.height;
    s[FLAGS] = F_TEXTURE | F_CLAMP_U | F_CLAMP_V | if key.is_some() { F_KEYED | F_KILL } else { 0 } | if matches!(dst.fmt, PixFmt::Argb8888 | PixFmt::Argb4444 | PixFmt::Argb1555) { F_TARGET_ALPHA } else { 0 };
    s[COLOR_OP] = 2; // SELECTARG1: texture
    s[COLOR_ARG1] = 2;
    s[ALPHA_OP] = 2;
    s[ALPHA_ARG1] = 2;
    if let Some((lo, hi)) = key {
        s[KEY_LO] = crate::gpu::to_argb(src.bpp, src.fmt, lo) & 0xFF_FFFF;
        s[KEY_HI] = crate::gpu::to_argb(src.bpp, src.fmt, hi) & 0xFF_FFFF;
    }
    s[TEX_W] = src.width;
    s[TEX_H] = src.height;
    s[CLIP_X1] = dst.width;
    s[CLIP_Y1] = dst.height;
    // pixel centres are at integer coordinates: the quad's edges are half a pixel off
    let (x0, y0, x1, y1) = (dr.l as f32 - 0.5, dr.t as f32 - 0.5, dr.r as f32 - 0.5, dr.b as f32 - 0.5);
    let (u0, v0, u1, v1) = (sr.l as f32 / src.width as f32, sr.t as f32 / src.height as f32, sr.r as f32 / src.width as f32, sr.b as f32 / src.height as f32);
    let corner = |x: f32, y: f32, u: f32, v: f32| [x, y, 0.0, 1.0, u, v, 1.0, 1.0, 1.0, 1.0];
    let quad = [corner(x0, y0, u0, v0), corner(x1, y0, u1, v0), corner(x0, y1, u0, v1), corner(x1, y0, u1, v0), corner(x1, y1, u1, v1), corner(x0, y1, u0, v1)];
    let verts: Vec<f32> = quad.iter().flatten().copied().collect();
    e.host.gpu_draw(target, tex, s.as_ptr() as usize as u32, verts.as_ptr() as usize as u32, 6);
    true
}


fn surf_blt(e: &mut Emu, a: &Args) -> Ret {
    let Some(dst) = e.dd.surfaces.get(&a.get(0)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
    let flags = a.get(4);
    let mut dr = read_rect(e, a.get(1), &dst);
    if e.trace_api.contains("bltrect") {
        let sr = e.dd.surfaces.get(&a.get(2)).map(|s| read_rect(e, a.get(3), s));
        e.log(&format!("Blt dst {:#x} {:?} <- src {:#x} {:?} flags {flags:#x}", a.get(0), (dr.l, dr.t, dr.r, dr.b), a.get(2), sr.map(|r| (r.l, r.t, r.r, r.b))));
    }
    if dst.primary && !e.dd.fullscreen {
        // windowed: destination rectangles are in screen coordinates; we keep
        // the game's window at the origin of our "desktop" surface
        let (wx, wy) = window_origin(e);
        dr = Rect { l: dr.l - wx, t: dr.t - wy, r: dr.r - wx, b: dr.b - wy };
    }
    // a whole frame stretched onto the screen: show the frame, scaled by the host
    if flags & (0x400 | 0x8000 | 0x10000) == 0 && a.get(2) != 0 && is_screen(e, &dst) {
        if let Some(src) = e.dd.surfaces.get(&a.get(2)).cloned() {
            let sr = read_rect(e, a.get(3), &src);
            let whole = sr == Rect { l: 0, t: 0, r: src.width as i32, b: src.height as i32 };
            let stretched = sr.r - sr.l != dr.r - dr.l || sr.b - sr.t != dr.b - dr.t;
            let inside = dr.l >= 0 && dr.t >= 0 && dr.r <= dst.width as i32 && dr.b <= dst.height as i32 && dr.r > dr.l && dr.b > dr.t;
            if whole && stretched && inside && !is_screen(e, &src) {
                e.dd.views.insert(dst.obj, StretchView { src: src.obj, sr, dr });
                if dst.primary {
                    present(e, dst.obj);
                }
                return Ret::V(DD_OK);
            }
        }
    }
    // a frame rendered on the GPU copied to the screen: show the texture
    if dst.primary && flags & (0x400 | 0x8000 | 0x10000) == 0 {
        if let Some(src) = e.dd.surfaces.get(&a.get(2)).cloned() {
            let sr = read_rect(e, a.get(3), &src);
            if !src.gpu.cpu_valid && sr.r - sr.l == dr.r - dr.l && sr.b - sr.t == dr.b - dr.t && sr.l >= 0 && sr.t >= 0 && sr.r <= src.width as i32 && sr.b <= src.height as i32 && sr.r > sr.l && sr.b > sr.t {
                present_texture(e, src.gpu.id, sr.l as u32, sr.t as u32, (sr.r - sr.l) as u32, (sr.b - sr.t) as u32);
                return Ret::V(DD_OK);
            }
        }
    }
    if flags & 0x400 != 0 {
        let color = e.g.u32(a.get(5) + 80);
        // a fill of a surface whose pixels are on the GPU stays there
        if crate::gpu::enabled(e) && !dst.gpu.cpu_valid && !matches!(dst.fmt, PixFmt::Z16) {
            let id = crate::gpu::gpu_write(e, dst.obj);
            let argb = crate::gpu::to_argb(dst.bpp, dst.fmt, color);
            let rect = [dr.l, dr.t, dr.r, dr.b];
            let alpha = matches!(dst.fmt, PixFmt::Argb8888 | PixFmt::Argb4444 | PixFmt::Argb1555);
            e.host.gpu_clear(id, rect.as_ptr() as usize as u32, 1, argb, alpha);
        } else {
            crate::gpu::cpu_write(e, dst.obj, "Blt fill");
            fill(e, &dst, dr, color);
        }
    } else if a.get(2) != 0 {
        let Some(src) = e.dd.surfaces.get(&a.get(2)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
        let sr = read_rect(e, a.get(3), &src);
        let key = if flags & 0x8000 != 0 {
            src.ck_src
        } else if flags & 0x10000 != 0 {
            let k = e.g.u32(a.get(5) + 92);
            Some((k, e.g.u32(a.get(5) + 96)))
        } else {
            None
        };
        if !blt_gpu(e, &dst, dr, &src, sr, key) {
            crate::gpu::need_cpu(e, src.obj, "Blt source");
            crate::gpu::cpu_write(e, dst.obj, "Blt destination");
            blit(e, &dst, dr, &src, sr, key);
        }
    }
    if dst.primary {
        present(e, dst.obj);
    }
    Ret::V(DD_OK)
}

fn surf_blt_fast(e: &mut Emu, a: &Args) -> Ret {
    let Some(dst) = e.dd.surfaces.get(&a.get(0)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
    let Some(src) = e.dd.surfaces.get(&a.get(3)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
    let sr = read_rect(e, a.get(4), &src);
    let (x, y) = (a.i(1), a.i(2));
    let dr = Rect { l: x, t: y, r: x + sr.r - sr.l, b: y + sr.b - sr.t };
    let key = if a.get(5) & 1 != 0 { src.ck_src } else { None };
    if !blt_gpu(e, &dst, dr, &src, sr, key) {
        crate::gpu::need_cpu(e, src.obj, "BltFast source");
        crate::gpu::cpu_write(e, dst.obj, "BltFast destination");
        blit(e, &dst, dr, &src, sr, key);
    }
    if dst.primary {
        present(e, dst.obj);
    }
    Ret::V(DD_OK)
}

fn surf_flip(e: &mut Emu, a: &Args) -> Ret {
    let Some(front) = e.dd.surfaces.get(&a.get(0)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
    if front.back != 0 {
        // a stretched frame not drawn yet moves with the pixels
        let (fv, bv) = (e.dd.views.remove(&front.obj), e.dd.views.remove(&front.back));
        if let Some(v) = bv {
            e.dd.views.insert(front.obj, v);
        }
        if let Some(v) = fv {
            e.dd.views.insert(front.back, v);
        }
        // swap the pixel buffers of front and back
        let bk = &e.dd.surfaces[&front.back];
        let (back_bits, back_own, back_gpu) = (bk.bits, bk.own_bits, bk.gpu);
        let b = e.dd.surfaces.get_mut(&front.back).unwrap();
        (b.bits, b.own_bits, b.gpu) = (front.bits, front.own_bits, front.gpu);
        let f = e.dd.surfaces.get_mut(&front.obj).unwrap();
        (f.bits, f.own_bits, f.gpu) = (back_bits, back_own, back_gpu);
    }
    present(e, front.obj);
    Ret::V(DD_OK)
}

fn window_origin(e: &Emu) -> (i32, i32) {
    match e.user.windows.get(&e.dd.hwnd).or_else(|| e.user.main_window()) {
        Some(w) => (w.x, w.y),
        None => (0, 0),
    }
}

/// The primary surface or the back buffer of its flipping chain.
fn is_screen(e: &Emu, s: &Surface) -> bool {
    s.primary || e.dd.surfaces.values().any(|p| p.primary && p.back == s.obj)
}

/// Draw a stretched frame that was only remembered (see StretchView) onto
/// its screen surface, before anything reads or draws on that surface.
pub(crate) fn settle_view(e: &mut Emu, obj: u32) {
    let Some(v) = e.dd.views.remove(&obj) else { return };
    if e.trace_api.contains("bltrect") {
        e.log(&format!("settle view on {obj:#x}"));
    }
    let (Some(dst), Some(src)) = (e.dd.surfaces.get(&obj).cloned(), e.dd.surfaces.get(&v.src).cloned()) else { return };
    if !blt_gpu(e, &dst, v.dr, &src, v.sr, None) {
        crate::gpu::need_cpu(e, src.obj, "stretched frame");
        crate::gpu::cpu_write(e, dst.obj, "stretched frame");
        blit(e, &dst, v.dr, &src, v.sr, None);
    }
}

/// Map input from the last frame shown to display coordinates.
pub fn to_display(e: &Emu, x: i32, y: i32) -> (i32, i32) {
    match e.dd.input_map {
        Some((w, h, r)) if w > 0 && h > 0 => (r.l + x * (r.r - r.l) / w as i32, r.t + y * (r.b - r.t) / h as i32),
        _ => (x, y),
    }
}

/// Hand the visible part of the primary surface to the host.
pub(crate) fn present(e: &mut Emu, primary: u32) {
    // a stretched frame: show the frame itself
    if let Some(v) = e.dd.views.get(&primary).copied() {
        if let Some(src) = e.dd.surfaces.get(&v.src).cloned() {
            let (x, y, w, h) = (v.sr.l as u32, v.sr.t as u32, (v.sr.r - v.sr.l) as u32, (v.sr.b - v.sr.t) as u32);
            if src.gpu.cpu_valid {
                present_pixels(e, &src, x, y, w, h);
            } else {
                present_texture(e, src.gpu.id, x, y, w, h);
            }
            e.dd.input_map = Some((w, h, v.dr));
            return;
        }
        e.dd.views.remove(&primary);
    }
    let Some(s) = e.dd.surfaces.get(&primary).cloned() else { return };
    let (w, h) = match e.user.windows.get(&e.dd.hwnd).or_else(|| e.user.main_window()) {
        Some(win) if !e.dd.fullscreen => (win.w.clamp(1, s.width as i32) as u32, win.h.clamp(1, s.height as i32) as u32),
        _ => (s.width, s.height),
    };
    if !s.gpu.cpu_valid {
        present_texture(e, s.gpu.id, 0, 0, w, h);
        return;
    }
    present_pixels(e, &s, 0, 0, w, h);
}

/// Hand a region of a surface's pixels (in guest memory) to the host.
fn present_pixels(e: &mut Emu, s: &Surface, x: u32, y0: u32, w: u32, h: u32) {
    e.dd.input_map = None;
    e.dd.frames += 1;
    if e.trace_api.contains("fpucw") && e.dd.frames % 100 == 0 {
        let cw = e.thread().u32(x86jit::abi::FPU_CW);
        e.log(&format!("frame {}: x87 control word {cw:#06x}", e.dd.frames));
    }
    let frame = if s.bpp == 2 {
        // R5G6B5 -> B8G8R8X8 for the host (bit replication keeps white white)
        let mut buf = std::mem::take(&mut e.dd.present_buf);
        buf.resize((w * h * 4) as usize, 0);
        for y in 0..h {
            let row = e.g.slice(s.bits + (y0 + y) * s.pitch + x * 2, (w * 2) as usize);
            let out = &mut buf[(y * w * 4) as usize..((y + 1) * w * 4) as usize];
            for (px, o) in row.chunks_exact(2).zip(out.chunks_exact_mut(4)) {
                let v = u16::from_le_bytes([px[0], px[1]]);
                let (r, g, b) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
                o[0] = ((b << 3) | (b >> 2)) as u8;
                o[1] = ((g << 2) | (g >> 4)) as u8;
                o[2] = ((r << 3) | (r >> 2)) as u8;
                o[3] = 255;
            }
        }
        let ptr = buf.as_ptr() as usize as u32;
        e.dd.present_buf = buf;
        Frame { width: w, height: h, pixels: ptr, pitch: w * 4 }
    } else {
        Frame { width: w, height: h, pixels: e.g.host_offset() + s.bits + y0 * s.pitch + x * 4, pitch: s.pitch }
    };
    e.host.present(&frame);
    // pace the game to the display: the next host call after a present waits for a frame
    e.thread().frame_pending = true;
}

/// Show a region of a host texture (a frame rendered on the GPU).
fn present_texture(e: &mut Emu, id: u32, x: u32, y: u32, w: u32, h: u32) {
    e.dd.input_map = None;
    e.dd.frames += 1;
    e.host.gpu_present(id, x, y, w, h);
    e.thread().frame_pending = true;
}

// ----------------------------------------------------------------- entry ----

fn direct_draw_create_ex(e: &mut Emu, a: &Args) -> Ret {
    let vt = dd7_vtable(e);
    let o = new_object(e, vt, 16);
    e.g.w32(a.get(1), o);
    e.log(&format!("DirectDrawCreateEx -> {o:#x}"));
    Ret::V(DD_OK)
}

/// DirectDrawCreate hands out an IDirectDraw (v1): SetDisplayMode(w, h, bpp).
fn direct_draw_create(e: &mut Emu, a: &Args) -> Ret {
    let vt = dd1_vtable(e);
    let o = new_object(e, vt, 16);
    e.g.w32(a.get(1), o);
    e.log(&format!("DirectDrawCreate -> {o:#x}"));
    Ret::V(DD_OK)
}

pub fn register(r: &mut Registry) {
    r.sync("DDRAW.DLL", "DirectDrawCreateEx", 4, direct_draw_create_ex);
    r.sync("DDRAW.DLL", "DirectDrawCreate", 3, direct_draw_create);
    r.sync("DDRAW.DLL", "DirectDrawEnumerateA", 2, |_, _| Ret::V(DD_OK));
    r.sync("DDRAW.DLL", "DirectDrawEnumerateExA", 3, |_, _| Ret::V(DD_OK));
    r.sync("D3D9.DLL", "Direct3DCreate9", 1, crate::d3d::d3d9::direct3d_create9);
    crate::sound::register(r);
    crate::dinput::register(r);
}

pub fn unused(_: &mut Emu) -> u32 {
    with(|_| 0)
}
