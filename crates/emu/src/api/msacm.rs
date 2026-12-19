//! MSACM32: audio compression manager streams decoding MS ADPCM, IMA ADPCM
//! and MPEG Layer 3 to 16-bit PCM (Feeding Frenzy's sounds and music).

use std::collections::VecDeque;

use super::{Object, Registry, Ret};
use crate::process::Emu;

const A: &str = "MSACM32.DLL";
const ACMERR_NOTPOSSIBLE: u32 = 512;
const MMSYSERR_INVALHANDLE: u32 = 5;
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_ADPCM: u16 = 2;
const WAVE_FORMAT_IMA_ADPCM: u16 = 0x11;
const WAVE_FORMAT_MPEGLAYER3: u16 = 0x55;

pub enum Codec {
    MsAdpcm { coefs: Vec<(i32, i32)> },
    ImaAdpcm,
    Mp3 { dec: Box<nanomp3::Decoder>, input: Vec<u8>, output: VecDeque<u8> },
}

pub struct Stream {
    codec: Codec,
    channels: u32,
    block_align: u32,
    samples_per_block: u32,
    src_avg_bytes: u32,
    dst_avg_bytes: u32,
    /// destination: 8 or 16 bits per sample
    dst_bits: u32,
}

impl Stream {
    /// PCM bytes per source block (block codecs)
    fn block_out(&self) -> u32 {
        self.samples_per_block * self.channels * self.dst_bits / 8
    }
}

/// WAVEFORMATEX fields: (tag, channels, rate, avg bytes, block align, bits, extra size)
fn wfx(e: &Emu, p: u32) -> (u16, u32, u32, u32, u32, u32, u32) {
    (e.g.u16(p), e.g.u16(p + 2) as u32, e.g.u32(p + 4), e.g.u32(p + 8), e.g.u16(p + 12) as u32, e.g.u16(p + 14) as u32, e.g.u16(p + 16) as u32)
}

fn open(e: &Emu, src: u32, dst: u32) -> Option<Stream> {
    let (tag, ch, _rate, avg, align, _bits, cb) = wfx(e, src);
    let (dtag, dch, _drate, davg, _dalign, dbits, _) = wfx(e, dst);
    if dtag != WAVE_FORMAT_PCM || dch != ch || !(dbits == 8 || dbits == 16) || !(1..=2).contains(&ch) {
        return None;
    }
    let (codec, spb) = match tag {
        WAVE_FORMAT_ADPCM => {
            let spb = if cb >= 4 { e.g.u16(src + 18) as u32 } else { (align - 7 * ch) * 2 / ch + 2 };
            let n = if cb >= 4 { e.g.u16(src + 20) as u32 } else { 0 };
            let mut coefs: Vec<(i32, i32)> = (0..n).map(|i| (e.g.u16(src + 22 + 4 * i) as i16 as i32, e.g.u16(src + 24 + 4 * i) as i16 as i32)).collect();
            if coefs.is_empty() {
                coefs = vec![(256, 0), (512, -256), (0, 0), (192, 64), (240, 0), (460, -208), (392, -232)];
            }
            (Codec::MsAdpcm { coefs }, spb)
        }
        WAVE_FORMAT_IMA_ADPCM => {
            let spb = if cb >= 2 { e.g.u16(src + 18) as u32 } else { (align - 4 * ch) * 2 / ch + 1 };
            (Codec::ImaAdpcm, spb)
        }
        WAVE_FORMAT_MPEGLAYER3 => (Codec::Mp3 { dec: Box::new(nanomp3::Decoder::new()), input: Vec::new(), output: VecDeque::new() }, 0),
        _ => return None,
    };
    if spb == 0 && !matches!(codec, Codec::Mp3 { .. }) {
        return None;
    }
    Some(Stream { codec, channels: ch, block_align: align.max(1), samples_per_block: spb, src_avg_bytes: avg, dst_avg_bytes: davg, dst_bits: dbits })
}

const MS_ADAPT: [i32; 16] = [230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230];

/// One MS ADPCM block -> interleaved samples.
fn ms_adpcm_block(b: &[u8], ch: usize, spb: usize, coefs: &[(i32, i32)], out: &mut Vec<i16>) {
    if b.len() < 7 * ch {
        return;
    }
    let rd16 = |o: usize| i16::from_le_bytes([b[o], b[o + 1]]) as i32;
    let mut pred = [0usize; 2];
    let mut delta = [0i32; 2];
    let mut s1 = [0i32; 2];
    let mut s2 = [0i32; 2];
    for c in 0..ch {
        pred[c] = (b[c] as usize).min(coefs.len().saturating_sub(1));
        delta[c] = rd16(ch + 2 * c);
        s1[c] = rd16(3 * ch + 2 * c);
        s2[c] = rd16(5 * ch + 2 * c);
    }
    for c in 0..ch {
        out.push(s2[c] as i16);
    }
    for c in 0..ch {
        out.push(s1[c] as i16);
    }
    let mut c = 0;
    let mut produced = 2 * ch;
    for &byte in &b[7 * ch..] {
        for nib in [byte >> 4, byte & 15] {
            if produced >= spb * ch {
                return;
            }
            let (c1, c2) = coefs[pred[c]];
            // C division (toward zero), as in Microsoft's codec
            let p = (s1[c] * c1 + s2[c] * c2) / 256;
            let sn = if nib & 8 != 0 { nib as i32 - 16 } else { nib as i32 };
            let v = (p + sn * delta[c]).clamp(-32768, 32767);
            s2[c] = s1[c];
            s1[c] = v;
            delta[c] = ((MS_ADAPT[nib as usize] * delta[c]) >> 8).max(16);
            out.push(v as i16);
            produced += 1;
            c = (c + 1) % ch;
        }
    }
}

const IMA_INDEX: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// One IMA ADPCM block -> interleaved samples.
fn ima_adpcm_block(b: &[u8], ch: usize, spb: usize, out: &mut Vec<i16>) {
    if b.len() < 4 * ch {
        return;
    }
    let mut pred = [0i32; 2];
    let mut idx = [0i32; 2];
    for c in 0..ch {
        pred[c] = i16::from_le_bytes([b[4 * c], b[4 * c + 1]]) as i32;
        idx[c] = (b[4 * c + 2] as i32).clamp(0, 88);
    }
    let base = out.len();
    out.resize(base + spb * ch, 0);
    for c in 0..ch {
        out[base + c] = pred[c] as i16;
    }
    // data: 4-byte groups per channel, 8 samples each, low nibble first
    let data = &b[4 * ch..];
    let mut n = [1usize; 2];
    for (g, chunk) in data.chunks(4).enumerate() {
        let c = g % ch;
        for &byte in chunk {
            for nib in [byte & 15, byte >> 4] {
                if n[c] >= spb {
                    continue;
                }
                let step = IMA_STEP[idx[c] as usize];
                let mut diff = step >> 3;
                if nib & 4 != 0 {
                    diff += step;
                }
                if nib & 2 != 0 {
                    diff += step >> 1;
                }
                if nib & 1 != 0 {
                    diff += step >> 2;
                }
                pred[c] = if nib & 8 != 0 { pred[c] - diff } else { pred[c] + diff }.clamp(-32768, 32767);
                idx[c] = (idx[c] + IMA_INDEX[nib as usize]).clamp(0, 88);
                out[base + n[c] * ch + c] = pred[c] as i16;
                n[c] += 1;
            }
        }
    }
}

fn to_bytes(samples: &[i16], bits: u32) -> Vec<u8> {
    if bits == 8 {
        samples.iter().map(|&s| ((s as i32 >> 8) + 128) as u8).collect()
    } else {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }
}

/// Decode buffered MP3 input; keep the last few frames until more data (or the end) arrives.
fn mp3_pump(dec: &mut nanomp3::Decoder, input: &mut Vec<u8>, output: &mut VecDeque<u8>, bits: u32, end: bool) {
    let mut pcm = vec![0i16; nanomp3::MAX_SAMPLES_PER_FRAME];
    let mut pos = 0;
    // frames are recognised by the frames after them: hold back ~4 frames
    let reserve = if end { 0 } else { 4 * 1441 };
    while input.len() > pos + reserve {
        let (used, r) = dec.decode(&input[pos..], &mut pcm);
        if used == 0 {
            break;
        }
        pos += used;
        if let Ok(info) = r {
            let n = info.samples_produced * info.channels.num() as usize;
            output.extend(to_bytes(&pcm[..n], bits));
        }
    }
    input.drain(..pos);
}

fn stream<'a>(e: &'a mut Emu, h: u32) -> Option<&'a mut Stream> {
    match e.objects.get(h) {
        Some(Object::Acm(s)) => Some(s),
        _ => None,
    }
}

pub fn register(r: &mut Registry) {
    // acmStreamOpen(phas, had, pwfxSrc, pwfxDst, pwfltr, callback, instance, flags)
    r.sync(A, "acmStreamOpen", 8, |e, a| {
        let Some(s) = open(e, a.get(2), a.get(3)) else {
            return Ret::V(ACMERR_NOTPOSSIBLE);
        };
        if a.get(7) & 1 != 0 {
            // ACM_STREAMOPENF_QUERY: can this conversion be done?
            return Ret::V(0);
        }
        let h = e.objects.add(Object::Acm(Box::new(s)));
        if a.get(0) != 0 {
            e.g.w32(a.get(0), h);
        }
        Ret::V(0)
    });
    r.sync(A, "acmStreamClose", 2, |e, a| {
        e.objects.map.remove(&a.get(0));
        Ret::V(0)
    });
    // acmStreamSize(has, cbInput, pdwOutputBytes, flags): 0 = source -> dest bytes, 1 = dest -> source
    r.sync(A, "acmStreamSize", 4, |e, a| {
        let (cb, out, dest) = (a.get(1), a.get(2), a.get(3) & 1 != 0);
        let Some(s) = stream(e, a.get(0)) else { return Ret::V(MMSYSERR_INVALHANDLE) };
        let n = match s.codec {
            Codec::Mp3 { .. } => {
                let src_rate = if s.src_avg_bytes > 0 { s.src_avg_bytes } else { 16000 } as u64;
                let frame = (1152 * s.channels * s.dst_bits / 8) as u64;
                if dest {
                    (cb as u64 * src_rate / s.dst_avg_bytes.max(1) as u64) as u32
                } else {
                    (cb as u64 * s.dst_avg_bytes as u64 / src_rate + 2 * frame) as u32
                }
            }
            _ => {
                if dest {
                    cb / s.block_out().max(1) * s.block_align
                } else {
                    cb.div_ceil(s.block_align) * s.block_out()
                }
            }
        };
        e.g.w32(out, n);
        Ret::V(0)
    });
    // ACMSTREAMHEADER: cbStruct, fdwStatus, dwUser, pbSrc, cbSrcLength, cbSrcLengthUsed, dwSrcUser, pbDst, cbDstLength, cbDstLengthUsed
    r.sync(A, "acmStreamPrepareHeader", 3, |e, a| {
        let h = a.get(1);
        let st = e.g.u32(h + 4);
        e.g.w32(h + 4, st | 0x2_0000);
        Ret::V(0)
    });
    r.sync(A, "acmStreamUnprepareHeader", 3, |e, a| {
        let h = a.get(1);
        let st = e.g.u32(h + 4);
        e.g.w32(h + 4, st & !0x2_0000);
        Ret::V(0)
    });
    r.sync(A, "acmStreamConvert", 3, |e, a| {
        let (hdr, flags) = (a.get(1), a.get(2));
        let (src, src_len, dst, dst_len) = (e.g.u32(hdr + 12), e.g.u32(hdr + 16), e.g.u32(hdr + 28), e.g.u32(hdr + 32));
        let input = e.g.slice(src, src_len as usize).to_vec();
        let end = flags & 0x20 != 0;
        let Some(s) = stream(e, a.get(0)) else { return Ret::V(MMSYSERR_INVALHANDLE) };
        let (ch, spb, align, bits, per_block) = (s.channels as usize, s.samples_per_block as usize, s.block_align as usize, s.dst_bits, s.block_out() as usize);
        let (used, out): (usize, Vec<u8>) = match &mut s.codec {
            Codec::Mp3 { dec, input: buf, output } => {
                buf.extend_from_slice(&input);
                mp3_pump(dec, buf, output, bits, end);
                let n = output.len().min(dst_len as usize);
                (input.len(), output.drain(..n).collect())
            }
            codec => {
                // whole blocks that fit in the destination (a partial last block only at the end)
                let mut blocks = input.len() / align;
                if end && input.len() % align != 0 {
                    blocks += 1;
                }
                let blocks = blocks.min(dst_len as usize / per_block.max(1));
                let mut samples = Vec::with_capacity(blocks * spb * ch);
                for k in 0..blocks {
                    let b = &input[k * align..((k + 1) * align).min(input.len())];
                    match codec {
                        Codec::MsAdpcm { coefs } => ms_adpcm_block(b, ch, spb, coefs, &mut samples),
                        _ => ima_adpcm_block(b, ch, spb, &mut samples),
                    }
                }
                ((blocks * align).min(input.len()), to_bytes(&samples, bits))
            }
        };
        let n = out.len().min(dst_len as usize);
        e.g.write(dst, &out[..n]);
        e.g.w32(hdr + 20, used as u32);
        e.g.w32(hdr + 36, n as u32);
        let st = e.g.u32(hdr + 4);
        e.g.w32(hdr + 4, st | 0x1_0000); // ACMSTREAMHEADER_STATUSF_DONE
        Ret::V(0)
    });
    r.sync(A, "acmMetrics", 3, |e, a| {
        // ACM_METRIC_MAX_SIZE_FORMAT (50): the largest WAVEFORMATEX
        if a.get(1) == 50 {
            e.g.w32(a.get(2), 50);
            return Ret::V(0);
        }
        Ret::V(ACMERR_NOTPOSSIBLE)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode Feeding Frenzy's compressed WAVs (if extracted) to raw PCM for
    /// comparison with ffmpeg: ACM_DUMP=dir cargo test -p emu acm_dump -- --nocapture
    #[test]
    fn acm_dump() {
        let Ok(dir) = std::env::var("ACM_DUMP") else { return };
        let src = "/tmp/compat/FeedingFrenzy/resources";
        let mut files = Vec::new();
        for sub in ["sounds", "music"] {
            for f in std::fs::read_dir(format!("{src}/{sub}")).unwrap() {
                files.push(f.unwrap().path());
            }
        }
        for path in files {
            let d = std::fs::read(&path).unwrap();
            // RIFF chunks: fmt and data
            let (mut fmt, mut data) = (None, None);
            let mut p = 12;
            while p + 8 <= d.len() {
                let id = &d[p..p + 4];
                let n = u32::from_le_bytes(d[p + 4..p + 8].try_into().unwrap()) as usize;
                let body = &d[p + 8..(p + 8 + n).min(d.len())];
                if id == b"fmt " {
                    fmt = Some(body.to_vec());
                } else if id == b"data" {
                    data = Some(body.to_vec());
                }
                p += 8 + n + (n & 1);
            }
            let (Some(f), Some(data)) = (fmt, data) else { continue };
            let tag = u16::from_le_bytes([f[0], f[1]]);
            let ch = u16::from_le_bytes([f[2], f[3]]) as usize;
            let align = u16::from_le_bytes([f[12], f[13]]) as usize;
            let mut out: Vec<i16> = Vec::new();
            match tag {
                WAVE_FORMAT_ADPCM => {
                    let spb = u16::from_le_bytes([f[18], f[19]]) as usize;
                    let nc = u16::from_le_bytes([f[20], f[21]]) as usize;
                    let coefs: Vec<(i32, i32)> = (0..nc).map(|i| (i16::from_le_bytes([f[22 + 4 * i], f[23 + 4 * i]]) as i32, i16::from_le_bytes([f[24 + 4 * i], f[25 + 4 * i]]) as i32)).collect();
                    for b in data.chunks(align) {
                        // a short last block holds fewer samples
                        let n = if b.len() < align { (b.len() - 7 * ch) * 2 / ch + 2 } else { spb };
                        ms_adpcm_block(b, ch, n, &coefs, &mut out);
                    }
                }
                WAVE_FORMAT_IMA_ADPCM => {
                    let spb = u16::from_le_bytes([f[18], f[19]]) as usize;
                    for b in data.chunks(align) {
                        let n = if b.len() < align { (b.len() - 4 * ch) * 2 / ch + 1 } else { spb };
                        ima_adpcm_block(b, ch, n, &mut out);
                    }
                }
                WAVE_FORMAT_MPEGLAYER3 => {
                    let mut dec = nanomp3::Decoder::new();
                    let (mut input, mut output) = (Vec::new(), VecDeque::new());
                    // fed in ACM-sized chunks
                    for c in data.chunks(4096) {
                        input.extend_from_slice(c);
                        mp3_pump(&mut dec, &mut input, &mut output, 16, false);
                    }
                    mp3_pump(&mut dec, &mut input, &mut output, 16, true);
                    let bytes: Vec<u8> = output.into_iter().collect();
                    out = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
                }
                _ => continue,
            }
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let bytes: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
            std::fs::write(format!("{dir}/{name}.{tag}.raw"), bytes).unwrap();
        }
    }
}
