//! Dual-port `M4_M4_C1` 9-byte MIDI packet framing and 256-entry UART baud pacing.
//!
//! Verified from `dyncrd_u.sys`:
//! - MIDI IN (`AJ::inACR_M4_M4_C1` @ `0x80001b9e0`): 5 in-flight 9-byte transfers.
//! - MIDI OUT (`AJ::sendMidiOut_3` @ `0x80001b460`): event-driven chained 9-byte transfers.
//! - Packet layout:
//!   - Bytes `0..4`: Port 1 (`DYNACORD USB-MIDI`), `0xFD` = unused/ignore pad
//!   - Bytes `4..8`: Port 2 (`DYNACORD SystemCtrl`), `0xFD` = unused/ignore pad
//!   - Byte  `8`:    C-port byte (default `0xE0`, initialized at `0x80001ac2d` / `0x80001be99`)
//! - Pacing table (`0x800096010`, initialized in `fn_8000703a0`):
//!   256 cyclic entries summing to 799 bytes (`3.12109375` B/packet < `3.125` B/ms DIN-5 MIDI UART).

/// Fixed wire packet size for both MIDI IN and MIDI OUT.
pub const MIDI_PACKET_SIZE: usize = 9;
/// Padding / ignore byte in offsets `0..8`.
pub const MIDI_PAD_BYTE: u8 = 0xFD;
/// Default C-port byte placed in offset `8` on transmit.
pub const DEFAULT_CPORT_BYTE: u8 = 0xE0;
/// Concurrent MIDI IN URBs used by `dyncrd_u.sys` (`fn_80001aac0` @ `0x80001ac7c`).
pub const MIDI_IN_URB_COUNT: usize = 5;

/// Exact 256-entry MIDI OUT byte-budget table extracted verbatim from `dyncrd_u.sys` `@ 0x800096010`:
/// - Indices `0..248`: `[4, 3, 3, 3, 3, 3, 3, 3]` repeated 31 times (775 bytes)
/// - Indices `248..256`: `[3, 3, 3, 3, 3, 3, 3, 3]` (24 bytes)
/// - Sum = `799` bytes / `256` packets = `3.12109375` bytes/packet.
pub const MIDI_OUT_PACING_TABLE: [u8; 256] = {
    let mut t = [3u8; 256];
    let mut i = 0;
    while i < 248 {
        t[i] = 4;
        i += 8;
    }
    t
};

/// Decoded contents of one incoming 9-byte `M4_M4_C1` packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedMidiPacket {
    pub port1: [u8; 4],
    pub port1_len: usize,
    pub port2: [u8; 4],
    pub port2_len: usize,
    pub cport: u8,
}

impl DecodedMidiPacket {
    pub fn port1_bytes(&self) -> &[u8] {
        &self.port1[..self.port1_len]
    }

    pub fn port2_bytes(&self) -> &[u8] {
        &self.port2[..self.port2_len]
    }
}

/// Decode a 9-byte `M4_M4_C1` MIDI IN packet, stripping all `0xFD` padding bytes.
pub fn decode_m4_m4_c1(pkt: &[u8; MIDI_PACKET_SIZE]) -> DecodedMidiPacket {
    let mut port1 = [0u8; 4];
    let mut port1_len = 0usize;
    let mut i = 0;
    while i < 4 {
        let b = pkt[i];
        if b != MIDI_PAD_BYTE {
            port1[port1_len] = b;
            port1_len += 1;
        }
        i += 1;
    }

    let mut port2 = [0u8; 4];
    let mut port2_len = 0usize;
    let mut j = 4;
    while j < 8 {
        let b = pkt[j];
        if b != MIDI_PAD_BYTE {
            port2[port2_len] = b;
            port2_len += 1;
        }
        j += 1;
    }

    DecodedMidiPacket {
        port1,
        port1_len,
        port2,
        port2_len,
        cport: pkt[8],
    }
}

/// Cyclic UART baud-rate pacer and 9-byte `M4_M4_C1` packet builder matching
/// `fn_80001c100` and `AJ::sendMidiOut_3` (`0x80001b460`).
#[derive(Debug, Clone)]
pub struct MidiOutPacer {
    index: u8,
    cport_byte: u8,
}

impl Default for MidiOutPacer {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiOutPacer {
    pub const fn new() -> Self {
        Self {
            index: 0,
            cport_byte: DEFAULT_CPORT_BYTE,
        }
    }

    /// Pop the next per-port byte budget (`3` or `4`) and advance the cyclic 8-bit index.
    #[inline]
    pub fn next_budget(&mut self) -> usize {
        let n = MIDI_OUT_PACING_TABLE[self.index as usize] as usize;
        self.index = self.index.wrapping_add(1);
        n
    }

    /// Build one 9-byte `M4_M4_C1` MIDI OUT packet by pulling up to `budget` bytes from
    /// `pop_port1`, up to `budget` bytes from `pop_port2`, and an optional C-port byte.
    ///
    /// Returns `Some(packet)` if at least one byte was popped from any source, or `None`
    /// if all FIFOs are empty (matching the event-driven check at `0x80001b4ab`).
    pub fn build_packet<F1, F2>(
        &mut self,
        mut pop_port1: F1,
        mut pop_port2: F2,
        next_cport: Option<u8>,
    ) -> Option<[u8; MIDI_PACKET_SIZE]>
    where
        F1: FnMut() -> Option<u8>,
        F2: FnMut() -> Option<u8>,
    {
        let budget = self.next_budget();
        let mut pkt = [MIDI_PAD_BYTE; MIDI_PACKET_SIZE];
        let mut any_data = false;

        for slot in &mut pkt[0..budget] {
            if let Some(b) = pop_port1() {
                *slot = b;
                any_data = true;
            } else {
                break;
            }
        }

        for slot in &mut pkt[4..4 + budget] {
            if let Some(b) = pop_port2() {
                *slot = b;
                any_data = true;
            } else {
                break;
            }
        }

        if let Some(c) = next_cport {
            self.cport_byte = c;
            any_data = true;
        }

        if !any_data {
            // Rewind index when nothing was transmitted so the cyclic pattern stays aligned
            self.index = self.index.wrapping_sub(1);
            return None;
        }

        pkt[8] = self.cport_byte;
        Some(pkt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pacing_table_matches_binary_verbatim() {
        let sum: u32 = MIDI_OUT_PACING_TABLE.iter().map(|&x| x as u32).sum();
        assert_eq!(sum, 799);
        assert_eq!(MIDI_OUT_PACING_TABLE[0], 4);
        assert_eq!(MIDI_OUT_PACING_TABLE[1..8], [3, 3, 3, 3, 3, 3, 3]);
        assert_eq!(MIDI_OUT_PACING_TABLE[240], 4);
        assert_eq!(MIDI_OUT_PACING_TABLE[248..256], [3, 3, 3, 3, 3, 3, 3, 3]);
    }

    #[test]
    fn test_decode_m4_m4_c1_strips_0xfd() {
        let raw = [0x90, 0x3C, 0x7F, 0xFD, 0xFD, 0xB0, 0x07, 0xFD, 0xE0];
        let dec = decode_m4_m4_c1(&raw);
        assert_eq!(dec.port1_bytes(), &[0x90, 0x3C, 0x7F]);
        assert_eq!(dec.port2_bytes(), &[0xB0, 0x07]);
        assert_eq!(dec.cport, 0xE0);
    }

    #[test]
    fn test_pacer_builds_and_roundtrips() {
        let mut pacer = MidiOutPacer::new();
        // Empty -> None
        assert!(pacer.build_packet(|| None, || None, None).is_none());

        // First packet budget is 4 bytes/port; second packet budget is 3 bytes/port
        let mut p1 = [0xF0, 0x01, 0x02, 0x03, 0x04, 0x05, 0xF7].into_iter();
        let mut p2 = [0x90, 0x3C, 0x64].into_iter();

        let pkt0 = pacer
            .build_packet(|| p1.next(), || p2.next(), None)
            .unwrap();
        assert_eq!(pkt0, [0xF0, 0x01, 0x02, 0x03, 0x90, 0x3C, 0x64, 0xFD, 0xE0]);

        let pkt1 = pacer
            .build_packet(|| p1.next(), || p2.next(), None)
            .unwrap();
        assert_eq!(pkt1, [0x04, 0x05, 0xF7, 0xFD, 0xFD, 0xFD, 0xFD, 0xFD, 0xE0]);

        let dec0 = decode_m4_m4_c1(&pkt0);
        let dec1 = decode_m4_m4_c1(&pkt1);
        assert_eq!(dec0.port1_bytes(), &[0xF0, 0x01, 0x02, 0x03]);
        assert_eq!(dec0.port2_bytes(), &[0x90, 0x3C, 0x64]);
        assert_eq!(dec1.port1_bytes(), &[0x04, 0x05, 0xF7]);
        assert_eq!(dec1.port2_bytes(), &[]);
    }
}
