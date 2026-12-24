//! Saved user settings (`~/.config/dynacord-usb/config`), one `key = value` per line.

use std::io;
use std::path::PathBuf;

use dynacord_proto::{LatencyPreset, SampleRate};

use crate::priority::PriorityMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub rate: SampleRate,
    pub preset: LatencyPreset,
    pub quantum: u32,
    /// USB playback queue in ms; `None` = automatic.
    pub buffer_ms: Option<u32>,
    pub priority: PriorityMode,
    /// Also offer every channel and pair as its own mono/stereo device.
    pub split_devices: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            rate: SampleRate::Hz48000,
            preset: LatencyPreset::Normal,
            quantum: 256,
            buffer_ms: None,
            priority: PriorityMode::Ask,
            split_devices: true,
        }
    }
}

pub fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("dynacord-usb").join("config"))
}

impl Settings {
    pub fn set(&mut self, key: &str, v: &str) -> Result<(), String> {
        let bad = || format!("Invalid value '{v}' for {key}");
        match key {
            "rate" => {
                self.rate = v
                    .parse()
                    .ok()
                    .and_then(SampleRate::from_u32)
                    .ok_or_else(|| format!("{} (44100, 48000, 88200, 96000)", bad()))?;
            }
            "preset" => {
                self.preset = LatencyPreset::from_name(v).ok_or_else(|| {
                    format!(
                        "{} (highspeed, rapid, fast, normal, relaxed-normal, relaxed)",
                        bad()
                    )
                })?;
            }
            "quantum" => {
                self.quantum = v
                    .parse()
                    .ok()
                    .filter(|q| (16..=8192).contains(q))
                    .ok_or_else(|| format!("{} (16-8192)", bad()))?;
            }
            "buffer" => {
                self.buffer_ms = if v == "auto" {
                    None
                } else {
                    let ms = v.parse().ok().filter(|ms| (2..=100).contains(ms));
                    Some(ms.ok_or_else(|| format!("{} (auto, 2-100 ms)", bad()))?)
                };
            }
            "priority" => {
                self.priority = PriorityMode::from_name(v)
                    .ok_or_else(|| format!("{} (ask, always, never)", bad()))?;
            }
            "devices" => {
                self.split_devices = match v {
                    "all" => true,
                    "main" => false,
                    _ => return Err(format!("{} (all, main)", bad())),
                };
            }
            _ => return Err(format!("Unknown setting '{key}'")),
        }
        Ok(())
    }

    fn apply_text(&mut self, text: &str) {
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let res = match line.split_once('=') {
                Some((k, v)) => self.set(k.trim(), v.trim()),
                None => Err(format!("Cannot read '{line}'")),
            };
            if let Err(e) = res {
                eprintln!("[dynacord-usb] Ignoring saved setting: {e}");
            }
        }
    }

    /// Saved settings, or defaults. A damaged file never stops the driver.
    pub fn load() -> Self {
        let mut s = Self::default();
        if let Some(text) = path().and_then(|p| std::fs::read_to_string(p).ok()) {
            s.apply_text(&text);
        }
        s
    }

    pub fn to_text(self) -> String {
        format!(
            "rate = {}\npreset = {}\nquantum = {}\nbuffer = {}\npriority = {}\ndevices = {}\n",
            self.rate.as_u32(),
            self.preset.label().to_ascii_lowercase().replace(' ', "-"),
            self.quantum,
            self.buffer_ms
                .map_or_else(|| "auto".to_string(), |ms| ms.to_string()),
            self.priority.label(),
            if self.split_devices { "all" } else { "main" }
        )
    }

    pub fn save(self) -> io::Result<PathBuf> {
        let p = path().ok_or_else(|| io::Error::other("no home directory"))?;
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&p, self.to_text())?;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_and_tolerate_damage() {
        for preset in ["highspeed", "relaxed-normal", "relaxed"] {
            let mut a = Settings::default();
            for (k, v) in [
                ("rate", "96000"),
                ("preset", preset),
                ("quantum", "512"),
                ("buffer", "15"),
                ("priority", "never"),
                ("devices", "main"),
            ] {
                a.set(k, v).unwrap();
            }
            let mut b = Settings::default();
            b.apply_text(&a.to_text());
            assert_eq!(a, b);
        }
        let mut c = Settings::default();
        c.apply_text("garbage\nrate = 12\nbuffer = 0\n# note\npreset = fast\n");
        assert_eq!(c.preset, LatencyPreset::Fast);
        assert_eq!((c.rate, c.buffer_ms), (SampleRate::Hz48000, None));
    }
}
