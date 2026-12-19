//! Fast path for the drawing PopCap's D3DInterface does: screen-space
//! triangles with one 1/w (no perspective), at most one texture stage that
//! selects or modulates texture and diffuse colour, the usual blend modes and
//! no Z buffer. Colour stays in 8-bit integers (16-bit formats go through
//! lookup tables), each row is a span between the triangle's edges, and
//! texture coordinates and colours advance incrementally along it.
//! Anything else returns false and takes the general rasterizer.

use std::sync::OnceLock;

use super::*;

thread_local! {
    /// pixels drawn: (aligned blits, other triangles, of those bilinear)
    pub(super) static PIXELS: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
}

/// What a stage reads from an unbound texture.
const NO_TEXTURE: u32 = 0xFF00_0000;

/// What a texture stage produces for a channel group.
#[derive(Clone, Copy, PartialEq)]
enum Pick {
    Diffuse,
    Texture,
    Modulate,
}

fn pick(op: u32, a1: u32, a2: u32) -> Option<Pick> {
    // an argument without modifiers: Some(true) = texture, Some(false) = diffuse/current
    let arg = |s: u32| -> Option<bool> {
        if s & 0x30 != 0 {
            return None;
        }
        match s & 0xF {
            0 | 1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    };
    let tex = |t: bool| if t { Pick::Texture } else { Pick::Diffuse };
    match op {
        2 => Some(tex(arg(a1)?)),
        3 => Some(tex(arg(a2)?)),
        4 => match (arg(a1)?, arg(a2)?) {
            (true, false) | (false, true) => Some(Pick::Modulate),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Blend {
    Off,
    /// src * a + dst * (1 - a)
    Alpha,
    /// src * a + dst
    AddAlpha,
    /// src + dst
    Add,
}

/// round(x / 255) for x in 0..=255*255
#[inline(always)]
fn div255(x: u32) -> u32 {
    (x + 128 + ((x + 128) >> 8)) >> 8
}

/// 16-bit pixel -> ARGB8888 (alpha 255 where the format has none)
pub(crate) fn lut(fmt: PixFmt) -> &'static [u32] {
    static TABLES: [OnceLock<Vec<u32>>; 4] = [OnceLock::new(), OnceLock::new(), OnceLock::new(), OnceLock::new()];
    let (i, f): (usize, fn(u32) -> u32) = match fmt {
        PixFmt::Argb1555 => (1, |v| {
            let e5 = |x: u32| (x * 255 * 2 + 31) / 62;
            ((v >> 15) * 255) << 24 | e5((v >> 10) & 31) << 16 | e5((v >> 5) & 31) << 8 | e5(v & 31)
        }),
        PixFmt::Xrgb1555 => (2, |v| {
            let e5 = |x: u32| (x * 255 * 2 + 31) / 62;
            0xFF00_0000 | e5((v >> 10) & 31) << 16 | e5((v >> 5) & 31) << 8 | e5(v & 31)
        }),
        PixFmt::Argb4444 => (3, |v| ((v >> 12) * 17) << 24 | ((v >> 8) & 15) * 17 << 16 | ((v >> 4) & 15) * 17 << 8 | (v & 15) * 17),
        _ => (0, |v| {
            let e5 = |x: u32| (x * 255 * 2 + 31) / 62;
            let e6 = |x: u32| (x * 255 * 2 + 63) / 126;
            0xFF00_0000 | e5((v >> 11) & 31) << 16 | e6((v >> 5) & 63) << 8 | e5(v & 31)
        }),
    };
    TABLES[i].get_or_init(|| (0..65536).map(f).collect())
}

/// ARGB8888 -> 16-bit pixel, rounding like the general path's encode
#[inline(always)]
pub(crate) fn pack16(fmt: PixFmt, c: u32) -> u16 {
    let q = |x: u32, m: u32| (x * m * 2 + 255) / 510;
    let (a, r, g, b) = (c >> 24, (c >> 16) & 0xFF, (c >> 8) & 0xFF, c & 0xFF);
    (match fmt {
        PixFmt::Argb1555 => q(a, 1) << 15 | q(r, 31) << 10 | q(g, 31) << 5 | q(b, 31),
        PixFmt::Xrgb1555 => 0x8000 | q(r, 31) << 10 | q(g, 31) << 5 | q(b, 31),
        PixFmt::Argb4444 => q(a, 15) << 12 | q(r, 15) << 8 | q(g, 15) << 4 | q(b, 15),
        _ => q(r, 31) << 11 | q(g, 63) << 5 | q(b, 31),
    }) as u16
}

/// Linear interpolation of two ARGB colours, f in 0..=256.
#[inline(always)]
fn lerp(a: u32, b: u32, f: u32) -> u32 {
    let g = 256 - f;
    let rb = (((a & 0x00FF_00FF) * g + (b & 0x00FF_00FF) * f) >> 8) & 0x00FF_00FF;
    let ag = (((a >> 8) & 0x00FF_00FF) * g + ((b >> 8) & 0x00FF_00FF) * f) & 0xFF00_FF00;
    rb | ag
}

struct Texture<'a> {
    mem: &'a [u8],
    w: i32,
    h: i32,
    pitch: usize,
    four: bool,
    alpha8: bool,
    lut: &'static [u32],
    key: Option<(u32, u32)>,
    clamp_u: bool,
    clamp_v: bool,
}

impl Texture<'_> {
    /// A texel column or row inside the texture (wrap or clamp only when outside).
    #[inline(always)]
    fn address(c: i32, n: i32, clamp: bool) -> i32 {
        if (c as u32) < n as u32 {
            c
        } else if clamp {
            c.clamp(0, n - 1)
        } else {
            c.rem_euclid(n)
        }
    }
    #[inline(always)]
    fn texel(&self, x: i32, y: i32) -> u32 {
        let x = Self::address(x, self.w, self.clamp_u);
        let y = Self::address(y, self.h, self.clamp_v);
        self.fetch(x, y)
    }
    /// The texel at an address inside the texture.
    #[inline(always)]
    fn fetch(&self, x: i32, y: i32) -> u32 {
        let o = y as usize * self.pitch + x as usize * if self.four { 4 } else { 2 };
        let raw = if self.four {
            u32::from_le_bytes([self.mem[o], self.mem[o + 1], self.mem[o + 2], self.mem[o + 3]])
        } else {
            u16::from_le_bytes([self.mem[o], self.mem[o + 1]]) as u32
        };
        if let Some((lo, hi)) = self.key {
            let m = if self.four { 0xFF_FFFF } else { 0xFFFF };
            let r = raw & m;
            if r >= lo & m && r <= hi & m {
                return 0;
            }
        }
        if self.four {
            if self.alpha8 { raw } else { raw | 0xFF00_0000 }
        } else {
            self.lut[raw as usize]
        }
    }
    #[inline(always)]
    fn sample(&self, u: f32, v: f32, linear: bool) -> u32 {
        if !linear {
            return self.texel(u.floor() as i32, v.floor() as i32);
        }
        let (fx, fy) = (u - 0.5, v - 0.5);
        let (x0, y0) = (fx.floor(), fy.floor());
        let (tx, ty) = (((fx - x0) * 256.0) as u32, ((fy - y0) * 256.0) as u32);
        let (xa, ya) = (x0 as i32, y0 as i32);
        let (xa, xb) = (Self::address(xa, self.w, self.clamp_u), Self::address(xa + 1, self.w, self.clamp_u));
        let (ya, yb) = (Self::address(ya, self.h, self.clamp_v), Self::address(ya + 1, self.h, self.clamp_v));
        let top = lerp(self.fetch(xa, ya), self.fetch(xb, ya), tx);
        let bottom = lerp(self.fetch(xa, yb), self.fetch(xb, yb), tx);
        lerp(top, bottom, ty)
    }
}

/// Draws "tris" if the device state allows the fast path.
pub(super) fn draw(dev: &Device, verts: &[Vtx], tris: &[[usize; 3]], tex: Option<&Tex>, tgt: &mut Target, clip: (f32, f32, f32, f32), keyed: bool) -> bool {
    let rs = &dev.rs;
    if rs[RS_SPECULARENABLE as usize] != 0 || dev.tss[1][TSS_COLOROP] > 1 {
        return false;
    }
    // one 1/w for every vertex: affine interpolation is exact
    let w0 = match tris.first() {
        Some(t) => verts[t[0]].rhw,
        None => return true,
    };
    if !(w0 > 0.0) || tris.iter().flatten().any(|&i| verts[i].rhw != w0) {
        return false;
    }
    let st = &dev.tss[0];
    let (color, alpha) = if st[TSS_COLOROP] <= 1 {
        (Pick::Diffuse, Pick::Diffuse)
    } else {
        let Some(c) = pick(st[TSS_COLOROP], st[TSS_COLORARG1], st[TSS_COLORARG2]) else { return false };
        let a = if st[TSS_ALPHAOP] <= 1 {
            Pick::Diffuse
        } else {
            let Some(a) = pick(st[TSS_ALPHAOP], st[TSS_ALPHAARG1], st[TSS_ALPHAARG2]) else { return false };
            a
        };
        (c, a)
    };
    let linear = st[TSS_MAGFILTER] == 2 || st[TSS_MINFILTER] == 2;
    // an active stage samples its texture: with a colour key, point-sampled
    // transparent texels drop the pixel even when the stage outputs diffuse
    let keyed_kill = st[TSS_COLOROP] > 1 && keyed && !linear && tex.is_some_and(|t| t.key.is_some());
    let uses_tex = color != Pick::Diffuse || alpha != Pick::Diffuse || keyed_kill;
    let texture = match (uses_tex, tex) {
        // no texture bound: a stage reads opaque black (NO_TEXTURE below)
        (false, _) | (true, None) => None,
        (true, Some(t)) => {
            let (au, av) = if st[TSS_ADDRESSU] != 0 { (st[TSS_ADDRESSU], st[TSS_ADDRESSV]) } else { (st[TSS_ADDRESS], st[TSS_ADDRESS]) };
            if au == 2 || av == 2 || t.w == 0 || t.h == 0 {
                return false;
            }
            Some(Texture {
                mem: t.mem,
                w: t.w as i32,
                h: t.h as i32,
                pitch: t.pitch as usize,
                four: t.bpp == 4,
                alpha8: t.fmt == PixFmt::Argb8888,
                lut: lut(t.fmt),
                key: if keyed { t.key } else { None },
                clamp_u: au >= 3,
                clamp_v: av >= 3,
            })
        }
    };
    let blend = if rs[RS_ALPHABLENDENABLE as usize] == 0 {
        Blend::Off
    } else {
        match (rs[RS_SRCBLEND as usize], rs[RS_DESTBLEND as usize]) {
            (2, 1) => Blend::Off,
            (5, 6) => Blend::Alpha,
            (5, 2) => Blend::AddAlpha,
            (2, 2) => Blend::Add,
            _ => return false,
        }
    };
    let kill_clear = keyed_kill;
    let atest = (rs[RS_ALPHATESTENABLE as usize] != 0).then(|| (rs[RS_ALPHAFUNC as usize], rs[RS_ALPHAREF as usize] & 0xFF));
    let flat = rs[RS_SHADEMODE as usize] == 1;
    let ti = (st[TSS_TEXCOORDINDEX] & 7) as usize;
    let (tw, th) = texture.as_ref().map_or((1.0, 1.0), |t| (t.w as f32, t.h as f32));
    let tlut = lut(tgt.fmt);
    let (tfour, talpha) = (tgt.bpp == 4, tgt.fmt == PixFmt::Argb8888);

    for t in tris {
        let (a, b, c) = (&verts[t[0]], &verts[t[1]], &verts[t[2]]);
        let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
        let cull = rs[RS_CULLMODE as usize];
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
        // the general path's edge functions and top-left rule, evaluated exactly
        let edge = |p: &Vtx, q: &Vtx, x: f32, y: f32| (q.x - p.x) * (y - p.y) - (q.y - p.y) * (x - p.x);
        let top_left = |p: &Vtx, q: &Vtx| (q.y == p.y && q.x < p.x) || q.y > p.y;
        let edges = [(b, c, top_left(b, c)), (c, a, top_left(c, a)), (a, b, top_left(a, b))];
        let inside = |x: i32, y: f32| {
            edges.iter().all(|&(p, q, tl)| {
                let e = edge(p, q, x as f32, y);
                e > 0.0 || (e == 0.0 && tl)
            })
        };
        let inv = 1.0 / area;
        // barycentric weights are affine: their change per pixel along x
        let dl = [-(c.y - b.y) * inv, -(a.y - c.y) * inv, -(b.y - a.y) * inv];
        let grad = |fa: f32, fb: f32, fc: f32| dl[0] * fa + dl[1] * fb + dl[2] * fc;
        let (ua, ub, uc) = (a.uv[ti], b.uv[ti], c.uv[ti]);
        // aligned blit (PopCap's usual draw: quads offset by half a pixel):
        // one texel per pixel, texel centres on pixel centres, so the texel
        // is the pixel position plus a fixed offset, filtered or not
        let dly = [(c.x - b.x) * inv, (a.x - c.x) * inv, (b.x - a.x) * inv];
        let grad_y = |fa: f32, fb: f32, fc: f32| dly[0] * fa + dly[1] * fb + dly[2] * fc;
        let aligned = texture.is_some() && {
            let near = |x: f32, v: f32| (x - v).abs() < 1e-4;
            near(grad(ua[0], ub[0], uc[0]) * tw, 1.0)
                && near(grad_y(ua[1], ub[1], uc[1]) * th, 1.0)
                && near(grad_y(ua[0], ub[0], uc[0]) * tw, 0.0)
                && near(grad(ua[1], ub[1], uc[1]) * th, 0.0)
        };
        // texel coordinate of pixel (0, 0), from vertex a
        let (cu, cv) = (ua[0] * tw - a.x, ua[1] * th - a.y);
        let centred = |c: f32| (c - c.floor() - 0.5).abs() < 0.01;
        let aligned = aligned && centred(cu) && centred(cv);
        let (ox, oy) = (cu.floor() as i32, cv.floor() as i32);
        // one diffuse colour for the whole triangle
        let const_diff = flat || (a.diffuse == b.diffuse && a.diffuse == c.diffuse);
        // diffuse in 8.16 fixed point, ARGB order
        let fix = |x: f32| (x.clamp(0.0, 1.0) * 255.0 * 65536.0) as i32;
        let chan = |v: &Vtx, i: usize| v.diffuse[[3, 0, 1, 2][i]];
        let dd: [i32; 4] = std::array::from_fn(|i| if const_diff { 0 } else { (grad(chan(a, i), chan(b, i), chan(c, i)) * 255.0 * 65536.0) as i32 });
        for y in y0..=y1 {
            let fy = y as f32;
            // span: solve each edge for x, then settle the ends with the exact test
            let (mut lo, mut hi) = (x0, x1);
            let mut empty = false;
            for &(p, q, tl) in &edges {
                let ax = -(q.y - p.y);
                let k = (q.x - p.x) * (fy - p.y) + (q.y - p.y) * p.x;
                if ax > 0.0 {
                    lo = lo.max((-k / ax).ceil().max(x0 as f32 - 1.0) as i32);
                } else if ax < 0.0 {
                    hi = hi.min((-k / ax).floor().min(x1 as f32 + 1.0) as i32);
                } else if k < 0.0 || (k == 0.0 && !tl) {
                    empty = true;
                }
            }
            if empty {
                continue;
            }
            lo = lo.max(x0);
            hi = hi.min(x1);
            while lo > x0 && inside(lo - 1, fy) {
                lo -= 1;
            }
            while lo <= hi && !inside(lo, fy) {
                lo += 1;
            }
            while hi < x1 && inside(hi + 1, fy) {
                hi += 1;
            }
            while hi >= lo && !inside(hi, fy) {
                hi -= 1;
            }
            if lo > hi {
                continue;
            }
            let fx = lo as f32;
            let l = [edge(b, c, fx, fy) * inv, edge(c, a, fx, fy) * inv, edge(a, b, fx, fy) * inv];
            let at = |fa: f32, fb: f32, fc: f32| l[0] * fa + l[1] * fb + l[2] * fc;
            // texture coordinates exactly as the general path computes them
            // (point sampling lands on texel boundaries in aligned blits)
            let row_e = [(c.x - b.x) * (fy - b.y), (a.x - c.x) * (fy - c.y), (b.x - a.x) * (fy - a.y)];
            let mut d: [i32; 4] = std::array::from_fn(|i| if const_diff { fix(chan(a, i)) } else { fix(at(chan(a, i), chan(b, i), chan(c, i))) });
            let ty = y + oy;
            let row = y as usize * tgt.pitch as usize;
            PIXELS.with(|p| {
                let (mut a, mut o, mut l) = p.get();
                let n = (hi - lo + 1) as u64;
                if aligned { a += n } else { o += n; if linear && texture.is_some() { l += n } }
                p.set((a, o, l));
            });
            for x in lo..=hi {
                let diff = d.map(|v| (v.max(0) >> 16).min(255) as u32);
                let texel = match &texture {
                    Some(t) if aligned => t.texel(x + ox, ty),
                    Some(t) => {
                        let fx = x as f32;
                        let e0 = row_e[0] - (c.y - b.y) * (fx - b.x);
                        let e1 = row_e[1] - (a.y - c.y) * (fx - c.x);
                        let e2 = row_e[2] - (b.y - a.y) * (fx - a.x);
                        let (p0, p1, p2) = (e0 * inv, e1 * inv, e2 * inv);
                        let u = p0 * ua[0] + p1 * ub[0] + p2 * uc[0];
                        let v = p0 * ua[1] + p1 * ub[1] + p2 * uc[1];
                        t.sample(u * tw, v * th, linear)
                    }
                    None => NO_TEXTURE,
                };
                for i in 0..4 {
                    d[i] = d[i].saturating_add(dd[i]);
                }
                if kill_clear && texel >> 24 == 0 {
                    continue;
                }
                let tc = [texel >> 24, (texel >> 16) & 0xFF, (texel >> 8) & 0xFF, texel & 0xFF];
                let mix = |p: Pick, i: usize| match p {
                    Pick::Diffuse => diff[i],
                    Pick::Texture => tc[i],
                    Pick::Modulate => div255(tc[i] * diff[i]),
                };
                let sa = mix(alpha, 0);
                if let Some((func, aref)) = atest {
                    if !super::cmp(func, sa as f32, aref as f32) {
                        continue;
                    }
                }
                let src = [sa, mix(color, 1), mix(color, 2), mix(color, 3)];
                let o = row + x as usize * if tfour { 4 } else { 2 };
                let dst = if blend == Blend::Off {
                    0
                } else if tfour {
                    let p = u32::from_le_bytes([tgt.mem[o], tgt.mem[o + 1], tgt.mem[o + 2], tgt.mem[o + 3]]);
                    if talpha { p } else { p | 0xFF00_0000 }
                } else {
                    tlut[u16::from_le_bytes([tgt.mem[o], tgt.mem[o + 1]]) as usize]
                };
                let dc = [dst >> 24, (dst >> 16) & 0xFF, (dst >> 8) & 0xFF, dst & 0xFF];
                let out: [u32; 4] = match blend {
                    Blend::Off => src,
                    Blend::Alpha => std::array::from_fn(|i| div255(src[i] * sa + dc[i] * (255 - sa))),
                    Blend::AddAlpha => std::array::from_fn(|i| (div255(src[i] * sa) + dc[i]).min(255)),
                    Blend::Add => std::array::from_fn(|i| (src[i] + dc[i]).min(255)),
                };
                let argb = out[0] << 24 | out[1] << 16 | out[2] << 8 | out[3];
                if tfour {
                    let p = if talpha { argb } else { argb | 0xFF00_0000 };
                    tgt.mem[o..o + 4].copy_from_slice(&p.to_le_bytes());
                } else {
                    tgt.mem[o..o + 2].copy_from_slice(&pack16(tgt.fmt, argb).to_le_bytes());
                }
            }
        }
    }
    true
}


#[cfg(test)]
mod tests {
    use super::super::{default_device, raster, Tex, Target, Vtx};
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as u32
        }
        fn below(&mut self, n: u32) -> u32 {
            self.next() % n
        }
        fn f(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (hi - lo) * (self.next() % 10000) as f32 / 10000.0
        }
    }

    /// channel values and their bit widths of a pixel (a, r, g, b)
    fn channels(mem: &[u8], o: usize, bpp: u32, fmt: PixFmt) -> [(u32, u32); 4] {
        if bpp == 4 {
            let p = u32::from_le_bytes(mem[o..o + 4].try_into().unwrap());
            return [(p >> 24, 8), ((p >> 16) & 255, 8), ((p >> 8) & 255, 8), (p & 255, 8)];
        }
        let v = u16::from_le_bytes([mem[o], mem[o + 1]]) as u32;
        match fmt {
            PixFmt::Argb1555 | PixFmt::Xrgb1555 => [(v >> 15, 1), ((v >> 10) & 31, 5), ((v >> 5) & 31, 5), (v & 31, 5)],
            PixFmt::Argb4444 => [(v >> 12, 4), ((v >> 8) & 15, 4), ((v >> 4) & 15, 4), (v & 15, 4)],
            _ => [(0, 0), ((v >> 11) & 31, 5), ((v >> 5) & 63, 6), (v & 31, 5)],
        }
    }

    fn verts_aligned(v: &[Vtx], t: &[usize; 3]) -> bool {
        t.iter().all(|&i| v[i].x.fract().abs() == 0.5)
    }

    #[test]
    fn fast_path_matches_the_general_rasterizer() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (w, h) = (64u32, 48u32);
        let (mut cases, mut fast_cases, mut pixels, mut coverage_misses) = (0, 0, 0usize, 0usize);
        for case in 0..3000 {
            let (tbpp, tfmt) = [(4, PixFmt::Native), (2, PixFmt::Native), (4, PixFmt::Argb8888), (2, PixFmt::Argb1555)][rng.below(4) as usize];
            let mut dev = default_device(0, 0, w, h);
            let tex_fmt = [(4, PixFmt::Argb8888), (2, PixFmt::Argb4444), (2, PixFmt::Native), (2, PixFmt::Argb1555), (4, PixFmt::Native)][rng.below(5) as usize];
            let (tw, th) = [(16u32, 16u32), (13, 7), (8, 32)][rng.below(3) as usize];
            let texmem: Vec<u8> = (0..tw * th * tex_fmt.0).map(|_| rng.next() as u8).collect();
            let key = (rng.below(3) == 0).then(|| {
                let o = (rng.below(tw * th) * tex_fmt.0) as usize;
                let k = if tex_fmt.0 == 4 { u32::from_le_bytes(texmem[o..o + 4].try_into().unwrap()) & 0xFF_FFFF } else { u16::from_le_bytes([texmem[o], texmem[o + 1]]) as u32 };
                (k, k)
            });
            let has_tex = rng.below(5) != 0;
            let st = &mut dev.tss[0];
            let args = [0u32, 1, 2];
            st[TSS_COLOROP] = [1, 2, 3, 4, 4, 4][rng.below(6) as usize];
            st[TSS_COLORARG1] = args[rng.below(3) as usize];
            st[TSS_COLORARG2] = args[rng.below(3) as usize];
            st[TSS_ALPHAOP] = [1, 2, 3, 4, 4][rng.below(5) as usize];
            st[TSS_ALPHAARG1] = args[rng.below(3) as usize];
            st[TSS_ALPHAARG2] = args[rng.below(3) as usize];
            let lin = rng.below(2) + 1;
            st[TSS_MAGFILTER] = lin;
            st[TSS_MINFILTER] = lin;
            st[TSS_ADDRESSU] = [1, 3][rng.below(2) as usize];
            st[TSS_ADDRESSV] = [1, 3][rng.below(2) as usize];
            let rs = &mut dev.rs;
            rs[RS_ALPHABLENDENABLE as usize] = rng.below(4).min(1);
            let (sb, db) = [(5, 6), (5, 2), (2, 2), (2, 1), (5, 6)][rng.below(5) as usize];
            rs[RS_SRCBLEND as usize] = sb;
            rs[RS_DESTBLEND as usize] = db;
            rs[RS_COLORKEYENABLE as usize] = rng.below(2);
            rs[RS_SHADEMODE as usize] = [1, 2, 2][rng.below(3) as usize];
            rs[RS_CULLMODE as usize] = [1, 2, 3][rng.below(3) as usize];
            let atest = rng.below(4) == 0;
            rs[RS_ALPHATESTENABLE as usize] = atest as u32;
            rs[RS_ALPHAFUNC as usize] = [5, 7, 6][rng.below(3) as usize];
            rs[RS_ALPHAREF as usize] = rng.below(256);
            let n = 6;
            let verts: Vec<Vtx> = (0..n)
                .map(|_| {
                    let mut v = Vtx { x: rng.f(-8.0, 72.0), y: rng.f(-8.0, 56.0), z: 0.5, rhw: 1.0, ..Default::default() };
                    if rng.below(3) == 0 {
                        // pixel-aligned corners, as 2D blits have
                        v.x = v.x.round();
                        v.y = v.y.round();
                    }
                    v.diffuse = [rng.f(0.0, 1.0), rng.f(0.0, 1.0), rng.f(0.0, 1.0), rng.f(0.0, 1.0)];
                    v.uv[0] = [rng.f(-0.5, 1.5), rng.f(-0.5, 1.5)];
                    v
                })
                .collect();
            let mut verts = verts;
            let mut tris = vec![[0usize, 1, 2], [3, 4, 5], [0, 2, 4]];
            if rng.below(3) == 0 {
                // a PopCap blit: an axis-aligned quad offset by half a pixel,
                // one texel per pixel (sometimes past the texture's edge)
                let (x, y) = (rng.below(60) as f32 - 6.0, rng.below(44) as f32 - 6.0);
                let (qw, qh) = (1 + rng.below(tw + 4), 1 + rng.below(th + 4));
                let (u0, v0) = (rng.below(4) as f32 - 1.0, rng.below(4) as f32 - 1.0);
                for (k, (dx, dy)) in [(0u32, 0u32), (0, qh), (qw, 0), (qw, qh)].into_iter().enumerate() {
                    verts[k].x = x + dx as f32 - 0.5;
                    verts[k].y = y + dy as f32 - 0.5;
                    verts[k].uv[0] = [(u0 + dx as f32) / tw as f32, (v0 + dy as f32) / th as f32];
                    if rng.below(2) == 0 {
                        verts[k].diffuse = verts[0].diffuse;
                    }
                }
                tris = vec![[0, 1, 2], [2, 1, 3]];
            }
            let start: Vec<u8> = (0..w * h * tbpp).map(|_| rng.next() as u8).collect();
            let run_tris = |fast: bool, tris: &[[usize; 3]]| {
                let mut mem = start.clone();
                let tex = Tex { mem: &texmem, w: tw, h: th, pitch: tw * tex_fmt.0, bpp: tex_fmt.0, fmt: tex_fmt.1, key };
                let views = vec![has_tex.then_some(tex), None];
                let mut tgt = Target { mem: &mut mem, w, h, pitch: w * tbpp, bpp: tbpp, fmt: tfmt };
                let _ = raster(&dev, &verts, tris, &views, &mut tgt, &mut None, fast);
                mem
            };
            let run = |fast: bool| run_tris(fast, &tris);
            let per_tri = |i: usize| -> Vec<(bool, [(u32, u32); 4], [(u32, u32); 4])> {
                let o = i * tbpp as usize;
                tris.iter().map(|t| (verts_aligned(&verts, t), channels(&run_tris(false, &[*t]), o, tbpp, tfmt), channels(&run_tris(true, &[*t]), o, tbpp, tfmt))).collect()
            };
            let general = run(false);
            let fast = run(true);
            cases += 1;
            if general == fast {
                continue;
            }
            fast_cases += 1;
            // how many triangles cover each pixel: rounding adds up per pass
            let layers: Vec<u32> = {
                let maps: Vec<Vec<u8>> = tris.iter().flat_map(|t| [run_tris(false, &[*t]), run_tris(true, &[*t])]).collect();
                let px = |m: &Vec<u8>, i: usize| m[i * tbpp as usize..(i + 1) * tbpp as usize] != start[i * tbpp as usize..(i + 1) * tbpp as usize];
                (0..(w * h) as usize).map(|i| maps.chunks(2).filter(|pair| px(&pair[0], i) || px(&pair[1], i)).count().max(1) as u32).collect()
            };
            for i in 0..(w * h) as usize {
                let o = i * tbpp as usize;
                let (g, f, s) = (channels(&general, o, tbpp, tfmt), channels(&fast, o, tbpp, tfmt), channels(&start, o, tbpp, tfmt));
                if g == s && f == s {
                    continue;
                }
                pixels += 1;
                let within = (0..4).all(|c| g[c].0.abs_diff(f[c].0) <= layers[i] * if g[c].1 == 8 { 4 } else { 1 });
                if within {
                    continue;
                }
                // an alpha test right at its reference may decide differently
                coverage_misses += 1;
                assert!(
                    atest,
                    "case {case}: pixel {i}: general {:?} fast {:?} start {:?}; per-triangle {:?}; target {tbpp} {tfmt:?} tex {tex_fmt:?} {tw}x{th} key {key:?} has_tex {has_tex} tss {:?} blend {} {sb} {db} ck {} shade {}",
                    g, f, s, per_tri(i), &dev.tss[0][..18], dev.rs[RS_ALPHABLENDENABLE as usize], dev.rs[RS_COLORKEYENABLE as usize], dev.rs[RS_SHADEMODE as usize]
                );
            }
        }
        assert!(coverage_misses * 1000 <= pixels.max(1), "{coverage_misses} coverage differences in {pixels} pixels");
        eprintln!("{cases} cases, {fast_cases} differing within tolerance, {pixels} pixels compared, {coverage_misses} alpha-test edge pixels");
    }
}
