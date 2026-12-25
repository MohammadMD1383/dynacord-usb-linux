# Control socket

The running driver listens on `$XDG_RUNTIME_DIR/dynacord-usb/control.sock`. Only the same user (and root) can use it.
`dynacord-usb status`, `record`, `mark`, `report` and `config`, and the control center, are all clients of this socket.

A request is one line of JSON, and so is each answer. An answer has `"ok": true`, or `"ok": false` and an `error` text.
A connection can carry any number of requests. A request may be up to 4096 bytes long.

| Request | Effect |
| --- | --- |
| `{"cmd":"status","events_after":0}` | Everything below, with the events whose `id` is greater than `events_after` |
| `{"cmd":"record","on":true}` | Start or stop the recorder |
| `{"cmd":"mark","name":"Song 2"}` | Marker in the running recording |
| `{"cmd":"set","key":"rate","value":"96000"}` | Change and save a setting; keys and values are those of `dynacord-usb config` |
| `{"cmd":"clear"}` | Reset the counters and the clip lights |
| `{"cmd":"report"}` | `text` for a problem report |
| `{"cmd":"fault","kind":"unplug","n":2000}` | Only with `run --virtual`, see below |

Settings that interrupt the audio are refused while a recording runs.

## Status

- `state`: `waiting` or `streaming`; `message` explains it in words. While streaming it is `Working`, `Connecting`, or
  what keeps the sound from working right now. The latter is also in `trouble`, which is null otherwise.
- `session` (only while streaming): `device`, `rate`, `channels`, `seconds`, `realtime`, `console_clock`,
  `clock_offset_ppm`, `block`, and `latency_ms`. The latency is calculated from the queue lengths. It is not
  measured, and it does not contain the converters of the console.
- `health`: counters since the driver started or since `clear`. `playback_waits` and `capture_waits` also increase when
  an application pauses, so they alone do not mean that something was audible.
- `levels.in`, `levels.out`: per channel `db`, `hold_db` (peak hold) and `clips` (times that three or more samples in a
  row were at full scale).
- `recorder`: `recording`, `file`, `seconds`, `lost`, `markers`, `free_bytes`, `free_seconds`, `error`.
  `file` is null while the recorder waits for audio. `lost` counts samples that the disk was too slow for.
- `events`: `id`, `unix_ms`, `time`, `problem`, `text`.

## Faults of the virtual console

`dynacord-usb run --virtual` runs the driver without hardware. `dynacord-usb fault <KIND> [N]` then provokes problems:

| Kind | N |
| --- | --- |
| `unplug` | Milliseconds for which the console disappears |
| `lose-input` | Blocks of 8 samples to lose |
| `stop-input` | (none) The console stops sending without an error, until the driver restarts the stream |
| `halt` | (none) The console stops completely, as a real one does when its output runs dry |
| `fail-transfers` | Input transfers to fail |
| `busy`, `no-answer`, `no-bandwidth` | Times that the console refuses to start, as if another program had it, it did not answer, or the USB port had no room. Use `unplug 300` afterwards |
| `lose-feedback` | Lose every N-th clock packet (0 = off) |
| `stale-byte` | Send every N-th sample with a wrong sign, like some consoles do (0 = off) |
