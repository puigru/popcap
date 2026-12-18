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
