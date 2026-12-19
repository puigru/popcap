//! Inlining of small leaf functions at direct call sites.
//!
//! Calls dominate the cost of short helpers such as the MSVC 64-bit
//! arithmetic routines (_allmul, _aullshr, ...): every call stores and
//! reloads the guest registers, probes the lookup cache and goes through
//! call_indirect.  A call to a complete, call-free function of a few blocks
//! is replaced by a copy of the callee's IR:
//!
//!   call site:  esp -= 4; [esp] = ret; jump copy.entry
//!               (the lifter already emitted the push of the return address)
//!   copy "ret": (the callee's own pop) if target == ret: jump ret
//!                                       else: indirect jump (leave the unit)
//!
//! The optimizer then sees one function, so registers stay in locals and
//! flags and dead stores vanish across the former call boundary.  Copies get
//! synthetic block addresses (INLINE_BASE + n) so a callee can be inlined at
//! several sites.

use std::collections::{BTreeMap, HashMap};

use crate::cfg::{discover, CodeSource};
use crate::ir::*;
use crate::lift::lift_function;

/// Synthetic block addresses of inlined copies (never guest code).
pub const INLINE_BASE: u32 = 0xF000_0000;
/// Callees larger than this many guest instructions stay calls.
pub const MAX_INLINE_INSNS: usize = 40;
/// At most this many call sites are inlined per function (code size).
pub const MAX_SITES: usize = 64;

/// Lift "entry" if it is a small leaf: complete CFG, no calls, no indirect or
/// table jumps, no exits, every path ends in "ret".
fn leaf(src: &dyn CodeSource, entry: u32) -> Option<Function> {
    let cfg = discover(src, entry, MAX_INLINE_INSNS + 1).ok()?;
    // ("outside" also lists the never-reached addresses after a ret; real
    // exits show up as Exit terminators, rejected below)
    if !cfg.switches.is_empty() || cfg.insns.len() > MAX_INLINE_INSNS {
        return None;
    }
    let f = lift_function(&cfg, false).ok()?;
    if !f.unimplemented.is_empty() {
        return None;
    }
    let ok = f.blocks.values().all(|b| matches!(b.term, Term::Jump(_) | Term::Branch(..) | Term::Return(_)))
        && f.blocks.values().any(|b| matches!(b.term, Term::Return(_)));
    ok.then_some(f)
}

/// Inline small leaf callees into "f".  Returns the guest code ranges that
/// were copied (callers must be invalidated when that code changes).
pub fn inline_leaf_calls(f: &mut Function, src: &dyn CodeSource) -> Vec<(u32, u32)> {
    let sites: Vec<(u32, u32, u32)> = f
        .blocks
        .iter()
        .filter_map(|(&a, b)| match b.term {
            Term::Call { target: CallTarget::Direct(t), ret } if t != f.entry && t < INLINE_BASE => Some((a, t, ret)),
            _ => None,
        })
        .take(MAX_SITES)
        .collect();
    let mut cache: HashMap<u32, Option<Function>> = HashMap::new();
    let mut next_syn = f.blocks.keys().filter(|&&a| a >= INLINE_BASE).max().map_or(INLINE_BASE, |&a| a + 1);
    let mut ranges = Vec::new();
    for (site, target, ret) in sites {
        let callee = cache.entry(target).or_insert_with(|| leaf(src, target));
        let Some(callee) = callee.as_ref() else { continue };
        // renumber the callee's values after the caller's
        let base = f.types.len() as u32;
        f.types.extend(callee.types.iter().copied());
        let new_val = |t: &mut Vec<Ty>, ty: Ty| {
            t.push(ty);
            V(t.len() as u32 - 1)
        };
        let addr_map: BTreeMap<u32, u32> = callee.blocks.keys().map(|&a| {
            let s = next_syn;
            next_syn += 1;
            (a, s)
        }).collect();
        for b in callee.blocks.values() {
            ranges.push((b.addr, b.end));
            let mut nb = b.clone();
            nb.addr = addr_map[&b.addr];
            for i in nb.insts.iter_mut() {
                i.map_values(&|v| V(v.0 + base));
            }
            nb.term.map_values(&|v| V(v.0 + base));
            nb.term.map_targets(&|a| addr_map[&a]);
            if let Term::Return(v) = nb.term {
                // back at the call site if the callee returns where it was called from
                let r = new_val(&mut f.types, Ty::I32);
                let eq = new_val(&mut f.types, Ty::I32);
                nb.insts.push(Inst::I32(r, ret));
                nb.insts.push(Inst::Bin(eq, BinOp::Eq, v, r));
                let exit = next_syn;
                next_syn += 1;
                nb.term = Term::Branch(eq, ret, exit);
                // a return elsewhere (non-local exit) leaves through the
                // caller's return path: only registers and DF stay live
                // there, so the inlined body does not compute flags for it
                f.blocks.insert(exit, Block { addr: exit, end: b.end, insts: Vec::new(), term: Term::Return(v), guest_insns: 0, back_edge: false });
            }
            f.blocks.insert(nb.addr, nb);
        }
        // the call block already pushed the return address: enter the copy
        f.blocks.get_mut(&site).unwrap().term = Term::Jump(addr_map[&callee.entry]);
    }
    f.next_value = f.types.len() as u32;
    ranges
}
