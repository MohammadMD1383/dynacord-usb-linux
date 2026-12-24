//! Golden vectors captured by executing the original codec functions of `dyncrd_u.sys` 2.9.95.2
//! in a CPU emulator (`analysis/emulate_golden.py`) on random input. These tests compare our
//! clean-room implementation with the behaviour of the real driver, not with our own reading of it.

use dynacord_proto::dma_i2s::decode_dma_buffer_4ch;
use dynacord_proto::midi::MIDI_OUT_PACING_TABLE;
use dynacord_proto::pcm24::{decode_s24_3le_2ch_to_4ch, encode_s24_3le_4ch};

fn i32s(raw: &[u8]) -> Vec<i32> {
    raw.chunks_exact(4)
        .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
        .collect()
}

fn frames4(raw: &[u8]) -> Vec<[i32; 4]> {
    i32s(raw)
        .chunks_exact(4)
        .map(|f| f.try_into().unwrap())
        .collect()
}

/// `dmaDecode16To04At32Bit` @ `0x800009220`.
#[test]
fn bulk_in_decoder_matches_windows_driver() {
    let want = frames4(include_bytes!("golden/dma_decode_out.bin"));
    let mut got = vec![[0i32; 4]; want.len()];
    let n = decode_dma_buffer_4ch(include_bytes!("golden/dma_decode_in.bin"), &mut got);
    assert_eq!(n, want.len());
    assert_eq!(got, want);
}

/// `usbEncode24STD` @ `0x8000812e0`.
#[test]
fn iso_out_encoder_matches_windows_driver() {
    let input = frames4(include_bytes!("golden/encode24_in.bin"));
    let want = include_bytes!("golden/encode24_out.bin");
    let mut got = vec![0u8; want.len()];
    assert_eq!(encode_s24_3le_4ch(&input, &mut got), want.len());
    assert_eq!(got, want);
}

/// `usbDecode24` @ `0x800080330` (USB 1.1 capture).
#[test]
fn full_speed_decoder_matches_windows_driver() {
    let want = i32s(include_bytes!("golden/decode24_out.bin"));
    let mut got = vec![[0i32; 4]; want.len() / 2];
    let n = decode_s24_3le_2ch_to_4ch(include_bytes!("golden/decode24_in.bin"), &mut got);
    assert_eq!(n, want.len() / 2);
    for (f, w) in got.iter().zip(want.chunks_exact(2)) {
        assert_eq!(f[..2], *w);
    }
}

/// 256-entry MIDI OUT byte budget table @ `0x800096010`.
#[test]
fn midi_pacing_table_matches_windows_driver() {
    assert_eq!(
        &MIDI_OUT_PACING_TABLE,
        include_bytes!("golden/midi_pacing.bin")
    );
}
