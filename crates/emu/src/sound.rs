//! DirectSound emulation.  Sound buffers live in guest memory, so Lock hands
//! the game real pointers; the runtime mixes every playing secondary buffer
//! (honouring frequency, volume and pan) into a stereo f32 stream that the
//! embedding pulls with [render] and plays through WebAudio.  Play cursors
//! advance only as audio is rendered, so streaming code (bass.dll polls
//! GetCurrentPosition and refills a looping buffer) follows the real audio
//! clock.

use std::collections::BTreeMap;

use crate::api::{boxed, call_guest, Args, Registry, Ret};
use crate::gfx::{guid, guid_str, new_object, vtable_in, Method};
use crate::process::{with, Emu};

const DS_OK: u32 = 0;
const E_NOINTERFACE: u32 = 0x8000_4002;
const DSERR_INVALIDPARAM: u32 = 0x8007_0057;
const DSERR_UNSUPPORTED: u32 = 0x8000_4001;
const DSERR_CONTROLUNAVAIL: u32 = 0x8878_001E;
const DSERR_OBJECTNOTFOUND: u32 = 0x8878_1161;

const DSBCAPS_PRIMARYBUFFER: u32 = 0x1;
const DSBPLAY_LOOPING: u32 = 0x1;
const DSBSTATUS_PLAYING: u32 = 0x1;
const DSBSTATUS_LOOPING: u32 = 0x4;
const DSBLOCK_FROMWRITECURSOR: u32 = 0x1;
const DSBLOCK_ENTIREBUFFER: u32 = 0x2;

#[derive(Clone, Debug)]
pub struct Buffer {
    pub obj: u32,
    pub flags: u32,
    /// guest address and size of the sample data (shared by duplicates)
    pub data: u32,
    pub size: u32,
    pub channels: u32,
    pub bits: u32,
    pub rate: u32,
    /// playback frequency (SetFrequency), Hz
    pub freq: u32,
    /// hundredths of a dB: 0 = full, -10000 = silent
    pub volume: i32,
    pub pan: i32,
    pub playing: bool,
    pub looping: bool,
    /// play position in sample frames (fractional while resampling)
    pub pos: f64,
}

impl Buffer {
    fn frame_bytes(&self) -> u32 {
        (self.channels * self.bits / 8).max(1)
    }
    fn primary(&self) -> bool {
        self.flags & DSBCAPS_PRIMARYBUFFER != 0
    }
    /// (play, write) cursors in bytes
    fn cursors(&self) -> (u32, u32) {
        if self.primary() || self.size == 0 {
            return (0, 0);
        }
        let fb = self.frame_bytes();
        let play = (self.pos as u32 * fb) % self.size;
        if !self.playing {
            return (play, play);
        }
        // the hardware has already fetched a little ahead of the play cursor
        let lead = ((self.freq as u64 * fb as u64 * 15 / 1000) as u32 / fb * fb).min(self.size / 2);
        (play, (play + lead) % self.size)
    }
}

#[derive(Default)]
pub struct DirectSound {
    pub buffers: BTreeMap<u32, Buffer>,
    /// output sample rate set by the embedding (0: no audio device; buffers do not advance)
    pub out_rate: u32,
    pub created: bool,
}

/// Mix "frames" stereo frames at the output rate into "out" (interleaved L R).
pub fn render(e: &mut Emu, frames: usize, out: &mut Vec<f32>) {
    out.clear();
    out.resize(frames * 2, 0.0);
    let rate = e.ds.out_rate.max(1) as f64;
    let g = &e.g;
    for b in e.ds.buffers.values_mut() {
        if !b.playing || b.primary() || b.size == 0 {
            continue;
        }
        let fb = b.frame_bytes();
        let nframes = (b.size / fb) as f64;
        if nframes < 1.0 {
            continue;
        }
        let step = b.freq.max(1) as f64 / rate;
        let gain = if b.volume <= -10000 { 0.0 } else { 10f64.powf(b.volume as f64 / 2000.0) };
        let (gl, gr) = if b.pan > 0 {
            (gain * 10f64.powf(-(b.pan.min(10000) as f64) / 2000.0), gain)
        } else {
            (gain, gain * 10f64.powf(b.pan.max(-10000) as f64 / 2000.0))
        };
        let data = g.slice(b.data, b.size as usize);
        let sample = |i: usize, ch: u32| -> f64 {
            let off = i * fb as usize + (ch * b.bits / 8) as usize;
            if b.bits == 8 {
                (data[off] as f64 - 128.0) / 128.0
            } else {
                i16::from_le_bytes([data[off], data[off + 1]]) as f64 / 32768.0
            }
        };
        for k in 0..frames {
            let i = b.pos as usize;
            let (l, r) = if b.channels >= 2 { (sample(i, 0), sample(i, 1)) } else { let m = sample(i, 0); (m, m) };
            out[2 * k] += (l * gl) as f32;
            out[2 * k + 1] += (r * gr) as f32;
            b.pos += step;
            if b.pos >= nframes {
                if b.looping {
                    b.pos -= nframes * (b.pos / nframes).floor();
                } else {
                    b.pos = 0.0;
                    b.playing = false;
                    break;
                }
            }
        }
    }
    for s in out.iter_mut() {
        *s = s.clamp(-1.0, 1.0);
    }
}

fn buf<'e>(e: &'e mut Emu, a: &Args) -> Option<&'e mut Buffer> {
    e.ds.buffers.get_mut(&a.get(0))
}

fn ok(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(DS_OK)
}
fn one(_: &mut Emu, _: &Args) -> Ret {
    Ret::V(1)
}

// ------------------------------------------------------------ IDirectSound --

fn ds_vtable(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| {
            let g = guid_str(&guid(e, a.get(1)));
            // IUnknown, IDirectSound
            if g == "00000000-0000-0000-C000-000000000046" || g == "279AFA83-4981-11CE-A521-0020AF0BE560" {
                e.g.w32(a.get(2), a.get(0));
                return Ret::V(DS_OK);
            }
            e.g.w32(a.get(2), 0);
            Ret::V(E_NOINTERFACE)
        }),
        ("AddRef", 1, one),
        ("Release", 1, |_, _| Ret::V(0)),
        ("CreateSoundBuffer", 4, create_sound_buffer),
        ("GetCaps", 2, |e, a| {
            let p = a.get(1);
            e.g.fill(p + 4, 92, 0);
            // PRIMARYMONO|PRIMARYSTEREO|PRIMARY8BIT|PRIMARY16BIT|CONTINUOUSRATE|SECONDARYMONO|SECONDARYSTEREO|SECONDARY8BIT|SECONDARY16BIT
            e.g.w32(p + 4, 0x0F | 0x10 | 0xF00);
            e.g.w32(p + 8, 100);
            e.g.w32(p + 12, 200_000);
            e.g.w32(p + 20, 64);
            e.g.w32(p + 24, 64);
            e.g.w32(p + 28, 64);
            Ret::V(DS_OK)
        }),
        ("DuplicateSoundBuffer", 3, |e, a| {
            let Some(src) = e.ds.buffers.get(&a.get(1)).cloned() else { return Ret::V(DSERR_INVALIDPARAM) };
            let vt = dsb_vtable(e);
            let obj = new_object(e, vt, 16);
            e.ds.buffers.insert(obj, Buffer { obj, playing: false, pos: 0.0, ..src });
            e.g.w32(a.get(2), obj);
            Ret::V(DS_OK)
        }),
        ("SetCooperativeLevel", 3, ok),
        ("Compact", 1, ok),
        ("GetSpeakerConfig", 2, |e, a| {
            e.g.w32(a.get(1), 4); // DSSPEAKER_STEREO
            Ret::V(DS_OK)
        }),
        ("SetSpeakerConfig", 2, ok),
        ("Initialize", 2, ok),
        // IDirectSound8: a driver certified by Microsoft
        ("VerifyCertification", 2, |e, a| {
            if a.get(1) != 0 {
                e.g.w32(a.get(1), 0); // DS_CERTIFIED
            }
            Ret::V(DS_OK)
        }),
    ];
    vtable_in(e, "DSOUND.DLL", "IDirectSound", M)
}

fn create_sound_buffer(e: &mut Emu, a: &Args) -> Ret {
    let d = a.get(1);
    if d == 0 || a.get(2) == 0 {
        return Ret::V(DSERR_INVALIDPARAM);
    }
    let flags = e.g.u32(d + 4);
    let size = e.g.u32(d + 8);
    let wfx = e.g.u32(d + 16);
    let primary = flags & DSBCAPS_PRIMARYBUFFER != 0;
    let (channels, rate, bits) = if wfx != 0 {
        (e.g.u16(wfx + 2) as u32, e.g.u32(wfx + 4), e.g.u16(wfx + 14) as u32)
    } else {
        (2, 22050, 16)
    };
    if !primary && (size < 4 || !(bits == 8 || bits == 16) || !(1..=2).contains(&channels)) {
        e.log(&format!("DirectSound: unsupported buffer {size} bytes, {channels} ch, {bits} bit"));
        return Ret::V(DSERR_UNSUPPORTED);
    }
    let data = if primary { 0 } else { e.alloc(size) };
    let vt = dsb_vtable(e);
    let obj = new_object(e, vt, 16);
    e.ds.buffers.insert(
        obj,
        Buffer { obj, flags, data, size: if primary { 0 } else { size }, channels, bits, rate, freq: rate, volume: 0, pan: 0, playing: false, looping: false, pos: 0.0 },
    );
    e.g.w32(a.get(2), obj);
    Ret::V(DS_OK)
}

// ------------------------------------------------------ IDirectSoundBuffer --

fn dsb_vtable(e: &mut Emu) -> u32 {
    const M: &[Method] = &[
        ("QueryInterface", 3, |e, a| {
            let g = guid_str(&guid(e, a.get(1)));
            if g == "00000000-0000-0000-C000-000000000046" || g == "279AFA85-4981-11CE-A521-0020AF0BE560" {
                e.g.w32(a.get(2), a.get(0));
                return Ret::V(DS_OK);
            }
            e.g.w32(a.get(2), 0);
            Ret::V(E_NOINTERFACE)
        }),
        ("AddRef", 1, one),
        ("Release", 1, |e, a| {
            // the sample memory is shared with duplicates: keep it, stop mixing this one
            e.ds.buffers.remove(&a.get(0));
            Ret::V(0)
        }),
        ("GetCaps", 2, |e, a| {
            let Some(b) = buf(e, a).cloned() else { return Ret::V(DSERR_INVALIDPARAM) };
            let p = a.get(1);
            e.g.w32(p + 4, b.flags);
            e.g.w32(p + 8, b.size);
            e.g.w32(p + 12, 0);
            e.g.w32(p + 16, 0);
            Ret::V(DS_OK)
        }),
        ("GetCurrentPosition", 3, |e, a| {
            let Some(b) = buf(e, a).cloned() else { return Ret::V(DSERR_INVALIDPARAM) };
            let (play, write) = b.cursors();
            if a.get(1) != 0 {
                e.g.w32(a.get(1), play);
            }
            if a.get(2) != 0 {
                e.g.w32(a.get(2), write);
            }
            Ret::V(DS_OK)
        }),
        ("GetFormat", 4, |e, a| {
            let Some(b) = buf(e, a).cloned() else { return Ret::V(DSERR_INVALIDPARAM) };
            let p = a.get(1);
            if p != 0 && a.get(2) >= 16 {
                let fb = b.frame_bytes();
                e.g.w16(p, 1);
                e.g.w16(p + 2, b.channels as u16);
                e.g.w32(p + 4, b.rate);
                e.g.w32(p + 8, b.rate * fb);
                e.g.w16(p + 12, fb as u16);
                e.g.w16(p + 14, b.bits as u16);
                if a.get(2) >= 18 {
                    e.g.w16(p + 16, 0);
                }
            }
            if a.get(3) != 0 {
                e.g.w32(a.get(3), 18);
            }
            Ret::V(DS_OK)
        }),
        ("GetVolume", 2, |e, a| {
            let v = buf(e, a).map_or(0, |b| b.volume);
            e.g.w32(a.get(1), v as u32);
            Ret::V(DS_OK)
        }),
        ("GetPan", 2, |e, a| {
            let v = buf(e, a).map_or(0, |b| b.pan);
            e.g.w32(a.get(1), v as u32);
            Ret::V(DS_OK)
        }),
        ("GetFrequency", 2, |e, a| {
            let v = buf(e, a).map_or(0, |b| b.freq);
            e.g.w32(a.get(1), v);
            Ret::V(DS_OK)
        }),
        ("GetStatus", 2, |e, a| {
            let s = buf(e, a).map_or(0, |b| if b.playing { DSBSTATUS_PLAYING | if b.looping { DSBSTATUS_LOOPING } else { 0 } } else { 0 });
            e.g.w32(a.get(1), s);
            Ret::V(DS_OK)
        }),
        ("Initialize", 3, ok),
        ("Lock", 8, |e, a| {
            let Some(b) = buf(e, a).cloned() else { return Ret::V(DSERR_INVALIDPARAM) };
            if b.size == 0 {
                return Ret::V(DSERR_INVALIDPARAM);
            }
            let flags = a.get(7);
            let mut off = a.get(1) % b.size;
            let mut bytes = a.get(2).min(b.size);
            if flags & DSBLOCK_FROMWRITECURSOR != 0 {
                off = b.cursors().1;
            }
            if flags & DSBLOCK_ENTIREBUFFER != 0 {
                bytes = b.size;
            }
            let first = bytes.min(b.size - off);
            e.g.w32(a.get(3), b.data + off);
            e.g.w32(a.get(4), first);
            if a.get(5) != 0 {
                e.g.w32(a.get(5), if bytes > first { b.data } else { 0 });
            }
            if a.get(6) != 0 {
                e.g.w32(a.get(6), bytes - first);
            }
            Ret::V(DS_OK)
        }),
        ("Play", 4, |e, a| {
            if let Some(b) = buf(e, a) {
                b.playing = true;
                b.looping = a.get(3) & DSBPLAY_LOOPING != 0;
            }
            Ret::V(DS_OK)
        }),
        ("SetCurrentPosition", 2, |e, a| {
            let p = a.get(1);
            if let Some(b) = buf(e, a) {
                b.pos = (p / b.frame_bytes()) as f64;
            }
            Ret::V(DS_OK)
        }),
        ("SetFormat", 2, ok),
        ("SetVolume", 2, |e, a| {
            let v = a.i(1).clamp(-10000, 0);
            if let Some(b) = buf(e, a) {
                b.volume = v;
            }
            Ret::V(DS_OK)
        }),
        ("SetPan", 2, |e, a| {
            let v = a.i(1).clamp(-10000, 10000);
            if let Some(b) = buf(e, a) {
                b.pan = v;
            }
            Ret::V(DS_OK)
        }),
        ("SetFrequency", 2, |e, a| {
            let f = a.get(1);
            if let Some(b) = buf(e, a) {
                b.freq = if f == 0 { b.rate } else { f.clamp(100, 200_000) };
            }
            Ret::V(DS_OK)
        }),
        ("Stop", 1, |e, a| {
            if let Some(b) = buf(e, a) {
                b.playing = false;
            }
            Ret::V(DS_OK)
        }),
        ("Unlock", 5, ok),
        ("Restore", 1, ok),
        // IDirectSoundBuffer8 (the same object answers for it): effects are
        // not mixed; clearing them succeeds (BASS does so before releasing a buffer)
        ("SetFX", 4, |e, a| {
            if a.get(1) == 0 {
                return Ret::V(DS_OK);
            }
            if a.get(3) != 0 {
                for i in 0..a.get(1) {
                    e.g.w32(a.get(3) + 4 * i, 2); // DSFXR_FAILED
                }
            }
            Ret::V(DSERR_CONTROLUNAVAIL)
        }),
        ("AcquireResources", 4, ok),
        ("GetObjectInPath", 5, |e, a| {
            if a.get(4) != 0 {
                e.g.w32(a.get(4), 0);
            }
            Ret::V(DSERR_OBJECTNOTFOUND)
        }),
    ];
    vtable_in(e, "DSOUND.DLL", "IDirectSoundBuffer", M)
}

/// A new IDirectSound object.
pub fn create_object(e: &mut Emu) -> u32 {
    let vt = ds_vtable(e);
    let obj = new_object(e, vt, 16);
    e.ds.created = true;
    e.log(&format!("DirectSoundCreate -> {obj:#x} (output {} Hz)", e.ds.out_rate));
    obj
}

/// CLSID_DirectSound / CLSID_DirectSound8 (for CoCreateInstance).
pub fn is_directsound_clsid(g: &str) -> bool {
    g == "47D4D946-62E8-11CF-93BC-444553540000" || g == "3901CC3F-84B5-4FA4-BA35-AA8172B8A09B"
}

fn direct_sound_create(e: &mut Emu, a: &Args) -> Ret {
    if a.get(1) == 0 {
        return Ret::V(DSERR_INVALIDPARAM);
    }
    let obj = create_object(e);
    e.g.w32(a.get(1), obj);
    Ret::V(DS_OK)
}

pub fn register(r: &mut Registry) {
    r.sync("DSOUND.DLL", "DirectSoundCreate", 3, direct_sound_create);
    r.sync("DSOUND.DLL", "DirectSoundCreate8", 3, direct_sound_create);
    // as on a real system: the primary sound driver (lpGuid = NULL), then the
    // device itself (bass.dll only lists entries that have a GUID)
    r.asynch("DSOUND.DLL", "DirectSoundEnumerateA", 2, |a| {
        boxed(async move {
            let (desc, module) = with(|e| (e.alloc_cstr("Primary Sound Driver"), e.alloc_cstr("")));
            if call_guest(a.get(0), vec![0, desc, module, a.get(1)]).await == 0 {
                return Ret::V(DS_OK);
            }
            let (g, desc, module) = with(|e| {
                let g = e.alloc(16);
                // {B2F586D4-5558-49D1-A07B-3249DBBB33C2}: an arbitrary, stable device id
                e.g.write(g, &[0xD4, 0x86, 0xF5, 0xB2, 0x58, 0x55, 0xD1, 0x49, 0xA0, 0x7B, 0x32, 0x49, 0xDB, 0xBB, 0x33, 0xC2]);
                (g, e.alloc_cstr("Web Audio"), e.alloc_cstr("webaudio.drv"))
            });
            call_guest(a.get(0), vec![g, desc, module, a.get(1)]).await;
            Ret::V(DS_OK)
        })
    });
    r.sync("DSOUND.DLL", "DirectSoundCaptureEnumerateA", 2, |_, _| Ret::V(DS_OK));
}
