//! Tier-2 backend: IR -> LLVM IR (text) for clang -O2 targeting wasm32.
//!
//! Like RPCS3's PPU LLVM recompiler, the same lifted IR that feeds the fast
//! tier-1 emitter is handed to LLVM for hot functions.  Guest registers and
//! flags become allocas that mem2reg turns into SSA values, the tier-1 block
//! dispatcher becomes a real CFG, and LLVM's optimizer (GVN, instcombine,
//! LICM, ...) runs over whole functions.  The result is linked with wasm-ld
//! into a module with the same calling convention as tier 1, so the runtime
//! can swap a function's table entry in place.
//!
//! Semantics mirror [crate::wasm] exactly (state spills around calls,
//! helpers and exits; wasm shift/rotate count masking; saturating float to
//! int; NaN-aware compares), and the differential tester runs both tiers
//! against Unicorn.

use std::collections::BTreeMap;
use std::fmt::Write;

use crate::abi::{self, Flag, ALL_FLAGS};
use crate::ir::*;
use crate::opt::{self, flag_bit, reg_bit, Live};
use crate::Options;

/// clang arguments (after "clang") to compile "<in>.ll" to a wasm object.
/// Position independent: see [wasm_ld_args].
pub const CLANG_ARGS: &[&str] = &[
    "--target=wasm32",
    "-O2",
    "-fPIC",
    "-mtail-call",
    "-mbulk-memory",
    "-mnontrapping-fptoint",
    "-msign-ext",
    "-msimd128",
    "-Wno-override-module",
    "-c",
];

/// CLANG_ARGS for the code's tail-call mode (Options::tail_calls): without
/// tail calls LLVM must not turn calls into return_call either.
pub fn clang_args(tail_calls: bool) -> Vec<&'static str> {
    CLANG_ARGS.iter().copied().filter(|a| tail_calls || *a != "-mtail-call").collect()
}

/// wasm-ld arguments that link the object into a position-independent module
/// importing the runtime's memory ("env"."memory") and function table
/// ("env"."__indirect_function_table") and exporting the given functions.
/// Its data and shadow stack go wherever the runtime puts them at
/// instantiation ("env"."__memory_base", "env"."__stack_pointer"; see
/// [MODULE_REGION]), so a linked module can be cached and reused in any
/// session. "__table_base" is unused (the modules have no element segments).
pub fn wasm_ld_args(exports: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["--experimental-pic", "-pie", "--no-entry", "--import-memory", "--import-table", "--allow-undefined", "--strip-debug"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for e in exports {
        a.push(format!("--export={e}"));
    }
    a
}

/// Size of the private linear-memory region each tier-2 module gets for its
/// data segments (switch lookup tables and the like) and shadow stack.  The
/// module shares the runtime's memory, so these must never land at wasm-ld's
/// default addresses, which belong to the runtime itself.
pub const MODULE_REGION: u32 = 16 << 10;
pub const MODULE_STACK: u32 = 4 << 10;

/// Cache key of a tier-2 module: a 128-bit hash of its LLVM IR (and of the
/// toolchain arguments) as hex. Stable across sessions and hosts. (Modules
/// keep their name section: profiles show the guest address.)
pub fn module_key(ll: &str, tail_calls: bool) -> String {
    let mut a: u64 = 0xcbf2_9ce4_8422_2325;
    let mut b: u64 = 0x8422_2325_cbf2_9ce4 ^ ll.len() as u64;
    let ld = wasm_ld_args(&[]).join(" ");
    for chunk in [ll.as_bytes(), clang_args(tail_calls).join(" ").as_bytes(), ld.as_bytes(), b"pic1"] {
        for &x in chunk {
            a = (a ^ x as u64).wrapping_mul(0x0000_0100_0000_01B3);
            b = (b.rotate_left(5) ^ x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    format!("{a:016x}{b:016x}")
}

/// Bytes of the data section and whether the module has an element section
/// (None if it cannot be parsed).
pub fn module_layout(wasm: &[u8]) -> Option<(u32, bool)> {
    fn leb(b: &[u8], i: &mut usize) -> Option<u32> {
        let (mut r, mut s) = (0u32, 0);
        loop {
            let x = *b.get(*i)?;
            *i += 1;
            r |= ((x & 0x7f) as u32) << s;
            s += 7;
            if x < 0x80 {
                return Some(r);
            }
        }
    }
    let mut i = 8;
    let (mut total, mut elems) = (0, false);
    while i < wasm.len() {
        let id = wasm[i];
        i += 1;
        let n = leb(wasm, &mut i)? as usize;
        if id == 11 {
            total += n as u32;
        }
        elems |= id == 9;
        i += n;
    }
    Some((total, elems))
}

/// One LLVM module holding the given functions (name, IR).
pub fn emit_module(funcs: &[(&str, &Function)], opts: &Options) -> String {
    let mut out = String::new();
    out.push_str(PRELUDE);
    if let Some(cache) = opts.lookup_cache {
        let mask = crate::wasm::LOOKUP_CACHE_ENTRIES - 1;
        let _ = write!(
            out,
            r#"
define internal i32 @lk(i32 %a) alwaysinline {{
  %h = lshr i32 %a, 16
  %x = xor i32 %a, %h
  %s = and i32 %x, {mask}
  %o = shl i32 %s, 3
  %pa = add i32 %o, {cache}
  %p = inttoptr i32 %pa to ptr
  %k = load i32, ptr %p, align 4
  %eq = icmp eq i32 %k, %a
  br i1 %eq, label %hit, label %miss
hit:
  %p2 = getelementptr i8, ptr %p, i32 4
  %i = load i32, ptr %p2, align 4
  ret i32 %i
miss:
  %r = call i32 @rt_lookup(i32 %a)
  ret i32 %r
}}
"#
        );
    } else {
        out.push_str("\ndefine internal i32 @lk(i32 %a) alwaysinline {\n  %r = call i32 @rt_lookup(i32 %a)\n  ret i32 %r\n}\n");
    }
    let mut used = std::collections::BTreeSet::new();
    for (name, f) in funcs {
        let (body, tags) = Emitter::new(f, opts).emit(name);
        out.push_str(&tbaa_tags(&body, &tags, &mut used));
    }
    out.push_str(&intrinsic_declarations(&out));
    out.push_str(&tbaa_nodes(&used));
    out
}

/// Type-based alias tags for memory accesses: guest memory and the CPU block
/// (and the runtime memory around it) never overlap, and distinct fields of
/// the CPU block never overlap each other, so LLVM may keep CPU state (x87 TOP
/// and slots, MMX/SSE registers, ...) in registers across other accesses.
/// Tags: TAG_GUEST, TAG_CPU (a CPU-block access at an unknown offset: aliases
/// every field), TAG_FPU_ST (the x87 slots at a TOP-relative index) and one
/// tag per fixed CPU-block offset (CPU_FIELD + offset). Allocas stay untagged.
const TAG_GUEST: u32 = 1;
const TAG_CPU: u32 = 2;
const TAG_FPU_ST: u32 = 3;
const CPU_FIELD: u32 = 0x1000;

/// Tag of a CPU-block access at a constant offset.
fn cpu_field_tag(off: u32) -> u32 {
    if (abi::FPU_ST..abi::FPU_ST + 64).contains(&off) {
        // a fixed x87 slot (MMX registers): may be any TOP-relative slot
        TAG_FPU_ST
    } else {
        CPU_FIELD + off
    }
}

/// Metadata for the tags used: a root, "guest" and "cpu" under it, the x87
/// slots and each field under "cpu". Access tag of type node n: !(n + 1).
fn tbaa_nodes(used: &std::collections::BTreeSet<u32>) -> String {
    let mut s = String::from("\n!100000 = !{!\"x86jit\"}\n");
    let node = |t: u32| 200_000 + 2 * t;
    let _ = writeln!(s, "!{} = !{{!\"guest\", !100000, i64 0}}", node(TAG_GUEST));
    let _ = writeln!(s, "!{} = !{{!\"cpu\", !100000, i64 0}}", node(TAG_CPU));
    let _ = writeln!(s, "!{} = !{{!\"cpu.st\", !{}, i64 0}}", node(TAG_FPU_ST), node(TAG_CPU));
    for &t in used {
        if t >= CPU_FIELD {
            let _ = writeln!(s, "!{} = !{{!\"cpu.{:x}\", !{}, i64 0}}", node(t), t - CPU_FIELD, node(TAG_CPU));
        }
    }
    for t in [TAG_GUEST, TAG_CPU, TAG_FPU_ST].into_iter().chain(used.iter().copied().filter(|&t| t >= CPU_FIELD)) {
        let _ = writeln!(s, "!{} = !{{!{}, !{}, i64 0}}", node(t) + 1, node(t), node(t));
    }
    s
}

/// Annotate the loads and stores of one function: pointers made by
/// inttoptr of a guest address are guest memory; CPU-block pointers carry the
/// tag the emitter chose.
fn tbaa_tags(body: &str, cpu_tags: &std::collections::HashMap<String, u32>, used: &mut std::collections::BTreeSet<u32>) -> String {
    let mut guest = std::collections::HashSet::new();
    for line in body.lines() {
        let t = line.trim_start();
        if let Some((name, rhs)) = t.split_once(" = ") {
            if rhs.starts_with("inttoptr i32 ") {
                guest.insert(name.to_string());
            }
        }
    }
    let mut out = String::with_capacity(body.len() + body.len() / 8);
    for line in body.lines() {
        out.push_str(line);
        let t = line.trim_start();
        let is_mem = t.starts_with("store ") || t.split_once(" = ").is_some_and(|(_, r)| r.starts_with("load "));
        if is_mem && !line.contains("!tbaa") {
            if let Some(p) = line.split(", ptr ").nth(1).map(|s| s.split(',').next().unwrap_or("").trim()) {
                let tag = if guest.contains(p) { Some(TAG_GUEST) } else { cpu_tags.get(p).copied() };
                if let Some(tag) = tag {
                    used.insert(tag);
                    let _ = write!(out, ", !tbaa !{}", 200_000 + 2 * tag + 1);
                }
            }
        }
        out.push('\n');
    }
    out
}


/// "declare" lines for every @llvm.* intrinsic called in "text" that the
/// prelude does not declare (the vector intrinsics depend on lane shapes).
fn intrinsic_declarations(text: &str) -> String {
    let mut seen = std::collections::BTreeMap::new();
    for line in text.lines() {
        let Some(at) = line.find("call ") else { continue };
        let rest = &line[at + 5..];
        let Some(sym) = rest.find(" @llvm.") else { continue };
        let ret = &rest[..sym];
        let after = &rest[sym + 2..];
        let Some(paren) = after.find('(') else { continue };
        let name = &after[..paren];
        if PRELUDE.contains(&format!("@{name}(")) || seen.contains_key(name) {
            continue;
        }
        // argument types: split the list at top-level commas, keep each type
        let args = &after[paren + 1..after.rfind(')').unwrap_or(after.len())];
        let mut types = Vec::new();
        let (mut depth, mut start) = (0i32, 0usize);
        let bytes = args.as_bytes();
        for i in 0..=bytes.len() {
            let c = if i < bytes.len() { bytes[i] } else { b',' };
            match c {
                b'<' => depth += 1,
                b'>' => depth -= 1,
                b',' if depth == 0 => {
                    let arg = args[start..i].trim();
                    let ty = if arg.starts_with('<') { &arg[..arg.find('>').unwrap() + 1] } else { arg.split(' ').next().unwrap_or("") };
                    types.push(ty.to_string());
                    start = i + 1;
                }
                _ => {}
            }
        }
        seen.insert(name.to_string(), format!("declare {ret} @{name}({})", types.join(", ")));
    }
    let mut s = String::new();
    for d in seen.values() {
        s.push_str(d);
        s.push('\n');
    }
    s
}

const PRELUDE: &str = r#"target triple = "wasm32-unknown-unknown"

declare i32 @rt_lookup(i32) #1
declare i32 @rt_helper(i32, i32, i32, i32) #2
declare void @rt_yield(i32) #3
attributes #1 = { "wasm-import-module"="rt" "wasm-import-name"="lookup" }
attributes #2 = { "wasm-import-module"="rt" "wasm-import-name"="helper" }
attributes #3 = { "wasm-import-module"="rt" "wasm-import-name"="yield_" }

declare i32 @llvm.fshl.i32(i32, i32, i32)
declare i32 @llvm.fshr.i32(i32, i32, i32)
declare i64 @llvm.fshl.i64(i64, i64, i64)
declare i64 @llvm.fshr.i64(i64, i64, i64)
declare i32 @llvm.ctlz.i32(i32, i1)
declare i32 @llvm.cttz.i32(i32, i1)
declare i32 @llvm.ctpop.i32(i32)
declare i64 @llvm.fptosi.sat.i64.f64(double)
declare double @llvm.fabs.f64(double)
declare double @llvm.sqrt.f64(double)
declare double @llvm.roundeven.f64(double)
declare double @llvm.floor.f64(double)
declare double @llvm.ceil.f64(double)
declare double @llvm.trunc.f64(double)
declare double @llvm.minimum.f64(double, double)
declare double @llvm.maximum.f64(double, double)
declare void @llvm.memmove.p0.p0.i32(ptr, ptr, i32, i1)
declare void @llvm.memset.p0.i32(ptr, i8, i32, i1)
"#;

fn ty(t: Ty) -> &'static str {
    match t {
        Ty::I32 => "i32",
        Ty::I64 => "i64",
        Ty::F64 => "double",
        Ty::V128 => "<2 x i64>",
    }
}

/// LLVM vector type of a lane shape.
fn vty(l: Lane) -> &'static str {
    match l {
        Lane::I8 => "<16 x i8>",
        Lane::I16 => "<8 x i16>",
        Lane::I32 => "<4 x i32>",
        Lane::I64 => "<2 x i64>",
        Lane::F32 => "<4 x float>",
        Lane::F64 => "<2 x double>",
    }
}
fn elem(l: Lane) -> &'static str {
    match l {
        Lane::I8 => "i8",
        Lane::I16 => "i16",
        Lane::I32 => "i32",
        Lane::I64 => "i64",
        Lane::F32 => "float",
        Lane::F64 => "double",
    }
}
fn is_float(l: Lane) -> bool {
    matches!(l, Lane::F32 | Lane::F64)
}
/// <n x i32> constant mask "<i32 a, i32 b, ...>"
fn mask(ix: &[u32]) -> String {
    format!("<{}>", ix.iter().map(|i| format!("i32 {i}")).collect::<Vec<_>>().join(", "))
}

fn v(x: V) -> String {
    format!("%v{}", x.0)
}

struct Emitter<'a> {
    f: &'a Function,
    o: &'a Options,
    s: String,
    t: u32,
    live_in: BTreeMap<u32, Live>,
    modified: Live,
    /// i32 constants of the function (for CPU-block offsets)
    consts: std::collections::HashMap<u32, u32>,
    /// TBAA tag of each CPU-block pointer (see tbaa_tags)
    cpu_tags: std::collections::HashMap<String, u32>,
    /// bounded-stack mode: estimated native frame size (see wasm::frame_cost)
    cost: u32,
}

impl<'a> Emitter<'a> {
    fn new(f: &'a Function, o: &'a Options) -> Self {
        let (live_in, _) = opt::liveness(f);
        let mut modified: Live = 0;
        for b in f.blocks.values() {
            for i in &b.insts {
                modified |= opt::implicit(i).1;
            }
        }
        let mut consts = std::collections::HashMap::new();
        for b in f.blocks.values() {
            for i in &b.insts {
                if let Inst::I32(d, c) = i {
                    consts.insert(d.0, *c);
                }
            }
        }
        let cost = if o.tail_calls { 0 } else { crate::wasm::frame_cost(f, o) };
        Emitter { f, o, s: String::new(), t: 0, live_in, modified, consts, cpu_tags: std::collections::HashMap::new(), cost }
    }

    fn l(&mut self, line: &str) {
        self.s.push_str("  ");
        self.s.push_str(line);
        self.s.push('\n');
    }
    fn label(&mut self, name: &str) {
        self.s.push_str(name);
        self.s.push_str(":\n");
    }
    fn tmp(&mut self) -> String {
        self.t += 1;
        format!("%t{}", self.t)
    }
    fn fresh(&mut self, p: &str) -> String {
        self.t += 1;
        format!("{p}{}", self.t)
    }
    fn block_label(a: u32) -> String {
        format!("b{a:x}")
    }

    fn cpu_ptr(&mut self, off: u32) -> String {
        let t = self.tmp();
        self.l(&format!("{t} = getelementptr i8, ptr %cpup, i32 {off}"));
        self.cpu_tags.insert(t.clone(), cpu_field_tag(off));
        t
    }
    fn reg_slot(r: u8) -> String {
        format!("%r{r}")
    }
    fn flag_slot(f: Flag) -> String {
        format!("%f{}", f as u8)
    }

    fn load_state(&mut self, mask: Live) {
        for r in 0..8u8 {
            if mask & reg_bit(r) != 0 {
                let p = self.cpu_ptr(abi::reg_offset(r));
                let x = self.tmp();
                self.l(&format!("{x} = load i32, ptr {p}, align 4"));
                self.l(&format!("store i32 {x}, ptr {}", Self::reg_slot(r)));
            }
        }
        for fl in ALL_FLAGS {
            if mask & flag_bit(fl) != 0 {
                let p = self.cpu_ptr(fl.offset());
                let x = self.tmp();
                self.l(&format!("{x} = load i32, ptr {p}, align 4"));
                self.l(&format!("store i32 {x}, ptr {}", Self::flag_slot(fl)));
            }
        }
    }
    fn store_state(&mut self, mask: Live) {
        for r in 0..8u8 {
            if mask & reg_bit(r) != 0 {
                let x = self.tmp();
                self.l(&format!("{x} = load i32, ptr {}", Self::reg_slot(r)));
                let p = self.cpu_ptr(abi::reg_offset(r));
                self.l(&format!("store i32 {x}, ptr {p}, align 4"));
            }
        }
        for fl in ALL_FLAGS {
            if mask & flag_bit(fl) != 0 {
                let x = self.tmp();
                self.l(&format!("{x} = load i32, ptr {}", Self::flag_slot(fl)));
                let p = self.cpu_ptr(fl.offset());
                self.l(&format!("store i32 {x}, ptr {p}, align 4"));
            }
        }
    }
    fn store_regs(&mut self) {
        // registers and DF: the state calls and returns hand over
        self.store_state(self.modified & opt::CALL_LIVE);
    }
    fn store_all_mask(&self) -> Live {
        self.modified | (self.live_in[&self.f.entry] & opt::ALL_FLAGS_MASK)
    }
    fn store_all(&mut self) {
        let m = self.store_all_mask();
        self.store_state(m);
    }

    /// Tail call the function for the guest address in "a" (an i32 operand).
    fn tail_to(&mut self, a: &str) {
        if !self.o.tail_calls {
            // bounded-stack mode: past the limit return the address (the
            // dispatcher continues there), else call it and return its result
            let p = self.cpu_ptr(abi::CPU_STACK);
            let s = self.tmp();
            self.l(&format!("{s} = load i32, ptr {p}, align 4"));
            let over = self.tmp();
            self.l(&format!("{over} = icmp sgt i32 {s}, {}", abi::STACK_LIMIT));
            let (unw, go) = (self.fresh("unw"), self.fresh("go"));
            self.l(&format!("br i1 {over}, label %{unw}, label %{go}"));
            self.label(&unw);
            self.l(&format!("ret i32 {a}"));
            self.label(&go);
            self.stack_adjust(self.cost as i32);
            let idx = self.tmp();
            self.l(&format!("{idx} = call i32 @lk(i32 {a})"));
            let fp = self.tmp();
            self.l(&format!("{fp} = inttoptr i32 {idx} to ptr"));
            let r = self.tmp();
            self.l(&format!("{r} = call i32 {fp}(i32 %cpu)"));
            self.stack_adjust(-(self.cost as i32));
            self.l(&format!("ret i32 {r}"));
            return;
        }
        let idx = self.tmp();
        self.l(&format!("{idx} = call i32 @lk(i32 {a})"));
        let fp = self.tmp();
        self.l(&format!("{fp} = inttoptr i32 {idx} to ptr"));
        let r = self.tmp();
        self.l(&format!("{r} = musttail call i32 {fp}(i32 %cpu)"));
        self.l(&format!("ret i32 {r}"));
    }
    /// cpu.stack += delta
    fn stack_adjust(&mut self, delta: i32) {
        let p = self.cpu_ptr(abi::CPU_STACK);
        let s = self.tmp();
        self.l(&format!("{s} = load i32, ptr {p}, align 4"));
        let n = self.tmp();
        self.l(&format!("{n} = add i32 {s}, {delta}"));
        self.l(&format!("store i32 {n}, ptr {p}, align 4"));
    }
    /// Bounded-stack mode's call of table index "idx": accounted in
    /// cpu.stack, past the limit through rt_yield on a fresh stack (CPU_HOP).
    fn bounded_call(&mut self, idx: &str) -> String {
        self.stack_adjust(self.cost as i32);
        let p = self.cpu_ptr(abi::CPU_STACK);
        let s = self.tmp();
        self.l(&format!("{s} = load i32, ptr {p}, align 4"));
        let over = self.tmp();
        self.l(&format!("{over} = icmp sgt i32 {s}, {}", abi::STACK_LIMIT));
        let (hop, dir, join) = (self.fresh("hop"), self.fresh("dir"), self.fresh("join"));
        self.l(&format!("br i1 {over}, label %{hop}, label %{dir}"));
        self.label(&hop);
        let h = self.tmp();
        self.l(&format!("{h} = add i32 {idx}, 1"));
        let hp = self.cpu_ptr(abi::CPU_HOP);
        self.l(&format!("store i32 {h}, ptr {hp}, align 4"));
        self.l("call void @rt_yield(i32 %cpu)");
        let rp = self.cpu_ptr(abi::CPU_HOP_RET);
        let r1 = self.tmp();
        self.l(&format!("{r1} = load i32, ptr {rp}, align 4"));
        self.l(&format!("br label %{join}"));
        self.label(&dir);
        let fp = self.tmp();
        self.l(&format!("{fp} = inttoptr i32 {idx} to ptr"));
        let r2 = self.tmp();
        self.l(&format!("{r2} = call i32 {fp}(i32 %cpu)"));
        self.l(&format!("br label %{join}"));
        self.label(&join);
        let r = self.tmp();
        self.l(&format!("{r} = phi i32 [ {r1}, %{hop} ], [ {r2}, %{dir} ]"));
        self.stack_adjust(-(self.cost as i32));
        r
    }
    fn exit_to_const(&mut self, a: u32) {
        self.store_all();
        self.tail_to(&(a as i32).to_string());
    }
    /// Branch target for guest address "a": its block, or a new exit stub.
    fn target(&mut self, a: u32, stubs: &mut Vec<u32>) -> String {
        if self.f.blocks.contains_key(&a) {
            Self::block_label(a)
        } else {
            stubs.push(a);
            format!("x{a:x}")
        }
    }

    fn emit(mut self, name: &str) -> (String, std::collections::HashMap<String, u32>) {
        let mut head = String::new();
        let _ = writeln!(head, "\ndefine i32 @{name}(i32 %cpu) {{\nentry:");
        head.push_str("  %cpup = inttoptr i32 %cpu to ptr\n");
        for r in 0..8 {
            let _ = writeln!(head, "  %r{r} = alloca i32, align 4");
        }
        for fl in ALL_FLAGS {
            let _ = writeln!(head, "  %f{} = alloca i32, align 4", fl as u8);
        }
        self.load_state(opt::ALL);
        let entry = self.f.entry;
        self.l(&format!("br label %{}", Self::block_label(entry)));
        let mut stubs = Vec::new();
        for b in self.f.blocks.values() {
            self.label(&Self::block_label(b.addr));
            for inst in &b.insts {
                self.inst(inst);
            }
            if b.back_edge {
                self.budget(b.guest_insns);
            }
            self.term(&b.term, &mut stubs);
        }
        stubs.sort();
        stubs.dedup();
        for a in stubs {
            self.label(&format!("x{a:x}"));
            self.exit_to_const(a);
        }
        head.push_str(&self.s);
        head.push_str("}\n");
        (head, self.cpu_tags)
    }

    fn budget(&mut self, n: u32) {
        let p = self.cpu_ptr(abi::CPU_BUDGET);
        let b = self.tmp();
        self.l(&format!("{b} = load i32, ptr {p}, align 4"));
        let nb = self.tmp();
        self.l(&format!("{nb} = sub i32 {b}, {n}"));
        self.l(&format!("store i32 {nb}, ptr {p}, align 4"));
        let neg = self.tmp();
        self.l(&format!("{neg} = icmp slt i32 {nb}, 0"));
        let (y, c) = (self.fresh("y"), self.fresh("c"));
        self.l(&format!("br i1 {neg}, label %{y}, label %{c}"));
        self.label(&y);
        self.l("call void @rt_yield(i32 %cpu)");
        self.l(&format!("br label %{c}"));
        self.label(&c);
    }

    fn term(&mut self, t: &Term, stubs: &mut Vec<u32>) {
        match t {
            Term::Jump(a) => {
                let l = self.target(*a, stubs);
                self.l(&format!("br label %{l}"));
            }
            Term::Branch(c, a, b) => {
                let x = self.tmp();
                self.l(&format!("{x} = icmp ne i32 {}, 0", v(*c)));
                let (la, lb) = (self.target(*a, stubs), self.target(*b, stubs));
                self.l(&format!("br i1 {x}, label %{la}, label %{lb}"));
            }
            Term::Switch(idx, targets) => {
                let d = self.fresh("sd");
                let mut cases = String::new();
                for (i, &a) in targets.iter().enumerate() {
                    let l = self.target(a, stubs);
                    let _ = write!(cases, " i32 {i}, label %{l}");
                }
                self.l(&format!("switch i32 {}, label %{d} [{cases} ]", v(*idx)));
                self.label(&d);
                self.l(&format!("ret i32 {}", abi::EXIT_UNIMPLEMENTED as i32));
            }
            Term::Call { target, ret } => {
                self.store_regs();
                if let CallTarget::Direct(a) = target {
                    if self.f.flag_entry_calls.contains(a) {
                        // the callee reads the flags we leave behind
                        let m = self.store_all_mask() & opt::ALL_FLAGS_MASK;
                        self.store_state(m);
                    }
                }
                let a = match target {
                    CallTarget::Direct(a) => (*a as i32).to_string(),
                    CallTarget::Indirect(x) => v(*x),
                };
                let idx = self.tmp();
                self.l(&format!("{idx} = call i32 @lk(i32 {a})"));
                let r = if self.o.tail_calls {
                    let fp = self.tmp();
                    self.l(&format!("{fp} = inttoptr i32 {idx} to ptr"));
                    let r = self.tmp();
                    self.l(&format!("{r} = call i32 {fp}(i32 %cpu)"));
                    r
                } else {
                    self.bounded_call(&idx)
                };
                let live = self.live_in.get(ret).copied().unwrap_or(opt::ALL);
                self.load_state(live);
                let ne = self.tmp();
                self.l(&format!("{ne} = icmp ne i32 {r}, {}", *ret as i32));
                let (out, cont) = (self.fresh("unw"), self.target(*ret, stubs));
                self.l(&format!("br i1 {ne}, label %{out}, label %{cont}"));
                // the callee did not return to us (longjmp, exception unwinding): propagate
                self.label(&out);
                self.l(&format!("ret i32 {r}"));
            }
            Term::Return(x) => {
                self.store_regs();
                if self.f.flag_return {
                    self.store_state(opt::ALL_FLAGS_MASK);
                }
                self.l(&format!("ret i32 {}", v(*x)));
            }
            Term::Exit(a) => self.exit_to_const(*a),
            Term::JumpInd(x) => {
                self.store_all();
                self.tail_to(&v(*x));
            }
        }
    }

    fn guest_ptr(&mut self, addr: V, off: u32) -> String {
        let a = self.tmp();
        let base = self.o.guest_base.wrapping_add(off);
        self.l(&format!("{a} = add i32 {}, {}", v(addr), base as i32));
        let p = self.tmp();
        self.l(&format!("{p} = inttoptr i32 {a} to ptr"));
        p
    }
    fn space_ptr(&mut self, space: Space, addr: V, off: u32) -> String {
        match space {
            Space::Guest => self.guest_ptr(addr, off),
            Space::Cpu => {
                if let Some(&c) = self.consts.get(&addr.0) {
                    return self.cpu_ptr(off.wrapping_add(c));
                }
                let a = self.tmp();
                self.l(&format!("{a} = getelementptr i8, ptr %cpup, i32 {}", v(addr)));
                let p = self.tmp();
                self.l(&format!("{p} = getelementptr i8, ptr {a}, i32 {off}"));
                // x87 slots at a TOP-relative index; any other dynamic offset may be anywhere
                self.cpu_tags.insert(p.clone(), if off == abi::FPU_ST { TAG_FPU_ST } else { TAG_CPU });
                p
            }
        }
    }
    fn zext_bool(&mut self, d: V, cond: &str) {
        self.l(&format!("{} = zext i1 {cond} to i32", v(d)));
    }

    fn bin(&mut self, d: V, op: BinOp, a: V, b: V, t: &str, bits: u32) {
        use BinOp::*;
        let (a, b) = (v(a), v(b));
        let simple = match op {
            Add => Some("add"),
            Sub => Some("sub"),
            Mul => Some("mul"),
            DivS => Some("sdiv"),
            DivU => Some("udiv"),
            RemS => Some("srem"),
            RemU => Some("urem"),
            And => Some("and"),
            Or => Some("or"),
            Xor => Some("xor"),
            _ => None,
        };
        if let Some(name) = simple {
            self.l(&format!("{} = {name} {t} {a}, {b}", v(d)));
            return;
        }
        let shift = match op {
            Shl => Some("shl"),
            ShrU => Some("lshr"),
            ShrS => Some("ashr"),
            _ => None,
        };
        if let Some(name) = shift {
            // wasm masks the count; LLVM would make an oversized shift poison
            let m = self.tmp();
            self.l(&format!("{m} = and {t} {b}, {}", bits - 1));
            self.l(&format!("{} = {name} {t} {a}, {m}", v(d)));
            return;
        }
        if matches!(op, Rotl | Rotr) {
            let fname = if op == Rotl { "fshl" } else { "fshr" };
            self.l(&format!("{} = call {t} @llvm.{fname}.{t}({t} {a}, {t} {a}, {t} {b})", v(d)));
            return;
        }
        let pred = match op {
            Eq => "eq",
            Ne => "ne",
            LtS => "slt",
            LtU => "ult",
            LeS => "sle",
            LeU => "ule",
            GtS => "sgt",
            GtU => "ugt",
            GeS => "sge",
            _ => "uge",
        };
        let c = self.tmp();
        self.l(&format!("{c} = icmp {pred} {t} {a}, {b}"));
        let dt = ty(self.f.ty(d));
        self.l(&format!("{} = zext i1 {c} to {dt}", v(d)));
    }

    fn inst(&mut self, inst: &Inst) {
        match inst {
            Inst::I32(d, c) => self.l(&format!("{} = add i32 0, {}", v(*d), *c as i32)),
            Inst::I64(d, c) => self.l(&format!("{} = add i64 0, {}", v(*d), *c as i64)),
            Inst::F64(d, c) => {
                let bits = c.to_bits();
                self.l(&format!("{} = select i1 true, double 0x{bits:016X}, double 0x{bits:016X}", v(*d)));
            }
            Inst::GetReg(d, r) => self.l(&format!("{} = load i32, ptr {}", v(*d), Self::reg_slot(*r))),
            Inst::SetReg(r, x) => self.l(&format!("store i32 {}, ptr {}", v(*x), Self::reg_slot(*r))),
            Inst::GetFlag(d, fl) => self.l(&format!("{} = load i32, ptr {}", v(*d), Self::flag_slot(*fl))),
            Inst::SetFlag(fl, x) => self.l(&format!("store i32 {}, ptr {}", v(*x), Self::flag_slot(*fl))),
            Inst::Bin(d, op, a, b) => self.bin(*d, *op, *a, *b, "i32", 32),
            Inst::Bin64(d, op, a, b) => self.bin(*d, *op, *a, *b, "i64", 64),
            Inst::Un(d, op, a) => {
                let (d, a) = (v(*d), v(*a));
                match op {
                    UnOp::Clz => self.l(&format!("{d} = call i32 @llvm.ctlz.i32(i32 {a}, i1 false)")),
                    UnOp::Ctz => self.l(&format!("{d} = call i32 @llvm.cttz.i32(i32 {a}, i1 false)")),
                    UnOp::Popcnt => self.l(&format!("{d} = call i32 @llvm.ctpop.i32(i32 {a})")),
                    UnOp::Eqz => {
                        let c = self.tmp();
                        self.l(&format!("{c} = icmp eq i32 {a}, 0"));
                        self.l(&format!("{d} = zext i1 {c} to i32"));
                    }
                    UnOp::Ext8S | UnOp::Ext16S => {
                        let n = if *op == UnOp::Ext8S { 8 } else { 16 };
                        let t = self.tmp();
                        self.l(&format!("{t} = trunc i32 {a} to i{n}"));
                        self.l(&format!("{d} = sext i{n} {t} to i32"));
                    }
                }
            }
            Inst::Cvt(d, op, a) => {
                let (d, a) = (v(*d), v(*a));
                match op {
                    CvtOp::ExtendU => self.l(&format!("{d} = zext i32 {a} to i64")),
                    CvtOp::ExtendS => self.l(&format!("{d} = sext i32 {a} to i64")),
                    CvtOp::Wrap => self.l(&format!("{d} = trunc i64 {a} to i32")),
                    CvtOp::F64FromI32S => self.l(&format!("{d} = sitofp i32 {a} to double")),
                    CvtOp::F64FromI64S => self.l(&format!("{d} = sitofp i64 {a} to double")),
                    CvtOp::I64TruncF64S => self.l(&format!("{d} = call i64 @llvm.fptosi.sat.i64.f64(double {a})")),
                    CvtOp::F64Bits => self.l(&format!("{d} = bitcast double {a} to i64")),
                    CvtOp::BitsF64 => self.l(&format!("{d} = bitcast i64 {a} to double")),
                    CvtOp::RoundF32 => {
                        let t = self.tmp();
                        self.l(&format!("{t} = fptrunc double {a} to float"));
                        self.l(&format!("{d} = fpext float {t} to double"));
                    }
                }
            }
            Inst::FBin(d, op, a, b) => {
                let (d, a, b) = (v(*d), v(*a), v(*b));
                match op {
                    FBinOp::Add => self.l(&format!("{d} = fadd double {a}, {b}")),
                    FBinOp::Sub => self.l(&format!("{d} = fsub double {a}, {b}")),
                    FBinOp::Mul => self.l(&format!("{d} = fmul double {a}, {b}")),
                    FBinOp::Div => self.l(&format!("{d} = fdiv double {a}, {b}")),
                    FBinOp::Min => self.l(&format!("{d} = call double @llvm.minimum.f64(double {a}, double {b})")),
                    FBinOp::Max => self.l(&format!("{d} = call double @llvm.maximum.f64(double {a}, double {b})")),
                }
            }
            Inst::FUn(d, op, a) => {
                let (d, a) = (v(*d), v(*a));
                let name = match op {
                    FUnOp::Neg => {
                        self.l(&format!("{d} = fneg double {a}"));
                        return;
                    }
                    FUnOp::Abs => "fabs",
                    FUnOp::Sqrt => "sqrt",
                    FUnOp::Nearest => "roundeven",
                    FUnOp::Floor => "floor",
                    FUnOp::Ceil => "ceil",
                    FUnOp::Trunc => "trunc",
                };
                self.l(&format!("{d} = call double @llvm.{name}.f64(double {a})"));
            }
            Inst::FCmp(d, op, a, b) => {
                let pred = match op {
                    FCmpOp::Eq => "oeq",
                    FCmpOp::Lt => "olt",
                    FCmpOp::Gt => "ogt",
                    FCmpOp::Le => "ole",
                    FCmpOp::Ge => "oge",
                    FCmpOp::Ne => "une",
                    FCmpOp::Ord => "ord",
                };
                let c = self.tmp();
                self.l(&format!("{c} = fcmp {pred} double {}, {}", v(*a), v(*b)));
                self.zext_bool(*d, &c);
            }
            Inst::Select(d, t, c, a, b) => {
                let x = self.tmp();
                self.l(&format!("{x} = icmp ne i32 {}, 0", v(*c)));
                let t = ty(*t);
                self.l(&format!("{} = select i1 {x}, {t} {}, {t} {}", v(*d), v(*a), v(*b)));
            }
            Inst::Load(d, mt, space, addr, off) => {
                let p = self.space_ptr(*space, *addr, *off);
                let d = v(*d);
                match mt {
                    MemTy::U8 | MemTy::S8 | MemTy::U16 | MemTy::S16 => {
                        let n = if matches!(mt, MemTy::U8 | MemTy::S8) { 8 } else { 16 };
                        let ext = if matches!(mt, MemTy::S8 | MemTy::S16) { "sext" } else { "zext" };
                        let t = self.tmp();
                        self.l(&format!("{t} = load i{n}, ptr {p}, align 1"));
                        self.l(&format!("{d} = {ext} i{n} {t} to i32"));
                    }
                    MemTy::I32 => self.l(&format!("{d} = load i32, ptr {p}, align 1")),
                    MemTy::I64 => self.l(&format!("{d} = load i64, ptr {p}, align 1")),
                    MemTy::F32 => {
                        let t = self.tmp();
                        self.l(&format!("{t} = load float, ptr {p}, align 1"));
                        self.l(&format!("{d} = fpext float {t} to double"));
                    }
                    MemTy::F64 => self.l(&format!("{d} = load double, ptr {p}, align 1")),
                    MemTy::V128 => self.l(&format!("{d} = load <2 x i64>, ptr {p}, align 1")),
                }
            }
            Inst::Store(mt, space, addr, off, val) => {
                let p = self.space_ptr(*space, *addr, *off);
                let x = v(*val);
                match mt {
                    MemTy::U8 | MemTy::S8 | MemTy::U16 | MemTy::S16 => {
                        let n = if matches!(mt, MemTy::U8 | MemTy::S8) { 8 } else { 16 };
                        let t = self.tmp();
                        self.l(&format!("{t} = trunc i32 {x} to i{n}"));
                        self.l(&format!("store i{n} {t}, ptr {p}, align 1"));
                    }
                    MemTy::I32 => self.l(&format!("store i32 {x}, ptr {p}, align 1")),
                    MemTy::I64 => self.l(&format!("store i64 {x}, ptr {p}, align 1")),
                    MemTy::F32 => {
                        let t = self.tmp();
                        self.l(&format!("{t} = fptrunc double {x} to float"));
                        self.l(&format!("store float {t}, ptr {p}, align 1"));
                    }
                    MemTy::F64 => self.l(&format!("store double {x}, ptr {p}, align 1")),
                    MemTy::V128 => self.l(&format!("store <2 x i64> {x}, ptr {p}, align 1")),
                }
            }
            Inst::VConst(d, bytes) => {
                let lo = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as i64;
                let hi = u64::from_le_bytes(bytes[8..].try_into().unwrap()) as i64;
                self.l(&format!("{} = or <2 x i64> <i64 {lo}, i64 {hi}>, zeroinitializer", v(*d)));
            }
            Inst::VBin(d, op, a, b) => self.vbin(*d, *op, *a, *b),
            Inst::VUn(d, op, a) => self.vun(*d, *op, *a),
            Inst::VSplat(d, lane, s) => {
                let sc = self.lane_scalar(*lane, &v(*s));
                let (t, e) = (vty(*lane), elem(*lane));
                let ins = self.tmp();
                self.l(&format!("{ins} = insertelement {t} poison, {e} {sc}, i32 0"));
                let sp = self.tmp();
                self.l(&format!("{sp} = shufflevector {t} {ins}, {t} poison, <{} x i32> zeroinitializer", lane.count()));
                self.l(&format!("{} = bitcast {t} {sp} to <2 x i64>", v(*d)));
            }
            Inst::VExtract(d, lane, i, x) => {
                let a = self.as_lanes(*lane, &v(*x));
                let e = self.tmp();
                self.l(&format!("{e} = extractelement {} {a}, i32 {i}", vty(*lane)));
                let d = v(*d);
                match lane {
                    Lane::I8 | Lane::I16 => self.l(&format!("{d} = zext {} {e} to i32", elem(*lane))),
                    Lane::F32 => self.l(&format!("{d} = fpext float {e} to double")),
                    _ => self.l(&format!("{d} = bitcast {} {e} to {}", elem(*lane), elem(*lane))),
                }
            }
            Inst::VReplace(d, lane, i, x, s) => {
                let a = self.as_lanes(*lane, &v(*x));
                let sc = self.lane_scalar(*lane, &v(*s));
                let r = self.tmp();
                self.l(&format!("{r} = insertelement {} {a}, {} {sc}, i32 {i}", vty(*lane), elem(*lane)));
                self.l(&format!("{} = bitcast {} {r} to <2 x i64>", v(*d), vty(*lane)));
            }
            Inst::VShuffle(d, lanes, a, b) => {
                let (x, y) = (self.as_lanes(Lane::I8, &v(*a)), self.as_lanes(Lane::I8, &v(*b)));
                let m: Vec<u32> = lanes.iter().map(|&l| l as u32).collect();
                let r = self.tmp();
                self.l(&format!("{r} = shufflevector <16 x i8> {x}, <16 x i8> {y}, <16 x i32> {}", mask(&m)));
                self.l(&format!("{} = bitcast <16 x i8> {r} to <2 x i64>", v(*d)));
            }
            Inst::VShift(d, op, lane, x, c) => {
                // the count is taken modulo the lane width (WebAssembly semantics)
                let a = self.as_lanes(*lane, &v(*x));
                let bits = lane.bits();
                let m = self.tmp();
                self.l(&format!("{m} = and i32 {}, {}", v(*c), bits - 1));
                let e = elem(*lane);
                let cnt = if bits == 32 {
                    m
                } else {
                    let t = self.tmp();
                    let ext = if bits == 64 { "zext" } else { "trunc" };
                    self.l(&format!("{t} = {ext} i32 {m} to {e}"));
                    t
                };
                let t = vty(*lane);
                let ins = self.tmp();
                self.l(&format!("{ins} = insertelement {t} poison, {e} {cnt}, i32 0"));
                let sp = self.tmp();
                self.l(&format!("{sp} = shufflevector {t} {ins}, {t} poison, <{} x i32> zeroinitializer", lane.count()));
                let name = match op {
                    VShiftOp::Shl => "shl",
                    VShiftOp::ShrU => "lshr",
                    VShiftOp::ShrS => "ashr",
                };
                let r = self.tmp();
                self.l(&format!("{r} = {name} {t} {a}, {sp}"));
                self.l(&format!("{} = bitcast {t} {r} to <2 x i64>", v(*d)));
            }
            Inst::VBitmask(d, x) => {
                let a = self.as_lanes(Lane::I8, &v(*x));
                let c = self.tmp();
                self.l(&format!("{c} = icmp slt <16 x i8> {a}, zeroinitializer"));
                let bm = self.tmp();
                self.l(&format!("{bm} = bitcast <16 x i1> {c} to i16"));
                self.l(&format!("{} = zext i16 {bm} to i32", v(*d)));
            }
            Inst::Helper(d, id, a, b) => {
                self.store_state(opt::ALL_REGS);
                let r = self.tmp();
                self.l(&format!("{r} = call i32 @rt_helper(i32 %cpu, i32 {id}, i32 {}, i32 {})", v(*a), v(*b)));
                if let Some(d) = d {
                    self.l(&format!("{} = add i32 {r}, 0", v(*d)));
                }
                self.load_state(opt::ALL_REGS);
            }
            Inst::Guard(c, id, addr) => {
                let x = self.tmp();
                self.l(&format!("{x} = icmp ne i32 {}, 0", v(*c)));
                let (g, k) = (self.fresh("g"), self.fresh("k"));
                self.l(&format!("br i1 {x}, label %{g}, label %{k}"));
                self.label(&g);
                self.store_state(opt::ALL);
                let r = self.tmp();
                self.l(&format!("{r} = call i32 @rt_helper(i32 %cpu, i32 {id}, i32 {}, i32 0)", *addr as i32));
                self.tail_to(&r);
                self.label(&k);
            }
            Inst::StrOp { kind, width, rep, fs_src } => self.strop(*kind, *width, *rep, *fs_src),
            Inst::Smc { start, end, next } => self.smc(*start, *end, *next),
        }
    }

    /// The value "x" (a <2 x i64>) viewed as the lane shape "l".
    fn as_lanes(&mut self, l: Lane, x: &str) -> String {
        if l == Lane::I64 {
            return x.to_string();
        }
        let t = self.tmp();
        self.l(&format!("{t} = bitcast <2 x i64> {x} to {}", vty(l)));
        t
    }
    /// A scalar IR value converted to one lane element.
    fn lane_scalar(&mut self, l: Lane, s: &str) -> String {
        match l {
            Lane::I8 | Lane::I16 => {
                let t = self.tmp();
                self.l(&format!("{t} = trunc i32 {s} to {}", elem(l)));
                t
            }
            Lane::F32 => {
                let t = self.tmp();
                self.l(&format!("{t} = fptrunc double {s} to float"));
                t
            }
            _ => s.to_string(),
        }
    }
    fn ret_lanes(&mut self, d: V, l: Lane, r: &str) {
        self.l(&format!("{} = bitcast {} {r} to <2 x i64>", v(d), vty(l)));
    }
    /// vector result of an intrinsic "name" applied to (a, b) of shape l
    fn vcall2(&mut self, d: V, l: Lane, name: &str, a: V, b: V) {
        let (x, y) = (self.as_lanes(l, &v(a)), self.as_lanes(l, &v(b)));
        let t = vty(l);
        let r = self.tmp();
        self.l(&format!("{r} = call {t} @llvm.{name}.v{}{}({t} {x}, {t} {y})", l.count(), elem(l).replace("float", "f32").replace("double", "f64")));
        self.ret_lanes(d, l, &r);
    }
    /// clamp lanes of shape "wide" (I16/I32) to [lo, hi] and truncate: a ++ b
    fn narrow(&mut self, d: V, wide: Lane, signed: bool, a: V, b: V) {
        let (x, y) = (self.as_lanes(wide, &v(a)), self.as_lanes(wide, &v(b)));
        let n = wide.count() as u32;
        let (we, ne, lo, hi) = match (wide, signed) {
            (Lane::I16, true) => ("i16", "i8", -128i64, 127i64),
            (Lane::I16, false) => ("i16", "i8", 0, 255),
            (_, true) => ("i32", "i16", -32768, 32767),
            (_, false) => ("i32", "i16", 0, 65535),
        };
        let cat = self.tmp();
        let idx: Vec<u32> = (0..2 * n).collect();
        self.l(&format!("{cat} = shufflevector <{n} x {we}> {x}, <{n} x {we}> {y}, <{} x i32> {}", 2 * n, mask(&idx)));
        let w2 = format!("<{} x {we}>", 2 * n);
        let splat = |c: i64| format!("<{}>", (0..2 * n).map(|_| format!("{we} {c}")).collect::<Vec<_>>().join(", "));
        let mx = self.tmp();
        self.l(&format!("{mx} = call {w2} @llvm.smax.v{}{we}({w2} {cat}, {w2} {})", 2 * n, splat(lo)));
        let mn = self.tmp();
        self.l(&format!("{mn} = call {w2} @llvm.smin.v{}{we}({w2} {mx}, {w2} {})", 2 * n, splat(hi)));
        let tr = self.tmp();
        self.l(&format!("{tr} = trunc {w2} {mn} to <{} x {ne}>", 2 * n));
        self.l(&format!("{} = bitcast <{} x {ne}> {tr} to <2 x i64>", v(d), 2 * n));
    }
    /// i32x4 products of the low or high i16 halves of a and b
    fn extmul(&mut self, d: V, high: bool, signed: bool, a: V, b: V) {
        let (x, y) = (self.as_lanes(Lane::I16, &v(a)), self.as_lanes(Lane::I16, &v(b)));
        let idx: Vec<u32> = if high { vec![4, 5, 6, 7] } else { vec![0, 1, 2, 3] };
        let ext = if signed { "sext" } else { "zext" };
        let mut halves = Vec::new();
        for s in [x, y] {
            let h = self.tmp();
            self.l(&format!("{h} = shufflevector <8 x i16> {s}, <8 x i16> poison, <4 x i32> {}", mask(&idx)));
            let e = self.tmp();
            self.l(&format!("{e} = {ext} <4 x i16> {h} to <4 x i32>"));
            halves.push(e);
        }
        let r = self.tmp();
        self.l(&format!("{r} = mul <4 x i32> {}, {}", halves[0], halves[1]));
        self.ret_lanes(d, Lane::I32, &r);
    }
    fn vbin(&mut self, d: V, op: VOp, a: V, b: V) {
        use VOp::*;
        let simple = |l: Lane, int: &'static str, fl: &'static str| (l, if is_float(l) { fl } else { int });
        let arith = match op {
            And => Some((Lane::I64, "and")),
            Or => Some((Lane::I64, "or")),
            Xor => Some((Lane::I64, "xor")),
            Add(l) => Some(simple(l, "add", "fadd")),
            Sub(l) => Some(simple(l, "sub", "fsub")),
            Mul(l) => Some(simple(l, "mul", "fmul")),
            Div(l) => Some((l, "fdiv")),
            _ => None,
        };
        if let Some((l, name)) = arith {
            let (x, y) = (self.as_lanes(l, &v(a)), self.as_lanes(l, &v(b)));
            let r = self.tmp();
            self.l(&format!("{r} = {name} {} {x}, {y}", vty(l)));
            return self.ret_lanes(d, l, &r);
        }
        let cmp = match op {
            Eq(l) => Some((l, if is_float(l) { "fcmp oeq" } else { "icmp eq" })),
            Ne(l) => Some((l, if is_float(l) { "fcmp une" } else { "icmp ne" })),
            GtS(l) => Some((l, "icmp sgt")),
            Lt(l) => Some((l, "fcmp olt")),
            Le(l) => Some((l, "fcmp ole")),
            _ => None,
        };
        if let Some((l, pred)) = cmp {
            let (x, y) = (self.as_lanes(l, &v(a)), self.as_lanes(l, &v(b)));
            let c = self.tmp();
            self.l(&format!("{c} = {pred} {} {x}, {y}", vty(l)));
            let n = l.count();
            let ie = match l {
                Lane::F32 => "i32",
                Lane::F64 => "i64",
                _ => elem(l),
            };
            let r = self.tmp();
            self.l(&format!("{r} = sext <{n} x i1> {c} to <{n} x {ie}>"));
            self.l(&format!("{} = bitcast <{n} x {ie}> {r} to <2 x i64>", v(d)));
            return;
        }
        match op {
            AndNot => {
                let n = self.tmp();
                self.l(&format!("{n} = xor <2 x i64> {}, <i64 -1, i64 -1>", v(b)));
                self.l(&format!("{} = and <2 x i64> {}, {n}", v(d), v(a)));
            }
            AddSatS(l) => self.vcall2(d, l, "sadd.sat", a, b),
            AddSatU(l) => self.vcall2(d, l, "uadd.sat", a, b),
            SubSatS(l) => self.vcall2(d, l, "ssub.sat", a, b),
            SubSatU(l) => self.vcall2(d, l, "usub.sat", a, b),
            MinS(l) => self.vcall2(d, l, "smin", a, b),
            MinU(l) => self.vcall2(d, l, "umin", a, b),
            MaxS(l) => self.vcall2(d, l, "smax", a, b),
            MaxU(l) => self.vcall2(d, l, "umax", a, b),
            AvgrU(l) => {
                // (a + b + 1) >> 1 in twice the width
                let (x, y) = (self.as_lanes(l, &v(a)), self.as_lanes(l, &v(b)));
                let n = l.count();
                let (e, w) = if l == Lane::I8 { ("i8", "i16") } else { ("i16", "i32") };
                let (xe, ye) = (self.tmp(), self.tmp());
                self.l(&format!("{xe} = zext <{n} x {e}> {x} to <{n} x {w}>"));
                self.l(&format!("{ye} = zext <{n} x {e}> {y} to <{n} x {w}>"));
                let s = self.tmp();
                self.l(&format!("{s} = add <{n} x {w}> {xe}, {ye}"));
                let ones = format!("<{}>", (0..n).map(|_| format!("{w} 1")).collect::<Vec<_>>().join(", "));
                let s1 = self.tmp();
                self.l(&format!("{s1} = add <{n} x {w}> {s}, {ones}"));
                let h = self.tmp();
                self.l(&format!("{h} = lshr <{n} x {w}> {s1}, {ones}"));
                let t = self.tmp();
                self.l(&format!("{t} = trunc <{n} x {w}> {h} to <{n} x {e}>"));
                self.ret_lanes(d, l, &t);
            }
            PMin(l) | PMax(l) => {
                // pmin(a, b) = b < a ? b : a;  pmax(a, b) = a < b ? b : a
                let (x, y) = (self.as_lanes(l, &v(a)), self.as_lanes(l, &v(b)));
                let t = vty(l);
                let c = self.tmp();
                if matches!(op, PMin(_)) {
                    self.l(&format!("{c} = fcmp olt {t} {y}, {x}"));
                } else {
                    self.l(&format!("{c} = fcmp olt {t} {x}, {y}"));
                }
                let r = self.tmp();
                self.l(&format!("{r} = select <{} x i1> {c}, {t} {y}, {t} {x}", l.count()));
                self.ret_lanes(d, l, &r);
            }
            NarrowS(l) => self.narrow(d, l, true, a, b),
            NarrowU(l) => self.narrow(d, l, false, a, b),
            ExtMulLowS => self.extmul(d, false, true, a, b),
            ExtMulHighS => self.extmul(d, true, true, a, b),
            ExtMulLowU => self.extmul(d, false, false, a, b),
            ExtMulHighU => self.extmul(d, true, false, a, b),
            DotI16 => {
                let (x, y) = (self.as_lanes(Lane::I16, &v(a)), self.as_lanes(Lane::I16, &v(b)));
                let (xe, ye) = (self.tmp(), self.tmp());
                self.l(&format!("{xe} = sext <8 x i16> {x} to <8 x i32>"));
                self.l(&format!("{ye} = sext <8 x i16> {y} to <8 x i32>"));
                let p = self.tmp();
                self.l(&format!("{p} = mul <8 x i32> {xe}, {ye}"));
                let (ev, od) = (self.tmp(), self.tmp());
                self.l(&format!("{ev} = shufflevector <8 x i32> {p}, <8 x i32> poison, <4 x i32> {}", mask(&[0, 2, 4, 6])));
                self.l(&format!("{od} = shufflevector <8 x i32> {p}, <8 x i32> poison, <4 x i32> {}", mask(&[1, 3, 5, 7])));
                let r = self.tmp();
                self.l(&format!("{r} = add <4 x i32> {ev}, {od}"));
                self.ret_lanes(d, Lane::I32, &r);
            }
            _ => unreachable!("vector op {op:?}"),
        }
    }
    fn vun(&mut self, d: V, op: VUnOp, a: V) {
        match op {
            VUnOp::Sqrt(l) => {
                let x = self.as_lanes(l, &v(a));
                let t = vty(l);
                let r = self.tmp();
                let suffix = if l == Lane::F64 { "v2f64" } else { "v4f32" };
                self.l(&format!("{r} = call {t} @llvm.sqrt.{suffix}({t} {x})"));
                self.ret_lanes(d, l, &r);
            }
            VUnOp::ConvertI32ToF32 => {
                let x = self.as_lanes(Lane::I32, &v(a));
                let r = self.tmp();
                self.l(&format!("{r} = sitofp <4 x i32> {x} to <4 x float>"));
                self.ret_lanes(d, Lane::F32, &r);
            }
            VUnOp::ConvertLowI32ToF64 => {
                let x = self.as_lanes(Lane::I32, &v(a));
                let lo = self.tmp();
                self.l(&format!("{lo} = shufflevector <4 x i32> {x}, <4 x i32> poison, <2 x i32> {}", mask(&[0, 1])));
                let r = self.tmp();
                self.l(&format!("{r} = sitofp <2 x i32> {lo} to <2 x double>"));
                self.ret_lanes(d, Lane::F64, &r);
            }
            VUnOp::PromoteLowF32 => {
                let x = self.as_lanes(Lane::F32, &v(a));
                let lo = self.tmp();
                self.l(&format!("{lo} = shufflevector <4 x float> {x}, <4 x float> poison, <2 x i32> {}", mask(&[0, 1])));
                let r = self.tmp();
                self.l(&format!("{r} = fpext <2 x float> {lo} to <2 x double>"));
                self.ret_lanes(d, Lane::F64, &r);
            }
            VUnOp::DemoteF64Zero => {
                let x = self.as_lanes(Lane::F64, &v(a));
                let t = self.tmp();
                self.l(&format!("{t} = fptrunc <2 x double> {x} to <2 x float>"));
                let r = self.tmp();
                self.l(&format!("{r} = shufflevector <2 x float> {t}, <2 x float> zeroinitializer, <4 x i32> {}", mask(&[0, 1, 2, 3])));
                self.ret_lanes(d, Lane::F32, &r);
            }
            VUnOp::TruncSatF32ToI32 => {
                let x = self.as_lanes(Lane::F32, &v(a));
                let r = self.tmp();
                self.l(&format!("{r} = call <4 x i32> @llvm.fptosi.sat.v4i32.v4f32(<4 x float> {x})"));
                self.ret_lanes(d, Lane::I32, &r);
            }
            VUnOp::TruncSatF64ToI32Zero => {
                let x = self.as_lanes(Lane::F64, &v(a));
                let t = self.tmp();
                self.l(&format!("{t} = call <2 x i32> @llvm.fptosi.sat.v2i32.v2f64(<2 x double> {x})"));
                let r = self.tmp();
                self.l(&format!("{r} = shufflevector <2 x i32> {t}, <2 x i32> zeroinitializer, <4 x i32> {}", mask(&[0, 1, 2, 3])));
                self.ret_lanes(d, Lane::I32, &r);
            }
        }
    }

    fn smc(&mut self, start: V, end: Option<V>, next: u32) {
        let bitmap = self.o.smc_bitmap.unwrap_or(0);
        let (leave, cont) = (self.fresh("smcl"), self.fresh("smck"));
        let r = self.tmp();
        match end {
            None => {
                let pg = self.tmp();
                self.l(&format!("{pg} = lshr i32 {}, 12", v(start)));
                let pa = self.tmp();
                self.l(&format!("{pa} = add i32 {pg}, {}", bitmap as i32));
                let p = self.tmp();
                self.l(&format!("{p} = inttoptr i32 {pa} to ptr"));
                let b = self.tmp();
                self.l(&format!("{b} = load i8, ptr {p}, align 1"));
                let nz = self.tmp();
                self.l(&format!("{nz} = icmp ne i8 {b}, 0"));
                let chk = self.fresh("smcc");
                self.l(&format!("br i1 {nz}, label %{chk}, label %{cont}"));
                self.label(&chk);
                self.l(&format!("{r} = call i32 @rt_helper(i32 %cpu, i32 {}, i32 {}, i32 0)", abi::helper::SMC, v(start)));
            }
            Some(e) => {
                self.l(&format!("{r} = call i32 @rt_helper(i32 %cpu, i32 {}, i32 {}, i32 {})", abi::helper::SMC, v(start), v(e)));
            }
        }
        let hit = self.tmp();
        self.l(&format!("{hit} = icmp ne i32 {r}, 0"));
        self.l(&format!("br i1 {hit}, label %{leave}, label %{cont}"));
        self.label(&leave);
        self.store_state(opt::ALL);
        self.tail_to(&(next as i32).to_string());
        self.label(&cont);
    }

    fn ld_reg(&mut self, r: u8) -> String {
        let x = self.tmp();
        self.l(&format!("{x} = load i32, ptr {}", Self::reg_slot(r)));
        x
    }
    fn st_reg(&mut self, r: u8, val: &str) {
        self.l(&format!("store i32 {val}, ptr {}", Self::reg_slot(r)));
    }
    /// zero-extended load of w bytes at guest address "a" (+ "extra")
    fn mem_load_w(&mut self, w: u8, a: &str) -> String {
        let pa = self.tmp();
        self.l(&format!("{pa} = add i32 {a}, {}", self.o.guest_base as i32));
        let p = self.tmp();
        self.l(&format!("{p} = inttoptr i32 {pa} to ptr"));
        let x = self.tmp();
        if w == 4 {
            self.l(&format!("{x} = load i32, ptr {p}, align 1"));
            return x;
        }
        let n = w as u32 * 8;
        self.l(&format!("{x} = load i{n}, ptr {p}, align 1"));
        let z = self.tmp();
        self.l(&format!("{z} = zext i{n} {x} to i32"));
        z
    }
    fn mem_store_w(&mut self, w: u8, a: &str, val: &str) {
        let pa = self.tmp();
        self.l(&format!("{pa} = add i32 {a}, {}", self.o.guest_base as i32));
        let p = self.tmp();
        self.l(&format!("{p} = inttoptr i32 {pa} to ptr"));
        if w == 4 {
            self.l(&format!("store i32 {val}, ptr {p}, align 1"));
            return;
        }
        let n = w as u32 * 8;
        let t = self.tmp();
        self.l(&format!("{t} = trunc i32 {val} to i{n}"));
        self.l(&format!("store i{n} {t}, ptr {p}, align 1"));
    }

    fn strop(&mut self, kind: StrKind, w: u8, rep: Rep, fs_src: bool) {
        let (esi, edi, ecx, eax) = (6u8, 7u8, 1u8, 0u8);
        let dfv = self.tmp();
        self.l(&format!("{dfv} = load i32, ptr {}", Self::flag_slot(Flag::DF)));
        let dfb = self.tmp();
        self.l(&format!("{dfb} = icmp ne i32 {dfv}, 0"));
        let delta = self.tmp();
        self.l(&format!("{delta} = select i1 {dfb}, i32 {}, i32 {}", -(w as i32), w));
        let fsb = if fs_src {
            let p = self.cpu_ptr(abi::CPU_FS_BASE);
            let x = self.tmp();
            self.l(&format!("{x} = load i32, ptr {p}, align 4"));
            x
        } else {
            "0".to_string()
        };
        let looped = rep != Rep::None;
        let cmp = matches!(kind, StrKind::Scas | StrKind::Cmps);
        let base = self.o.guest_base as i32;

        if looped && matches!(kind, StrKind::Movs | StrKind::Stos) && !fs_src {
            let c = self.ld_reg(ecx);
            let cnt = self.tmp();
            self.l(&format!("{cnt} = shl i32 {c}, {}", w.trailing_zeros()));
            let df0 = self.tmp();
            self.l(&format!("{df0} = icmp eq i32 {dfv}, 0"));
            let ok = self.tmp();
            match kind {
                StrKind::Movs => {
                    let (di, si) = (self.ld_reg(edi), self.ld_reg(esi));
                    let diff = self.tmp();
                    self.l(&format!("{diff} = sub i32 {di}, {si}"));
                    self.l(&format!("{ok} = icmp uge i32 {diff}, {cnt}"));
                }
                _ => {
                    let mk: u32 = match w {
                        1 => 0xFF,
                        2 => 0xFFFF,
                        _ => 0xFFFF_FFFF,
                    };
                    let ax = self.ld_reg(eax);
                    let lhs = self.tmp();
                    self.l(&format!("{lhs} = and i32 {ax}, {}", mk as i32));
                    let lo = self.tmp();
                    self.l(&format!("{lo} = and i32 {ax}, 255"));
                    let rep4 = self.tmp();
                    self.l(&format!("{rep4} = mul i32 {lo}, 16843009"));
                    let rhs = self.tmp();
                    self.l(&format!("{rhs} = and i32 {rep4}, {}", mk as i32));
                    self.l(&format!("{ok} = icmp eq i32 {lhs}, {rhs}"));
                }
            }
            let both = self.tmp();
            self.l(&format!("{both} = and i1 {df0}, {ok}"));
            let (fast, slow) = (self.fresh("sfast"), self.fresh("sslow"));
            self.l(&format!("br i1 {both}, label %{fast}, label %{slow}"));
            self.label(&fast);
            let di = self.ld_reg(edi);
            let dpa = self.tmp();
            self.l(&format!("{dpa} = add i32 {di}, {base}"));
            let dp = self.tmp();
            self.l(&format!("{dp} = inttoptr i32 {dpa} to ptr"));
            match kind {
                StrKind::Movs => {
                    let si = self.ld_reg(esi);
                    let spa = self.tmp();
                    self.l(&format!("{spa} = add i32 {si}, {base}"));
                    let sp = self.tmp();
                    self.l(&format!("{sp} = inttoptr i32 {spa} to ptr"));
                    self.l(&format!("call void @llvm.memmove.p0.p0.i32(ptr {dp}, ptr {sp}, i32 {cnt}, i1 false)"));
                    let ns = self.tmp();
                    self.l(&format!("{ns} = add i32 {si}, {cnt}"));
                    self.st_reg(esi, &ns);
                }
                _ => {
                    let ax = self.ld_reg(eax);
                    let b8 = self.tmp();
                    self.l(&format!("{b8} = trunc i32 {ax} to i8"));
                    self.l(&format!("call void @llvm.memset.p0.i32(ptr {dp}, i8 {b8}, i32 {cnt}, i1 false)"));
                }
            }
            let nd = self.tmp();
            self.l(&format!("{nd} = add i32 {di}, {cnt}"));
            self.st_reg(edi, &nd);
            self.st_reg(ecx, "0");
            self.l(&format!("br label %{slow}"));
            self.label(&slow);
        }

        let (head, body, done) = (self.fresh("sh"), self.fresh("sb"), self.fresh("sd"));
        self.l(&format!("br label %{head}"));
        self.label(&head);
        if looped {
            let c = self.ld_reg(ecx);
            let z = self.tmp();
            self.l(&format!("{z} = icmp eq i32 {c}, 0"));
            self.l(&format!("br i1 {z}, label %{done}, label %{body}"));
        } else {
            self.l(&format!("br label %{body}"));
        }
        self.label(&body);
        let mut va = String::new();
        let mut vb = String::new();
        match kind {
            StrKind::Movs => {
                let si = self.ld_reg(esi);
                let sa = self.tmp();
                self.l(&format!("{sa} = add i32 {si}, {fsb}"));
                let x = self.mem_load_w(w, &sa);
                let di = self.ld_reg(edi);
                self.mem_store_w(w, &di, &x);
            }
            StrKind::Stos => {
                let di = self.ld_reg(edi);
                let ax = self.ld_reg(eax);
                self.mem_store_w(w, &di, &ax);
            }
            StrKind::Lods => {
                let si = self.ld_reg(esi);
                let sa = self.tmp();
                self.l(&format!("{sa} = add i32 {si}, {fsb}"));
                let x = self.mem_load_w(w, &sa);
                if w == 4 {
                    self.st_reg(eax, &x);
                } else {
                    let keep: i32 = if w == 1 { !0xFF } else { !0xFFFF };
                    let ax = self.ld_reg(eax);
                    let k = self.tmp();
                    self.l(&format!("{k} = and i32 {ax}, {keep}"));
                    let m = self.tmp();
                    self.l(&format!("{m} = or i32 {k}, {x}"));
                    self.st_reg(eax, &m);
                }
            }
            StrKind::Scas => {
                let mk: i32 = match w {
                    1 => 0xFF,
                    2 => 0xFFFF,
                    _ => -1,
                };
                let ax = self.ld_reg(eax);
                va = self.tmp();
                self.l(&format!("{va} = and i32 {ax}, {mk}"));
                let di = self.ld_reg(edi);
                vb = self.mem_load_w(w, &di);
            }
            StrKind::Cmps => {
                let si = self.ld_reg(esi);
                let sa = self.tmp();
                self.l(&format!("{sa} = add i32 {si}, {fsb}"));
                va = self.mem_load_w(w, &sa);
                let di = self.ld_reg(edi);
                vb = self.mem_load_w(w, &di);
            }
        }
        if matches!(kind, StrKind::Movs | StrKind::Lods | StrKind::Cmps) {
            let si = self.ld_reg(esi);
            let n = self.tmp();
            self.l(&format!("{n} = add i32 {si}, {delta}"));
            self.st_reg(esi, &n);
        }
        if matches!(kind, StrKind::Movs | StrKind::Stos | StrKind::Scas | StrKind::Cmps) {
            let di = self.ld_reg(edi);
            let n = self.tmp();
            self.l(&format!("{n} = add i32 {di}, {delta}"));
            self.st_reg(edi, &n);
        }
        if cmp {
            self.sub_flags(&va, &vb, w as u32 * 8);
        }
        if looped {
            let c = self.ld_reg(ecx);
            let n = self.tmp();
            self.l(&format!("{n} = sub i32 {c}, 1"));
            self.st_reg(ecx, &n);
            if cmp {
                let z = self.tmp();
                self.l(&format!("{z} = icmp eq i32 {n}, 0"));
                let zchk = self.fresh("sz");
                self.l(&format!("br i1 {z}, label %{done}, label %{zchk}"));
                self.label(&zchk);
                let zf = self.tmp();
                self.l(&format!("{zf} = load i32, ptr {}", Self::flag_slot(Flag::ZF)));
                let go = self.tmp();
                if rep == Rep::Repne {
                    self.l(&format!("{go} = icmp eq i32 {zf}, 0"));
                } else {
                    self.l(&format!("{go} = icmp ne i32 {zf}, 0"));
                }
                self.l(&format!("br i1 {go}, label %{head}, label %{done}"));
            } else {
                self.l(&format!("br label %{head}"));
            }
        } else {
            self.l(&format!("br label %{done}"));
        }
        self.label(&done);
    }

    /// Flags of va - vb at width w (scas/cmps).
    fn sub_flags(&mut self, va: &str, vb: &str, w: u32) {
        let set = |s: &mut Self, f: Flag, val: &str| s.l(&format!("store i32 {val}, ptr {}", Self::flag_slot(f)));
        let res = self.tmp();
        self.l(&format!("{res} = sub i32 {va}, {vb}"));
        let c = self.tmp();
        self.l(&format!("{c} = icmp ult i32 {va}, {vb}"));
        let cf = self.tmp();
        self.l(&format!("{cf} = zext i1 {c} to i32"));
        set(self, Flag::CF, &cf);
        let masked = if w < 32 {
            let m = self.tmp();
            self.l(&format!("{m} = and i32 {res}, {}", ((1u64 << w) - 1) as i32));
            m
        } else {
            res.clone()
        };
        let z = self.tmp();
        self.l(&format!("{z} = icmp eq i32 {masked}, 0"));
        let zf = self.tmp();
        self.l(&format!("{zf} = zext i1 {z} to i32"));
        set(self, Flag::ZF, &zf);
        let sh = self.tmp();
        self.l(&format!("{sh} = lshr i32 {res}, {}", w - 1));
        let sf = self.tmp();
        self.l(&format!("{sf} = and i32 {sh}, 1"));
        set(self, Flag::SF, &sf);
        let x1 = self.tmp();
        self.l(&format!("{x1} = xor i32 {va}, {vb}"));
        let x2 = self.tmp();
        self.l(&format!("{x2} = xor i32 {va}, {res}"));
        let x = self.tmp();
        self.l(&format!("{x} = and i32 {x1}, {x2}"));
        let xs = self.tmp();
        self.l(&format!("{xs} = lshr i32 {x}, {}", w - 1));
        let of = self.tmp();
        self.l(&format!("{of} = and i32 {xs}, 1"));
        set(self, Flag::OF, &of);
        let y = self.tmp();
        self.l(&format!("{y} = xor i32 {x1}, {res}"));
        let ys = self.tmp();
        self.l(&format!("{ys} = lshr i32 {y}, 4"));
        let af = self.tmp();
        self.l(&format!("{af} = and i32 {ys}, 1"));
        set(self, Flag::AF, &af);
        let lo = self.tmp();
        self.l(&format!("{lo} = and i32 {res}, 255"));
        let pc = self.tmp();
        self.l(&format!("{pc} = call i32 @llvm.ctpop.i32(i32 {lo})"));
        let p1 = self.tmp();
        self.l(&format!("{p1} = and i32 {pc}, 1"));
        let pf = self.tmp();
        self.l(&format!("{pf} = xor i32 {p1}, 1"));
        set(self, Flag::PF, &pf);
    }
}
