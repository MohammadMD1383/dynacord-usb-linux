//! Saved user settings (`~/.config/dynacord-usb/config`), one `key = value` per line.

use std::io;
use std::path::PathBuf;

use dynacord_proto::{LatencyPreset, SampleRate};

use serde_json::{json, Value};

use crate::priority::PriorityMode;
use crate::recorder::{default_dir, RecorderConfig};

/// Which clock the audio system runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// Any device leads; the console's audio is resampled to follow it.
    Follow,
    /// The console leads: no resampling and less delay. Experimental.
    Console,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub rate: SampleRate,
    pub preset: LatencyPreset,
    pub quantum: u32,
    /// USB playback queue in ms; `None` = automatic.
    pub buffer_ms: Option<u32>,
    pub priority: PriorityMode,
    /// Also offer every channel and pair as its own mono/stereo device.
    pub split_devices: bool,
    pub clock: Clock,
    /// Extra playback safety with [`Clock::Console`], in ms.
    pub margin_ms: u32,
    /// Repair clicks caused by a console fault.
    pub repair: bool,
    /// Begin recording as soon as the console is there.
    pub record_auto: bool,
    pub record_dir: Option<PathBuf>,
    pub record_preroll_s: u32,
    pub record_split_min: u32,
}

/// Every setting, as used in the file, for `config` and as `--<name>` option.
pub const KEYS: [&str; 13] = [
    "rate",
    "preset",
    "quantum",
    "buffer",
    "priority",
    "devices",
    "clock",
    "margin",
    "repair",
    "record",
    "record-dir",
    "record-preroll",
    "record-split",
];

impl Default for Settings {
    fn default() -> Self {
        Self {
            rate: SampleRate::Hz48000,
            preset: LatencyPreset::Normal,
            quantum: 256,
            buffer_ms: None,
            priority: PriorityMode::Ask,
            split_devices: true,
            clock: Clock::Follow,
            margin_ms: 3,
            repair: true,
            record_auto: false,
            record_dir: None,
            record_preroll_s: 30,
            record_split_min: 0,
        }
    }
}

fn on_off(v: &str) -> Option<bool> {
    match v {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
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
            "clock" => {
                self.clock = match v {
                    "follow" => Clock::Follow,
                    "console" => Clock::Console,
                    _ => return Err(format!("{} (follow, console)", bad())),
                };
            }
            "margin" => {
                let ms = v.parse().ok().filter(|ms| (1..=50).contains(ms));
                self.margin_ms = ms.ok_or_else(|| format!("{} (1-50 ms)", bad()))?;
            }
            "repair" => self.repair = on_off(v).ok_or_else(|| format!("{} (on, off)", bad()))?,
            "record" => {
                self.record_auto = match v {
                    "auto" => true,
                    "manual" => false,
                    _ => return Err(format!("{} (manual, auto)", bad())),
                };
            }
            "record-dir" => {
                self.record_dir = match v {
                    "default" => None,
                    _ if v.starts_with('/') && !v.contains('\n') => Some(PathBuf::from(v)),
                    _ => return Err(format!("{} (a full path, or default)", bad())),
                };
            }
            "record-preroll" => {
                let s = v.parse().ok().filter(|s| *s <= 600);
                self.record_preroll_s = s.ok_or_else(|| format!("{} (0-600 seconds)", bad()))?;
            }
            "record-split" => {
                let m = v.parse().ok().filter(|m| *m <= 1440);
                self.record_split_min =
                    m.ok_or_else(|| format!("{} (minutes, 0 = one file)", bad()))?;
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

    fn entries(&self) -> Vec<(&'static str, String)> {
        let text = |v: &str| v.to_string();
        vec![
            ("rate", self.rate.as_u32().to_string()),
            (
                "preset",
                self.preset.label().to_ascii_lowercase().replace(' ', "-"),
            ),
            ("quantum", self.quantum.to_string()),
            (
                "buffer",
                self.buffer_ms
                    .map_or_else(|| text("auto"), |ms| ms.to_string()),
            ),
            ("priority", text(self.priority.label())),
            (
                "devices",
                text(if self.split_devices { "all" } else { "main" }),
            ),
            (
                "clock",
                text(match self.clock {
                    Clock::Follow => "follow",
                    Clock::Console => "console",
                }),
            ),
            ("margin", self.margin_ms.to_string()),
            ("repair", text(if self.repair { "on" } else { "off" })),
            (
                "record",
                text(if self.record_auto { "auto" } else { "manual" }),
            ),
            (
                "record-dir",
                self.record_dir
                    .as_ref()
                    .map_or_else(|| text("default"), |d| d.display().to_string()),
            ),
            ("record-preroll", self.record_preroll_s.to_string()),
            ("record-split", self.record_split_min.to_string()),
        ]
    }

    pub fn to_text(&self) -> String {
        self.entries()
            .into_iter()
            .map(|(k, v)| format!("{k} = {v}\n"))
            .collect()
    }

    pub fn to_json(&self) -> Value {
        let mut v: Value = self
            .entries()
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::from(v)))
            .collect::<serde_json::Map<_, _>>()
            .into();
        v["record-dir"] = json!(self.recorder().dir.display().to_string());
        v
    }

    pub fn recorder(&self) -> RecorderConfig {
        RecorderConfig {
            dir: self.record_dir.clone().unwrap_or_else(default_dir),
            preroll_s: self.record_preroll_s,
            split_min: self.record_split_min,
            auto: self.record_auto,
        }
    }

    /// Whether going from `old` to `self` interrupts the audio.
    pub fn stream_differs(&self, old: &Self) -> bool {
        let stream_only = |s: &Self| Self {
            record_auto: false,
            record_dir: None,
            record_preroll_s: 0,
            record_split_min: 0,
            ..s.clone()
        };
        stream_only(self) != stream_only(old)
    }

    pub fn save(&self) -> io::Result<PathBuf> {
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
                ("clock", "console"),
                ("margin", "7"),
                ("repair", "off"),
                ("record", "auto"),
                ("record-dir", "/tmp/my recordings"),
                ("record-preroll", "60"),
                ("record-split", "90"),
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
