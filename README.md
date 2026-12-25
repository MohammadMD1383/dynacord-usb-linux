# Dynacord USB Audio & MIDI Driver for Linux (`dynacord-usb-linux`)

[![CI](https://github.com/MohammadMD1383/dynacord-usb-linux/actions/workflows/ci.yml/badge.svg)](https://github.com/MohammadMD1383/dynacord-usb-linux/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/MohammadMD1383/dynacord-usb-linux?include_prereleases)](https://github.com/MohammadMD1383/dynacord-usb-linux/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Clean-room reverse engineering and open-source Linux userspace driver (in **Rust**) for the **Dynacord PowerMate 3** and **CMS 3** series integrated USB Digital Audio & MIDI Interface (**USB `VID 0x0562`, `PID 0x03EB`**).

> **Why is a dedicated driver needed?**  
> Although the Dynacord PowerMate 3 / CMS 3 interface uses UAC1 sample-rate requests, it is built on a proprietary Ploytec GmbH (`usb-audio.de`) USB 2.0 protocol that Linux's generic `snd-usb-audio` cannot drive in 4×4 High-Speed mode:
> - **Audio IN (USB 2.0):** Bulk IN transport carrying zero-header 512-byte blocks of **bit-transposed I2S** captures (4 channels, 24-bit), armed via vendor EP0 request `bRequest = 0x49` (`PTAJRQ_INPUT_SELECT_REQ`).
> - **Audio OUT (USB 2.0):** Isochronous OUT (`S24_3LE`, 4 channels) synchronized by a **proprietary Ploytec 3-byte Isochronous IN feedback pipe** (direct integer frame counts + previous-frame error recovery, not UAC1 10.14 / UAC2 16.16).
> - **Dual-Port MIDI (`M4_M4_C1`):** Fixed 9-byte packets (`4 B Port 1 + 4 B Port 2 + 1 B C-Port`, padded with `0xFD`) with host-side UART baud pacing (`3.1211 B/packet`) multiplexing **`DYNACORD USB-MIDI`** and **`DYNACORD SystemCtrl`**.

---

## Project Status

- [x] **Step 1 — Reverse Engineering & Protocol Specification (Complete)**
  - Complete static disassembly and wire-protocol specification: [`docs/dynacord_usb_audio_technical_paper.md`](docs/dynacord_usb_audio_technical_paper.md).
  - Reproducible disassembly tooling & decoded codecs in [`analysis/`](analysis/).
  - Extracted reference Windows driver (`v2.9.95.2`, Nov 2019) in [`vendor/windows-driver-2.9.95.2/`](vendor/windows-driver-2.9.95.2/).
- [x] **Step 2 — Linux Rust Driver, CI & Releases (Implemented — Ready for Hardware Testing)**
  - **`dynacord-proto`** (`#![no_std]` core crate, zero external deps): bit-transposed I2S Bulk IN decoder, `S24_3LE` Isochronous OUT/IN codec, Ploytec feedback parser + missed-packet repair + 8-microframe scheduler, `M4_M4_C1` dual-port MIDI framer + 256-entry UART pacer, USB descriptor parser & dynamic endpoint resolver, and EP0 control builders.
  - **`dynacord-usb`** (distro-agnostic userspace driver & hardware bring-up CLI):
    - **Direct Linux `usbdevfs` async URB engine** — no kernel module, no DKMS, no `libusb`, cannot panic or break your system if misconfigured or removed.
    - **Native PipeWire Audio (`libpipewire-0.3`)** — exposes 4-ch Capture (`MAS-L / MON 1`, `MAS-R / MON 2`, `AUX 1`, `AUX 2`) and 4-ch Playback (`USB 1..4`) on USB 2.0 (or 2×2 on USB 1.1), plus every channel and pair as its own mono/stereo device, automatically visible to PipeWire, PulseAudio, JACK (`pipewire-jack`), and ALSA apps.
    - **ALSA Sequencer Dual-Port MIDI (`libasound2`)** — exposes `DYNACORD USB-MIDI` and `DYNACORD SystemCtrl`.
    - **Optional ALSA Loopback fallback (`--backend alsa`)** for headless or non-PipeWire systems.
    - **Built-in hardware verification tools**: `doctor`, `test-tone` (standalone WAV + dBFS meter), `midi-monitor`, and `reset`.
  - **Automated CI & Releases**: tested on Ubuntu 22.04 (`x86_64`), Ubuntu 24.04 (`x86_64`), and ARM64 (`aarch64`) with prebuilt `.deb` packages and `.tar.gz` bundles published on [GitHub Releases](https://github.com/MohammadMD1383/dynacord-usb-linux/releases).

---

## Requirements & Installation (Distro-Agnostic)

### Option 1: Prebuilt `.deb` Package (Debian 12+ / Ubuntu 22.04+ / Mint / Pop!_OS)

Download `dynacord-usb_<version>_amd64.deb` (or `arm64.deb` on ARM64/Raspberry Pi) from [GitHub Releases](https://github.com/MohammadMD1383/dynacord-usb-linux/releases) and install cleanly with `apt`:

```bash
sudo apt install ./dynacord-usb_*_amd64.deb
```

The driver then starts by itself when you log in or connect the mixer. `systemctl --user mask --now dynacord-usb.service` turns that off for you. Remove the package anytime with `sudo apt remove dynacord-usb`.

**Ubuntu 22.04 and Linux Mint 21** use PulseAudio for sound, and the mixer's devices do not appear there until PipeWire takes over: `sudo apt install pipewire-pulse wireplumber`, then log out and in.

**You used `install.sh` before?** Those files hide the package. Run `./packaging/uninstall.sh` from the old archive first. `dynacord-usb doctor` lists what is left over.

### Option 2: Prebuilt Tarball (Any Linux Distro — Zero Compiler Needed)

Download `dynacord-usb-<tag>-linux-x86_64.tar.gz` (or `linux-aarch64.tar.gz`, or `*-no-pipewire.tar.gz` for headless/ALSA-only systems) from [GitHub Releases](https://github.com/MohammadMD1383/dynacord-usb-linux/releases):

```bash
tar -xzf dynacord-usb-*-linux-x86_64.tar.gz
cd dynacord-usb-*-linux-x86_64
./packaging/install.sh
```

Only runtime `libpipewire-0.3` and `libasound2` (pre-installed on almost every Linux desktop) are required.

### Option 3: Build from Source

Only standard system audio libraries and Rust (≥ 1.75) + `gcc` are required — **no `clang`, no `bindgen`, no `libusb`, no kernel headers**:

| Distribution | Install Build Dependencies |
| :--- | :--- |
| **Debian / Ubuntu / Mint / Pop!_OS** | `sudo apt install build-essential pkg-config libpipewire-0.3-dev libasound2-dev` |
| **Fedora / RHEL / Rocky** | `sudo dnf install gcc pkgconf-pkg-config pipewire-devel alsa-lib-devel` |
| **Arch / Manjaro / EndeavourOS** | `sudo pacman -S base-devel pkgconf pipewire alsa-lib` |
| **openSUSE** | `sudo zypper install gcc pkg-config pipewire-devel alsa-devel` |

*(Minimum recommended Linux: kernel ≥ 4.13, PipeWire ≥ 0.3.40 or ALSA `snd-aloop`, ALSA `snd-seq` for MIDI. For non-PipeWire/headless systems, build with `cargo build --release --no-default-features`.)*

```bash
git clone https://github.com/MohammadMD1383/dynacord-usb-linux.git
cd dynacord-usb-linux
./packaging/install.sh
```

What `install.sh` installs (and **nothing else**):
1. `/usr/local/bin/dynacord-usb`
2. `/etc/udev/rules.d/60-dynacord-usb.rules` (grants non-root USB access to `0562:03eb` without blacklisting `snd-usb-audio` globally)
3. `~/.config/systemd/user/dynacord-usb.service`, which is started and set to start at login

To completely remove everything with zero trace:

```bash
./packaging/uninstall.sh
```

---

## Control Center, Recorder & Health Log

New to the driver, or alone with the mixer? Follow [First day with the mixer](docs/first_day_with_the_mixer.md).

![Dynacord Control Center](docs/images/control-center.png)

The **Dynacord Control Center** is a window for the running driver: levels and clip lights of all channels, the recorder, every dropout with its time, and the settings. It is a separate package (`dynacord-control-center`) and needs libadwaita 1.5 (Ubuntu 24.04, Fedora 40, or later). From source: `apps/control-center/install.sh`. Closing the window changes nothing: the driver does all the work.

The same from a terminal:

| Command | |
| :--- | :--- |
| `dynacord-usb status [--watch] [--json]` | Levels, dropouts, delay, last events |
| `dynacord-usb record start` / `record stop` | Record all inputs, 24 bit, one WAV file per take |
| `dynacord-usb mark "Song 2"` | Marker in the recording (WAV cue point) |
| `dynacord-usb report --save report.txt` | Everything needed for a problem report |
| `dynacord-usb run --virtual` | Try the driver without a mixer |

- **The recorder sits inside the driver**, before PipeWire and any recording app, so a crash there does not touch it. It keeps the last 30 seconds from before you start it. If the mixer is unplugged for up to 30 seconds, the file goes on with silence of the same length, so it stays in time; after that a new file begins. After a crash or power failure the file is still readable up to the last 3 seconds. If the disk fails or is full, or a USB stick is pulled out, the recording goes on in your music folder and begins with the last seconds again. On FAT32 sticks a new part begins at 4 GB, without a gap. The computer does not go to sleep while it records. A text file next to each take lists its markers, peaks and problems. `config --record auto` records whenever the mixer is connected.
- **Health log:** `~/.local/state/dynacord-usb/health.log`
- **Own programs** can use the same [control socket](docs/control_socket.md).

### Console clock (experimental)

Normally the computer's sound clock leads and PipeWire converts the mixer's sound to it. With `dynacord-usb config --clock console` the mixer leads instead: no conversion, so 24-bit samples pass unchanged at 100 % volume, and there is less delay. Programs get the exact delay and can line up recorded tracks. All of this was only checked with the virtual mixer, whose clock and data format follow recordings of a real one. It needs PipeWire 1.0 or later.

---

## Real-Hardware Testing Checklist (PowerMate 3 / CMS 3)

**Connect it in this order: mixer off, USB cable in, mixer on.** Owners report that its USB part may not appear if the cable is connected later.

Run these commands in order the first time you connect a physical Dynacord console to Linux. Stop the background driver before (`systemctl --user stop dynacord-usb`):

### 1. Capture Full USB Descriptor & EP0 Diagnostic Log
```bash
lsusb -v -d 0562:03eb > lsusb-dynacord.txt
dynacord-usb doctor --save dynacord-doctor.log
```
This verifies USB speed (`HighSpeed` 480 Mbps vs `FullSpeed` 12 Mbps), dumps every raw descriptor byte, verifies dynamic endpoint resolution, reads firmware version (`bRequest = 0x56`), tests `PTAJRQ_INPUT_SELECT_REQ` (`bRequest = 0x49`), and verifies UAC1 `SET_CUR` 48 kHz.

### 2. Standalone 4×4 Audio Loopback Test (No PipeWire / DAW Needed)
```bash
dynacord-usb test-tone --rate 48000 --preset normal --seconds 8 --wav dynacord-capture.wav
```
- **Turn the USB channel faders and master down first**: this plays real tones into the console.
- Sends distinct sine tones directly to **`USB 1` (440 Hz)**, **`USB 2` (550 Hz)**, **`USB 3` (660 Hz)**, and **`USB 4` (880 Hz)** at `-30 dBFS`, with a fade-in.
- Simultaneously captures **`MAS-L / MON 1`**, **`MAS-R / MON 2`**, **`AUX 1`**, and **`AUX 2`** to `dynacord-capture.wav` while printing live 1-second feedback lock stats and peak dBFS meters.
- Also try `--rate 44100`, `--rate 88200`, and `--rate 96000` (USB 2.0 only) and `--preset highspeed` (1 ms) / `--preset relaxed` (5 ms).

### 3. Dual-Port MIDI Verification
```bash
dynacord-usb midi-monitor --seconds 20 --send-test-note
```
Monitors live raw hex bytes on both `DYNACORD USB-MIDI` (Port 1) and `DYNACORD SystemCtrl` (Port 2), and sends a C4 Note On / Note Off test message on Port 1.

### 4. Run Full Linux Audio + MIDI Driver
Run interactively in a terminal first:
```bash
dynacord-usb run --rate 48000 --preset normal
```
Every input and output can be selected on its own, in the desktop sound settings and in applications:

| Inputs | Outputs |
| :--- | :--- |
| `Dynacord IN L/R (stereo)` — everyday use | `Dynacord OUT L/R, USB 1-2 (stereo)` — everyday use |
| `Dynacord IN L (mono)`, `Dynacord IN R (mono)` | `Dynacord OUT L, USB 1 (mono)`, `Dynacord OUT R, USB 2 (mono)` |
| `Dynacord IN AUX 1-2 (stereo)` | `Dynacord OUT USB 3-4 (stereo)` |
| `Dynacord IN AUX 1 (mono)`, `Dynacord IN AUX 2 (mono)` | `Dynacord OUT USB 3 (mono)`, `Dynacord OUT USB 4 (mono)` |
| `Dynacord IN, all 4 channels (L, R, AUX 1, AUX 2)` — multitrack recording | `Dynacord OUT, all 4 channels (USB 1-4)` — multitrack playback |

- **96 kHz (or 88.2 / 44.1) all the way:** PipeWire runs at 48 kHz unless other rates are allowed. Create `~/.config/pipewire/pipewire.conf.d/rates.conf` with `context.properties = { default.clock.allowed-rates = [ 44100 48000 88200 96000 ] }` and log out and in.
- Set the block size of your recording app before you record. Changing it interrupts the audio.
- They can be used at the same time; several applications may share a channel.
- **Recording apps (DAWs):** use the *all 4 channels* devices. With JACK (`pw-jack <app>`) the ports are named `capture_L`, `capture_R`, `capture_AUX1`, `capture_AUX2` and `playback_USB1` to `playback_USB4`. Apps that use ALSA open the default device, so make the *all 4 channels* devices the default in the sound settings first.
- Prefer a shorter list? `dynacord-usb config --devices main` keeps only the two *all 4 channels* devices.

**Channels 3-4 depend on the console** (see "USB Record Routing" and "Digital Audio Interface" in the owner's manual):
- Inputs 3-4 always carry two console buses: **AUX 1 / AUX 2**, or **AUX / MON** on the CMS 600-3, where `AUX 2` in the names above means MON. They are silent until you turn up that send on a channel *and* the bus's master fader.
- Outputs 3-4 arrive at the second USB stereo input (Stereo 13-14 on the PowerMate 1000-3, 7-8 on the CMS 600-3). Raise its gain and fader.
- On the CMS 600-3, the *REC SEND & USB OUT* control sets the level of inputs 1-2.
- Inputs 1-2 carry Master L/R in *Live* or MON 1/2 in *Studio* USB record routing.

- **ALSA Sequencer MIDI (`aconnect -l`):** `Dynacord USB-MIDI` with ports `DYNACORD USB-MIDI` and `DYNACORD SystemCtrl`

The console runs on its own crystal. The driver measures the offset and lets PipeWire's resampler follow it, so playback and capture stay click-free; when it stops it prints the measured offset and the number of rebuffers (gaps).

**Settings:** like the Windows control panel, settings are saved and used by every command and the background service:
```bash
dynacord-usb config                     # show
dynacord-usb config --preset relaxed    # change and save
```
A running driver applies them at once. Available: `--rate`, `--preset`, `--quantum`, `--buffer <ms|auto>`, `--priority <ask|always|never>`, `--devices <all|main>`, `--clock <follow|console>`, `--margin <ms>`, `--repair <on|off>`, `--record <manual|auto>`, `--record-dir`, `--record-preroll <s>` and `--record-split <min>`. Options given to `run` apply to that run only.

**Busy computers:** no extra packages or realtime permissions are needed. The driver asks RTKit, which most desktops have, for realtime priority. It keeps 15 ms of audio queued with the default preset, and 24 ms without realtime priority, because the console stops completely when it runs dry. The driver then starts it again in about a third of a second; devices and recordings stay. If the computer is so busy that this happens, it asks for your password once (`pkexec`) to raise its own priority until it stops. Use `--priority never` to turn that off.

It runs in the background from login. After a manual installation without `install.sh`, or to see what it does:
```bash
systemctl --user enable --now dynacord-usb.service
journalctl --user -u dynacord-usb.service -f
```

*(Non-PipeWire systems: load `sudo modprobe snd-aloop` and run `dynacord-usb run --backend alsa`.)*

---

## Hardware Capabilities & Latency Presets

| Mode | Channels | Sample Depth | Sample Rates | Audio Transport | MIDI Transport |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **USB 2.0 High-Speed** | 4 IN / 4 OUT | 24-bit signed | 44.1 / 48 / 88.2 / 96 kHz | Bulk IN (bit-transposed I2S) + Isoc OUT (`S24_3LE`) + Isoc IN Feedback | 2 ports (`M4_M4_C1`, 9 B) |
| **USB 1.1 Full-Speed** | 2 IN / 2 OUT | 24-bit signed | 44.1 / 48 kHz | Isoc IN (`S24_3LE`) + Isoc OUT (`S24_3LE`) | 2 ports (`M4_M4_C1`, 9 B) |

Latency presets (`--preset`) match the official Control Panel (`CPLDynacordUSB.exe`):
`highspeed` (1 ms / 3 URBs), `rapid` (2 ms / 2 URBs), `fast` (2 ms / 3 URBs), `normal` (3 ms / 3 URBs, default), `relaxed-normal` (4 ms / 4 URBs), `relaxed` (5 ms / 4 URBs). In automatic mode `normal` queues 15 ms instead of the 9 ms of Windows. A shorter preset is used as it is: if the computer is late, the console stops for a moment.

---

## Repository Layout

```text
.
├── Cargo.toml                                   # Rust workspace
├── crates/
│   ├── dynacord-proto/                          # #![no_std] zero-dep wire protocol & codecs
│   └── dynacord-usb/                            # Linux usbdevfs + PipeWire + ALSA MIDI driver & CLI
├── apps/control-center/                         # GTK window for the driver (separate build)
├── tests/vm/                                    # Simulated mixer: tests the driver without hardware
├── packaging/
│   ├── 60-dynacord-usb.rules                    # Non-root udev rule for 0562:03eb
│   ├── dynacord-usb.service                     # systemd --user service unit
│   ├── install.sh                               # Safe distro-agnostic installer
│   └── uninstall.sh                             # Clean uninstaller
├── docs/
│   ├── first_day_with_the_mixer.md              # Step-by-step start and troubleshooting
│   ├── control_socket.md                        # JSON interface of the running driver
│   └── dynacord_usb_audio_technical_paper.md    # Complete reverse-engineering technical specification
├── analysis/                                    # Disassembly helper, golden-vector emulator, decoded ASM, string dumps
└── vendor/                                      # Extracted reference Windows driver v2.9.95.2 & PDF
```

---

## Reproducing the Reverse Engineering

All reference Windows driver binaries are pre-extracted under [`vendor/windows-driver-2.9.95.2/`](vendor/windows-driver-2.9.95.2/):

```bash
sudo apt-get install python3-pefile python3-capstone
python3 analysis/re_tools.py vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_u.sys dis 0x800051750
python3 analysis/re_tools.py vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_u.sys xref 0x800051750
```

---

## License & Provenance

- All original Rust code, documentation, packaging scripts, and analysis tools in this repository are licensed under the **MIT License** (see [`LICENSE`](LICENSE)).
- The extracted files under [`vendor/`](vendor/) come unmodified from the official publicly distributed Windows driver package by **Dynacord / Bosch Communications** and **Ploytec GmbH (`usb-audio.de`)** (`v2.9.95.2`), archived solely as an interoperability reference so contributors can verify and continue clean-room Linux driver development.
