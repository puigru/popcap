//! C library routines implemented as x86 guest code.
//!
//! Routines that call back into the program (qsort's comparator) would
//! otherwise bounce between the host and guest code on every callback; as
//! guest code they are recompiled like the program itself and the callbacks
//! are ordinary calls.  Each generator assembles its routine for the address
//! it will live at (in the runtime's native code page).

use iced_x86::code_asm::*;

pub type Generator = fn(u32) -> Vec<u8>;

pub fn routine(dll: &str, name: &str) -> Option<Generator> {
    match (dll, name) {
        ("MSVCRT.DLL", "qsort") => Some(qsort),
        _ => None,
    }
}

/// A fast path assembled for its address that jumps to the host
/// implementation ("slow", a thunk) when it cannot finish on its own.
pub type FastPath = fn(u32, u32) -> Vec<u8>;

/// APIs called hundreds of thousands of times per second whose common case
/// only touches guest memory: as guest code they cost a few instructions
/// instead of a host round trip. Guest threads switch only at budget checks
/// (loop back edges and calls), so these straight-line paths are atomic.
pub fn fast_path(dll: &str, name: &str) -> Option<FastPath> {
    match (dll, name) {
        ("KERNEL32.DLL", "EnterCriticalSection") => Some(enter_critical_section),
        ("KERNEL32.DLL", "LeaveCriticalSection") => Some(leave_critical_section),
        _ => None,
    }
}

/// CRITICAL_SECTION: LockCount +4, RecursionCount +8, OwningThread +12; the
/// thread id is TEB.ClientId.UniqueThread (fs:[0x24]). Free or owned by this
/// thread: take it here; else the host blocks the thread until it is free.
fn enter_critical_section(at: u32, slow: u32) -> Vec<u8> {
    let mut a = CodeAssembler::new(32).unwrap();
    let mut take = a.create_label();
    let mut contended = a.create_label();
    let r: Result<(), IcedError> = (|| {
        a.mov(ecx, dword_ptr(esp + 4))?;
        a.mov(eax, dword_ptr(0x24u32).fs())?;
        a.mov(edx, dword_ptr(ecx + 12))?;
        a.test(edx, edx)?;
        a.jz(take)?;
        a.cmp(edx, eax)?;
        a.jne(contended)?;
        a.set_label(&mut take)?;
        a.mov(dword_ptr(ecx + 12), eax)?;
        a.inc(dword_ptr(ecx + 8))?;
        a.inc(dword_ptr(ecx + 4))?;
        a.ret_1(4)?;
        a.set_label(&mut contended)?;
        a.jmp(slow as u64)?;
        Ok(())
    })();
    r.expect("EnterCriticalSection assembles");
    a.assemble(at as u64).expect("EnterCriticalSection assembles")
}

/// The host's LeaveCriticalSection as guest code (the recursion count does
/// not go below zero; at zero the section has no owner).
fn leave_critical_section(at: u32, _slow: u32) -> Vec<u8> {
    let mut a = CodeAssembler::new(32).unwrap();
    let mut free = a.create_label();
    let mut done = a.create_label();
    let r: Result<(), IcedError> = (|| {
        a.mov(ecx, dword_ptr(esp + 4))?;
        a.dec(dword_ptr(ecx + 4))?;
        a.mov(eax, dword_ptr(ecx + 8))?;
        a.test(eax, eax)?;
        a.jz(free)?;
        a.dec(eax)?;
        a.mov(dword_ptr(ecx + 8), eax)?;
        a.jnz(done)?;
        a.set_label(&mut free)?;
        a.mov(dword_ptr(ecx + 12), 0u32)?;
        a.set_label(&mut done)?;
        a.xor(eax, eax)?;
        a.ret_1(4)?;
        Ok(())
    })();
    r.expect("LeaveCriticalSection assembles");
    a.assemble(at as u64).expect("LeaveCriticalSection assembles")
}

/// void qsort(void *base, size_t num, size_t width, int (*cmp)(const void *, const void *))
/// as a Shell sort (gaps num/2, num/4, ..., 1) swapping elements bytewise.
fn qsort(at: u32) -> Vec<u8> {
    qsort_asm().assemble(at as u64).expect("qsort assembles")
}

fn qsort_asm() -> CodeAssembler {
    let mut a = CodeAssembler::new(32).unwrap();
    let base = dword_ptr(ebp + 8);
    let num = dword_ptr(ebp + 12);
    let width = dword_ptr(ebp + 16);
    let cmp = dword_ptr(ebp + 20);
    let gap = dword_ptr(ebp - 16);
    let i = dword_ptr(ebp - 20);
    let (mut l_gap, mut l_i, mut l_j, mut l_swap, mut l_next, mut l_done) =
        (a.create_label(), a.create_label(), a.create_label(), a.create_label(), a.create_label(), a.create_label());
    let r: Result<(), IcedError> = (|| {
        a.push(ebp)?;
        a.mov(ebp, esp)?;
        a.push(ebx)?;
        a.push(esi)?;
        a.push(edi)?;
        a.sub(esp, 8)?;
        a.cmp(width, 0)?;
        a.je(l_done)?;
        a.mov(eax, num)?;
        a.mov(gap, eax)?;
        // next gap
        a.set_label(&mut l_gap)?;
        a.mov(eax, gap)?;
        a.shr(eax, 1)?;
        a.mov(gap, eax)?;
        a.test(eax, eax)?;
        a.jz(l_done)?;
        a.mov(i, eax)?;
        // for i in gap..num
        a.set_label(&mut l_i)?;
        a.mov(eax, i)?;
        a.cmp(eax, num)?;
        a.jae(l_gap)?;
        a.mov(ebx, eax)?;
        // while j >= gap and cmp(base[j - gap], base[j]) > 0: swap, j -= gap
        a.set_label(&mut l_j)?;
        a.cmp(ebx, gap)?;
        a.jb(l_next)?;
        a.mov(eax, ebx)?;
        a.sub(eax, gap)?;
        a.imul_2(eax, width)?;
        a.add(eax, base)?;
        a.mov(esi, eax)?;
        a.mov(eax, ebx)?;
        a.imul_2(eax, width)?;
        a.add(eax, base)?;
        a.mov(edi, eax)?;
        a.push(edi)?;
        a.push(esi)?;
        a.call(cmp)?;
        a.add(esp, 8)?;
        a.test(eax, eax)?;
        a.jle(l_next)?;
        a.mov(ecx, width)?;
        a.set_label(&mut l_swap)?;
        a.mov(al, byte_ptr(esi))?;
        a.mov(dl, byte_ptr(edi))?;
        a.mov(byte_ptr(esi), dl)?;
        a.mov(byte_ptr(edi), al)?;
        a.inc(esi)?;
        a.inc(edi)?;
        a.dec(ecx)?;
        a.jnz(l_swap)?;
        a.sub(ebx, gap)?;
        a.jmp(l_j)?;
        a.set_label(&mut l_next)?;
        a.inc(i)?;
        a.jmp(l_i)?;
        a.set_label(&mut l_done)?;
        a.add(esp, 8)?;
        a.pop(edi)?;
        a.pop(esi)?;
        a.pop(ebx)?;
        a.pop(ebp)?;
        a.ret()
    })();
    r.expect("qsort assembles");
    a
}
