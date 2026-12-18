//! Decoder for the PopCap DRM second-stage container ("<Game>.dat").
//!
//! Outer header (plaintext, 0x44 bytes): u32 version (0), u8[32] SHA-256 of the
//! final executable, u8[32] AES-256 key.  Then a 16-byte IV and AES-256-CBC
//! ciphertext whose last two blocks use ciphertext stealing (CS3).
//!
//! Plaintext: "PCWE", u32 size, u8[32] sha256, u32 count, then count records of
//! u8 type (0), u16 record header size (11), u32 offset, u32 length, data.
//! Records are shuffled; they must tile the executable exactly.

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit};
use aes::Aes256;
use sha2::{Digest, Sha256};

use crate::pe::u32_at;
use crate::{Error, Result};

pub const OUTER_HEADER_SIZE: usize = 0x44;
const INNER_HEADER_SIZE: usize = 0x2C;
const RECORD_HEADER_SIZE: usize = 11;
const BLOCK: usize = 16;

#[derive(Clone, Debug)]
pub struct Chunk {
    pub offset: u32,
    pub length: u32,
}

#[derive(Clone, Debug)]
pub struct Payload {
    pub sha256: [u8; 32],
    pub chunks: Vec<Chunk>,
    pub executable: Vec<u8>,
}

fn decrypt_block(cipher: &Aes256, block: &[u8]) -> [u8; 16] {
    let mut b = GenericArray::clone_from_slice(block);
    cipher.decrypt_block(&mut b);
    b.into()
}

fn xor_into(dst: &mut [u8], a: &[u8], b: &[u8]) {
    for ((d, x), y) in dst.iter_mut().zip(a).zip(b) {
        *d = x ^ y;
    }
}

/// AES-256-CBC with the launcher's swapped-last-blocks ciphertext stealing.
/// "body" starts with the IV; the plaintext is len(body) - 16 bytes.
pub fn decrypt_body(key: &[u8], body: &[u8]) -> Result<Vec<u8>> {
    if body.len() < 2 * BLOCK {
        return Err(Error::Stage2("encrypted body is shorter than two AES blocks".into()));
    }
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let (iv, ct) = body.split_at(BLOCK);
    let tail = ct.len() % BLOCK;
    let full = if tail == 0 { ct.len() } else { ct.len() - tail - BLOCK };
    let mut out = vec![0u8; ct.len()];

    let mut prev: &[u8] = iv;
    for i in (0..full).step_by(BLOCK) {
        let d = decrypt_block(&cipher, &ct[i..i + BLOCK]);
        xor_into(&mut out[i..i + BLOCK], &d, prev);
        prev = &ct[i..i + BLOCK];
    }
    if tail != 0 {
        let swapped = &ct[full..full + BLOCK];
        let partial = &ct[full + BLOCK..];
        let d_swapped = decrypt_block(&cipher, swapped);
        xor_into(&mut out[full + BLOCK..], &d_swapped[..tail], partial);
        let mut rebuilt = [0u8; BLOCK];
        rebuilt[..tail].copy_from_slice(partial);
        rebuilt[tail..].copy_from_slice(&d_swapped[tail..]);
        let d = decrypt_block(&cipher, &rebuilt);
        xor_into(&mut out[full..full + BLOCK], &d, prev);
    }
    Ok(out)
}

/// Cheap check that tells DRM .dat files from other data (e.g. Inno uninstall logs).
pub fn looks_like_stage2(data: &[u8]) -> bool {
    if data.len() < OUTER_HEADER_SIZE + 2 * BLOCK || u32_at(data, 0) != Some(0) {
        return false;
    }
    let cipher = Aes256::new(GenericArray::from_slice(&data[0x24..0x44]));
    let d = decrypt_block(&cipher, &data[0x54..0x64]);
    d.iter().zip(&data[0x44..0x54]).take(4).map(|(a, b)| a ^ b).eq(*b"PCWE")
}

pub fn decode(data: &[u8]) -> Result<Payload> {
    let err = |m: &str| Error::Stage2(m.to_string());
    if data.len() < OUTER_HEADER_SIZE {
        return Err(err("file is shorter than the 0x44-byte header"));
    }
    let version = u32_at(data, 0).unwrap();
    if version != 0 {
        return Err(Error::Stage2(format!("unsupported container version {version}")));
    }
    let outer_hash = &data[0x04..0x24];
    let plain = decrypt_body(&data[0x24..0x44], &data[OUTER_HEADER_SIZE..])?;
    if plain.len() < INNER_HEADER_SIZE || &plain[0..4] != b"PCWE" {
        return Err(err("bad container magic; wrong key or not a PopCap .dat"));
    }
    let size = u32_at(&plain, 4).unwrap() as usize;
    let digest: [u8; 32] = plain[8..0x28].try_into().unwrap();
    if digest != outer_hash {
        return Err(err("inner and outer SHA-256 fields disagree"));
    }
    let count = u32_at(&plain, 0x28).unwrap() as usize;

    let mut records: Vec<(usize, usize, usize)> = Vec::with_capacity(count); // offset, len, data pos
    let mut pos = INNER_HEADER_SIZE;
    for index in 0..count {
        if pos + RECORD_HEADER_SIZE > plain.len() {
            return Err(Error::Stage2(format!("chunk record {index} runs past the end")));
        }
        if plain[pos] != 0 {
            return Err(Error::Stage2(format!("chunk {index} has unsupported type {}", plain[pos])));
        }
        let offset = u32_at(&plain, pos + 3).unwrap() as usize;
        let length = u32_at(&plain, pos + 7).unwrap() as usize;
        let start = pos + RECORD_HEADER_SIZE;
        if start + length > plain.len() {
            return Err(Error::Stage2(format!("chunk {index} data runs past the end")));
        }
        if offset + length > size {
            return Err(Error::Stage2(format!("chunk {index} lies outside the executable")));
        }
        records.push((offset, length, start));
        pos = start + length;
    }

    let chunks = records.iter().map(|&(o, l, _)| Chunk { offset: o as u32, length: l as u32 }).collect();
    records.sort_by_key(|r| r.0);
    let mut exe = Vec::with_capacity(size);
    for (offset, length, start) in records {
        if offset != exe.len() {
            return Err(Error::Stage2(format!("chunks do not tile the executable at 0x{:x}", exe.len())));
        }
        exe.extend_from_slice(&plain[start..start + length]);
    }
    if exe.len() != size {
        return Err(Error::Stage2(format!("chunks cover {} bytes, header says {size}", exe.len())));
    }
    if Sha256::digest(&exe).as_slice() != digest {
        return Err(err("SHA-256 of the rebuilt executable does not match"));
    }
    Ok(Payload { sha256: digest, chunks, executable: exe })
}
