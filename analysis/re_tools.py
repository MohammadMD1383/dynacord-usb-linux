#!/usr/bin/env python3
import pefile
import struct
import sys
import re
from capstone import Cs, CS_ARCH_X86, CS_MODE_64

class BinaryAnalyzer:
    def __init__(self, path):
        self.path = path
        self.pe = pefile.PE(path)
        self.img_base = self.pe.OPTIONAL_HEADER.ImageBase
        self.sections = {}
        for s in self.pe.sections:
            nm = s.Name.decode(errors='ignore').rstrip('\x00')
            self.sections[nm] = (self.img_base + s.VirtualAddress, s.get_data())

        # Parse .pdata
        self.funcs = []
        if '.pdata' in self.sections:
            _, pdata = self.sections['.pdata']
            for off in range(0, len(pdata), 12):
                b, e, u = struct.unpack_from('<III', pdata, off)
                if b == 0 and e == 0:
                    break
                self.funcs.append((self.img_base + b, self.img_base + e))
        self.funcs.sort()

        # Parse IAT
        self.imports = {}
        if hasattr(self.pe, 'DIRECTORY_ENTRY_IMPORT'):
            for imp in self.pe.DIRECTORY_ENTRY_IMPORT:
                dll = imp.dll.decode()
                for entry in imp.imports:
                    name = entry.name.decode() if entry.name else f"ord_{entry.ordinal}"
                    self.imports[entry.address] = f"{dll}!{name}"

        self.md = Cs(CS_ARCH_X86, CS_MODE_64)
        self.md.detail = False

    def read_bytes(self, va, length):
        for nm, (base, data) in self.sections.items():
            if base <= va < base + len(data):
                off = va - base
                return data[off:off+length]
        return None

    def read_string(self, va, max_len=200):
        b = self.read_bytes(va, max_len * 2)
        if not b:
            return None
        # Check ASCII
        if len(b) >= 4 and all(0x20 <= x <= 0x7e or x in (9, 10, 13) for x in b[:4]):
            end = b.find(b'\x00')
            if end == -1:
                end = min(len(b), max_len)
            s = b[:end]
            if all(0x20 <= x <= 0x7e or x in (9, 10, 13) for x in s):
                return ('A', s.decode('ascii'))
        # Check UTF-16LE
        if len(b) >= 8 and b[1] == 0 and b[3] == 0 and b[5] == 0 and 0x20 <= b[0] <= 0x7e and 0x20 <= b[2] <= 0x7e:
            chars = []
            for i in range(0, len(b) - 1, 2):
                lo, hi = b[i], b[i+1]
                if lo == 0 and hi == 0:
                    break
                if hi == 0 and (0x20 <= lo <= 0x7e or lo in (9, 10, 13)):
                    chars.append(chr(lo))
                else:
                    return None
            if len(chars) >= 3:
                return ('W', ''.join(chars))
        return None

    def find_func(self, va):
        lo, hi = 0, len(self.funcs) - 1
        while lo <= hi:
            mid = (lo + hi) // 2
            b, e = self.funcs[mid]
            if b <= va < e:
                return (b, e)
            elif va < b:
                hi = mid - 1
            else:
                lo = mid + 1
        return None

    def disasm_range(self, start_va, end_va, show_bytes=False):
        data = self.read_bytes(start_va, end_va - start_va)
        if not data:
            return []
        out = []
        rip_re = re.compile(r'\[rip ([+-]) (0x[0-9a-f]+)\]')
        for insn in self.md.disasm(data, start_va):
            comment = []
            m = rip_re.search(insn.op_str)
            if m:
                sign = 1 if m.group(1) == '+' else -1
                disp = int(m.group(2), 16)
                target = insn.address + insn.size + sign * disp
                if target in self.imports:
                    comment.append(f"IMP:{self.imports[target]}")
                else:
                    st = self.read_string(target)
                    if st:
                        comment.append(f'{st[0]}"{st[1]}"')
                    else:
                        comment.append(f"@{hex(target)}")
            if insn.mnemonic in ('call', 'jmp') and insn.op_str.startswith('0x'):
                t = int(insn.op_str, 16)
                fn = self.find_func(t)
                if fn and fn[0] == t:
                    comment.append(f"fn_{t:x}")
            bstr = (insn.bytes.hex() + ' ').ljust(22) if show_bytes else ''
            cstr = f"  ; {' | '.join(comment)}" if comment else ''
            out.append(f"0x{insn.address:09x}: {bstr}{insn.mnemonic:8s} {insn.op_str}{cstr}")
        return out

    def disasm_func(self, va, max_lines=500):
        fn = self.find_func(va)
        if not fn:
            # fallback range
            return self.disasm_range(va, va + 0x200)[:max_lines]
        lines = [f"=== FUNCTION 0x{fn[0]:x} .. 0x{fn[1]:x} (size 0x{fn[1]-fn[0]:x}) ==="]
        lines.extend(self.disasm_range(fn[0], fn[1]))
        return lines[:max_lines]

    def find_xrefs_to_va(self, target_va):
        """Find RIP-relative references or direct calls/jmps to target_va across .text"""
        hits = []
        for fstart, fend in self.funcs:
            data = self.read_bytes(fstart, fend - fstart)
            if not data:
                continue
            rip_re = re.compile(r'\[rip ([+-]) (0x[0-9a-f]+)\]')
            for insn in self.md.disasm(data, fstart):
                m = rip_re.search(insn.op_str)
                if m:
                    sign = 1 if m.group(1) == '+' else -1
                    disp = int(m.group(2), 16)
                    t = insn.address + insn.size + sign * disp
                    if t == target_va:
                        hits.append((fstart, insn.address, f"{insn.mnemonic} {insn.op_str}"))
                elif insn.mnemonic in ('call', 'jmp') and insn.op_str == hex(target_va):
                    hits.append((fstart, insn.address, f"{insn.mnemonic} {insn.op_str}"))
        return hits

if __name__ == '__main__':
    ba = BinaryAnalyzer(sys.argv[1])
    cmd = sys.argv[2]
    if cmd == 'dis':
        va = int(sys.argv[3], 16)
        max_l = int(sys.argv[4]) if len(sys.argv) > 4 else 500
        print("\n".join(ba.disasm_func(va, max_l)))
    elif cmd == 'range':
        s = int(sys.argv[3], 16)
        e = int(sys.argv[4], 16)
        print("\n".join(ba.disasm_range(s, e)))
    elif cmd == 'xref':
        va = int(sys.argv[3], 16)
        for fs, ia, txt in ba.find_xrefs_to_va(va):
            print(f"  in fn_{fs:x} at 0x{ia:x}: {txt}")
