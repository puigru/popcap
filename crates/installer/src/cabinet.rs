//! Microsoft Cabinet reader.  Each folder's LZX stream is decompressed once,
//! sequentially, and the files are sliced out of it.

use crate::pe::u32_at;
use crate::{Error, Result};

#[derive(Clone, Debug)]
pub struct CabFile {
    /// Forward-slash separated relative path.
    pub name: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    size: usize,
    offset: usize, // within the folder's uncompressed stream
    folder: usize,
}

#[derive(Clone, Debug)]
struct Folder {
    data_at: usize,
    blocks: usize,
    compression: u16,
}

pub struct Cab<'a> {
    data: &'a [u8],
    folders: Vec<Folder>,
    entries: Vec<Entry>,
    data_reserve: usize,
}

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

const CP1252_HIGH: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}', '\u{90}', '‘', '’',
    '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

/// Names without the "UTF-8" attribute use the Windows ANSI code page.
fn decode_name(raw: &[u8], utf8: bool) -> String {
    if utf8 {
        if let Ok(s) = std::str::from_utf8(raw) {
            return s.to_string();
        }
    }
    raw.iter()
        .map(|&b| if (0x80..0xA0).contains(&b) { CP1252_HIGH[(b - 0x80) as usize] } else { b as char })
        .collect()
}

fn normalise(name: &str) -> Result<String> {
    let unified = name.replace('\\', "/");
    let parts: Vec<&str> = unified.split('/').collect();
    if unified.starts_with('/') || parts.iter().any(|p| p.is_empty() || *p == "..") {
        return Err(Error::Cab(format!("unsafe path in cabinet: {name:?}")));
    }
    Ok(parts.join("/"))
}

impl<'a> Cab<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let bad = |m: &str| Error::Cab(m.to_string());
        if data.get(0..4) != Some(b"MSCF") {
            return Err(bad("missing MSCF signature"));
        }
        let files_at = u32_at(data, 16).ok_or_else(|| bad("truncated header"))? as usize;
        let n_folders = u16_at(data, 26).ok_or_else(|| bad("truncated header"))? as usize;
        let n_files = u16_at(data, 28).ok_or_else(|| bad("truncated header"))? as usize;
        let flags = u16_at(data, 30).ok_or_else(|| bad("truncated header"))?;
        if flags & 0x3 != 0 {
            return Err(bad("multi-cabinet sets are not supported"));
        }
        let mut pos = 36;
        let (mut folder_reserve, mut data_reserve) = (0, 0);
        if flags & 0x4 != 0 {
            let header_reserve = u16_at(data, 36).ok_or_else(|| bad("truncated header"))? as usize;
            folder_reserve = data[38] as usize;
            data_reserve = data[39] as usize;
            pos = 40 + header_reserve;
        }
        let mut folders = Vec::with_capacity(n_folders);
        for _ in 0..n_folders {
            let data_at = u32_at(data, pos).ok_or_else(|| bad("truncated folder table"))? as usize;
            let blocks = u16_at(data, pos + 4).ok_or_else(|| bad("truncated folder table"))? as usize;
            let compression = u16_at(data, pos + 6).ok_or_else(|| bad("truncated folder table"))?;
            folders.push(Folder { data_at, blocks, compression });
            pos += 8 + folder_reserve;
        }
        let mut entries = Vec::with_capacity(n_files);
        pos = files_at;
        for _ in 0..n_files {
            let size = u32_at(data, pos).ok_or_else(|| bad("truncated file table"))? as usize;
            let offset = u32_at(data, pos + 4).ok_or_else(|| bad("truncated file table"))? as usize;
            let folder = u16_at(data, pos + 8).ok_or_else(|| bad("truncated file table"))? as usize;
            let attribs = u16_at(data, pos + 14).ok_or_else(|| bad("truncated file table"))?;
            let name_end = data[pos + 16..].iter().position(|&b| b == 0).ok_or_else(|| bad("unterminated name"))?;
            let raw = &data[pos + 16..pos + 16 + name_end];
            if folder >= folders.len() {
                return Err(bad("file refers to a continued or missing folder"));
            }
            entries.push(Entry { name: normalise(&decode_name(raw, attribs & 0x80 != 0))?, size, offset, folder });
            pos += 16 + name_end + 1;
        }
        Ok(Cab { data, folders, entries, data_reserve })
    }

    pub fn names(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.name.clone()).collect()
    }

    /// Decompress folder "index" up to "upto" bytes of output.
    fn folder_stream(&self, index: usize, upto: usize) -> Result<Vec<u8>> {
        let f = &self.folders[index];
        let mut out = Vec::with_capacity(upto);
        let mut pos = f.data_at;
        let kind = f.compression & 0xF;
        let mut lzx = match kind {
            0 => None,
            3 => {
                let bits = (f.compression >> 8) & 0x1F;
                let window = match bits {
                    15 => lzxd::WindowSize::KB32,
                    16 => lzxd::WindowSize::KB64,
                    17 => lzxd::WindowSize::KB128,
                    18 => lzxd::WindowSize::KB256,
                    19 => lzxd::WindowSize::KB512,
                    20 => lzxd::WindowSize::MB1,
                    21 => lzxd::WindowSize::MB2,
                    _ => return Err(Error::Cab(format!("unsupported LZX window 2^{bits}"))),
                };
                Some(lzxd::Lzxd::new(window))
            }
            other => return Err(Error::Cab(format!("unsupported compression type {other}"))),
        };
        for _ in 0..f.blocks {
            if out.len() >= upto {
                break;
            }
            let packed = u16_at(self.data, pos + 4).ok_or_else(|| Error::Cab("truncated data block".into()))? as usize;
            let unpacked = u16_at(self.data, pos + 6).ok_or_else(|| Error::Cab("truncated data block".into()))? as usize;
            let start = pos + 8 + self.data_reserve;
            let block = self.data.get(start..start + packed).ok_or_else(|| Error::Cab("truncated data block".into()))?;
            match lzx.as_mut() {
                None => out.extend_from_slice(block),
                Some(d) => {
                    let chunk = d.decompress_next(block, unpacked).map_err(|e| Error::Cab(format!("LZX: {e}")))?;
                    out.extend_from_slice(chunk);
                }
            }
            pos = start + packed;
        }
        if out.len() < upto {
            return Err(Error::Cab("folder is shorter than its files".into()));
        }
        Ok(out)
    }

    /// Decompress the files selected by "want".
    pub fn read(&self, want: impl Fn(&str) -> bool) -> Result<Vec<CabFile>> {
        let mut out = Vec::new();
        for folder in 0..self.folders.len() {
            let chosen: Vec<&Entry> = self.entries.iter().filter(|e| e.folder == folder && want(&e.name)).collect();
            let Some(upto) = chosen.iter().map(|e| e.offset + e.size).max() else { continue };
            let stream = self.folder_stream(folder, upto)?;
            for e in chosen {
                out.push(CabFile { name: e.name.clone(), data: stream[e.offset..e.offset + e.size].to_vec() });
            }
        }
        Ok(out)
    }
}

pub fn list(cab: &[u8]) -> Result<Vec<String>> {
    Ok(Cab::parse(cab)?.names())
}

pub fn read(cab: &[u8], want: impl Fn(&str) -> bool) -> Result<Vec<CabFile>> {
    Cab::parse(cab)?.read(want)
}
