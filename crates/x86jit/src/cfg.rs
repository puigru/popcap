//! Control-flow discovery for one guest function (recursive descent).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use iced_x86::{Code, Decoder, DecoderOptions, FlowControl, Instruction, MemorySize, Mnemonic, OpKind, Register};

/// Read access to guest code and data for the translator.
pub trait CodeSource {
    /// Copy bytes at "addr" into "buf"; return how many were available.
    fn read(&self, addr: u32, buf: &mut [u8]) -> usize;
    /// Is "addr" inside an executable mapping?
    fn is_code(&self, addr: u32) -> bool;
    fn read_u32(&self, addr: u32) -> Option<u32> {
        let mut b = [0u8; 4];
        (self.read(addr, &mut b) == 4).then(|| u32::from_le_bytes(b))
    }
    fn read_u8(&self, addr: u32) -> Option<u8> {
        let mut b = [0u8; 1];
        (self.read(addr, &mut b) == 1).then(|| b[0])
    }
    /// Code region (e.g. PE section) of an address.  A translation unit never
    /// crosses regions, so code unpacked into another section at run time is
    /// translated only when it is first executed.
    fn region(&self, _addr: u32) -> u32 {
        0
    }
}

#[derive(Clone, Debug)]
pub struct FunctionCfg {
    pub entry: u32,
    pub insns: BTreeMap<u32, Instruction>,
    pub leaders: BTreeSet<u32>,
    /// jmp instruction address -> jump table targets (by index)
    pub switches: HashMap<u32, Vec<u32>>,
    /// Addresses we could not or chose not to include; jumps there leave the unit.
    pub outside: BTreeSet<u32>,
    /// call instruction address -> runtime routine recognised at its target (lifted inline)
    pub intrinsics: HashMap<u32, Intrinsic>,
}

/// C runtime routines recognised by their code and lifted as IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intrinsic {
    /// MSVC 2005+ _ftol2_sse: ST0 -> EAX by cvttsd2si when the CRT's
    /// __sse2_available flag (at this address) is set, else _ftol2 (EDX:EAX)
    Ftol2Sse(u32),
    /// MSVC 6 _ftol: ST0 -> EDX:EAX, truncated
    Ftol,
    /// MSVC's 64-bit arithmetic helpers (_allmul, _alldiv, _allshl, ...)
    Long(LongOp),
}

/// The operation of a 64-bit CRT helper. Mul, the divisions and remainders
/// take two 64-bit stack arguments (stdcall, "ret 16"); the shifts shift
/// EDX:EAX by CL. The *Rem variants of division (_alldvrm, _aulldvrm) also
/// return the remainder in EBX:ECX.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LongOp {
    Mul,
    Div,
    UDiv,
    Rem,
    URem,
    DivRem,
    UDivRem,
    Shl,
    Shr,
    UShr,
}

/// The helpers as the CRTs of MSVC 6 to 2008 compile them (identical across
/// the PopCap games; found by running candidates against i64 arithmetic).
pub const LONG_HELPERS: [(LongOp, &str); 10] = [
    (LongOp::Mul, "8b4424088b4c24100bc88b4c240c75098b442404f7e1c2100053f7e18bd88b442408f764241403d88b442408f7e103d35bc21000"),
    (LongOp::Div, "57565333ff8b4424140bc07d14478b542410f7d8f7da83d80089442414895424108b44241c0bc07d14478b542418f7d8f7da83d8008944241c895424180bc075188b4c24188b44241433d2f7f18bd88b442410f7f18bd3eb418bd88b4c24188b5424148b442410d1ebd1d9d1ead1d80bdb75f4f7f18bf0f764241c8bc88b442418f7e603d1720e3b542414770872073b44241076014e33d28bc64f7507f7daf7d883da005b5e5fc21000"),
    (LongOp::DivRem, "57565533ff33ed8b4424140bc07d1547458b542410f7d8f7da83d80089442414895424108b44241c0bc07d14478b542418f7d8f7da83d8008944241c895424180bc075288b4c24188b44241433d2f7f18bd88b442410f7f18bf08bc3f76424188bc88bc6f764241803d1eb478bd88b4c24188b5424148b442410d1ebd1d9d1ead1d80bdb75f4f7f18bf0f764241c8bc88b442418f7e603d1720e3b5424147708720f3b44241076094e2b4424181b54241c33db2b4424101b5424144d7907f7daf7d883da008bca8bd38bd98bc88bc64f7507f7daf7d883da005d5e5fc21000"),
    (LongOp::Rem, "535733ff8b4424100bc07d14478b54240cf7d8f7da83d800894424108954240c8b4424180bc07d138b542414f7d8f7da83d80089442418895424140bc0751b8b4c24148b44241033d2f7f18b44240cf7f18bc233d24f794eeb538bd88b4c24148b5424108b44240cd1ebd1d9d1ead1d80bdb75f4f7f18bc8f764241891f764241403d1720e3b5424107708720e3b44240c76082b4424141b5424182b44240c1b5424104f7907f7daf7d883da005f5bc21000"),
    (LongOp::UDiv, "53568b4424180bc075188b4c24148b44241033d2f7f18bd88b44240cf7f18bd3eb418bc88b5c24148b5424108b44240cd1e9d1dbd1ead1d80bc975f4f7f38bf0f76424188bc88b442414f7e603d1720e3b542410770872073b44240c76014e33d28bc65e5bc21000"),
    (LongOp::UDivRem, "568b4424140bc075288b4c24108b44240c33d2f7f18bd88b442408f7f18bf08bc3f76424108bc88bc6f764241003d1eb478bc88b5c24108b54240c8b442408d1e9d1dbd1ead1d80bc975f4f7f38bf0f76424148bc88b442410f7e603d1720e3b54240c7708720f3b44240876094e2b4424101b54241433db2b4424081b54240cf7daf7d883da008bca8bd38bd98bc88bc65ec21000"),
    (LongOp::URem, "538b4424140bc075188b4c24108b44240c33d2f7f18b442408f7f18bc233d2eb508bc88b5c24108b54240c8b442408d1e9d1dbd1ead1d80bc975f4f7f38bc8f764241491f764241003d1720e3b54240c7708720e3b44240876082b4424101b5424142b4424081b54240cf7daf7d883da005bc21000"),
    (LongOp::Shl, "80f940731580f92073060fa5c2d3e0c38bd033c080e11fd3e2c333c033d2c3"),
    (LongOp::Shr, "80f940731680f92073060fadd0d3fac38bc2c1fa1f80e11fd3f8c3c1fa1f8bc2c3"),
    (LongOp::UShr, "80f940731580f92073060fadd0d3eac38bc233d280e11fd3e8c333c033d2c3"),
];

pub fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// Which intrinsic (if any) is the code at "addr"?
fn intrinsic_at(src: &dyn CodeSource, addr: u32) -> Option<Intrinsic> {
    let mut b = [0u8; 224];
    let n = src.read(addr, &mut b);
    const SSE_TAIL: [u8; 19] = [0x55, 0x8B, 0xEC, 0x83, 0xEC, 0x08, 0x83, 0xE4, 0xF8, 0xDD, 0x1C, 0x24, 0xF2, 0x0F, 0x2C, 0x04, 0x24, 0xC9, 0xC3];
    // cmp dword [flag], 0; je _ftol2; push ebp; ...; fstp qword [esp]; cvttsd2si eax, [esp]; leave; ret
    if n >= 28 && b[0] == 0x83 && b[1] == 0x3D && b[6] == 0 && b[7] == 0x74 && b[9..28] == SSE_TAIL {
        return Some(Intrinsic::Ftol2Sse(u32::from_le_bytes([b[2], b[3], b[4], b[5]])));
    }
    const FTOL: [u8; 39] = [
        0x55, 0x8B, 0xEC, 0x83, 0xC4, 0xF4, 0x9B, 0xD9, 0x7D, 0xFE, 0x9B, 0x66, 0x8B, 0x45, 0xFE, 0x80, 0xCC, 0x0C, 0x66, 0x89, 0x45, 0xFC, 0xD9, 0x6D, 0xFC,
        0xDF, 0x7D, 0xF4, 0xD9, 0x6D, 0xFE, 0x8B, 0x45, 0xF4, 0x8B, 0x55, 0xF8, 0xC9, 0xC3,
    ];
    if n >= 39 && b[..39] == FTOL {
        return Some(Intrinsic::Ftol);
    }
    thread_local! {
        static HELPERS: Vec<(LongOp, Vec<u8>)> = LONG_HELPERS.iter().map(|(op, h)| (*op, unhex(h))).collect();
    }
    HELPERS.with(|hs| hs.iter().find(|(_, sig)| n >= sig.len() && b[..sig.len()] == sig[..]).map(|(op, _)| Intrinsic::Long(*op)))
}

const MAX_INSN_LEN: usize = 15;
const MAX_TABLE: u32 = 4096;

/// Does the code at "addr" read arithmetic flags before writing them?
/// A short forward scan along the fall-through path (and direct jumps);
/// calls, returns and indirect branches end it with "no".
pub fn reads_flags_at_entry(src: &dyn CodeSource, addr: u32) -> bool {
    use iced_x86::RflagsBits as R;
    const ARITH: u32 = R::OF | R::SF | R::ZF | R::AF | R::CF | R::PF;
    let mut defined = 0u32;
    let mut pc = addr;
    for _ in 0..48 {
        let Some(ins) = decode_at(src, pc) else { return false };
        if ins.rflags_read() & ARITH & !defined != 0 {
            return true;
        }
        defined |= ins.rflags_modified() & ARITH;
        if defined == ARITH {
            return false;
        }
        match ins.flow_control() {
            FlowControl::Next | FlowControl::ConditionalBranch => pc = ins.next_ip32(),
            FlowControl::UnconditionalBranch if ins.op0_kind() == OpKind::NearBranch32 => pc = ins.near_branch32(),
            _ => return false,
        }
    }
    false
}

fn decode_at(src: &dyn CodeSource, addr: u32) -> Option<Instruction> {
    let mut buf = [0u8; MAX_INSN_LEN];
    let n = src.read(addr, &mut buf);
    if n == 0 {
        return None;
    }
    let mut d = Decoder::with_ip(32, &buf[..n], addr as u64, DecoderOptions::NONE);
    let ins = d.decode();
    (!ins.is_invalid()).then_some(ins)
}

/// Is this "jmp dword ptr [idx*4 + table]"?  Returns (index register, table address).
fn table_jump(ins: &Instruction) -> Option<(Register, u32)> {
    if ins.mnemonic() != Mnemonic::Jmp || ins.op0_kind() != OpKind::Memory {
        return None;
    }
    if ins.memory_base() != Register::None || ins.memory_index_scale() != 4 || ins.memory_size() != MemorySize::UInt32 {
        return None;
    }
    Some((ins.memory_index(), ins.memory_displacement32()))
}

/// Walk backwards over already-decoded instructions of the same straight-line run
/// to find the bound check "cmp reg, imm ; ja default" guarding a jump table.
fn find_bound(run: &[Instruction], reg: Register) -> Option<(u32, Option<u32>)> {
    // Returns (max index, optional byte table address) for the table index register.
    let mut tracked = reg;
    let mut byte_table: Option<u32> = None;
    for ins in run.iter().rev().take(12) {
        match ins.mnemonic() {
            Mnemonic::Movzx
                if ins.op0_register().full_register32() == tracked.full_register32()
                    && ins.op1_kind() == OpKind::Memory
                    && ins.memory_size() == MemorySize::UInt8
                    && ins.memory_base() != Register::None
                    && ins.memory_index() == Register::None =>
            {
                // movzx idx, byte ptr [reg + bytetable]
                byte_table = Some(ins.memory_displacement32());
                tracked = ins.memory_base();
            }
            Mnemonic::Mov if ins.op0_kind() == OpKind::Register && ins.op1_kind() == OpKind::Register
                && ins.op0_register().full_register32() == tracked.full_register32() =>
            {
                tracked = ins.op1_register();
            }
            Mnemonic::Cmp
                if ins.op0_kind() == OpKind::Register
                    && ins.op0_register().full_register32() == tracked.full_register32()
                    && matches!(ins.op1_kind(), OpKind::Immediate8to32 | OpKind::Immediate32 | OpKind::Immediate8) =>
            {
                return Some((ins.immediate32(), byte_table));
            }
            _ => {}
        }
    }
    None
}

pub fn discover(src: &dyn CodeSource, entry: u32, max_insns: usize) -> Result<FunctionCfg, String> {
    if !src.is_code(entry) {
        return Err(format!("0x{entry:08x} is not in executable memory"));
    }
    let mut cfg = FunctionCfg {
        entry,
        insns: BTreeMap::new(),
        leaders: BTreeSet::new(),
        switches: HashMap::new(),
        outside: BTreeSet::new(),
        intrinsics: HashMap::new(),
    };
    let mut work = vec![entry];
    cfg.leaders.insert(entry);
    let budget = max_insns;
    let home = src.region(entry);

    while let Some(start) = work.pop() {
        if cfg.insns.contains_key(&start) {
            continue;
        }
        let mut run: Vec<Instruction> = Vec::new();
        let mut addr = start;
        loop {
            if cfg.insns.contains_key(&addr) {
                cfg.leaders.insert(addr);
                break;
            }
            if cfg.insns.len() >= budget {
                cfg.outside.insert(addr);
                cfg.leaders.insert(addr);
                break;
            }
            let Some(ins) = decode_at(src, addr) else {
                // undecodable: leave via the dispatcher (it will fault there)
                cfg.outside.insert(addr);
                cfg.leaders.insert(addr);
                break;
            };
            let next = ins.next_ip32();
            cfg.insns.insert(addr, ins);
            run.push(ins);
            let add_target = |t: u32, cfg: &mut FunctionCfg, work: &mut Vec<u32>| {
                if src.is_code(t) && src.region(t) == home {
                    cfg.leaders.insert(t);
                    work.push(t);
                } else {
                    cfg.outside.insert(t);
                }
            };
            match ins.flow_control() {
                FlowControl::Next => {
                    addr = next;
                    continue;
                }
                FlowControl::UnconditionalBranch => {
                    add_target(ins.near_branch32(), &mut cfg, &mut work);
                    cfg.leaders.insert(next);
                    break;
                }
                FlowControl::ConditionalBranch => {
                    // jcc, loop, jecxz
                    add_target(ins.near_branch32(), &mut cfg, &mut work);
                    add_target(next, &mut cfg, &mut work);
                    break;
                }
                FlowControl::Call | FlowControl::IndirectCall => {
                    if ins.op0_kind() == iced_x86::OpKind::NearBranch32 {
                        if let Some(k) = intrinsic_at(src, ins.near_branch32()) {
                            cfg.intrinsics.insert(ins.ip32(), k);
                        }
                    }
                    add_target(next, &mut cfg, &mut work);
                    break;
                }
                FlowControl::IndirectBranch => {
                    if let Some((reg, table)) = table_jump(&ins) {
                        if let Some((max, byte_table)) = find_bound(&run[..run.len() - 1], reg) {
                            let count = match byte_table {
                                Some(bt) => {
                                    // entries are indexes into the dword table
                                    let mut hi = 0u32;
                                    for i in 0..=max.min(MAX_TABLE) {
                                        hi = hi.max(src.read_u8(bt + i).unwrap_or(0) as u32);
                                    }
                                    hi + 1
                                }
                                None => max + 1,
                            };
                            if count <= MAX_TABLE {
                                let targets: Option<Vec<u32>> =
                                    (0..count).map(|i| src.read_u32(table + 4 * i).filter(|t| src.is_code(*t))).collect();
                                if let Some(targets) = targets {
                                    for &t in &targets {
                                        add_target(t, &mut cfg, &mut work);
                                    }
                                    cfg.switches.insert(addr, targets);
                                }
                            }
                        }
                    }
                    cfg.leaders.insert(next);
                    break;
                }
                FlowControl::Return | FlowControl::Interrupt | FlowControl::Exception | FlowControl::XbeginXabortXend => {
                    cfg.leaders.insert(next);
                    break;
                }
            }
        }
    }

    // Branch targets that land inside another instruction (overlapping code) leave the unit.
    let starts: BTreeSet<u32> = cfg.insns.keys().copied().collect();
    let bad: Vec<u32> = cfg.leaders.iter().copied().filter(|l| !starts.contains(l)).collect();
    for b in bad {
        cfg.leaders.remove(&b);
        if !cfg.insns.range(..b).next_back().is_some_and(|(_, i)| i.next_ip32() == b) || b == 0 {
            cfg.outside.insert(b);
        } else {
            cfg.outside.insert(b);
        }
    }
    let _ = Code::INVALID;
    Ok(cfg)
}
