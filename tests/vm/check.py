#!/usr/bin/env python3
"""Checks every input and output of the driver against the simulated mixer.

Run it where the simulated mixer is plugged in and a PipeWire session is running:

    python3 check.py path/to/dynacord-usb [--host MIXER_ADDRESS] [--rate 48000]
"""
import argparse
import json
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import wave
from pathlib import Path

from mixer_sim import CONTROL_PORT, TONES, capture_sample, tones_in

INPUTS = {
    "dynacord_usb_capture_4ch": (0, 1, 2, 3), "dynacord_usb_capture": (0, 1),
    "dynacord_in_l": (0,), "dynacord_in_r": (1,), "dynacord_in_aux": (2, 3),
    "dynacord_in_aux1": (2,), "dynacord_in_aux2": (3,),
}
OUTPUTS = {
    "dynacord_usb_playback_4ch": (0, 1, 2, 3), "dynacord_usb_playback": (0, 1),
    "dynacord_out_1": (0,), "dynacord_out_2": (1,), "dynacord_out_34": (2, 3),
    "dynacord_out_3": (2,), "dynacord_out_4": (3,),
}
failures = []


def report(name, got, want):
    ok = got == want
    print(f"{'PASS' if ok else 'FAIL'}  {name}: {got}" + ("" if ok else f", wanted {want}"),
          flush=True)
    if not ok:
        failures.append(name)


def heard(host):
    with socket.create_connection((host, CONTROL_PORT)) as s:
        return json.loads(b"".join(iter(lambda: s.recv(65536), b"")))


def wav_data(path):
    """(channels, sample data) of a 24-bit WAV. Tolerates a header cut short by Ctrl-C."""
    raw = Path(path).read_bytes()
    pos = raw.index(b"fmt ") + 8
    channels, bits = (struct.unpack_from("<H", raw, pos + i)[0] for i in (2, 14))
    assert bits == 24, f"{bits}-bit WAV"
    return channels, raw[raw.index(b"data") + 8:]


def samples(data, channels):
    size = 3 * channels
    return [[int.from_bytes(data[i:i + 3], "little", signed=True)
             for i in range(3 * c, len(data) // size * size, size)] for c in range(channels)]


def direct_test(binary, host, rate, tmp, replayed=None):
    """The driver's own test mode, without PipeWire: every captured bit must be right."""
    wav = tmp / "direct.wav"
    p = subprocess.Popen([binary, "test-tone", "--rate", str(rate), "--seconds", "4",
                          "--freq", "400", "--wav", str(wav)],
                         stdout=subprocess.PIPE, text=True)
    time.sleep(3)
    h = heard(host)
    print(p.communicate()[0])
    report(f"direct {rate} Hz: pitch on USB 1-4", h["pitch_hz"], [400, 500, 600, 800])
    # Without clock feedback the level would run away by 0.3 ms per second (300 ppm).
    seconds, drift = h["longest_without_gap_s"], h["buffer_drift_frames"]
    report(f"direct {rate} Hz: in step with the mixer's clock ({drift} frames in {seconds} s)",
           seconds > 1 and drift < seconds * rate * 100e-6 + 6, True)
    data, period = wav_data(wav)[1], rate // 100
    data = data[12 * (rate * 30 // 1000):]  # the driver fades in during the first 30 ms
    if replayed:
        want = Path(replayed).read_bytes()
        start = (want + want).find(data[:1200])
        want = (want[start:] + want[:start]) * (len(data) // len(want) + 1)
        report(f"real mixer recording, {len(data) // 12} frames of 4 channels bit-identical",
               start >= 0 and data == want[:len(data)], True)
        return
    n = len(data) // (12 * period)
    tone = b"".join(capture_sample(c, i, rate).to_bytes(3, "little", signed=True)
                    for i in range(period) for c in range(4))
    start = (tone + tone).find(data[:12 * period])
    want = (tone[start:] + tone[:start]) * n
    if start < 0 or start % 12:
        wrong = "no match"
    elif data[:len(want)] == want:
        wrong = [0, 0, 0, 0]
    else:
        wrong = [sum(x != y for x, y in zip(g, w))
                 for g, w in zip(samples(data[:len(want)], 4), samples(want, 4))]
    report(f"direct {rate} Hz: wrong samples of {n * period} in channels 1-4", wrong,
           [0, 0, 0, 0])


def record(node, channels, rate, path, seconds):
    p = subprocess.Popen(["pw-cat", "--record", "--target", node, "--format", "s24",
                          "--rate", str(rate), "--channels", str(channels), str(path)])
    time.sleep(seconds)
    p.send_signal(signal.SIGINT)
    p.wait()


def main():
    a = argparse.ArgumentParser()
    a.add_argument("binary")
    a.add_argument("--host", default="127.0.0.1")
    a.add_argument("--rate", type=int, default=48000)
    a.add_argument("--only", choices=("direct", "devices"))
    a.add_argument("--replayed", metavar="FILE.s24",
                   help="the mixer runs with `serve --replay`; compare with this audio")
    a = a.parse_args()
    rate, period = a.rate, a.rate // 100
    tmp = Path(tempfile.mkdtemp())

    if a.replayed:
        direct_test(a.binary, a.host, rate, tmp, a.replayed)
        a.only = "none"
    for r in (44100, 48000, 88200, 96000) if a.only in (None, "direct") else ():
        direct_test(a.binary, a.host, r, tmp)
    if a.only in (None, "devices"):
        drv = subprocess.Popen([a.binary, "run", "--rate", str(rate), "--priority", "never"])
        time.sleep(8)
        for node, chans in INPUTS.items():
            record(node, len(chans), rate, tmp / "in.wav", 4)
            # The end of the recording, when the clocks have settled.
            n, data = wav_data(tmp / "in.wav")
            size = 3 * n
            data = data[:len(data) // size * size][-20 * period * size:]
            levels = [tones_in(c, rate) for c in samples(data, n)]
            report(f"record {node}", [[f for f, v in zip(TONES, lv) if v > .02] for lv in levels],
                   [[TONES[c]] for c in chans])
        for node, chans in OUTPUTS.items():
            with wave.open(str(tmp / "out.wav"), "wb") as w:
                w.setparams((len(chans), 3, rate, 0, "NONE", ""))
                w.writeframes(b"".join(capture_sample(c, i, rate).to_bytes(3, "little", signed=True)
                                       for i in range(period) for c in chans) * 1200)
            p = subprocess.Popen(["pw-cat", "--playback", "--target", node, str(tmp / "out.wav")])
            time.sleep(4)
            got = heard(a.host)["tones_hz"]
            p.send_signal(signal.SIGINT)
            p.wait()
            report(f"play {node}", got, [[TONES[c]] if c in chans else [] for c in range(4)])
        h = heard(a.host)
        print(h)
        drv.send_signal(signal.SIGINT)
        drv.wait()
    report("things a real mixer would not accept", heard(a.host)["problems"], {})
    print(f"\n{'ALL PASSED' if not failures else 'FAILED: ' + ', '.join(failures)}")
    sys.exit(bool(failures))


if __name__ == "__main__":
    main()
