//! WINMM.dll

use super::{Object, Registry, Ret};
use crate::process::Emu;

const M: &str = "WINMM.DLL";
const MMSYSERR_NODRIVER: u32 = 6;

pub fn register(r: &mut Registry) {
    r.sync(M, "timeGetTime", 0, |e, _| Ret::V(e.host.poll_ms() as u64 as u32));
    r.sync(M, "timeBeginPeriod", 1, |_, _| Ret::V(0));
    r.sync(M, "timeEndPeriod", 1, |_, _| Ret::V(0));
    r.sync(M, "timeGetDevCaps", 2, |e, a| {
        e.g.w32(a.get(0), 1);
        e.g.w32(a.get(0) + 4, 1_000_000);
        Ret::V(0)
    });
    for (name, n) in [("mixerOpen", 5), ("mixerClose", 1), ("mixerGetLineInfoA", 3), ("mixerGetLineControlsA", 3), ("mixerGetControlDetailsA", 3), ("mixerSetControlDetails", 3), ("mixerGetDevCapsA", 3)] {
        r.sync(M, name, n, |_, _| Ret::V(MMSYSERR_NODRIVER));
    }
    r.sync(M, "mixerGetNumDevs", 0, |_, _| Ret::V(0));
    r.sync(M, "PlaySoundA", 3, |_, _| Ret::V(0));
    r.sync(M, "waveOutGetNumDevs", 0, |_, _| Ret::V(0));
    // no wave devices (sound goes through DirectSound): opening fails,
    // housekeeping on a handle succeeds
    r.sync(M, "waveInGetNumDevs", 0, |_, _| Ret::V(0));
    for (name, n) in [("waveOutOpen", 6), ("waveInOpen", 6)] {
        r.sync(M, name, n, |e, a| {
            if a.get(0) != 0 {
                e.g.w32(a.get(0), 0);
            }
            Ret::V(MMSYSERR_NODRIVER)
        });
    }
    for (name, n) in [("waveOutGetDevCapsA", 3), ("waveOutGetDevCapsW", 3), ("waveInGetDevCapsA", 3), ("waveInGetDevCapsW", 3)] {
        r.sync(M, name, n, |_, _| Ret::V(2)); // MMSYSERR_BADDEVICEID
    }
    for (name, n) in [
        ("waveOutClose", 1),
        ("waveOutReset", 1),
        ("waveOutPause", 1),
        ("waveOutRestart", 1),
        ("waveOutPrepareHeader", 3),
        ("waveOutUnprepareHeader", 3),
        ("waveOutGetPosition", 3),
        ("waveOutSetVolume", 2),
        ("waveInClose", 1),
        ("waveInReset", 1),
        ("waveInStart", 1),
        ("waveInStop", 1),
        ("waveInPrepareHeader", 3),
        ("waveInUnprepareHeader", 3),
        ("waveInAddBuffer", 3),
    ] {
        r.sync(M, name, n, |_, _| Ret::V(0));
    }
    r.sync(M, "waveOutWrite", 3, |_, _| Ret::V(5)); // MMSYSERR_INVALHANDLE
    r.sync(M, "waveOutGetVolume", 2, |e, a| {
        if a.get(1) != 0 {
            e.g.w32(a.get(1), 0xFFFF_FFFF);
        }
        Ret::V(0)
    });
    mmio_register(r);
}

// ------------------------------------------------------------------ mmio
// Read-only RIFF file I/O (DirectX SDK CWaveFile).  The whole file sits in
// guest memory and doubles as the MMIOINFO I/O buffer, so mmioGetInfo /
// mmioAdvance never need to refill it.

const MMIOERR_FILENOTFOUND: u32 = 257;
const MMIOERR_CANNOTSEEK: u32 = 264;
const MMIOERR_CHUNKNOTFOUND: u32 = 265;
const FOURCC_RIFF: u32 = u32::from_le_bytes(*b"RIFF");
const FOURCC_LIST: u32 = u32::from_le_bytes(*b"LIST");
const FOURCC_MEM: u32 = u32::from_le_bytes(*b"MEM ");
const FOURCC_DOS: u32 = u32::from_le_bytes(*b"DOS ");

fn mmio_state(e: &mut Emu, h: u32) -> Option<(u32, u32, u32)> {
    match e.objects.get(h) {
        Some(Object::Mmio { base, size, pos, .. }) => Some((*base, *size, *pos)),
        _ => None,
    }
}

fn mmio_set_pos(e: &mut Emu, h: u32, p: u32) {
    if let Some(Object::Mmio { pos, .. }) = e.objects.get(h) {
        *pos = p;
    }
}

fn mmio_open(e: &mut Emu, name: u32, info: u32, flags: u32) -> Ret {
    let set_err = |e: &mut Emu, err: u32| {
        if info != 0 {
            e.g.w32(info + 12, err);
        }
    };
    // writing is not supported (no game writes RIFF files)
    if flags & 0x1003 != 0 {
        set_err(e, MMIOERR_CANNOTSEEK);
        return Ret::V(0);
    }
    let (base, size, owned) = if info != 0 && e.g.u32(info + 4) == FOURCC_MEM {
        (e.g.u32(info + 24), e.g.u32(info + 20), false)
    } else {
        let path = e.g.cstr(name);
        let key = e.vfs.file_key(&path);
        let Some(data) = e.vfs.data(&key).map(|d| d.to_vec()) else {
            set_err(e, MMIOERR_FILENOTFOUND);
            return Ret::V(0);
        };
        if flags & 0x4000 != 0 {
            // MMIO_EXIST
            return Ret::V(1);
        }
        let base = e.alloc(data.len().max(1) as u32);
        e.g.slice_mut(base, data.len()).copy_from_slice(&data);
        (base, data.len() as u32, true)
    };
    set_err(e, 0);
    Ret::V(e.objects.add(Object::Mmio { base, size, pos: 0, owned }))
}

fn mmio_descend(e: &mut Emu, h: u32, ck: u32, parent: u32, flags: u32) -> Ret {
    let Some((base, size, mut pos)) = mmio_state(e, h) else { return Ret::V(MMIOERR_CHUNKNOTFOUND) };
    let end = if parent != 0 { (e.g.u32(parent + 12) + e.g.u32(parent + 4)).min(size) } else { size };
    let (want_id, want_type) = (e.g.u32(ck), e.g.u32(ck + 8));
    loop {
        if pos + 8 > end {
            return Ret::V(MMIOERR_CHUNKNOTFOUND);
        }
        let id = e.g.u32(base + pos);
        let len = e.g.u32(base + pos + 4);
        let list = id == FOURCC_RIFF || id == FOURCC_LIST;
        let ty = if list && pos + 12 <= end { e.g.u32(base + pos + 8) } else { 0 };
        let hit = match flags & 0x70 {
            0x10 => id == want_id,
            0x20 => id == FOURCC_RIFF && ty == want_type,
            0x40 => id == FOURCC_LIST && ty == want_type,
            _ => true,
        };
        if hit {
            e.g.w32(ck, id);
            e.g.w32(ck + 4, len);
            e.g.w32(ck + 8, if list { ty } else { 0 });
            e.g.w32(ck + 12, pos + 8);
            e.g.w32(ck + 16, 0);
            mmio_set_pos(e, h, pos + if list { 12 } else { 8 });
            return Ret::V(0);
        }
        pos = pos.saturating_add(8).saturating_add(len).saturating_add(len & 1);
    }
}

fn mmio_fill_info(e: &mut Emu, h: u32, info: u32) {
    let Some((base, size, pos)) = mmio_state(e, h) else { return };
    let w = [0, FOURCC_DOS, 0, 0, 0, size, base, base + pos, base + size, base + size, 0, size];
    for (i, v) in w.iter().enumerate() {
        e.g.w32(info + 4 * i as u32, *v);
    }
    e.g.w32(info + 68, h);
}

fn mmio_register(r: &mut Registry) {
    r.sync(M, "mmioOpenA", 3, |e, a| mmio_open(e, a.get(0), a.get(1), a.get(2)));
    r.sync(M, "mmioClose", 2, |e, a| {
        if let Some(Object::Mmio { base, owned: true, .. }) = e.objects.map.remove(&a.get(0)) {
            e.heap.free(base);
        }
        Ret::V(0)
    });
    r.sync(M, "mmioRead", 3, |e, a| {
        let Some((base, size, pos)) = mmio_state(e, a.get(0)) else { return Ret::V(u32::MAX) };
        let n = (a.get(2) as i32).max(0) as u32;
        let n = n.min(size.saturating_sub(pos));
        let src = e.g.slice(base + pos, n as usize).to_vec();
        e.g.slice_mut(a.get(1), n as usize).copy_from_slice(&src);
        mmio_set_pos(e, a.get(0), pos + n);
        Ret::V(n)
    });
    r.sync(M, "mmioSeek", 3, |e, a| {
        let Some((_, size, pos)) = mmio_state(e, a.get(0)) else { return Ret::V(u32::MAX) };
        let off = a.get(1) as i32 as i64;
        let p = match a.get(2) {
            0 => off,
            1 => pos as i64 + off,
            _ => size as i64 + off,
        };
        if p < 0 {
            return Ret::V(u32::MAX);
        }
        mmio_set_pos(e, a.get(0), p as u32);
        Ret::V(p as u32)
    });
    r.sync(M, "mmioDescend", 4, |e, a| mmio_descend(e, a.get(0), a.get(1), a.get(2), a.get(3)));
    r.sync(M, "mmioAscend", 3, |e, a| {
        let ck = a.get(1);
        let len = e.g.u32(ck + 4);
        let p = e.g.u32(ck + 12) + len + (len & 1);
        mmio_set_pos(e, a.get(0), p);
        Ret::V(0)
    });
    r.sync(M, "mmioGetInfo", 3, |e, a| {
        mmio_fill_info(e, a.get(0), a.get(1));
        Ret::V(0)
    });
    r.sync(M, "mmioSetInfo", 3, |e, a| {
        if let Some((base, _, _)) = mmio_state(e, a.get(0)) {
            let next = e.g.u32(a.get(1) + 28);
            mmio_set_pos(e, a.get(0), next.wrapping_sub(base));
        }
        Ret::V(0)
    });
    // the buffer already holds the whole file: advancing only reports EOF
    r.sync(M, "mmioAdvance", 3, |e, a| {
        let (h, info) = (a.get(0), a.get(1));
        if info != 0 {
            if let Some((base, _, _)) = mmio_state(e, h) {
                let next = e.g.u32(info + 28);
                mmio_set_pos(e, h, next.wrapping_sub(base));
            }
            mmio_fill_info(e, h, info);
        }
        Ret::V(0)
    });
}
