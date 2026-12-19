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
}

/// Which intrinsic (if any) is the code at "addr"?
fn intrinsic_at(src: &dyn CodeSource, addr: u32) -> Option<Intrinsic> {
    let mut b = [0u8; 39];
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
    (n == 39 && b == FTOL).then_some(Intrinsic::Ftol)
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
