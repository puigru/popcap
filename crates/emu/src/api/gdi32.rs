//! GDI32: device contexts, bitmaps, DIBs, palettes and blits in software.
//!
//! Every drawable resolves to a Canvas over guest memory: memory DCs draw
//! into the bitmap selected into them, DCs from IDirectDrawSurface::GetDC
//! draw into the surface, and window/screen DCs draw into a 32-bit screen
//! buffer that is handed to the host at the next frame (unless DirectDraw
//! owns the display).  Text is not rasterised.

use std::collections::HashMap;

use super::{Args, Registry, Ret};
use crate::gfx::Frame;
use crate::process::Emu;

const G: &str = "GDI32.DLL";
const STOCK: u32 = 0x0080_0000;
const STOCK_BITMAP: u32 = STOCK + 0x100;
const DEFAULT_PALETTE: u32 = STOCK + 15;

#[derive(Clone, Default)]
pub struct Bitmap {
    pub w: u32,
    pub h: u32,
    /// bits per pixel: 1, 4, 8, 16, 24 or 32
    pub bpp: u32,
    pub stride: u32,
    pub bits: u32,
    pub top_down: bool,
    /// colour table (0x00RRGGBB) for bpp <= 8
    pub colors: Vec<u32>,
    /// R, G, B masks for 16/32 bpp
    pub masks: [u32; 3],
    /// pixels allocated by us (freed with the bitmap)
    pub owned: bool,
    pub dib: bool,
}

pub enum Obj {
    Bitmap(Bitmap),
    Brush(u32),
    Pen(u32),
    Font(i32),
    Palette(Vec<u32>),
    /// regions are kept as their bounding rectangle (l, t, r, b)
    Region([i32; 4]),
}

#[derive(Default, Clone)]
pub struct Dc {
    pub hwnd: u32,
    /// window or screen DC (draws to the screen buffer)
    pub window: bool,
    pub bitmap: u32,
    pub font: u32,
    pub brush: u32,
    pub pen: u32,
    pub palette: u32,
    /// DirectDraw surface object (IDirectDrawSurface::GetDC)
    pub surface: u32,
    pub text_color: u32,
    pub bk_color: u32,
}

#[derive(Default)]
pub struct Gdi {
    pub dcs: HashMap<u32, Dc>,
    pub objs: HashMap<u32, Obj>,
    next: u32,
    next_obj: u32,
    /// 32-bit screen buffer (SCREEN_W x SCREEN_H) in guest memory
    pub screen: u32,
    pub screen_dirty: bool,
    pub gamma: Vec<u16>,
}

fn new_dc(e: &mut Emu, dc: Dc) -> u32 {
    if e.gdi.next == 0 {
        e.gdi.next = 0x0006_0000;
    }
    let h = e.gdi.next;
    e.gdi.next += 4;
    e.gdi.dcs.insert(h, dc);
    h
}

/// GetDC/BeginPaint: a DC drawing to the window (hwnd 0: the screen).
pub fn window_dc(e: &mut Emu, hwnd: u32) -> u32 {
    new_dc(e, Dc { hwnd, window: true, bitmap: STOCK_BITMAP, palette: DEFAULT_PALETTE, bk_color: 0xFF_FFFF, ..Default::default() })
}

/// IDirectDrawSurface::GetDC
pub fn surface_dc(e: &mut Emu, surface: u32) -> u32 {
    new_dc(e, Dc { surface, bitmap: STOCK_BITMAP, palette: DEFAULT_PALETTE, bk_color: 0xFF_FFFF, ..Default::default() })
}

fn add_obj(e: &mut Emu, o: Obj) -> u32 {
    if e.gdi.next_obj == 0 {
        e.gdi.next_obj = 0x0E00_0000;
    }
    let h = e.gdi.next_obj;
    e.gdi.next_obj += 4;
    e.gdi.objs.insert(h, o);
    h
}

fn colorref_rgb(c: u32) -> u32 {
    // COLORREF is 0x00BBGGRR; canvases use 0x00RRGGBB
    ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

fn brush_rgb(e: &Emu, h: u32) -> Option<u32> {
    match e.gdi.objs.get(&h) {
        Some(Obj::Brush(c)) => Some(colorref_rgb(*c)),
        _ if (STOCK..STOCK + 5).contains(&h) => Some([0xFF_FFFF, 0xC0_C0C0, 0x80_8080, 0x40_4040, 0][(h - STOCK) as usize]),
        // system colour brushes (COLOR_x + 1)
        _ if h > 0 && h <= 31 => Some(sys_color(h - 1)),
        _ => None,
    }
}

fn sys_color(i: u32) -> u32 {
    match i {
        1 | 5 | 14 => 0xFF_FFFF, // background, window, highlight text
        6 | 7 | 8 | 9 | 18 | 19 => 0,
        13 => 0x00_78D7,
        _ => 0xF0_F0F0,
    }
}

// ----------------------------------------------------------------- canvas

#[derive(Clone)]
struct Canvas {
    bits: u32,
    w: u32,
    h: u32,
    stride: u32,
    bpp: u32,
    top_down: bool,
    colors: Vec<u32>,
    masks: [u32; 3],
    /// DC origin inside the canvas (window position on the screen)
    ox: i32,
    oy: i32,
}

impl Canvas {
    fn row(&self, y: u32) -> u32 {
        if self.top_down { self.bits + y * self.stride } else { self.bits + (self.h - 1 - y) * self.stride }
    }
    fn from_bitmap(b: &Bitmap) -> Canvas {
        Canvas { bits: b.bits, w: b.w, h: b.h, stride: b.stride, bpp: b.bpp, top_down: b.top_down, colors: b.colors.clone(), masks: b.masks, ox: 0, oy: 0 }
    }
    /// Decode pixels [x0, x0+n) of row y to 0x00RRGGBB.
    fn read_row(&self, e: &Emu, y: u32, x0: u32, n: u32, out: &mut Vec<u32>) {
        out.clear();
        let r = self.row(y);
        match self.bpp {
            32 => {
                let s = e.g.slice(r + x0 * 4, (n * 4) as usize);
                if self.masks == [0xFF_0000, 0xFF00, 0xFF] {
                    out.extend(s.chunks_exact(4).map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0])));
                } else {
                    out.extend(s.chunks_exact(4).map(|p| unmask(u32::from_le_bytes([p[0], p[1], p[2], p[3]]), self.masks)));
                }
            }
            24 => {
                let s = e.g.slice(r + x0 * 3, (n * 3) as usize);
                out.extend(s.chunks_exact(3).map(|p| (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32));
            }
            16 => {
                let s = e.g.slice(r + x0 * 2, (n * 2) as usize);
                out.extend(s.chunks_exact(2).map(|p| unmask(u16::from_le_bytes([p[0], p[1]]) as u32, self.masks)));
            }
            8 => {
                let s = e.g.slice(r + x0, n as usize);
                out.extend(s.iter().map(|&i| self.colors.get(i as usize).copied().unwrap_or(0)));
            }
            4 | 1 => {
                for x in x0..x0 + n {
                    let bit = x * self.bpp;
                    let byte = e.g.u8(r + bit / 8);
                    let i = if self.bpp == 4 { (byte >> (4 - bit % 8)) & 0xF } else { (byte >> (7 - bit % 8)) & 1 };
                    out.push(self.colors.get(i as usize).copied().unwrap_or(if i != 0 { 0xFF_FFFF } else { 0 }));
                }
            }
            _ => out.extend(std::iter::repeat_n(0, n as usize)),
        }
    }
    fn write_row(&self, e: &Emu, y: u32, x0: u32, px: &[u32], near: &mut HashMap<u32, u8>) {
        let r = self.row(y);
        let n = px.len() as u32;
        match self.bpp {
            32 => {
                let s = e.g.slice_mut(r + x0 * 4, (n * 4) as usize);
                let plain = self.masks == [0xFF_0000, 0xFF00, 0xFF];
                for (o, &c) in s.chunks_exact_mut(4).zip(px) {
                    let v = if plain { c } else { remask(c, self.masks) };
                    o.copy_from_slice(&v.to_le_bytes());
                }
            }
            24 => {
                let s = e.g.slice_mut(r + x0 * 3, (n * 3) as usize);
                for (o, &c) in s.chunks_exact_mut(3).zip(px) {
                    o.copy_from_slice(&[c as u8, (c >> 8) as u8, (c >> 16) as u8]);
                }
            }
            16 => {
                let s = e.g.slice_mut(r + x0 * 2, (n * 2) as usize);
                for (o, &c) in s.chunks_exact_mut(2).zip(px) {
                    o.copy_from_slice(&(remask(c, self.masks) as u16).to_le_bytes());
                }
            }
            8 => {
                let s = e.g.slice_mut(r + x0, n as usize);
                for (o, &c) in s.iter_mut().zip(px) {
                    *o = nearest(&self.colors, c, near);
                }
            }
            4 | 1 => {
                for (k, &c) in px.iter().enumerate() {
                    let x = x0 + k as u32;
                    let i = nearest(&self.colors, c, near) as u32;
                    let bit = x * self.bpp;
                    let a = r + bit / 8;
                    let b = e.g.u8(a) as u32;
                    let v = if self.bpp == 4 {
                        let sh = 4 - bit % 8;
                        (b & !(0xF << sh)) | ((i & 0xF) << sh)
                    } else {
                        let sh = 7 - bit % 8;
                        (b & !(1 << sh)) | ((i & 1) << sh)
                    };
                    e.g.w8(a, v as u8);
                }
            }
            _ => {}
        }
    }
}

fn unmask(v: u32, m: [u32; 3]) -> u32 {
    let ch = |mask: u32| -> u32 {
        if mask == 0 {
            return 0;
        }
        let x = (v & mask) >> mask.trailing_zeros();
        let bits = mask.count_ones();
        if bits >= 8 { x >> (bits - 8) } else { (x << (8 - bits)) | (x >> (2 * bits).saturating_sub(8).min(bits)) }
    };
    ch(m[0]) << 16 | ch(m[1]) << 8 | ch(m[2])
}

fn remask(c: u32, m: [u32; 3]) -> u32 {
    let ch = |v: u32, mask: u32| -> u32 {
        if mask == 0 {
            return 0;
        }
        let bits = mask.count_ones();
        let x = if bits >= 8 { v << (bits - 8) } else { v >> (8 - bits) };
        (x << mask.trailing_zeros()) & mask
    };
    ch(c >> 16 & 0xFF, m[0]) | ch(c >> 8 & 0xFF, m[1]) | ch(c & 0xFF, m[2])
}

fn nearest(colors: &[u32], c: u32, cache: &mut HashMap<u32, u8>) -> u8 {
    if let Some(&i) = cache.get(&c) {
        return i;
    }
    let d = |p: u32| {
        let dr = (p >> 16 & 0xFF) as i32 - (c >> 16 & 0xFF) as i32;
        let dg = (p >> 8 & 0xFF) as i32 - (c >> 8 & 0xFF) as i32;
        let db = (p & 0xFF) as i32 - (c & 0xFF) as i32;
        dr * dr + dg * dg + db * db
    };
    let i = colors.iter().enumerate().min_by_key(|(_, &p)| d(p)).map_or(0, |(i, _)| i as u8);
    cache.insert(c, i);
    i
}

fn screen_canvas(e: &mut Emu) -> Canvas {
    let (w, h) = (super::user32::SCREEN_W, super::user32::SCREEN_H);
    if e.gdi.screen == 0 {
        e.gdi.screen = e.alloc(w * h * 4);
        e.g.fill(e.gdi.screen, w * h * 4, 0);
    }
    Canvas { bits: e.gdi.screen, w, h, stride: w * 4, bpp: 32, top_down: true, colors: Vec::new(), masks: [0xFF_0000, 0xFF00, 0xFF], ox: 0, oy: 0 }
}

fn dc_canvas(e: &mut Emu, hdc: u32) -> Option<Canvas> {
    let dc = e.gdi.dcs.get(&hdc)?.clone();
    if dc.surface != 0 {
        let s = e.dd.surfaces.get(&dc.surface)?;
        let masks = if s.bpp == 2 { [0xF800, 0x07E0, 0x001F] } else { [0xFF_0000, 0xFF00, 0xFF] };
        return Some(Canvas { bits: s.bits, w: s.width, h: s.height, stride: s.pitch, bpp: s.bpp * 8, top_down: true, colors: Vec::new(), masks, ox: 0, oy: 0 });
    }
    if dc.window {
        let mut c = screen_canvas(e);
        if let Some(w) = e.user.windows.get(&dc.hwnd) {
            (c.ox, c.oy) = (w.x.max(0), w.y.max(0));
        }
        return Some(c);
    }
    match e.gdi.objs.get(&dc.bitmap) {
        Some(Obj::Bitmap(b)) => Some(Canvas::from_bitmap(b)),
        _ => None,
    }
}

fn mark_drawn(e: &mut Emu, hdc: u32) {
    if e.gdi.dcs.get(&hdc).is_some_and(|d| d.window) {
        e.gdi.screen_dirty = true;
    }
}

/// Per frame (from the embedding): present the screen buffer after GDI
/// drew to a window, unless a DirectDraw primary surface owns the display.
pub fn frame(e: &mut Emu) {
    if !e.gdi.screen_dirty || e.dd.surfaces.values().any(|s| s.primary) {
        return;
    }
    e.gdi.screen_dirty = false;
    let (sw, sh) = (super::user32::SCREEN_W, super::user32::SCREEN_H);
    let (x, y, w, h) = match e.user.main_window() {
        Some(win) if win.w > 0 && win.h > 0 => (win.x.clamp(0, sw as i32 - 1) as u32, win.y.clamp(0, sh as i32 - 1) as u32, win.w as u32, win.h as u32),
        _ => (0, 0, sw, sh),
    };
    let (w, h) = (w.min(sw - x), h.min(sh - y));
    let frame = Frame { width: w, height: h, pixels: e.g.host_offset() + e.gdi.screen + (y * sw + x) * 4, pitch: sw * 4 };
    e.host.present(&frame);
}

// ------------------------------------------------------------------ blits

const SRCCOPY: u32 = 0x00CC_0020;

/// Combine source/destination/pattern pixels for a ternary raster op.
fn rop(op: u32, s: u32, d: u32, p: u32) -> u32 {
    match op {
        0x00CC_0020 => s,
        0x00EE_0086 => s | d,        // SRCPAINT
        0x0088_00C6 => s & d,        // SRCAND
        0x0066_0046 => s ^ d,        // SRCINVERT
        0x0044_0328 => s & !d,       // SRCERASE
        0x0033_0008 => !s,           // NOTSRCCOPY
        0x0011_00A6 => !(s | d),     // NOTSRCERASE
        0x00C0_00CA => s & p,        // MERGECOPY
        0x00BB_0226 => !s | d,       // MERGEPAINT
        0x00F0_0021 => p,            // PATCOPY
        0x005A_0049 => p ^ d,        // PATINVERT
        0x0055_0009 => !d,           // DSTINVERT
        0x0000_0042 => 0,            // BLACKNESS
        0x00FF_0062 => 0xFF_FFFF,    // WHITENESS
        0x00AA_0029 => d,            // NOP
        _ => s,
    }
}

fn uses_dst(op: u32) -> bool {
    !matches!(op, 0x00CC_0020 | 0x0033_0008 | 0x00F0_0021 | 0x0000_0042 | 0x00FF_0062 | 0x00C0_00CA)
}

/// Stretch src rect (sx,sy,sw,sh) onto dst rect (dx,dy,dw,dh) in canvas
/// coordinates (negative extents mirror), clipped to both canvases.
#[allow(clippy::too_many_arguments)]
fn blit(e: &Emu, dst: &Canvas, dx: i32, dy: i32, dw: i32, dh: i32, src: Option<&Canvas>, sx: i32, sy: i32, sw: i32, sh: i32, op: u32, pat: u32) {
    if dw == 0 || dh == 0 || sw == 0 || sh == 0 {
        return;
    }
    let (dx, dy) = (dx + dst.ox, dy + dst.oy);
    // normalise destination extents; mirror via the source mapping
    let (dx0, dw_abs, flip_x) = if dw < 0 { (dx + dw, -dw, true) } else { (dx, dw, false) };
    let (dy0, dh_abs, flip_y) = if dh < 0 { (dy + dh, -dh, true) } else { (dy, dh, false) };
    let (sx0, sw_abs, sflip_x) = if sw < 0 { (sx + sw, -sw, true) } else { (sx, sw, false) };
    let (sy0, sh_abs, sflip_y) = if sh < 0 { (sy + sh, -sh, true) } else { (sy, sh, false) };
    let mirror_x = flip_x != sflip_x;
    let mirror_y = flip_y != sflip_y;
    let x_lo = dx0.max(0);
    let x_hi = (dx0 + dw_abs).min(dst.w as i32);
    let y_lo = dy0.max(0);
    let y_hi = (dy0 + dh_abs).min(dst.h as i32);
    if x_lo >= x_hi || y_lo >= y_hi {
        return;
    }
    // source column for each destination column (None: outside the source)
    let map = |d: i32, d0: i32, dn: i32, s0: i32, sn: i32, mirror: bool, lim: u32| -> Option<u32> {
        let mut k = ((d - d0) as i64 * sn as i64 / dn as i64) as i32;
        if mirror {
            k = sn - 1 - k;
        }
        let s = s0 + k;
        (s >= 0 && (s as u32) < lim).then_some(s as u32)
    };
    let same_size = sw_abs == dw_abs && sh_abs == dh_abs && !mirror_x && !mirror_y;
    let mut srow = Vec::new();
    let mut drow = Vec::new();
    let mut out = Vec::with_capacity((x_hi - x_lo) as usize);
    let mut near = HashMap::new();
    // fast path: same-format copy row by row
    if let Some(s) = src {
        if op == SRCCOPY && same_size && s.bpp == dst.bpp && s.bpp >= 8 && s.masks == dst.masks && (s.bpp != 8 || s.colors == dst.colors) {
            let bpp = s.bpp / 8;
            for y in y_lo..y_hi {
                let syy = sy0 + (y - dy0);
                if syy < 0 || syy as u32 >= s.h {
                    continue;
                }
                let a = (x_lo - dx0 + sx0).max(0);
                let b = (x_hi - dx0 + sx0).min(s.w as i32);
                if a >= b {
                    continue;
                }
                let n = ((b - a) as u32 * bpp) as usize;
                let from = s.row(syy as u32) + a as u32 * bpp;
                let to = dst.row(y as u32) + (a - sx0 + dx0) as u32 * bpp;
                let v = e.g.slice(from, n).to_vec();
                e.g.write(to, &v);
            }
            return;
        }
    }
    for y in y_lo..y_hi {
        let syy = match src {
            Some(s) => match map(y, dy0, dh_abs, sy0, sh_abs, mirror_y, s.h) {
                Some(v) => Some(v),
                None => continue,
            },
            None => None,
        };
        if let (Some(s), Some(syy)) = (src, syy) {
            s.read_row(e, syy, 0, s.w, &mut srow);
        }
        if uses_dst(op) {
            dst.read_row(e, y as u32, x_lo as u32, (x_hi - x_lo) as u32, &mut drow);
        }
        out.clear();
        let mut start = x_lo;
        for x in x_lo..x_hi {
            let sp = match src {
                Some(s) => match map(x, dx0, dw_abs, sx0, sw_abs, mirror_x, s.w) {
                    Some(c) => srow[c as usize],
                    None => {
                        // outside the source: flush and skip this pixel
                        if !out.is_empty() {
                            dst.write_row(e, y as u32, start as u32, &out, &mut near);
                            out.clear();
                        }
                        start = x + 1;
                        continue;
                    }
                },
                None => 0,
            };
            let dp = if uses_dst(op) { drow[(x - x_lo) as usize] } else { 0 };
            out.push(rop(op, sp, dp, pat) & 0xFF_FFFF);
        }
        if !out.is_empty() {
            dst.write_row(e, y as u32, start as u32, &out, &mut near);
        }
    }
}

// ------------------------------------------------------------------- DIBs

/// A canvas over packed DIB bits described by a BITMAPINFO.
fn dib_canvas(e: &Emu, bmi: u32, bits: u32, usage: u32, pal: &[u32]) -> Canvas {
    let hs = e.g.u32(bmi);
    let w = e.g.u32(bmi + 4) as i32;
    let h = e.g.u32(bmi + 8) as i32;
    let bpp = e.g.u16(bmi + 14) as u32;
    let compression = e.g.u32(bmi + 16);
    let used = e.g.u32(bmi + 32);
    let stride = ((w.unsigned_abs() * bpp + 31) / 32) * 4;
    let mut masks = match bpp {
        16 => [0x7C00, 0x03E0, 0x001F],
        _ => [0xFF_0000, 0xFF00, 0xFF],
    };
    let mut colors = Vec::new();
    if compression == 3 {
        // BI_BITFIELDS: masks follow a BITMAPINFOHEADER, or are part of a V4/V5 header
        let at = if hs >= 52 { bmi + 40 } else { bmi + hs };
        masks = [e.g.u32(at), e.g.u32(at + 4), e.g.u32(at + 8)];
    } else if bpp <= 8 {
        let n = if used != 0 { used } else { 1 << bpp };
        for i in 0..n.min(256) {
            if usage == 1 {
                // DIB_PAL_COLORS: indices into the DC's palette
                let k = e.g.u16(bmi + hs + 2 * i) as usize;
                colors.push(pal.get(k).copied().unwrap_or(0));
            } else {
                let q = e.g.u32(bmi + hs + 4 * i);
                colors.push(q & 0xFF_FFFF);
            }
        }
    }
    Canvas { bits, w: w.unsigned_abs(), h: h.unsigned_abs(), stride, bpp, top_down: h < 0, colors, masks, ox: 0, oy: 0 }
}

fn dc_palette(e: &Emu, hdc: u32) -> Vec<u32> {
    let h = e.gdi.dcs.get(&hdc).map_or(0, |d| d.palette);
    match e.gdi.objs.get(&h) {
        Some(Obj::Palette(p)) => p.clone(),
        _ => default_palette(),
    }
}

fn default_palette() -> Vec<u32> {
    // the 20 static system colours
    vec![
        0x000000, 0x800000, 0x008000, 0x808000, 0x000080, 0x800080, 0x008080, 0xC0C0C0, 0xC0DCC0, 0xA6CAF0, 0xFFFBF0, 0xA0A0A4, 0x808080, 0xFF0000, 0x00FF00, 0xFFFF00, 0x0000FF, 0xFF00FF, 0x00FFFF, 0xFFFFFF,
    ]
}

fn new_bitmap(e: &mut Emu, w: u32, h: u32, bpp: u32, top_down: bool, colors: Vec<u32>, masks: [u32; 3], dib: bool, bits: Option<u32>) -> (u32, u32) {
    let stride = ((w * bpp + 31) / 32) * 4;
    let size = (stride * h).max(4);
    let (bits, owned) = match bits {
        Some(b) => (b, false),
        None => {
            let b = e.alloc(size);
            e.g.fill(b, size, 0);
            (b, true)
        }
    };
    let bm = Bitmap { w: w.max(1), h: h.max(1), bpp, stride, bits, top_down, colors, masks, owned, dib };
    (add_obj(e, Obj::Bitmap(bm)), bits)
}

fn bitmap(e: &Emu, h: u32) -> Option<Bitmap> {
    match e.gdi.objs.get(&h) {
        Some(Obj::Bitmap(b)) => Some(b.clone()),
        _ => None,
    }
}

/// Bitmaps a DC can create: 32-bit like the screen (or the surface's format).
fn compatible_bitmap(e: &mut Emu, hdc: u32, w: u32, h: u32) -> u32 {
    let mono = e.gdi.dcs.get(&hdc).is_some_and(|d| !d.window && d.surface == 0 && bitmap(e, d.bitmap).is_none_or(|b| b.bpp == 1));
    if mono && hdc != 0 {
        return new_bitmap(e, w, h, 1, true, vec![0, 0xFF_FFFF], [0; 3], false, None).0;
    }
    new_bitmap(e, w, h, 32, true, Vec::new(), [0xFF_0000, 0xFF00, 0xFF], false, None).0
}

/// SetDIBits / SetDIBitsToDevice band semantics: rows [start, start+lines)
/// of a (bottom-up) DIB.  Returns the band canvas and the top-down y of its first row.
fn dib_band(e: &Emu, bmi: u32, bits: u32, usage: u32, pal: &[u32], start: u32, lines: u32) -> (Canvas, i32) {
    let mut c = dib_canvas(e, bmi, bits, usage, pal);
    let full_h = c.h;
    let lines = lines.min(full_h.saturating_sub(start)).max(1);
    c.h = lines;
    if c.top_down {
        (c, start as i32)
    } else {
        (c, (full_h - start - lines) as i32)
    }
}

fn write_bitmap_info(e: &Emu, bmi: u32, b: &Bitmap) {
    let req_bpp = e.g.u16(bmi + 14) as u32;
    let bpp = if req_bpp == 0 { b.bpp } else { req_bpp };
    e.g.w32(bmi + 4, b.w);
    if req_bpp == 0 {
        e.g.w32(bmi + 8, b.h);
        e.g.w16(bmi + 12, 1);
        e.g.w16(bmi + 14, bpp as u16);
        e.g.w32(bmi + 16, if bpp == 16 || bpp == 32 { 3 } else { 0 });
    }
    e.g.w32(bmi + 20, ((b.w * bpp + 31) / 32) * 4 * b.h);
    if e.g.u32(bmi + 16) == 3 && e.g.u32(bmi) == 40 {
        let m = if bpp == 16 { [0xF800, 0x07E0, 0x001F] } else { [0xFF_0000, 0xFF00, 0xFF] };
        for (i, v) in m.iter().enumerate() {
            e.g.w32(bmi + 40 + 4 * i as u32, *v);
        }
    } else if bpp <= 8 {
        for (i, c) in b.colors.iter().enumerate().take(1 << bpp) {
            e.g.w32(bmi + 40 + 4 * i as u32, *c);
        }
    }
}

// --------------------------------------------------------------- register

fn get_object(e: &mut Emu, h: u32, size: u32, out: u32) -> Ret {
    match e.gdi.objs.get(&h) {
        Some(Obj::Bitmap(b)) => {
            let b = b.clone();
            let need = if b.dib && size >= 84 { 84 } else { 24 };
            if out == 0 {
                return Ret::V(need);
            }
            let words = [0, b.w, b.h, if b.dib { b.stride } else { b.stride }];
            for (i, v) in words.iter().enumerate() {
                e.g.w32(out + 4 * i as u32, *v);
            }
            e.g.w16(out + 16, 1);
            e.g.w16(out + 18, b.bpp as u16);
            e.g.w32(out + 20, if b.dib { b.bits } else { 0 });
            if need == 84 {
                let ih = out + 24;
                e.g.fill(ih, 60, 0);
                e.g.w32(ih, 40);
                e.g.w32(ih + 4, b.w);
                e.g.w32(ih + 8, if b.top_down { (b.h as i32).wrapping_neg() as u32 } else { b.h });
                e.g.w16(ih + 12, 1);
                e.g.w16(ih + 14, b.bpp as u16);
                e.g.w32(ih + 20, b.stride * b.h);
                for (i, m) in b.masks.iter().enumerate() {
                    e.g.w32(out + 64 + 4 * i as u32, *m);
                }
            }
            Ret::V(need.min(size.max(need)))
        }
        Some(Obj::Palette(p)) => {
            let n = p.len() as u32;
            if out != 0 && size >= 2 {
                e.g.w16(out, n as u16);
            }
            Ret::V(2)
        }
        Some(Obj::Brush(c)) => {
            let c = *c;
            if out != 0 && size >= 12 {
                e.g.w32(out, 0);
                e.g.w32(out + 4, c);
                e.g.w32(out + 8, 0);
            }
            Ret::V(12)
        }
        Some(Obj::Font(height)) => {
            let height = *height;
            let n = size.min(60);
            if out != 0 {
                e.g.fill(out, n, 0);
                if n >= 4 {
                    e.g.w32(out, height as u32);
                }
            }
            Ret::V(n)
        }
        _ => {
            if out != 0 {
                e.g.fill(out, size.min(24), 0);
            }
            Ret::V(size.min(24))
        }
    }
}

fn fill_rect(e: &mut Emu, hdc: u32, l: i32, t: i32, r: i32, b: i32, rgb: u32) {
    if let Some(c) = dc_canvas(e, hdc) {
        blit(e, &c, l, t, r - l, b - t, None, 0, 0, 1, 1, 0x00F0_0021, rgb);
        mark_drawn(e, hdc);
    }
}

pub fn fill_rect_brush(e: &mut Emu, hdc: u32, rect: u32, brush: u32) -> Ret {
    let Some(rgb) = brush_rgb(e, brush) else { return Ret::V(1) };
    let (l, t, r, b) = (e.g.u32(rect) as i32, e.g.u32(rect + 4) as i32, e.g.u32(rect + 8) as i32, e.g.u32(rect + 12) as i32);
    fill_rect(e, hdc, l, t, r, b, rgb);
    Ret::V(1)
}

fn bitblt(e: &mut Emu, a: &Args, stretch: bool) -> Ret {
    let hdc = a.get(0);
    let (dx, dy, dw, dh) = (a.i(1), a.i(2), a.i(3), a.i(4));
    let src_dc = a.get(5);
    let (sx, sy) = (a.i(6), a.i(7));
    let (sw, sh, op) = if stretch { (a.i(8), a.i(9), a.get(10)) } else { (dw, dh, a.get(8)) };
    let Some(dst) = dc_canvas(e, hdc) else { return Ret::V(1) };
    let pat = e.gdi.dcs.get(&hdc).and_then(|d| brush_rgb(e, d.brush)).unwrap_or(0xFF_FFFF);
    let src = if src_dc != 0 { dc_canvas(e, src_dc) } else { None };
    if src.is_none() && !matches!(op, 0x00F0_0021 | 0x005A_0049 | 0x0055_0009 | 0x0000_0042 | 0x00FF_0062) {
        return Ret::V(1);
    }
    let (sx, sy) = match &src {
        Some(s) => (sx + s.ox, sy + s.oy),
        None => (0, 0),
    };
    let (sw, sh) = if src.is_some() { (sw, sh) } else { (1, 1) };
    blit(e, &dst, dx, dy, dw, dh, src.as_ref(), sx, sy, sw, sh, op, pat);
    mark_drawn(e, hdc);
    Ret::V(1)
}

pub fn register(r: &mut Registry) {
    // ---------------------------------------------------------------- DCs
    r.sync(G, "CreateCompatibleDC", 1, |e, _| Ret::V(new_dc(e, Dc { bitmap: STOCK_BITMAP, palette: DEFAULT_PALETTE, bk_color: 0xFF_FFFF, ..Default::default() })));
    r.sync(G, "CreateDCA", 4, |e, _| Ret::V(window_dc(e, 0)));
    r.sync(G, "CreateDCW", 4, |e, _| Ret::V(window_dc(e, 0)));
    r.sync(G, "DeleteDC", 1, |e, a| {
        e.gdi.dcs.remove(&a.get(0));
        Ret::V(1)
    });
    r.sync(G, "SelectObject", 2, |e, a| {
        let (hdc, h) = (a.get(0), a.get(1));
        let kind = match e.gdi.objs.get(&h) {
            // selecting a region sets the clip region: no clipping is kept
            Some(Obj::Region(_)) => return Ret::V(2),
            Some(Obj::Bitmap(_)) => 0,
            Some(Obj::Brush(_)) => 1,
            Some(Obj::Pen(_)) => 2,
            Some(Obj::Font(_)) => 3,
            Some(Obj::Palette(_)) => 4,
            None if (STOCK..STOCK + 6).contains(&h) => 1,
            None if (STOCK + 6..STOCK + 9).contains(&h) => 2,
            None if h == STOCK_BITMAP => 0,
            None => 3,
        };
        let Some(d) = e.gdi.dcs.get_mut(&hdc) else { return Ret::V(0) };
        let slot = match kind {
            0 => &mut d.bitmap,
            1 => &mut d.brush,
            2 => &mut d.pen,
            4 => &mut d.palette,
            _ => &mut d.font,
        };
        let prev = std::mem::replace(slot, h);
        Ret::V(if prev == 0 { [STOCK_BITMAP, STOCK, STOCK + 7, STOCK + 13, DEFAULT_PALETTE][kind] } else { prev })
    });
    r.sync(G, "GetCurrentObject", 2, |e, a| {
        let Some(d) = e.gdi.dcs.get(&a.get(0)) else { return Ret::V(0) };
        Ret::V(match a.get(1) {
            1 => d.pen,
            2 => d.brush,
            5 => d.palette,
            6 => d.font,
            7 => d.bitmap,
            _ => 0,
        })
    });
    r.sync(G, "DeleteObject", 1, |e, a| {
        if let Some(Obj::Bitmap(b)) = e.gdi.objs.remove(&a.get(0)) {
            if b.owned {
                e.heap.free(b.bits);
            }
        }
        Ret::V(1)
    });
    r.sync(G, "GetStockObject", 1, |_, a| Ret::V(STOCK + a.get(0)));
    r.sync(G, "CreateSolidBrush", 1, |e, a| Ret::V(add_obj(e, Obj::Brush(a.get(0) & 0xFF_FFFF))));
    r.sync(G, "CreateBrushIndirect", 1, |e, a| {
        let c = e.g.u32(a.get(0) + 4);
        Ret::V(add_obj(e, Obj::Brush(c & 0xFF_FFFF)))
    });
    r.sync(G, "CreatePen", 3, |e, a| Ret::V(add_obj(e, Obj::Pen(a.get(2)))));
    r.sync(G, "CreateFontA", 14, |e, a| Ret::V(add_obj(e, Obj::Font(a.i(0)))));
    r.sync(G, "CreateFontW", 14, |e, a| Ret::V(add_obj(e, Obj::Font(a.i(0)))));
    r.sync(G, "CreateFontIndirectA", 1, |e, a| {
        let h = e.g.u32(a.get(0)) as i32;
        Ret::V(add_obj(e, Obj::Font(h)))
    });
    r.sync(G, "CreateFontIndirectW", 1, |e, a| {
        let h = e.g.u32(a.get(0)) as i32;
        Ret::V(add_obj(e, Obj::Font(h)))
    });
    r.sync(G, "GetTextMetricsA", 2, |e, a| {
        let p = a.get(1);
        e.g.fill(p, 56, 0);
        e.g.w32(p, 16);
        e.g.w32(p + 4, 13);
        e.g.w32(p + 8, 3);
        e.g.w32(p + 20, 7);
        e.g.w32(p + 24, 14);
        e.g.w32(p + 28, 400);
        Ret::V(1)
    });
    r.sync(G, "GetTextExtentPoint32A", 4, |e, a| {
        e.g.w32(a.get(3), 7 * a.get(2));
        e.g.w32(a.get(3) + 4, 16);
        Ret::V(1)
    });
    r.sync(G, "TextOutA", 5, |_, _| Ret::V(1));
    r.sync(G, "SetBkMode", 2, |_, _| Ret::V(1));
    r.sync(G, "SetTextColor", 2, |e, a| {
        let Some(d) = e.gdi.dcs.get_mut(&a.get(0)) else { return Ret::V(0) };
        Ret::V(std::mem::replace(&mut d.text_color, a.get(1)))
    });
    r.sync(G, "SetBkColor", 2, |e, a| {
        let Some(d) = e.gdi.dcs.get_mut(&a.get(0)) else { return Ret::V(0) };
        Ret::V(std::mem::replace(&mut d.bk_color, a.get(1)))
    });
    r.sync(G, "IntersectClipRect", 5, |_, _| Ret::V(2));
    // ------------------------------------------- clipping and coordinates
    // DCs keep no clip region or transform: the clip box is the whole surface
    r.sync(G, "GetClipBox", 2, |e, a| {
        let (w, h) = dc_canvas(e, a.get(0)).map_or((0, 0), |c| (c.w, c.h));
        for (i, v) in [0, 0, w, h].iter().enumerate() {
            e.g.w32(a.get(1) + 4 * i as u32, *v);
        }
        Ret::V(2) // SIMPLEREGION
    });
    r.sync(G, "GetClipRgn", 2, |_, _| Ret::V(0));
    r.sync(G, "SelectClipRgn", 2, |_, _| Ret::V(2));
    r.sync(G, "ExtSelectClipRgn", 3, |_, _| Ret::V(2));
    r.sync(G, "ExcludeClipRect", 5, |_, _| Ret::V(2));
    r.sync(G, "SaveDC", 1, |_, _| Ret::V(1));
    r.sync(G, "RestoreDC", 2, |_, _| Ret::V(1));
    for name in ["SetViewportOrgEx", "SetWindowOrgEx", "GetViewportOrgEx", "GetWindowOrgEx", "OffsetViewportOrgEx", "OffsetWindowOrgEx"] {
        r.sync(G, name, if name.starts_with("Get") { 2 } else { 4 }, |e, a| {
            // the previous origin (always 0, 0)
            let out = if a.v.len() > 3 { a.get(3) } else { a.get(1) };
            if out != 0 {
                e.g.w32(out, 0);
                e.g.w32(out + 4, 0);
            }
            Ret::V(1)
        });
    }
    r.sync(G, "SetMapMode", 2, |_, _| Ret::V(1));
    r.sync(G, "GetMapMode", 1, |_, _| Ret::V(1));
    r.sync(G, "SetROP2", 2, |_, _| Ret::V(13));
    r.sync(G, "GetROP2", 1, |_, _| Ret::V(13));
    r.sync(G, "SetTextAlign", 2, |_, _| Ret::V(0));
    r.sync(G, "SetBrushOrgEx", 4, |_, _| Ret::V(1));
    r.sync(G, "CreateRectRgn", 4, |e, a| Ret::V(add_obj(e, Obj::Region([a.i(0), a.i(1), a.i(2), a.i(3)]))));
    r.sync(G, "CreateRectRgnIndirect", 1, |e, a| {
        let p = a.get(0);
        let r = [e.g.u32(p) as i32, e.g.u32(p + 4) as i32, e.g.u32(p + 8) as i32, e.g.u32(p + 12) as i32];
        Ret::V(add_obj(e, Obj::Region(r)))
    });
    r.sync(G, "SetRectRgn", 5, |e, a| {
        if let Some(Obj::Region(r)) = e.gdi.objs.get_mut(&a.get(0)) {
            *r = [a.i(1), a.i(2), a.i(3), a.i(4)];
        }
        Ret::V(1)
    });
    r.sync(G, "OffsetRgn", 3, |e, a| {
        if let Some(Obj::Region(r)) = e.gdi.objs.get_mut(&a.get(0)) {
            *r = [r[0] + a.i(1), r[1] + a.i(2), r[2] + a.i(1), r[3] + a.i(2)];
        }
        Ret::V(2)
    });
    r.sync(G, "GetRgnBox", 2, |e, a| {
        let r = match e.gdi.objs.get(&a.get(0)) {
            Some(Obj::Region(r)) => *r,
            _ => return Ret::V(0),
        };
        for (i, v) in r.iter().enumerate() {
            e.g.w32(a.get(1) + 4 * i as u32, *v as u32);
        }
        Ret::V(if r[0] >= r[2] || r[1] >= r[3] { 1 } else { 2 })
    });
    // CombineRgn(dst, a, b, mode): bounding boxes (RGN_AND intersects, others unite)
    r.sync(G, "CombineRgn", 4, |e, a| {
        let get = |e: &Emu, h: u32| match e.gdi.objs.get(&h) {
            Some(Obj::Region(r)) => Some(*r),
            _ => None,
        };
        let (x, y) = (get(e, a.get(1)), get(e, a.get(2)));
        let out = match (a.get(3), x, y) {
            (1, Some(x), Some(y)) => [x[0].max(y[0]), x[1].max(y[1]), x[2].min(y[2]), x[3].min(y[3])],
            (5, Some(x), _) => x,
            (4, Some(x), _) => x, // RGN_DIFF: approximated by the first region
            (_, Some(x), Some(y)) => [x[0].min(y[0]), x[1].min(y[1]), x[2].max(y[2]), x[3].max(y[3])],
            (_, Some(x), None) => x,
            _ => [0; 4],
        };
        if let Some(Obj::Region(r)) = e.gdi.objs.get_mut(&a.get(0)) {
            *r = out;
        }
        Ret::V(if out[0] >= out[2] || out[1] >= out[3] { 1 } else { 2 })
    });
    r.sync(G, "PtInRegion", 3, |e, a| {
        Ret::V(match e.gdi.objs.get(&a.get(0)) {
            Some(Obj::Region(r)) => (a.i(1) >= r[0] && a.i(1) < r[2] && a.i(2) >= r[1] && a.i(2) < r[3]) as u32,
            _ => 0,
        })
    });
    r.sync(G, "SetStretchBltMode", 2, |_, _| Ret::V(1));
    r.sync(G, "GdiFlush", 0, |_, _| Ret::V(1));
    r.sync(G, "GetObjectA", 3, |e, a| get_object(e, a.get(0), a.get(1), a.get(2)));
    r.sync(G, "GetObjectW", 3, |e, a| get_object(e, a.get(0), a.get(1), a.get(2)));
    r.sync(G, "GetObjectType", 1, |e, a| {
        Ret::V(match e.gdi.objs.get(&a.get(0)) {
            Some(Obj::Pen(_)) => 1,
            Some(Obj::Brush(_)) => 2,
            Some(Obj::Palette(_)) => 5,
            Some(Obj::Font(_)) => 6,
            Some(Obj::Bitmap(_)) => 7,
            Some(Obj::Region(_)) => 8,
            None if e.gdi.dcs.contains_key(&a.get(0)) => 3,
            None => 0,
        })
    });
    r.sync(G, "GetDeviceCaps", 2, |_, a| {
        Ret::V(match a.get(1) {
            8 => super::user32::SCREEN_W,
            10 => super::user32::SCREEN_H,
            12 => 32,
            14 => 1,
            24 => u32::MAX, // NUMCOLORS: more than 256
            38 => 0x7E99,   // RASTERCAPS without RC_PALETTE
            88 | 90 => 96,
            104 => 0,       // SIZEPALETTE
            116 => 60,
            _ => 0,
        })
    });
    // ------------------------------------------------------------ bitmaps
    r.sync(G, "CreateCompatibleBitmap", 3, |e, a| Ret::V(compatible_bitmap(e, a.get(0), a.get(1), a.get(2))));
    r.sync(G, "CreateDiscardableBitmap", 3, |e, a| Ret::V(compatible_bitmap(e, a.get(0), a.get(1), a.get(2))));
    r.sync(G, "CreateBitmap", 5, |e, a| {
        let (w, h, bpp) = (a.get(0), a.get(1), a.get(3).max(1));
        let colors = if bpp == 1 { vec![0, 0xFF_FFFF] } else { Vec::new() };
        let masks = if bpp == 16 { [0x7C00, 0x03E0, 0x001F] } else { [0xFF_0000, 0xFF00, 0xFF] };
        let (hb, bits) = new_bitmap(e, w, h, bpp, true, colors, masks, false, None);
        if a.get(4) != 0 {
            // CreateBitmap rows are WORD aligned
            let src_stride = ((w * bpp + 15) / 16) * 2;
            let dst_stride = ((w * bpp + 31) / 32) * 4;
            for y in 0..h {
                let row = e.g.slice(a.get(4) + y * src_stride, src_stride as usize).to_vec();
                e.g.write(bits + y * dst_stride, &row);
            }
        }
        Ret::V(hb)
    });
    r.sync(G, "CreateDIBSection", 6, |e, a| {
        let (hdc, bmi, usage, out) = (a.get(0), a.get(1), a.get(2), a.get(3));
        let pal = dc_palette(e, hdc);
        let c = dib_canvas(e, bmi, 0, usage, &pal);
        let bits = if a.get(4) != 0 {
            // file mapping section: the view starts at the offset
            let view = match e.objects.map.get(&a.get(4)) {
                Some(super::Object::Mapping { view, .. }) => *view,
                _ => 0,
            };
            (view != 0).then_some(view + a.get(5))
        } else {
            None
        };
        let (hb, bits) = new_bitmap(e, c.w, c.h, c.bpp, c.top_down, c.colors, c.masks, true, bits);
        if out != 0 {
            e.g.w32(out, bits);
        }
        Ret::V(hb)
    });
    r.sync(G, "CreateDIBitmap", 6, |e, a| {
        let (hdc, bih, init, bits, bmi, usage) = (a.get(0), a.get(1), a.get(2), a.get(3), a.get(4), a.get(5));
        let w = e.g.u32(bih + 4);
        let h = (e.g.u32(bih + 8) as i32).unsigned_abs();
        let hb = compatible_bitmap(e, if hdc == 0 { 0 } else { hdc }, w, h);
        if init & 4 != 0 && bits != 0 && bmi != 0 {
            let pal = dc_palette(e, hdc);
            let src = dib_canvas(e, bmi, bits, usage, &pal);
            if let Some(b) = bitmap(e, hb) {
                blit(e, &Canvas::from_bitmap(&b), 0, 0, w as i32, h as i32, Some(&src), 0, 0, w as i32, h as i32, SRCCOPY, 0);
            }
        }
        Ret::V(hb)
    });
    r.sync(G, "GetDIBits", 7, |e, a| {
        let (hdc, hb, start, lines, out, bmi, usage) = (a.get(0), a.get(1), a.get(2), a.get(3), a.get(4), a.get(5), a.get(6));
        let Some(b) = bitmap(e, hb) else { return Ret::V(0) };
        if out == 0 {
            write_bitmap_info(e, bmi, &b);
            return Ret::V(b.h);
        }
        if e.g.u16(bmi + 14) == 0 {
            write_bitmap_info(e, bmi, &b);
        }
        let pal = dc_palette(e, hdc);
        // the caller's format; for <= 8 bpp it also gets the colour table
        if e.g.u16(bmi + 14) as u32 <= 8 && e.g.u32(bmi + 16) == 0 {
            let n = 1u32 << e.g.u16(bmi + 14);
            for i in 0..n {
                let c = if b.bpp <= 8 { b.colors.get(i as usize).copied().unwrap_or(0) } else { pal.get(i as usize).copied().unwrap_or(0) };
                e.g.w32(bmi + 40 + 4 * i, c);
            }
        }
        let (dst, top) = dib_band(e, bmi, out, usage, &pal, start, lines);
        let src = Canvas::from_bitmap(&b);
        blit(e, &dst, 0, 0, dst.w as i32, dst.h as i32, Some(&src), 0, top, dst.w as i32, dst.h as i32, SRCCOPY, 0);
        Ret::V(dst.h)
    });
    r.sync(G, "SetDIBits", 7, |e, a| {
        let (hdc, hb, start, lines, bits, bmi, usage) = (a.get(0), a.get(1), a.get(2), a.get(3), a.get(4), a.get(5), a.get(6));
        let Some(b) = bitmap(e, hb) else { return Ret::V(0) };
        let pal = dc_palette(e, hdc);
        let (src, top) = dib_band(e, bmi, bits, usage, &pal, start, lines);
        let dst = Canvas::from_bitmap(&b);
        blit(e, &dst, 0, top, src.w as i32, src.h as i32, Some(&src), 0, 0, src.w as i32, src.h as i32, SRCCOPY, 0);
        Ret::V(src.h)
    });
    r.sync(G, "SetDIBitsToDevice", 12, |e, a| {
        let hdc = a.get(0);
        let (dx, dy, w, h, sx, sy) = (a.i(1), a.i(2), a.i(3), a.i(4), a.i(5), a.i(6));
        let (start, lines, bits, bmi, usage) = (a.get(7), a.get(8), a.get(9), a.get(10), a.get(11));
        let Some(dst) = dc_canvas(e, hdc) else { return Ret::V(0) };
        let pal = dc_palette(e, hdc);
        let full = dib_canvas(e, bmi, bits, usage, &pal);
        let (src, top) = dib_band(e, bmi, bits, usage, &pal, start, lines);
        // bottom-up DIBs measure ySrc from the bottom edge
        let sy_top = if full.top_down { sy } else { full.h as i32 - sy - h };
        blit(e, &dst, dx, dy, w, h, Some(&src), sx, sy_top - top, w, h, SRCCOPY, 0);
        mark_drawn(e, hdc);
        Ret::V(src.h)
    });
    r.sync(G, "StretchDIBits", 13, |e, a| {
        let hdc = a.get(0);
        let (dx, dy, dw, dh, sx, sy, sw, sh) = (a.i(1), a.i(2), a.i(3), a.i(4), a.i(5), a.i(6), a.i(7), a.i(8));
        let (bits, bmi, usage, op) = (a.get(9), a.get(10), a.get(11), a.get(12));
        let Some(dst) = dc_canvas(e, hdc) else { return Ret::V(0) };
        let pal = dc_palette(e, hdc);
        let src = dib_canvas(e, bmi, bits, usage, &pal);
        let sy_top = if src.top_down { sy } else { src.h as i32 - sy - sh };
        let pat = e.gdi.dcs.get(&hdc).and_then(|d| brush_rgb(e, d.brush)).unwrap_or(0xFF_FFFF);
        blit(e, &dst, dx, dy, dw, dh, Some(&src), sx, sy_top, sw, sh, op, pat);
        mark_drawn(e, hdc);
        Ret::V(sh.unsigned_abs())
    });
    r.sync(G, "BitBlt", 9, |e, a| bitblt(e, a, false));
    r.sync(G, "StretchBlt", 11, |e, a| bitblt(e, a, true));
    r.sync(G, "PatBlt", 6, |e, a| {
        let hdc = a.get(0);
        let Some(dst) = dc_canvas(e, hdc) else { return Ret::V(1) };
        let pat = e.gdi.dcs.get(&hdc).and_then(|d| brush_rgb(e, d.brush)).unwrap_or(0xFF_FFFF);
        blit(e, &dst, a.i(1), a.i(2), a.i(3), a.i(4), None, 0, 0, 1, 1, a.get(5), pat);
        mark_drawn(e, hdc);
        Ret::V(1)
    });
    r.sync(G, "GetPixel", 3, |e, a| {
        let Some(c) = dc_canvas(e, a.get(0)) else { return Ret::V(u32::MAX) };
        let (x, y) = (a.i(1) + c.ox, a.i(2) + c.oy);
        if x < 0 || y < 0 || x as u32 >= c.w || y as u32 >= c.h {
            return Ret::V(u32::MAX);
        }
        let mut px = Vec::new();
        c.read_row(e, y as u32, x as u32, 1, &mut px);
        Ret::V(colorref_rgb(px[0]))
    });
    r.sync(G, "SetPixel", 4, |e, a| {
        let rgb = colorref_rgb(a.get(3));
        fill_rect(e, a.get(0), a.i(1), a.i(2), a.i(1) + 1, a.i(2) + 1, rgb);
        Ret::V(a.get(3))
    });
    r.sync(G, "Rectangle", 5, |e, a| {
        let hdc = a.get(0);
        if let Some(rgb) = e.gdi.dcs.get(&hdc).and_then(|d| brush_rgb(e, d.brush)) {
            fill_rect(e, hdc, a.i(1), a.i(2), a.i(3), a.i(4), rgb);
        }
        Ret::V(1)
    });
    // ----------------------------------------------------------- palettes
    r.sync(G, "CreatePalette", 1, |e, a| {
        let lp = a.get(0);
        let n = e.g.u16(lp + 2) as u32;
        let p = (0..n).map(|i| {
            let v = e.g.u32(lp + 4 + 4 * i);
            (v & 0xFF) << 16 | (v & 0xFF00) | (v >> 16 & 0xFF)
        });
        let p: Vec<u32> = p.collect();
        Ret::V(add_obj(e, Obj::Palette(p)))
    });
    r.sync(G, "SelectPalette", 3, |e, a| {
        let Some(d) = e.gdi.dcs.get_mut(&a.get(0)) else { return Ret::V(0) };
        Ret::V(std::mem::replace(&mut d.palette, a.get(1)))
    });
    r.sync(G, "RealizePalette", 1, |e, a| {
        let n = dc_palette(e, a.get(0)).len() as u32;
        Ret::V(n)
    });
    for name in ["SetPaletteEntries", "AnimatePalette"] {
        r.sync(G, name, 4, |e, a| {
            let (h, start, n, src) = (a.get(0), a.get(1), a.get(2), a.get(3));
            let vals: Vec<u32> = (0..n).map(|i| {
                let v = e.g.u32(src + 4 * i);
                (v & 0xFF) << 16 | (v & 0xFF00) | (v >> 16 & 0xFF)
            }).collect();
            let Some(Obj::Palette(p)) = e.gdi.objs.get_mut(&h) else { return Ret::V(0) };
            for (i, v) in vals.into_iter().enumerate() {
                if let Some(slot) = p.get_mut(start as usize + i) {
                    *slot = v;
                }
            }
            Ret::V(n)
        });
    }
    r.sync(G, "GetPaletteEntries", 4, |e, a| {
        let (h, start, n, out) = (a.get(0), a.get(1), a.get(2), a.get(3));
        let p = match e.gdi.objs.get(&h) {
            Some(Obj::Palette(p)) => p.clone(),
            _ if h == DEFAULT_PALETTE => default_palette(),
            _ => return Ret::V(0),
        };
        if out == 0 {
            return Ret::V(p.len() as u32);
        }
        let mut k = 0;
        for i in start..(start + n).min(p.len() as u32) {
            let c = p[i as usize];
            e.g.w32(out + 4 * (i - start), (c >> 16 & 0xFF) | (c & 0xFF00) | (c & 0xFF) << 16);
            k += 1;
        }
        Ret::V(k)
    });
    // a true-colour display has no system palette
    r.sync(G, "GetSystemPaletteEntries", 4, |_, _| Ret::V(0));
    r.sync(G, "GetSystemPaletteUse", 1, |_, _| Ret::V(1));
    r.sync(G, "SetSystemPaletteUse", 2, |_, _| Ret::V(1));
    r.sync(G, "UnrealizeObject", 1, |_, _| Ret::V(1));
    r.sync(G, "GetNearestColor", 2, |_, a| Ret::V(a.get(1)));
    r.sync(G, "SetDIBColorTable", 4, |e, a| {
        let (hdc, start, n, src) = (a.get(0), a.get(1), a.get(2), a.get(3));
        let hb = e.gdi.dcs.get(&hdc).map_or(0, |d| d.bitmap);
        let vals: Vec<u32> = (0..n).map(|i| e.g.u32(src + 4 * i) & 0xFF_FFFF).collect();
        let Some(Obj::Bitmap(b)) = e.gdi.objs.get_mut(&hb) else { return Ret::V(0) };
        let size = 1usize << b.bpp.min(8);
        if b.colors.len() < size {
            b.colors.resize(size, 0);
        }
        let mut k = 0;
        for (i, v) in vals.into_iter().enumerate() {
            if let Some(slot) = b.colors.get_mut(start as usize + i) {
                *slot = v;
                k += 1;
            }
        }
        Ret::V(k)
    });
    r.sync(G, "GetDIBColorTable", 4, |e, a| {
        let (hdc, start, n, out) = (a.get(0), a.get(1), a.get(2), a.get(3));
        let hb = e.gdi.dcs.get(&hdc).map_or(0, |d| d.bitmap);
        let Some(b) = bitmap(e, hb) else { return Ret::V(0) };
        let mut k = 0;
        for i in start..(start + n).min(b.colors.len() as u32) {
            e.g.w32(out + 4 * (i - start), b.colors[i as usize]);
            k += 1;
        }
        Ret::V(k)
    });
    // ------------------------------------------------------------- gamma
    r.sync(G, "GetDeviceGammaRamp", 2, |e, a| {
        let ramp: Vec<u16> = if e.gdi.gamma.len() == 768 { e.gdi.gamma.clone() } else { (0..768).map(|i| ((i % 256) * 257) as u16).collect() };
        for (i, v) in ramp.iter().enumerate() {
            e.g.w16(a.get(1) + 2 * i as u32, *v);
        }
        Ret::V(1)
    });
    r.sync(G, "SetDeviceGammaRamp", 2, |e, a| {
        e.gdi.gamma = (0..768).map(|i| e.g.u16(a.get(1) + 2 * i)).collect();
        Ret::V(1)
    });
}
