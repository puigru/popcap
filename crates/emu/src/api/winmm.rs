//! WINMM.dll

use super::{Registry, Ret};

const M: &str = "WINMM.DLL";
const MMSYSERR_NODRIVER: u32 = 6;

pub fn register(r: &mut Registry) {
    r.sync(M, "timeGetTime", 0, |e, _| Ret::V(e.host.now_ms() as u64 as u32));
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
}
