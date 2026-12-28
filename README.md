<p align="center">
  <img src="assets/app-icon.png" width="160" alt="BT Audio Receiver SYH icon">
</p>

<h1 align="center">BT Audio Receiver SYH</h1>

<p align="center">
  <b>Your Mac as a Bluetooth A2DP sink.</b><br>
  Phone audio through the wired headset plugged into your Mac,
  mixed with your Mac's own audio.
</p>

<p align="center">
  <a href="https://github.com/syahrilTGR/bluetooth-audio-receiver-mac/releases"><img src="https://img.shields.io/github/v/release/syahrilTGR/bluetooth-audio-receiver-mac" alt="Release"></a>
  <img src="https://img.shields.io/badge/platform-macOS-black" alt="Platform: macOS">
  <img src="https://img.shields.io/badge/language-Rust-orange" alt="Language: Rust">
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT-blue" alt="License: MIT"></a>
</p>

Built because macOS has no equivalent of Windows'
`AudioPlaybackConnection` API — a Mac can be an A2DP *source*, never a
sink through public APIs. So this app brings its own Bluetooth
controller: a cheap CSR8510-clone USB dongle that macOS ignores,
driven directly over raw HCI from userspace, with a hand-written
Bluetooth Classic stack in Rust.

<p align="center">
  <img src="assets/menu.png" width="320" alt="Menu bar menu: locked status, connect now, open pairing mode, remove stored device, run at login, quit">
</p>

## How it works

```mermaid
flowchart TD
    Phone["Phone"] -- "A2DP / SBC" --> Dongle["USB dongle<br/>(CSR8510 clone)"]
    Dongle -- "raw HCI over USB (nusb)" --> Stack["Hand-written Classic stack<br/>HCI · L2CAP · SDP · AVDTP · SSP pairing"]
    Stack -- "SBC decode (bt-classic-sbc)" --> Jitter["Adaptive jitter buffer (60–100 ms)<br/>+ PI drift control + resampler"]
    Jitter -- "cpal / CoreAudio" --> Output["Default output<br/>(your wired headset)"]
```

The dongle is hidden from `bluetoothd` by a codeless OpenCore kext
(`contrib/CSR8510HideFromBT.kext`), so the Mac's internal Bluetooth
keeps working normally for headphones and everything else. The app
only ever touches the dongle.

## Features

- **Automatic**: starts at login, wakes when the dongle is plugged
  in, phone reconnects by itself, clean shutdown when unplugged.
- **Locked pairing**: new pairing only during a short pairing-mode
  window opened from the menu. Outside it, only devices with a stored
  link key are accepted; encryption is required.
- **Low latency**: adaptive jitter buffer with drift compensation,
  targeting well under 200 ms total — usable for scrolling video.
- **Sleep friendly**: when the phone pauses, the stream suspends and
  the audio device closes, releasing the `coreaudiod` sleep
  assertion.
- **Follows your output**: plays to the current default output
  device and follows changes (headset in/out).
- Menu bar UI in Indonesian, plus a `--cli` mode in the same binary.

## Requirements

- macOS (developed and verified on 26.7.3, Intel x86_64 hackintosh;
  the stack itself is portable Rust)
- A CSR8510-clone USB Bluetooth dongle (`0a12:0001`, sold as
  "Bluetooth 5.0", actually Bluetooth 4.0 — plenty for A2DP/SBC)
- The codeless kext from `contrib/` installed via OpenCore, so
  `bluetoothd` leaves the dongle alone (see `contrib/README.md`)
- Rust toolchain to build

## Build and install

```sh
export PATH="$HOME/.cargo/bin:$PATH"
# If the repo lives on a non-APFS volume, keep build artifacts local:
export CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target"

cargo test --workspace
./scripts/package-macos-app.sh
```

The packaging script builds the release binary, assembles
`/Applications/BT Audio Receiver SYH.app` (ad-hoc signed,
`LSUIElement` menu bar agent), generates the app icon, and registers
the bundle with LaunchServices/Spotlight. Note the app must live in
`/Applications` — `~/Applications` is ignored by the macOS 26 Apps
launcher.

## Usage

1. Plug in the dongle and launch the app. A Bluetooth-rune icon
   appears in the menu bar.
2. Open the menu and choose **Buka Mode Pairing** (pairing mode,
   60 seconds). Pair from your phone; the device shows up as
   **BT Audio Receiver SYH**.
3. Play something on the phone. Audio comes out of your Mac's
   current output device.
4. Optionally enable **Jalankan saat Login** (run at login) in the
   menu. After that, everything is automatic: dongle in, phone
   reconnects, audio plays.

Stored link keys live in
`~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json`
(permissions `0600`). Logs go to
`~/Library/Logs/local.syahril.bt-audio-receiver.log`.

## Project layout

| Path | What |
|------|------|
| `crates/bt-core` | Sans-IO Bluetooth Classic state machines (HCI/L2CAP/SDP/AVDTP) |
| `crates/bt-usb` | USB HCI transport and dongle hotplug watcher (`nusb`) |
| `crates/bt-store` | Paired-device link key storage |
| `crates/bt-audio` | Jitter buffer, drift control, resampler, playback engine |
| `apps/receiver` | Menu bar app, supervisor, tray, LaunchAgent, CLI |
| `contrib/` | Codeless OpenCore kext to hide the dongle from `bluetoothd` |
| `docs/superpowers/plans/` | Implementation plans per milestone (M0–M5) |
| `DESAIN.md` | Design document (Indonesian) |
| `RISET.md` | Research notes: Windows vs macOS A2DP sink, dongle quirks |
| `HANDOFF.md` | Project handoff notes |

## Known limitations

- SBC only (the mandatory A2DP codec). No AAC yet.
- No AVRCP yet: volume and play/pause are controlled from the phone.
- No HFP: phone calls and microphone are not routed.
- One connected source at a time.
- Ad-hoc signed: fine for your own Mac, not notarized for
  distribution.
- Never send `HCI_OP_SET_EVENT_FLT` with `HCI_FLT_CLEAR_ALL` to this
  dongle clone; it can lock up (known Linux kernel quirk).

## License

MIT — see `LICENSE-MIT`.
