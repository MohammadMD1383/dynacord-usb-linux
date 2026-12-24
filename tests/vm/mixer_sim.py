#!/usr/bin/env python3
"""Simulated Dynacord PowerMate 3 / CMS 3, served as a USB device over USB/IP.

The Linux kernel sees a normal USB device, so the unmodified driver runs against it, through the
kernel's real USB stack. No mixer is needed.

What comes from a real console (doctor report of 2026-12-24): all descriptors, the firmware
answer and the initial value of the 0x49 register. What comes from the Windows driver: the wire
formats and the start order. See README.md for what remains an assumption.

    python3 mixer_sim.py serve                  # the mixer
    sudo python3 mixer_sim.py attach            # plug it in (needs `modprobe vhci-hcd`)
    python3 mixer_sim.py heard                  # which test tones the mixer hears per USB channel
    python3 mixer_sim.py selftest dyncrd_u.sys  # check our wire formats against the Windows code

Capture carries one test tone per channel: 500 Hz on MAS-L, 1100 on MAS-R, 1700 on AUX 1 and
2300 on AUX 2.
"""
import argparse
import cmath
import collections
import heapq
import json
import math
import random
import select
import socket
import struct
import sys
import time
from pathlib import Path

DEVICE_DESC = bytes.fromhex("12010002ffffff406205eb03000201020301")
CONFIG_DESC = bytes.fromhex(
    "09025000020100807d"  # configuration
    "0904000000ff000000"  # interface 0, idle
    "0904000103ff000000"  # interface 0, streaming
    "070502059c0001"  # playback, isochronous OUT 0x02
    "07058302000204"  # MIDI IN 0x83
    "07050402000204"  # MIDI OUT 0x04
    "0904010000ff000000"  # interface 1, idle
    "0904010102ff000000"  # interface 1, streaming
    "07058105400004"  # clock feedback, isochronous IN 0x81
    "07058602000201"  # capture, bulk IN 0x86
)
STRINGS = {1: "DYNACORD", 2: "DYNACORD Audio Interface", 3: "no serial number"}
FIRMWARE = bytes.fromhex("3101020000000000")
INITIAL_SELECTOR = 0x32
OUT_MAX_PACKET = 156

AUDIO_OUT, MIDI_IN, MIDI_OUT, FEEDBACK_IN, AUDIO_IN = 0x02, 0x83, 0x04, 0x81, 0x86
TONES = (500, 1100, 1700, 2300)  # all repeat every rate/100 frames, for every sample rate
CHANNELS = ("USB 1", "USB 2", "USB 3", "USB 4")
EPIPE, ECONNRESET = 32, 104

USBIP_PORT, CONTROL_PORT = 3240, 3241


def capture_sample(channel, n, rate):
    """24-bit test tone sent on capture channel `channel` at frame `n`, at -12 dBFS."""
    period = rate // 100
    return round(math.sin(math.tau * (TONES[channel] // 100) * (n % period) / period) * 0x1FFFFF)


def encode_capture_frame(samples, noise):
    """One 64-byte USB 2.0 capture frame: the inverse of dmaDecode16To04At32Bit.

    Each byte holds one bit clock of 8 serial data lines. Line 0 carries channels 1/2 and line 1
    channels 3/4, first the left then the right half. Everything the Windows driver ignores (lines
    2-7 and the last 8 bytes of each half) is filled with noise, so a driver that reads the wrong
    place fails.
    """
    out = bytearray(noise.randbytes(64))
    for k in range(24):
        for half in (0, 1):
            a, b = samples[half], samples[2 + half]
            i = 32 * half + k
            out[i] = out[i] & 0xFC | (a >> (23 - k) & 1) | (b >> (23 - k) & 1) << 1
    return bytes(out)


def decode_playback(raw):
    """Packed 4-channel S24_3LE to one list of samples per channel."""
    return [[int.from_bytes(raw[i:i + 3], "little", signed=True)
             for i in range(3 * c, len(raw) // 12 * 12, 12)] for c in range(4)]


def tones_in(samples, rate):
    """Level (1.0 = full scale) of each test tone, averaged over whole tone periods."""
    period = rate // 100
    blocks = [samples[i:i + period] for i in range(0, len(samples) - period + 1, period)]
    levels = []
    for f in TONES:
        w = [cmath.exp(-1j * math.tau * (f // 100) * i / period) for i in range(period)]
        levels.append(sum(2 * abs(sum(s * x for s, x in zip(b, w))) / period
                          for b in blocks) / max(len(blocks), 1) / 0x800000)
    return levels


def pitch(samples, rate):
    """Frequency of a pure tone in Hz, from its upward zero crossings; None for silence."""
    up = [i + a / (a - b) for i, (a, b) in enumerate(zip(samples, samples[1:])) if a < 0 <= b]
    return round(rate * (len(up) - 1) / (up[-1] - up[0])) if len(up) > 1 else None


class Mixer:
    """The console's USB side. `now` is seconds on the simulated USB host's clock."""

    def __init__(self, ppm, recorded=None, halt=False):
        self.ppm, self.recorded, self.halt = ppm, recorded, halt
        self.noise = random.Random(1)
        self.problems = collections.Counter()
        self.reset()

    def reset(self):
        self.selector = INITIAL_SELECTOR
        self.rate_in = self.rate_out = None
        self.armed_after_rate = False
        self.alt = {0: 0, 1: 0}
        self.config = 0
        self.stop()

    def stop(self):
        self.t0 = None          # start of capture
        self.captured = 0
        self.fb_index = 0
        self.busy_until = {}
        self.played = collections.deque(maxlen=400)  # recent URBs, over 1 s at 3 ms each
        self.received = self.queued = 0
        self.play_t0 = None
        self.levels = []        # console buffer level since the last gap in playback
        self.steady = (0, 0)    # longest time without a gap: (seconds, level change in frames)
        self.gaps = 0
        self.halted = False
        self.streaming = False

    def problem(self, text):
        self.problems[text] += 1
        if self.problems[text] == 1:
            print(f"[mixer] PROBLEM: {text}", flush=True)

    def clock(self):
        return (self.rate_in or 48000) * (1 + self.ppm / 1e6)

    def control(self, setup, data):
        """Returns the answer (bytes) or None for STALL."""
        rt, req, value, index, length = struct.unpack("<BBHHH", setup)
        if self.streaming and rt & 0x60:
            # The Windows driver suspends streaming for these; the firmware is said to need it.
            self.problem("class/vendor request while streaming")
        if (rt, req) == (0x80, 6):
            kind, i = value >> 8, value & 0xFF
            if kind == 1:
                return DEVICE_DESC[:length]
            if kind == 2 and i == 0:
                return CONFIG_DESC[:length]
            if kind == 3:
                s = b"\x09\x04" if i == 0 else STRINGS.get(i, "").encode("utf-16-le")
                return (bytes([len(s) + 2, 3]) + s)[:length] if s else None
            return None
        if req == 9 and rt == 0:
            self.config = value
            return b""
        if req == 8 and rt == 0x80:
            return bytes([self.config])
        if req == 11 and rt == 1:
            self.alt[index] = value
            self.stop()
            return b""
        if req == 0 and rt & 0x80 and not rt & 0x60:
            return bytes(2)[:length]
        if req in (1, 3) and not rt & 0x60:
            return b""
        if rt == 0xC0 and req == 0x56:
            return FIRMWARE[:length]
        if rt == 0xC0 and req == 0x49:
            return bytes([self.selector])[:length]
        if rt == 0x40 and req == 0x49:
            self.selector = value & 0xFF
            self.armed_after_rate = self.rate_in is not None and self.selector & 0x30 == 0x30
            print(f"[mixer] selector 0x{self.selector:02x}", flush=True)
            return b""
        if rt == 0x22 and req == 1 and value == 0x100 and index in (AUDIO_IN, AUDIO_OUT):
            rate = int.from_bytes(data[:3], "little")
            if rate not in (44100, 48000, 88200, 96000):
                return None
            if index == AUDIO_IN:
                self.rate_in = rate
                self.armed_after_rate = False
                if self.recorded:
                    self.wire = self.recorded
                    return b""
                period = rate // 100
                frames = [encode_capture_frame(
                    [capture_sample(c, n, rate) for c in range(4)], self.noise)
                    for n in range(period)]
                self.wire = b"".join(frames) * 8  # whole number of 512-byte blocks
            else:
                self.rate_out = rate
            print(f"[mixer] endpoint 0x{index:02x} set to {rate} Hz", flush=True)
            return b""
        if rt == 0xA2 and req == 0x81 and index in (AUDIO_IN, AUDIO_OUT):
            rate = self.rate_in if index == AUDIO_IN else self.rate_out
            return (rate or 48000).to_bytes(3, "little")[:length]
        self.problem(f"unknown request {setup.hex()}")
        return None

    # Each data endpoint method returns (time of completion, function making the answer).

    def audio_in(self, now, length):
        if not self.armed_after_rate:
            self.problem("capture started before rate was set and the engine armed")
            return None
        if self.halted:
            return None
        if self.t0 is None:
            self.t0, self.streaming = now, True
        first = self.captured
        self.captured += length // 64
        behind = (now - self.t0) * self.clock() - self.captured
        if behind > 0.05 * self.clock():
            self.problem("capture data lost: the host asked too late")
        off = first * 64 % len(self.wire)
        data = self.wire[off:off + length]
        while len(data) < length:
            data += self.wire[:length - len(data)]
        return self.t0 + self.captured / self.clock(), lambda: data

    def feedback(self, now, packets):
        start = max(self.busy_until.get(FEEDBACK_IN, now), now)
        self.busy_until[FEEDBACK_IN] = start + packets / 1000
        per_ms = self.clock() / 1000

        def answer():
            out = []
            for _ in range(packets):
                i = self.fb_index
                self.fb_index += 1
                if self.halted:
                    out.append(b"")
                    continue
                out.append(bytes(int((j + 1) * per_ms) - int(j * per_ms)
                                 for j in (i, i - 1, i - 2)))
            return out
        return start + packets / 1000, answer

    def audio_out(self, now, packets, data):
        for p in packets:
            if p > OUT_MAX_PACKET or p % 12:
                self.problem(f"bad playback packet of {p} bytes")
        duration = len(packets) / 8000
        start = self.busy_until.get(AUDIO_OUT, now)
        if start < now:
            # The computer sent nothing for a moment. A real console stops: no more input, empty
            # feedback, output swallowed, until its alternate setting is selected again.
            self.gaps += 1
            if self.halt and not self.halted:
                self.halted = True
                print("[mixer] ran dry and stopped", flush=True)
            start = now
            self.play_t0 = None
        if self.play_t0 is None:
            self.play_t0, self.play_first = start, self.received + self.queued
            self.levels = []
        self.queued += len(data) // 12
        self.busy_until[AUDIO_OUT] = start + duration

        def answer():
            if self.halted:
                return
            self.played.append(data)
            n = len(data) // 12
            self.received += n
            self.queued -= n
            if self.play_t0 is not None and start >= self.play_t0:
                used = (start + duration - self.play_t0) * self.clock()
                self.levels.append(self.received - self.play_first - used)
                settled = self.levels[30:]  # feedback takes effect after 40 ms
                if settled and len(settled) * duration > self.steady[0]:
                    self.steady = (round(len(settled) * duration, 2),
                                   round(max(settled) - min(settled), 1))
        return start + duration, answer

    def heard(self):
        """What the console received on its four USB inputs during the last moments."""
        rate = self.rate_out or 48000
        raw = b"".join(list(self.played)[-60:])[-12 * rate // 10:]
        channels = decode_playback(raw)
        levels = [tones_in(ch, rate) for ch in channels]
        return {
            "tones_hz": [[f for f, v in zip(TONES, lv) if v > 0.02] for lv in levels],
            "levels": [[round(v, 3) for v in lv] for lv in levels],
            "pitch_hz": [pitch(ch, rate) for ch in channels],
            "rate": rate, "frames_received": self.received, "playback_gaps": self.gaps,
            "longest_without_gap_s": self.steady[0], "buffer_drift_frames": self.steady[1],
            "problems": dict(self.problems),
        }


def recv_exact(sock, n):
    buf = b""
    while len(buf) < n:
        part = sock.recv(n - len(buf))
        if not part:
            raise ConnectionError("unplugged")
        buf += part
    return buf


def usbip_device():
    v, p, bcd = struct.unpack_from("<HHH", DEVICE_DESC, 8)
    return struct.pack(">256s32sIIIHHHBBBBBB", b"/sim/1-1", b"1-1", 1, 2, 3, v, p, bcd,
                       0xFF, 0xFF, 0xFF, 1, 1, 2)


class Connection:
    def __init__(self, sock, mixer):
        self.sock, self.mixer = sock, mixer
        self.pending, self.order, self.parked = [], 0, {}
        version, code, _ = struct.unpack(">HHI", recv_exact(sock, 8))
        if code != 0x8003:
            raise ConnectionError("only `usbip attach` is supported")
        recv_exact(sock, 32)
        sock.sendall(struct.pack(">HHI", version, 3, 0) + usbip_device())

    def reply(self, seq, status, actual, payload=b"", iso=None):
        descs, errors = b"", 0
        for off, length, got in iso or ():
            descs += struct.pack(">IIIi", off, length, got, 0)
        self.sock.sendall(struct.pack(">IIIIIiiiii8x", 3, seq, 0, 0, 0, status, actual, 0,
                                      len(iso) if iso is not None else -1, errors)
                          + payload + descs)

    def schedule(self, seq, due, finish):
        self.order += 1
        self.parked[seq] = finish
        heapq.heappush(self.pending, (due, self.order, seq))

    def handle(self):
        head = recv_exact(self.sock, 48)
        cmd, seq, _, is_in, ep = struct.unpack_from(">IIIII", head)
        if cmd == 2:
            victim, = struct.unpack_from(">I", head, 20)
            found = self.parked.pop(victim, None)
            self.sock.sendall(struct.pack(">IIIIIi24x", 4, seq, 0, 0, 0,
                                          -ECONNRESET if found else 0))
            return
        _, length, _, npkt, _ = struct.unpack_from(">IiiiI", head, 20)
        setup = head[40:48]
        data = b"" if is_in else recv_exact(self.sock, length)
        iso = []
        if ep in (AUDIO_OUT & 15, FEEDBACK_IN & 15) and npkt > 0:
            raw = recv_exact(self.sock, 16 * npkt)
            iso = [struct.unpack_from(">II", raw, 16 * i) for i in range(npkt)]
        now, m = time.monotonic(), self.mixer
        addr = ep | (0x80 if is_in else 0)

        if ep == 0:
            answer = m.control(setup, data)
            if answer is None:
                self.reply(seq, -EPIPE, 0)
            else:
                self.reply(seq, 0, len(answer) if is_in else length, answer if is_in else b"")
        elif addr == AUDIO_IN:
            r = m.audio_in(now, length)
            if r is None:
                self.parked[seq] = lambda: None  # like a console that never sends
                return
            self.schedule(seq, r[0], lambda d=r[1]: self.reply(seq, 0, length, d()))
        elif addr == FEEDBACK_IN:
            due, make = m.feedback(now, npkt)

            def finish():
                pk = make()
                self.reply(seq, 0, sum(map(len, pk)), b"".join(pk),
                           [(o, n, len(p)) for (o, n), p in zip(iso, pk)])
            self.schedule(seq, due, finish)
        elif addr == AUDIO_OUT:
            due, make = m.audio_out(now, [n for _, n in iso], data)

            def finish():
                make()
                self.reply(seq, 0, length, iso=[(o, n, n) for o, n in iso])
            self.schedule(seq, due, finish)
        elif addr == MIDI_IN:
            self.parked[seq] = lambda: None  # nobody plays the keyboard
        elif addr == MIDI_OUT:
            self.schedule(seq, now + 0.001, lambda: self.reply(seq, 0, length))
        else:
            m.problem(f"transfer on unknown endpoint 0x{addr:02x}")
            self.reply(seq, -EPIPE, 0)

    def run_due(self):
        while self.pending and self.pending[0][0] <= time.monotonic():
            seq = heapq.heappop(self.pending)[2]
            finish = self.parked.pop(seq, None)
            if finish:
                finish()
        return max(self.pending[0][0] - time.monotonic(), 0) if self.pending else 1.0


def listen(host, port):
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind((host, port))
    s.listen()
    return s


def serve(args):
    mixer = Mixer(args.ppm, Path(args.replay).read_bytes() if args.replay else None,
                  args.halt)
    usb, ctl = listen(args.host, args.port), listen(args.host, args.control_port)
    conn = None
    print(f"[mixer] ready on {args.host}:{args.port}, clock {args.ppm:+} ppm", flush=True)
    while True:
        wait = conn.run_due() if conn else None
        socks = [ctl, conn.sock if conn else usb]
        for s in select.select(socks, [], [], wait)[0]:
            if s is ctl:
                c = ctl.accept()[0]
                c.sendall(json.dumps(mixer.heard()).encode())
                c.close()
                continue
            try:
                if s is usb:
                    c = usb.accept()[0]
                    c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    mixer.reset()
                    conn = Connection(c, mixer)
                    print("[mixer] plugged in", flush=True)
                else:
                    conn.handle()
            except (ConnectionError, OSError) as e:
                print(f"[mixer] {e}", flush=True)
                conn = None


def attach(args):
    s = socket.create_connection((args.host, args.port))
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    s.sendall(struct.pack(">HHI32s", 0x0111, 0x8003, 0, b"1-1"))
    recv_exact(s, 8 + 312)
    # Port 0, device id 1-2, speed 3 = USB 2.0 High-Speed. The kernel keeps the connection.
    Path("/sys/devices/platform/vhci_hcd.0/attach").write_text(f"0 {s.fileno()} {1 << 16 | 2} 3")


def heard(args):
    with socket.create_connection((args.host, args.control_port)) as s:
        r = json.loads(b"".join(iter(lambda: s.recv(65536), b"")))
    for name, tones in zip(CHANNELS, r["tones_hz"]):
        print(f"{name}: {', '.join(f'{t} Hz' for t in tones) or '-'}")
    print({k: v for k, v in r.items() if k not in ("tones_hz", "levels", "pitch_hz")})


def selftest(args):
    """Runs the codecs of the original Windows driver on what this simulator sends and expects."""
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "analysis"))
    import emulate_golden as win
    drv, rnd = win.Driver(args.driver), random.Random(2)
    for _ in range(200):
        frames = [[rnd.randrange(-1 << 23, 1 << 23) for _ in range(4)] for _ in range(8)]
        flat = struct.pack("<32i", *(s << 8 for f in frames for s in f))
        wire = b"".join(encode_capture_frame(f, rnd) for f in frames)
        got = drv.codec(win.DMA_DECODE_16_TO_4, wire, struct.pack("<QQ", win.SRC, win.DST), 128)
        assert got == flat, "the Windows driver decodes our capture data differently"
        out = drv.codec(win.USB_ENCODE_24_STD, flat,
                        struct.pack("<QQQ", win.DST, win.SRC, 32), 96)
        assert decode_playback(out) == [list(c) for c in zip(*frames)], \
            "we decode the playback data of the Windows driver differently"
    print("OK: the original Windows codecs agree with the simulator on all 4 channels, both ways")


def extract(args):
    """Takes the capture data that a real mixer sent out of a USBPcap recording (.pcap).

    Writes OUT.bulk for `serve --replay` and OUT.s24, the same audio decoded by the original
    Windows code, for `check.py --replayed`.
    """
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "analysis"))
    import emulate_golden as win
    raw = Path(args.pcap).read_bytes()
    if raw[:4] != b"\xd4\xc3\xb2\xa1" or struct.unpack_from("<I", raw, 20)[0] != 249:
        sys.exit("not a USBPcap .pcap file")
    pos, parts = 24, []
    while pos + 16 <= len(raw):
        size, = struct.unpack_from("<I", raw, pos + 8)
        packet = raw[pos + 16:pos + 16 + size]
        pos += 16 + size
        if packet[21] == AUDIO_IN and packet[16] & 1:
            parts.append(packet[struct.unpack_from("<H", packet)[0]:])
    first = int(args.start * args.rate) // 8 * 512
    wire = b"".join(parts)[first:first + int(args.seconds * args.rate) // 8 * 512]
    wire = wire[:len(wire) // 512 * 512]
    drv, ctx = win.Driver(args.driver), struct.pack("<QQ", win.SRC, win.DST)
    audio = bytearray()
    for i in range(0, len(wire), 512):
        s32 = drv.codec(win.DMA_DECODE_16_TO_4, wire[i:i + 512], ctx, 128)
        audio += b"".join(s32[j + 1:j + 4] for j in range(0, 128, 4))
    Path(args.out + ".bulk").write_bytes(wire)
    Path(args.out + ".s24").write_bytes(audio)
    peaks = [max(map(abs, ch), default=0) for ch in decode_playback(bytes(audio))]
    print(f"{len(audio) // 12} frames, peaks of inputs 1-4 in dBFS:",
          [round(20 * math.log10(max(p, 1) / 0x800000), 1) for p in peaks])


def main():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=USBIP_PORT)
    p.add_argument("--control-port", type=int, default=CONTROL_PORT)
    sub = p.add_subparsers(required=True)
    c = sub.add_parser("serve")
    c.add_argument("--ppm", type=float, default=300, help="clock error of the console's crystal")
    c.add_argument("--replay", metavar="FILE.bulk", help="send this instead of the test tones")
    c.add_argument("--halt", action="store_true",
                   help="stop when playback runs dry, as a real mixer does")
    c.set_defaults(run=serve)
    sub.add_parser("attach").set_defaults(run=attach)
    sub.add_parser("heard").set_defaults(run=heard)
    c = sub.add_parser("selftest")
    c.add_argument("driver")
    c.set_defaults(run=selftest)
    c = sub.add_parser("extract", help="use a USBPcap recording of a real mixer")
    c.add_argument("pcap")
    c.add_argument("driver", help="dyncrd_u.sys")
    c.add_argument("out")
    c.add_argument("--rate", type=int, default=48000)
    c.add_argument("--start", type=float, default=0, help="seconds")
    c.add_argument("--seconds", type=float, default=5)
    c.set_defaults(run=extract)
    args = p.parse_args()
    args.run(args)


if __name__ == "__main__":
    main()
