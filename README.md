# Dynacord USB Audio & MIDI Driver for Linux (`dynacord-usb-linux`)

Clean-room reverse engineering and open-source Linux driver (in **Rust**) for the **Dynacord PowerMate 3** and **CMS 3** series integrated USB Digital Audio & MIDI Interface (**USB `VID 0x0562`, `PID 0x03EB`**).

> **Why is a dedicated driver needed?**  
> Although the Dynacord PowerMate 3 / CMS 3 interface uses UAC1 sample-rate requests, it is built on a proprietary Ploytec GmbH (`usb-audio.de`) USB 2.0 protocol that Linux's generic `snd-usb-audio` cannot drive in 4×4 High-Speed mode:
> - **Audio IN (USB 2.0):** Bulk IN transport carrying zero-header 512-byte blocks of **bit-transposed I2S** captures (4 channels, 24-bit), armed via vendor EP0 request `bRequest = 0x49` (`PTAJRQ_INPUT_SELECT_REQ`).
> - **Audio OUT (USB 2.0):** Isochronous OUT (`S24_3LE`, 4 channels) synchronized by a **proprietary Ploytec 4-byte Isochronous IN feedback pipe** (direct integer frame counts + previous-frame error recovery, not UAC1 10.14 / UAC2 16.16).
> - **Dual-Port MIDI (`M4_M4_C1`):** Fixed 9-byte packets (`4 B Port 1 + 4 B Port 2 + 1 B C-Port`, padded with `0xFD`) with host-side UART baud pacing (`3.1211 B/packet`) multiplexing **`DYNACORD USB-MIDI`** and **`DYNACORD SystemCtrl`**.

---

## Project Status

- [x] **Step 1 — Reverse Engineering & Protocol Specification (Complete)**
  - Full static disassembly and protocol analysis of the official Windows x64 driver stack (`2.9.95.2`, Nov 2019).
  - Publication-grade wire-protocol specification: [`docs/dynacord_usb_audio_technical_paper.md`](docs/dynacord_usb_audio_technical_paper.md).
  - Reproducible disassembly scripts, decoded codec listings, and string dumps in [`analysis/`](analysis/).
  - Unpacked official Windows driver binaries and INF descriptors preserved directly in [`vendor/windows-driver-2.9.95.2/`](vendor/windows-driver-2.9.95.2/) so any contributor can immediately inspect them without re-extracting archives.
- [ ] **Step 2 — Linux Rust Driver Implementation (Next)**
  - `dynacord-proto` (`#![no_std]` core crate): bit-transposed I2S Bulk IN decoder, `S24_3LE` Isochronous encoder/decoder, Ploytec feedback tracker & 8-microframe scheduler, `M4_M4_C1` dual-port MIDI framer + 256-entry UART pacer, and EP0 control request builders with golden-vector unit tests.
  - `dynacord-usb` (distro-agnostic userspace Linux driver & diagnostic CLI):
    - **Direct Linux `usbdevfs` async URB engine** (Isochronous OUT/IN, Bulk IN/OUT, Interrupt IN/OUT, Control EP0 — zero `libusb` dependency, no kernel module compilation or DKMS, cannot crash or break the host OS).
    - **PipeWire native audio backend** (`libpipewire-0.3`): 4 capture channels (`MAS-L / MON 1`, `MAS-R / MON 2`, `AUX 1`, `AUX 2`) + 4 playback channels (`USB 1..4`) visible automatically to PipeWire, PulseAudio, JACK (`pipewire-jack`), and ALSA apps.
    - **ALSA Sequencer MIDI backend** (`libasound2`): exposes both `DYNACORD USB-MIDI` and `DYNACORD SystemCtrl` ports.
    - **Safe, trivial install/uninstall**: single binary + `udev` rule + `systemd --user` service.
    - **Built-in hardware bring-up CLI**: `dynacord-usb doctor` (full descriptor dump + EP0 health check), `dynacord-usb test-tone` (standalone 4×4 sine/WAV loopback verifier), and `dynacord-usb midi-monitor`.

---

## Repository Layout

```text
.
├── README.md
├── LICENSE                                      # MIT license for original docs, scripts, and Rust code
├── docs/
│   └── dynacord_usb_audio_technical_paper.md    # Complete reverse-engineering technical specification
├── analysis/
│   ├── re_tools.py                              # x64 PE/Capstone disassembly & xref helper
│   ├── dmaDecode16To04.asm                      # Decoded USB 2.0 Bulk IN bit-transposed I2S codec
│   ├── usbEncode24STD.asm                       # Decoded Isochronous OUT S24_3LE encoder
│   ├── dyncrd_u.sys.strings.txt                 # Virtual-addressed string table (core USB driver)
│   ├── dyncrd_a.sys.strings.txt                 # Virtual-addressed string table (WDM audio shim)
│   ├── dyncrd_m.sys.strings.txt                 # Virtual-addressed string table (DirectMusic MIDI shim)
│   └── dyncrd_x64.dll.strings.txt               # Virtual-addressed string table (ASIO COM server)
└── vendor/
    ├── README.md                                # Provenance and directory guide
    ├── SHA256SUMS.txt                           # Integrity checksums of reference binaries
    ├── ReadMe_USB-driver WIN10.pdf              # Official Dynacord Windows driver release notes
    └── windows-driver-2.9.95.2/                 # Unpacked official Windows driver files (x64, x64_Win10, x86, x86_Win10)
```

---

## Hardware Capabilities Summary (`VID 0x0562`, `PID 0x03EB`)

| Mode | Channels | Sample Depth | Sample Rates | Audio Transport | MIDI Transport |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **USB 2.0 High-Speed** | 4 IN / 4 OUT | 24-bit signed | 44.1 / 48 / 88.2 / 96 kHz | Bulk IN (bit-transposed I2S) + Isoc OUT (`S24_3LE`) + Isoc IN Feedback | 2 ports (`M4_M4_C1`, 9-byte packets) |
| **USB 1.1 Full-Speed** | 2 IN / 2 OUT | 24-bit signed | 44.1 / 48 kHz | Isoc IN (`S24_3LE`) + Isoc OUT (`S24_3LE`) | 2 ports (`M4_M4_C1`, 9-byte packets) |

See [`docs/dynacord_usb_audio_technical_paper.md`](docs/dynacord_usb_audio_technical_paper.md) for every USB request, bitfield, frame layout, timing constraint, and error-recovery path.

---

## Continuing or Verifying the Reverse Engineering

All reference Windows driver binaries are already extracted under [`vendor/windows-driver-2.9.95.2/`](vendor/windows-driver-2.9.95.2/). To inspect any function or cross-reference using [`analysis/re_tools.py`](analysis/re_tools.py):

```bash
# Install Python disassembly dependencies (Debian/Ubuntu example)
sudo apt-get install python3-pefile python3-capstone

# Disassemble any function or find cross-references in dyncrd_u.sys
python3 analysis/re_tools.py vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_u.sys dis 0x800051750
python3 analysis/re_tools.py vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_u.sys xref 0x800051750
```

---

## License & Provenance

- All original documentation, analysis scripts, and Rust source code in this repository are licensed under the **MIT License** (see [`LICENSE`](LICENSE)).
- The extracted files under [`vendor/`](vendor/) come unmodified from the official publicly distributed Windows driver package by **Dynacord / Bosch Communications** and **Ploytec GmbH (`usb-audio.de`)** (`v2.9.95.2`, archive `612b70-wbb841.zip`), archived solely as an interoperability reference so contributors can verify and continue clean-room Linux driver development. All trademarks and copyrights in the vendor binaries belong to their respective owners.
