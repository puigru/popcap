//! IR optimizations: global register/flag liveness, dead store elimination and DCE.

use std::collections::BTreeMap;

use crate::abi::Flag;
use crate::ir::*;

/// Bit set over the 8 GPRs (bits 0..8) and 7 flags (bits 8..15).
pub type Live = u16;
pub const ALL_REGS: Live = 0x00FF;
pub const ALL_FLAGS_MASK: Live = 0x7F00;
pub const ALL: Live = ALL_REGS | ALL_FLAGS_MASK;

pub fn reg_bit(r: u8) -> Live {
    1 << r
}
pub fn flag_bit(f: Flag) -> Live {
    1 << (8 + f as u16)
}

const ARITH_FLAGS: Live = ALL_FLAGS_MASK & !(1 << (8 + Flag::DF as u16));
/// The C calling convention clobbers the arithmetic flags but preserves DF:
/// callers may "std; call" a string routine, callees may return with DF set.
pub const CALL_LIVE: Live = ALL_REGS | (1 << (8 + Flag::DF as u16));

/// (uses, defs) of state implicitly touched by an instruction.
pub fn implicit(inst: &Inst) -> (Live, Live) {
    match inst {
        Inst::GetReg(_, r) => (reg_bit(*r), 0),
        Inst::SetReg(r, _) => (0, reg_bit(*r)),
        Inst::GetFlag(_, f) => (flag_bit(*f), 0),
        Inst::SetFlag(f, _) => (0, flag_bit(*f)),
        // helpers and guards see the full register state (written back before the call)
        Inst::Helper(..) | Inst::Guard(..) => (ALL_REGS, 0),
        // may leave the function: everything must be up to date
        Inst::Smc { .. } => (ALL, 0),
        Inst::StrOp { kind, rep, .. } => {
            let mut uses = reg_bit(6) | reg_bit(7) | flag_bit(Flag::DF);
            let mut defs = reg_bit(6) | reg_bit(7);
            if *rep != Rep::None {
                uses |= reg_bit(1);
                defs |= reg_bit(1);
            }
            match kind {
                StrKind::Stos | StrKind::Scas => uses |= reg_bit(0),
                StrKind::Lods => {
                    defs |= reg_bit(0);
                    // byte/word loads merge into EAX
                    uses |= reg_bit(0);
                }
                _ => {}
            }
            if matches!(kind, StrKind::Scas | StrKind::Cmps) {
                defs |= ARITH_FLAGS;
                if *rep != Rep::None {
                    // with ECX == 0 the flags are left unchanged
                    uses |= ARITH_FLAGS;
                }
            }
            (uses, defs)
        }
        _ => (0, 0),
    }
}

/// State that must be valid when control leaves through this terminator.
/// "flag_return": this function returns results in the flags (hand-written asm).
pub fn exit_live(term: &Term, f: &Function) -> Live {
    match term {
        // the callee reads the flags we leave behind
        Term::Call { target: CallTarget::Direct(t), .. } if f.flag_entry_calls.contains(t) => ALL,
        // calls and returns follow the C calling convention: flags are not preserved
        Term::Call { .. } => CALL_LIVE,
        Term::Return(_) => {
            if f.flag_return {
                ALL
            } else {
                CALL_LIVE
            }
        }
        Term::Exit(_) | Term::JumpInd(_) => ALL,
        _ => 0,
    }
}

/// State a terminator defines: a call may change every register and flag.
pub fn term_defs(term: &Term) -> Live {
    match term {
        Term::Call { .. } => ALL,
        _ => 0,
    }
}

pub fn liveness(f: &Function) -> (BTreeMap<u32, Live>, BTreeMap<u32, Live>) {
    // per block: gen (used before defined) and kill (defined)
    let mut gen_kill = BTreeMap::new();
    for (&a, b) in &f.blocks {
        let (mut gen, mut kill) = (0 as Live, 0 as Live);
        for i in &b.insts {
            let (u, d) = implicit(i);
            gen |= u & !kill;
            kill |= d;
        }
        gen |= exit_live(&b.term, f) & !kill;
        kill |= term_defs(&b.term);
        gen_kill.insert(a, (gen, kill));
    }
    let mut live_in: BTreeMap<u32, Live> = f.blocks.keys().map(|&a| (a, 0)).collect();
    let mut live_out: BTreeMap<u32, Live> = live_in.clone();
    let mut changed = true;
    while changed {
        changed = false;
        for (&a, b) in f.blocks.iter().rev() {
            let mut out = 0;
            for s in Function::successors(&b.term) {
                out |= match live_in.get(&s) {
                    Some(l) => *l,
                    None => ALL, // leaves the unit
                };
            }
            let (gen, kill) = gen_kill[&a];
            let inn = gen | (out & !kill);
            if out != live_out[&a] || inn != live_in[&a] {
                live_out.insert(a, out);
                live_in.insert(a, inn);
                changed = true;
            }
        }
    }
    (live_in, live_out)
}

/// Remove SetReg/SetFlag whose value is overwritten or dead, then dead values.
pub fn optimize(f: &mut Function) {
    let (_, live_out) = liveness(f);
    let exits: BTreeMap<u32, Live> = f.blocks.iter().map(|(&a, b)| (a, exit_live(&b.term, f))).collect();
    for (a, b) in f.blocks.iter_mut() {
        // state needed just before the terminator executes
        let mut live = (live_out[a] & !term_defs(&b.term)) | exits[a];
        let mut keep = vec![true; b.insts.len()];
        for (i, inst) in b.insts.iter().enumerate().rev() {
            match inst {
                Inst::SetReg(r, _) if live & reg_bit(*r) == 0 => keep[i] = false,
                Inst::SetFlag(fl, _) if live & flag_bit(*fl) == 0 => keep[i] = false,
                _ => {
                    let (u, d) = implicit(inst);
                    live = (live & !d) | u;
                }
            }
        }
        let mut it = keep.iter();
        b.insts.retain(|_| *it.next().unwrap());
    }
    dce(f);
}

/// Direct call targets whose callers read flags the callee leaves behind.
pub fn flag_return_targets(f: &Function) -> Vec<u32> {
    // Only count flags that guest instructions really read: leaving the unit
    // (tail jumps) does not demand them here, unlike for code generation.
    let mut gen = BTreeMap::new();
    for (&a, b) in &f.blocks {
        let (mut g, mut kill) = (0 as Live, 0 as Live);
        for i in &b.insts {
            let (u, d) = implicit(i);
            // Helper/Guard/Smc "uses" are conservative, not real reads
            let u = if matches!(i, Inst::Helper(..) | Inst::Guard(..) | Inst::Smc { .. }) { 0 } else { u };
            g |= u & !kill;
            kill |= d;
        }
        for v in Function::term_uses(&b.term) {
            let _ = v;
        }
        if let Term::Call { target: CallTarget::Direct(t), .. } = &b.term {
            // calling a function that reads the incoming flags is a real read
            if f.flag_entry_calls.contains(t) {
                g |= ALL_FLAGS_MASK & !kill;
            }
        }
        if matches!(b.term, Term::Call { .. }) {
            kill |= ALL;
        }
        gen.insert(a, (g & ALL_FLAGS_MASK, kill));
    }
    let mut live_in: BTreeMap<u32, Live> = f.blocks.keys().map(|&a| (a, 0)).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for (&a, b) in f.blocks.iter().rev() {
            let mut out = 0;
            for s in Function::successors(&b.term) {
                out |= live_in.get(&s).copied().unwrap_or(0);
            }
            let (g, kill) = gen[&a];
            let inn = g | (out & !kill);
            if inn != live_in[&a] {
                live_in.insert(a, inn);
                changed = true;
            }
        }
    }
    let mut out = Vec::new();
    for b in f.blocks.values() {
        if let Term::Call { target: CallTarget::Direct(t), ret } = &b.term {
            if live_in.get(ret).is_some_and(|l| l & ALL_FLAGS_MASK != 0) {
                out.push(*t);
            }
        }
    }
    out
}

pub fn dce(f: &mut Function) {
    // values are dense indexes: a bitmap instead of a hash set
    let n = f.types.len();
    loop {
        let mut used = vec![false; n];
        for b in f.blocks.values() {
            for i in &b.insts {
                for u in i.uses() {
                    used[u.0 as usize] = true;
                }
            }
            for u in Function::term_uses(&b.term) {
                used[u.0 as usize] = true;
            }
        }
        let mut removed = false;
        for b in f.blocks.values_mut() {
            let before = b.insts.len();
            b.insts.retain(|i| i.has_side_effect() || i.def().is_none_or(|d| used[d.0 as usize]));
            removed |= b.insts.len() != before;
        }
        if !removed {
            break;
        }
    }
}
