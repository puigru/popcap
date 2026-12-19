//! jitscan: which instruction forms in a set of PE files can the lifter not translate?
//!
//!   jitscan FILE.exe|FILE.dll ...
//!
//! Linear sweep over every executable section; for each distinct iced "Code"
//! (mnemonic + operand form) the first occurrence is lifted on its own.  Forms
//! the lifter rejects are listed with how often they occur (rare forms are
//! usually data decoded as code).
use std::collections::BTreeMap;

use iced_x86::{Code, Decoder, DecoderOptions, Formatter, Instruction, NasmFormatter};
use x86jit::FunctionCfg;

fn u16le(d: &[u8], o: usize) -> usize {
    u16::from_le_bytes([d[o], d[o + 1]]) as usize
}
fn u32le(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

/// (virtual address, bytes) of each executable section
fn code_sections(d: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let pe = u32le(d, 0x3c) as usize;
    let nsect = u16le(d, pe + 6);
    let opt = pe + 24;
    let image_base = u32le(d, opt + 28);
    let sect = opt + u16le(d, pe + 20);
    let mut out = Vec::new();
    for i in 0..nsect {
        let s = sect + i * 40;
        let (vaddr, rawsize, rawptr, ch) = (u32le(d, s + 12), u32le(d, s + 16) as usize, u32le(d, s + 20) as usize, u32le(d, s + 36));
        if ch & 0x2000_0020 != 0 && rawptr < d.len() {
            out.push((image_base + vaddr, d[rawptr..(rawptr + rawsize).min(d.len())].to_vec()));
        }
    }
    out
}

fn main() {
    let mut forms: BTreeMap<Code, (u64, Instruction, String)> = BTreeMap::new();
    for path in std::env::args().skip(1) {
        let Ok(d) = std::fs::read(&path) else { continue };
        if d.len() < 0x40 || &d[..2] != b"MZ" {
            continue;
        }
        for (va, bytes) in code_sections(&d) {
            let mut dec = Decoder::with_ip(32, &bytes, va as u64, DecoderOptions::NONE);
            let mut ins = Instruction::default();
            while dec.can_decode() {
                dec.decode_out(&mut ins);
                if ins.is_invalid() {
                    continue;
                }
                let e = forms.entry(ins.code()).or_insert((0, ins, path.clone()));
                e.0 += 1;
            }
        }
    }
    let mut bad = Vec::new();
    for (code, (count, ins, path)) in &forms {
        let mut cfg = FunctionCfg { entry: ins.ip32(), insns: Default::default(), leaders: Default::default(), switches: Default::default(), intrinsics: Default::default(), outside: Default::default() };
        cfg.insns.insert(ins.ip32(), *ins);
        cfg.leaders.insert(ins.ip32());
        let r = std::panic::catch_unwind(|| x86jit::lift::lift_function(&cfg, false));
        let unsupported = match r {
            Ok(Ok(f)) => !f.unimplemented.is_empty(),
            _ => true,
        };
        if unsupported {
            let mut text = String::new();
            NasmFormatter::new().format(ins, &mut text);
            bad.push((*count, format!("{code:?}"), text, path.rsplit('/').next().unwrap_or("").to_string()));
        }
    }
    bad.sort_by(|a, b| b.0.cmp(&a.0));
    println!("{} instruction forms seen, {} unsupported", forms.len(), bad.len());
    for (count, code, text, file) in bad {
        println!("{count:>8}  {code:<36} {text:<40} {file}");
    }
}
