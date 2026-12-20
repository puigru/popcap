//! Guest memory: a contiguous region of the host linear memory.  Guest address
//! g lives at host offset base + g, which generated code folds into the
//! constant offset of every load and store.

use std::collections::BTreeMap;

/// Nearly 2 GiB, the user address space of a Windows process (hi-res modes need more
/// than 1 GiB; a wasm32 allocation must stay below 2^31 bytes).
pub const GUEST_SIZE: u32 = 0x7FFF_0000;
/// Smaller guests to fall back to when the browser refuses to grow memory by
/// 2 GiB (memory pressure, or the previous page's memory not yet freed): the
/// thunk area must fit (THUNK_END).
const FALLBACK_SIZES: [u32; 2] = [0x6000_0000, 0x4800_0000];
pub const PAGE: u32 = 0x1000;
pub const GRANULARITY: u32 = 0x1_0000;
/// VirtualAlloc / heap arena (around the thunk area, which stays where the
/// sentinel return addresses of x86jit::abi are).
pub const VM_LOW: u32 = 0x0100_0000;
pub const VM_HIGH: u32 = 0x7FF0_0000;
/// API thunks, COM vtables and sentinels.
pub const THUNK_BASE: u32 = 0x3F00_0000;
pub const THUNK_END: u32 = 0x4000_0000;

pub struct Guest {
    pub base: *mut u8,
    pub size: u32,
}

impl Guest {
    /// The largest guest the host grants: GUEST_SIZE, else a smaller one.
    pub fn allocate_largest() -> Guest {
        for size in [GUEST_SIZE, FALLBACK_SIZES[0]] {
            if let Some(g) = Guest::try_allocate(size) {
                return g;
            }
        }
        Guest::allocate(FALLBACK_SIZES[1])
    }

    /// A zeroed, 64 KiB aligned region (on wasm never freed: a page runs one process).
    pub fn allocate(size: u32) -> Guest {
        Guest::try_allocate(size).unwrap_or_else(|| panic!("cannot allocate {size:#x} bytes of guest memory"))
    }

    pub fn try_allocate(size: u32) -> Option<Guest> {
        // wasm: fresh pages straight from memory.grow are zero and untouched,
        // so only what the game uses becomes resident (the allocator would
        // zero-fill, committing all of it)
        #[cfg(target_arch = "wasm32")]
        {
            const WASM_PAGE: usize = 0x1_0000;
            let pages = (size as usize).div_ceil(WASM_PAGE);
            let old = core::arch::wasm32::memory_grow(0, pages);
            return (old != usize::MAX).then(|| Guest { base: (old * WASM_PAGE) as *mut u8, size });
        }
        #[allow(unreachable_code)]
        let layout = std::alloc::Layout::from_size_align(size as usize, 0x10000).unwrap();
        let base = unsafe { std::alloc::alloc_zeroed(layout) };
        (!base.is_null()).then_some(Guest { base, size })
    }
    pub fn host_offset(&self) -> u32 {
        self.base as usize as u32
    }
    #[inline]
    fn check(&self, addr: u32, len: usize) {
        if (addr as u64 + len as u64) > self.size as u64 {
            panic!("guest access out of range: {addr:#x}+{len}");
        }
    }
    pub fn slice(&self, addr: u32, len: usize) -> &[u8] {
        self.check(addr, len);
        unsafe { std::slice::from_raw_parts(self.base.add(addr as usize), len) }
    }
    #[allow(clippy::mut_from_ref)]
    pub fn slice_mut(&self, addr: u32, len: usize) -> &mut [u8] {
        self.check(addr, len);
        unsafe { std::slice::from_raw_parts_mut(self.base.add(addr as usize), len) }
    }
    pub fn read(&self, addr: u32, out: &mut [u8]) {
        out.copy_from_slice(self.slice(addr, out.len()));
    }
    pub fn write(&self, addr: u32, data: &[u8]) {
        self.slice_mut(addr, data.len()).copy_from_slice(data);
    }
    pub fn fill(&self, addr: u32, len: u32, v: u8) {
        self.slice_mut(addr, len as usize).fill(v);
    }
    /// Zero a range without writing pages that are zero already: memory a
    /// browser has never had written costs nothing until it is, and games
    /// reserve far more than they use (VirtualAlloc, HEAP_ZERO_MEMORY blocks).
    pub fn zero(&self, addr: u32, len: u32) {
        let s = self.slice_mut(addr, len as usize);
        let mut i = 0;
        // the unaligned head
        let head = ((addr.wrapping_neg()) & (PAGE - 1)) as usize;
        if head > 0 {
            let n = head.min(s.len());
            s[..n].fill(0);
            i = n;
        }
        while i < s.len() {
            let n = (PAGE as usize).min(s.len() - i);
            let page = &mut s[i..i + n];
            if page.iter().any(|&b| b != 0) {
                page.fill(0);
            }
            i += n;
        }
    }
    pub fn u8(&self, a: u32) -> u8 {
        self.slice(a, 1)[0]
    }
    pub fn u16(&self, a: u32) -> u16 {
        u16::from_le_bytes(self.slice(a, 2).try_into().unwrap())
    }
    pub fn u32(&self, a: u32) -> u32 {
        u32::from_le_bytes(self.slice(a, 4).try_into().unwrap())
    }
    pub fn f64(&self, a: u32) -> f64 {
        f64::from_le_bytes(self.slice(a, 8).try_into().unwrap())
    }
    pub fn w8(&self, a: u32, v: u8) {
        self.slice_mut(a, 1)[0] = v;
    }
    pub fn w16(&self, a: u32, v: u16) {
        self.write(a, &v.to_le_bytes());
    }
    pub fn w32(&self, a: u32, v: u32) {
        self.write(a, &v.to_le_bytes());
    }
    pub fn w64(&self, a: u32, v: u64) {
        self.write(a, &v.to_le_bytes());
    }
    pub fn wf64(&self, a: u32, v: f64) {
        self.write(a, &v.to_le_bytes());
    }
    /// NUL-terminated ANSI string (Windows-1252, mapped through Latin-1).
    pub fn cstr(&self, a: u32) -> String {
        if a == 0 {
            return String::new();
        }
        let mut s = String::new();
        let mut p = a;
        loop {
            let c = self.u8(p);
            if c == 0 || s.len() > 65536 {
                break;
            }
            s.push(c as char);
            p += 1;
        }
        s
    }
    pub fn cstr_n(&self, a: u32, n: u32) -> String {
        (0..n).map(|i| self.u8(a + i)).take_while(|&c| c != 0).map(|c| c as char).collect()
    }
    pub fn wstr(&self, a: u32) -> String {
        if a == 0 {
            return String::new();
        }
        let mut v = Vec::new();
        let mut p = a;
        loop {
            let c = self.u16(p);
            if c == 0 || v.len() > 65536 {
                break;
            }
            v.push(c);
            p += 2;
        }
        String::from_utf16_lossy(&v)
    }
    /// Write an ANSI string (NUL-terminated, truncated to cap bytes including the NUL).
    pub fn put_cstr(&self, a: u32, s: &str, cap: u32) -> u32 {
        let bytes: Vec<u8> = s.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'?' }).collect();
        let n = bytes.len().min(cap.saturating_sub(1) as usize);
        self.write(a, &bytes[..n]);
        if cap > 0 {
            self.w8(a + n as u32, 0);
        }
        n as u32
    }
    pub fn put_wstr(&self, a: u32, s: &str, cap_chars: u32) -> u32 {
        let units: Vec<u16> = s.encode_utf16().collect();
        let n = units.len().min(cap_chars.saturating_sub(1) as usize);
        for (i, u) in units[..n].iter().enumerate() {
            self.w16(a + 2 * i as u32, *u);
        }
        if cap_chars > 0 {
            self.w16(a + 2 * n as u32, 0);
        }
        n as u32
    }
}

/// Address space bookkeeping for VirtualAlloc/VirtualFree/VirtualQuery.
#[derive(Default)]
pub struct Vm {
    /// base -> (size, protect)
    pub regions: BTreeMap<u32, (u32, u32)>,
    /// the guest's size (0: GUEST_SIZE)
    pub limit: u32,
}

impl Vm {
    fn overlaps(&self, base: u32, size: u32) -> bool {
        let end = base as u64 + size as u64;
        if let Some((&b, &(s, _))) = self.regions.range(..end as u32).next_back() {
            if (b as u64 + s as u64) > base as u64 {
                return true;
            }
        }
        false
    }
    /// Reserve at a fixed address (fails on overlap) or anywhere (addr == 0).
    /// Bytes of address space reserved (images, heaps, VirtualAlloc).
    pub fn reserved_bytes(&self) -> u64 {
        self.regions.values().map(|&(s, _)| s as u64).sum()
    }

    pub fn reserve(&mut self, addr: u32, size: u32, protect: u32) -> Option<u32> {
        let size = size.div_ceil(PAGE) * PAGE;
        if addr != 0 {
            let base = addr & !(PAGE - 1);
            let end = if self.limit == 0 { GUEST_SIZE } else { self.limit };
            if self.overlaps(base, size) || base as u64 + size as u64 > end as u64 {
                return None;
            }
            self.regions.insert(base, (size, protect));
            return Some(base);
        }
        let mut cand = VM_LOW;
        // regions that start below VM_LOW can still reach into it (a large exe image)
        for (&b, &(s, _)) in self.regions.iter() {
            if b as u64 + s as u64 <= cand as u64 {
                continue;
            }
            if b >= cand && b - cand >= size {
                break;
            }
            cand = cand.max((b + s).div_ceil(GRANULARITY) * GRANULARITY);
        }
        let high = if self.limit == 0 { VM_HIGH } else { VM_HIGH.min(self.limit & !(GRANULARITY - 1)) };
        if cand as u64 + size as u64 > high as u64 {
            return None;
        }
        self.regions.insert(cand, (size, protect));
        Some(cand)
    }
    pub fn release(&mut self, base: u32) -> Option<u32> {
        self.regions.remove(&base).map(|(s, _)| s)
    }
    pub fn region_of(&self, addr: u32) -> Option<(u32, u32, u32)> {
        let (&b, &(s, p)) = self.regions.range(..=addr).next_back()?;
        (addr < b + s).then_some((b, s, p))
    }
}

/// Process heap (HeapAlloc/GlobalAlloc/LocalAlloc): size classes for small
/// blocks, best fit by size for large ones, all inside VM-reserved chunks.
#[derive(Default)]
pub struct Heap {
    sizes: crate::fasthash::FastMap<u32, u32>,
    small: Vec<Vec<u32>>,
    large: BTreeMap<u32, Vec<u32>>,
    bump: u32,
    bump_end: u32,
    pub bytes_in_use: u64,
}

const SMALL_MAX: u32 = 2048;
const CHUNK: u32 = 16 << 20;

impl Heap {
    fn class(size: u32) -> usize {
        (size / 16) as usize
    }
    pub fn alloc(&mut self, g: &Guest, vm: &mut Vm, size: u32, zero: bool) -> Option<u32> {
        let size = size.max(1).div_ceil(16) * 16;
        if self.small.is_empty() {
            self.small = vec![Vec::new(); (SMALL_MAX / 16 + 1) as usize];
        }
        let mut addr = None;
        if size <= SMALL_MAX {
            addr = self.small[Self::class(size)].pop();
        } else if let Some((&s, list)) = self.large.range_mut(size..).next() {
            let a = list.pop();
            if list.is_empty() {
                self.large.remove(&s);
            }
            if let Some(a) = a {
                // split off the tail when it is worth reusing
                if s - size >= 4096 {
                    self.sizes.insert(a + size, s - size);
                    self.free_block(a + size, s - size);
                }
                addr = Some(a);
            }
        }
        let addr = match addr {
            Some(a) => a,
            None => {
                if self.bump + size > self.bump_end || self.bump == 0 {
                    let want = size.max(CHUNK);
                    let base = vm.reserve(0, want, 4)?;
                    if base == self.bump_end && self.bump != 0 {
                        self.bump_end += want;
                    } else {
                        self.bump = base;
                        self.bump_end = base + want;
                    }
                }
                let a = self.bump;
                self.bump += size;
                a
            }
        };
        self.sizes.insert(addr, size);
        self.bytes_in_use += size as u64;
        if zero {
            g.zero(addr, size);
        }
        Some(addr)
    }
    fn free_block(&mut self, addr: u32, size: u32) {
        if size <= SMALL_MAX {
            self.small[Self::class(size)].push(addr);
        } else {
            self.large.entry(size).or_default().push(addr);
        }
    }
    pub fn free(&mut self, addr: u32) -> bool {
        match self.sizes.remove(&addr) {
            Some(size) => {
                self.bytes_in_use -= size as u64;
                self.free_block(addr, size);
                true
            }
            None => false,
        }
    }
    pub fn size(&self, addr: u32) -> Option<u32> {
        self.sizes.get(&addr).copied()
    }
    pub fn realloc(&mut self, g: &Guest, vm: &mut Vm, addr: u32, size: u32, zero: bool) -> Option<u32> {
        let old = self.size(addr)?;
        if size <= old {
            return Some(addr);
        }
        let new = self.alloc(g, vm, size, false)?;
        let data = g.slice(addr, old as usize).to_vec();
        g.write(new, &data);
        if zero {
            g.zero(new + old, self.size(new).unwrap() - old);
        }
        self.free(addr);
        Some(new)
    }
}
