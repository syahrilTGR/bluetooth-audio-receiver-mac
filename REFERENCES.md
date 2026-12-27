# Referensi, Kutipan Sumber, dan Dependency

Dokumen ini mencatat seluruh repositori, spesifikasi, dan crate Rust yang menjadi rujukan riset maupun dependency project **BT Audio Receiver SYH** (`local.syahril.bt-audio-receiver`).

## Aturan Clean-Room & Atribusi

- Inti stack Bluetooth Classic (`hci`, `pairing`, `l2cap`, `sdp`, `avdtp`) ditulis sendiri dari spesifikasi resmi Bluetooth SIG.
- Referensi berlisensi *copyleft* — seperti driver kernel Linux `btusb.c` (`GPL-2.0`) — **hanya dirujuk untuk fakta perilaku hardware/quirk** (daftar opcode yang bermasalah pada klon CSR8510). Tidak ada kode GPL yang disalin ke repositori ini.
- Repositori ini berlisensi ganda `MIT OR Apache-2.0` (lihat `LICENSE-MIT` dan `LICENSE-APACHE`).

---

## Referensi Quirk Hardware & Protokol (bukan dependency)

| Sumber | URL | Lisensi | Peran dalam Project |
|---|---|---|---|
| **Linux kernel `drivers/bluetooth/btusb.c`** | https://github.com/torvalds/linux/blob/master/drivers/bluetooth/btusb.c | GPL-2.0 | Rujukan fakta quirk klon CSR8510 (`0a12:0001`, `bcdDevice 0x8891`, LMP subversion `0x22bb`): larangan `HCI_FLT_CLEAR_ALL`, *stored link key*, dan *erroneous data reporting*; `HCI_QUIRK_RESET_ON_CLOSE` & `HCI_QUIRK_NO_SUSPEND_NOTIFIER`. |
| **Linux Kernel Bugzilla #60824** | https://bugzilla.kernel.org/show_bug.cgi?id=60824 | — | Dokumentasi bug komunitas *"Cambridge Silicon Radio, Ltd Bluetooth Dongle unusable"* untuk sidik klon CSR8510. |
| **`MatMaul/bt-classic-rs`** | https://github.com/MatMaul/bt-classic-rs | MIT OR Apache-2.0 | Referensi pembanding arsitektur Bluetooth Classic sans-IO di Rust (tidak dipakai sebagai fondasi stack). |
| **Bluetooth SIG Specifications** | https://www.bluetooth.com/specifications/specs/ | Standar Bluetooth SIG | Acuan utama protokol: Bluetooth Core Specification (HCI, SSP, L2CAP Basic Mode, SDP), A2DP v1.3/v1.4, dan AVDTP v1.3. |

### Referensi Riset Perbandingan Jalur Native macOS vs Windows (lihat `RISET.md`)

| Sumber | Lisensi | Catatan |
|---|---|---|
| Microsoft Learn — `Windows.Media.Audio.AudioPlaybackConnection` | — | Acuan cara kerja A2DP sink native di Windows 10 2004+. |
| Apple Developer Documentation — `IOBluetooth` (`IOBluetoothSDPServiceRecord`, `IOBluetoothHostController`) | — | Acuan mengapa jalur native macOS berisiko bentrok PSM `0x0019` dengan `bluetoothaudiod`. |
| Chromium `bluetooth_socket_mac.mm` | BSD-3-Clause | Pembanding pola registrasi SDP & verifikasi PSM di macOS. |
| `toy/blueutil` | — | Referensi penggunaan API discoverable privat pada macOS (tidak dipakai di jalur dongle). |
| `btkb` | — | Preseden publikasi record SDP PSM tetap di macOS modern (tidak dipakai di jalur dongle). |

---

## Dependency Crate Rust (Permisif)

| Crate / Repo | URL | Lisensi | Kegunaan |
|---|---|---|---|
| **`nusb`** | https://github.com/kevinmehall/nusb | MIT OR Apache-2.0 | Transport USB userspace via IOKit di macOS, pure Rust (sudah terbukti pada `hci-probe/`). |
| **`bt-classic-sbc` (`0.0.6`)** | https://github.com/MatMaul/bt-classic-rs | MIT OR Apache-2.0 | Decoder SBC fixed-point, `#![no_std]`, `#![deny(unsafe_code)]`, *allocation-free* (dipakai standalone pada `crates/bt-audio`). |
| **`cpal` (`0.18.2`)** | https://github.com/RustAudio/cpal | Apache-2.0 | Playback audio real-time ke output default CoreAudio (aktif di `crates/bt-audio`). |
| **`ringbuf` (`0.6.1`)** | https://github.com/agerasev/ringbuf | MIT OR Apache-2.0 | Lock-free SPSC ring buffer untuk jalur audio real-time (aktif di `crates/bt-audio`). |
| **`futures-core` (`0.3`)** | https://github.com/rust-lang/futures-rs | MIT OR Apache-2.0 | Trait `Stream::poll_next` untuk `nusb::hotplug::HotplugWatch` di `crates/bt-usb` tanpa async runtime (sudah ada di `Cargo.lock` sebagai dependensi transitif `nusb`). |
| **`winit` (`0.30.13`)** | https://github.com/rust-windowing/winit | Apache-2.0 | *(M5 Task 4)* Event loop main thread macOS untuk aplikasi menu bar. |
| **`tray-icon` (`0.29.0`)** | https://github.com/tauri-apps/tray-icon | MIT OR Apache-2.0 | *(M5 Task 4)* Ikon dan menu bar macOS. |

### Kandidat Decoder SBC yang Tidak Dipilih

| Crate / Repo | URL | Lisensi | Catatan |
|---|---|---|---|
| **`nanoaudio-sbc`** (`AlixANNERAUD/nanoaudio`) | https://github.com/AlixANNERAUD/nanoaudio | MIT | Dievaluasi sebagai alternatif; M3 memilih `bt-classic-sbc = "0.0.6"`. |

