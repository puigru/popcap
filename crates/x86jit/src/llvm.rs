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
pub const CLANG_ARGS: &[&str] =
    &["--target=wasm32", "-O2", "-mtail-call", "-mbulk-memory", "-mnontrapping-fptoint", "-msign-ext", "-Wno-override-module", "-c"];

/// wasm-ld arguments that link the object into a module importing the
/// runtime's memory ("env"."memory") and function table
/// ("env"."__indirect_function_table") and exporting the given functions.
pub fn wasm_ld_args(exports: &[String]) -> Vec<String> {
    let mut a: Vec<String> =
        ["--no-entry", "--import-memory", "--import-table", "--allow-undefined", "--strip-all"].iter().map(|s| s.to_string()).collect();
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

/// wasm-ld arguments placing a module's data at "base" followed by its stack.
pub fn wasm_ld_region_args(base: u32) -> Vec<String> {
    vec![format!("--global-base={base}"), "-z".into(), format!("stack-size={MODULE_STACK}")]
}

/// Bytes of active data segments in a wasm module (None if it cannot be parsed).
pub fn data_segment_bytes(wasm: &[u8]) -> Option<u32> {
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
    let mut total = 0;
    while i < wasm.len() {
        let id = wasm[i];
        i += 1;
        let n = leb(wasm, &mut i)? as usize;
        if id == 11 {
            total += n as u32;
        }
        i += n;
    }
    Some(total)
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
    for (name, f) in funcs {
        out.push_str(&Emitter::new(f, opts).emit(name));
    }
    out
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
    }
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
        Emitter { f, o, s: String::new(), t: 0, live_in, modified }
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
        self.store_state(self.modified & opt::ALL_REGS);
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
        let idx = self.tmp();
        self.l(&format!("{idx} = call i32 @lk(i32 {a})"));
        let fp = self.tmp();
        self.l(&format!("{fp} = inttoptr i32 {idx} to ptr"));
        let r = self.tmp();
        self.l(&format!("{r} = musttail call i32 {fp}(i32 %cpu)"));
        self.l(&format!("ret i32 {r}"));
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

    fn emit(mut self, name: &str) -> String {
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
        head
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
                let fp = self.tmp();
                self.l(&format!("{fp} = inttoptr i32 {idx} to ptr"));
                let r = self.tmp();
                self.l(&format!("{r} = call i32 {fp}(i32 %cpu)"));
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
                let a = self.tmp();
                self.l(&format!("{a} = getelementptr i8, ptr %cpup, i32 {}", v(addr)));
                let p = self.tmp();
                self.l(&format!("{p} = getelementptr i8, ptr {a}, i32 {off}"));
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
                }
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
