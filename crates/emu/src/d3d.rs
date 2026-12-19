//! Direct3D 7 (immediate mode) in software.
//!
//! IDirect3D7 comes from IDirectDraw7::QueryInterface; devices render into
//! DirectDraw surfaces (render target, textures, Z-buffer) with a triangle
//! rasterizer: pre-transformed (XYZRHW) or transformed (XYZ) vertices,
//! perspective-correct interpolation, two texture stages, point/bilinear
//! sampling, colour key, alpha test, blending and an optional Z test.

use std::collections::HashMap;

use crate::api::{call_guest, ApiDef, ApiFn, Args, Conv, Ret};
use crate::gfx::{new_object, vtable_in, PixFmt, Surface};
use crate::process::{with, Emu};

pub(crate) mod fast;

const D3D_OK: u32 = 0;
const E_NOINTERFACE: u32 = 0x8000_4002;
const DDERR_INVALIDPARAMS: u32 = 0x8007_0057;
const DDERR_GENERIC: u32 = 0x8000_4005;

// render states
const RS_ZENABLE: u32 = 7;
const RS_SHADEMODE: u32 = 9;
const RS_ZWRITEENABLE: u32 = 14;
const RS_ALPHATESTENABLE: u32 = 15;
const RS_SRCBLEND: u32 = 19;
const RS_DESTBLEND: u32 = 20;
const RS_CULLMODE: u32 = 22;
const RS_ZFUNC: u32 = 23;
const RS_ALPHAREF: u32 = 24;
const RS_ALPHAFUNC: u32 = 25;
const RS_ALPHABLENDENABLE: u32 = 27;
const RS_SPECULARENABLE: u32 = 29;
const RS_COLORKEYENABLE: u32 = 41;
const RS_TEXTUREFACTOR: u32 = 60;
const RS_LIGHTING: u32 = 137;
// texture stage states
const TSS_COLOROP: usize = 1;
const TSS_COLORARG1: usize = 2;
const TSS_COLORARG2: usize = 3;
const TSS_ALPHAOP: usize = 4;
const TSS_ALPHAARG1: usize = 5;
const TSS_ALPHAARG2: usize = 6;
const TSS_TEXCOORDINDEX: usize = 11;
const TSS_ADDRESS: usize = 12;
const TSS_ADDRESSU: usize = 13;
const TSS_ADDRESSV: usize = 14;
const TSS_MAGFILTER: usize = 16;
const TSS_MINFILTER: usize = 17;

#[derive(Clone)]
pub struct Device {
    pub d3d: u32,
    pub target: u32,
    pub rs: Vec<u32>,
    pub tss: [[u32; 32]; 8],
    pub tex: [u32; 8],
    /// x, y, width, height, min z, max z
    pub vp: [f32; 6],
    pub world: [f32; 16],
    pub view: [f32; 16],
    pub proj: [f32; 16],
}

pub struct VertexBuffer {
    pub fvf: u32,
    pub count: u32,
    pub bits: u32,
}

#[derive(Default)]
pub struct D3d {
    pub devices: HashMap<u32, Device>,
    pub vbs: HashMap<u32, VertexBuffer>,
    /// Z values of Z-buffer surfaces (kept as f32 on the host)
    pub zdata: HashMap<u32, Vec<f32>>,
    /// IDirect3D7 object -> the IDirectDraw7 it came from
    pub d3d_of: HashMap<u32, u32>,
    /// last --trace=d3dstats report
    pub stats_at: f64,
    /// states already reported by --trace=d3dpath
    pub logged: std::collections::HashSet<String>,
}

const IDENTITY: [f32; 16] = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];

fn default_device(d3d: u32, target: u32, w: u32, h: u32) -> Device {
    let mut rs = vec![0u32; 256];
    rs[RS_ZENABLE as usize] = 0;
    rs[RS_ZWRITEENABLE as usize] = 1;
    rs[RS_SHADEMODE as usize] = 2;
    rs[RS_SRCBLEND as usize] = 2;
    rs[RS_DESTBLEND as usize] = 1;
    rs[RS_CULLMODE as usize] = 3;
    rs[RS_ZFUNC as usize] = 4;
    rs[RS_ALPHAFUNC as usize] = 8;
    rs[RS_TEXTUREFACTOR as usize] = 0xFFFF_FFFF;
    rs[RS_LIGHTING as usize] = 1;
    rs[141] = 1; // COLORVERTEX
    let mut tss = [[0u32; 32]; 8];
    for (i, s) in tss.iter_mut().enumerate() {
        s[TSS_COLOROP] = if i == 0 { 4 } else { 1 };
        s[TSS_COLORARG1] = 2;
        s[TSS_COLORARG2] = 1;
        s[TSS_ALPHAOP] = if i == 0 { 2 } else { 1 };
        s[TSS_ALPHAARG1] = 2;
        s[TSS_ALPHAARG2] = 1;
        s[TSS_TEXCOORDINDEX] = i as u32;
        s[TSS_ADDRESS] = 1;
        s[TSS_ADDRESSU] = 1;
        s[TSS_ADDRESSV] = 1;
        s[TSS_MAGFILTER] = 1;
        s[TSS_MINFILTER] = 1;
    }
    Device { d3d, target, rs, tss, tex: [0; 8], vp: [0., 0., w as f32, h as f32, 0., 1.], world: IDENTITY, view: IDENTITY, proj: IDENTITY }
}

// --------------------------------------------------------------- pixels

/// texel/pixel at byte offset "o" of a surface's memory as [r, g, b, a] in 0..1
#[inline]
fn decode(mem: &[u8], o: usize, bpp: u32, fmt: PixFmt) -> [f32; 4] {
    const K5: f32 = 1.0 / 31.0;
    const K6: f32 = 1.0 / 63.0;
    const K4: f32 = 1.0 / 15.0;
    const K8: f32 = 1.0 / 255.0;
    if bpp == 4 {
        let (b, g, r, a) = (mem[o], mem[o + 1], mem[o + 2], mem[o + 3]);
        let a = if fmt == PixFmt::Argb8888 { a as f32 * K8 } else { 1.0 };
        return [r as f32 * K8, g as f32 * K8, b as f32 * K8, a];
    }
    let v = u16::from_le_bytes([mem[o], mem[o + 1]]) as u32;
    match fmt {
        PixFmt::Argb1555 | PixFmt::Xrgb1555 => {
            let a = if fmt == PixFmt::Argb1555 { (v >> 15) as f32 } else { 1.0 };
            [((v >> 10) & 31) as f32 * K5, ((v >> 5) & 31) as f32 * K5, (v & 31) as f32 * K5, a]
        }
        PixFmt::Argb4444 => [((v >> 8) & 15) as f32 * K4, ((v >> 4) & 15) as f32 * K4, (v & 15) as f32 * K4, (v >> 12) as f32 * K4],
        _ => [((v >> 11) & 31) as f32 * K5, ((v >> 5) & 63) as f32 * K6, (v & 31) as f32 * K5, 1.0],
    }
}

#[inline]
fn encode(mem: &mut [u8], o: usize, bpp: u32, fmt: PixFmt, c: [f32; 4]) {
    let q = |x: f32, m: f32| (x.clamp(0.0, 1.0) * m + 0.5) as u32;
    if bpp == 4 {
        mem[o] = q(c[2], 255.) as u8;
        mem[o + 1] = q(c[1], 255.) as u8;
        mem[o + 2] = q(c[0], 255.) as u8;
        mem[o + 3] = if fmt == PixFmt::Argb8888 { q(c[3], 255.) as u8 } else { 0xFF };
        return;
    }
    let v = match fmt {
        PixFmt::Argb1555 => (q(c[3], 1.) << 15) | (q(c[0], 31.) << 10) | (q(c[1], 31.) << 5) | q(c[2], 31.),
        PixFmt::Xrgb1555 => 0x8000 | (q(c[0], 31.) << 10) | (q(c[1], 31.) << 5) | q(c[2], 31.),
        PixFmt::Argb4444 => (q(c[3], 15.) << 12) | (q(c[0], 15.) << 8) | (q(c[1], 15.) << 4) | q(c[2], 15.),
        _ => (q(c[0], 31.) << 11) | (q(c[1], 63.) << 5) | q(c[2], 31.),
    };
    mem[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
}

fn argb(c: u32) -> [f32; 4] {
    const K8: f32 = 1.0 / 255.0;
    [((c >> 16) & 0xFF) as f32 * K8, ((c >> 8) & 0xFF) as f32 * K8, (c & 0xFF) as f32 * K8, (c >> 24) as f32 * K8]
}

// ------------------------------------------------------------- vertices

#[derive(Clone, Copy, Default)]
struct Vtx {
    x: f32,
    y: f32,
    z: f32,
    rhw: f32,
    diffuse: [f32; 4],
    specular: [f32; 4],
    uv: [[f32; 2]; 8],
}

/// Byte offsets in an FVF vertex: (stride, diffuse, specular, first texcoord, texcoord sizes)
struct Layout {
    stride: u32,
    pos: u32,
    rhw: bool,
    diffuse: Option<u32>,
    specular: Option<u32>,
    tex: Vec<u32>,
}

fn layout(fvf: u32) -> Layout {
    let mut o = 0;
    let rhw = fvf & 0xE == 0x4;
    o += match fvf & 0xE {
        0x2 => 12,
        0x4 => 16,
        0x6 => 16,
        0x8 => 20,
        0xA => 24,
        0xC => 28,
        0xE => 32,
        _ => 12,
    };
    if fvf & 0x10 != 0 {
        o += 12;
    }
    if fvf & 0x20 != 0 {
        o += 4;
    }
    let diffuse = (fvf & 0x40 != 0).then(|| {
        o += 4;
        o - 4
    });
    let specular = (fvf & 0x80 != 0).then(|| {
        o += 4;
        o - 4
    });
    let n = (fvf >> 8) & 0xF;
    let mut tex = Vec::new();
    for i in 0..n {
        tex.push(o);
        let size = match (fvf >> (16 + 2 * i)) & 3 {
            0 => 8,
            1 => 12,
            2 => 16,
            _ => 4,
        };
        o += size;
    }
    Layout { stride: o, pos: 0, rhw, diffuse, specular, tex }
}

fn mat_mul(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut r = [0f32; 16];
    for i in 0..4 {
        for j in 0..4 {
            r[i * 4 + j] = (0..4).map(|k| a[i * 4 + k] * b[k * 4 + j]).sum();
        }
    }
    r
}

/// Read and transform "n" vertices starting at guest address "p".
fn fetch(e: &Emu, dev: &Device, fvf: u32, p: u32, n: u32) -> Vec<Vtx> {
    let l = layout(fvf);
    let f = |a: u32| f32::from_bits(e.g.u32(a));
    let wvp = if l.rhw { IDENTITY } else { mat_mul(&mat_mul(&dev.world, &dev.view), &dev.proj) };
    let lit = !l.rhw && dev.rs[RS_LIGHTING as usize] != 0;
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let b = p + i * l.stride;
        let mut v = Vtx::default();
        let (x, y, z) = (f(b + l.pos), f(b + l.pos + 4), f(b + l.pos + 8));
        if l.rhw {
            (v.x, v.y, v.z, v.rhw) = (x, y, z, f(b + 12));
            if v.rhw == 0.0 {
                v.rhw = 1.0;
            }
        } else {
            let m = &wvp;
            let cx = x * m[0] + y * m[4] + z * m[8] + m[12];
            let cy = x * m[1] + y * m[5] + z * m[9] + m[13];
            let cz = x * m[2] + y * m[6] + z * m[10] + m[14];
            let cw = x * m[3] + y * m[7] + z * m[11] + m[15];
            let rhw = if cw.abs() < 1e-12 { 0.0 } else { 1.0 / cw };
            let [vx, vy, vw, vh, z0, z1] = dev.vp;
            v.x = vx + (1.0 + cx * rhw) * vw * 0.5;
            v.y = vy + (1.0 - cy * rhw) * vh * 0.5;
            v.z = z0 + cz * rhw * (z1 - z0);
            v.rhw = rhw;
        }
        v.diffuse = match l.diffuse {
            Some(o) => argb(e.g.u32(b + o)),
            None => [1.0; 4],
        };
        if lit && l.diffuse.is_none() {
            v.diffuse = [1.0; 4];
        }
        v.specular = match l.specular {
            Some(o) => argb(e.g.u32(b + o)),
            None => [0.0, 0.0, 0.0, 1.0],
        };
        for (k, &o) in l.tex.iter().enumerate() {
            v.uv[k] = [f(b + o), f(b + o + 4)];
        }
        out.push(v);
    }
    out
}

/// Triangles (as vertex index triples) of a primitive.
fn triangles(kind: u32, n: usize) -> Vec<[usize; 3]> {
    match kind {
        4 => (0..n / 3).map(|i| [3 * i, 3 * i + 1, 3 * i + 2]).collect(),
        5 => (2..n).map(|i| if i % 2 == 0 { [i - 2, i - 1, i] } else { [i - 1, i - 2, i] }).collect(),
        6 => (2..n).map(|i| [0, i - 1, i]).collect(),
        _ => Vec::new(),
    }
}

// ------------------------------------------------------------ rasterizer

struct Tex<'a> {
    mem: &'a [u8],
    w: u32,
    h: u32,
    pitch: u32,
    bpp: u32,
    fmt: PixFmt,
    key: Option<(u32, u32)>,
}

impl Tex<'_> {
    fn texel(&self, x: i32, y: i32, au: u32, av: u32, keyed: bool) -> [f32; 4] {
        let wrap = |c: i32, n: u32, mode: u32| -> u32 {
            let n = n as i32;
            (match mode {
                2 => {
                    let p = c.rem_euclid(2 * n);
                    if p >= n { 2 * n - 1 - p } else { p }
                }
                3 | 4 => c.clamp(0, n - 1),
                _ => c.rem_euclid(n),
            }) as u32
        };
        let (x, y) = (wrap(x, self.w, au), wrap(y, self.h, av));
        let o = (y * self.pitch + x * self.bpp) as usize;
        if keyed {
            if let Some((lo, hi)) = self.key {
                let raw = if self.bpp == 4 { u32::from_le_bytes(self.mem[o..o + 4].try_into().unwrap()) & 0xFF_FFFF } else { u16::from_le_bytes([self.mem[o], self.mem[o + 1]]) as u32 };
                if raw >= lo & if self.bpp == 4 { 0xFF_FFFF } else { 0xFFFF } && raw <= hi & if self.bpp == 4 { 0xFF_FFFF } else { 0xFFFF } {
                    return [0.0; 4];
                }
            }
        }
        decode(self.mem, o, self.bpp, self.fmt)
    }
    fn sample(&self, u: f32, v: f32, linear: bool, au: u32, av: u32, keyed: bool) -> [f32; 4] {
        if !linear {
            return self.texel((u * self.w as f32).floor() as i32, (v * self.h as f32).floor() as i32, au, av, keyed);
        }
        let fx = u * self.w as f32 - 0.5;
        let fy = v * self.h as f32 - 0.5;
        let (x0, y0) = (fx.floor(), fy.floor());
        let (tx, ty) = (fx - x0, fy - y0);
        let (x0, y0) = (x0 as i32, y0 as i32);
        let c00 = self.texel(x0, y0, au, av, keyed);
        let c10 = self.texel(x0 + 1, y0, au, av, keyed);
        let c01 = self.texel(x0, y0 + 1, au, av, keyed);
        let c11 = self.texel(x0 + 1, y0 + 1, au, av, keyed);
        let mut r = [0f32; 4];
        for i in 0..4 {
            let a = c00[i] + (c10[i] - c00[i]) * tx;
            let b = c01[i] + (c11[i] - c01[i]) * tx;
            r[i] = a + (b - a) * ty;
        }
        r
    }
}

fn arg(sel: u32, diffuse: [f32; 4], current: [f32; 4], tex: [f32; 4], tf: [f32; 4], spec: [f32; 4]) -> [f32; 4] {
    let mut v = match sel & 0xF {
        0 => diffuse,
        1 => current,
        2 => tex,
        3 => tf,
        4 => spec,
        _ => current,
    };
    if sel & 0x20 != 0 {
        v = [v[3]; 4];
    }
    if sel & 0x10 != 0 {
        v = v.map(|x| 1.0 - x);
    }
    v
}

/// One texture-stage operation on one channel group (colour: 0..3, alpha: 3..4).
fn op(o: u32, a: [f32; 4], b: [f32; 4], diffuse: [f32; 4], tex: [f32; 4], tf: [f32; 4], current: [f32; 4], lo: usize, hi: usize) -> [f32; 4] {
    let mut r = [0f32; 4];
    for i in lo..hi {
        r[i] = match o {
            2 => a[i],
            3 => b[i],
            4 => a[i] * b[i],
            5 => a[i] * b[i] * 2.0,
            6 => a[i] * b[i] * 4.0,
            7 => a[i] + b[i],
            8 => a[i] + b[i] - 0.5,
            9 => (a[i] + b[i] - 0.5) * 2.0,
            10 => a[i] - b[i],
            11 => a[i] + b[i] - a[i] * b[i],
            12 => a[i] * diffuse[3] + b[i] * (1.0 - diffuse[3]),
            13 => a[i] * tex[3] + b[i] * (1.0 - tex[3]),
            14 => a[i] * tf[3] + b[i] * (1.0 - tf[3]),
            15 => a[i] + b[i] * (1.0 - tex[3]),
            16 => a[i] * current[3] + b[i] * (1.0 - current[3]),
            18 => a[i] + a[3] * b[i],
            19 => a[i] * b[i],
            20 => a[i] + (1.0 - a[3]) * b[i],
            21 => (1.0 - a[i]) * b[i] + a[3],
            _ => a[i] * b[i],
        }
        .clamp(0.0, 1.0);
    }
    r
}

fn blend_factor(f: u32, src: [f32; 4], dst: [f32; 4], for_src: bool) -> [f32; 4] {
    match f {
        1 => [0.0; 4],
        2 => [1.0; 4],
        3 => src,
        4 => src.map(|x| 1.0 - x),
        5 => [src[3]; 4],
        6 => [1.0 - src[3]; 4],
        7 => [dst[3]; 4],
        8 => [1.0 - dst[3]; 4],
        9 => dst,
        10 => dst.map(|x| 1.0 - x),
        11 => {
            let f = src[3].min(1.0 - dst[3]);
            [f, f, f, 1.0]
        }
        12 => [if for_src { src[3] } else { 1.0 - src[3] }; 4],
        13 => [if for_src { 1.0 - src[3] } else { src[3] }; 4],
        _ => [1.0; 4],
    }
}

fn cmp(func: u32, a: f32, b: f32) -> bool {
    match func {
        1 => false,
        2 => a < b,
        3 => a == b,
        4 => a <= b,
        5 => a > b,
        6 => a != b,
        7 => a >= b,
        _ => true,
    }
}

struct Target<'a> {
    mem: &'a mut [u8],
    w: u32,
    h: u32,
    pitch: u32,
    bpp: u32,
    fmt: PixFmt,
}

/// Draw triangles into the render target.
fn draw(e: &mut Emu, devobj: u32, kind: u32, verts: &[Vtx], tris: &[[usize; 3]]) {
    let Some(dev) = e.d3d.devices.get(&devobj).cloned() else { return };
    let Some(rt) = e.dd.surfaces.get(&dev.target).cloned() else { return };
    if kind > 3 && crate::gpu::enabled(e) && draw_gpu(e, &dev, &rt, verts, tris) {
        return;
    }
    // on the CPU: the target and textures must be current in guest memory
    crate::gpu::cpu_write(e, rt.obj, "Direct3D on the CPU");
    for t in dev.tex.iter().take(2).filter(|&&t| t != 0) {
        crate::gpu::need_cpu(e, *t, "Direct3D texture on the CPU");
    }
    if kind <= 3 {
        draw_points_lines(e, &dev, &rt, kind, verts);
        return;
    }
    let texs: Vec<Option<Surface>> = (0..2).map(|s| (dev.tex[s] != 0).then(|| e.dd.surfaces.get(&dev.tex[s]).cloned()).flatten()).collect();
    let zbuf = if dev.rs[RS_ZENABLE as usize] != 0 && rt.zbuf != 0 { e.dd.surfaces.get(&rt.zbuf).map(|z| (z.obj, z.width, z.height)) } else { None };
    let mut zdata = zbuf.and_then(|(o, w, h)| {
        let mut v = e.d3d.zdata.remove(&o).unwrap_or_default();
        v.resize((w * h) as usize, 1.0);
        Some((o, w, v))
    });
    let tex_views: Vec<Option<Tex>> = texs
        .iter()
        .map(|t| {
            t.as_ref().map(|s| Tex { mem: e.g.slice(s.bits, (s.pitch * s.height) as usize), w: s.width, h: s.height, pitch: s.pitch, bpp: s.bpp, fmt: s.fmt, key: s.ck_src })
        })
        .collect();
    let mut tgt = Target { mem: e.g.slice_mut(rt.bits, (rt.pitch * rt.height) as usize), w: rt.width, h: rt.height, pitch: rt.pitch, bpp: rt.bpp, fmt: rt.fmt };
    let fast_ok = !e.trace_api.contains("d3dgeneral");
    let fast = raster(&dev, verts, tris, &tex_views, &mut tgt, &mut zdata, fast_ok);
    drop(tex_views);
    if let Some((o, _, v)) = zdata {
        e.d3d.zdata.insert(o, v);
    }
    // --trace=d3dstats: pixels per second through the fast path
    if e.trace_api.contains("d3dstats") {
        let now = e.host.now_ms();
        if now - e.d3d.stats_at >= 1000.0 {
            let (a, o, l) = fast::PIXELS.with(|p| p.replace((0, 0, 0)));
            e.log(&format!("d3d: {:.1} M aligned, {:.1} M transformed ({:.1} M bilinear) pixels/s", a as f64 / 1e6, o as f64 / 1e6, l as f64 / 1e6));
            e.d3d.stats_at = now;
        }
    }
    // --trace=d3dpath: each distinct state that takes the general rasterizer
    if e.trace_api.contains("d3dverts") && e.d3d.logged.len() < 40 {
        let s: Vec<String> = verts.iter().take(4).map(|v| format!("({} {} | {} {})", v.x, v.y, v.uv[0][0], v.uv[0][1])).collect();
        let tex = texs.first().and_then(|t| t.as_ref()).map(|t| (t.width, t.height));
        let key = format!("verts {:?} {}", tex, s.join(" "));
        if e.d3d.logged.insert(key.clone()) {
            e.log(&key);
        }
    }
    if !fast && e.trace_api.contains("d3dpath") {
        let st = &dev.tss[0];
        let key = format!(
            "general path: rhw {:?} z {} spec {} blend {} {}/{} stage0 op {} {} {} alpha {} {} {} addr {} {} {} stage1 op {} tex {:?} target {}bpp {:?}",
            verts.first().map(|v| v.rhw),
            dev.rs[RS_ZENABLE as usize],
            dev.rs[RS_SPECULARENABLE as usize],
            dev.rs[RS_ALPHABLENDENABLE as usize],
            dev.rs[RS_SRCBLEND as usize],
            dev.rs[RS_DESTBLEND as usize],
            st[TSS_COLOROP],
            st[TSS_COLORARG1],
            st[TSS_COLORARG2],
            st[TSS_ALPHAOP],
            st[TSS_ALPHAARG1],
            st[TSS_ALPHAARG2],
            st[TSS_ADDRESS],
            st[TSS_ADDRESSU],
            st[TSS_ADDRESSV],
            dev.tss[1][TSS_COLOROP],
            texs.first().and_then(|t| t.as_ref()).map(|t| (t.width, t.height, t.bpp, t.fmt)),
            rt.bpp,
            rt.fmt
        );
        if e.d3d.logged.insert(key.clone()) {
            e.log(&key);
        }
    }
}

/// Draw a triangle list with the host's GPU. False: the state needs the CPU
/// rasterizer (Z buffer, specular, a second stage, a texture that is also
/// the target, ...).
fn draw_gpu(e: &mut Emu, dev: &Device, rt: &Surface, verts: &[Vtx], tris: &[[usize; 3]]) -> bool {
    use crate::gpu::state::*;
    let rs = &dev.rs;
    let st = &dev.tss[0];
    if rt.fmt == PixFmt::Z16 || (rs[RS_ZENABLE as usize] != 0 && rt.zbuf != 0) || rs[RS_SPECULARENABLE as usize] != 0 || dev.tss[1][TSS_COLOROP] > 1 {
        return false;
    }
    // stage 0 arguments: diffuse, current, texture or texture factor, with modifiers
    let active = st[TSS_COLOROP] > 1;
    let args = [st[TSS_COLORARG1], st[TSS_COLORARG2], st[TSS_ALPHAARG1], st[TSS_ALPHAARG2]];
    if active && args.iter().any(|&a| a & 0xF > 3) {
        return false;
    }
    let tex = if active { dev.tex[0] } else { 0 };
    let tex_surf = match tex {
        0 => None,
        t if t == rt.obj => return false,
        t => match e.dd.surfaces.get(&t) {
            Some(s) if s.fmt != PixFmt::Z16 => Some(s.clone()),
            _ => None,
        },
    };
    let tex_id = match &tex_surf {
        Some(s) => match crate::gpu::need_gpu(e, s.obj) {
            0 => return false,
            id => id,
        },
        None => 0,
    };
    let target = crate::gpu::gpu_write(e, rt.obj);
    if target == 0 {
        return false;
    }
    let linear = st[TSS_MAGFILTER] == 2 || st[TSS_MINFILTER] == 2;
    let (au, av) = if st[TSS_ADDRESSU] != 0 { (st[TSS_ADDRESSU], st[TSS_ADDRESSV]) } else { (st[TSS_ADDRESS], st[TSS_ADDRESS]) };
    let keyed = rs[RS_COLORKEYENABLE as usize] != 0 && tex_surf.as_ref().is_some_and(|s| s.ck_src.is_some());
    let mut flags = 0;
    for (on, f) in [
        (rs[RS_ALPHABLENDENABLE as usize] != 0, F_BLEND),
        (rs[RS_ALPHATESTENABLE as usize] != 0, F_ALPHA_TEST),
        (linear, F_LINEAR),
        (au >= 3, F_CLAMP_U),
        (av >= 3, F_CLAMP_V),
        (keyed, F_KEYED),
        (keyed && !linear, F_KILL),
        (rs[RS_SHADEMODE as usize] == 1, F_FLAT),
        (tex_surf.is_some(), F_TEXTURE),
        (matches!(rt.fmt, PixFmt::Argb8888 | PixFmt::Argb4444 | PixFmt::Argb1555), F_TARGET_ALPHA),
    ] {
        if on {
            flags |= f;
        }
    }
    let mirror = (au == 2) as u32 | ((av == 2) as u32) << 1;
    let [vx, vy, vw, vh, _, _] = dev.vp;
    let clip = (vx.max(0.0), vy.max(0.0), (vx + vw).min(rt.width as f32), (vy + vh).min(rt.height as f32));
    let mut s = vec![0u32; WORDS];
    s[TARGET_W] = rt.width;
    s[TARGET_H] = rt.height;
    s[FLAGS] = flags;
    s[SRC_BLEND] = rs[RS_SRCBLEND as usize];
    s[DST_BLEND] = rs[RS_DESTBLEND as usize];
    s[ALPHA_FUNC] = rs[RS_ALPHAFUNC as usize];
    s[ALPHA_REF] = rs[RS_ALPHAREF as usize] & 0xFF;
    s[COLOR_OP] = st[TSS_COLOROP];
    s[COLOR_ARG1] = st[TSS_COLORARG1];
    s[COLOR_ARG2] = st[TSS_COLORARG2];
    s[ALPHA_OP] = st[TSS_ALPHAOP];
    s[ALPHA_ARG1] = st[TSS_ALPHAARG1];
    s[ALPHA_ARG2] = st[TSS_ALPHAARG2];
    if let Some(t) = &tex_surf {
        s[TEX_W] = t.width;
        s[TEX_H] = t.height;
        if let Some((lo, hi)) = t.ck_src {
            s[KEY_LO] = crate::gpu::to_argb(t.bpp, t.fmt, lo) & 0xFF_FFFF;
            s[KEY_HI] = crate::gpu::to_argb(t.bpp, t.fmt, hi) & 0xFF_FFFF;
        }
    }
    s[CLIP_X0] = clip.0.ceil().max(0.0) as u32;
    s[CLIP_Y0] = clip.1.ceil().max(0.0) as u32;
    s[CLIP_X1] = ((clip.2 - 1.0).floor() + 1.0).max(0.0) as u32;
    s[CLIP_Y1] = ((clip.3 - 1.0).floor() + 1.0).max(0.0) as u32;
    s[TFACTOR] = rs[RS_TEXTUREFACTOR as usize];
    s[MIRROR] = mirror;
    // triangles the CPU rasterizer would draw (same culling), flat-shaded ones
    // reordered so the first vertex is the provoking (last) one
    let cull = rs[RS_CULLMODE as usize];
    let flat = flags & F_FLAT != 0;
    let ti = (st[TSS_TEXCOORDINDEX] & 7) as usize;
    let mut v: Vec<f32> = Vec::with_capacity(tris.len() * 3 * crate::gpu::VERTEX_FLOATS);
    for t in tris {
        let (a, b, c) = (&verts[t[0]], &verts[t[1]], &verts[t[2]]);
        if a.rhw <= 0.0 || b.rhw <= 0.0 || c.rhw <= 0.0 {
            continue;
        }
        let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
        if area == 0.0 || !area.is_finite() || (cull == 3 && area < 0.0) || (cull == 2 && area > 0.0) {
            continue;
        }
        let order = if flat { [b, c, a] } else { [a, b, c] };
        for p in order {
            v.extend_from_slice(&[p.x, p.y, p.z, p.rhw, p.uv[ti][0], p.uv[ti][1], p.diffuse[0], p.diffuse[1], p.diffuse[2], p.diffuse[3]]);
        }
    }
    let n = (v.len() / crate::gpu::VERTEX_FLOATS) as u32;
    if n > 0 {
        e.host.gpu_draw(target, tex_id, s.as_ptr() as usize as u32, v.as_ptr() as usize as u32, n);
    }
    true
}


/// Rasterize triangles into "tgt" (the fast path when the state allows it).
/// Returns whether the fast path drew them.
fn raster(dev: &Device, verts: &[Vtx], tris: &[[usize; 3]], tex_views: &[Option<Tex>], tgt: &mut Target, zdata: &mut Option<(u32, u32, Vec<f32>)>, fast_ok: bool) -> bool {
    let rs = &dev.rs;
    let tf = argb(rs[RS_TEXTUREFACTOR as usize]);
    let cull = rs[RS_CULLMODE as usize];
    let flat = rs[RS_SHADEMODE as usize] == 1;
    let blend = rs[RS_ALPHABLENDENABLE as usize] != 0;
    let (sb, db) = (rs[RS_SRCBLEND as usize], rs[RS_DESTBLEND as usize]);
    let atest = rs[RS_ALPHATESTENABLE as usize] != 0;
    let aref = (rs[RS_ALPHAREF as usize] & 0xFF) as f32 / 255.0;
    let afunc = rs[RS_ALPHAFUNC as usize];
    let keyed = rs[RS_COLORKEYENABLE as usize] != 0;
    let specular = rs[RS_SPECULARENABLE as usize] != 0;
    let (zfunc, zwrite) = (rs[RS_ZFUNC as usize], rs[RS_ZWRITEENABLE as usize] != 0);
    let [vx, vy, vw, vh, _, _] = dev.vp;
    let clip = (vx.max(0.0), vy.max(0.0), (vx + vw).min(tgt.w as f32), (vy + vh).min(tgt.h as f32));
    if fast_ok && zdata.is_none() && fast::draw(dev, verts, tris, tex_views.first().and_then(|t| t.as_ref()), tgt, clip, keyed) {
        return true;
    }
    for t in tris {
        let (a, b, c) = (&verts[t[0]], &verts[t[1]], &verts[t[2]]);
        if a.rhw <= 0.0 || b.rhw <= 0.0 || c.rhw <= 0.0 {
            continue;
        }
        let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
        if area == 0.0 || !area.is_finite() || (cull == 3 && area < 0.0) || (cull == 2 && area > 0.0) {
            continue;
        }
        let (b, c) = if area < 0.0 { (c, b) } else { (b, c) };
        let area = area.abs();
        let x0 = a.x.min(b.x).min(c.x).max(clip.0).ceil() as i32;
        let x1 = (a.x.max(b.x).max(c.x).min(clip.2 - 1.0)).floor() as i32;
        let y0 = a.y.min(b.y).min(c.y).max(clip.1).ceil() as i32;
        let y1 = (a.y.max(b.y).max(c.y).min(clip.3 - 1.0)).floor() as i32;
        if x0 > x1 || y0 > y1 {
            continue;
        }
        // edge functions (positive inside); top-left rule for pixels exactly on an edge
        let edge = |p: &Vtx, q: &Vtx, x: f32, y: f32| (q.x - p.x) * (y - p.y) - (q.y - p.y) * (x - p.x);
        let top_left = |p: &Vtx, q: &Vtx| (q.y == p.y && q.x < p.x) || q.y > p.y;
        let tl = [top_left(b, c), top_left(c, a), top_left(a, b)];
        let inv = 1.0 / area;
        // per-vertex attributes premultiplied by 1/w
        let pv = |v: &Vtx| v.rhw;
        let (wa, wb, wc) = (pv(a), pv(b), pv(c));
        // one 1/w for the whole triangle: the weights are already affine
        let affine = wa == wb && wa == wc;
        for y in y0..=y1 {
            let fy = y as f32;
            for x in x0..=x1 {
                let fx = x as f32;
                let e0 = edge(b, c, fx, fy);
                let e1 = edge(c, a, fx, fy);
                let e2 = edge(a, b, fx, fy);
                if e0 < 0.0 || e1 < 0.0 || e2 < 0.0 || (e0 == 0.0 && !tl[0]) || (e1 == 0.0 && !tl[1]) || (e2 == 0.0 && !tl[2]) {
                    continue;
                }
                let (l0, l1, l2) = (e0 * inv, e1 * inv, e2 * inv);
                let z = l0 * a.z + l1 * b.z + l2 * c.z;
                let zi = if let Some((_, zw, zd)) = zdata.as_ref() {
                    let i = (y as u32 * zw + x as u32) as usize;
                    if i >= zd.len() || !cmp(zfunc, z, zd[i]) {
                        continue;
                    }
                    Some(i)
                } else {
                    None
                };
                // perspective-correct weights
                let q = l0 * wa + l1 * wb + l2 * wc;
                let (p0, p1, p2) = if q != 0.0 && !affine { (l0 * wa / q, l1 * wb / q, l2 * wc / q) } else { (l0, l1, l2) };
                let lerp4 = |ua: [f32; 4], ub: [f32; 4], uc: [f32; 4]| [0, 1, 2, 3].map(|i| p0 * ua[i] + p1 * ub[i] + p2 * uc[i]);
                let diffuse = if flat { a.diffuse } else { lerp4(a.diffuse, b.diffuse, c.diffuse) };
                let spec = if flat { a.specular } else { lerp4(a.specular, b.specular, c.specular) };
                // texture stages
                let mut cur = diffuse;
                let mut kill = false;
                for s in 0..2 {
                    let st = &dev.tss[s];
                    if st[TSS_COLOROP] <= 1 {
                        break;
                    }
                    let ti = (st[TSS_TEXCOORDINDEX] & 7) as usize;
                    let texel = match tex_views.get(s).and_then(|t| t.as_ref()) {
                        Some(t) => {
                            let u = p0 * a.uv[ti][0] + p1 * b.uv[ti][0] + p2 * c.uv[ti][0];
                            let v = p0 * a.uv[ti][1] + p1 * b.uv[ti][1] + p2 * c.uv[ti][1];
                            let linear = st[TSS_MAGFILTER] == 2 || st[TSS_MINFILTER] == 2;
                            let (au, av) = if st[TSS_ADDRESSU] != 0 { (st[TSS_ADDRESSU], st[TSS_ADDRESSV]) } else { (st[TSS_ADDRESS], st[TSS_ADDRESS]) };
                            let tx = t.sample(u, v, linear, au, av, keyed && t.key.is_some());
                            if keyed && t.key.is_some() && tx[3] == 0.0 && !linear {
                                kill = true;
                            }
                            tx
                        }
                        None => [0.0, 0.0, 0.0, 1.0],
                    };
                    let a1 = arg(st[TSS_COLORARG1], diffuse, cur, texel, tf, spec);
                    let a2 = arg(st[TSS_COLORARG2], diffuse, cur, texel, tf, spec);
                    let col = op(st[TSS_COLOROP], a1, a2, diffuse, texel, tf, cur, 0, 3);
                    let alpha = if st[TSS_ALPHAOP] <= 1 {
                        cur[3]
                    } else {
                        let b1 = arg(st[TSS_ALPHAARG1], diffuse, cur, texel, tf, spec);
                        let b2 = arg(st[TSS_ALPHAARG2], diffuse, cur, texel, tf, spec);
                        op(st[TSS_ALPHAOP], b1, b2, diffuse, texel, tf, cur, 3, 4)[3]
                    };
                    cur = [col[0], col[1], col[2], alpha];
                }
                if kill {
                    continue;
                }
                if specular {
                    for i in 0..3 {
                        cur[i] = (cur[i] + spec[i]).min(1.0);
                    }
                }
                if atest && !cmp(afunc, cur[3], aref) {
                    continue;
                }
                let o = (y as u32 * tgt.pitch + x as u32 * tgt.bpp) as usize;
                let out = if blend {
                    let d = decode(tgt.mem, o, tgt.bpp, tgt.fmt);
                    let fs = blend_factor(sb, cur, d, true);
                    let fd = blend_factor(db, cur, d, false);
                    [0, 1, 2, 3].map(|i| cur[i] * fs[i] + d[i] * fd[i])
                } else {
                    cur
                };
                encode(tgt.mem, o, tgt.bpp, tgt.fmt, out);
                if let (Some(i), Some((_, _, zd))) = (zi, zdata.as_mut()) {
                    if zwrite {
                        zd[i] = z;
                    }
                }
            }
        }
    }
    false
}

fn draw_points_lines(e: &mut Emu, _dev: &Device, rt: &Surface, kind: u32, verts: &[Vtx]) {
    let mem = e.g.slice_mut(rt.bits, (rt.pitch * rt.height) as usize);
    let mut plot = |x: i32, y: i32, c: [f32; 4]| {
        if x >= 0 && y >= 0 && (x as u32) < rt.width && (y as u32) < rt.height {
            encode(mem, (y as u32 * rt.pitch + x as u32 * rt.bpp) as usize, rt.bpp, rt.fmt, c);
        }
    };
    let mut line = |a: &Vtx, b: &Vtx| {
        let n = ((b.x - a.x).abs().max((b.y - a.y).abs())).ceil().max(1.0) as i32;
        for i in 0..n {
            let t = i as f32 / n as f32;
            plot((a.x + (b.x - a.x) * t) as i32, (a.y + (b.y - a.y) * t) as i32, a.diffuse);
        }
    };
    match kind {
        1 => {
            for v in verts {
                line(v, v);
            }
        }
        2 => {
            for p in verts.chunks_exact(2) {
                line(&p[0], &p[1]);
            }
        }
        _ => {
            for p in verts.windows(2) {
                line(&p[0], &p[1]);
            }
        }
    }
}

// ------------------------------------------------------------------- COM

fn ok(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(D3D_OK)
}
fn one(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(1)
}
fn unimpl(e: &mut Emu, a: &Args) -> Ret {
    let ret = e.g.u32(a.esp);
    e.log(&format!("Direct3D: unimplemented method called from {ret:#x}"));
    Ret::V(DDERR_GENERIC)
}

const IID_HAL: [u8; 16] = [0xE0, 0x3D, 0xE6, 0x84, 0xAA, 0x46, 0xCF, 0x11, 0x81, 0x6F, 0x00, 0x00, 0xC0, 0x20, 0x15, 0x6E];

/// D3DDEVICEDESC7 for the software device.
fn write_device_desc(e: &Emu, p: u32) {
    e.g.fill(p, 236, 0);
    e.g.w32(p, 0x1 | 0x10 | 0x40 | 0x200 | 0x400 | 0x800 | 0x2000 | 0x8000 | 0x80000);
    for caps in [p + 4, p + 60] {
        let v = [56, 0x70, 0x31, 0xFF, 0x1FFF, 0x1FFF, 0xFF, 0x000F_FFFF, 0x0000_04C5, 0x0303_0303, 0xFF, 0x1F, 0, 0];
        for (i, x) in v.iter().enumerate() {
            e.g.w32(caps + 4 * i as u32, *x);
        }
    }
    e.g.w32(p + 116, 0x500); // render: DDBD_16 | DDBD_32
    e.g.w32(p + 120, 0x400); // Z: DDBD_16
    e.g.w32(p + 124, 1);
    e.g.w32(p + 128, 1);
    e.g.w32(p + 132, 2048);
    e.g.w32(p + 136, 2048);
    e.g.w32(p + 140, 2048);
    e.g.w32(p + 144, 2048);
    e.g.w32(p + 148, 1);
    e.g.w32(p + 176, 8); // FVF: 8 texture coordinate sets
    e.g.w32(p + 180, 0x00FF_FFFF);
    e.g.w16(p + 184, 2);
    e.g.w16(p + 186, 2);
    e.g.w32(p + 188, 8);
    e.g.w32(p + 192, 1e10f32.to_bits());
    e.g.write(p + 196, &IID_HAL);
}

pub fn d3d7_object(e: &mut Emu, ddraw: u32) -> u32 {
    let vt = d3d7_vtable(e);
    let o = new_object(e, vt, 16);
    e.d3d.d3d_of.insert(o, ddraw);
    o
}

fn d3d7_vtable(e: &mut Emu) -> u32 {
    let fresh = !e.dd.vtables.contains_key("IDirect3D7");
    let v = vtable_in(
        e,
        "DDRAW.DLL",
        "IDirect3D7",
        &[
            ("QueryInterface", 3, |e, a| {
                e.g.w32(a.get(2), a.get(0));
                Ret::V(D3D_OK)
            }),
            ("AddRef", 1, one),
            ("Release", 1, |_, _| Ret::V(0)),
            ("EnumDevices", 3, unimpl),
            ("CreateDevice", 4, |e, a| {
                let target = a.get(2);
                let Some(s) = e.dd.surfaces.get(&target) else { return Ret::V(DDERR_INVALIDPARAMS) };
                let (w, h) = (s.width, s.height);
                let vt = device_vtable(e);
                let o = new_object(e, vt, 16);
                e.d3d.devices.insert(o, default_device(a.get(0), target, w, h));
                e.log(&format!("Direct3D: CreateDevice on surface {target:#x} ({w}x{h}) -> {o:#x}"));
                e.g.w32(a.get(3), o);
                Ret::V(D3D_OK)
            }),
            ("CreateVertexBuffer", 4, |e, a| {
                let d = a.get(1);
                let (fvf, count) = (e.g.u32(d + 8), e.g.u32(d + 12));
                let stride = layout(fvf).stride;
                let bits = e.alloc((stride * count).max(4));
                let vt = vb_vtable(e);
                let o = new_object(e, vt, 16);
                e.d3d.vbs.insert(o, VertexBuffer { fvf, count, bits });
                e.g.w32(a.get(2), o);
                Ret::V(D3D_OK)
            }),
            ("EnumZBufferFormats", 4, unimpl),
            ("EvictManagedTextures", 1, ok),
        ],
    );
    if fresh {
        let enum_devices = e.thunk_custom(
            "DDRAW.DLL",
            "IDirect3D7::EnumDevices (async)",
            ApiDef { nargs: 3, conv: Conv::Stdcall, func: ApiFn::Async(|a| crate::api::boxed(enum_devices(a))) },
        );
        e.g.w32(v + 4 * 3, enum_devices);
        let enum_z = e.thunk_custom(
            "DDRAW.DLL",
            "IDirect3D7::EnumZBufferFormats (async)",
            ApiDef { nargs: 4, conv: Conv::Stdcall, func: ApiFn::Async(|a| crate::api::boxed(enum_zbuffer_formats(a))) },
        );
        e.g.w32(v + 4 * 6, enum_z);
    }
    v
}

/// EnumDevices(this, callback, context): one hardware device.
async fn enum_devices(a: Args) -> Ret {
    let (cb, ctx) = (a.get(1), a.get(2));
    let (desc, name, dd) = with(|e| {
        let desc = e.alloc_cstr("Direct3D HAL");
        let name = e.alloc_cstr("Direct3D HAL");
        let dd = e.alloc(236);
        write_device_desc(e, dd);
        (desc, name, dd)
    });
    call_guest(cb, vec![desc, name, dd, ctx]).await;
    with(|e| {
        for p in [desc, name, dd] {
            e.heap.free(p);
        }
    });
    Ret::V(D3D_OK)
}

/// EnumZBufferFormats(this, device iid, callback, context): 16-bit depth.
async fn enum_zbuffer_formats(a: Args) -> Ret {
    let (cb, ctx) = (a.get(2), a.get(3));
    let pf = with(|e| {
        let p = e.alloc(32);
        crate::gfx::write_pixel_format_fmt(e, p, 2, PixFmt::Z16);
        p
    });
    call_guest(cb, vec![pf, ctx]).await;
    with(|e| e.heap.free(pf));
    Ret::V(D3D_OK)
}

/// EnumTextureFormats(this, callback, context)
async fn enum_texture_formats(a: Args) -> Ret {
    let (cb, ctx) = (a.get(1), a.get(2));
    for fmt in [PixFmt::Argb8888, PixFmt::Native, PixFmt::Argb4444, PixFmt::Argb1555, PixFmt::Xrgb1555, PixFmt::Native] {
        let bpp = if fmt == PixFmt::Argb8888 { 4 } else { 2 };
        let pf = with(|e| {
            let p = e.alloc(32);
            crate::gfx::write_pixel_format_fmt(e, p, bpp, fmt);
            p
        });
        let r = call_guest(cb, vec![pf, ctx]).await;
        with(|e| e.heap.free(pf));
        if r == 0 {
            break;
        }
    }
    Ret::V(D3D_OK)
}

fn dev<'a>(e: &'a mut Emu, a: &Args) -> Option<&'a mut Device> {
    e.d3d.devices.get_mut(&a.get(0))
}

fn read_matrix(e: &Emu, p: u32) -> [f32; 16] {
    let mut m = [0f32; 16];
    for (i, v) in m.iter_mut().enumerate() {
        *v = f32::from_bits(e.g.u32(p + 4 * i as u32));
    }
    m
}

fn draw_primitive(e: &mut Emu, devobj: u32, kind: u32, fvf: u32, p: u32, n: u32, indices: Option<(u32, u32)>) -> Ret {
    let Some(d) = e.d3d.devices.get(&devobj).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
    let verts = fetch(e, &d, fvf, p, n);
    match indices {
        Some((ip, count)) => {
            let idx: Vec<usize> = (0..count).map(|i| e.g.u16(ip + 2 * i) as usize).collect();
            if idx.iter().any(|&i| i >= verts.len()) {
                return Ret::V(DDERR_INVALIDPARAMS);
            }
            if kind <= 3 {
                let vs: Vec<Vtx> = idx.iter().map(|&i| verts[i]).collect();
                draw(e, devobj, kind, &vs, &[]);
            } else {
                let tris: Vec<[usize; 3]> = triangles(kind, idx.len()).into_iter().map(|t| t.map(|k| idx[k])).collect();
                draw(e, devobj, kind, &verts, &tris);
            }
        }
        None => {
            let tris = triangles(kind, verts.len());
            draw(e, devobj, kind, &verts, &tris);
        }
    }
    Ret::V(D3D_OK)
}

fn device_vtable(e: &mut Emu) -> u32 {
    let fresh = !e.dd.vtables.contains_key("IDirect3DDevice7");
    let v = vtable_in(
        e,
        "DDRAW.DLL",
        "IDirect3DDevice7",
        &[
            ("QueryInterface", 3, |e, a| {
                e.g.w32(a.get(2), a.get(0));
                Ret::V(D3D_OK)
            }),
            ("AddRef", 1, one),
            ("Release", 1, |_, _| Ret::V(0)),
            ("GetCaps", 2, |e, a| {
                write_device_desc(e, a.get(1));
                Ret::V(D3D_OK)
            }),
            ("EnumTextureFormats", 3, unimpl),
            ("BeginScene", 1, ok),
            ("EndScene", 1, ok),
            ("GetDirect3D", 2, |e, a| {
                let d = e.d3d.devices.get(&a.get(0)).map_or(0, |d| d.d3d);
                e.g.w32(a.get(1), d);
                Ret::V(D3D_OK)
            }),
            ("SetRenderTarget", 3, |e, a| {
                let (w, h) = match e.dd.surfaces.get(&a.get(1)) {
                    Some(s) => (s.width, s.height),
                    None => return Ret::V(DDERR_INVALIDPARAMS),
                };
                if let Some(d) = dev(e, a) {
                    d.target = a.get(1);
                    d.vp = [0., 0., w as f32, h as f32, 0., 1.];
                }
                Ret::V(D3D_OK)
            }),
            ("GetRenderTarget", 2, |e, a| {
                let t = e.d3d.devices.get(&a.get(0)).map_or(0, |d| d.target);
                e.g.w32(a.get(1), t);
                Ret::V(D3D_OK)
            }),
            // Clear(count, rects, flags, color, z, stencil)
            ("Clear", 7, |e, a| {
                let Some(d) = e.d3d.devices.get(&a.get(0)).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
                let Some(rt) = e.dd.surfaces.get(&d.target).cloned() else { return Ret::V(DDERR_INVALIDPARAMS) };
                let (count, rects, mut flags, color, z) = (a.get(1), a.get(2), a.get(3), a.get(4), f32::from_bits(a.get(5)));
                let [vx, vy, vw, vh, _, _] = d.vp;
                let mut list = Vec::new();
                if count == 0 || rects == 0 {
                    list.push((vx as i32, vy as i32, (vx + vw) as i32, (vy + vh) as i32));
                } else {
                    for i in 0..count {
                        let r = rects + 16 * i;
                        list.push((e.g.u32(r) as i32, e.g.u32(r + 4) as i32, e.g.u32(r + 8) as i32, e.g.u32(r + 12) as i32));
                    }
                }
                // colour: on the GPU when Direct3D renders there
                if flags & 1 != 0 && crate::gpu::enabled(e) && !matches!(rt.fmt, PixFmt::Z16) {
                    let id = crate::gpu::gpu_write(e, rt.obj);
                    if id != 0 {
                        let words: Vec<i32> = list.iter().flat_map(|&(l, t, r, b)| [l, t, r, b]).collect();
                        let alpha = matches!(rt.fmt, PixFmt::Argb8888 | PixFmt::Argb4444 | PixFmt::Argb1555);
                        e.host.gpu_clear(id, words.as_ptr() as usize as u32, list.len() as u32, color, alpha);
                        flags &= !1;
                    }
                }
                if flags & 1 != 0 {
                    crate::gpu::cpu_write(e, rt.obj, "Clear on the CPU");
                    let c = argb(color);
                    let mem = e.g.slice_mut(rt.bits, (rt.pitch * rt.height) as usize);
                    for &(l, t, r, b) in &list {
                        for y in t.max(0)..b.min(rt.height as i32) {
                            for x in l.max(0)..r.min(rt.width as i32) {
                                encode(mem, (y as u32 * rt.pitch + x as u32 * rt.bpp) as usize, rt.bpp, rt.fmt, c);
                            }
                        }
                    }
                }
                if flags & 2 != 0 && rt.zbuf != 0 {
                    if let Some(zs) = e.dd.surfaces.get(&rt.zbuf).cloned() {
                        let zd = e.d3d.zdata.entry(zs.obj).or_default();
                        zd.resize((zs.width * zs.height) as usize, 1.0);
                        for &(l, t, r, b) in &list {
                            for y in t.max(0)..b.min(zs.height as i32) {
                                for x in l.max(0)..r.min(zs.width as i32) {
                                    zd[(y as u32 * zs.width + x as u32) as usize] = z;
                                }
                            }
                        }
                    }
                }
                Ret::V(D3D_OK)
            }),
            ("SetTransform", 3, |e, a| {
                let m = read_matrix(e, a.get(2));
                if let Some(d) = dev(e, a) {
                    match a.get(1) {
                        1 => d.world = m,
                        2 => d.view = m,
                        3 => d.proj = m,
                        _ => {}
                    }
                }
                Ret::V(D3D_OK)
            }),
            ("GetTransform", 3, |e, a| {
                let m = match e.d3d.devices.get(&a.get(0)) {
                    Some(d) => match a.get(1) {
                        1 => d.world,
                        2 => d.view,
                        3 => d.proj,
                        _ => IDENTITY,
                    },
                    None => return Ret::V(DDERR_INVALIDPARAMS),
                };
                for (i, x) in m.iter().enumerate() {
                    e.g.w32(a.get(2) + 4 * i as u32, x.to_bits());
                }
                Ret::V(D3D_OK)
            }),
            ("SetViewport", 2, |e, a| {
                let p = a.get(1);
                let vp = [e.g.u32(p) as f32, e.g.u32(p + 4) as f32, e.g.u32(p + 8) as f32, e.g.u32(p + 12) as f32, f32::from_bits(e.g.u32(p + 16)), f32::from_bits(e.g.u32(p + 20))];
                if let Some(d) = dev(e, a) {
                    d.vp = vp;
                }
                Ret::V(D3D_OK)
            }),
            ("MultiplyTransform", 3, |e, a| {
                let m = read_matrix(e, a.get(2));
                if let Some(d) = dev(e, a) {
                    match a.get(1) {
                        1 => d.world = mat_mul(&m, &d.world),
                        2 => d.view = mat_mul(&m, &d.view),
                        3 => d.proj = mat_mul(&m, &d.proj),
                        _ => {}
                    }
                }
                Ret::V(D3D_OK)
            }),
            ("GetViewport", 2, |e, a| {
                let Some(vp) = e.d3d.devices.get(&a.get(0)).map(|d| d.vp) else { return Ret::V(DDERR_INVALIDPARAMS) };
                let p = a.get(1);
                for i in 0..4 {
                    e.g.w32(p + 4 * i, vp[i as usize] as u32);
                }
                e.g.w32(p + 16, vp[4].to_bits());
                e.g.w32(p + 20, vp[5].to_bits());
                Ret::V(D3D_OK)
            }),
            ("SetMaterial", 2, ok),
            ("GetMaterial", 2, ok),
            ("SetLight", 3, ok),
            ("GetLight", 3, ok),
            ("SetRenderState", 3, |e, a| {
                let (s, v) = (a.get(1) as usize, a.get(2));
                if let Some(d) = dev(e, a) {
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
            ("BeginStateBlock", 1, ok),
            ("EndStateBlock", 2, |e, a| {
                e.g.w32(a.get(1), 1);
                Ret::V(D3D_OK)
            }),
            ("PreLoad", 2, ok),
            ("DrawPrimitive", 6, |e, a| draw_primitive(e, a.get(0), a.get(1), a.get(2), a.get(3), a.get(4), None)),
            ("DrawIndexedPrimitive", 8, |e, a| draw_primitive(e, a.get(0), a.get(1), a.get(2), a.get(3), a.get(4), Some((a.get(5), a.get(6))))),
            ("SetClipStatus", 2, ok),
            ("GetClipStatus", 2, ok),
            ("DrawPrimitiveStrided", 6, unimpl),
            ("DrawIndexedPrimitiveStrided", 8, unimpl),
            // DrawPrimitiveVB(type, vb, start, count, flags)
            ("DrawPrimitiveVB", 6, |e, a| {
                let Some((fvf, bits)) = e.d3d.vbs.get(&a.get(2)).map(|v| (v.fvf, v.bits)) else { return Ret::V(DDERR_INVALIDPARAMS) };
                let stride = layout(fvf).stride;
                draw_primitive(e, a.get(0), a.get(1), fvf, bits + a.get(3) * stride, a.get(4), None)
            }),
            // DrawIndexedPrimitiveVB(type, vb, start, count, indices, index count, flags)
            ("DrawIndexedPrimitiveVB", 8, |e, a| {
                let Some((fvf, bits)) = e.d3d.vbs.get(&a.get(2)).map(|v| (v.fvf, v.bits)) else { return Ret::V(DDERR_INVALIDPARAMS) };
                let stride = layout(fvf).stride;
                draw_primitive(e, a.get(0), a.get(1), fvf, bits + a.get(3) * stride, a.get(4), Some((a.get(5), a.get(6))))
            }),
            ("ComputeSphereVisibility", 6, unimpl),
            ("GetTexture", 3, |e, a| {
                let t = e.d3d.devices.get(&a.get(0)).map_or(0, |d| d.tex[(a.get(1) & 7) as usize]);
                e.g.w32(a.get(2), t);
                Ret::V(D3D_OK)
            }),
            ("SetTexture", 3, |e, a| {
                let (s, t) = ((a.get(1) & 7) as usize, a.get(2));
                if let Some(d) = dev(e, a) {
                    d.tex[s] = t;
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
                if let Some(d) = dev(e, a) {
                    d.tss[s][k] = v;
                    if k == TSS_ADDRESS {
                        d.tss[s][TSS_ADDRESSU] = v;
                        d.tss[s][TSS_ADDRESSV] = v;
                    }
                }
                Ret::V(D3D_OK)
            }),
            ("ValidateDevice", 2, |e, a| {
                e.g.w32(a.get(1), 1);
                Ret::V(D3D_OK)
            }),
            ("ApplyStateBlock", 2, ok),
            ("CaptureStateBlock", 2, ok),
            ("DeleteStateBlock", 2, ok),
            ("CreateStateBlock", 3, |e, a| {
                e.g.w32(a.get(2), 1);
                Ret::V(D3D_OK)
            }),
            // Load(dst, dst point, src, src rect, flags): copy texture contents
            ("Load", 6, |e, a| {
                let (dst, src) = (a.get(1), a.get(3));
                let (Some(d), Some(s)) = (e.dd.surfaces.get(&dst).cloned(), e.dd.surfaces.get(&src).cloned()) else { return Ret::V(DDERR_INVALIDPARAMS) };
                if d.bpp == s.bpp {
                    let rows = d.height.min(s.height);
                    let n = (d.width.min(s.width) * d.bpp) as usize;
                    for y in 0..rows {
                        let row = e.g.slice(s.bits + y * s.pitch, n).to_vec();
                        e.g.write(d.bits + y * d.pitch, &row);
                    }
                }
                Ret::V(D3D_OK)
            }),
            ("LightEnable", 3, ok),
            ("GetLightEnable", 3, |e, a| {
                e.g.w32(a.get(2), 0);
                Ret::V(D3D_OK)
            }),
            ("SetClipPlane", 3, ok),
            ("GetClipPlane", 3, ok),
            ("GetInfo", 4, |_, _| Ret::V(1)), // S_FALSE: no information
        ],
    );
    if fresh {
        let t = e.thunk_custom(
            "DDRAW.DLL",
            "IDirect3DDevice7::EnumTextureFormats (async)",
            ApiDef { nargs: 3, conv: Conv::Stdcall, func: ApiFn::Async(|a| crate::api::boxed(enum_texture_formats(a))) },
        );
        e.g.w32(v + 4 * 4, t);
    }
    v
}

fn vb_vtable(e: &mut Emu) -> u32 {
    vtable_in(
        e,
        "DDRAW.DLL",
        "IDirect3DVertexBuffer7",
        &[
            ("QueryInterface", 3, |_, _| Ret::V(E_NOINTERFACE)),
            ("AddRef", 1, one),
            ("Release", 1, |e, a| {
                if let Some(vb) = e.d3d.vbs.remove(&a.get(0)) {
                    e.heap.free(vb.bits);
                }
                Ret::V(0)
            }),
            // Lock(flags, &ptr, &size)
            ("Lock", 4, |e, a| {
                let Some((bits, size)) = e.d3d.vbs.get(&a.get(0)).map(|v| (v.bits, layout(v.fvf).stride * v.count)) else { return Ret::V(DDERR_INVALIDPARAMS) };
                e.g.w32(a.get(2), bits);
                if a.get(3) != 0 {
                    e.g.w32(a.get(3), size);
                }
                Ret::V(D3D_OK)
            }),
            ("Unlock", 1, ok),
            ("ProcessVertices", 8, unimpl),
            ("GetVertexBufferDesc", 2, |e, a| {
                let Some((fvf, count)) = e.d3d.vbs.get(&a.get(0)).map(|v| (v.fvf, v.count)) else { return Ret::V(DDERR_INVALIDPARAMS) };
                let p = a.get(1);
                e.g.w32(p, 16);
                e.g.w32(p + 4, 0);
                e.g.w32(p + 8, fvf);
                e.g.w32(p + 12, count);
                Ret::V(D3D_OK)
            }),
            ("Optimize", 3, ok),
            ("ProcessVerticesStrided", 8, unimpl),
        ],
    )
}
