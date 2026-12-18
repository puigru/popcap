//! Just enough PE parsing to find the end of the image (start of the overlay).

use crate::{Error, Result};

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

pub(crate) fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// File offset where the PE image ends, i.e. the maximum end of any section's raw data.
pub fn overlay_offset(data: &[u8]) -> Result<usize> {
    let bad = || Error::Format("not a Windows executable".into());
    if data.get(0..2) != Some(b"MZ") {
        return Err(bad());
    }
    let nt = u32_at(data, 0x3C).ok_or_else(bad)? as usize;
    if data.get(nt..nt + 4) != Some(b"PE\0\0") {
        return Err(bad());
    }
    let sections = u16_at(data, nt + 6).ok_or_else(bad)? as usize;
    let opt_size = u16_at(data, nt + 20).ok_or_else(bad)? as usize;
    let table = nt + 24 + opt_size;
    let mut end = u32_at(data, nt + 24 + 60).ok_or_else(bad)? as usize; // SizeOfHeaders
    for i in 0..sections {
        let s = table + i * 40;
        let raw_size = u32_at(data, s + 16).ok_or_else(bad)? as usize;
        let raw_ptr = u32_at(data, s + 20).ok_or_else(bad)? as usize;
        if raw_size > 0 {
            end = end.max(raw_ptr + raw_size);
        }
    }
    Ok(end)
}
