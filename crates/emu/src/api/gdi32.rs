//! GDI32.dll: device contexts and fonts (text is not rasterised yet).

use std::collections::HashMap;

use super::{Registry, Ret};
use crate::process::Emu;

const G: &str = "GDI32.DLL";

#[derive(Default)]
pub struct Gdi {
    pub dcs: HashMap<u32, Dc>,
    next: u32,
}

#[derive(Default, Clone)]
pub struct Dc {
    pub hwnd: u32,
    pub bitmap: u32,
    pub font: u32,
}

pub fn window_dc(e: &mut Emu, hwnd: u32) -> u32 {
    if e.gdi.next == 0 {
        e.gdi.next = 0x0006_0000;
    }
    let h = e.gdi.next;
    e.gdi.next += 4;
    e.gdi.dcs.insert(h, Dc { hwnd, ..Default::default() });
    h
}

pub fn register(r: &mut Registry) {
    r.sync(G, "CreateCompatibleDC", 1, |e, _| Ret::V(window_dc(e, 0)));
    r.sync(G, "DeleteDC", 1, |e, a| {
        e.gdi.dcs.remove(&a.get(0));
        Ret::V(1)
    });
    r.sync(G, "SelectObject", 2, |e, a| {
        let prev = e.gdi.dcs.get(&a.get(0)).map_or(0, |d| d.bitmap);
        if let Some(d) = e.gdi.dcs.get_mut(&a.get(0)) {
            if a.get(1) & 0x00F0_0000 == 0x0070_0000 {
                d.font = a.get(1);
            } else {
                d.bitmap = a.get(1);
            }
        }
        Ret::V(if prev == 0 { 0x0050_0000 } else { prev })
    });
    r.sync(G, "DeleteObject", 1, |_, _| Ret::V(1));
    r.sync(G, "GetStockObject", 1, |_, a| Ret::V(0x0080_0000 + a.get(0)));
    r.sync(G, "CreateSolidBrush", 1, |_, a| Ret::V(0x0081_0000 + (a.get(0) & 0xFFFF)));
    r.sync(G, "CreateFontA", 14, |_, a| Ret::V(0x0070_0000 + (a.get(0) & 0xFFF)));
    r.sync(G, "CreateFontIndirectA", 1, |e, a| Ret::V(0x0070_0000 + (e.g.u32(a.get(0)) & 0xFFF)));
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
    r.sync(G, "SetTextColor", 2, |_, _| Ret::V(0));
    r.sync(G, "SetBkColor", 2, |_, _| Ret::V(0));
    r.sync(G, "IntersectClipRect", 5, |_, _| Ret::V(2));
    r.sync(G, "GetObjectA", 3, |e, a| {
        let n = a.get(1).min(24);
        if a.get(2) != 0 {
            e.g.fill(a.get(2), n, 0);
        }
        Ret::V(n)
    });
    r.sync(G, "GetDeviceCaps", 2, |_, a| {
        Ret::V(match a.get(1) {
            8 => super::user32::SCREEN_W,
            10 => super::user32::SCREEN_H,
            12 => 32,
            14 => 1,
            88 | 90 => 96,
            116 => 60,
            _ => 0,
        })
    });
    r.sync(G, "CreateDIBSection", 6, |e, a| {
        let bi = a.get(1);
        let w = e.g.u32(bi + 4) as i32;
        let h = (e.g.u32(bi + 8) as i32).abs();
        let bpp = e.g.u16(bi + 14) as i32;
        let stride = ((w * bpp + 31) / 32) * 4;
        let bits = e.alloc((stride * h).max(4) as u32);
        if a.get(3) != 0 {
            e.g.w32(a.get(3), bits);
        }
        Ret::V(0x0090_0000 + (bits >> 8 & 0xFFFF))
    });
}
