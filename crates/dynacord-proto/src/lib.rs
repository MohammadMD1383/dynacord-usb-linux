//! Clean-room `#![no_std]` wire-protocol library for the Dynacord PowerMate 3 / CMS 3
//! integrated USB Digital Audio & MIDI interface (`VID 0x0562`, `PID 0x03EB`).
//!
//! All constants, bitfields, frame layouts, and timing parameters are derived directly
//! from static analysis of the official Ploytec OEM Windows driver stack (`v2.9.95.2`),
//! documented in `docs/dynacord_usb_audio_technical_paper.md`.

#![cfg_attr(not(any(test, feature = "std")), no_std)]

pub mod control;
pub mod descriptor;
pub mod dma_i2s;
pub mod feedback;
pub mod midi;
pub mod pcm24;

/// USB Vendor ID for Dynacord / Bosch Communications.
pub const VID_DYNACORD: u16 = 0x0562;

/// USB Product ID for Dynacord PowerMate 3 / CMS 3 USB Audio & MIDI Interface.
pub const PID_DYNACORD: u16 = 0x03EB;

/// Capture (Console -> PC) channel labels from `dyncrd_x64.dll` (`fn_180007240`).
pub const CAPTURE_CHANNEL_NAMES: [&str; 4] = [
    "MAS-L / MON 1",
    "MAS-R / MON 2",
    "AUX 1",
    "AUX 2",
];

/// Playback (PC -> Console) channel labels from `dyncrd_x64.dll` (`fn_180007240`).
pub const PLAYBACK_CHANNEL_NAMES: [&str; 4] = ["USB 1", "USB 2", "USB 3", "USB 4"];

/// Dual MIDI port labels from `dyncrd_m.INF`.
pub const MIDI_PORT_NAMES: [&str; 2] = ["DYNACORD USB-MIDI", "DYNACORD SystemCtrl"];

/// Negotiated USB bus operating speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusSpeed {
    /// USB 1.1 Full-Speed (12 Mbps): 2 IN / 2 OUT, 44.1 / 48 kHz, Isochronous IN + OUT (`S24_3LE`).
    FullSpeed,
    /// USB 2.0 High-Speed (480 Mbps): 4 IN / 4 OUT, 44.1 / 48 / 88.2 / 96 kHz,
    /// Bulk IN (bit-transposed I2S) + Isochronous OUT (`S24_3LE`) + Isochronous IN Feedback.
    HighSpeed,
}

impl BusSpeed {
    /// Active audio channel count (symmetric IN and OUT) for this USB speed.
    pub const fn channels(self) -> usize {
        match self {
            BusSpeed::FullSpeed => 2,
            BusSpeed::HighSpeed => 4,
        }
    }

    /// Bytes per Isochronous OUT audio frame (`S24_3LE`, 3 bytes per channel).
    pub const fn out_bytes_per_frame(self) -> usize {
        self.channels() * 3
    }

    /// Number of Isochronous OUT packets per URB for a given `heartbeat_ms` (`1..=5`).
    ///
    /// Verified from `fn_80003ab00` (`dyncrd_u.sys`):
    /// - USB 2.0 HS: `heartbeat_ms << 3` (8 microframes per 1 ms)
    /// - USB 1.1 FS: `heartbeat_ms` (1 full-speed frame per 1 ms)
    pub const fn packets_per_out_urb(self, heartbeat_ms: u32) -> usize {
        match self {
            BusSpeed::HighSpeed => (heartbeat_ms as usize) * 8,
            BusSpeed::FullSpeed => heartbeat_ms as usize,
        }
    }
}

/// Supported hardware sample rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleRate {
    Hz44100 = 44_100,
    Hz48000 = 48_000,
    Hz88200 = 88_200,
    Hz96000 = 96_000,
}

impl SampleRate {
    pub const ALL: [SampleRate; 4] = [
        SampleRate::Hz44100,
        SampleRate::Hz48000,
        SampleRate::Hz88200,
        SampleRate::Hz96000,
    ];

    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn from_u32(hz: u32) -> Option<Self> {
        match hz {
            44_100 => Some(SampleRate::Hz44100),
            48_000 => Some(SampleRate::Hz48000),
            88_200 => Some(SampleRate::Hz88200),
            96_000 => Some(SampleRate::Hz96000),
            _ => None,
        }
    }

    /// Returns whether this rate is supported at the given USB bus speed.
    pub const fn is_supported(self, speed: BusSpeed) -> bool {
        match speed {
            BusSpeed::HighSpeed => true,
            BusSpeed::FullSpeed => matches!(self, SampleRate::Hz44100 | SampleRate::Hz48000),
        }
    }

    /// Integer floor of audio frames per millisecond (`sample_rate / 1000`).
    pub const fn base_frames_per_ms(self) -> u16 {
        (self.as_u32() / 1000) as u16
    }

    /// Exact fractional remainder per millisecond (`sample_rate % 1000`, e.g., `100` for 44.1 kHz).
    pub const fn rem_frames_per_ms(self) -> u16 {
        (self.as_u32() % 1000) as u16
    }

    /// 3-byte little-endian UAC1 `SET_CUR` frequency payload.
    pub const fn to_uac1_le_bytes(self) -> [u8; 3] {
        let hz = self.as_u32();
        [
            (hz & 0xFF) as u8,
            ((hz >> 8) & 0xFF) as u8,
            ((hz >> 16) & 0xFF) as u8,
        ]
    }
}

/// Official Control Panel "System Performance" latency presets from `CPLDynacordUSB.exe`
/// (`fn_1401c3a30`, `0x140235378`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyPreset {
    /// 1 ms URB heartbeat, 3 in-flight OUT URBs.
    Highspeed,
    /// 2 ms URB heartbeat, 2 in-flight OUT URBs.
    Rapid,
    /// 2 ms URB heartbeat, 3 in-flight OUT URBs.
    Fast,
    /// 3 ms URB heartbeat, 3 in-flight OUT URBs (Windows driver default).
    Normal,
    /// 4 ms URB heartbeat, 4 in-flight OUT URBs.
    RelaxedNormal,
    /// 5 ms URB heartbeat, 4 in-flight OUT URBs.
    Relaxed,
}

impl Default for LatencyPreset {
    fn default() -> Self {
        LatencyPreset::Normal
    }
}

impl LatencyPreset {
    /// `mUSBHeartBeatTimeMS` (`1..=5` ms).
    pub const fn heartbeat_ms(self) -> u32 {
        match self {
            LatencyPreset::Highspeed => 1,
            LatencyPreset::Rapid => 2,
            LatencyPreset::Fast => 2,
            LatencyPreset::Normal => 3,
            LatencyPreset::RelaxedNormal => 4,
            LatencyPreset::Relaxed => 5,
        }
    }

    /// `mStreamingOMax` (`2..=4` concurrent Isochronous OUT URBs).
    pub const fn out_urb_count(self) -> usize {
        match self {
            LatencyPreset::Highspeed => 3,
            LatencyPreset::Rapid => 2,
            LatencyPreset::Fast => 3,
            LatencyPreset::Normal => 3,
            LatencyPreset::RelaxedNormal => 4,
            LatencyPreset::Relaxed => 4,
        }
    }

    /// Exact UI name from `CPLDynacordUSB.exe`.
    pub const fn label(self) -> &'static str {
        match self {
            LatencyPreset::Highspeed => "Highspeed",
            LatencyPreset::Rapid => "Rapid",
            LatencyPreset::Fast => "Fast",
            LatencyPreset::Normal => "Normal",
            LatencyPreset::RelaxedNormal => "Relaxed Normal",
            LatencyPreset::Relaxed => "Relaxed",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("highspeed") || s.eq_ignore_ascii_case("1") {
            Some(LatencyPreset::Highspeed)
        } else if s.eq_ignore_ascii_case("rapid") || s.eq_ignore_ascii_case("2") {
            Some(LatencyPreset::Rapid)
        } else if s.eq_ignore_ascii_case("fast") || s.eq_ignore_ascii_case("3") {
            Some(LatencyPreset::Fast)
        } else if s.eq_ignore_ascii_case("normal") || s.eq_ignore_ascii_case("4") {
            Some(LatencyPreset::Normal)
        } else if s.eq_ignore_ascii_case("relaxed-normal")
            || s.eq_ignore_ascii_case("relaxed_normal")
            || s.eq_ignore_ascii_case("5")
        {
            Some(LatencyPreset::RelaxedNormal)
        } else if s.eq_ignore_ascii_case("relaxed") || s.eq_ignore_ascii_case("6") {
            Some(LatencyPreset::Relaxed)
        } else {
            None
        }
    }
}
