//! Tier-1 backend: IR -> WebAssembly module (one exported function "f").

use std::collections::{BTreeMap, HashMap};

use wasm_encoder::{
    BlockType, CodeSection, EntityType, ExportKind, ExportSection, Function as WFunc, FunctionSection, ImportSection,
    Instruction as I, MemArg, MemoryType, Module, RefType, TableType, TypeSection, ValType,
};

use crate::abi::{self, imports, Flag, ALL_FLAGS};
use crate::ir::*;
use crate::opt::{self, flag_bit, reg_bit, Live};
use crate::Options;

const TY_FN: u32 = 0; // (cpu) -> next eip
const TY_LOOKUP: u32 = 1; // (addr) -> table index
const TY_HELPER: u32 = 2; // (cpu, id, a, b) -> i32
const TY_YIELD: u32 = 3; // (cpu) -> ()

const F_LOOKUP: u32 = 0;
const F_HELPER: u32 = 1;
const F_YIELD: u32 = 2;
const F_SELF: u32 = 3;
/// Inline lookup-cache probe, defined after "f" when Options::lookup_cache is set.
const F_LK: u32 = 4;

/// Entries in the runtime's direct-mapped lookup cache (8 bytes each: addr, table index).
pub const LOOKUP_CACHE_ENTRIES: u32 = 1 << 16;

/// Slot of a guest address in the lookup cache (same hash in generated code and runtime).
pub fn lookup_cache_slot(addr: u32) -> u32 {
    (addr ^ (addr >> 16)) & (LOOKUP_CACHE_ENTRIES - 1)
}

/// Emit the imports/types shared by every generated module.
pub fn module_prelude(m: &mut Module, types: &mut TypeSection) -> ImportSection {
    types.ty().function([ValType::I32], [ValType::I32]);
    types.ty().function([ValType::I32], [ValType::I32]);
    types.ty().function([ValType::I32; 4], [ValType::I32]);
    types.ty().function([ValType::I32], []);
    let _ = m;
    let mut imp = ImportSection::new();
    imp.import("rt", imports::LOOKUP, EntityType::Function(TY_LOOKUP));
    imp.import("rt", imports::HELPER, EntityType::Function(TY_HELPER));
    imp.import("rt", imports::YIELD, EntityType::Function(TY_YIELD));
    imp.import(
        "rt",
        imports::MEMORY,
        EntityType::Memory(MemoryType { minimum: 1, maximum: None, memory64: false, shared: false, page_size_log2: None }),
    );
    imp.import(
        "rt",
        imports::TABLE,
        EntityType::Table(TableType { element_type: RefType::FUNCREF, minimum: 1, maximum: None, table64: false, shared: false }),
    );
    imp
}

pub fn emit_module(f: &Function, opts: &Options) -> Vec<u8> {
    let mut m = Module::new();
    let mut types = TypeSection::new();
    let imp = module_prelude(&mut m, &mut types);
    let mut funcs = FunctionSection::new();
    funcs.function(TY_FN);
    if opts.lookup_cache.is_some() {
        funcs.function(TY_LOOKUP);
    }
    let mut exports = ExportSection::new();
    exports.export("f", ExportKind::Func, F_SELF);
    let mut code = CodeSection::new();
    code.function(&Emitter::new(f, opts).emit());
    if let Some(cache) = opts.lookup_cache {
        code.function(&lookup_probe(cache));
    }
    m.section(&types);
    m.section(&imp);
    m.section(&funcs);
    m.section(&exports);
    m.section(&code);
    // name section: profilers show "x86_<guest address>"
    let mut names = wasm_encoder::NameMap::new();
    names.append(F_SELF, &format!("x86_{:08x}", f.entry));
    if opts.lookup_cache.is_some() {
        names.append(F_LK, "lookup_probe");
    }
    let mut ns = wasm_encoder::NameSection::new();
    ns.functions(&names);
    m.section(&ns);
    m.finish()
}

/// Estimated native frame size of a function with these locals (JavaScriptCore
/// gives every local a slot of 8 bytes, 16 for v128, plus about 128 bytes of
/// frame overhead and spills).
fn frame_cost_of(locals: &[(u32, ValType)]) -> u32 {
    let n = |t: ValType| locals.iter().filter(|l| l.1 == t).map(|l| l.0).sum::<u32>();
    128 + 8 * (1 + n(ValType::I32) + n(ValType::I64) + n(ValType::F64)) + 16 * n(ValType::V128)
}

/// Estimated native frame size of the tier-1 code of "f" (bounded-stack mode
/// charges tier-2 code of the same function as much).
pub fn frame_cost(f: &Function, opts: &Options) -> u32 {
    Emitter::new(f, opts).frame_cost
}

/// (addr) -> table index: probe the runtime's direct-mapped cache inline and
/// only call the runtime's lookup on a miss.
fn lookup_probe(cache: u32) -> WFunc {
    let mut f = WFunc::new([(1, ValType::I32)]);
    let c = cache as u64;
    for ins in [
        I::LocalGet(0),
        I::LocalGet(0),
        I::I32Const(16),
        I::I32ShrU,
        I::I32Xor,
        I::I32Const((LOOKUP_CACHE_ENTRIES - 1) as i32),
        I::I32And,
        I::I32Const(3),
        I::I32Shl,
        I::LocalTee(1),
        I::I32Load(mem(c, 2)),
        I::LocalGet(0),
        I::I32Eq,
        I::If(BlockType::Result(ValType::I32)),
        I::LocalGet(1),
        I::I32Load(mem(c + 4, 2)),
        I::Else,
        I::LocalGet(0),
        I::Call(F_LOOKUP),
        I::End,
        I::End,
    ] {
        f.instruction(&ins);
    }
    f
}

fn mem(offset: u64, align: u32) -> MemArg {
    MemArg { offset, align, memory_index: 0 }
}

struct Emitter<'a> {
    f: &'a Function,
    opts: &'a Options,
    out: Vec<I<'static>>,
    /// IR value -> wasm local (values are dense indexes)
    local_of: Vec<u32>,
    /// IR value -> i32 constant it holds, if any
    consts: Vec<Option<u32>>,
    index: BTreeMap<u32, u32>,
    n: u32,
    reg_local: u32,
    flag_local: u32,
    pc: u32,
    tmp: u32,
    modified: Live,
    live_in: BTreeMap<u32, Live>,
    /// labels opened inside the current block's code
    extra: u32,
    cur: u32,
    locals: Vec<(u32, ValType)>,
    /// estimated native frame size (bytes) for bounded-stack mode
    frame_cost: u32,
    /// blocks in index order
    blocks: Vec<&'a Block>,
    /// structured control flow (reducible functions), else the dispatch loop
    structured: Option<Structure>,
    /// open wasm labels in structured mode, innermost last
    ctx: Vec<Ctx>,
}

#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    /// "loop" whose start is the code of this block
    Loop(usize),
    /// "block" whose end is followed by the code of this block
    Follow(usize),
    /// a label opened by a terminator (if, switch arms)
    Other,
}

/// Control-flow facts for structured emission (block indexes as in Emitter::index).
struct Structure {
    rpo: Vec<usize>,
    loop_header: Vec<bool>,
    merge: Vec<bool>,
    /// dominator-tree children that are merge nodes, highest reverse postorder first
    merge_children: Vec<Vec<usize>>,
    /// how deep the emitter recurses (do_tree, node_within, block_code and
    /// goto frames along the deepest dominator-tree path)
    nesting: usize,
}

/// Bounded-stack mode: functions whose structured emission would recurse
/// deeper than this many emitter frames use the dispatch loop instead (the
/// compiler runs on the guest thread's small JSPI stack).
const MAX_NESTING: usize = 300;

/// Intra-function successor block indexes of a terminator (with duplicates).
fn successors(t: &Term, index: &BTreeMap<u32, u32>) -> Vec<usize> {
    let addrs: Vec<u32> = match t {
        Term::Jump(a) => vec![*a],
        Term::Branch(_, a, b) => vec![*a, *b],
        Term::Switch(_, ts) => ts.clone(),
        Term::Call { ret, .. } => vec![*ret],
        _ => Vec::new(),
    };
    addrs.iter().filter_map(|a| index.get(a).map(|&i| i as usize)).collect()
}

/// Reverse postorder, dominators, loops and merge nodes; None if the CFG is
/// irreducible (a back edge whose target does not dominate its source).
fn structure(f: &Function, index: &BTreeMap<u32, u32>) -> Option<Structure> {
    let n = index.len();
    let blocks: Vec<&Block> = f.blocks.values().collect();
    let succ: Vec<Vec<usize>> = blocks.iter().map(|b| successors(&b.term, index)).collect();
    let entry = *index.get(&f.entry)? as usize;
    // iterative DFS postorder
    let mut post = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut stack = vec![(entry, 0usize)];
    seen[entry] = true;
    while let Some(&mut (b, ref mut i)) = stack.last_mut() {
        if *i < succ[b].len() {
            let s = succ[b][*i];
            *i += 1;
            if !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        } else {
            post.push(b);
            stack.pop();
        }
    }
    let order: Vec<usize> = post.into_iter().rev().collect();
    let mut rpo = vec![usize::MAX; n];
    for (i, &b) in order.iter().enumerate() {
        rpo[b] = i;
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &b in &order {
        for &s in &succ[b] {
            preds[s].push(b);
        }
    }
    // dominators (Cooper, Harvey, Kennedy)
    let mut idom = vec![usize::MAX; n];
    idom[entry] = entry;
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order[1..] {
            let mut new = usize::MAX;
            for &p in &preds[b] {
                if idom[p] == usize::MAX {
                    continue;
                }
                new = if new == usize::MAX {
                    p
                } else {
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while rpo[x] > rpo[y] {
                            x = idom[x];
                        }
                        while rpo[y] > rpo[x] {
                            y = idom[y];
                        }
                    }
                    x
                };
            }
            if new != usize::MAX && idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    let dominates = |a: usize, mut b: usize| loop {
        if a == b {
            return true;
        }
        if b == entry {
            return false;
        }
        b = idom[b];
    };
    let mut loop_header = vec![false; n];
    let mut forward_in = vec![0u32; n];
    for &b in &order {
        for &s in &succ[b] {
            if rpo[s] <= rpo[b] {
                if !dominates(s, b) {
                    return None;
                }
                loop_header[s] = true;
            } else {
                forward_in[s] += 1;
            }
        }
    }
    let merge: Vec<bool> = forward_in.iter().map(|&c| c >= 2).collect();
    let mut merge_children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &b in &order[1..] {
        if merge[b] {
            merge_children[idom[b]].push(b);
        }
    }
    for c in &mut merge_children {
        c.sort_by_key(|&b| std::cmp::Reverse(rpo[b]));
    }
    let mut depth = vec![0usize; n];
    depth[entry] = 3;
    for &b in &order[1..] {
        let p = idom[b];
        if p != usize::MAX {
            depth[b] = depth[p] + 3 + merge_children[p].len();
        }
    }
    let nesting = depth.into_iter().max().unwrap_or(0);
    Some(Structure { rpo, loop_header, merge, merge_children, nesting })
}

const CPU: u32 = 0;

impl<'a> Emitter<'a> {
    /// function to call for address -> table index
    fn lk(&self) -> u32 {
        if self.opts.lookup_cache.is_some() {
            F_LK
        } else {
            F_LOOKUP
        }
    }
    fn new(f: &'a Function, opts: &'a Options) -> Self {
        let (live_in, _) = opt::liveness(f);
        let mut modified: Live = 0;
        let nv = f.types.len();
        let mut consts = vec![None; nv];
        for b in f.blocks.values() {
            for i in &b.insts {
                modified |= opt::implicit(i).1;
                if let Inst::I32(v, c) = i {
                    consts[v.0 as usize] = Some(*c);
                }
            }
        }
        let index: BTreeMap<u32, u32> = f.blocks.keys().enumerate().map(|(i, &a)| (a, i as u32)).collect();
        // locals: 8 regs, 7 flags, pc, 6 i32 temps, 2 i64 temps, then IR values
        let reg_local = 1;
        let flag_local = reg_local + 8;
        let pc = flag_local + 7;
        let tmp = pc + 1;
        // IR values never outlive their block: number them per block and reuse
        // a slot as soon as its value is dead (linear scan per value type).
        let mut slot_of: Vec<(usize, u32)> = vec![(0, 0); nv];
        let mut max_slots = [0u32; 4];
        let mut last_use: Vec<usize> = vec![usize::MAX; nv];
        for b in f.blocks.values() {
            for (k, i) in b.insts.iter().enumerate() {
                for u in i.uses() {
                    last_use[u.0 as usize] = k;
                }
            }
            for u in Function::term_uses(&b.term) {
                last_use[u.0 as usize] = b.insts.len();
            }
            let mut free: [Vec<u32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
            let mut used = [0u32; 4];
            // slots released after instruction k
            let mut expiring: Vec<Vec<(usize, u32)>> = vec![Vec::new(); b.insts.len() + 1];
            for (k, i) in b.insts.iter().enumerate() {
                // operands whose last use is this instruction can be recycled after it
                if let Some(d) = i.def() {
                    let t = match f.ty(d) {
                        Ty::I32 => 0,
                        Ty::I64 => 1,
                        Ty::F64 => 2,
                        Ty::V128 => 3,
                    };
                    let s = free[t].pop().unwrap_or_else(|| {
                        used[t] += 1;
                        used[t] - 1
                    });
                    slot_of[d.0 as usize] = (t, s);
                    let lu = last_use[d.0 as usize];
                    let end = if lu == usize::MAX { k } else { lu.max(k) };
                    expiring[end].push((t, s));
                }
                for (t, s) in std::mem::take(&mut expiring[k]) {
                    free[t].push(s);
                }
            }
            for t in 0..4 {
                max_slots[t] = max_slots[t].max(used[t]);
            }
        }
        let mut locals: Vec<(u32, ValType)> = vec![(8 + 7 + 1 + 6 + max_slots[0], ValType::I32), (2 + max_slots[1], ValType::I64)];
        locals.push((max_slots[2], ValType::F64));
        locals.push((max_slots[3], ValType::V128));
        // local index layout: [cpu][i32: regs flags pc tmps values][i64: 2 tmps, values][f64: values][v128: values]
        let i32_values = reg_local + 8 + 7 + 1 + 6;
        let i64_start = i32_values + max_slots[0];
        let f64_start = i64_start + 2 + max_slots[1];
        let v128_start = f64_start + max_slots[2];
        let base = [i32_values, i64_start + 2, f64_start, v128_start];
        let local_of: Vec<u32> = slot_of.into_iter().map(|(t, s)| base[t] + s).collect();
        let frame_cost = frame_cost_of(&locals);
        Emitter {
            f,
            opts,
            out: Vec::new(),
            local_of,
            consts,
            n: index.len() as u32,
            index,
            reg_local,
            flag_local,
            pc,
            tmp,
            modified,
            live_in,
            extra: 0,
            cur: 0,
            locals,
            frame_cost,
            blocks: f.blocks.values().collect(),
            structured: None,
            ctx: Vec::new(),
        }
    }

    fn e(&mut self, i: I<'static>) {
        self.out.push(i);
    }
    fn get(&mut self, v: V) {
        // constants are materialized at each use (no local traffic)
        if let Some(c) = self.consts[v.0 as usize] {
            self.e(I::I32Const(c as i32));
            return;
        }
        let l = self.local_of[v.0 as usize];
        self.e(I::LocalGet(l));
    }
    fn set(&mut self, v: V) {
        let l = self.local_of[v.0 as usize];
        self.e(I::LocalSet(l));
    }
    fn reg(&self, r: u8) -> u32 {
        self.reg_local + r as u32
    }
    fn flag(&self, f: Flag) -> u32 {
        self.flag_local + f as u32
    }

    fn load_state(&mut self, mask: Live) {
        for r in 0..8u8 {
            if mask & reg_bit(r) != 0 {
                self.e(I::LocalGet(CPU));
                self.e(I::I32Load(mem(abi::reg_offset(r) as u64, 2)));
                self.e(I::LocalSet(self.reg(r)));
            }
        }
        for f in ALL_FLAGS {
            if mask & flag_bit(f) != 0 {
                self.e(I::LocalGet(CPU));
                self.e(I::I32Load(mem(f.offset() as u64, 2)));
                self.e(I::LocalSet(self.flag(f)));
            }
        }
    }
    fn store_state(&mut self, mask: Live) {
        for r in 0..8u8 {
            if mask & reg_bit(r) != 0 {
                self.e(I::LocalGet(CPU));
                self.e(I::LocalGet(self.reg(r)));
                self.e(I::I32Store(mem(abi::reg_offset(r) as u64, 2)));
            }
        }
        for f in ALL_FLAGS {
            if mask & flag_bit(f) != 0 {
                self.e(I::LocalGet(CPU));
                self.e(I::LocalGet(self.flag(f)));
                self.e(I::I32Store(mem(f.offset() as u64, 2)));
            }
        }
    }
    fn store_regs(&mut self) {
        // registers and DF: the state calls and returns hand over
        let m = self.modified & opt::CALL_LIVE;
        self.store_state(m);
    }
    fn store_all(&mut self) {
        let m = self.modified;
        self.store_state(m | (self.live_in[&self.f.entry] & opt::ALL_FLAGS_MASK));
    }

    /// Jump to the block at guest address "a" (or leave the unit if it is not ours).
    /// Blocks are laid out in index order inside nested wasm blocks, so a
    /// later block is reached by a direct br; only backward jumps go through
    /// the dispatch loop (pc + br_table).
    fn goto(&mut self, a: u32) {
        if self.structured.is_some() {
            return self.structured_goto(a);
        }
        match self.index.get(&a).copied() {
            Some(j) if j > self.cur => {
                self.e(I::Br(j - self.cur - 1 + self.extra));
            }
            Some(j) => {
                self.e(I::I32Const(j as i32));
                self.e(I::LocalSet(self.pc));
                let depth = self.n - 1 - self.cur + self.extra;
                self.e(I::Br(depth));
            }
            None => self.exit_to_const(a),
        }
    }
    fn exit_to_const(&mut self, a: u32) {
        self.store_all();
        self.e(I::I32Const(a as i32));
        self.transfer();
    }

    /// Continue at the function for the guest address on the operand stack
    /// (the state is stored): a tail call; in bounded-stack mode a call whose
    /// result is returned, or past the stack limit the address itself, so
    /// the dispatcher continues there with this thread's native stack unwound.
    fn transfer(&mut self) {
        self.e(I::LocalSet(self.tmp));
        if self.opts.tail_calls {
            self.e(I::LocalGet(CPU));
            self.e(I::LocalGet(self.tmp));
            self.e(I::Call(self.lk()));
            self.e(I::ReturnCallIndirect { type_index: TY_FN, table_index: 0 });
            return;
        }
        self.e(I::LocalGet(CPU));
        self.e(I::I32Load(mem(abi::CPU_STACK as u64, 2)));
        self.e(I::I32Const(abi::STACK_LIMIT));
        self.e(I::I32GtS);
        self.e(I::If(BlockType::Empty));
        self.e(I::LocalGet(self.tmp));
        self.e(I::Return);
        self.e(I::End);
        self.stack_adjust(self.frame_cost as i32);
        self.e(I::LocalGet(CPU));
        self.e(I::LocalGet(self.tmp));
        self.e(I::Call(self.lk()));
        self.e(I::CallIndirect { type_index: TY_FN, table_index: 0 });
        self.e(I::LocalSet(self.tmp));
        self.stack_adjust(-(self.frame_cost as i32));
        self.e(I::LocalGet(self.tmp));
        self.e(I::Return);
    }

    /// cpu.stack += delta
    fn stack_adjust(&mut self, delta: i32) {
        self.e(I::LocalGet(CPU));
        self.e(I::LocalGet(CPU));
        self.e(I::I32Load(mem(abi::CPU_STACK as u64, 2)));
        self.e(I::I32Const(delta));
        self.e(I::I32Add);
        self.e(I::I32Store(mem(abi::CPU_STACK as u64, 2)));
    }

    /// Bounded-stack mode: call the target with this frame accounted in
    /// cpu.stack; past the limit through "yield_", which runs it on a fresh
    /// stack (CPU_HOP). The result goes to tmp.
    fn bounded_call(&mut self, target: &CallTarget) {
        let idx = self.tmp + 1;
        match target {
            CallTarget::Direct(a) => self.e(I::I32Const(*a as i32)),
            CallTarget::Indirect(v) => self.get(*v),
        }
        self.e(I::Call(self.lk()));
        self.e(I::LocalSet(idx));
        self.stack_adjust(self.frame_cost as i32);
        self.e(I::LocalGet(CPU));
        self.e(I::I32Load(mem(abi::CPU_STACK as u64, 2)));
        self.e(I::I32Const(abi::STACK_LIMIT));
        self.e(I::I32GtS);
        self.e(I::If(BlockType::Result(ValType::I32)));
        self.e(I::LocalGet(CPU));
        self.e(I::LocalGet(idx));
        self.e(I::I32Const(1));
        self.e(I::I32Add);
        self.e(I::I32Store(mem(abi::CPU_HOP as u64, 2)));
        self.e(I::LocalGet(CPU));
        self.e(I::Call(F_YIELD));
        self.e(I::LocalGet(CPU));
        self.e(I::I32Load(mem(abi::CPU_HOP_RET as u64, 2)));
        self.e(I::Else);
        self.e(I::LocalGet(CPU));
        self.e(I::LocalGet(idx));
        self.e(I::CallIndirect { type_index: TY_FN, table_index: 0 });
        self.e(I::End);
        self.e(I::LocalSet(self.tmp));
        self.stack_adjust(-(self.frame_cost as i32));
    }

    fn guest_mem(&mut self, addr: V, off: u32) -> MemArg {
        // constant addresses fold into the offset
        let base = self.opts.guest_base as u64 + off as u64;
        if let Some(c) = self.consts[addr.0 as usize] {
            self.e(I::I32Const(0));
            return mem(base + c as u64, 0);
        }
        self.get(addr);
        mem(base, 0)
    }
    fn addr(&mut self, space: Space, addr: V, off: u32) -> MemArg {
        match space {
            Space::Guest => self.guest_mem(addr, off),
            Space::Cpu => {
                self.e(I::LocalGet(CPU));
                match self.consts[addr.0 as usize] {
                    Some(c) => mem(off as u64 + c as u64, 0),
                    None => {
                        self.get(addr);
                        self.e(I::I32Add);
                        mem(off as u64, 0)
                    }
                }
            }
        }
    }

    fn emit(mut self) -> WFunc {
        // hot counter (before any state is loaded: the helper sees a consistent CPU block)
        self.count_hot();
        let entry_live = self.live_in[&self.f.entry];
        self.load_state(entry_live);
        if let Some(s) = structure(self.f, &self.index).filter(|s| self.opts.tail_calls || s.nesting <= MAX_NESTING) {
            // structured control flow ("Beyond Relooper", Ramsey 2022)
            self.structured = Some(s);
            let entry = self.index[&self.f.entry] as usize;
            self.do_tree(entry);
            self.e(I::Unreachable);
        } else {
            self.emit_dispatch();
        }
        self.e(I::End); // function
        let mut func = WFunc::new(self.locals.clone());
        for i in &self.out {
            func.instruction(i);
        }
        func
    }

    /// Irreducible control flow: all blocks inside one loop, selected by pc.
    fn emit_dispatch(&mut self) {
        let entry_idx = self.index[&self.f.entry];
        self.e(I::I32Const(entry_idx as i32));
        self.e(I::LocalSet(self.pc));
        self.e(I::Loop(BlockType::Empty));
        for _ in 0..self.n {
            self.e(I::Block(BlockType::Empty));
        }
        self.e(I::LocalGet(self.pc));
        let targets: Vec<u32> = (0..self.n).collect();
        self.e(I::BrTable(targets.into(), 0));
        for k in 0..self.n as usize {
            self.e(I::End);
            self.block_code(k);
        }
        self.e(I::End); // loop
        self.e(I::Unreachable);
    }

    /// The code of block k: its instructions and terminator.
    fn block_code(&mut self, k: usize) {
        let b = self.blocks[k];
        self.cur = k as u32;
        self.extra = 0;
        if self.opts.trace_blocks {
            self.store_state(opt::ALL_REGS & self.modified);
            self.e(I::LocalGet(CPU));
            self.e(I::I32Const(abi::helper::TRACE));
            self.e(I::I32Const(b.addr as i32));
            self.e(I::I32Const(0));
            self.e(I::Call(F_HELPER));
            self.e(I::Drop);
        }
        for inst in &b.insts {
            self.inst(inst);
        }
        if b.back_edge {
            self.budget(b.guest_insns);
        }
        self.term(&b.term);
    }

    /// Code for block x and the blocks it dominates.
    fn do_tree(&mut self, x: usize) {
        let s = self.structured.as_ref().unwrap();
        let header = s.loop_header[x];
        let ys = s.merge_children[x].clone();
        if header {
            self.e(I::Loop(BlockType::Empty));
            self.ctx.push(Ctx::Loop(x));
        }
        self.node_within(x, &ys);
        if header {
            self.ctx.pop();
            self.e(I::End);
        }
    }

    /// Block x's code inside one wasm block per merge child (outermost: highest
    /// reverse postorder); each merge child's code follows its block's end.
    fn node_within(&mut self, x: usize, ys: &[usize]) {
        match ys.split_first() {
            None => self.block_code(x),
            Some((&y, rest)) => {
                self.e(I::Block(BlockType::Empty));
                self.ctx.push(Ctx::Follow(y));
                self.node_within(x, rest);
                self.ctx.pop();
                self.e(I::End);
                self.do_tree(y);
            }
        }
    }

    /// Structured jump: br to an enclosing loop (back edge) or block (merge
    /// node), or emit the target's code here (its only forward predecessor).
    fn structured_goto(&mut self, a: u32) {
        let Some(&t) = self.index.get(&a) else { return self.exit_to_const(a) };
        let (t, src) = (t as usize, self.cur as usize);
        let s = self.structured.as_ref().unwrap();
        let want = if s.rpo[t] <= s.rpo[src] {
            Some(Ctx::Loop(t))
        } else if s.merge[t] {
            Some(Ctx::Follow(t))
        } else {
            None
        };
        match want {
            Some(label) => match self.ctx.iter().rposition(|c| *c == label) {
                Some(pos) => self.e(I::Br((self.ctx.len() - 1 - pos) as u32)),
                // not expected for reducible graphs: leave through the lookup
                None => self.exit_to_const(a),
            },
            None => {
                let saved = (self.cur, self.extra);
                self.do_tree(t);
                (self.cur, self.extra) = saved;
            }
        }
    }

    /// A label opened by a terminator (if/else, switch arms).
    fn open_label(&mut self) {
        self.extra += 1;
        self.ctx.push(Ctx::Other);
    }
    fn close_label(&mut self) {
        self.extra -= 1;
        self.ctx.pop();
    }

    fn budget(&mut self, n: u32) {
        // a loop iteration also counts towards tiering up (the helper only queues work)
        self.count_hot();
        // cpu.budget -= n; if (budget < 0) yield_(cpu)
        self.e(I::LocalGet(CPU));
        self.e(I::LocalGet(CPU));
        self.e(I::I32Load(mem(abi::CPU_BUDGET as u64, 2)));
        self.e(I::I32Const(n as i32));
        self.e(I::I32Sub);
        self.e(I::LocalTee(self.tmp));
        self.e(I::I32Store(mem(abi::CPU_BUDGET as u64, 2)));
        self.e(I::LocalGet(self.tmp));
        self.e(I::I32Const(0));
        self.e(I::I32LtS);
        self.e(I::If(BlockType::Empty));
        self.e(I::LocalGet(CPU));
        self.e(I::Call(F_YIELD));
        self.e(I::End);
    }

    /// counter -= 1; if counter == 0: helper(TIER_UP, entry)
    fn count_hot(&mut self) {
        let Some(at) = self.opts.tier_counter else { return };
        self.e(I::I32Const(0));
        self.e(I::I32Const(0));
        self.e(I::I32Load(mem(at as u64, 2)));
        self.e(I::I32Const(1));
        self.e(I::I32Sub);
        self.e(I::LocalTee(self.tmp));
        self.e(I::I32Store(mem(at as u64, 2)));
        self.e(I::LocalGet(self.tmp));
        self.e(I::I32Eqz);
        self.e(I::If(BlockType::Empty));
        self.e(I::LocalGet(CPU));
        self.e(I::I32Const(abi::helper::TIER_UP));
        self.e(I::I32Const(self.f.entry as i32));
        self.e(I::I32Const(0));
        self.e(I::Call(F_HELPER));
        self.e(I::Drop);
        self.e(I::End);
    }

    fn term(&mut self, t: &Term) {
        match t {
            Term::Jump(a) => {
                let next_idx = self.cur + 1;
                // dispatch layout: the next block's code follows, fall through
                if self.structured.is_some() || self.index.get(a) != Some(&next_idx) {
                    self.goto(*a);
                }
            }
            Term::Branch(c, a, b) => {
                self.get(*c);
                self.e(I::If(BlockType::Empty));
                self.open_label();
                self.goto(*a);
                self.e(I::Else);
                self.goto(*b);
                self.close_label();
                self.e(I::End);
                self.e(I::Unreachable);
            }
            Term::Switch(idx, targets) => {
                let mut distinct: Vec<u32> = targets.clone();
                distinct.sort();
                distinct.dedup();
                let pos: HashMap<u32, u32> = distinct.iter().enumerate().map(|(i, &a)| (a, i as u32)).collect();
                let m = distinct.len() as u32;
                self.e(I::Block(BlockType::Empty)); // default
                for _ in 0..m {
                    self.e(I::Block(BlockType::Empty));
                }
                self.get(*idx);
                let table: Vec<u32> = targets.iter().map(|t| pos[t]).collect();
                self.e(I::BrTable(table.into(), m));
                for (i, &a) in distinct.iter().enumerate() {
                    self.e(I::End);
                    // inside: blocks i+1..m-1 and the default block
                    for _ in 0..m - i as u32 {
                        self.open_label();
                    }
                    self.goto(a);
                    for _ in 0..m - i as u32 {
                        self.close_label();
                    }
                }
                self.e(I::End); // default: index out of range
                self.e(I::I32Const(abi::EXIT_UNIMPLEMENTED as i32));
                self.e(I::Return);
            }
            Term::Call { target, ret } => {
                self.store_regs();
                if let CallTarget::Direct(a) = target {
                    if self.f.flag_entry_calls.contains(a) {
                        // the callee reads the flags we leave behind
                        let m = (self.modified | (self.live_in[&self.f.entry] & opt::ALL_FLAGS_MASK)) & opt::ALL_FLAGS_MASK;
                        self.store_state(m);
                    }
                }
                if self.opts.tail_calls {
                    self.e(I::LocalGet(CPU));
                    match target {
                        CallTarget::Direct(a) => self.e(I::I32Const(*a as i32)),
                        CallTarget::Indirect(v) => self.get(*v),
                    }
                    self.e(I::Call(self.lk()));
                    self.e(I::CallIndirect { type_index: TY_FN, table_index: 0 });
                    self.e(I::LocalSet(self.tmp));
                } else {
                    self.bounded_call(target);
                }
                // the callee may have changed any register; flags only matter for asm helpers
                let live = self.live_in.get(ret).copied().unwrap_or(opt::ALL);
                self.load_state(live);
                self.e(I::LocalGet(self.tmp));
                self.e(I::I32Const(*ret as i32));
                self.e(I::I32Ne);
                self.e(I::If(BlockType::Empty));
                // the callee did not return to us (longjmp, exception unwinding): propagate
                self.e(I::LocalGet(self.tmp));
                self.e(I::Return);
                self.e(I::End);
                if self.structured.is_some() || self.index.get(ret) != Some(&(self.cur + 1)) {
                    self.goto(*ret);
                }
            }
            Term::Return(v) => {
                if self.f.flag_return {
                    self.store_regs();
                    self.store_state(opt::ALL_FLAGS_MASK);
                } else {
                    self.store_regs();
                }
                self.get(*v);
                self.e(I::Return);
            }
            Term::Exit(a) => self.exit_to_const(*a),
            Term::JumpInd(v) => {
                self.store_all();
                self.get(*v);
                self.transfer();
            }
        }
    }

    fn inst(&mut self, inst: &Inst) {
        match inst {
            // read back by get() as an i32.const
            Inst::I32(..) => {}
            Inst::I64(d, c) => {
                self.e(I::I64Const(*c as i64));
                self.set(*d);
            }
            Inst::F64(d, c) => {
                self.e(I::F64Const((*c).into()));
                self.set(*d);
            }
            Inst::GetReg(d, r) => {
                self.e(I::LocalGet(self.reg(*r)));
                self.set(*d);
            }
            Inst::SetReg(r, v) => {
                self.get(*v);
                self.e(I::LocalSet(self.reg(*r)));
            }
            Inst::GetFlag(d, f) => {
                self.e(I::LocalGet(self.flag(*f)));
                self.set(*d);
            }
            Inst::SetFlag(f, v) => {
                self.get(*v);
                self.e(I::LocalSet(self.flag(*f)));
            }
            Inst::Bin(d, op, a, b) => {
                self.get(*a);
                self.get(*b);
                self.e(bin32(*op));
                self.set(*d);
            }
            Inst::Bin64(d, op, a, b) => {
                self.get(*a);
                self.get(*b);
                self.e(bin64(*op));
                self.set(*d);
            }
            Inst::Un(d, op, a) => {
                self.get(*a);
                self.e(match op {
                    UnOp::Clz => I::I32Clz,
                    UnOp::Ctz => I::I32Ctz,
                    UnOp::Popcnt => I::I32Popcnt,
                    UnOp::Eqz => I::I32Eqz,
                    UnOp::Ext8S => I::I32Extend8S,
                    UnOp::Ext16S => I::I32Extend16S,
                });
                self.set(*d);
            }
            Inst::Cvt(d, op, a) => {
                self.get(*a);
                match op {
                    CvtOp::ExtendU => self.e(I::I64ExtendI32U),
                    CvtOp::ExtendS => self.e(I::I64ExtendI32S),
                    CvtOp::Wrap => self.e(I::I32WrapI64),
                    CvtOp::F64FromI32S => self.e(I::F64ConvertI32S),
                    CvtOp::F64FromI64S => self.e(I::F64ConvertI64S),
                    CvtOp::I64TruncF64S => self.e(I::I64TruncSatF64S),
                    CvtOp::F64Bits => self.e(I::I64ReinterpretF64),
                    CvtOp::BitsF64 => self.e(I::F64ReinterpretI64),
                    CvtOp::RoundF32 => {
                        self.e(I::F32DemoteF64);
                        self.e(I::F64PromoteF32);
                    }
                }
                self.set(*d);
            }
            Inst::FBin(d, op, a, b) => {
                self.get(*a);
                self.get(*b);
                self.e(match op {
                    FBinOp::Add => I::F64Add,
                    FBinOp::Sub => I::F64Sub,
                    FBinOp::Mul => I::F64Mul,
                    FBinOp::Div => I::F64Div,
                    FBinOp::Min => I::F64Min,
                    FBinOp::Max => I::F64Max,
                });
                self.set(*d);
            }
            Inst::FUn(d, op, a) => {
                self.get(*a);
                self.e(match op {
                    FUnOp::Neg => I::F64Neg,
                    FUnOp::Abs => I::F64Abs,
                    FUnOp::Sqrt => I::F64Sqrt,
                    FUnOp::Nearest => I::F64Nearest,
                    FUnOp::Floor => I::F64Floor,
                    FUnOp::Ceil => I::F64Ceil,
                    FUnOp::Trunc => I::F64Trunc,
                });
                self.set(*d);
            }
            Inst::FCmp(d, op, a, b) => {
                if *op == FCmpOp::Ord {
                    self.get(*a);
                    self.get(*a);
                    self.e(I::F64Eq);
                    self.get(*b);
                    self.get(*b);
                    self.e(I::F64Eq);
                    self.e(I::I32And);
                } else {
                    self.get(*a);
                    self.get(*b);
                    self.e(match op {
                        FCmpOp::Eq => I::F64Eq,
                        FCmpOp::Lt => I::F64Lt,
                        FCmpOp::Gt => I::F64Gt,
                        FCmpOp::Le => I::F64Le,
                        FCmpOp::Ge => I::F64Ge,
                        _ => I::F64Ne,
                    });
                }
                self.set(*d);
            }
            Inst::Select(d, ty, c, a, b) => {
                self.get(*a);
                self.get(*b);
                self.get(*c);
                // v128 needs the typed form
                self.e(if *ty == Ty::V128 { I::TypedSelect(ValType::V128) } else { I::Select });
                self.set(*d);
            }
            Inst::Load(d, ty, space, addr, off) => {
                let ma = self.addr(*space, *addr, *off);
                match ty {
                    MemTy::U8 => self.e(I::I32Load8U(ma)),
                    MemTy::S8 => self.e(I::I32Load8S(ma)),
                    MemTy::U16 => self.e(I::I32Load16U(ma)),
                    MemTy::S16 => self.e(I::I32Load16S(ma)),
                    MemTy::I32 => self.e(I::I32Load(ma)),
                    MemTy::I64 => self.e(I::I64Load(ma)),
                    MemTy::F32 => {
                        self.e(I::F32Load(ma));
                        self.e(I::F64PromoteF32);
                    }
                    MemTy::F64 => self.e(I::F64Load(ma)),
                    MemTy::V128 => self.e(I::V128Load(ma)),
                }
                self.set(*d);
            }
            Inst::Store(ty, space, addr, off, val) => {
                let ma = self.addr(*space, *addr, *off);
                self.get(*val);
                match ty {
                    MemTy::U8 | MemTy::S8 => self.e(I::I32Store8(ma)),
                    MemTy::U16 | MemTy::S16 => self.e(I::I32Store16(ma)),
                    MemTy::I32 => self.e(I::I32Store(ma)),
                    MemTy::I64 => self.e(I::I64Store(ma)),
                    MemTy::F32 => {
                        self.e(I::F32DemoteF64);
                        self.e(I::F32Store(ma));
                    }
                    MemTy::F64 => self.e(I::F64Store(ma)),
                    MemTy::V128 => self.e(I::V128Store(ma)),
                }
            }
            Inst::VConst(d, bytes) => {
                self.e(I::V128Const(i128::from_le_bytes(*bytes)));
                self.set(*d);
            }
            Inst::VBin(d, op, a, b) => {
                self.get(*a);
                self.get(*b);
                self.e(vbin(*op));
                self.set(*d);
            }
            Inst::VUn(d, op, a) => {
                self.get(*a);
                self.e(match op {
                    VUnOp::Sqrt(Lane::F64) => I::F64x2Sqrt,
                    VUnOp::Sqrt(_) => I::F32x4Sqrt,
                    VUnOp::ConvertI32ToF32 => I::F32x4ConvertI32x4S,
                    VUnOp::ConvertLowI32ToF64 => I::F64x2ConvertLowI32x4S,
                    VUnOp::PromoteLowF32 => I::F64x2PromoteLowF32x4,
                    VUnOp::DemoteF64Zero => I::F32x4DemoteF64x2Zero,
                    VUnOp::TruncSatF32ToI32 => I::I32x4TruncSatF32x4S,
                    VUnOp::TruncSatF64ToI32Zero => I::I32x4TruncSatF64x2SZero,
                });
                self.set(*d);
            }
            Inst::VSplat(d, lane, s) => {
                self.get(*s);
                match lane {
                    Lane::I8 => self.e(I::I8x16Splat),
                    Lane::I16 => self.e(I::I16x8Splat),
                    Lane::I32 => self.e(I::I32x4Splat),
                    Lane::I64 => self.e(I::I64x2Splat),
                    Lane::F32 => {
                        self.e(I::F32DemoteF64);
                        self.e(I::F32x4Splat);
                    }
                    Lane::F64 => self.e(I::F64x2Splat),
                }
                self.set(*d);
            }
            Inst::VExtract(d, lane, i, v) => {
                self.get(*v);
                match lane {
                    Lane::I8 => self.e(I::I8x16ExtractLaneU(*i)),
                    Lane::I16 => self.e(I::I16x8ExtractLaneU(*i)),
                    Lane::I32 => self.e(I::I32x4ExtractLane(*i)),
                    Lane::I64 => self.e(I::I64x2ExtractLane(*i)),
                    Lane::F32 => {
                        self.e(I::F32x4ExtractLane(*i));
                        self.e(I::F64PromoteF32);
                    }
                    Lane::F64 => self.e(I::F64x2ExtractLane(*i)),
                }
                self.set(*d);
            }
            Inst::VReplace(d, lane, i, v, s) => {
                self.get(*v);
                self.get(*s);
                match lane {
                    Lane::I8 => self.e(I::I8x16ReplaceLane(*i)),
                    Lane::I16 => self.e(I::I16x8ReplaceLane(*i)),
                    Lane::I32 => self.e(I::I32x4ReplaceLane(*i)),
                    Lane::I64 => self.e(I::I64x2ReplaceLane(*i)),
                    Lane::F32 => {
                        self.e(I::F32DemoteF64);
                        self.e(I::F32x4ReplaceLane(*i));
                    }
                    Lane::F64 => self.e(I::F64x2ReplaceLane(*i)),
                }
                self.set(*d);
            }
            Inst::VShuffle(d, lanes, a, b) => {
                self.get(*a);
                self.get(*b);
                self.e(I::I8x16Shuffle(*lanes));
                self.set(*d);
            }
            Inst::VShift(d, op, lane, v, c) => {
                self.get(*v);
                self.get(*c);
                self.e(match (lane, op) {
                    (Lane::I8, VShiftOp::Shl) => I::I8x16Shl,
                    (Lane::I8, VShiftOp::ShrU) => I::I8x16ShrU,
                    (Lane::I8, VShiftOp::ShrS) => I::I8x16ShrS,
                    (Lane::I16, VShiftOp::Shl) => I::I16x8Shl,
                    (Lane::I16, VShiftOp::ShrU) => I::I16x8ShrU,
                    (Lane::I16, VShiftOp::ShrS) => I::I16x8ShrS,
                    (Lane::I64, VShiftOp::Shl) => I::I64x2Shl,
                    (Lane::I64, VShiftOp::ShrU) => I::I64x2ShrU,
                    (Lane::I64, VShiftOp::ShrS) => I::I64x2ShrS,
                    (_, VShiftOp::Shl) => I::I32x4Shl,
                    (_, VShiftOp::ShrU) => I::I32x4ShrU,
                    (_, VShiftOp::ShrS) => I::I32x4ShrS,
                });
                self.set(*d);
            }
            Inst::VBitmask(d, v) => {
                self.get(*v);
                self.e(I::I8x16Bitmask);
                self.set(*d);
            }
            Inst::Helper(d, id, a, b) => {
                self.store_state(opt::ALL_REGS);
                self.e(I::LocalGet(CPU));
                self.e(I::I32Const(*id));
                self.get(*a);
                self.get(*b);
                self.e(I::Call(F_HELPER));
                match d {
                    Some(d) => self.set(*d),
                    None => self.e(I::Drop),
                }
                self.load_state(opt::ALL_REGS);
            }
            Inst::Guard(c, id, addr) => {
                self.get(*c);
                self.e(I::If(BlockType::Empty));
                self.store_state(opt::ALL);
                self.e(I::LocalGet(CPU));
                self.e(I::I32Const(*id));
                self.e(I::I32Const(*addr as i32));
                self.e(I::I32Const(0));
                self.e(I::Call(F_HELPER));
                self.transfer();
                self.e(I::End);
            }
            Inst::StrOp { kind, width, rep, fs_src } => self.strop(*kind, *width, *rep, *fs_src),
            Inst::Smc { start, end, next } => self.smc(*start, *end, *next),
        }
    }

    /// After a store in SMC-checked code: if the page holds translated code,
    /// let the runtime drop those translations and continue at "next".
    fn smc(&mut self, start: V, end: Option<V>, next: u32) {
        let bitmap = self.opts.smc_bitmap.unwrap_or(0);
        match end {
            None => {
                self.get(start);
                self.e(I::I32Const(12));
                self.e(I::I32ShrU);
                self.e(I::I32Load8U(mem(bitmap as u64, 0)));
                self.e(I::If(BlockType::Empty));
                self.e(I::LocalGet(CPU));
                self.e(I::I32Const(abi::helper::SMC));
                self.get(start);
                self.e(I::I32Const(0));
                self.e(I::Call(F_HELPER));
            }
            Some(e) => {
                self.e(I::LocalGet(CPU));
                self.e(I::I32Const(abi::helper::SMC));
                self.get(start);
                self.get(e);
                self.e(I::Call(F_HELPER));
                self.e(I::If(BlockType::Empty));
                self.e(I::I32Const(1));
            }
        }
        // hit (helper returned 1): leave the function and continue at the next instruction
        self.e(I::If(BlockType::Empty));
        self.store_state(opt::ALL);
        self.e(I::I32Const(next as i32));
        self.transfer();
        self.e(I::End);
        self.e(I::End);
    }

    fn mem_load_w(&mut self, w: u8, ma: MemArg) {
        self.e(match w {
            1 => I::I32Load8U(ma),
            2 => I::I32Load16U(ma),
            _ => I::I32Load(ma),
        });
    }
    fn mem_store_w(&mut self, w: u8, ma: MemArg) {
        self.e(match w {
            1 => I::I32Store8(ma),
            2 => I::I32Store16(ma),
            _ => I::I32Store(ma),
        });
    }

    /// String instructions.  t0 = delta, t1/t2 = loaded values, t3 = fs base, t4 = byte count.
    fn strop(&mut self, kind: StrKind, w: u8, rep: Rep, fs_src: bool) {
        let (esi, edi, ecx, eax) = (self.reg(6), self.reg(7), self.reg(1), self.reg(0));
        let df = self.flag(Flag::DF);
        let (delta, va, vb, fsb, cnt) = (self.tmp, self.tmp + 1, self.tmp + 2, self.tmp + 3, self.tmp + 4);
        let base = self.opts.guest_base as u64;
        let ma = mem(base, 0);
        // delta = DF ? -w : w
        self.e(I::I32Const(-(w as i32)));
        self.e(I::I32Const(w as i32));
        self.e(I::LocalGet(df));
        self.e(I::Select);
        self.e(I::LocalSet(delta));
        if fs_src {
            self.e(I::LocalGet(CPU));
            self.e(I::I32Load(mem(abi::CPU_FS_BASE as u64, 2)));
        } else {
            self.e(I::I32Const(0));
        }
        self.e(I::LocalSet(fsb));

        let looped = rep != Rep::None;
        let cmp = matches!(kind, StrKind::Scas | StrKind::Cmps);

        // Bulk fast paths for rep movs / rep stos going forward.
        if looped && matches!(kind, StrKind::Movs | StrKind::Stos) && !fs_src {
            // cnt = ecx * w
            self.e(I::LocalGet(ecx));
            self.e(I::I32Const(w.trailing_zeros() as i32));
            self.e(I::I32Shl);
            self.e(I::LocalSet(cnt));
            // condition: DF == 0 and (movs: edi - esi >=u cnt, i.e. no forward overlap) (stos: byte-uniform eax)
            self.e(I::LocalGet(df));
            self.e(I::I32Eqz);
            match kind {
                StrKind::Movs => {
                    self.e(I::LocalGet(edi));
                    self.e(I::LocalGet(esi));
                    self.e(I::I32Sub);
                    self.e(I::LocalGet(cnt));
                    self.e(I::I32GeU);
                }
                _ => {
                    // eax's low w bytes all equal: (eax & mask) == (al * 0x01010101 & mask)
                    let mk: i64 = match w {
                        1 => 0xFF,
                        2 => 0xFFFF,
                        _ => 0xFFFF_FFFF,
                    };
                    self.e(I::LocalGet(eax));
                    self.e(I::I32Const(mk as i32));
                    self.e(I::I32And);
                    self.e(I::LocalGet(eax));
                    self.e(I::I32Const(0xFF));
                    self.e(I::I32And);
                    self.e(I::I32Const(0x0101_0101));
                    self.e(I::I32Mul);
                    self.e(I::I32Const(mk as i32));
                    self.e(I::I32And);
                    self.e(I::I32Eq);
                }
            }
            self.e(I::I32And);
            self.e(I::If(BlockType::Empty));
            self.e(I::LocalGet(edi));
            self.e(I::I32Const(base as i32));
            self.e(I::I32Add);
            match kind {
                StrKind::Movs => {
                    self.e(I::LocalGet(esi));
                    self.e(I::I32Const(base as i32));
                    self.e(I::I32Add);
                    self.e(I::LocalGet(cnt));
                    self.e(I::MemoryCopy { src_mem: 0, dst_mem: 0 });
                    self.e(I::LocalGet(esi));
                    self.e(I::LocalGet(cnt));
                    self.e(I::I32Add);
                    self.e(I::LocalSet(esi));
                }
                _ => {
                    self.e(I::LocalGet(eax));
                    self.e(I::LocalGet(cnt));
                    self.e(I::MemoryFill(0));
                }
            }
            self.e(I::LocalGet(edi));
            self.e(I::LocalGet(cnt));
            self.e(I::I32Add);
            self.e(I::LocalSet(edi));
            self.e(I::I32Const(0));
            self.e(I::LocalSet(ecx));
            self.e(I::End);
        }

        // generic loop:  block $done  loop $l
        self.e(I::Block(BlockType::Empty));
        self.e(I::Loop(BlockType::Empty));
        if looped {
            self.e(I::LocalGet(ecx));
            self.e(I::I32Eqz);
            self.e(I::BrIf(1));
        }
        match kind {
            StrKind::Movs => {
                self.e(I::LocalGet(edi));
                self.e(I::LocalGet(esi));
                self.e(I::LocalGet(fsb));
                self.e(I::I32Add);
                self.mem_load_w(w, ma);
                self.mem_store_w(w, ma);
            }
            StrKind::Stos => {
                self.e(I::LocalGet(edi));
                self.e(I::LocalGet(eax));
                self.mem_store_w(w, ma);
            }
            StrKind::Lods => {
                self.e(I::LocalGet(esi));
                self.e(I::LocalGet(fsb));
                self.e(I::I32Add);
                self.mem_load_w(w, ma);
                self.e(I::LocalSet(va));
                // merge into eax
                match w {
                    4 => {
                        self.e(I::LocalGet(va));
                        self.e(I::LocalSet(eax));
                    }
                    _ => {
                        let keep: i32 = if w == 1 { !0xFF } else { !0xFFFF };
                        self.e(I::LocalGet(eax));
                        self.e(I::I32Const(keep));
                        self.e(I::I32And);
                        self.e(I::LocalGet(va));
                        self.e(I::I32Or);
                        self.e(I::LocalSet(eax));
                    }
                }
            }
            StrKind::Scas => {
                let mk: i32 = match w {
                    1 => 0xFF,
                    2 => 0xFFFF,
                    _ => -1,
                };
                self.e(I::LocalGet(eax));
                self.e(I::I32Const(mk));
                self.e(I::I32And);
                self.e(I::LocalSet(va));
                self.e(I::LocalGet(edi));
                self.mem_load_w(w, ma);
                self.e(I::LocalSet(vb));
            }
            StrKind::Cmps => {
                self.e(I::LocalGet(esi));
                self.e(I::LocalGet(fsb));
                self.e(I::I32Add);
                self.mem_load_w(w, ma);
                self.e(I::LocalSet(va));
                self.e(I::LocalGet(edi));
                self.mem_load_w(w, ma);
                self.e(I::LocalSet(vb));
            }
        }
        // advance pointers
        if matches!(kind, StrKind::Movs | StrKind::Lods | StrKind::Cmps) {
            self.e(I::LocalGet(esi));
            self.e(I::LocalGet(delta));
            self.e(I::I32Add);
            self.e(I::LocalSet(esi));
        }
        if matches!(kind, StrKind::Movs | StrKind::Stos | StrKind::Scas | StrKind::Cmps) {
            self.e(I::LocalGet(edi));
            self.e(I::LocalGet(delta));
            self.e(I::I32Add);
            self.e(I::LocalSet(edi));
        }
        if cmp {
            self.sub_flags(va, vb, w as u32 * 8);
        }
        if looped {
            self.e(I::LocalGet(ecx));
            self.e(I::I32Const(1));
            self.e(I::I32Sub);
            self.e(I::LocalSet(ecx));
            if cmp {
                // repe: continue while ZF; repne: while !ZF
                self.e(I::LocalGet(ecx));
                self.e(I::I32Eqz);
                self.e(I::BrIf(1));
                self.e(I::LocalGet(self.flag(Flag::ZF)));
                if rep == Rep::Repne {
                    self.e(I::I32Eqz);
                }
                self.e(I::BrIf(0));
            } else {
                self.e(I::Br(0));
            }
        }
        self.e(I::End);
        self.e(I::End);
    }

    /// Flags of va - vb at width w (scas/cmps).
    fn sub_flags(&mut self, va: u32, vb: u32, w: u32) {
        let res = self.tmp + 5;
        self.e(I::LocalGet(va));
        self.e(I::LocalGet(vb));
        self.e(I::I32Sub);
        self.e(I::LocalSet(res));
        let cf = self.flag(Flag::CF);
        self.e(I::LocalGet(va));
        self.e(I::LocalGet(vb));
        self.e(I::I32LtU);
        self.e(I::LocalSet(cf));
        let masked = |s: &mut Self| {
            s.e(I::LocalGet(res));
            if w < 32 {
                s.e(I::I32Const(((1u64 << w) - 1) as i32));
                s.e(I::I32And);
            }
        };
        masked(self);
        self.e(I::I32Eqz);
        self.e(I::LocalSet(self.flag(Flag::ZF)));
        self.e(I::LocalGet(res));
        self.e(I::I32Const(w as i32 - 1));
        self.e(I::I32ShrU);
        self.e(I::I32Const(1));
        self.e(I::I32And);
        self.e(I::LocalSet(self.flag(Flag::SF)));
        // OF = ((a ^ b) & (a ^ res)) >> (w-1)
        self.e(I::LocalGet(va));
        self.e(I::LocalGet(vb));
        self.e(I::I32Xor);
        self.e(I::LocalGet(va));
        self.e(I::LocalGet(res));
        self.e(I::I32Xor);
        self.e(I::I32And);
        self.e(I::I32Const(w as i32 - 1));
        self.e(I::I32ShrU);
        self.e(I::I32Const(1));
        self.e(I::I32And);
        self.e(I::LocalSet(self.flag(Flag::OF)));
        // AF
        self.e(I::LocalGet(va));
        self.e(I::LocalGet(vb));
        self.e(I::I32Xor);
        self.e(I::LocalGet(res));
        self.e(I::I32Xor);
        self.e(I::I32Const(4));
        self.e(I::I32ShrU);
        self.e(I::I32Const(1));
        self.e(I::I32And);
        self.e(I::LocalSet(self.flag(Flag::AF)));
        // PF
        self.e(I::LocalGet(res));
        self.e(I::I32Const(0xFF));
        self.e(I::I32And);
        self.e(I::I32Popcnt);
        self.e(I::I32Const(1));
        self.e(I::I32And);
        self.e(I::I32Eqz);
        self.e(I::LocalSet(self.flag(Flag::PF)));
    }
}

fn vbin(op: VOp) -> I<'static> {
    use Lane::*;
    use VOp::*;
    match op {
        And => I::V128And,
        Or => I::V128Or,
        Xor => I::V128Xor,
        AndNot => I::V128AndNot,
        Add(I8) => I::I8x16Add,
        Add(I16) => I::I16x8Add,
        Add(I32) => I::I32x4Add,
        Add(I64) => I::I64x2Add,
        Add(F32) => I::F32x4Add,
        Add(F64) => I::F64x2Add,
        Sub(I8) => I::I8x16Sub,
        Sub(I16) => I::I16x8Sub,
        Sub(I32) => I::I32x4Sub,
        Sub(I64) => I::I64x2Sub,
        Sub(F32) => I::F32x4Sub,
        Sub(F64) => I::F64x2Sub,
        Mul(I16) => I::I16x8Mul,
        Mul(I64) => I::I64x2Mul,
        Mul(F32) => I::F32x4Mul,
        Mul(F64) => I::F64x2Mul,
        Mul(_) => I::I32x4Mul,
        Div(F64) => I::F64x2Div,
        Div(_) => I::F32x4Div,
        AddSatS(I8) => I::I8x16AddSatS,
        AddSatS(_) => I::I16x8AddSatS,
        AddSatU(I8) => I::I8x16AddSatU,
        AddSatU(_) => I::I16x8AddSatU,
        SubSatS(I8) => I::I8x16SubSatS,
        SubSatS(_) => I::I16x8SubSatS,
        SubSatU(I8) => I::I8x16SubSatU,
        SubSatU(_) => I::I16x8SubSatU,
        AvgrU(I8) => I::I8x16AvgrU,
        AvgrU(_) => I::I16x8AvgrU,
        MinS(I8) => I::I8x16MinS,
        MinS(I16) => I::I16x8MinS,
        MinS(_) => I::I32x4MinS,
        MinU(I8) => I::I8x16MinU,
        MinU(I16) => I::I16x8MinU,
        MinU(_) => I::I32x4MinU,
        MaxS(I8) => I::I8x16MaxS,
        MaxS(I16) => I::I16x8MaxS,
        MaxS(_) => I::I32x4MaxS,
        MaxU(I8) => I::I8x16MaxU,
        MaxU(I16) => I::I16x8MaxU,
        MaxU(_) => I::I32x4MaxU,
        PMin(F64) => I::F64x2PMin,
        PMin(_) => I::F32x4PMin,
        PMax(F64) => I::F64x2PMax,
        PMax(_) => I::F32x4PMax,
        Eq(I8) => I::I8x16Eq,
        Eq(I16) => I::I16x8Eq,
        Eq(I32) => I::I32x4Eq,
        Eq(I64) => I::I64x2Eq,
        Eq(F32) => I::F32x4Eq,
        Eq(F64) => I::F64x2Eq,
        Ne(F64) => I::F64x2Ne,
        Ne(F32) => I::F32x4Ne,
        Ne(I8) => I::I8x16Ne,
        Ne(I16) => I::I16x8Ne,
        Ne(I64) => I::I64x2Ne,
        Ne(_) => I::I32x4Ne,
        GtS(I8) => I::I8x16GtS,
        GtS(I16) => I::I16x8GtS,
        GtS(I64) => I::I64x2GtS,
        GtS(_) => I::I32x4GtS,
        Lt(F64) => I::F64x2Lt,
        Lt(_) => I::F32x4Lt,
        Le(F64) => I::F64x2Le,
        Le(_) => I::F32x4Le,
        NarrowS(I16) => I::I8x16NarrowI16x8S,
        NarrowS(_) => I::I16x8NarrowI32x4S,
        NarrowU(I16) => I::I8x16NarrowI16x8U,
        NarrowU(_) => I::I16x8NarrowI32x4U,
        ExtMulLowS => I::I32x4ExtMulLowI16x8S,
        ExtMulHighS => I::I32x4ExtMulHighI16x8S,
        ExtMulLowU => I::I32x4ExtMulLowI16x8U,
        ExtMulHighU => I::I32x4ExtMulHighI16x8U,
        DotI16 => I::I32x4DotI16x8S,
    }
}

fn bin32(op: BinOp) -> I<'static> {
    use BinOp::*;
    match op {
        Add => I::I32Add,
        Sub => I::I32Sub,
        Mul => I::I32Mul,
        DivS => I::I32DivS,
        DivU => I::I32DivU,
        RemS => I::I32RemS,
        RemU => I::I32RemU,
        And => I::I32And,
        Or => I::I32Or,
        Xor => I::I32Xor,
        Shl => I::I32Shl,
        ShrU => I::I32ShrU,
        ShrS => I::I32ShrS,
        Rotl => I::I32Rotl,
        Rotr => I::I32Rotr,
        Eq => I::I32Eq,
        Ne => I::I32Ne,
        LtS => I::I32LtS,
        LtU => I::I32LtU,
        LeS => I::I32LeS,
        LeU => I::I32LeU,
        GtS => I::I32GtS,
        GtU => I::I32GtU,
        GeS => I::I32GeS,
        GeU => I::I32GeU,
    }
}

fn bin64(op: BinOp) -> I<'static> {
    use BinOp::*;
    match op {
        Add => I::I64Add,
        Sub => I::I64Sub,
        Mul => I::I64Mul,
        DivS => I::I64DivS,
        DivU => I::I64DivU,
        RemS => I::I64RemS,
        RemU => I::I64RemU,
        And => I::I64And,
        Or => I::I64Or,
        Xor => I::I64Xor,
        Shl => I::I64Shl,
        ShrU => I::I64ShrU,
        ShrS => I::I64ShrS,
        Rotl => I::I64Rotl,
        Rotr => I::I64Rotr,
        Eq => I::I64Eq,
        Ne => I::I64Ne,
        LtS => I::I64LtS,
        LtU => I::I64LtU,
        LeS => I::I64LeS,
        LeU => I::I64LeU,
        GtS => I::I64GtS,
        GtU => I::I64GtU,
        GeS => I::I64GeS,
        GeU => I::I64GeU,
    }
}

// ---------------------------------------------------------------------------
// Runtime glue modules

/// Module exporting "run(cpu, eip) -> i32": the per-thread dispatch loop.
/// It returns the stop address (thread exit, process exit or error).
pub fn emit_dispatcher_module() -> Vec<u8> {
    let mut m = Module::new();
    let mut types = TypeSection::new();
    let imp = module_prelude(&mut m, &mut types);
    types.ty().function([ValType::I32, ValType::I32], [ValType::I32]); // type 4
    let mut funcs = FunctionSection::new();
    funcs.function(4);
    funcs.function(4);
    let mut exports = ExportSection::new();
    exports.export("run", ExportKind::Func, F_SELF);
    exports.export("call", ExportKind::Func, F_SELF + 1);
    let mut f = WFunc::new([]);
    // loop { eip = table[lookup(eip)](cpu); if stop(eip) return eip }
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::Call(F_LOOKUP));
    f.instruction(&I::CallIndirect { type_index: TY_FN, table_index: 0 });
    f.instruction(&I::LocalTee(1));
    for stop in [abi::THREAD_EXIT, abi::PROCESS_EXIT, abi::EXIT_UNIMPLEMENTED] {
        f.instruction(&I::LocalGet(1));
        f.instruction(&I::I32Const(stop as i32));
        f.instruction(&I::I32Eq);
        f.instruction(&I::If(BlockType::Empty));
        f.instruction(&I::LocalGet(1));
        f.instruction(&I::Return);
        f.instruction(&I::End);
    }
    f.instruction(&I::Drop);
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::Unreachable);
    f.instruction(&I::End);
    let mut code = CodeSection::new();
    code.function(&f);
    // call(cpu, idx): bounded-stack mode's hop target, run through
    // WebAssembly.promising on a fresh stack: table[idx](cpu) with the
    // stack estimate starting at zero; the result also goes to CPU_HOP_RET.
    let mut c = WFunc::new([(1, ValType::I32)]);
    c.instruction(&I::LocalGet(0));
    c.instruction(&I::I32Load(mem(abi::CPU_STACK as u64, 2)));
    c.instruction(&I::LocalSet(2));
    c.instruction(&I::LocalGet(0));
    c.instruction(&I::I32Const(0));
    c.instruction(&I::I32Store(mem(abi::CPU_STACK as u64, 2)));
    c.instruction(&I::LocalGet(0));
    c.instruction(&I::LocalGet(1));
    c.instruction(&I::CallIndirect { type_index: TY_FN, table_index: 0 });
    c.instruction(&I::LocalSet(1));
    c.instruction(&I::LocalGet(0));
    c.instruction(&I::LocalGet(1));
    c.instruction(&I::I32Store(mem(abi::CPU_HOP_RET as u64, 2)));
    c.instruction(&I::LocalGet(0));
    c.instruction(&I::LocalGet(2));
    c.instruction(&I::I32Store(mem(abi::CPU_STACK as u64, 2)));
    c.instruction(&I::LocalGet(1));
    c.instruction(&I::End);
    code.function(&c);
    m.section(&types);
    m.section(&imp);
    m.section(&funcs);
    m.section(&exports);
    m.section(&code);
    m.finish()
}

/// Module exporting "t<i>" for each API thunk id: calls host(cpu, id) and
/// implements the BLOCK (suspend via wait) and CALLBACK (run guest code) protocol.
/// Extra imports: rt.host (cpu, id) -> i32 and rt.wait (cpu) -> () [JSPI suspending].
pub fn emit_thunk_module(ids: &[u32]) -> Vec<u8> {
    let mut m = Module::new();
    let mut types = TypeSection::new();
    let mut imp = module_prelude(&mut m, &mut types);
    types.ty().function([ValType::I32, ValType::I32], [ValType::I32]); // 4: host
    imp.import("rt", "host", EntityType::Function(4));
    imp.import("rt", "wait", EntityType::Function(TY_YIELD));
    const F_HOST: u32 = 3;
    const F_WAIT: u32 = 4;
    let first = 5;
    let mut funcs = FunctionSection::new();
    let mut exports = ExportSection::new();
    let mut code = CodeSection::new();
    for (k, &id) in ids.iter().enumerate() {
        funcs.function(TY_FN);
        exports.export(&format!("t{id}"), ExportKind::Func, first + k as u32);
        let mut f = WFunc::new([(3, ValType::I32)]); // 1 = r, 2 = e, 3 = id passed to host
        f.instruction(&I::I32Const(id as i32));
        f.instruction(&I::LocalSet(3));
        f.instruction(&I::Loop(BlockType::Empty)); // $again
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::LocalGet(3));
        f.instruction(&I::Call(F_HOST));
        // later calls resume the same API invocation
        f.instruction(&I::I32Const((id | abi::HOST_RESUME) as i32));
        f.instruction(&I::LocalSet(3));
        f.instruction(&I::LocalTee(1));
        f.instruction(&I::I32Const(abi::HOST_BLOCK as i32));
        f.instruction(&I::I32Eq);
        f.instruction(&I::If(BlockType::Empty));
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::Call(F_WAIT));
        f.instruction(&I::Br(1));
        f.instruction(&I::End);
        f.instruction(&I::LocalGet(1));
        f.instruction(&I::I32Const(abi::HOST_CALLBACK as i32));
        f.instruction(&I::I32Eq);
        f.instruction(&I::If(BlockType::Empty));
        // e = cpu.eip; loop { e = table[lookup(e)](cpu) } until e == CALLBACK_RET (or a stop address)
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::I32Load(mem(abi::CPU_EIP as u64, 2)));
        f.instruction(&I::LocalSet(2));
        f.instruction(&I::Loop(BlockType::Empty));
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::LocalGet(2));
        f.instruction(&I::Call(F_LOOKUP));
        f.instruction(&I::CallIndirect { type_index: TY_FN, table_index: 0 });
        f.instruction(&I::LocalTee(2));
        f.instruction(&I::I32Const(abi::CALLBACK_RET as i32));
        f.instruction(&I::I32Ne);
        f.instruction(&I::If(BlockType::Empty));
        for stop in [abi::THREAD_EXIT, abi::PROCESS_EXIT, abi::EXIT_UNIMPLEMENTED] {
            f.instruction(&I::LocalGet(2));
            f.instruction(&I::I32Const(stop as i32));
            f.instruction(&I::I32Eq);
            f.instruction(&I::If(BlockType::Empty));
            f.instruction(&I::LocalGet(2));
            f.instruction(&I::Return);
            f.instruction(&I::End);
        }
        f.instruction(&I::Br(1));
        f.instruction(&I::End);
        f.instruction(&I::End); // inner loop
        f.instruction(&I::I32Const((id | abi::HOST_RESUME | abi::HOST_RESUME_CALLBACK) as i32));
        f.instruction(&I::LocalSet(3));
        f.instruction(&I::Br(1)); // call host again with the callback result
        f.instruction(&I::End);
        f.instruction(&I::End); // $again
        f.instruction(&I::LocalGet(1));
        f.instruction(&I::End);
        code.function(&f);
    }
    m.section(&types);
    m.section(&imp);
    m.section(&funcs);
    m.section(&exports);
    m.section(&code);
    m.finish()
}
