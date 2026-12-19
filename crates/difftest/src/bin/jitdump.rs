//! jitdump: what does the recompiler make of one guest function?
//!
//!   jitdump FILE.exe|FILE.dll ADDR [--wat] [--ir[=BLOCK]] [--noinline]
//!
//! Maps the image at its preferred base, compiles the function at ADDR with
//! tier 1 and prints guest instructions, blocks, wasm size and (with --wat)
//! the wasm text, (with --ir) the optimized IR of every block or of one.
use x86jit::{CodeSource, Options};

fn u16le(d: &[u8], o: usize) -> usize {
    u16::from_le_bytes([d[o], d[o + 1]]) as usize
}
fn u32le(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

struct Image {
    base: u32,
    mem: Vec<u8>,
    exec: Vec<(u32, u32)>,
}

impl CodeSource for Image {
    fn read(&self, addr: u32, buf: &mut [u8]) -> usize {
        let off = addr.wrapping_sub(self.base) as usize;
        if off >= self.mem.len() {
            return 0;
        }
        let n = buf.len().min(self.mem.len() - off);
        buf[..n].copy_from_slice(&self.mem[off..off + n]);
        n
    }
    fn is_code(&self, addr: u32) -> bool {
        self.exec.iter().any(|&(a, b)| addr >= a && addr < b)
    }
}

fn map(d: &[u8]) -> Image {
    let pe = u32le(d, 0x3c) as usize;
    let nsect = u16le(d, pe + 6);
    let opt = pe + 24;
    let base = u32le(d, opt + 28);
    let size = u32le(d, opt + 56) as usize;
    let mut mem = vec![0u8; size];
    let hdr = (u32le(d, opt + 60) as usize).min(d.len()).min(size);
    mem[..hdr].copy_from_slice(&d[..hdr]);
    let sect = opt + u16le(d, pe + 20);
    let mut exec = Vec::new();
    for i in 0..nsect {
        let s = sect + i * 40;
        let (vsize, vaddr, rawsize, rawptr, ch) = (u32le(d, s + 8), u32le(d, s + 12), u32le(d, s + 16) as usize, u32le(d, s + 20) as usize, u32le(d, s + 36));
        let n = rawsize.min(d.len().saturating_sub(rawptr)).min(size.saturating_sub(vaddr as usize));
        mem[vaddr as usize..vaddr as usize + n].copy_from_slice(&d[rawptr..rawptr + n]);
        if ch & 0x2000_0020 != 0 {
            exec.push((base + vaddr, base + vaddr + vsize.max(rawsize as u32)));
        }
    }
    Image { base, mem, exec }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let file = std::fs::read(&args[1]).expect("read PE");
    if args[2] == "--sweep" {
        return sweep(&map(&file));
    }
    let addr = u32::from_str_radix(args[2].trim_start_matches("0x"), 16).expect("hex address");
    let img = map(&file);
    let opts = Options { inline: !args.iter().any(|a| a == "--noinline"), ..Options::default() };
    match x86jit::compile_wasm(&img, addr, &opts) {
        Ok((wasm, f)) => {
            let insns: u32 = f.blocks.values().map(|b| b.guest_insns).sum();
            let ir: usize = f.blocks.values().map(|b| b.insts.len()).sum();
            println!("{addr:#x}: {} blocks, {insns} guest instructions, {ir} IR instructions, {} wasm bytes ({:.1} per guest instruction)", f.blocks.len(), wasm.len(), wasm.len() as f64 / insns.max(1) as f64);
            if args.iter().any(|a| a == "--wat") {
                println!("{}", wasmprinter::print_bytes(&wasm).expect("print wasm"));
            }
            // --ll=FILE: the tier-2 LLVM module (clang-18 $(x86jit::llvm::CLANG_ARGS) FILE)
            if let Some(path) = args.iter().find_map(|a| a.strip_prefix("--ll=")) {
                let name = format!("x86_{addr:08x}");
                std::fs::write(path, x86jit::llvm::emit_module(&[(&name, &f)], &opts)).expect("write .ll");
                println!("LLVM IR written to {path}; clang args: {}", x86jit::llvm::CLANG_ARGS.join(" "));
            }
            if let Some(sel) = args.iter().find_map(|a| a.strip_prefix("--ir")) {
                let only = sel.strip_prefix('=').map(|h| u32::from_str_radix(h.trim_start_matches("0x"), 16).expect("hex block address"));
                for (a, b) in &f.blocks {
                    if only.is_some_and(|o| o != *a) {
                        continue;
                    }
                    println!("block {a:#x} ({} guest instructions, {} IR) -> {:?}", b.guest_insns, b.insts.len(), b.term);
                    for i in &b.insts {
                        println!("    {i:?}");
                    }
                }
            }
        }
        Err(e) => println!("{addr:#x}: {e}"),
    }
}

/// Compile every direct call target (E8 rel32 into code) and validate the
/// modules: how many compile, validate, and use structured control flow.
fn sweep(img: &Image) {
    let mut targets = std::collections::BTreeSet::new();
    for &(lo, hi) in &img.exec {
        for a in lo..hi.saturating_sub(5) {
            let o = (a - img.base) as usize;
            if img.mem[o] == 0xE8 {
                let t = a.wrapping_add(5).wrapping_add(u32le(&img.mem, o + 1));
                if img.is_code(t) {
                    targets.insert(t);
                }
            }
        }
    }
    let opts = Options::default();
    let (mut ok, mut bad, mut failed, mut dispatch, mut bytes, mut panics) = (0, 0, 0, 0, 0usize, 0);
    // unsupported instruction forms: form -> (count, first address)
    let mut unimpl: std::collections::BTreeMap<String, (usize, u32)> = Default::default();
    std::panic::set_hook(Box::new(|_| {}));
    for &t in &targets {
        // call targets found by a byte scan include data: the compiler may give up loudly
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| x86jit::compile_wasm(img, t, &opts)));
        match r {
            Err(_) => panics += 1,
            Ok(Ok((wasm, f))) => {
                for &a in &f.unimplemented {
                    let o = (a - img.base) as usize;
                    let ins = iced_x86::Decoder::with_ip(32, &img.mem[o..(o + 15).min(img.mem.len())], a as u64, 0).decode();
                    let e = unimpl.entry(format!("{:?}", ins.code())).or_insert((0, a));
                    e.0 += 1;
                }
                bytes += wasm.len();
                if let Err(err) = wasmparser::validate(&wasm) {
                    bad += 1;
                    if bad <= 5 {
                        println!("invalid module for {t:#x}: {err}");
                    }
                } else {
                    ok += 1;
                }
                // the dispatch layout starts with "loop; block x n; local.get pc; br_table"
                if wasmprinter::print_bytes(&wasm).map(|s| s.contains("br_table") && s.matches("block").count() > 4).unwrap_or(false) {
                    dispatch += 1;
                }
            }
            Ok(Err(_)) => failed += 1,
        }
    }
    println!("{} call targets: {ok} valid, {bad} invalid, {failed} not compiled, {panics} panicked; ~{dispatch} with br_table dispatch; {bytes} wasm bytes", targets.len());
    for (form, (n, a)) in &unimpl {
        println!("unimplemented {form}: {n} (first at {a:#x})");
    }
}
