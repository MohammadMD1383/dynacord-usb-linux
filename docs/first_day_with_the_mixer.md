# First day with the mixer

This page takes you from plugging in to recording, and tells you what to do if a step fails. You need nobody else for it.
Version 0.3 was tested with a simulated mixer only, so go through steps 1 to 5 once before you rely on it.

## Before you have the mixer

```bash
dynacord-usb run --virtual      # stop the normal driver first: systemctl --user stop dynacord-usb.service
```

This runs the whole driver with a pretend mixer. Its four inputs carry test tones, and the control center works as usual.

## Steps

**1. Plug in and check the connection.** Turn all faders down. Use a cable of at most 3 m, without a hub.

```bash
systemctl --user stop dynacord-usb.service
dynacord-usb doctor --save doctor.txt
```

Every line should say OK, and the speed should be `HighSpeed`.

**2. Test the sound without any other program.** This plays tones to USB 1-4 and records all inputs for 8 seconds.

```bash
dynacord-usb test-tone --seconds 8 --wav test.wav
```

Slowly raise the fader of a USB input on the mixer. You should hear a steady tone without clicks.

**3. Start the driver** and open the *Dynacord Control Center*.

```bash
systemctl --user enable --now dynacord-usb.service
dynacord-usb status
```

It should say "Working, no problems". Talk into a microphone and look at the input levels:

| Input | What it carries | Silent? |
| :--- | :--- | :--- |
| 1-2 | Master L/R, or MON 1/2 (see "USB Record Routing" in the mixer's manual) | Raise the master fader |
| 3-4 | AUX 1/2, or AUX and MON on the CMS 600-3 | Raise that send on the channel **and** the fader of that bus |

**4. Record.** Press *Record*, wait a minute, press *Stop recording*, and listen to the file in your music folder under `Dynacord`.

**5. Leave it running for an hour** with music playing and a recording on. Then look at *What happened* in the control center.
If it lists no problem, the driver is ready for real work.

**Before a live show:** use the standard settings, switch *Always record* on, and do step 5 with the same computer and cable.

## If something is wrong

| What you see | What to do |
| :--- | :--- |
| "Waiting for the console" | Try another cable and USB port. `lsusb` must list `0562:03eb`. |
| "The console cannot be opened" | Unplug the mixer, run `sudo udevadm control --reload-rules`, plug it in again. |
| Output dropouts | Set *USB safety* to *Safest* and *Block size* to 512. Close heavy programs. Use the power supply on a laptop. |
| "Input lost" | The same, and connect the mixer directly to the computer instead of a hub. |
| "The console stopped sending audio" | The driver starts it again by itself. If it repeats: `dynacord-usb reset`, or switch the mixer off and on. Try 48 kHz. |
| Loud clicks on inputs 1 and 3 | *Repair clicks* must be on. If they stay, change the sample rate once and back. |
| Hum or wrong pitch in one program | Set that program to the same sample rate as the driver. |
| No sound devices in the desktop | `systemctl --user restart pipewire wireplumber`, then `systemctl --user restart dynacord-usb.service` |
| Settings are a mess | Delete `~/.config/dynacord-usb` and restart the driver. |
| Nothing helps | Go back to the last version that worked for you: install the older package from the [releases page](https://github.com/MohammadMD1383/dynacord-usb-linux/releases). |

Keep a problem report for anybody who helps you, right after the problem happened: *Menu > Save problem report* in the
control center, or `dynacord-usb report --save report.txt`. Attach it with `doctor.txt` to a
[new issue](https://github.com/MohammadMD1383/dynacord-usb-linux/issues).

## Less delay, once everything works

Change one thing at a time and repeat step 5 after each change:

1. *Block size* 128.
2. *USB safety*: *Short*, then *Very short*.
3. *Clock*: *Console (test)*. The mixer then sets the pace for all sound on the computer. Nothing is converted, and the
   delay is shorter. It needs PipeWire 1.0 or later. In the simulation every sample arrives unchanged, but nobody has
   tried it with a real mixer. Go back to *Computer* if anything sounds wrong.
