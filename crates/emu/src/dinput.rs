//! DirectInput (DINPUT.DLL, interface versions up to 7): the system keyboard
//! and mouse as devices fed by the same input as the window messages.
//!
//! SDL 1.2 picks its DirectX video driver (DirectDraw page flips instead of
//! GDI blits) only when DirectInput is available, and reads the keyboard
//! through buffered DirectInput data with event notification. Devices give
//! immediate state (GetDeviceState) and buffered events (GetDeviceData) in
//! the standard data formats (c_dfDIKeyboard, c_dfDIMouse, c_dfDIMouse2).

use std::collections::{HashMap, VecDeque};

use crate::api::{Args, Object, Registry, Ret};
use crate::gfx::{guid, new_object, vtable_in, Method};
use crate::process::Emu;

const DI_OK: u32 = 0;
const S_FALSE: u32 = 1;
const DI_BUFFEROVERFLOW: u32 = 1;
const E_NOINTERFACE: u32 = 0x8000_4002;
const E_POINTER: u32 = 0x8000_4003;
const DIERR_NOTACQUIRED: u32 = 0x8007_000C;
const DIERR_INVALIDPARAM: u32 = 0x8007_0057;
const DIERR_DEVICENOTREG: u32 = 0x8004_0154;
const DIERR_NOTINITIALIZED: u32 = 0x8007_0015;

// {6F1D2B60-D5A0-11CF-BFC7-444553540000}, {6F1D2B61-...}
const GUID_SYS_MOUSE: [u8; 16] = [0x60, 0x2B, 0x1D, 0x6F, 0xA0, 0xD5, 0xCF, 0x11, 0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00];
const GUID_SYS_KEYBOARD: [u8; 16] = [0x61, 0x2B, 0x1D, 0x6F, 0xA0, 0xD5, 0xCF, 0x11, 0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Keyboard,
    Mouse,
}

/// One device object.
pub struct Device {
    pub kind: Kind,
    pub refs: u32,
    /// DISCL_* flags of SetCooperativeLevel
    pub coop: u32,
    pub acquired: bool,
    /// event handle signalled when buffered data arrives
    pub event: u32,
    /// DIPROP_BUFFERSIZE (0: no buffering)
    pub buffer_size: u32,
    /// (offset, data, time, sequence)
    pub buffer: VecDeque<(u32, u32, u32, u32)>,
    pub overflow: bool,
    /// size of the state GetDeviceState fills (the data format's dwDataSize)
    pub state_size: u32,
    /// mouse: motion since the last GetDeviceState
    pub rel: (i32, i32, i32),
}

#[derive(Default)]
pub struct DInput {
    pub devices: HashMap<u32, Device>,
    pub seq: u32,
}

/// Input from the host, for acquired devices.
pub enum Event {
    /// virtual key, pressed
    Key(u32, bool),
    /// absolute position
    Move(i32, i32),
    /// button 0 left, 1 right, 2 middle; pressed
    Button(u32, bool),
    Wheel(i32),
}

/// An acquired exclusive mouse (DISCL_EXCLUSIVE): Windows then sends the
/// window no mouse messages.
pub fn mouse_exclusive(e: &Emu) -> bool {
    e.dinput.devices.values().any(|d| d.kind == Kind::Mouse && d.acquired && d.coop & 1 != 0)
}

pub fn feed(e: &mut Emu, ev: Event) {
    if e.dinput.devices.is_empty() {
        return;
    }
    let now = e.host.now_ms() as u32;
    let mut entries: Vec<(Kind, u32, u32)> = Vec::new();
    let mut rel = (0, 0, 0);
    match ev {
        Event::Key(vk, down) => {
            let sc = vk_to_dik(vk);
            if sc != 0 {
                entries.push((Kind::Keyboard, sc, if down { 0x80 } else { 0 }));
            }
        }
        Event::Move(x, y) => {
            // relative motion from the cursor position before this move
            // (called before user32 updates it)
            let (lx, ly) = e.user.cursor;
            let (dx, dy) = (x - lx, y - ly);
            rel = (dx, dy, 0);
            if dx != 0 {
                entries.push((Kind::Mouse, 0, dx as u32));
            }
            if dy != 0 {
                entries.push((Kind::Mouse, 4, dy as u32));
            }
        }
        Event::Button(b, down) => entries.push((Kind::Mouse, 12 + b, if down { 0x80 } else { 0 })),
        Event::Wheel(d) => {
            rel = (0, 0, d);
            entries.push((Kind::Mouse, 8, d as u32));
        }
    }
    let mut signal = Vec::new();
    let di = &mut e.dinput;
    for dev in di.devices.values_mut() {
        if !dev.acquired {
            continue;
        }
        if dev.kind == Kind::Mouse {
            dev.rel = (dev.rel.0 + rel.0, dev.rel.1 + rel.1, dev.rel.2 + rel.2);
        }
        if dev.buffer_size == 0 {
            continue;
        }
        let mut added = false;
        for &(kind, ofs, data) in &entries {
            if kind != dev.kind {
                continue;
            }
            di.seq += 1;
            if dev.buffer.len() as u32 >= dev.buffer_size {
                dev.buffer.pop_front();
                dev.overflow = true;
            }
            dev.buffer.push_back((ofs, data, now, di.seq));
            added = true;
        }
        if added && dev.event != 0 {
            signal.push(dev.event);
        }
    }
    for h in signal {
        if let Some(Object::Event { signaled, .. }) = e.objects.get(h) {
            *signaled = true;
        }
        e.signal_gen += 1;
    }
}

/// DIK_* scan code of a virtual key (US layout).
fn vk_to_dik(vk: u32) -> u32 {
    const LETTERS: [u32; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D,
        0x15, 0x2C,
    ];
    match vk {
        0x41..=0x5A => LETTERS[(vk - 0x41) as usize],
        0x31..=0x39 => vk - 0x31 + 0x02,
        0x30 => 0x0B,
        0x70..=0x79 => vk - 0x70 + 0x3B, // F1..F10
        0x7A => 0x57,
        0x7B => 0x58,
        0x60..=0x69 => [0x52, 0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49][(vk - 0x60) as usize],
        0x08 => 0x0E,
        0x09 => 0x0F,
        0x0D => 0x1C,
        0x10 | 0xA0 => 0x2A,
        0xA1 => 0x36,
        0x11 | 0xA2 => 0x1D,
        0xA3 => 0x9D,
        0x12 | 0xA4 => 0x38,
        0xA5 => 0xB8,
        0x13 => 0xC5,
        0x14 => 0x3A,
        0x1B => 0x01,
        0x20 => 0x39,
        0x21 => 0xC9,
        0x22 => 0xD1,
        0x23 => 0xCF,
        0x24 => 0xC7,
        0x25 => 0xCB,
        0x26 => 0xC8,
        0x27 => 0xCD,
        0x28 => 0xD0,
        0x2D => 0xD2,
        0x2E => 0xD3,
        0x6A => 0x37,
        0x6B => 0x4E,
        0x6D => 0x4A,
        0x6E => 0x53,
        0x6F => 0xB5,
        0x90 => 0x45,
        0x91 => 0x46,
        0xBA => 0x27,
        0xBB => 0x0D,
        0xBC => 0x33,
        0xBD => 0x0C,
        0xBE => 0x34,
        0xBF => 0x35,
        0xC0 => 0x29,
        0xDB => 0x1A,
        0xDC => 0x2B,
        0xDD => 0x1B,
        0xDE => 0x28,
        _ => 0,
    }
}

// ------------------------------------------------------------- COM ----

fn add_ref(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(1)
}
fn ok(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(DI_OK)
}
fn unsupported(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(0x8000_4001)
}

fn dinput_vtable(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| {
            // every IDirectInput version shares this object's method prefix
            e.g.w32(a.get(2), a.get(0));
            Ret::V(DI_OK)
        }),
        ("AddRef", 1, add_ref),
        ("Release", 1, |_, _| Ret::V(0)),
        ("CreateDevice", 4, create_device),
        ("EnumDevices", 5, |_, _| Ret::V(DI_OK)),
        ("GetDeviceStatus", 2, |e, a| {
            let g = guid(e, a.get(1));
            Ret::V(if g == GUID_SYS_MOUSE || g == GUID_SYS_KEYBOARD { DI_OK } else { DIERR_DEVICENOTREG })
        }),
        ("RunControlPanel", 3, ok),
        ("Initialize", 3, ok),
        ("FindDevice", 4, |_, _| Ret::V(DIERR_DEVICENOTREG)),
        ("CreateDeviceEx", 5, |e, a| {
            // (this, guid, iid, out, outer)
            let args = Args { v: vec![a.get(0), a.get(1), a.get(3), a.get(4)], esp: a.esp };
            create_device(e, &args)
        }),
    ];
    vtable_in(e, "DINPUT.DLL", "IDirectInput", M)
}

fn device_vtable(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| {
            if a.get(2) == 0 {
                return Ret::V(E_POINTER);
            }
            // IDirectInputDevice, 2 ({5944E680..3-C92E-11CF-BFC7-444553540000}) and 7
            // ({57D7C6BC/D-2356-11D3-8E9D-00C04F6844AE}), A and W, share the method layout
            let g = guid(e, a.get(1));
            let ole = g[8..] == [0xC0, 0, 0, 0, 0, 0, 0, 0x46];
            let di = g[8..] == [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00] || g[8..] == [0x8E, 0x9D, 0x00, 0xC0, 0x4F, 0x68, 0x44, 0xAE];
            if ole && g[..8] != [0; 8] || !(ole || di) {
                e.g.w32(a.get(2), 0);
                return Ret::V(E_NOINTERFACE);
            }
            if let Some(d) = e.dinput.devices.get_mut(&a.get(0)) {
                d.refs += 1;
            }
            e.g.w32(a.get(2), a.get(0));
            Ret::V(DI_OK)
        }),
        ("AddRef", 1, |e, a| {
            let d = e.dinput.devices.get_mut(&a.get(0)).map(|d| {
                d.refs += 1;
                d.refs
            });
            Ret::V(d.unwrap_or(1))
        }),
        ("Release", 1, |e, a| {
            let o = a.get(0);
            let Some(d) = e.dinput.devices.get_mut(&o) else { return Ret::V(0) };
            d.refs = d.refs.saturating_sub(1);
            let left = d.refs;
            if left == 0 {
                e.dinput.devices.remove(&o);
                e.heap.free(o);
            }
            Ret::V(left)
        }),
        ("GetCapabilities", 2, |e, a| {
            let Some(d) = e.dinput.devices.get(&a.get(0)) else { return Ret::V(DIERR_NOTINITIALIZED) };
            let p = a.get(1);
            let size = e.g.u32(p).clamp(24, 44);
            e.g.fill(p + 4, size - 4, 0);
            e.g.w32(p + 4, 0x5); // DIDC_ATTACHED | DIDC_EMULATED
            let (ty, axes, buttons) = match d.kind {
                Kind::Mouse => (0x112, 3, 3),  // DIDEVTYPE_MOUSE, DIDEVTYPEMOUSE_TRADITIONAL
                Kind::Keyboard => (0x413, 0, 128), // DIDEVTYPE_KEYBOARD, PCENH
            };
            e.g.w32(p + 8, ty);
            e.g.w32(p + 12, axes);
            e.g.w32(p + 16, buttons);
            Ret::V(DI_OK)
        }),
        ("EnumObjects", 4, |_, _| Ret::V(DI_OK)),
        ("GetProperty", 3, |e, a| {
            // DIPROP_BUFFERSIZE (1): a DIPROPDWORD
            if a.get(1) == 1 {
                let n = e.dinput.devices.get(&a.get(0)).map_or(0, |d| d.buffer_size);
                e.g.w32(a.get(2) + 16, n);
                return Ret::V(DI_OK);
            }
            Ret::V(0x8000_4001)
        }),
        ("SetProperty", 3, |e, a| {
            if a.get(1) == 1 {
                let n = e.g.u32(a.get(2) + 16);
                if let Some(d) = e.dinput.devices.get_mut(&a.get(0)) {
                    d.buffer_size = n.min(4096);
                }
            }
            Ret::V(DI_OK)
        }),
        ("Acquire", 1, |e, a| {
            let Some(d) = e.dinput.devices.get_mut(&a.get(0)) else { return Ret::V(DIERR_NOTINITIALIZED) };
            let was = d.acquired;
            d.acquired = true;
            d.rel = (0, 0, 0);
            Ret::V(if was { S_FALSE } else { DI_OK })
        }),
        ("Unacquire", 1, |e, a| {
            let Some(d) = e.dinput.devices.get_mut(&a.get(0)) else { return Ret::V(DIERR_NOTINITIALIZED) };
            let was = d.acquired;
            d.acquired = false;
            d.buffer.clear();
            Ret::V(if was { DI_OK } else { S_FALSE })
        }),
        ("GetDeviceState", 3, get_device_state),
        ("GetDeviceData", 5, get_device_data),
        ("SetDataFormat", 2, |e, a| {
            let size = e.g.u32(a.get(1) + 12);
            let Some(d) = e.dinput.devices.get_mut(&a.get(0)) else { return Ret::V(DIERR_NOTINITIALIZED) };
            d.state_size = size;
            Ret::V(DI_OK)
        }),
        ("SetEventNotification", 2, |e, a| {
            let Some(d) = e.dinput.devices.get_mut(&a.get(0)) else { return Ret::V(DIERR_NOTINITIALIZED) };
            d.event = a.get(1);
            Ret::V(DI_OK)
        }),
        ("SetCooperativeLevel", 3, |e, a| {
            if let Some(d) = e.dinput.devices.get_mut(&a.get(0)) {
                d.coop = a.get(2);
            }
            Ret::V(DI_OK)
        }),
        ("GetObjectInfo", 4, unsupported),
        ("GetDeviceInfo", 2, |e, a| {
            let Some(kind) = e.dinput.devices.get(&a.get(0)).map(|d| d.kind) else { return Ret::V(DIERR_NOTINITIALIZED) };
            let p = a.get(1);
            let size = e.g.u32(p);
            e.g.fill(p + 4, size.saturating_sub(4).min(1024), 0);
            let g = if kind == Kind::Mouse { GUID_SYS_MOUSE } else { GUID_SYS_KEYBOARD };
            e.g.write(p + 4, &g);
            e.g.write(p + 20, &g);
            e.g.w32(p + 36, if kind == Kind::Mouse { 0x112 } else { 0x413 });
            let name = if kind == Kind::Mouse { "Mouse" } else { "Keyboard" };
            e.g.put_cstr(p + 40, name, 260);
            e.g.put_cstr(p + 300, name, 260);
            Ret::V(DI_OK)
        }),
        ("RunControlPanel", 3, ok),
        ("Initialize", 4, ok),
        // IDirectInputDevice2
        ("CreateEffect", 5, unsupported),
        ("EnumEffects", 4, |_, _| Ret::V(DI_OK)),
        ("GetEffectInfo", 3, unsupported),
        ("GetForceFeedbackState", 2, unsupported),
        ("SendForceFeedbackCommand", 2, unsupported),
        ("EnumCreatedEffectObjects", 4, |_, _| Ret::V(DI_OK)),
        ("Escape", 2, unsupported),
        ("Poll", 1, |_, _| Ret::V(1)), // DI_NOEFFECT: polling is not needed
        ("SendDeviceData", 5, unsupported),
        // IDirectInputDevice7
        ("EnumEffectsInFile", 5, |_, _| Ret::V(DI_OK)),
        ("WriteEffectToFile", 5, unsupported),
    ];
    vtable_in(e, "DINPUT.DLL", "IDirectInputDevice", M)
}

/// IDirectInput::CreateDevice(this, guid, out, outer)
fn create_device(e: &mut Emu, a: &Args) -> Ret {
    if a.get(2) == 0 {
        return Ret::V(E_POINTER);
    }
    let g = guid(e, a.get(1));
    let kind = if g == GUID_SYS_MOUSE {
        Kind::Mouse
    } else if g == GUID_SYS_KEYBOARD {
        Kind::Keyboard
    } else {
        e.g.w32(a.get(2), 0);
        return Ret::V(DIERR_DEVICENOTREG);
    };
    let vt = device_vtable(e);
    let o = new_object(e, vt, 16);
    let state_size = if kind == Kind::Mouse { 16 } else { 256 };
    e.dinput.devices.insert(o, Device { kind, refs: 1, coop: 0, acquired: false, event: 0, buffer_size: 0, buffer: VecDeque::new(), overflow: false, state_size, rel: (0, 0, 0) });
    e.log(&format!("DirectInput: {kind:?} device -> {o:#x}"));
    e.g.w32(a.get(2), o);
    Ret::V(DI_OK)
}

/// GetDeviceState(this, size, data)
fn get_device_state(e: &mut Emu, a: &Args) -> Ret {
    let (size, p) = (a.get(1), a.get(2));
    let Some(d) = e.dinput.devices.get_mut(&a.get(0)) else { return Ret::V(DIERR_NOTINITIALIZED) };
    if !d.acquired {
        return Ret::V(DIERR_NOTACQUIRED);
    }
    if p == 0 || size == 0 {
        return Ret::V(DIERR_INVALIDPARAM);
    }
    let mut out = vec![0u8; size as usize];
    match d.kind {
        Kind::Keyboard => {
            for vk in 0..256u32 {
                let sc = vk_to_dik(vk) as usize;
                if sc != 0 && sc < out.len() && e.user.keys[vk as usize] {
                    out[sc] = 0x80;
                }
            }
        }
        Kind::Mouse => {
            let rel = std::mem::take(&mut d.rel);
            for (i, v) in [rel.0, rel.1, rel.2].into_iter().enumerate() {
                if out.len() >= 4 * i + 4 {
                    out[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            for (i, vk) in [1usize, 2, 4].into_iter().enumerate() {
                if out.len() > 12 + i && e.user.keys[vk] {
                    out[12 + i] = 0x80;
                }
            }
        }
    }
    e.g.write(p, &out);
    Ret::V(DI_OK)
}

/// GetDeviceData(this, cbObjectData, rgdod, pdwInOut, flags): DIDEVICEOBJECTDATA
/// is { dwOfs, dwData, dwTimeStamp, dwSequence } (and uAppData in DirectX 7+).
fn get_device_data(e: &mut Emu, a: &Args) -> Ret {
    let (cb, buf, inout, flags) = (a.get(1), a.get(2), a.get(3), a.get(4));
    let Some(d) = e.dinput.devices.get_mut(&a.get(0)) else { return Ret::V(DIERR_NOTINITIALIZED) };
    if !d.acquired {
        return Ret::V(DIERR_NOTACQUIRED);
    }
    if inout == 0 || cb < 16 {
        return Ret::V(DIERR_INVALIDPARAM);
    }
    let want = e.g.u32(inout);
    let peek = flags & 1 != 0;
    let n = (want as usize).min(d.buffer.len());
    let items: Vec<_> = if buf == 0 && !peek {
        // a NULL buffer with INFINITE count flushes
        d.buffer.drain(..n).collect()
    } else if peek {
        d.buffer.iter().take(n).copied().collect()
    } else {
        d.buffer.drain(..n).collect()
    };
    let overflow = std::mem::take(&mut d.overflow);
    if e.trace_api.contains("dinput") {
        e.log(&format!("DirectInput: GetDeviceData({:#x}, want {want}, flags {flags}) -> {items:?}", a.get(0)));
    }
    if buf != 0 {
        for (i, (ofs, data, time, seq)) in items.iter().enumerate() {
            let p = buf + i as u32 * cb;
            e.g.fill(p, cb, 0);
            e.g.w32(p, *ofs);
            e.g.w32(p + 4, *data);
            e.g.w32(p + 8, *time);
            e.g.w32(p + 12, *seq);
        }
    }
    e.g.w32(inout, items.len() as u32);
    Ret::V(if overflow { DI_BUFFEROVERFLOW } else { DI_OK })
}

pub fn register(r: &mut Registry) {
    // DirectInputCreate(hinst, version, out, outer) and the A/W/Ex forms
    fn create(e: &mut Emu, out: u32) -> Ret {
        if out == 0 {
            return Ret::V(E_POINTER);
        }
        let vt = dinput_vtable(e);
        let o = new_object(e, vt, 16);
        e.g.w32(out, o);
        Ret::V(DI_OK)
    }
    for name in ["DirectInputCreateA", "DirectInputCreateW", "DirectInputCreate"] {
        r.sync("DINPUT.DLL", name, 4, |e, a| create(e, a.get(2)));
    }
    // DirectInputCreateEx(hinst, version, riid, out, outer)
    r.sync("DINPUT.DLL", "DirectInputCreateEx", 5, |e, a| create(e, a.get(3)));
    r.sync("DINPUT.DLL", "DllCanUnloadNow", 0, |_, _| Ret::V(S_FALSE));
}
