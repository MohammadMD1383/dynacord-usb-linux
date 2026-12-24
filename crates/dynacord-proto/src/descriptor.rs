//! Zero-allocation USB descriptor parser and dynamic endpoint resolver matching
//! `PGKernelDevice::selectConfiguration` (`0x80005a3e0`) and `AJ::bindPipes` (`0x80001a690`).

use crate::BusSpeed;

/// USB Descriptor types (USB 2.0 Spec Table 9-5).
pub const DESC_TYPE_DEVICE: u8 = 0x01;
pub const DESC_TYPE_CONFIGURATION: u8 = 0x02;
pub const DESC_TYPE_INTERFACE: u8 = 0x04;
pub const DESC_TYPE_ENDPOINT: u8 = 0x05;

/// USB Endpoint transfer types (`bmAttributes & 0x03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferType {
    Control = 0,
    Isochronous = 1,
    Bulk = 2,
    Interrupt = 3,
}

impl TransferType {
    pub const fn from_bm_attributes(attr: u8) -> Self {
        match attr & 0x03 {
            0 => TransferType::Control,
            1 => TransferType::Isochronous,
            2 => TransferType::Bulk,
            _ => TransferType::Interrupt,
        }
    }
}

/// Parsed USB Device Descriptor (18 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceDescriptor {
    pub bcd_usb: u16,
    pub device_class: u8,
    pub device_subclass: u8,
    pub device_protocol: u8,
    pub max_packet_size0: u8,
    pub id_vendor: u16,
    pub id_product: u16,
    pub bcd_device: u16,
    pub num_configurations: u8,
}

/// Parsed USB Endpoint Descriptor (7+ bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointInfo {
    pub interface_number: u8,
    pub alt_setting: u8,
    pub interface_class: u8,
    pub interface_subclass: u8,
    pub address: u8,
    pub attributes: u8,
    pub max_packet_size: u16,
    pub interval: u8,
}

impl EndpointInfo {
    pub const fn transfer_type(self) -> TransferType {
        TransferType::from_bm_attributes(self.attributes)
    }

    pub const fn is_in(self) -> bool {
        (self.address & 0x80) != 0
    }

    pub const fn is_out(self) -> bool {
        (self.address & 0x80) == 0
    }

    /// Raw packet payload bytes per transaction (bits 10..0 of `wMaxPacketSize`).
    pub const fn max_packet_bytes(self) -> u16 {
        self.max_packet_size & 0x07FF
    }

    /// Additional high-bandwidth transactions per microframe (bits 12..11 of `wMaxPacketSize`).
    pub const fn extra_transactions_per_uframe(self) -> u8 {
        ((self.max_packet_size >> 11) & 0x03) as u8
    }

    /// Total bytes per microframe including high-bandwidth multiplier.
    pub const fn total_max_packet_bytes(self) -> usize {
        (self.max_packet_bytes() as usize) * (1 + self.extra_transactions_per_uframe() as usize)
    }
}

/// Resolved endpoint map for operating the Dynacord interface at a given USB speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedEndpoints {
    pub speed: BusSpeed,
    pub configuration_value: u8,
    pub out_interface: u8,
    pub out_alt_setting: u8,
    pub in_interface: u8,
    pub in_alt_setting: u8,
    pub audio_out: EndpointInfo,
    pub audio_in: EndpointInfo,
    /// Present in USB 2.0 High-Speed mode on Interface 1 Alt 1.
    pub feedback_in: Option<EndpointInfo>,
    /// Present on Interface 0 Alt 1 (`m_pcOutInterface`) — Bulk OUT, fallback Interrupt OUT.
    pub midi_out: Option<EndpointInfo>,
    /// Present on Interface 0 Alt 1 (`m_pcOutInterface`) — Interrupt IN, fallback Bulk IN.
    pub midi_in: Option<EndpointInfo>,
}

/// Errors encountered while parsing raw USB descriptors or resolving endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptorError {
    TooShort,
    InvalidDescriptorLength,
    MissingConfiguration,
    MissingAudioOutEndpoint,
    MissingAudioInEndpoint,
    MissingFeedbackEndpoint,
}

/// Maximum endpoints stored in a fixed-capacity parsed table (supports `#![no_std]`).
pub const MAX_PARSED_ENDPOINTS: usize = 64;

/// Parsed first-configuration USB descriptor view.
#[derive(Debug, Clone)]
pub struct ParsedDescriptors {
    pub device: Option<DeviceDescriptor>,
    pub configuration_value: u8,
    pub endpoints: [Option<EndpointInfo>; MAX_PARSED_ENDPOINTS],
    pub endpoint_count: usize,
}

impl ParsedDescriptors {
    /// Parse raw concatenated USB descriptors (as exposed by Linux
    /// `/sys/bus/usb/devices/<dev>/descriptors` or `read()` on `/dev/bus/usb/BBB/DDD`),
    /// extracting the Device Descriptor (if present) and all endpoints in Configuration 0.
    pub fn parse_raw(raw: &[u8]) -> Result<Self, DescriptorError> {
        if raw.len() < 2 {
            return Err(DescriptorError::TooShort);
        }

        let mut device = None;
        let mut config_count = 0usize;
        let mut configuration_value = 0u8;
        let mut in_first_config = false;

        let mut cur_iface_num = 0u8;
        let mut cur_alt_setting = 0u8;
        let mut cur_iface_class = 0u8;
        let mut cur_iface_subclass = 0u8;

        let mut endpoints = [None; MAX_PARSED_ENDPOINTS];
        let mut endpoint_count = 0usize;

        let mut pos = 0usize;
        while pos + 2 <= raw.len() {
            let len = raw[pos] as usize;
            let dtype = raw[pos + 1];
            if len < 2 || pos + len > raw.len() {
                // Tolerate trailing garbage once endpoints are known, as the Windows USBD parser does.
                if endpoint_count > 0 {
                    break;
                }
                return Err(DescriptorError::InvalidDescriptorLength);
            }
            let d = &raw[pos..pos + len];

            match dtype {
                DESC_TYPE_DEVICE if len >= 18 => {
                    device = Some(DeviceDescriptor {
                        bcd_usb: u16::from_le_bytes([d[2], d[3]]),
                        device_class: d[4],
                        device_subclass: d[5],
                        device_protocol: d[6],
                        max_packet_size0: d[7],
                        id_vendor: u16::from_le_bytes([d[8], d[9]]),
                        id_product: u16::from_le_bytes([d[10], d[11]]),
                        bcd_device: u16::from_le_bytes([d[12], d[13]]),
                        num_configurations: d[17],
                    });
                }
                DESC_TYPE_CONFIGURATION if len >= 9 => {
                    config_count += 1;
                    if config_count == 1 {
                        configuration_value = d[5];
                        in_first_config = true;
                    } else {
                        in_first_config = false;
                    }
                }
                DESC_TYPE_INTERFACE if in_first_config && len >= 9 => {
                    cur_iface_num = d[2];
                    cur_alt_setting = d[3];
                    cur_iface_class = d[5];
                    cur_iface_subclass = d[6];
                }
                DESC_TYPE_ENDPOINT
                    if in_first_config && len >= 7 && endpoint_count < MAX_PARSED_ENDPOINTS =>
                {
                    endpoints[endpoint_count] = Some(EndpointInfo {
                        interface_number: cur_iface_num,
                        alt_setting: cur_alt_setting,
                        interface_class: cur_iface_class,
                        interface_subclass: cur_iface_subclass,
                        address: d[2],
                        attributes: d[3],
                        max_packet_size: u16::from_le_bytes([d[4], d[5]]),
                        interval: d[6],
                    });
                    endpoint_count += 1;
                }
                _ => {}
            }

            pos += len;
        }

        if config_count == 0 {
            return Err(DescriptorError::MissingConfiguration);
        }

        Ok(Self {
            device,
            configuration_value,
            endpoints,
            endpoint_count,
        })
    }

    pub fn iter_endpoints(&self) -> impl Iterator<Item = EndpointInfo> + '_ {
        self.endpoints[..self.endpoint_count]
            .iter()
            .filter_map(|e| *e)
    }

    /// Resolve Dynacord Audio, Feedback, and Dual-Port MIDI endpoints using the exact
    /// selection precedence verified in `dyncrd_u.sys`.
    pub fn resolve(&self, speed: BusSpeed) -> Result<ResolvedEndpoints, DescriptorError> {
        match speed {
            BusSpeed::HighSpeed => self.resolve_usb2_hs(),
            BusSpeed::FullSpeed => self.resolve_usb1_fs(),
        }
    }

    fn resolve_usb2_hs(&self) -> Result<ResolvedEndpoints, DescriptorError> {
        // Prefer Interface 0 Alt 1 for Audio OUT + MIDI, Interface 1 Alt 1 for Audio IN + Feedback,
        // matching fn_80005abec..0x80005ae7b. If a firmware revision uses a non-1 alt setting or
        // different interface index, fall back cleanly to matching by transfer type & direction.
        let audio_out = self
            .find_ep(Some(0), Some(1), TransferType::Isochronous, false, 16)
            .or_else(|| self.find_ep(None, None, TransferType::Isochronous, false, 16))
            .ok_or(DescriptorError::MissingAudioOutEndpoint)?;

        let out_if = audio_out.interface_number;
        let out_alt = audio_out.alt_setting;

        // Audio IN: Bulk IN on Interface 1 Alt 1 (or any interface != out_if, fallback any Bulk IN)
        let audio_in = self
            .find_ep(Some(1), Some(1), TransferType::Bulk, true, 64)
            .or_else(|| {
                self.iter_endpoints().find(|ep| {
                    ep.interface_number != out_if
                        && ep.transfer_type() == TransferType::Bulk
                        && ep.is_in()
                        && ep.max_packet_bytes() >= 64
                })
            })
            .or_else(|| self.find_ep(None, None, TransferType::Bulk, true, 64))
            .ok_or(DescriptorError::MissingAudioInEndpoint)?;

        let in_if = audio_in.interface_number;
        let in_alt = audio_in.alt_setting;

        // Feedback IN: Isochronous IN on the Audio IN interface/alt setting (wMaxPacketSize >= 4;
        // note Windows checks >= 16 in fn_800062490, we prefer >= 16 then fallback to >= 4).
        let feedback_in = self
            .find_ep(
                Some(in_if),
                Some(in_alt),
                TransferType::Isochronous,
                true,
                16,
            )
            .or_else(|| {
                self.find_ep(
                    Some(in_if),
                    Some(in_alt),
                    TransferType::Isochronous,
                    true,
                    4,
                )
            })
            .or_else(|| self.find_ep(None, None, TransferType::Isochronous, true, 4));

        // MIDI OUT on m_pcOutInterface: Bulk OUT, fallback Interrupt OUT (fn_80001a690)
        let midi_out = self
            .find_ep(Some(out_if), Some(out_alt), TransferType::Bulk, false, 1)
            .or_else(|| {
                self.find_ep(
                    Some(out_if),
                    Some(out_alt),
                    TransferType::Interrupt,
                    false,
                    1,
                )
            });

        // MIDI IN on m_pcOutInterface: Interrupt IN, fallback Bulk IN (fn_80001a690)
        let midi_in = self
            .find_ep(
                Some(out_if),
                Some(out_alt),
                TransferType::Interrupt,
                true,
                1,
            )
            .or_else(|| self.find_ep(Some(out_if), Some(out_alt), TransferType::Bulk, true, 1));

        Ok(ResolvedEndpoints {
            speed: BusSpeed::HighSpeed,
            configuration_value: self.configuration_value,
            out_interface: out_if,
            out_alt_setting: out_alt,
            in_interface: in_if,
            in_alt_setting: in_alt,
            audio_out,
            audio_in,
            feedback_in,
            midi_out,
            midi_in,
        })
    }

    fn resolve_usb1_fs(&self) -> Result<ResolvedEndpoints, DescriptorError> {
        // fn_800068c80 describes Interface 0 Alt 1 (OUT) and Interface 1 Alt 1 (IN) at both speeds.
        let audio_out = self
            .find_ep(Some(0), Some(1), TransferType::Isochronous, false, 16)
            .or_else(|| self.find_ep(None, None, TransferType::Isochronous, false, 16))
            .ok_or(DescriptorError::MissingAudioOutEndpoint)?;
        let out_if = audio_out.interface_number;
        let out_alt = audio_out.alt_setting;

        let audio_in = self
            .find_ep(Some(1), Some(1), TransferType::Isochronous, true, 16)
            .or_else(|| {
                self.iter_endpoints().find(|ep| {
                    ep.interface_number != out_if
                        && ep.transfer_type() == TransferType::Isochronous
                        && ep.is_in()
                        && ep.max_packet_bytes() >= 16
                })
            })
            .or_else(|| self.find_ep(None, None, TransferType::Isochronous, true, 16))
            .ok_or(DescriptorError::MissingAudioInEndpoint)?;

        let midi_out = self
            .find_ep(Some(out_if), Some(out_alt), TransferType::Bulk, false, 1)
            .or_else(|| {
                self.find_ep(
                    Some(out_if),
                    Some(out_alt),
                    TransferType::Interrupt,
                    false,
                    1,
                )
            });

        let midi_in = self
            .find_ep(
                Some(out_if),
                Some(out_alt),
                TransferType::Interrupt,
                true,
                1,
            )
            .or_else(|| self.find_ep(Some(out_if), Some(out_alt), TransferType::Bulk, true, 1));

        Ok(ResolvedEndpoints {
            speed: BusSpeed::FullSpeed,
            configuration_value: self.configuration_value,
            out_interface: out_if,
            out_alt_setting: out_alt,
            in_interface: audio_in.interface_number,
            in_alt_setting: audio_in.alt_setting,
            audio_out,
            audio_in,
            feedback_in: None,
            midi_out,
            midi_in,
        })
    }

    fn find_ep(
        &self,
        iface: Option<u8>,
        alt: Option<u8>,
        ttype: TransferType,
        dir_in: bool,
        min_max_pkt: u16,
    ) -> Option<EndpointInfo> {
        self.iter_endpoints().find(|ep| {
            (iface.is_none() || iface == Some(ep.interface_number))
                && (alt.is_none() || alt == Some(ep.alt_setting))
                && ep.transfer_type() == ttype
                && ep.is_in() == dir_in
                && ep.max_packet_bytes() >= min_max_pkt
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_usb2_descriptors() -> [u8; 18 + 9 + 9 + 9 + 7 + 7 + 7 + 9 + 9 + 7 + 7] {
        let mut buf = [0u8; 18 + 9 + 9 + 9 + 7 + 7 + 7 + 9 + 9 + 7 + 7];
        let mut p = 0;

        // Device descriptor (18 B)
        let dev = [
            18, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 64, 0x62, 0x05, 0xEB, 0x03, 0x00, 0x01, 1, 2,
            0, 1,
        ];
        buf[p..p + 18].copy_from_slice(&dev);
        p += 18;

        // Config descriptor (9 B, bConfigurationValue = 1)
        let cfg = [9, 0x02, 73, 0, 2, 1, 0, 0xC0, 50];
        buf[p..p + 9].copy_from_slice(&cfg);
        p += 9;

        // IF 0 Alt 0 (zero-bandwidth)
        buf[p..p + 9].copy_from_slice(&[9, 0x04, 0, 0, 0, 0xFF, 0, 0, 0]);
        p += 9;

        // IF 0 Alt 1: Isoc OUT 0x05 (maxpkt=192), Bulk OUT 0x03 (MIDI OUT), Int IN 0x83 (MIDI IN)
        buf[p..p + 9].copy_from_slice(&[9, 0x04, 0, 1, 3, 0xFF, 0, 0, 0]);
        p += 9;
        buf[p..p + 7].copy_from_slice(&[7, 0x05, 0x05, 0x05, 192, 0, 1]);
        p += 7;
        buf[p..p + 7].copy_from_slice(&[7, 0x05, 0x03, 0x02, 64, 0, 0]);
        p += 7;
        buf[p..p + 7].copy_from_slice(&[7, 0x05, 0x83, 0x03, 64, 0, 4]);
        p += 7;

        // IF 1 Alt 0
        buf[p..p + 9].copy_from_slice(&[9, 0x04, 1, 0, 0, 0xFF, 0, 0, 0]);
        p += 9;

        // IF 1 Alt 1: Bulk IN 0x86 (512 B Audio IN), Isoc IN 0x85 (16 B, bInterval=4 Feedback)
        buf[p..p + 9].copy_from_slice(&[9, 0x04, 1, 1, 2, 0xFF, 0, 0, 0]);
        p += 9;
        buf[p..p + 7].copy_from_slice(&[7, 0x05, 0x86, 0x02, 0x00, 0x02, 0]);
        p += 7;
        buf[p..p + 7].copy_from_slice(&[7, 0x05, 0x85, 0x11, 16, 0, 4]);
        p += 7;
        assert_eq!(p, buf.len());
        buf
    }

    #[test]
    fn test_resolve_usb2_endpoints() {
        let raw = synthetic_usb2_descriptors();
        let parsed = ParsedDescriptors::parse_raw(&raw).unwrap();
        let dev = parsed.device.unwrap();
        assert_eq!(dev.id_vendor, crate::VID_DYNACORD);
        assert_eq!(dev.id_product, crate::PID_DYNACORD);

        let eps = parsed.resolve(BusSpeed::HighSpeed).unwrap();
        assert_eq!(eps.configuration_value, 1);
        assert_eq!(eps.out_interface, 0);
        assert_eq!(eps.out_alt_setting, 1);
        assert_eq!(eps.in_interface, 1);
        assert_eq!(eps.in_alt_setting, 1);
        assert_eq!(eps.audio_out.address, 0x05);
        assert_eq!(eps.audio_in.address, 0x86);
        assert_eq!(eps.audio_in.max_packet_bytes(), 512);
        assert_eq!(eps.feedback_in.unwrap().address, 0x85);
        assert_eq!(eps.feedback_in.unwrap().interval, 4);
        assert_eq!(eps.midi_out.unwrap().address, 0x03);
        assert_eq!(eps.midi_in.unwrap().address, 0x83);
    }
}
