//! PE image loader (EXE and DLL).

use std::collections::HashMap;

use crate::process::Emu;

#[derive(Clone, Debug)]
pub struct Section {
    pub va: u32,
    pub size: u32,
    pub flags: u32,
}

#[derive(Clone, Debug)]
pub struct Module {
    pub name: String,
    pub path: String,
    pub base: u32,
    pub size: u32,
    pub entry: u32,
    pub is_dll: bool,
    pub sections: Vec<Section>,
    pub exports: HashMap<String, u32>,
    pub ordinals: HashMap<u32, u32>,
    pub resource_rva: u32,
    pub stack_reserve: u32,
    /// pseudo module for an emulated DLL (no image)
    pub emulated: bool,
}

impl Module {
    pub fn is_code(&self, addr: u32) -> bool {
        if self.emulated {
            return false;
        }
        let rva = addr - self.base;
        // packed images run code from writable sections, so accept any section
        self.sections.iter().any(|s| rva >= s.va && rva < s.va + s.size.max(1) && s.flags & (0x2000_0000 | 0x20 | 0x8000_0000) != 0)
    }
}

fn u16_at(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as u32).unwrap_or(0)
}
fn u32_at(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}

pub struct Loaded {
    pub base: u32,
    /// DLLs loaded as dependencies, which still need DllMain(PROCESS_ATTACH)
    pub new_dlls: Vec<u32>,
}

/// Map an image into the guest, relocate it if needed and bind its imports.
pub fn load(e: &mut Emu, data: &[u8], name: &str, path: &str) -> Result<Loaded, String> {
    if u16_at(data, 0) != 0x5A4D {
        return Err(format!("{name}: not a PE file"));
    }
    let nt = u32_at(data, 0x3C) as usize;
    if u32_at(data, nt) != 0x4550 {
        return Err(format!("{name}: bad NT header"));
    }
    let nsec = u16_at(data, nt + 6) as usize;
    let opt_size = u16_at(data, nt + 20) as usize;
    let characteristics = u16_at(data, nt + 22);
    let opt = nt + 24;
    let entry_rva = u32_at(data, opt + 16);
    let pref_base = u32_at(data, opt + 28);
    let image_size = u32_at(data, opt + 56);
    let header_size = u32_at(data, opt + 60);
    let stack_reserve = u32_at(data, opt + 72);
    let dir = |i: usize| (u32_at(data, opt + 96 + 8 * i), u32_at(data, opt + 96 + 8 * i + 4));
    let base = match e.vm.reserve(pref_base, image_size, 0x40) {
        Some(b) => b,
        None => {
            let blocking: Vec<String> = e
                .vm
                .regions
                .range(..pref_base.saturating_add(image_size))
                .filter(|(&b, &(s, _))| b + s > pref_base)
                .map(|(b, (s, _))| format!("{b:#x}+{s:#x}"))
                .collect();
            e.log(&format!("{name}: preferred base {pref_base:#x}+{image_size:#x} is taken by {}", blocking.join(", ")));
            e.vm.reserve(0, image_size, 0x40).ok_or("no address space for image")?
        }
    };
    e.g.fill(base, image_size, 0);
    e.g.write(base, &data[..header_size.min(data.len() as u32) as usize]);
    let mut sections = Vec::new();
    for i in 0..nsec {
        let s = opt + opt_size + 40 * i;
        let vsize = u32_at(data, s + 8);
        let va = u32_at(data, s + 12);
        let raw_size = u32_at(data, s + 16);
        let raw_ptr = u32_at(data, s + 20) as usize;
        let flags = u32_at(data, s + 36);
        let n = raw_size.min(if vsize == 0 { raw_size } else { vsize }) as usize;
        if raw_ptr < data.len() {
            let end = (raw_ptr + n).min(data.len());
            e.g.write(base + va, &data[raw_ptr..end]);
        }
        sections.push(Section { va, size: vsize.max(raw_size), flags });
    }
    // relocations
    let delta = base.wrapping_sub(pref_base);
    if delta != 0 {
        let (rva, size) = dir(5);
        // Like Windows, refuse only images marked IMAGE_FILE_RELOCS_STRIPPED;
        // others without a .reloc (resource-only DLLs) load unfixed.
        if rva == 0 && characteristics & 1 != 0 {
            return Err(format!("{name}: cannot load at {pref_base:#x} and has no relocations"));
        }
        let mut p = 0;
        while p + 8 <= size {
            let page = e.g.u32(base + rva + p);
            let block = e.g.u32(base + rva + p + 4);
            if block < 8 {
                break;
            }
            for k in 0..(block - 8) / 2 {
                let ent = e.g.u16(base + rva + p + 8 + 2 * k) as u32;
                let (ty, off) = (ent >> 12, ent & 0xFFF);
                if ty == 3 {
                    let a = base + page + off;
                    let v = e.g.u32(a);
                    e.g.w32(a, v.wrapping_add(delta));
                }
            }
            p += block;
        }
        // the loader records the actual base in the mapped header; packers
        // that relocate their unpacked image read it from there
        let nt_mem = base + nt as u32;
        e.g.w32(nt_mem + 24 + 28, base);
    }
    let mut m = Module {
        name: name.to_string(),
        path: path.to_string(),
        base,
        size: image_size,
        entry: if entry_rva != 0 { base + entry_rva } else { 0 },
        is_dll: characteristics & 0x2000 != 0,
        sections,
        exports: HashMap::new(),
        ordinals: HashMap::new(),
        resource_rva: dir(2).0,
        stack_reserve,
        emulated: false,
    };
    // exports
    let (erva, esize) = dir(0);
    if erva != 0 {
        let ed = base + erva;
        let ord_base = e.g.u32(ed + 16);
        let nfuncs = e.g.u32(ed + 20);
        let nnames = e.g.u32(ed + 24);
        let funcs = base + e.g.u32(ed + 28);
        let names = base + e.g.u32(ed + 32);
        let ords = base + e.g.u32(ed + 36);
        for i in 0..nfuncs {
            let f = e.g.u32(funcs + 4 * i);
            if f != 0 && !(f >= erva && f < erva + esize) {
                m.ordinals.insert(ord_base + i, base + f);
            }
        }
        for i in 0..nnames {
            let n = e.g.cstr(base + e.g.u32(names + 4 * i));
            let o = e.g.u16(ords + 2 * i) as u32;
            if let Some(&a) = m.ordinals.get(&(ord_base + o)) {
                m.exports.insert(n, a);
            }
        }
    }
    e.modules.push(m);
    // imports
    let mut new_dlls = Vec::new();
    let (irva, _) = dir(1);
    if irva != 0 {
        let mut d = base + irva;
        loop {
            let oft = e.g.u32(d);
            let name_rva = e.g.u32(d + 12);
            let ft = e.g.u32(d + 16);
            if name_rva == 0 && ft == 0 {
                break;
            }
            let dll = e.g.cstr(base + name_rva);
            let lookup = if oft != 0 { oft } else { ft };
            let mut k = 0;
            loop {
                let ent = e.g.u32(base + lookup + 4 * k);
                if ent == 0 {
                    break;
                }
                let addr = if ent & 0x8000_0000 != 0 {
                    resolve(e, &dll, None, ent & 0xFFFF, &mut new_dlls)?
                } else {
                    let n = e.g.cstr(base + ent + 2);
                    resolve(e, &dll, Some(&n), 0, &mut new_dlls)?
                };
                e.g.w32(base + ft + 4 * k, addr);
                k += 1;
            }
            d += 20;
        }
    }
    Ok(Loaded { base, new_dlls })
}

/// Find a module by (case-insensitive) file name.
pub fn find_module(e: &Emu, name: &str) -> Option<usize> {
    let want = crate::api::normalise_dll(name);
    e.modules.iter().position(|m| crate::api::normalise_dll(&m.name) == want)
}

/// Pseudo module handle for an emulated DLL.
pub fn emulated_module(e: &mut Emu, dll: &str) -> u32 {
    if let Some(i) = find_module(e, dll) {
        return e.modules[i].base;
    }
    let n = e.modules.iter().filter(|m| m.emulated).count() as u32;
    let base = 0x3F80_0000 + n * 0x1_0000;
    // A minimal PE image whose export directory points at the API thunks, for
    // code that walks export tables itself (packers, protection code).
    let names = crate::api::exports_of(dll);
    let mut exports = HashMap::new();
    for name in &names {
        let t = e.thunk_for(dll, name);
        exports.insert(name.clone(), t);
    }
    let img = 0x1_0000u32;
    e.g.fill(base, img, 0);
    e.g.w16(base, 0x5A4D);
    e.g.w32(base + 0x3C, 0x80);
    let nt = base + 0x80;
    e.g.w32(nt, 0x4550);
    e.g.w16(nt + 4, 0x14C);
    e.g.w16(nt + 20, 0xE0);
    e.g.w16(nt + 22, 0x2102);
    let opt = nt + 24;
    e.g.w16(opt, 0x10B);
    e.g.w32(opt + 28, base);
    e.g.w32(opt + 56, img);
    e.g.w32(opt + 60, 0x400);
    e.g.w32(opt + 92, 16);
    let n_exp = names.len() as u32;
    let ed = 0x400u32;
    let funcs = ed + 40;
    let name_ptrs = funcs + 4 * n_exp;
    let ords = name_ptrs + 4 * n_exp;
    let mut strings = ords + 2 * n_exp;
    let dll_name = strings;
    let upper = crate::api::normalise_dll(dll);
    e.g.put_cstr(base + strings, &upper, upper.len() as u32 + 1);
    strings += upper.len() as u32 + 1;
    for (i, name) in names.iter().enumerate() {
        let i = i as u32;
        e.g.w32(base + funcs + 4 * i, exports[name].wrapping_sub(base));
        e.g.w32(base + name_ptrs + 4 * i, strings);
        e.g.w16(base + ords + 2 * i, i as u16);
        if strings + name.len() as u32 + 1 >= img {
            break;
        }
        e.g.put_cstr(base + strings, name, name.len() as u32 + 1);
        strings += name.len() as u32 + 1;
    }
    for (k, v) in [(12, dll_name), (16, 1), (20, n_exp), (24, n_exp), (28, funcs), (32, name_ptrs), (36, ords)] {
        e.g.w32(base + ed + k, v);
    }
    e.g.w32(opt + 96, ed);
    e.g.w32(opt + 100, strings - ed);
    e.modules.push(Module {
        name: crate::api::normalise_dll(dll),
        path: format!("C:\\WINDOWS\\system32\\{}", dll.to_ascii_lowercase()),
        base,
        size: img,
        entry: 0,
        is_dll: true,
        sections: vec![],
        exports,
        ordinals: HashMap::new(),
        resource_rva: 0,
        stack_reserve: 0,
        emulated: true,
    });
    base
}

fn resolve(e: &mut Emu, dll: &str, name: Option<&str>, ordinal: u32, new_dlls: &mut Vec<u32>) -> Result<u32, String> {
    let idx = match find_module(e, dll) {
        Some(i) => Some(i),
        None if crate::api::is_emulated_dll(dll) => None,
        None => {
            // a real DLL shipped with the game?
            match e.vfs.read_module_file(dll) {
                Some((path, bytes)) => {
                    let l = load(e, &bytes, &crate::api::normalise_dll(dll), &path)?;
                    new_dlls.extend(l.new_dlls);
                    new_dlls.push(l.base);
                    find_module(e, dll)
                }
                None => None,
            }
        }
    };
    if let Some(i) = idx {
        let m = &e.modules[i];
        if !m.emulated {
            let a = match name {
                Some(n) => m.exports.get(n).copied(),
                None => m.ordinals.get(&ordinal).copied(),
            };
            return a.ok_or_else(|| format!("{dll}!{} not exported", name.map(String::from).unwrap_or(format!("#{ordinal}"))));
        }
    }
    let n = name.map(String::from).unwrap_or_else(|| format!("#{ordinal}"));
    Ok(e.thunk_for(dll, &n))
}

/// Resource lookup: type and name are either integer ids or strings.
pub fn find_resource(e: &Emu, module_base: u32, ty: u32, name: u32) -> Option<(u32, u32)> {
    let m = e.modules.iter().find(|m| m.base == module_base)?;
    if m.resource_rva == 0 {
        return None;
    }
    let root = m.base + m.resource_rva;
    let find = |dir: u32, key: u32| -> Option<u32> {
        let named = e.g.u16(dir + 12) as u32;
        let ids = e.g.u16(dir + 14) as u32;
        for i in 0..named + ids {
            let ent = dir + 16 + 8 * i;
            let n = e.g.u32(ent);
            let off = e.g.u32(ent + 4);
            let hit = if key < 0x10000 {
                n & 0x8000_0000 == 0 && n == key
            } else {
                if n & 0x8000_0000 == 0 {
                    continue;
                }
                let s = root + (n & 0x7FFF_FFFF);
                let len = e.g.u16(s) as u32;
                let rname: String = (0..len).map(|k| char::from_u32(e.g.u16(s + 2 + 2 * k) as u32).unwrap_or('?')).collect();
                rname.eq_ignore_ascii_case(&e.g.cstr(key).trim_start_matches('#').to_string())
                    || rname.eq_ignore_ascii_case(&e.g.cstr(key))
            };
            if hit {
                return Some(off);
            }
        }
        None
    };
    let first = |dir: u32| -> Option<u32> {
        let n = e.g.u16(dir + 12) as u32 + e.g.u16(dir + 14) as u32;
        (n > 0).then(|| e.g.u32(dir + 16 + 4))
    };
    let t = find(root, ty)?;
    let n = find(root + (t & 0x7FFF_FFFF), name)?;
    let lang = first(root + (n & 0x7FFF_FFFF))?;
    let data = root + (lang & 0x7FFF_FFFF);
    Some((m.base + e.g.u32(data), e.g.u32(data + 4)))
}
