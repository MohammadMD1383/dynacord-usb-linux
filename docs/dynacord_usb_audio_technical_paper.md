# Reverse-Engineering Technical Specification: Dynacord USB Digital Audio & MIDI Interface (`VID 0x0562`, `PID 0x03EB`)

**Target Hardware:** Dynacord PowerMate 3 & CMS 3 Series Integrated USB Digital Audio / MIDI Interface  
**USB Identifiers:** `idVendor = 0x0562` (Dynacord / Bosch Communications), `idProduct = 0x03EB`  
**Analyzed Reference Driver:** Ploytec GmbH (`usb-audio.de`) Unified OEM Driver Stack for Dynacord, Version `2.9.95.2` (built `2019-11-25`)  
**Scope:** Clean-room wire-protocol interoperability specification for implementing an open-source Linux driver in Rust.

---

## 1. Executive Summary

The Dynacord PowerMate 3 / CMS 3 USB interface is a **non-class-compliant, vendor-proprietary USB audio and dual-port MIDI interface** built on a Ploytec GmbH (`usb-audio.de`) firmware/driver platform. While its sample-rate configuration borrows USB Audio Class 1.0 (`UAC1`) endpoint requests, the device cannot be operated by Linux's generic `snd-usb-audio` driver in USB 2.0 High-Speed mode for four fundamental protocol reasons uncovered by static analysis of the Windows x64 driver binaries:

1. **Hybrid Isochronous OUT + Bulk IN Audio Transport (USB 2.0 High-Speed):** Playback uses standard Isochronous OUT (`S24_3LE`), whereas 4-channel capture runs over a **Bulk IN** endpoint on Interface 1 Alt Setting 1 that must first be armed via a proprietary vendor control request (`bRequest = 0x49`, setting Bits 4 and 5).
2. **Bit-Transposed I2S Wire Encoding on USB 2.0 Audio IN:** Rather than packed PCM, USB 2.0 capture delivers zero-header 512-byte blocks (`8 frames × 64 bytes/frame`) containing raw, bit-plane-transposed I2S serial-port captures where channels `0/1` occupy bit plane `0` and channels `2/3` occupy bit plane `1` across two 32-byte L/R half-cycles.
3. **Proprietary Ploytec Isochronous Feedback Format:** Clock synchronization uses an Isochronous IN feedback pipe on Interface 1 Alt Setting 1 delivering 3-byte packets where `pkt[0]` (`int8_t`) is a direct integer count of audio frames for the next 1 ms (or packet) interval and `pkt[1]` (`int8_t`) carries the previous interval's count for missed-packet repair — incompatible with standard UAC1 `10.14` / UAC2 `16.16` fixed-point feedback.
4. **Proprietary 9-Byte Dual-Port MIDI Framing (`M4_M4_C1`):** Both MIDI ports (`DYNACORD USB-MIDI` and `DYNACORD SystemCtrl`) are multiplexed into fixed 9-byte transfers (`4 bytes Port 1 + 4 bytes Port 2 + 1 byte C-Port`, padded with `0xFD`) on Interface 0 Alt Setting 1, with host-side UART baud-rate pacing (`3.1211 bytes/packet` average) to prevent hardware TX FIFO overrun.

On **USB 1.1 Full-Speed**, the device falls back to a simpler 2-in / 2-out (`44.1 / 48 kHz`, 24-bit) mode using standard packed `S24_3LE` over Isochronous IN and Isochronous OUT, while retaining the same `M4_M4_C1` dual-port MIDI protocol.

There are **no UAC1 Feature Units or USB-controlled hardware DSP/mixer registers** for `0x0562:0x03EB`; all audio mixing, gain staging, EQ, and routing are performed on the physical console (with optional console telemetry/control exposed over MIDI Port 2, `DYNACORD SystemCtrl`).

---

## 2. Analyzed Package Inventory & Binary Architecture

### 2.1 Driver Package Inventory (`612b70-wbb841.zip`)

Extracting the archive yields [ReadMe_USB-driver WIN10.pdf](../vendor/ReadMe_USB-driver%20WIN10.pdf) and the 7-Zip SFX installer `DYNACORD_USB-AUDIO_2.9.95.2.exe`, which unpacks identical PE builds for `x64` and `x64_Win10` (verified via section-by-section comparison: `.text`, `.rdata`, `.data`, `.pdata`, `INIT`, `.rsrc`, and `.reloc` of `x64/dyncrd_u.sys` and `x64_Win10/dyncrd_u.sys` are bit-for-bit identical, differing only in their Authenticode signatures).

| Binary / File (`x64_Win10`) | Size (bytes) | SHA-256 Prefix | PE64 `ImageBase` | Build Timestamp (UTC) | Role |
| :--- | ---: | :--- | :--- | :--- | :--- |
| [dyncrd_u.sys](../vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_u.sys) | 642,152 | `3740c08795dcffd9` | `0x800000000` | `2019-11-25 22:01:10` | Core USB bus, protocol, audio/MIDI streaming & ring-buffer driver |
| [dyncrd_a.sys](../vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_a.sys) | 91,752 | `68b6909490640ac0` | `0x180000000` | `2019-11-25 22:01:13` | Windows PortCls WDM Wave/Topology shim (no direct USB I/O) |
| [dyncrd_m.sys](../vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_m.sys) | 60,008 | `84874067ac47c56b` | `0x180000000` | `2019-11-25 22:01:09` | Windows PortCls DirectMusic MIDI shim (2 ports; no direct USB I/O) |
| [dyncrd_x64.dll](../vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_x64.dll) | 822,664 | `194d3de20e03a84d` | `0x180000000` | `2019-11-25 22:11:03` | 64-bit ASIO COM server (`ASIO for DYNACORD USB-AUDIO`) |
| [CPLDynacordUSB.exe](../vendor/windows-driver-2.9.95.2/x64_Win10/CPLDynacordUSB.exe) | 3,320,200 | `e916713112a5cae4` | `0x140000000` | `2019-11-25 22:10:58` | MFC Control Panel (`Dynacord USB-Audio Control Panel V2.9.2`) |
| [dyncrd_u.inf](../vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_u.inf) | 1,427 | `7966c87e0f769b43` | — | `11/25/2019,2.9.95.2` | Binds `dyncrd_u.sys` to `USB\VID_0562&PID_03EB` |
| [dyncrd_a.INF](../vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_a.INF) | 3,444 | `7393c57654fceeba` | — | `11/25/2019,2.9.95.2` | Binds `dyncrd_a.sys` to `MEDIA\DYNACORD_USB_AUDIOADAPTER` |
| [dyncrd_m.INF](../vendor/windows-driver-2.9.95.2/x64_Win10/dyncrd_m.INF) | 3,715 | `884af88c540636b7` | — | `11/25/2019,2.9.95.2` | Binds `dyncrd_m.sys` to `USB\VID_0562&PID_03EB&MI_00` |

### 2.2 Windows Driver Stack Architecture

All USB protocol logic resides inside `dyncrd_u.sys` (1,004 `.pdata` functions, retaining rich `DbgPrint` diagnostic strings). Neither `dyncrd_a.sys` nor `dyncrd_m.sys` imports `USBD.SYS` or performs any VID/PID checks; they attach to child PDOs enumerated by `dyncrd_u.sys` and exchange audio/MIDI buffers through internal kernel IRP callbacks.

```mermaid
flowchart TD
    subgraph UserSpace["Windows User Space"]
        ASIO["dyncrd_x64.dll (ASIO COM Server)"]
        CPL["CPLDynacordUSB.exe (Control Panel v2.9.2)"]
        DAW["DAW / Audio & MIDI Apps"]
        DAW --> ASIO
        DAW --> WDMAPI["WinMM / WASAPI / DirectMusic"]
    end

    subgraph KernelSpace["Windows Kernel Space"]
        WDM["dyncrd_a.sys (PortCls Wave & Topology)"]
        MIDI["dyncrd_m.sys (PortCls MIDI: USB-MIDI & SystemCtrl)"]
        CORE["dyncrd_u.sys (Ploytec Core USB Engine)"]
        USBSTACK["Windows USBD / xHCI / EHCI Stack"]

        WDMAPI --> WDM
        WDMAPI --> MIDI
        ASIO -- "IOCTL via GUID {2c87d56a...}\\IO_ASIO" --> CORE
        CPL -- "IOCTL via GUID {2c87d56a...}\\CONTROL" --> CORE
        WDM -- "Internal IRP / Shared Ring Buffer" --> CORE
        MIDI -- "Internal IRP / 2-Port Byte FIFOs" --> CORE
        CORE -- "EP0 Control + Isoc OUT + Bulk IN + Feedback IN + MIDI IN/OUT" --> USBSTACK
    end

    HW["Dynacord PowerMate 3 / CMS 3 (USB VID 0x0562, PID 0x03EB)"]
    USBSTACK <--> HW
```

### 2.3 OEM Hardware Lock & Capability Predicates in `dyncrd_u.sys`

Because `dyncrd_u.sys` is compiled from Ploytec's unified multi-OEM driver codebase (containing dead-code branches for Tascam, Elektron, Roland, Creative, and other Ploytec-licensed interfaces), isolating exact Dynacord behavior requires evaluating every VID/PID predicate against `0x0562:0x03EB`.

In `fn_800050a50` (`0x8000515fe`), the driver enforces an XOR-obfuscated OEM lock before permitting operation:

```text
(idVendor  ^ 0x7F32AF29) == 0x7F32AA4B   // 0x0562
(idProduct ^ 0x7F32AF29) == 0x7F32ACC2   // 0x03EB
```

Exhaustive scanning of `.text` in `dyncrd_u.sys` located **9 code predicates** referencing `0x0562`/`0x03EB` (a 10th raw byte match at `0x80006192c` is the integer constant `0x56220` = 352,800 Hz). Their complete truth table for `0x0562:0x03EB` is:

| Function VA (`dyncrd_u.sys`) | Semantic Predicate | Value for `0x0562:0x03EB` | Effect on Protocol Behavior |
| :--- | :--- | :---: | :--- |
| `0x800036460` / `0x8000364b0` | `isPloytecDevice` | **TRUE** | Suspends active streaming before EP0 control requests; binds AJ MIDI onto `m_pcOutInterface`; issues `SETFREQ` in `resumeStreaming` |
| `0x800036510` / `0x800036560` | `hasAjMidiInUrbs` | **TRUE** | Allocates and runs 5 in-flight 9-byte AJ MIDI IN URBs (`inACR_M4_M4_C1`) |
| `0x800036a00` / `0x800036a50` | `fatalOnEp0Error` | **TRUE** | Calls `onHardwareDeviceFailure` if EP0 retries are exhausted |
| `0x80002b120` / `0x80002b170` | `hasNoDigitalSync` | **TRUE** | Skips external S/PDIF/digital clock-lock polling; forces Internal Clock (Bit 1 of `0x49` = `1`) |
| `0x8000372c0` / `0x800037320` | `isHybridIsocOutBulkIn` | **`bIsUSB2`** (`[dev+0x28b23e]`) | **TRUE on USB 2.0 HS** (Isochronous OUT + Bulk/DMA IN + Isochronous Feedback IN); **FALSE on USB 1.1 FS** (Isochronous OUT + Isochronous IN) |
| `0x80005aded` (in `selectConfiguration`) | Dynacord Bulk IN pipe routing | **TRUE** (USB 2.0 HS) | Routes Interface 1 Alt 1 Bulk IN to `mInterruptAudioIn.mpPipe` (`[dev+0x2988a8]`), activating `"Streaming: interrupt in, isoc out"` |
| `0x800037220` / `0x80001df80` | `isPloytecBulkDevice` | **FALSE** | Not a Bulk-OUT device; audio playback uses Isochronous OUT |
| `0x800046080` / `0x8000460d0` | `usesAjRegularMidiInterface` | **FALSE** | MIDI lives on Interface 0 Alt 1 (`m_pcOutInterface`), not a separate USB-MIDI interface |
| `0x800035d30`, `0x8000360a0`, `0x8000361d0`, `0x8000362b0`, `0x800036390`, `0x800037530` | Other OEM quirks (headered interrupt IN, Overbridge, XMOS, US-366, etc.) | **FALSE** | Disabled; zero-header DMA capture (`fn_800024cc0`) is always selected on USB 2.0 |

---

## 3. USB Configuration, Interface & Endpoint Topology

> [!NOTE]
> `dyncrd_u.sys` discovers endpoint addresses (`bEndpointAddress`), packet sizes (`wMaxPacketSize`), and polling intervals (`bInterval`) **dynamically** by parsing the device's USB Configuration Descriptor rather than hardcoding endpoint numbers. Exact numeric endpoint addresses (e.g., `0x05`, `0x86`) and `wMaxPacketSize` values should be captured with `lsusb -v -d 0562:03eb` on physical hardware during Step 2 bring-up, while our Rust driver should perform the same dynamic endpoint discovery by interface/alt-setting/transfer-type/direction so it works across all firmware revisions.

### 3.1 Configuration & Alternate Setting Activation

In `PGKernelDevice::selectConfiguration` (`0x80005a3e0`):
1. Select **Configuration index 0** (`bConfigurationValue = 1`).
2. Sleep **50 ms** (`fn_800001330(0x32)`).
3. Activate alternate settings and bind endpoints according to bus speed (`bIsUSB2` at `[dev + 0x28b23e]`):

### 3.2 USB 2.0 High-Speed Mode (`bIsUSB2 == 1`)

- **Audio Capabilities (`fn_800068c80`, `fn_80002f890`):** 4 channels IN, 4 channels OUT, 24-bit signed PCM; supported sample rates: **44,100 Hz, 48,000 Hz, 88,200 Hz, 96,000 Hz**.
- **Interface 0, Alt Setting 1 (`m_pcOutInterface` / `[dev + 0x28a0d8]`):**
  - **Audio OUT (`m_pcOutPipe`):** Isochronous OUT (`bmAttributes & 3 == 1`, `bEndpointAddress & 0x80 == 0`, `wMaxPacketSize >= 16`) — `fn_800062500`.
  - **MIDI OUT (`aj->mOutPipe` / `[aj + 0x93b0]`):** Bulk OUT (`bmAttributes & 3 == 2`, OUT), with fallback to Interrupt OUT (`bmAttributes & 3 == 3`, OUT) — `fn_80001a690`.
  - **MIDI IN (`aj->mInPipe` / `[aj + 0x93a8]`):** Interrupt IN (`bmAttributes & 3 == 3`, IN), with fallback to Bulk IN (`bmAttributes & 3 == 2`, IN) — `fn_80001a690`.
- **Interface 1, Alt Setting 1 (`m_pcInInterface` / `[dev + 0x28a0d0]`):**
  - **Audio IN (`mInterruptAudioIn.mpPipe` / `[dev + 0x2988a8]`):** Bulk IN (`bmAttributes & 3 == 2`, `bEndpointAddress & 0x80 == 0x80`) — `fn_800061fe0`, explicitly routed for `0x0562:0x03EB` at `0x80005aded`.
  - **Clock Feedback IN (`m_pcFeedbackPipe` / `[dev + 0x28a080]`):** Isochronous IN (`bmAttributes & 3 == 1`, `bEndpointAddress & 0x80 == 0x80`, `wMaxPacketSize >= 16`) — `fn_800062490`.

### 3.3 USB 1.1 Full-Speed Mode (`bIsUSB2 == 0`)

- **Audio Capabilities:** 2 channels IN, 2 channels OUT, 24-bit signed PCM; supported sample rates: **44,100 Hz, 48,000 Hz**.
- **Audio Streaming OUT Interface (`m_pcOutInterface`):** Standard UAC Audio Streaming OUT interface (`fn_800062aa0`), **Isochronous OUT** (`m_pcOutPipe`, `fn_800062d40`). Also hosts the AJ MIDI OUT and MIDI IN pipes (`fn_80001a690`).
- **Audio Streaming IN Interface (`m_pcInInterface`):** Standard UAC Audio Streaming IN interface (`fn_800062a00`), **Isochronous IN** (`m_pcInPipeIsoc`, `fn_800062cf0`).
- **Streaming Mode:** `"Streaming: isoc in, isoc out"` (`0x80003a806`).

### 3.4 Mode Comparison Summary

| Property | USB 2.0 High-Speed | USB 1.1 Full-Speed |
| :--- | :--- | :--- |
| Channels (IN / OUT) | 4 IN / 4 OUT | 2 IN / 2 OUT |
| Sample Rates (Hz) | `44100`, `48000`, `88200`, `96000` | `44100`, `48000` |
| Bit Depth | 24-bit signed | 24-bit signed |
| Audio IN Endpoint | Interface 1 Alt 1 — **Bulk IN** | Audio IN Interface — **Isochronous IN** |
| Audio IN Wire Format | Zero-header 512 B blocks, **bit-transposed I2S** | Packed **`S24_3LE`** (6 bytes/frame) |
| Audio OUT Endpoint | Interface 0 Alt 1 — **Isochronous OUT** | Audio OUT Interface — **Isochronous OUT** |
| Audio OUT Wire Format | Packed **`S24_3LE`** (12 bytes/frame) | Packed **`S24_3LE`** (6 bytes/frame) |
| Clock Feedback Endpoint | Interface 1 Alt 1 — **Isochronous IN** (3 B/pkt) | None: OUT packet sizes replay the received IN packet sizes (§6.4) |
| MIDI IN / OUT Endpoints | Interface 0 Alt 1 — Int/Bulk IN & Bulk/Int OUT | Interface 0 Alt 1 — Int/Bulk IN & Bulk/Int OUT |
| MIDI Wire Format | 9-byte **`M4_M4_C1`** (`0xFD` pad, `0xE0` C-port) | 9-byte **`M4_M4_C1`** (`0xFD` pad, `0xE0` C-port) |

---

## 4. EP0 USB Control Transfer Protocol

Every call site to `PGKernelDevice::deviceRequest` (`fn_800051750`) across `dyncrd_u.sys` and `PGIOCTL_STD_VENDOR_REQUEST` in `CPLDynacordUSB.exe` was audited against `0x0562:0x03EB`. Only **six** EP0 requests are ever issued to the Dynacord hardware:

| Operation | `bmRequestType` | `bRequest` | `wValue` | `wIndex` | `wLength` | Data Payload & Direction | Source VA |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- | :--- |
| **Input/Clock/DMA Selector GET** (`PTAJRQ_INPUT_SELECT_REQ`) | `0xC0` (IN \| Vendor \| Dev) | `0x49` (`'I'`) | `0x0000` | `0x0000` | `1` | Device → Host: 1-byte bitmask `sel` | `0x800022fb0`, `0x8000442c7` |
| **Input/Clock/DMA Selector SET** (`PTAJRQ_INPUT_SELECT_REQ`) | `0x40` (OUT \| Vendor \| Dev) | `0x49` (`'I'`) | `sel` (low byte) | `0x0000` | `0` | None (register value carried in `wValue`) | `0x80002308b`, `0x800044678` |
| **Sample Rate SET_CUR** (UAC1 EP) | `0x22` (OUT \| Class \| EP) | `0x01` | `0x0100` | `bEndpointAddress` | `3` | Host → Device: 24-bit LE Hz (see §4.2) | `0x80005035d` |
| **Sample Rate GET_CUR** (UAC1 EP) | `0xA2` (IN \| Class \| EP) | `0x81` | `0x0100` | `bEndpointAddress` | `3` | Device → Host: 24-bit LE Hz (see quirk §4.2) | `0x800052a97` |
| **Firmware Version GET** | `0xC0` (IN \| Vendor \| Dev) | `0x56` (`'V'`) | `0x0000` | `0x0000` | `8` | Device → Host: up to 8 bytes (see §4.3) | `CPL:0x1401c360d` |
| **Software Device Reset / Replug** | `0x40` (OUT \| Vendor \| Dev) | `0x72` (`'r'`) | `0x0000` | `0x0000` | `0` | None (triggers firmware soft-disconnect/re-enum) | `0x800055c1c` |

### 4.1 Ploytec Selector Register (`bRequest = 0x49`, `PTAJRQ_INPUT_SELECT_REQ`)

Always updated via **read-modify-write** (GET `0x49` → modify bits → SET `0x49`) to preserve firmware-default reserved bits:

| Bit | Mask | Meaning | Value for Dynacord `0x0562:0x03EB` |
| :---: | :---: | :--- | :--- |
| Bit 1 | `0x02` | Clock source select (`1` = Internal, `0` = External digital sync) | **`1`** (`updateAjInputSelector` @ `0x80004431d`, followed by **40 ms sleep**) |
| Bit 4 | `0x10` | USB 2.0 Bulk/DMA Audio IN engine enable | **`1`** (MUST be set before USB 2.0 Bulk IN streaming, `fn_800022f40` @ `0x80002302e`) |
| Bit 5 | `0x20` | DMA IN slot width (`1` = 16-slot / 64 B per frame when `inCh <= 16`; `0` = 32-slot / 128 B per frame) | **`1`** (Dynacord has 4 IN channels ≤ 16, `fn_800022f40` @ `0x800022fd0`) |

### 4.2 Sample Rate Control & 16-Bit Truncation Quirk

The driver sends `SET_CUR` (`0x22`, `0x01`, `wValue = 0x0100`, `wLength = 3`) to **both** the active Audio IN endpoint (`SETFREQ IN`) and the active Audio OUT endpoint (`SETFREQ OUT`) during both `PGDevice::startStreaming` (`0x800042383`, `0x800042815`) and `PGDevice::resumeStreaming` (`0x80003a0e4`, `0x80003a15b`):

| Sample Rate (Hz) | 24-bit LE Payload (`[b0, b1, b2]`) | Hex Value |
| ---: | :--- | :--- |
| 44,100 | `[0x44, 0xAC, 0x00]` | `0x00AC44` |
| 48,000 | `[0x80, 0xBB, 0x00]` | `0x00BB80` |
| 88,200 | `[0x88, 0x58, 0x01]` | `0x015888` |
| 96,000 | `[0x00, 0x77, 0x01]` | `0x017700` |

> [!WARNING]
> **Firmware `GET_CUR` 16-Bit Truncation Quirk (`fn_800052960` @ `0x800052b30`):** Ploytec firmware may return `b2 = 0x00` for rates above 65,535 Hz, truncating the 24-bit frequency to its low 16 bits. The driver explicitly repairs `0x005888 → 88,200 Hz` and `0x007700 → 96,000 Hz`.

### 4.3 Firmware Version Query (`bRequest = 0x56`)

Discovered in `CPLDynacordUSB.exe` (`fn_1401c34f0` @ `0x1401c35c6..0x1401c3721`): querying `0xC0 / 0x56 / 0x0000 / 0x0000 / len=8` returns a response buffer `buf[0..7]` decoded as:

- `major = buf[1]`
- `minor = buf[2] / 10`
- `patch = buf[2] % 10`
- `hw_rev = buf[0]`
- Displayed as `"%d.%d.%d"` (`major.minor.patch`) in the Control Panel's `Firmware Version` field.

### 4.4 Mandatory EP0 Firmware Quirks

> [!IMPORTANT]
> **Suspend-During-EP0 Quirk (`fn_800051750`):** Because `isPloytecDevice` (`0x800036460`) is `TRUE`, issuing EP0 control transfers while audio/MIDI endpoints are actively streaming can destabilize or stall the firmware. For every EP0 request other than software reset (`'r'`), the Windows driver first calls `PGDevice::suspendStreaming()` (cancel all URBs, wait for drain, sleep 50 ms), executes the EP0 transfer, and then calls `PGDevice::resumeStreaming()`.
>
> **STALL/CRC Retry Recovery:** `deviceRequest` retries up to `maxRetries` (`1..5`). Whenever an EP0 transfer fails with a USB error/STALL (`USBD_STATUS` with high bits `0xC0000000`), it issues a standard `GET_STATUS` (`bmRequestType = 0x80, bRequest = 0x00, wValue = 0, wIndex = 0, wLength = 2`) to the device before retrying.

---

## 5. Audio Streaming Wire Protocols

### 5.1 USB 2.0 High-Speed Audio IN (Bulk IN — Bit-Transposed I2S)

Before submitting the first Bulk IN URB, the driver performs a pipe reset (`USB::resetPipe` / `CLEAR_FEATURE(ENDPOINT_HALT)`). It keeps **4 Bulk IN URBs in flight**.

#### URB Transfer Size Calculation (`fn_8000244d0`)

Let $F_{\text{blk}}$ be `mFramesPerBlock`:
- $F_{\text{blk}} = 8$ frames when Bulk IN `wMaxPacketSize == 512` bytes (standard USB 2.0 HS bulk)
- $F_{\text{blk}} = 16$ frames when `wMaxPacketSize == 1024` bytes

Let $T_{\text{hb}} \in \{1, 2, 3, 4, 5\}$ be `mUSBHeartBeatTimeMS` (ms). Each Bulk IN URB requests `num_blocks * wMaxPacketSize` bytes, where:

$$\text{num\_blocks} = \left\lfloor \frac{\lfloor f_s \cdot T_{\text{hb}} / 1000 \rfloor}{F_{\text{blk}}} \right\rfloor$$

| Sample Rate ($f_s$) | $T_{\text{hb}} = 1\text{ ms}$ (blocks / bytes) | $T_{\text{hb}} = 2\text{ ms}$ (blocks / bytes) | $T_{\text{hb}} = 3\text{ ms}$ (blocks / bytes) | $T_{\text{hb}} = 4\text{ ms}$ (blocks / bytes) | $T_{\text{hb}} = 5\text{ ms}$ (blocks / bytes) |
| ---: | :---: | :---: | :---: | :---: | :---: |
| 44,100 Hz | 5 / 2,560 B (40 fr) | 11 / 5,632 B (88 fr) | 16 / 8,192 B (128 fr) | 22 / 11,264 B (176 fr) | 27 / 13,824 B (216 fr) |
| 48,000 Hz | 6 / 3,072 B (48 fr) | 12 / 6,144 B (96 fr) | 18 / 9,216 B (144 fr) | 24 / 12,288 B (192 fr) | 30 / 15,360 B (240 fr) |
| 88,200 Hz | 11 / 5,632 B (88 fr) | 22 / 11,264 B (176 fr) | 33 / 16,896 B (264 fr) | 44 / 22,528 B (352 fr) | 55 / 28,160 B (440 fr) |
| 96,000 Hz | 12 / 6,144 B (96 fr) | 24 / 12,288 B (192 fr) | 36 / 18,432 B (288 fr) | 48 / 24,576 B (384 fr) | 60 / 30,720 B (480 fr) |

*(Assumes standard USB 2.0 Bulk `wMaxPacketSize = 512` bytes, 8 frames per 512-byte block.)*

#### Bit-Transposed I2S Frame Layout (`dmaDecode16To04At32Bit` @ `0x800009220`)

The Bulk IN stream has **zero header bytes** (`fn_800024cc0` iterates `while (remaining >= 512)`). Each 512-byte block contains **8 consecutive 64-byte audio frames**. Each 64-byte frame represents one complete I2S LRCLK cycle captured in parallel across 8 data lines (1 byte per BCLK edge, 32 BCLKs per half-cycle):

```text
64-Byte Frame Layout (1 stereo-pair-group time instant = 4 audio channels):
┌────────────────────────────────────┬───────────────────┬────────────────────────────────────┬───────────────────┐
│ Bytes 0..23 (24 B): Left Half-Cycle│ Bytes 24..31 (8 B)│ Bytes 32..55 (24 B): Right Half-Cyc│ Bytes 56..63 (8 B)│
│  BCLK 0 (MSB) ... BCLK 23 (LSB)    │  Unused / Ignored │  BCLK 0 (MSB) ... BCLK 23 (LSB)    │  Unused / Ignored │
└────────────────────────────────────┴───────────────────┴────────────────────────────────────┴───────────────────┘
Each byte src[H + k] contains 1 bit per I2S data pin (bit planes p = 0..7):
  - Bit 0 (mask 0x01): H=0  -> Ch 0 (MAS-L / MON 1),  H=32 -> Ch 1 (MAS-R / MON 2)
  - Bit 1 (mask 0x02): H=0  -> Ch 2 (AUX 1),          H=32 -> Ch 3 (AUX 2)
  - Bits 2..7: Unused on 4-channel Dynacord hardware (ignored by dmaDecode16To04At32Bit)
```

For each channel, the 24-bit signed two's-complement sample is reconstructed MSB-first (`k = 0` is bit 23 / sign bit, `k = 23` is bit 0) and left-aligned to 32-bit `S32_LE` (bottom 8 bits `0x00`):

$$\text{sample}_{32}(H, p) = \left( \sum_{k=0}^{23} \left( \left(\text{src}[H + k] \gg p\right) \mathbin{\&} 1 \right) \cdot 2^{23 - k} \right) \ll 8$$

Where `(H, p)` maps to output channels as:
- **Ch 0 (`MAS-L / MON 1`):** `H = 0, p = 0`
- **Ch 1 (`MAS-R / MON 2`):** `H = 32, p = 0`
- **Ch 2 (`AUX 1`):** `H = 0, p = 1`
- **Ch 3 (`AUX 2`):** `H = 32, p = 1`

*(Verified instruction-by-instruction against [dmaDecode16To04.asm](../analysis/dmaDecode16To04.asm), `0x800009220..0x800009520`.)*

#### Reference Rust Decoder (`#![no_std]`-compatible)

```rust
/// Decodes one 512-byte USB 2.0 Bulk IN block (8 frames x 64 bytes) into
/// 8 interleaved 4-channel S32_LE (24-bit left-aligned) audio frames.
pub fn decode_dma_block_4ch(block: &[u8; 512], out_frames: &mut [[i32; 4]; 8]) {
    for (frame_idx, frame_bytes) in block.chunks_exact(64).enumerate() {
        let mut ch0: u32 = 0; // Left,  bit plane 0 (MAS-L / MON 1)
        let mut ch1: u32 = 0; // Right, bit plane 0 (MAS-R / MON 2)
        let mut ch2: u32 = 0; // Left,  bit plane 1 (AUX 1)
        let mut ch3: u32 = 0; // Right, bit plane 1 (AUX 2)

        for k in 0..24 {
            let l = frame_bytes[k] as u32;
            let r = frame_bytes[32 + k] as u32;
            ch0 = (ch0 << 1) | (l & 1);
            ch1 = (ch1 << 1) | (r & 1);
            ch2 = (ch2 << 1) | ((l >> 1) & 1);
            ch3 = (ch3 << 1) | ((r >> 1) & 1);
        }

        // Left-align 24-bit signed value into MSB of i32 (matches dmaDecode16To04At32Bit)
        out_frames[frame_idx] = [
            (ch0 << 8) as i32,
            (ch1 << 8) as i32,
            (ch2 << 8) as i32,
            (ch3 << 8) as i32,
        ];
    }
}
```

### 5.2 Audio OUT (Isochronous OUT — Packed `S24_3LE`)

Verified against [usbEncode24STD.asm](../analysis/usbEncode24STD.asm) (`0x8000812e0..0x8000813bd`):
- **Header:** Zero header bytes.
- **Sample Format:** Standard interleaved **24-bit signed little-endian PCM (`S24_3LE`)** — bytes `[1, 2, 3]` of each 32-bit left-aligned `i32` sample (`lsb = (s >> 8) & 0xFF`, `mid = (s >> 16) & 0xFF`, `msb = (s >> 24) & 0xFF`).
- **Frame Size:**
  - **USB 2.0 High-Speed:** 4 channels (`USB 1`, `USB 2`, `USB 3`, `USB 4`) = **12 bytes/frame**.
  - **USB 1.1 Full-Speed:** 2 channels = **6 bytes/frame**.
- **Isochronous URB Geometry (`fn_800041f90`, `fn_80003ab00`):**
  - `mUSBHeartBeatTimeMS` (`[dev + 0x9bc0]`): `1..5` ms (default `3` ms).
  - `mNumPacketsPerUrb` (`[dev + 0x9bc4]`):
    - USB 2.0 HS: `mUSBHeartBeatTimeMS * 8` (`8, 16, 24, 32, or 40` microframes/URB at 125 µs each).
    - USB 1.1 FS: `mUSBHeartBeatTimeMS` (`1..5` frames/URB at 1 ms each).
  - `mStreamingOMax` (`[dev + 0x9bd8]`): `2..4` concurrent in-flight Isochronous OUT URBs (default `3`).
- **Per-Microframe Packet Length:** Each microframe packet contains `n_frames * bytes_per_frame` bytes, where `n_frames` is dynamically supplied by the Ploytec feedback scheduler (`PGFramePatternObserver::getNextOutFrames()`, §6).

### 5.3 USB 1.1 Full-Speed Audio IN (Isochronous IN — Packed `S24_3LE`)

In USB 1.1 Full-Speed mode, `dyncrd_u.sys` selects `usbDecode24` (`0x800080330`):
- **Header:** Zero header bytes.
- **Sample Format:** Standard interleaved **24-bit signed little-endian PCM (`S24_3LE`)**, 2 channels = **6 bytes/frame**, unpacked into left-aligned `S32_LE` (`[0x00, b0, b1, b2]`).

---

## 6. Clock Synchronization & Proprietary Isochronous Feedback

The Dynacord hardware is the **clock master** (asynchronous Isochronous OUT). Rather than encoding a UAC1 `10.14` or UAC2 `16.16` fixed-point frequency, the Ploytec firmware transmits exact integer audio frame counts over the **Isochronous IN Feedback endpoint** on Interface 1 Alt Setting 1 (`m_pcFeedbackPipe`).

### 6.1 Feedback URB Configuration (`fn_800037850`, `fn_800037a30`)

- **In-flight depth:** 9 Isochronous IN URBs.
- **Packets per URB:** 5 packets.
- **Bytes per packet:** requested at the full `wMaxPacketSize` (`fn_80004cb80`); the device returns **3 bytes**. `fn_800053b70` counts a packet of any other length as an error, and more than 40 consecutive errors restart the stream. Only `pkt[0]` and `pkt[1]` carry data. The in-tree Linux driver `snd-usb-us144mkii` for the sibling Ploytec device TASCAM US-144MKII also uses 3 bytes.

### 6.2 Feedback Packet Decoding (`fn_80004bcd0` & `fn_80004bb50`)

The parser branches on the feedback endpoint descriptor's `bInterval`:

#### Case A: `bInterval == 4` (1 ms period on USB 2.0 High-Speed — `fn_80004bcd0`)

Each feedback packet reports the exact number of audio frames required for the next **1 ms (8 microframes)** of playback:
- Let `base = sample_rate / 1000` (`44`, `48`, `88`, or `96`).
- `curr = pkt[0] as i8`: target audio frames for the current 1 ms period; accepted if `curr ∈ [base - 2, base + 2]`.
- `prev = pkt[1] as i8`: target audio frames from the **previous** 1 ms period; if the previous feedback packet was dropped or invalid and `prev ∈ [base - 2, base + 2]`, `prev` retroactively repairs the missed slot!
- If invalid/missed and unrepairable, fall back to nominal Bresenham cadence (`44.1 / 48 / 88.2 / 96` frames/ms).

#### Case B: `bInterval != 4` (`fn_80004bb50`)

- `pkt[0] as i8` directly specifies the audio frame count for a **single** Isochronous OUT packet, accepted within `[base - 1, base + 1]` with `base = sample_rate / 8000` (values from `fn_80004b050`).

In both cases every feedback value is replayed exactly once. The Windows driver stores the counts in a ring of 320 microframes whose read and write positions both start at 0, so playback follows the feedback 40 ms later; a lost packet is first filled with the nominal pattern and then repaired in place.

### 6.3 8-Microframe Distribution Algorithm (`fn_80004ae40`)

*(The patterns below were confirmed by executing the function in an emulator, see `analysis/emulate_golden.py`.)*

For USB 2.0 High-Speed (`bInterval == 4`), `fn_80004ae40` spreads a 1 ms feedback total `N` (e.g., `44`, `45`, `48`, `88`, `89`, `96`) evenly across the 8 microframes (`u = 0..7`) of that 1 ms frame:

- `q = N / 8` (base frames per microframe: e.g., `5` for 44.1k, `6` for 48k, `11` for 88.2k, `12` for 96k)
- `r = N % 8` (remainder `0..7` extra frames distributed across the 8 microframes)

For example, at 44,100 Hz (`base = 44`):
- A 1 ms feedback packet reporting `44` distributes as `[6, 5, 6, 5, 6, 5, 6, 5]` (four 6-frame and four 5-frame microframes = `44` frames = `528` bytes/ms).
- A 1 ms feedback packet reporting `45` distributes as `[6, 6, 5, 6, 5, 6, 5, 6]` (`45` frames = `540` bytes/ms).

At 48,000 Hz (`base = 48`), nominal `48` distributes cleanly as `[6, 6, 6, 6, 6, 6, 6, 6]` (`72` bytes/microframe), with `47` or `49` nudging one microframe by ±1 frame to stay phase-locked to the console's crystal.

### 6.4 USB 1.1 Full-Speed Clocking (`fn_80004c040`)

There is no feedback endpoint at Full-Speed. The frame count of each received Isochronous IN packet (`length / 6`) is replayed as the frame count of one Isochronous OUT packet, accepted within `[base - 2, base + 2]` with `base = sample_rate / 1000`; anything else is replaced by the nominal pattern.

---

## 7. Dual-Port MIDI Protocol (`M4_M4_C1`)

Both `dyncrd_m.INF` and `dyncrd_u.sys` confirm two independent MIDI ports multiplexed over a single pair of USB endpoints on **Interface 0 Alt Setting 1**:
- **Port 1 (`DYNACORD_USB_AUDIO_MIDI01`):** `"DYNACORD USB-MIDI"` (external DIN-5 MIDI IN/OUT)
- **Port 2 (`DYNACORD_USB_AUDIO_MIDI02`):** `"DYNACORD SystemCtrl"` (internal Dynacord console control / remote / system interface)

### 7.1 9-Byte Packet Format (`M4_M4_C1`)

Both MIDI IN (`AJ::inACR_M4_M4_C1` @ `0x80001b9e0`) and MIDI OUT (`AJ::sendMidiOut_3` @ `0x80001b460`) use an identical **9-byte fixed packet**:

```text
Offset:   0      1      2      3      4      5      6      7      8
       ┌──────┬──────┬──────┬──────┬──────┬──────┬──────┬──────┬──────┐
       │ P1_0 │ P1_1 │ P1_2 │ P1_3 │ P2_0 │ P2_1 │ P2_2 │ P2_3 │ CPrt │
       └──────┴──────┴──────┴──────┴──────┴──────┴──────┴──────┴──────┘
       |<---- Port 1 (0..4 B) ---->|<---- Port 2 (0..4 B) ---->|<1 B >|
             DYNACORD USB-MIDI          DYNACORD SystemCtrl     C-Port
```

- **Unused Slot Padding (`0xFD`):** Any byte equal to **`0xFD`** (an undefined/reserved MIDI System Realtime byte) in offsets `0..7` is a **no-op pad byte** and MUST be discarded on receive and used to fill unused slots on transmit.
- **Raw MIDI Byte Stream:** Unlike USB-MIDI Class 1.0 (which uses 4-byte Code Index Number Event Packets), `M4_M4_C1` carries **raw unframed MIDI 1.0 UART bytes** (including running status and SysEx bytes verbatim).
- **Byte 8 (`CPrt` — Control Port Byte):** Not MIDI data. On transmit, initialized to **`0xE0`** (`[aj + 0x9384]`, set at `0x80001ac2d` and `0x80001be99`); if the internal C-port FIFO is empty, `0xE0` is repeated in byte 8. On receive, byte 8 is ignored for MIDI ports.

### 7.2 MIDI IN Transport

- **Endpoint:** Interface 0 Alt 1 — Interrupt IN (fallback Bulk IN).
- **Queue Depth:** **5 in-flight URBs**, each requesting 9 bytes (buffer size `0x200` allocated in `fn_80001aac0` @ `0x80001acb5`, submitted in `fn_80001c4e0`).
- **Demultiplexing:** When a 9-byte transfer completes, iterate `i = 0..3`: if `pkt[i] != 0xFD`, push `pkt[i]` to Port 1 RX; iterate `i = 4..7`: if `pkt[i] != 0xFD`, push `pkt[i]` to Port 2 RX.

### 7.3 MIDI OUT Transport & UART Baud-Rate Pacing

- **Endpoint:** Interface 0 Alt 1 — Bulk OUT (fallback Interrupt OUT).
- **Event-Driven Chaining:** `AJ::sendMidiOut_3` (`0x80001b460`) checks if `cport_fifo + port1_fifo + port2_fifo > 0`. If empty, no URB is submitted. Otherwise, it builds one 9-byte packet, submits it, and on URB completion (`fn_80001c150`) immediately chains the next packet if any FIFO remains non-empty.
- **256-Entry UART Baud Pacing Table (`0x800096010`, initialized in `fn_8000703a0`):**
  To match the physical DIN-5 MIDI 1.0 UART rate ($31{,}250\text{ baud} / 10\text{ bits/byte} = 3{,}125\text{ B/s} = 3.125\text{ B/ms}$) without overflowing the console's hardware TX buffer, each outgoing packet pops at most `N` bytes per port from a cyclic 256-entry table (`idx = (idx + 1) & 0xFF`):
  - Entries `0..247`: `[4, 3, 3, 3, 3, 3, 3, 3]` repeated **31 times** (`31 × 25 = 775` bytes)
  - Entries `248..255`: `[3, 3, 3, 3, 3, 3, 3, 3]` (**24** bytes)
  - **Total:** `799` bytes per `256` packets = **`3.12109375` bytes/packet** (strictly below `3.125 B/ms`!).

> [!TIP]
> On Linux, if the MIDI OUT endpoint is a Bulk OUT endpoint that does not hardware-throttle to 1 packet/ms, a Linux driver should pace submissions at ≥1 ms intervals (or follow this exact `[4,3,3,3,3,3,3,3]` per-ms budget) when streaming large SysEx dumps so the PowerMate/CMS DIN-5 UART TX FIFO never drops bytes.

---

## 8. Mixer, Clock, Control Panel & ASIO Findings

### 8.1 Absence of USB Software Mixer / Feature Units

Comprehensive auditing of `dyncrd_u.sys`, `dyncrd_a.sys`, `dyncrd_x64.dll`, and `CPLDynacordUSB.exe` establishes that **the Dynacord `0x0562:0x03EB` interface exposes zero USB mixer, volume, mute, gain, or clock-source controls**:
- All UAC1 Feature Unit (`fn_800064d90`, `fn_800065850`), WM8776 codec (`fn_80002aa00`), XCorpio, Tascam US-366/US-1200/UH-7000, and Overbridge mixer routines in `dyncrd_u.sys` are unreachable for `0x0562:0x03EB`.
- `dyncrd_a.sys` is a minimal Windows PortCls Wave/Topology pass-through shim with zero USB imports.
- `CPLDynacordUSB.exe` contains only a single dialog (`DIALOG id=102`, `"Dynacord USB-Audio Control Panel V2.9.2"`) displaying read-only `Device`, `Samplerate`, `Driver Version`, and `Firmware Version` fields plus a single user-adjustable **System Performance** latency selector.

### 8.2 ASIO Channel Mapping (`dyncrd_x64.dll` @ `0x180007240`)

The official ASIO driver defines fixed, console-bus-accurate channel labels:

| Channel Index | Capture (IN — Console → PC) | Playback (OUT — PC → Console) |
| :---: | :--- | :--- |
| **Ch 0** | `MAS-L / MON 1` | `USB 1` |
| **Ch 1** | `MAS-R / MON 2` | `USB 2` |
| **Ch 2** | `AUX 1` | `USB 3` |
| **Ch 3** | `AUX 2` | `USB 4` |

### 8.3 Control Panel Latency Presets (`CPLDynacordUSB.exe` @ `0x1401c3a30`, `0x140235378`)

The 6 presets in the Dynacord Control Panel control only host-side USB URB heartbeat length (`PerformanceMode_USB_LEN` / `mUSBHeartBeatTimeMS`) and in-flight Isochronous OUT URB count (`PerformanceMode_USB_NUM` / `mStreamingOMax`):

| Preset Index | UI Label | `mUSBHeartBeatTimeMS` | `mStreamingOMax` (OUT URBs) | USB 2.0 Microframes/URB |
| :---: | :--- | :---: | :---: | :---: |
| 1 | `Highspeed` | 1 ms | 3 | 8 |
| 2 | `Rapid` | 2 ms | 2 | 16 |
| 3 | `Fast` | 2 ms | 3 | 16 |
| 4 *(Default)* | `Normal` | 3 ms | 3 | 24 |
| 5 | `Relaxed Normal` | 4 ms | 4 | 32 |
| 6 | `Relaxed` | 5 ms | 4 | 40 |

---

## 9. Device Lifecycle, Bring-Up & Error Recovery State Machine

### 9.1 Initialization & Stream Bring-Up Sequence (USB 2.0 High-Speed)

```mermaid
sequenceDiagram
    participant Host as Linux Driver (Host)
    participant EP0 as Device EP0 (Control)
    participant IF0 as IF 0 Alt 1 (Audio OUT + MIDI)
    participant IF1 as IF 1 Alt 1 (Audio IN + Feedback)

    Host->>EP0: SET_CONFIGURATION (bConfigurationValue = 1)
    Note over Host: Sleep 50 ms
    Host->>EP0: SET_INTERFACE (IF 0 -> Alt 1, IF 1 -> Alt 1)
    Host->>EP0: GET 0x49 (PTAJRQ_INPUT_SELECT_REQ, wLen=1)
    EP0-->>Host: sel
    Host->>EP0: SET 0x49 (wValue = sel | 0x02 [Internal Clock])
    Note over Host: Sleep 40 ms
    opt Optional Info Query
        Host->>EP0: GET 0x56 (Firmware Version, wLen=8)
        EP0-->>Host: [hw_rev, major, minor*10+patch, ...]
    end

    Note over Host,IF1: Stream Start / Sample Rate Change
    Host->>EP0: UAC1 SET_CUR (0x22, 0x01, 0x0100, wIndex=EP_IN, 3B Hz)
    Host->>EP0: UAC1 SET_CUR (0x22, 0x01, 0x0100, wIndex=EP_OUT, 3B Hz)
    Host->>EP0: GET 0x49 -> sel; SET 0x49 (wValue = sel | 0x30 [DMA IN + 16-slot])
    Host->>IF1: Reset Bulk IN pipe (CLEAR_FEATURE ENDPOINT_HALT)
    Host->>IF1: Submit 4 x Bulk IN URBs (num_blocks * 512 B)
    Host->>IF1: Submit 9 x Isochronous IN Feedback URBs (5 pkts, 3 B each)
    Host->>IF0: Submit 2..4 x Isochronous OUT URBs (8..40 uframes, S24_3LE)
    Host->>IF0: Submit 5 x 9-byte MIDI IN URBs (M4_M4_C1)
    Note over Host,IF0: MIDI OUT submits 9-byte M4_M4_C1 packets on demand (paced)
```

> [!IMPORTANT]
> **Order:** every `SET_CUR` is sent *before* the capture engine is armed. `fn_800039c50` sets both rates, then `fn_8000244d0` sets the IN rate once more (`fn_80002b7f0`), arms the engine (`fn_80002b6e0` → `fn_800022f40`), resets the bulk pipe and submits the bulk URBs. The Linux US-144MKII driver uses the same order.

### 9.2 Suspend, Teardown & Recovery State Machine

```mermaid
stateDiagram-v2
    [*] --> Detached
    Detached --> Configured: USB Probe + SET_CONFIG + 50ms + SET_INTERFACE
    Configured --> Idle: Init Clock (0x49 |= 0x02) + 40ms
    Idle --> Streaming: SETFREQ IN/OUT + Arm DMA IN (0x49 |= 0x30) + Submit URBs
    Streaming --> Suspended: EP0 Needed (Cancel URBs + 100ms + Drain + 50ms)
    Suspended --> Streaming: EP0 Complete -> Re-send SETFREQ + Resubmit URBs
    Streaming --> Idle: Stop Audio & MIDI URBs + Drain
    Streaming --> Recovering: Fatal URB / EP0 Error
    Recovering --> Configured: USB Port Reset + Unconfigure + Reconfigure
    Recovering --> Detached: Vendor Soft-Reset (0x40, bRequest='r') / Unplug
```

Key teardown timings verified in `PGDevice::stopAudioRequests` (`0x800048240`) and `PGDevice::suspendStreaming` (`0x800048450`):
1. Signal stop and sleep **100 ms** (`0x64`), then cancel Bulk IN (`mInterruptAudioIn`), Isochronous OUT, and Feedback IN URBs.
2. Poll in **5–10 ms** intervals until all in-flight URBs have completed/drained.
3. Cancel AJ MIDI IN/OUT URBs (`fn_80001cc90`).
4. Sleep **50 ms** (`0x32`) before issuing any EP0 control transfer during suspend.
5. On severe unrecoverable bus failure (`fn_80005a200`), perform a USB port reset (`usb_reset_device()` on Linux), unconfigure/reconfigure, or issue vendor software reset `bRequest = 0x72 ('r')` (`fn_8000558f0`).

---

## 10. Linux Rust Driver Design Options (Roadmap for Step 2)

To build a reliable, idiomatic Linux driver in Rust, we recommend structuring the codebase around a **shared `#![no_std]` protocol crate (`dynacord-proto`)** containing all verified wire-level logic with 100% deterministic unit tests:
- `dma_i2s`: bit-transposed 512-byte Bulk IN decoder (4-ch `S32_LE`) + SIMD/scalar optimization
- `pcm24`: `S24_3LE` interleaved encoder (4-ch USB 2.0 / 2-ch USB 1.1) and USB 1.1 decoder
- `feedback`: Ploytec 4-byte feedback parser, missed-packet repair (`pkt[1]`), and 8-microframe frame distributor
- `midi`: `M4_M4_C1` 9-byte packetizer/depacketizer (`0xFD` padding, `0xE0` C-port) + 256-entry UART baud pacer
- `control`: EP0 packet definitions (`0x49` bitmasks, UAC1 `SET_CUR`/`GET_CUR` + 16-bit truncation fix, `0x56` firmware version parser, `0x72` reset)

On top of `dynacord-proto`, there are **three concrete Linux driver architectures** to choose from:

| Architecture Option | How It Works on Linux | Pros | Trade-Offs |
| :--- | :--- | :--- | :--- |
| **Option A: Userspace Rust Driver (`nusb`/`rusb` + PipeWire / ALSA)** | Runs as a `systemd`/udev-launched Rust daemon with `SCHED_FIFO`; claims USB interfaces via `usbdevfs` (`nusb` async URBs); exposes 4-in/4-out audio via **PipeWire SPA / JACK** (or `snd-aloop`) and both MIDI ports via **ALSA Sequencer (`alsa` crate)** or `snd-virmidi`. | Works on **any** stock Linux kernel immediately; 100% safe Rust; zero kernel panic risk; trivial to debug/log live USB packets; easy installation via `udev` rule + binary. | Requires running userspace service; slightly higher scheduling jitter than hard-IRQ kernel URB completion (though typically rock-solid at 2–3 ms with `RT` priority). |
| **Option B: Out-of-Tree Linux Kernel Module in Rust (`CONFIG_RUST=y`)** | Compiles as a real `.ko` (`snd-usb-dynacord.ko`) registering a native ALSA sound card (`snd_pcm` + `snd_rawmidi`) and submitting kernel URBs directly. | Native ALSA hardware device (`hw:Dynacord`, instant PipeWire/JACK/ALSA discovery, no daemon); lowest possible IRQ jitter. | Upstream Linux Rust abstractions do **not** yet cover USB isochronous/bulk URBs or ALSA PCM/RawMIDI; requires a `CONFIG_RUST=y` kernel (e.g. 6.8/6.12+), exact matching `rustc`/bindgen toolchain, and a thin `unsafe` FFI wrapper around C `usb_submit_urb` / `snd_pcm_*` / `snd_rawmidi_*`. |
| **Option C: Two-Stage Hybrid (Recommended)** | **Stage 2a:** Build `dynacord-proto` (`#![no_std]`) + a complete working **userspace Rust driver & hardware probe CLI** first so we can verify descriptors, audio I/O, feedback lock, and dual-port MIDI safely on real hardware. **Stage 2b (optional):** Wrap the already-proven `dynacord-proto` crate into a `CONFIG_RUST` Linux kernel module once hardware behavior is confirmed. | Zero risk during first hardware bring-up; immediate working audio+MIDI on any distro; clean path to a native kernel module reusing the exact same protocol core. | Two deliverables if you want both userspace and `.ko`. |

### Hardware Bring-Up Checklist for Step 2

If you have physical access to a Dynacord PowerMate 3 or CMS 3 unit connected to Linux, capturing the output of the following command before/during Step 2 will immediately confirm the dynamic USB descriptor values:

```bash
lsusb -v -d 0562:03eb
```

Specifically, we will check:
1. Exact `bEndpointAddress`, `wMaxPacketSize`, and `bInterval` for Interface 0 Alt 1 (Audio OUT, MIDI OUT, MIDI IN) and Interface 1 Alt 1 (Audio IN Bulk, Feedback IN Isoc).
2. Initial power-on value of `PTAJRQ_INPUT_SELECT_REQ` (`0xC0 / 0x49`).
3. Response bytes of `Firmware Version` (`0xC0 / 0x56`).
