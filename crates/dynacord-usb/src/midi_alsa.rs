//! ALSA Sequencer dual-port MIDI bridge exposing:
//! - Port 0: `"DYNACORD USB-MIDI"` (external DIN-5 MIDI IN/OUT)
//! - Port 1: `"DYNACORD SystemCtrl"` (Dynacord console remote/system control)
//!
//! Works transparently with ALSA, PipeWire, JACK (`pipewire-jack` / `a2jmidid`),
//! Reaper, Ardour, Qtractor, `aseqdump`, and `aconnect` without kernel modules.

use std::ffi::CString;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use alsa::seq::{self, PortCap, PortType};
use alsa::{Direction, PollDescriptors};
use dynacord_proto::MIDI_PORT_NAMES;

use crate::engine::StreamQueues;

/// Running ALSA Sequencer dual-port MIDI bridge. Joins cleanly on `Drop`.
pub struct AlsaMidiBridge {
    pub client_id: i32,
    pub port_ids: [i32; 2],
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AlsaMidiBridge {
    pub fn start(queues: Arc<StreamQueues>, external_stop: Arc<AtomicBool>) -> io::Result<Self> {
        let seq = seq::Seq::open(None, None, true).map_err(|e| {
            io::Error::other(format!("Failed to open ALSA Sequencer (/dev/snd/seq): {e}"))
        })?;

        let client_name = CString::new("Dynacord USB-MIDI").unwrap();
        seq.set_client_name(&client_name)
            .map_err(|e| io::Error::other(e.to_string()))?;

        // The defaults (200 cells of 28 bytes) make the kernel drop any SysEx above ~5.6 kB, plus the
        // message after it. 2000 cells is the kernel maximum and holds 56 kB in one event.
        let _ = seq.set_client_pool_input(2000);
        let _ = seq.input().set_input_buffer_size(65536);

        let client_id = seq
            .client_id()
            .map_err(|e| io::Error::other(e.to_string()))?;

        let mut port_ids = [0i32; 2];
        for (idx, name) in MIDI_PORT_NAMES.iter().enumerate() {
            let mut info = seq::PortInfo::empty().map_err(|e| io::Error::other(e.to_string()))?;
            let cname = CString::new(*name).unwrap();
            info.set_name(&cname);
            info.set_capability(
                PortCap::READ | PortCap::SUBS_READ | PortCap::WRITE | PortCap::SUBS_WRITE,
            );
            info.set_type(PortType::MIDI_GENERIC | PortType::HARDWARE);
            seq.create_port(&info)
                .map_err(|e| io::Error::other(e.to_string()))?;
            port_ids[idx] = info.get_port();
        }

        let local_stop = Arc::new(AtomicBool::new(false));
        let local_stop_thr = Arc::clone(&local_stop);

        let handle = thread::Builder::new()
            .name("dynacord-midi".to_string())
            .spawn(move || {
                run_midi_loop(seq, port_ids, queues, local_stop_thr, external_stop);
            })?;

        Ok(Self {
            client_id,
            port_ids,
            stop: local_stop,
            handle: Some(handle),
        })
    }
}

impl Drop for AlsaMidiBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_midi_loop(
    seq: seq::Seq,
    port_ids: [i32; 2],
    queues: Arc<StreamQueues>,
    local_stop: Arc<AtomicBool>,
    external_stop: Arc<AtomicBool>,
) {
    let mut rx_coders = match (seq::MidiEvent::new(256), seq::MidiEvent::new(256)) {
        (Ok(c0), Ok(c1)) => [c0, c1],
        _ => return,
    };
    let tx_coder = match seq::MidiEvent::new(256) {
        Ok(c) => c,
        Err(_) => return,
    };
    // Emit status byte explicitly on decode (no running-status surprises across packets)
    tx_coder.enable_running_status(false);

    let mut fds = (&seq, Some(Direction::Capture)).get().unwrap_or_default();
    let mut raw_rx_buf = [0u8; 64];
    // `snd_midi_event_decode` drops a SysEx event entirely if it does not fit, so be generous.
    let mut raw_tx_buf = vec![0u8; 65536];

    while !local_stop.load(Ordering::Relaxed) && !external_stop.load(Ordering::Relaxed) {
        let mut did_work = false;

        // 1. Drain USB MIDI IN -> ALSA Sequencer subscribers for Port 0 & Port 1
        for port_idx in 0..2 {
            let mut n = 0usize;
            while n < raw_rx_buf.len() {
                if let Some(b) = queues.midi_in[port_idx].pop_one() {
                    raw_rx_buf[n] = b;
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                did_work = true;
                let mut slice = &raw_rx_buf[..n];
                while !slice.is_empty() {
                    match rx_coders[port_idx].encode(slice) {
                        Ok((consumed, Some(mut ev))) => {
                            ev.set_source(port_ids[port_idx]);
                            ev.set_subs();
                            ev.set_direct();
                            let _ = seq.event_output_direct(&mut ev);
                            if consumed == 0 {
                                break;
                            }
                            slice = &slice[consumed..];
                        }
                        Ok((consumed, None)) => {
                            if consumed == 0 {
                                break;
                            }
                            slice = &slice[consumed..];
                        }
                        Err(_) => {
                            rx_coders[port_idx].reset_encode();
                            break;
                        }
                    }
                }
            }
        }

        // 2. Drain ALSA Sequencer incoming events -> USB MIDI OUT queues
        {
            let mut input = seq.input();
            loop {
                match input.event_input_pending(true) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                match input.event_input() {
                    Ok(mut ev) => {
                        did_work = true;
                        let dest_port = ev.get_dest().port;
                        let target_idx = if dest_port == port_ids[1] { 1 } else { 0 };
                        match tx_coder.decode(&mut raw_tx_buf, &mut ev) {
                            Ok(n) if n > 0 => {
                                queues.midi_out[target_idx].push_slice(&raw_tx_buf[..n]);
                            }
                            _ => {
                                tx_coder.reset_decode();
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        // 3. Sleep/poll briefly when idle so CPU usage is near 0%
        if !did_work {
            if !fds.is_empty() {
                let _ = alsa::poll::poll(&mut fds, 2);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}
