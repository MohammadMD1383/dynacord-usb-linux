# Simulated mixer

Tests the finished driver without a mixer. `mixer_sim.py` behaves like the USB side of a PowerMate 3 / CMS 3 and is plugged into a real Linux kernel over USB/IP, so the unmodified driver uses the same kernel USB code as with real hardware.

| Command | What it checks |
| :--- | :--- |
| `mixer_sim.py selftest <dyncrd_u.sys>` | The simulator's data formats against the original Windows driver code |
| `run_in_vm.sh <kernel_root> <dynacord-usb>` | Everything in `check.py`, in a throwaway virtual machine: all four channels at every sample rate, and every PipeWire device |
| `mixer_sim.py extract <file.pcap> <dyncrd_u.sys> <out>`, then `REPLAY=<out>.bulk run_in_vm.sh ... --replayed <out>.s24` | The driver with audio recorded from a real mixer |

`<dyncrd_u.sys>` is in `vendor/windows-driver-2.9.95.2/x64_Win10/`. `selftest` and `extract` need `pip install unicorn pefile`. The header of `run_in_vm.sh` explains `<kernel_root>`.

With `HALT=1`, the mixer behaves as a real one when the driver is late: it stops completely until the driver starts it again. This is off by default because a virtual machine without KVM is late all the time.

To use the simulated mixer on your own desktop, with your own recording app:

```bash
python3 tests/vm/mixer_sim.py serve --halt             # keep running
sudo modprobe vhci-hcd
sudo python3 tests/vm/mixer_sim.py attach
dynacord-usb run
python3 tests/vm/mixer_sim.py heard                    # tones the mixer receives on USB 1-4
```

Inputs 1-4 then carry 500, 1100, 1700 and 2300 Hz.

## Where the behaviour comes from

- **Real mixer, doctor report of 2026-12-24:** all USB descriptors, firmware answer, `0x49` register.
- **Original Windows driver:** audio data formats, start order.
- **Recordings of a real CMS 600-3 with the Windows driver** ([dominics/dynacord-cms-pcap](https://github.com/dominics/dynacord-cms-pcap), not included here: no licence): same descriptors, same start order, 3-byte clock feedback, and live audio on all four inputs.

## What it cannot show

- Sound quality, noise, and what the mixer does with USB 1-4 after receiving them.
- Dropouts and delay on a normal computer. Without KVM the virtual machine is too slow for steady audio, so the test looks at the channels, not at gaps.
- Hardware faults and firmware quirks that are not in the recordings.
