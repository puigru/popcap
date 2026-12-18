# Reference run of bass.dll's unpacker in Unicorn; dumps the unpacked image at the first GetProcAddress.
import pefile, struct, sys
from unicorn import *
from unicorn.x86_const import *
pe = pefile.PE(sys.argv[1])
BASE = pe.OPTIONAL_HEADER.ImageBase
SIZE = (pe.OPTIONAL_HEADER.SizeOfImage + 0xfff) & ~0xfff
uc = Uc(UC_ARCH_X86, UC_MODE_32)
uc.mem_map(BASE, SIZE)
uc.mem_write(BASE, pe.header)
for s in pe.sections:
    uc.mem_write(BASE + s.VirtualAddress, s.get_data()[:max(s.Misc_VirtualSize, s.SizeOfRawData)])
STACK = 0x00100000; uc.mem_map(STACK, 0x100000)
THUNKS = 0x3F000000; uc.mem_map(THUNKS, 0x10000)
HEAP = 0x02000000; uc.mem_map(HEAP, 0x1000000)
heap = [HEAP]
names = {}
for e in pe.DIRECTORY_ENTRY_IMPORT:
    for i in e.imports:
        a = THUNKS + 0x10 * len(names)
        names[a] = (e.dll.decode(), i.name.decode() if i.name else '#%d' % i.ordinal)
        uc.mem_write(i.address, struct.pack('<I', a))
uc.mem_write(THUNKS, b'\xc3' * 0x10000)
def ret(uc, value, nargs):
    esp = uc.reg_read(UC_X86_REG_ESP)
    ra = struct.unpack('<I', uc.mem_read(esp, 4))[0]
    uc.reg_write(UC_X86_REG_EAX, value)
    uc.reg_write(UC_X86_REG_ESP, esp + 4 + 4 * nargs)
    uc.reg_write(UC_X86_REG_EIP, ra)
def arg(uc, i):
    esp = uc.reg_read(UC_X86_REG_ESP)
    return struct.unpack('<I', uc.mem_read(esp + 4 + 4 * i, 4))[0]
done = []
def hook(uc, addr, size, _):
    if addr not in names: return
    dll, n = names[addr]
    if n == 'GlobalAlloc' or n == 'VirtualAlloc':
        sz = arg(uc, 1)
        a = heap[0]; heap[0] += (sz + 0xffff) & ~0xffff
        print(n, hex(sz), '->', hex(a)); ret(uc, a, 2 if n == 'GlobalAlloc' else 4)
    elif n == 'GetProcAddress':
        print('GetProcAddress reached: dumping'); done.append(1); uc.emu_stop()
    elif n == 'GetModuleHandleA':
        ret(uc, 0x7c800000, 1)
    elif n == 'VirtualProtect':
        if arg(uc, 3): uc.mem_write(arg(uc, 3), struct.pack('<I', 0x40))
        ret(uc, 1, 4)
    else:
        print('call', n); ret(uc, 0, 0)
uc.hook_add(UC_HOOK_CODE, hook, begin=THUNKS, end=THUNKS + 0xffff)
esp = STACK + 0xF0000
for v in [0, 1, BASE, 0xDEAD0000][::-1]:
    esp -= 4; uc.mem_write(esp, struct.pack('<I', v))
uc.reg_write(UC_X86_REG_ESP, esp)
try:
    uc.emu_start(BASE + pe.OPTIONAL_HEADER.AddressOfEntryPoint, 0xDEAD0000, count=200_000_000)
except UcError as e:
    print('stopped:', e, hex(uc.reg_read(UC_X86_REG_EIP)))
open(sys.argv[2], 'wb').write(bytes(uc.mem_read(BASE, SIZE)))
print('dumped', hex(SIZE), 'bytes')
