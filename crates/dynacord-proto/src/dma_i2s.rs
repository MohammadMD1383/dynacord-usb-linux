//! USB 2.0 High-Speed Bulk IN bit-transposed I2S audio decoder.
//!
//! Bit-exact port of `dmaDecode16To04At32Bit` (`dyncrd_u.sys`, `0x800009220..0x800009520`).
//!
//! Each 512-byte Bulk IN block contains 8 consecutive 64-byte audio frames with zero header bytes.
//! Each 64-byte frame represents one I2S LRCLK cycle captured across 8 parallel bit planes:
//! - Bytes `0..24`:  Left half-cycle, 24 BCLK cycles MSB-first (`k = 0` is bit 23 / sign bit)
//! - Bytes `24..32`: Unused / ignored
//! - Bytes `32..56`: Right half-cycle, 24 BCLK cycles MSB-first
//! - Bytes `56..64`: Unused / ignored
//!
//! Bit-plane channel mapping (4-channel Dynacord capture):
//! - Bit 0 (`mask 0x01`): Left -> Ch 0 (`MAS-L / MON 1`), Right -> Ch 1 (`MAS-R / MON 2`)
//! - Bit 1 (`mask 0x02`): Left -> Ch 2 (`AUX 1`),         Right -> Ch 3 (`AUX 2`)
//!
//! Decoded samples are 24-bit signed two's-complement, left-aligned into 32-bit `i32` (`S32_LE`,
//! lowest 8 bits `0x00`), matching `dmaDecode16To04At32Bit` exactly.

use crate::SampleRate;

/// Size in bytes of one 16-slot DMA capture block (8 audio frames x 64 bytes/frame).
pub const DMA_BLOCK_BYTES: usize = 512;
/// Size in bytes of one 16-slot DMA audio frame (Left 32 B + Right 32 B).
pub const DMA_FRAME_BYTES: usize = 64;
/// Number of 4-channel audio frames in one 512-byte DMA block.
pub const FRAMES_PER_512B_BLOCK: usize = 8;
/// Number of concurrent in-flight Bulk IN URBs used by `dyncrd_u.sys`.
pub const BULK_IN_URB_COUNT: usize = 4;

/// Calculate `(num_blocks, transfer_bytes)` for one USB 2.0 Bulk IN Audio URB
/// matching `fn_8000244d0` in `dyncrd_u.sys`.
///
/// - `mFramesPerBlock = 16` if `max_packet_size == 1024`, else `8`.
/// - `num_blocks = ((sample_rate * heartbeat_ms) / 1000) / mFramesPerBlock` (min 1).
/// - `transfer_bytes = num_blocks * max_packet_size`.
pub const fn calc_bulk_in_urb_size(
    sample_rate: SampleRate,
    heartbeat_ms: u32,
    max_packet_size: u16,
) -> (usize, usize) {
    let pkt = if max_packet_size == 0 {
        512
    } else {
        max_packet_size as usize
    };
    let frames_per_block: usize = if pkt == 1024 { 16 } else { 8 };
    let target_frames = ((sample_rate.as_u32() as usize) * (heartbeat_ms as usize)) / 1000;
    let blocks = target_frames / frames_per_block;
    let blocks = if blocks == 0 { 1 } else { blocks };
    (blocks, blocks * pkt)
}

/// Decode a single 64-byte bit-transposed I2S frame into 4 left-aligned signed `i32` samples.
#[inline]
pub fn decode_dma_frame_4ch(frame: &[u8; DMA_FRAME_BYTES]) -> [i32; 4] {
    let mut ch0: u32 = 0; // Left,  bit 0 (MAS-L / MON 1)
    let mut ch1: u32 = 0; // Right, bit 0 (MAS-R / MON 2)
    let mut ch2: u32 = 0; // Left,  bit 1 (AUX 1)
    let mut ch3: u32 = 0; // Right, bit 1 (AUX 2)

    let mut k = 0;
    while k < 24 {
        let l = frame[k] as u32;
        let r = frame[32 + k] as u32;
        ch0 = (ch0 << 1) | (l & 1);
        ch1 = (ch1 << 1) | (r & 1);
        ch2 = (ch2 << 1) | ((l >> 1) & 1);
        ch3 = (ch3 << 1) | ((r >> 1) & 1);
        k += 1;
    }

    [
        (ch0 << 8) as i32,
        (ch1 << 8) as i32,
        (ch2 << 8) as i32,
        (ch3 << 8) as i32,
    ]
}

/// Decode one 512-byte Bulk IN block (`8 x 64 B`) into 8 interleaved 4-channel `S32_LE` frames.
#[inline]
pub fn decode_dma_block_4ch(block: &[u8; DMA_BLOCK_BYTES], out_frames: &mut [[i32; 4]; 8]) {
    let mut i = 0;
    while i < FRAMES_PER_512B_BLOCK {
        let start = i * DMA_FRAME_BYTES;
        let frame_slice: &[u8; DMA_FRAME_BYTES] =
            block[start..start + DMA_FRAME_BYTES].try_into().unwrap();
        out_frames[i] = decode_dma_frame_4ch(frame_slice);
        i += 1;
    }
}

/// Decode an entire Bulk IN URB payload (multiple of 512-byte blocks; trailing partial bytes
/// `< 512` are ignored, matching `while (remaining >= 512)` in `fn_800024cc0`).
///
/// Returns the number of 4-channel audio frames written to `out_frames`.
pub fn decode_dma_buffer_4ch(raw: &[u8], out_frames: &mut [[i32; 4]]) -> usize {
    let mut written = 0usize;
    let mut off = 0usize;
    while off + DMA_BLOCK_BYTES <= raw.len() && written + FRAMES_PER_512B_BLOCK <= out_frames.len()
    {
        let block: &[u8; DMA_BLOCK_BYTES] = raw[off..off + DMA_BLOCK_BYTES].try_into().unwrap();
        let dst: &mut [[i32; 4]; 8] = (&mut out_frames[written..written + FRAMES_PER_512B_BLOCK])
            .try_into()
            .unwrap();
        decode_dma_block_4ch(block, dst);
        off += DMA_BLOCK_BYTES;
        written += FRAMES_PER_512B_BLOCK;
    }
    written
}

/// Encode 4 left-aligned `i32` samples (top 24 bits used) into a 64-byte bit-transposed I2S frame.
///
/// Provided for golden-vector round-trip verification and simulated hardware testing.
pub fn encode_dma_frame_4ch(samples: [i32; 4]) -> [u8; DMA_FRAME_BYTES] {
    let mut out = [0u8; DMA_FRAME_BYTES];
    let s0 = (samples[0] as u32) >> 8;
    let s1 = (samples[1] as u32) >> 8;
    let s2 = (samples[2] as u32) >> 8;
    let s3 = (samples[3] as u32) >> 8;

    let mut k = 0;
    while k < 24 {
        let shift = 23 - k;
        let b0 = ((s0 >> shift) & 1) as u8;
        let b1 = ((s1 >> shift) & 1) as u8;
        let b2 = ((s2 >> shift) & 1) as u8;
        let b3 = ((s3 >> shift) & 1) as u8;
        out[k] = b0 | (b2 << 1);
        out[32 + k] = b1 | (b3 << 1);
        k += 1;
    }
    out
}

/// Encode 8 4-channel frames into a 512-byte Bulk IN DMA block (for testing/simulation).
pub fn encode_dma_block_4ch(frames: &[[i32; 4]; 8]) -> [u8; DMA_BLOCK_BYTES] {
    let mut block = [0u8; DMA_BLOCK_BYTES];
    let mut i = 0;
    while i < FRAMES_PER_512B_BLOCK {
        let enc = encode_dma_frame_4ch(frames[i]);
        let start = i * DMA_FRAME_BYTES;
        block[start..start + DMA_FRAME_BYTES].copy_from_slice(&enc);
        i += 1;
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_urb_sizes_match_spec() {
        assert_eq!(
            calc_bulk_in_urb_size(SampleRate::Hz44100, 1, 512),
            (5, 2560)
        );
        assert_eq!(
            calc_bulk_in_urb_size(SampleRate::Hz48000, 1, 512),
            (6, 3072)
        );
        assert_eq!(
            calc_bulk_in_urb_size(SampleRate::Hz88200, 1, 512),
            (11, 5632)
        );
        assert_eq!(
            calc_bulk_in_urb_size(SampleRate::Hz96000, 1, 512),
            (12, 6144)
        );
        assert_eq!(
            calc_bulk_in_urb_size(SampleRate::Hz48000, 3, 512),
            (18, 9216)
        );
        assert_eq!(
            calc_bulk_in_urb_size(SampleRate::Hz96000, 5, 512),
            (60, 30720)
        );
    }

    #[test]
    fn test_golden_bit_planes_and_sign() {
        // Construct exact raw 64-byte frame by hand matching dmaDecode16To04At32Bit:
        // Ch 0 (L, bit 0) = +0x7FFFFF -> 0x7FFFFF00 (MSB 0, rest 1)
        // Ch 1 (R, bit 0) = -0x800000 -> -0x80000000 (MSB 1, rest 0)
        // Ch 2 (L, bit 1) = -1 (0xFFFFFF) -> 0xFFFFFF00 (all 1s)
        // Ch 3 (R, bit 1) = +0x123456 -> 0x12345600
        let mut raw = [0u8; 64];
        // Fill unused bytes 24..32 and 56..64 and unused upper bits 2..7 with noise to verify masking!
        for b in &mut raw[24..32] {
            *b = 0xFF;
        }
        for b in &mut raw[56..64] {
            *b = 0xFF;
        }
        let ch3_24: u32 = 0x123456;
        for k in 0..24 {
            let l_bit0 = if k == 0 { 0u8 } else { 1u8 }; // +0x7FFFFF
            let l_bit1 = 1u8; // 0xFFFFFF (-1)
            raw[k] = 0xFC | l_bit0 | (l_bit1 << 1);

            let r_bit0 = if k == 0 { 1u8 } else { 0u8 }; // -0x800000
            let r_bit1 = ((ch3_24 >> (23 - k)) & 1) as u8;
            raw[32 + k] = 0xFC | r_bit0 | (r_bit1 << 1);
        }

        let decoded = decode_dma_frame_4ch(&raw);
        assert_eq!(decoded[0], 0x7FFF_FF00u32 as i32);
        assert_eq!(decoded[1], 0x8000_0000u32 as i32);
        assert_eq!(decoded[2], 0xFFFF_FF00u32 as i32);
        assert_eq!(decoded[3], 0x1234_5600u32 as i32);
    }

    #[test]
    fn test_walking_one_all_channels_zero_crosstalk() {
        for ch in 0..4 {
            for bit in 0..24 {
                let mut input = [0i32; 4];
                input[ch] = ((1u32 << bit) << 8) as i32;
                let frame = encode_dma_frame_4ch(input);
                let out = decode_dma_frame_4ch(&frame);
                assert_eq!(out, input, "failed ch={ch} bit={bit}");
            }
        }
    }

    #[test]
    fn test_full_512b_block_roundtrip() {
        let frames: [[i32; 4]; 8] = [
            [
                0x7FFF_FF00u32 as i32,
                -256,
                0x0000_0100,
                0x8000_0000u32 as i32,
            ],
            [0x1122_3300, 0x4455_6600, 0x7788_9900, 0xAABB_CC00u32 as i32],
            [0, 0, 0, 0],
            [-0x1234_5600, 0x6543_2100, -0x0001_0000, 0x0001_0000],
            [
                0x5555_5500,
                0xAAAA_AA00u32 as i32,
                0x3333_3300,
                0xCCCC_CC00u32 as i32,
            ],
            [
                0x0F0F_0F00,
                0xF0F0_F000u32 as i32,
                0x00FF_0000,
                0xFF00_FF00u32 as i32,
            ],
            [0x0102_0300, 0x0405_0600, 0x0708_0900, 0x0A0B_0C00],
            [-256, -512, -1024, 256],
        ];
        let block = encode_dma_block_4ch(&frames);
        let mut decoded = [[0i32; 4]; 8];
        decode_dma_block_4ch(&block, &mut decoded);
        assert_eq!(decoded, frames);
    }
}
