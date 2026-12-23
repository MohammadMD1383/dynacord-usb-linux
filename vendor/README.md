# Reference Vendor Driver Files (Extracted)

This directory contains the unmodified extracted contents of the official Dynacord Windows USB Audio & MIDI driver package (`612b70-wbb841.zip`, Ploytec GmbH OEM stack version `2.9.95.2`, built `2019-11-25`) for the Dynacord PowerMate 3 / CMS 3 USB interface (`VID 0x0562`, `PID 0x03EB`).

Everything is pre-extracted so contributors do not need to unpack the outer `.zip` or inner 7-Zip SFX installer (`DYNACORD_USB-AUDIO_2.9.95.2.exe`):

- `ReadMe_USB-driver WIN10.pdf` — Official Dynacord release notes for PowerMate 3 and CMS 3.
- `windows-driver-2.9.95.2/x64_Win10/` — Primary 64-bit Windows 10 reference binaries analyzed in [`docs/dynacord_usb_audio_technical_paper.md`](../docs/dynacord_usb_audio_technical_paper.md):
  - `dyncrd_u.sys` (Core USB protocol & audio/MIDI streaming driver, `ImageBase = 0x800000000`)
  - `dyncrd_a.sys` (PortCls WDM Wave/Topology shim)
  - `dyncrd_m.sys` (PortCls DirectMusic 2-port MIDI shim)
  - `dyncrd_x64.dll` (64-bit ASIO COM server)
  - `CPLDynacordUSB.exe` (Control Panel v2.9.2)
  - `dyncrd_u.inf`, `dyncrd_a.INF`, `dyncrd_m.INF`
- `windows-driver-2.9.95.2/x64/`, `x86_Win10/`, `x86/` — Complete remaining architecture/OS directories from the installer.

> **Notice:** These unmodified binaries and documents are copyright Dynacord / Bosch Communications & Ploytec GmbH (`usb-audio.de`) and are archived solely as a reference for clean-room open-source Linux interoperability development.
