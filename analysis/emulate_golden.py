#!/usr/bin/env python3
"""Regenerate the golden test vectors by executing the real codec functions of dyncrd_u.sys.

The functions are pure (no kernel calls), so they can run in a CPU emulator. This checks our Rust
code against the behaviour of the Windows driver rather than against our reading of it.

    pip install unicorn pefile
    python3 analysis/emulate_golden.py vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_u.sys \\
        crates/dynacord-proto/tests/golden
"""
import random
import struct
import sys
from pathlib import Path

import pefile
from unicorn import UC_ARCH_X86, UC_MODE_64, Uc
from unicorn.x86_const import (UC_X86_REG_R8, UC_X86_REG_R9, UC_X86_REG_RAX, UC_X86_REG_RCX,
                               UC_X86_REG_RDX, UC_X86_REG_RIP, UC_X86_REG_RSP)

DMA_DECODE_16_TO_4 = 0x9220   # dmaDecode16To04At32Bit(ctx {src, dst})
USB_ENCODE_24_STD = 0x812E0   # usbEncode24STD(ctx {dst, src, samples})
USB_DECODE_24 = 0x80330       # usbDecode24(ctx {dst, src, bytes})
OBSERVER_INIT = 0x4B050       # PGFramePatternObserver init; calls fn_80004ae40
MIDI_PACING_TABLE = 0x96010

STACK, HEAP, RETURN = 0x10000000, 0x20000000, 0x30000000
SRC, DST, CTX, OBS = HEAP, HEAP + 0x1000, HEAP + 0x2000, HEAP + 0x10000


class Driver:
    def __init__(self, path):
        pe = pefile.PE(path)
        self.base = pe.OPTIONAL_HEADER.ImageBase
        self.uc = Uc(UC_ARCH_X86, UC_MODE_64)
        self.uc.mem_map(self.base, (pe.OPTIONAL_HEADER.SizeOfImage + 0x1FFF) & ~0xFFF)
        for s in pe.sections:
            self.uc.mem_write(self.base + s.VirtualAddress, s.get_data()[:s.Misc_VirtualSize])
        for addr, size in ((STACK, 0x100000), (HEAP, 0x100000), (RETURN, 0x1000)):
            self.uc.mem_map(addr, size)

    def call(self, rva, *args):
        """Microsoft x64 calling convention."""
        sp = STACK + 0x80000 - 8
        self.uc.mem_write(sp, struct.pack("<Q", RETURN))
        for i, v in enumerate(args[4:]):
            self.uc.mem_write(sp + 0x28 + 8 * i, struct.pack("<Q", v))
        self.uc.reg_write(UC_X86_REG_RSP, sp)
        for reg, v in zip((UC_X86_REG_RCX, UC_X86_REG_RDX, UC_X86_REG_R8, UC_X86_REG_R9), args):
            self.uc.reg_write(reg, v)
        self.uc.emu_start(self.base + rva, RETURN, count=20_000_000)
        assert self.uc.reg_read(UC_X86_REG_RIP) == RETURN, "function did not return"
        return self.uc.reg_read(UC_X86_REG_RAX)

    def codec(self, rva, data, ctx, out_len):
        self.uc.mem_write(SRC, data)
        self.uc.mem_write(DST, b"\xAA" * (out_len + 16))
        self.uc.mem_write(CTX, ctx)
        self.call(rva, CTX)
        assert self.uc.mem_read(DST + out_len, 16) == b"\xAA" * 16, "wrote past the expected end"
        return bytes(self.uc.mem_read(DST, out_len))


def main():
    drv, out = Driver(sys.argv[1]), Path(sys.argv[2])
    out.mkdir(parents=True, exist_ok=True)
    rnd = random.Random(1)
    vectors = {
        "dma_decode": (DMA_DECODE_16_TO_4, 512, struct.pack("<QQ", SRC, DST), 128),
        "encode24": (USB_ENCODE_24_STD, 128, struct.pack("<QQQ", DST, SRC, 32), 96),
        "decode24": (USB_DECODE_24, 96, struct.pack("<QQQ", DST, SRC, 96), 128),
    }
    for name, (rva, in_len, ctx, out_len) in vectors.items():
        blocks = [rnd.randbytes(in_len) for _ in range(8)]
        (out / f"{name}_in.bin").write_bytes(b"".join(blocks))
        (out / f"{name}_out.bin").write_bytes(
            b"".join(drv.codec(rva, b, ctx, out_len) for b in blocks))
    table = struct.unpack("<256I", drv.uc.mem_read(drv.base + MIDI_PACING_TABLE, 1024))
    (out / "midi_pacing.bin").write_bytes(bytes(table))

    print("Microframe patterns for base-2 ..= base+2 frames/ms (see feedback.rs):")
    for rate in (44100, 48000, 88200, 96000):
        drv.uc.mem_write(OBS, bytes(0x2000))
        drv.uc.mem_write(CTX, struct.pack("<HHH", 0x0562, 0x03EB, 0x0100) + bytes(32))
        drv.call(OBSERVER_INIT, OBS, rate, 3, 4, 3, 4, 1, CTX)
        pats = [list(struct.unpack("<8I", drv.uc.mem_read(OBS + 0xA48 + 0x20 * i, 32)))
                for i in range(5)]
        print(f"  {rate}: {pats}")


if __name__ == "__main__":
    main()
