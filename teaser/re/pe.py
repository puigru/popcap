
# RE helper: PE image, RTTI vtables, xrefs, disassembly
import struct, re, sys, capstone
class PE:
    def __init__(s, path):
        d = s.d = open(path,'rb').read()
        pe = struct.unpack_from('<I', d, 0x3c)[0]
        n = struct.unpack_from('<H', d, pe+6)[0]; opt = struct.unpack_from('<H', d, pe+20)[0]
        s.base = struct.unpack_from('<I', d, pe+52)[0]
        s.secs = []
        for i in range(n):
            sh = pe+24+opt+i*40
            name = d[sh:sh+8].rstrip(b'\0').decode()
            vs, va, rs, ra = struct.unpack_from('<IIII', d, sh+8)
            s.secs.append((name, s.base+va, vs, ra, rs))
        s.img = bytearray(max(va+vs for _, va, vs, _, _ in s.secs) - s.base)
        for name, va, vs, ra, rs in s.secs:
            s.img[va-s.base:va-s.base+min(vs, rs)] = d[ra:ra+min(vs, rs)]
        s.md = capstone.Cs(capstone.CS_ARCH_X86, capstone.CS_MODE_32); s.md.detail = False
    def sec(s, name): return [x for x in s.secs if x[0]==name][0]
    def u32(s, a): return struct.unpack_from('<I', s.img, a-s.base)[0]
    def find(s, b, start=None, end=None):
        out=[]; i=s.img.find(b)
        while i>=0: out.append(i+s.base); i=s.img.find(b, i+1)
        return out
    def str_va(s, t): return s.find(t.encode()+b'\0')
    def refs(s, va):
        return s.find(struct.pack('<I', va))
    def vtable(s, cls):
        # .?AVcls@@ type descriptor = name - 8; COL references it at +12; vtable[-1] = COL
        out=[]
        for nm in s.find(('.?AV'+cls+'@@').encode()):
            td = nm-8
            for col in s.refs(td):
                col -= 12
                for v in s.refs(col): out.append(v+4)
        return out
    def code_refs(s, va):
        name, tva, tvs, _, _ = s.sec('.text')
        return [a for a in s.refs(va) if tva <= a < tva+tvs]
    def func_start(s, a):
        # walk back to a likely prologue (after int3/ret padding)
        for b in range(a, a-0x4000, -1):
            o=b-s.base
            if s.img[o-1] in (0xcc, 0xc3, 0x90) and (s.img[o:o+3]==b'\x55\x8b\xec' or s.img[o:o+1] in (b'\x83', b'\x6a', b'\x56', b'\x53', b'\x51', b'\x55', b'\x57', b'\x8b', b'\x64', b'\x81')):
                if s.img[o-1]==0xc3 or s.img[o-2:o]==b'\xcc\xcc' or s.img[o-1]==0xcc: return b
        return None
    def calls_to(s, f):
        name, tva, tvs, _, _ = s.sec('.text'); out=[]
        t = s.img[tva-s.base:tva-s.base+tvs]
        for m in re.finditer(b'\xe8', t):
            i=m.start(); a=tva+i
            rel=struct.unpack_from('<i', t, i+1)[0] if i+5<=len(t) else 0
            if a+5+rel==f: out.append(a)
        return out
    def dis(s, a, n=40):
        o=a-s.base
        return [f'{i.address:08x}: {i.mnemonic} {i.op_str}' for i in s.md.disasm(bytes(s.img[o:o+n*8]), a)][:n]

