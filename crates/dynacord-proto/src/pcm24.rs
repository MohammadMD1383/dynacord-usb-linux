//! Packed 24-bit signed little-endian PCM (`S24_3LE`) codecs matching
//! `usbEncode24STD` (`0x8000812e0`) and `usbDecode24` (`0x800080330`) in `dyncrd_u.sys`.
//!
//! All internal host audio frames use 32-bit left-aligned signed PCM (`S32_LE`,
//! top 24 bits significant, bottom byte `0x00`), matching both `dmaDecode16To04At32Bit`
//! and `usbEncode24STD`.

/// Encode interleaved 4-channel `S32_LE` frames (top 24 bits) into packed `S24_3LE`
/// bytes (12 bytes per frame) for USB 2.0 High-Speed Isochronous OUT.
///
/// Returns the number of bytes written (`frames_encoded * 12`).
pub fn encode_s24_3le_4ch(frames: &[[i32; 4]], dst: &mut [u8]) -> usize {
    let max_frames = core::cmp::min(frames.len(), dst.len() / 12);
    let mut off = 0usize;
    let mut i = 0usize;
    while i < max_frames {
        let f = frames[i];
        let mut ch = 0usize;
        while ch < 4 {
            let s = f[ch] as u32;
            dst[off] = ((s >> 8) & 0xFF) as u8;
            dst[off + 1] = ((s >> 16) & 0xFF) as u8;
            dst[off + 2] = ((s >> 24) & 0xFF) as u8;
            off += 3;
            ch += 1;
        }
        i += 1;
    }
    off
}

/// Encode interleaved 2-channel `S32_LE` frames (from 4-ch buffer channels 0..2) into
/// packed `S24_3LE` bytes (6 bytes per frame) for USB 1.1 Full-Speed Isochronous OUT.
///
/// Returns the number of bytes written (`frames_encoded * 6`).
pub fn encode_s24_3le_2ch_from_4ch(frames: &[[i32; 4]], dst: &mut [u8]) -> usize {
    let max_frames = core::cmp::min(frames.len(), dst.len() / 6);
    let mut off = 0usize;
    let mut i = 0usize;
    while i < max_frames {
        let f = frames[i];
        let s0 = f[0] as u32;
        let s1 = f[1] as u32;
        dst[off] = ((s0 >> 8) & 0xFF) as u8;
        dst[off + 1] = ((s0 >> 16) & 0xFF) as u8;
        dst[off + 2] = ((s0 >> 24) & 0xFF) as u8;
        dst[off + 3] = ((s1 >> 8) & 0xFF) as u8;
        dst[off + 4] = ((s1 >> 16) & 0xFF) as u8;
        dst[off + 5] = ((s1 >> 24) & 0xFF) as u8;
        off += 6;
        i += 1;
    }
    off
}

/// Decode USB 1.1 Full-Speed Isochronous IN packed `S24_3LE` bytes (2 channels = 6 bytes/frame)
/// into 4-channel `S32_LE` frames (channels 2 and 3 zeroed).
///
/// Returns the number of frames decoded.
pub fn decode_s24_3le_2ch_to_4ch(src: &[u8], dst: &mut [[i32; 4]]) -> usize {
    let max_frames = core::cmp::min(src.len() / 6, dst.len());
    let mut off = 0usize;
    let mut i = 0usize;
    while i < max_frames {
        let s0 = ((src[off] as u32) << 8)
            | ((src[off + 1] as u32) << 16)
            | ((src[off + 2] as u32) << 24);
        let s1 = ((src[off + 3] as u32) << 8)
            | ((src[off + 4] as u32) << 16)
            | ((src[off + 5] as u32) << 24);
        dst[i] = [s0 as i32, s1 as i32, 0, 0];
        off += 6;
        i += 1;
    }
    max_frames
}

/// Convert `f32` audio sample (`-1.0 ..= 1.0`) to 24-bit left-aligned `i32` (`S32_LE`).
#[inline]
pub fn f32_to_s32_24(sample: f32) -> i32 {
    let clamped = if sample >= 1.0 {
        1.0
    } else if sample <= -1.0 {
        -1.0
    } else if sample.is_nan() {
        0.0
    } else {
        sample
    };
    let scaled = (clamped * 8_388_607.0) as i32;
    (scaled.clamp(-8_388_608, 8_388_607) as u32).wrapping_shl(8) as i32
}

/// Convert 24-bit left-aligned `i32` (`S32_LE`) to `f32` (`-1.0 ..= 1.0`).
#[inline]
pub fn s32_24_to_f32(sample: i32) -> f32 {
    (sample >> 8) as f32 * (1.0 / 8_388_608.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_s24_3le_4ch_golden() {
        let frames = [[
            0x7FFF_FF00u32 as i32, // +full-scale -> [FF, FF, 7F]
            0x8000_0000u32 as i32, // -full-scale -> [00, 00, 80]
            0xFFFF_FF00u32 as i32, // -1          -> [FF, FF, FF]
            0x1234_5600u32 as i32, // +0x123456   -> [56, 34, 12]
        ]];
        let mut wire = [0u8; 12];
        assert_eq!(encode_s24_3le_4ch(&frames, &mut wire), 12);
        assert_eq!(
            wire,
            [
                0xFF, 0xFF, 0x7F, // Ch 0
                0x00, 0x00, 0x80, // Ch 1
                0xFF, 0xFF, 0xFF, // Ch 2
                0x56, 0x34, 0x12, // Ch 3
            ]
        );
    }

    #[test]
    fn test_s24_3le_2ch_roundtrip() {
        let frames = [
            [0x1234_5600, 0xABCD_EF00u32 as i32, 0x7777_7700, 0x1111_1100],
            [0x8000_0000u32 as i32, 0x7FFF_FF00, 0, 0],
        ];
        let mut wire = [0u8; 12];
        assert_eq!(encode_s24_3le_2ch_from_4ch(&frames, &mut wire), 12);
        let mut out = [[0i32; 4]; 2];
        assert_eq!(decode_s24_3le_2ch_to_4ch(&wire, &mut out), 2);
        assert_eq!(out[0], [0x1234_5600, 0xABCD_EF00u32 as i32, 0, 0]);
        assert_eq!(out[1], [0x8000_0000u32 as i32, 0x7FFF_FF00, 0, 0]);
    }

    #[test]
    fn test_f32_conversion() {
        assert_eq!(f32_to_s32_24(0.0), 0);
        assert_eq!(f32_to_s32_24(1.0), 0x7FFF_FF00u32 as i32);
        assert_eq!(f32_to_s32_24(-1.0), 0x8000_0100u32 as i32);
        assert!((s32_24_to_f32(0x7FFF_FF00u32 as i32) - 1.0).abs() < 1e-6);
        assert!((s32_24_to_f32(0x8000_0000u32 as i32) - (-1.0)).abs() < 1e-6);
    }
}
