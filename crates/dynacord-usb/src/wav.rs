//! Crash-safe 24-bit WAV writer. The header is brought up to date while recording, so after a power
//! cut the file still opens and only the last moments are missing. Files beyond 4 GB turn into
//! RF64 (EBU Tech 3306), which recording apps open like a normal WAV file.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

/// 24-bit little-endian samples of the four channels.
pub type PackedFrame = [u8; 12];

pub fn pack(f: &[i32; 4]) -> PackedFrame {
    let mut out = [0; 12];
    for (o, v) in out.chunks_exact_mut(3).zip(f) {
        o.copy_from_slice(&v.to_le_bytes()[1..]);
    }
    out
}

const HEADER_BYTES: u64 = 104;

pub struct WavWriter {
    file: File,
    rate: u32,
    channels: usize,
    frames: u64,
    /// Largest size that fits the classic format; lower only in tests.
    riff_limit: u64,
    buf: Vec<u8>,
}

impl WavWriter {
    pub fn create(path: &Path, rate: u32, channels: usize) -> io::Result<Self> {
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let mut w = Self {
            file,
            rate,
            channels,
            frames: 0,
            riff_limit: u32::MAX as u64,
            buf: Vec::new(),
        };
        w.file.write_all(&w.header(0))?;
        Ok(w)
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    fn data_bytes(&self) -> u64 {
        self.frames * self.channels as u64 * 3
    }

    fn header(&self, extra_bytes: u64) -> Vec<u8> {
        let data = self.data_bytes();
        let riff = HEADER_BYTES - 8 + data + (data & 1) + extra_bytes;
        let big = riff > self.riff_limit;
        let align = self.channels as u32 * 3;
        let size32 = |v: u64| if big { u32::MAX } else { v as u32 }.to_le_bytes();
        let mut h = Vec::with_capacity(HEADER_BYTES as usize);
        h.extend(if big { b"RF64" } else { b"RIFF" });
        h.extend(size32(riff));
        h.extend(b"WAVE");
        // Room for the 64-bit sizes, which are only known to be needed later.
        h.extend(if big { b"ds64" } else { b"JUNK" });
        h.extend(28u32.to_le_bytes());
        h.extend((if big { riff } else { 0 }).to_le_bytes());
        h.extend((if big { data } else { 0 }).to_le_bytes());
        h.extend((if big { self.frames } else { 0 }).to_le_bytes());
        h.extend(0u32.to_le_bytes());
        h.extend(b"fmt ");
        h.extend(40u32.to_le_bytes());
        h.extend(0xFFFEu16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE
        h.extend((self.channels as u16).to_le_bytes());
        h.extend(self.rate.to_le_bytes());
        h.extend((self.rate * align).to_le_bytes());
        h.extend((align as u16).to_le_bytes());
        h.extend(24u16.to_le_bytes());
        h.extend(22u16.to_le_bytes());
        h.extend(24u16.to_le_bytes());
        // No speaker positions: these are separate console channels, not surround sound.
        h.extend((if self.channels == 2 { 3u32 } else { 0 }).to_le_bytes());
        h.extend([
            1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71,
        ]);
        h.extend(b"data");
        h.extend(size32(data));
        debug_assert_eq!(h.len() as u64, HEADER_BYTES);
        h
    }

    /// Writes all frames or, if that fails, none.
    pub fn write(&mut self, frames: impl Iterator<Item = PackedFrame>) -> io::Result<()> {
        self.buf.clear();
        for f in frames {
            self.buf.extend_from_slice(&f[..self.channels * 3]);
        }
        if let Err(e) = self.file.write_all(&self.buf) {
            let _ = self.cut_rest();
            return Err(e);
        }
        self.frames += (self.buf.len() / (self.channels * 3)) as u64;
        Ok(())
    }

    /// Remove what follows the last complete frame.
    fn cut_rest(&mut self) -> io::Result<()> {
        self.file.set_len(HEADER_BYTES + self.data_bytes())?;
        self.file.seek(SeekFrom::End(0)).map(|_| ())
    }

    /// Make everything written so far survive a crash or power cut.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        // First the audio, then the header that promises it.
        self.file.sync_data()?;
        self.write_header(0)?;
        self.file.sync_data()
    }

    fn write_header(&mut self, extra_bytes: u64) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&self.header(extra_bytes))?;
        self.file.seek(SeekFrom::End(0))?;
        Ok(())
    }

    /// Adds `markers` (frame, name) and closes the file.
    pub fn finish(mut self, markers: &[(u64, String)]) -> io::Result<()> {
        // First the header: the audio must be complete even if nothing more fits on the disk.
        self.write_header(0)?;
        let mut extra = Vec::new();
        if !markers.is_empty() {
            let mut labels = Vec::from(*b"adtl");
            extra.extend(b"cue ");
            extra.extend((4 + 24 * markers.len() as u32).to_le_bytes());
            extra.extend((markers.len() as u32).to_le_bytes());
            for (id, (frame, name)) in (1u32..).zip(markers) {
                let pos = u32::try_from(*frame).unwrap_or(u32::MAX);
                extra.extend(id.to_le_bytes());
                extra.extend(pos.to_le_bytes());
                extra.extend(b"data");
                extra.extend([0; 8]);
                extra.extend(pos.to_le_bytes());
                labels.extend(b"labl");
                labels.extend((4 + name.len() as u32 + 1).to_le_bytes());
                labels.extend(id.to_le_bytes());
                labels.extend(name.as_bytes());
                labels.push(0);
                if name.len() % 2 == 0 {
                    labels.push(0);
                }
            }
            extra.extend(b"LIST");
            extra.extend((labels.len() as u32).to_le_bytes());
            extra.extend(labels);
        }
        // Two or four channels of three bytes: the audio never needs a padding byte.
        let added = self.file.write_all(&extra);
        match &added {
            Ok(()) => self.write_header(extra.len() as u64)?,
            Err(_) => self.cut_rest()?,
        }
        self.file.sync_all()?;
        added
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn file_is_valid_after_a_crash_and_grows_into_rf64() {
        let path = std::env::temp_dir().join(format!("dynacord_wav_{}.wav", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let frame = pack(&[0x0102_0300, -256, i32::MIN, 0x7FFF_FF00]);
        assert_eq!(frame, [3, 2, 1, 255, 255, 255, 0, 0, 128, 255, 255, 127]);

        let mut w = WavWriter::create(&path, 48_000, 4).unwrap();
        w.write((0..100).map(|_| frame)).unwrap();
        w.checkpoint().unwrap();
        w.write((0..50).map(|_| frame)).unwrap();
        // Crash: the header must describe exactly the 100 frames of the checkpoint.
        let b = std::fs::read(&path).unwrap();
        assert_eq!((&b[..4], &b[8..16]), (&b"RIFF"[..], &b"WAVEJUNK"[..]));
        assert_eq!(&b[96..100], b"data");
        assert_eq!(u32_at(&b, 100), 1200);
        assert_eq!(u32_at(&b, 4) as u64, HEADER_BYTES - 8 + 1200);

        w.riff_limit = 1500;
        w.finish(&[(10, "Song 1".into()), (120, "B".into())])
            .unwrap();
        let b = std::fs::read(&path).unwrap();
        assert_eq!((&b[..4], &b[12..16]), (&b"RF64"[..], &b"ds64"[..]));
        assert_eq!(u32_at(&b, 4), u32::MAX);
        assert_eq!(u32_at(&b, 20) as usize, b.len() - 8);
        assert_eq!(u32_at(&b, 28), 1800);
        assert_eq!(u32_at(&b, 36), 150);
        assert_eq!(&b[1904..1908], b"cue ");
        std::fs::remove_file(&path).unwrap();
    }
}
