//! EP0 USB control transfer definitions, bitfields, quirks, and timing constants
//! for the Dynacord PowerMate 3 / CMS 3 (`VID 0x0562`, `PID 0x03EB`).

use crate::SampleRate;

/// `bmRequestType` constants.
pub const REQ_TYPE_STD_IN_DEVICE: u8 = 0x80;
pub const REQ_TYPE_VENDOR_OUT_DEVICE: u8 = 0x40;
pub const REQ_TYPE_VENDOR_IN_DEVICE: u8 = 0xC0;
pub const REQ_TYPE_CLASS_OUT_ENDPOINT: u8 = 0x22;
pub const REQ_TYPE_CLASS_IN_ENDPOINT: u8 = 0xA2;

/// Ploytec vendor request codes.
pub const REQ_STD_GET_STATUS: u8 = 0x00;
pub const REQ_UAC1_SET_CUR: u8 = 0x01;
pub const REQ_UAC1_GET_CUR: u8 = 0x81;
/// `PTAJRQ_INPUT_SELECT_REQ` (`'I'`): Clock source & USB 2.0 Bulk/DMA Audio IN selector.
pub const REQ_PLOYTEC_INPUT_SELECT: u8 = 0x49;
/// Firmware version query (`'V'`) discovered in `CPLDynacordUSB.exe` (`fn_1401c34f0`).
pub const REQ_PLOYTEC_FIRMWARE_VERSION: u8 = 0x56;
/// Software device reset / replug (`'r'`, `fn_8000558f0`).
pub const REQ_PLOYTEC_SOFT_RESET: u8 = 0x72;

/// UAC1 Sampling Frequency Control selector (`SAMPLING_FREQ_CONTROL << 8`).
pub const UAC1_EP_CS_SAMPLING_FREQ: u16 = 0x0100;

/// Bitmasks for `PTAJRQ_INPUT_SELECT_REQ` (`bRequest = 0x49`).
/// Bit 1 (`0x02`): Clock source (`1` = Internal clock, `0` = external digital sync).
pub const INPUT_SELECT_INTERNAL_CLOCK: u8 = 0x02;
/// Bit 4 (`0x10`): Enable USB 2.0 Bulk/DMA Audio IN capture engine.
pub const INPUT_SELECT_DMA_IN_ENABLE: u8 = 0x10;
/// Bit 5 (`0x20`): Select 16-slot DMA IN frame width (64 bytes/frame, used when `in_channels <= 16`).
pub const INPUT_SELECT_DMA_16SLOT: u8 = 0x20;

/// Verified settle delays from `dyncrd_u.sys` (in milliseconds).
pub const DELAY_POST_SET_CONFIG_MS: u64 = 50;
pub const DELAY_POST_INPUT_SELECT_MS: u64 = 40;
pub const DELAY_STOP_PRE_CANCEL_MS: u64 = 100;
pub const DELAY_POST_SUSPEND_MS: u64 = 50;
pub const DEFAULT_EP0_TIMEOUT_MS: u32 = 1000;
pub const DEFAULT_EP0_MAX_RETRIES: usize = 5;

/// Raw USB EP0 setup packet parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupPacket {
    pub bm_request_type: u8,
    pub b_request: u8,
    pub w_value: u16,
    pub w_index: u16,
    pub w_length: u16,
}

impl SetupPacket {
    /// Returns `true` if the transfer direction is Device-to-Host (`IN`).
    pub const fn is_in(&self) -> bool {
        (self.bm_request_type & 0x80) != 0
    }
}

/// Build `GET PTAJRQ_INPUT_SELECT_REQ` (`0xC0, 0x49, 0, 0, len=1`).
pub const fn get_input_select() -> SetupPacket {
    SetupPacket {
        bm_request_type: REQ_TYPE_VENDOR_IN_DEVICE,
        b_request: REQ_PLOYTEC_INPUT_SELECT,
        w_value: 0,
        w_index: 0,
        w_length: 1,
    }
}

/// Build `SET PTAJRQ_INPUT_SELECT_REQ` (`0x40, 0x49, wValue=sel, 0, len=0`).
pub const fn set_input_select(selector: u8) -> SetupPacket {
    SetupPacket {
        bm_request_type: REQ_TYPE_VENDOR_OUT_DEVICE,
        b_request: REQ_PLOYTEC_INPUT_SELECT,
        w_value: selector as u16,
        w_index: 0,
        w_length: 0,
    }
}

/// Read-modify-write helper for `updateAjInputSelector` (`fn_8000440e0`):
/// forces Internal Clock (Bit 1 = `1`) while preserving all other bits.
pub const fn apply_internal_clock(current_selector: u8) -> u8 {
    current_selector | INPUT_SELECT_INTERNAL_CLOCK
}

/// Read-modify-write helper for USB 2.0 Bulk/DMA Audio IN arming (`fn_800022f40`):
/// sets Bit 4 (`0x10`) and selects 16-slot mode (Bit 5 = `1`) when `in_channels <= 16`.
pub const fn apply_dma_in_arm(current_selector: u8, in_channels: usize) -> u8 {
    let slot_adjusted = if in_channels <= 16 {
        current_selector | INPUT_SELECT_DMA_16SLOT
    } else {
        current_selector & !INPUT_SELECT_DMA_16SLOT
    };
    slot_adjusted | INPUT_SELECT_DMA_IN_ENABLE
}

/// Build UAC1 Endpoint `SET_CUR` sample-rate request + 3-byte LE payload.
pub const fn set_endpoint_sample_rate(
    ep_addr: u8,
    rate: SampleRate,
) -> (SetupPacket, [u8; 3]) {
    let setup = SetupPacket {
        bm_request_type: REQ_TYPE_CLASS_OUT_ENDPOINT,
        b_request: REQ_UAC1_SET_CUR,
        w_value: UAC1_EP_CS_SAMPLING_FREQ,
        w_index: ep_addr as u16,
        w_length: 3,
    };
    (setup, rate.to_uac1_le_bytes())
}

/// Build UAC1 Endpoint `GET_CUR` sample-rate request (`len=3`).
pub const fn get_endpoint_sample_rate(ep_addr: u8) -> SetupPacket {
    SetupPacket {
        bm_request_type: REQ_TYPE_CLASS_IN_ENDPOINT,
        b_request: REQ_UAC1_GET_CUR,
        w_value: UAC1_EP_CS_SAMPLING_FREQ,
        w_index: ep_addr as u16,
        w_length: 3,
    }
}

/// Decode a 3-byte UAC1 `GET_CUR` sample rate response, including the verified
/// Ploytec 16-bit truncation quirk (`fn_800052960` @ `0x800052b30`):
/// - `0x005888` -> `88_200` Hz
/// - `0x007700` -> `96_000` Hz
pub const fn decode_uac1_sample_rate(bytes: [u8; 3]) -> u32 {
    let raw = (bytes[0] as u32) | ((bytes[1] as u32) << 8) | ((bytes[2] as u32) << 16);
    match raw {
        0x005888 => 88_200,
        0x007700 => 96_000,
        _ => raw,
    }
}

/// Build Ploytec Firmware Version GET request (`0xC0, 0x56, 0, 0, len=8`).
pub const fn get_firmware_version() -> SetupPacket {
    SetupPacket {
        bm_request_type: REQ_TYPE_VENDOR_IN_DEVICE,
        b_request: REQ_PLOYTEC_FIRMWARE_VERSION,
        w_value: 0,
        w_index: 0,
        w_length: 8,
    }
}

/// Decoded Ploytec firmware version from `bRequest = 0x56` (`CPLDynacordUSB.exe` `fn_1401c34f0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirmwareVersion {
    pub hw_rev: u8,
    pub major: u8,
    pub minor: u8,
    pub patch: u8,
}

impl FirmwareVersion {
    /// Parse response bytes from `GET 0x56` (requires at least 3 bytes).
    pub const fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < 3 {
            return None;
        }
        Some(Self {
            hw_rev: buf[0],
            major: buf[1],
            minor: buf[2] / 10,
            patch: buf[2] % 10,
        })
    }

    /// Packed 32-bit representation matching `CPLDynacordUSB.exe` (`rsp + 0x74`).
    pub const fn as_packed_u32(self) -> u32 {
        ((self.major as u32) << 24)
            | ((self.minor as u32) << 16)
            | ((self.patch as u32) << 8)
            | (self.hw_rev as u32)
    }
}

/// Build Software Reset / Replug request (`0x40, 0x72, 0, 0, len=0`).
pub const fn soft_reset() -> SetupPacket {
    SetupPacket {
        bm_request_type: REQ_TYPE_VENDOR_OUT_DEVICE,
        b_request: REQ_PLOYTEC_SOFT_RESET,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    }
}

/// Build standard USB `GET_STATUS` from device (`0x80, 0x00, 0, 0, len=2`),
/// issued between retries after EP0 STALL/CRC errors in `fn_800051750`.
pub const fn get_device_status() -> SetupPacket {
    SetupPacket {
        bm_request_type: REQ_TYPE_STD_IN_DEVICE,
        b_request: REQ_STD_GET_STATUS,
        w_value: 0,
        w_index: 0,
        w_length: 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_input_select_rmw() {
        let s0 = 0x00;
        let s1 = apply_internal_clock(s0);
        assert_eq!(s1, 0x02);
        let s2 = apply_dma_in_arm(s1, 4);
        assert_eq!(s2, 0x32);
        // Preserves reserved bits
        assert_eq!(apply_dma_in_arm(0x85, 4), 0xB5);
        // >16 channels clears bit 5
        assert_eq!(apply_dma_in_arm(0x32, 24), 0x12);
    }

    #[test]
    fn test_uac1_sample_rate_and_truncation_quirk() {
        let (setup, payload) = set_endpoint_sample_rate(0x05, SampleRate::Hz96000);
        assert_eq!(setup.bm_request_type, 0x22);
        assert_eq!(setup.b_request, 0x01);
        assert_eq!(setup.w_value, 0x0100);
        assert_eq!(setup.w_index, 0x0005);
        assert_eq!(setup.w_length, 3);
        assert_eq!(payload, [0x00, 0x77, 0x01]);

        assert_eq!(decode_uac1_sample_rate([0x44, 0xAC, 0x00]), 44_100);
        assert_eq!(decode_uac1_sample_rate([0x80, 0xBB, 0x00]), 48_000);
        assert_eq!(decode_uac1_sample_rate([0x88, 0x58, 0x01]), 88_200);
        assert_eq!(decode_uac1_sample_rate([0x00, 0x77, 0x01]), 96_000);
        // 16-bit truncation quirk
        assert_eq!(decode_uac1_sample_rate([0x88, 0x58, 0x00]), 88_200);
        assert_eq!(decode_uac1_sample_rate([0x00, 0x77, 0x00]), 96_000);
    }

    #[test]
    fn test_firmware_version_decode() {
        let fw = FirmwareVersion::parse(&[0x03, 0x01, 25, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(fw.hw_rev, 3);
        assert_eq!(fw.major, 1);
        assert_eq!(fw.minor, 2);
        assert_eq!(fw.patch, 5);
        assert_eq!(fw.as_packed_u32(), 0x01020503);
        assert!(FirmwareVersion::parse(&[1, 2]).is_none());
    }
}
