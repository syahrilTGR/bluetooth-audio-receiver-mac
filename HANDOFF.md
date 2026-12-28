# Handoff: Bluetooth Audio Receiver untuk Mac (Rust, jalur dongle)

Tanggal: 27 Des 2026. Dokumen ini ringkasan sesi brainstorming + riset +
probe bersama Muse (G - Cold), untuk dilanjutkan di Antigravity.
Baca juga `RISET.md` di folder yang sama untuk detail riset dan sumber.

## Tujuan (dari Syahril, sudah dikunci)

Syahril sering memakai headset kabel yang colok ke Mac (ThinkPad T480
hackintosh, macOS 26.7.3 x86_64). Ia mau audio HP-nya (Redmi Note 14,
Android) masuk ke headset yang sama: notifikasi HP terdengar, dan saat
scroll HP suaranya ikut masuk, bersamaan dengan audio Mac. Jadi ini alat
pakai harian, bukan proyek belajar dan bukan bahan konten.

Keputusan yang sudah diambil Syahril:

1. **Jalur dongle USB Bluetooth**, bukan Bluetooth internal Mac.
   Aplikasi Rust mengendalikan dongle langsung lewat HCI mentah dari
   userspace. Bluetooth internal tetap normal untuk headphone dll.
2. **Nyala otomatis saat dongle dicolok.** Bentuk akhirnya aplikasi menu
   bar yang selalu jalan sebagai penjaga: dongle terdeteksi → stack
   Bluetooth dinyalakan → HP yang sudah pairing connect sendiri → audio
   masuk. Dongle dicabut → mati bersih. Tidak ada buka-tutup aplikasi
   manual dalam pemakaian harian.
3. **Pairing terkunci.** Pairing perangkat baru hanya dibuka manual
   (rencana: menu "Pairing mode", jendela singkat). Di luar itu hanya
   perangkat yang sudah punya link key tersimpan yang diterima; yang
   lain ditolak. HP Syahril tetap bisa reconnect kapan saja.
4. **Pendekatan A: tulis stack sendiri lapis demi lapis di Rust**
   (HCI, L2CAP, SDP, AVDTP, pairing SSP), bukan memakai crate
   `bt-classic-stack` sebagai fondasi (terlalu baru, v0.0.x Des 2026;
   boleh diaudit sebagai referensi pembanding) dan bukan menanam
   BTstack C lewat FFI.

## Kenapa bukan cara Windows / cara native macOS

- Di Windows, aplikasi "Bluetooth Audio Receiver" cuma UI tipis: sejak
  Windows 10 2004 stack Bluetooth OS sendiri jadi A2DP sink lewat API
  WinRT `AudioPlaybackConnection`. Aplikasi tidak menyentuh PCM.
- macOS tidak punya API setara; hanya peran A2DP source. CoreBluetooth
  hanya BLE. Jalur native IOBluetooth mentok di pertanyaan apakah
  sistem memberi PSM 0x0019 ke aplikasi (kemungkinan dipegang
  bluetoothaudiod). Jalur dongle menghindari seluruh persoalan itu
  karena macOS mengabaikan dongle ini (tidak ada driver kernel yang
  match, controller aktif tetap yang internal).

## Hardware dongle (sudah diprobe, fakta terverifikasi)

- Enumerasi USB: `BT DONGLE10`, VID:PID `0a12:0001`, bcdDevice `0x8891`,
  kelas `E0/01/01` (Bluetooth HCI standar), full-speed 12 Mb/s, tanpa
  serial number.
- Dijual sebagai "Bluetooth 5.0", tetapi chip mengaku HCI/LMP version 6
  = **Bluetooth 4.0**, nama lokal `CSR8510 A10`, revision `0x3120`,
  manufacturer 10 (CSR), LMP subversion `0x22bb`. Ini klon CSR8510.
  Untuk A2DP Classic + SBC cukup (ada EDR); tidak ada LE Audio.
- BD_ADDR: `00:1A:7D:DA:71:12`. ACL MTU 679, 8 buffer; SCO MTU 48,
  16 buffer. Features: `bf 3e 4d fa db 3d 7b c7`. CoD awal `0x000000`.
- **Quirk wajib diingat:** klon CSR ini bisa lock-up kalau menerima
  `HCI_OP_SET_EVENT_FLT` dengan `HCI_FLT_CLEAR_ALL`. Jangan kirim
  perintah itu saat inisialisasi (kernel Linux punya quirk khusus
  untuk dongle persis ini).

## Yang sudah terbukti jalan (probe HCI, 27 Des 2026)

- Rust terinstall di Mac via rustup user-space: rustc/cargo 1.101.0 di
  `~/.cargo/bin`. PATH shell **tidak** diubah; per sesi jalankan
  `export PATH="$HOME/.cargo/bin:$PATH"`.
- Program probe ada di `hci-probe/` (crate `nusb` 0.2.10, pure Rust,
  IOKit di macOS, tanpa libusb). Ia claim interface 0 setelah
  `set_configuration(1)` (konfigurasi memang belum aktif untuk device
  tanpa driver), kirim perintah HCI lewat control endpoint
  (bmRequestType class/device, request 0), baca event di interrupt
  endpoint `0x81`. Semua perintah dijawab status `0x00`: Reset, Read
  Local Version, Read BD_ADDR, Read Buffer Size, Read Local Supported
  Features, Read Local Name, Read Class of Device.
- Jalankan ulang: `cd hci-probe && cargo run` (dengan PATH di atas).

## Lokasi project

- Di Mac: `/Volumes/Data Shared/Project/bluetooth-audio-receiver-mac/`
  (aturan Syahril: project kode di Mac ditaruh di
  `/Volumes/Data Shared/Project/`, bukan di home).
- Volume itu exFAT berbagi dengan Windows: waspadai file `._*` dan
  batasan filesystem non-APFS. Saran Muse: arahkan `CARGO_TARGET_DIR`
  ke disk APFS lokal (mis. `~/Library/Caches/...`) kalau build di
  exFAT bertingkah aneh.
- Salinan riset + probe juga ada di workspace Muse:
  `~/workspace/bluetooth-audio-receiver-mac/` (`RISET.md`, `hci-probe/`).

## Desain yang diusulkan Muse (belum di-ACC Syahril sebagai dokumen)

Brainstorming berhenti di titik: pendekatan A dipilih, dokumen desain
formal belum ditulis dan belum disetujui. Usulan arsitektur Muse:

- **Modul lapis demi lapis**, state machine murni (sans-IO) agar bisa
  dites tanpa hardware: `hci` (transport nusb: control=command,
  interrupt=event, bulk=ACL), `l2cap`, `sdp` (server: record Audio
  Sink 0x110B + A2DP 0x110D, PSM 0x0019; AVRCP target menyusul),
  `avdtp` (acceptor: Discover, Get Capabilities, Set Configuration,
  Open, Start, Suspend, Close, Abort), `pairing` (SSP, IO capability
  NoInputNoOutput alias Just Works, simpan link key), `audio`
  (jitter buffer + playback).
- **Codec: SBC saja untuk v1** (codec wajib A2DP, HP akan fallback).
  Decoder SBC jangan ditulis sendiri; kandidat crate standalone
  pure-Rust: `nanoaudio-sbc` (MIT, no_std) atau `bt-classic-sbc`
  (fixed-point, allocation-free, dari keluarga bt-classic tapi bisa
  standalone). Evaluasi dengan test vector, lalu pilih.
- **Playback:** `cpal` ke output default Mac, mengikuti perubahan
  output (headset kabel dicolok/dicabut), dicampur CoreAudio dengan
  audio aplikasi lain. Ring buffer lock-free antara thread Bluetooth
  dan callback audio. Target latensi total < ~200 ms; jitter buffer
  awal 60–100 ms adaptif. Scroll video adalah kasus latensi yang
  terasa; notifikasi pendek berisiko kepotong di awal karena HP yang
  memutuskan membuka stream, mitigasinya jaga koneksi ACL tetap hidup.
- **Menu bar:** crate `tray-icon` + event loop `winit` di main thread
  (syarat macOS), menu minimal: status, Pairing mode, Quit. Hotplug
  dongle dideteksi aplikasi penjaga ini (nusb `watch_devices`).
  Packaging `.app` ad-hoc signed, login item.
- **Penyimpanan link key:** file di
  `~/Library/Application Support/<app>/`, permission 0600.
- **Nama yang diiklankan ke HP:** belum diputuskan Syahril. Usulan
  Muse: nama jelas seperti `BT Audio Receiver SYH` (nama final app + Bluetooth, ACC Syahril 28 Des 2026). Class of Device
  diset sebagai perangkat audio/loudspeaker + service Audio.

Milestone yang diusulkan, tiap tahap bisa diverifikasi dengan HP:

- M0 probe HCI — **selesai**.
- M1 inisialisasi controller (nama, CoD audio, scan enable, SSP):
  HP melihat dongle sebagai perangkat audio dan bisa pairing;
  link key tersimpan; reconnect terenkripsi.
- M2 L2CAP + server SDP: query SDP dari HP menemukan record A2DP sink.
- M3 AVDTP signaling + konfigurasi SBC + channel media: frame SBC
  diterima, didecode ke file WAV untuk verifikasi.
- M4 playback realtime `cpal`: jitter buffer, suspend/resume,
  disconnect/reconnect, ukur latensi.
- M5 aplikasi menu bar: hotplug dongle, pairing mode dari menu,
  status, login item, packaging.
- M6 (setelah enak dipakai harian): AVRCP absolute volume +
  play/pause; evaluasi AAC.

Non-goals v1: HFP/telepon dan mikrofon, AAC, multi-perangkat
bersamaan, LE Audio, port Windows/Linux (inti stack dibuat portabel
saja), GUI selain menu bar.

## Catatan proses

- Sesi ini memakai skill superpowers brainstorming (baru diinstall ke
  Muse 27 Des 2026, v7.1.0, 15 skill `superpowers-*` di custom
  skills Muse; hook SessionStart plugin native tidak ikut karena CLI
  `muse` tidak ada di VM Muse). Di Antigravity, superpowers bisa
  diinstall native: `agy plugin install https://github.com/obra/superpowers`.
- Langkah berikutnya menurut alur brainstorming: tulis dokumen desain
  (intent, goals/non-goals, constraints, approaches A/B/C di atas,
  keputusan Syahril, hal yang diserahkan ke builder), minta ACC
  Syahril, baru buat implementation plan. Jangan lompat langsung ke
  kode stack sebelum desain di-ACC, kecuali spike yang disepakati.
- Keputusan terbuka yang masih milik Syahril: nama perangkat yang
  diiklankan; apakah M6 AVRCP masuk scope awal atau belakangan.
  Keputusan teknis yang diserahkan ke builder: pilihan crate decoder
  SBC, struktur crate/workspace, detail threading, strategi tes.

## Status implementasi (28 Des 2026)

M0–M5 selesai dan terverifikasi hardware dengan Redmi Note 14
(`AA:BB:CC:DD:EE:FF`), kecuali uji fisik yang dicatat di plan M5:

- M1: HCI + locked pairing SSP Just Works + auto-reconnect aktif +
  `DeviceStore` APFS `0600` + transport `nusb`.
- M2: L2CAP Basic Mode + SDP server Audio Sink `0x110B` / A2DP v1.3.
- M3: AVDTP v1.3 acceptor + fallback initiator 2.000 ms (terbukti wajib
  di Redmi Note 14), RTP/SBC, decoder `bt-classic-sbc 0.0.6`, WAV.
- M4: ring buffer SPSC lock-free, jitter adaptif 60–100 ms + PI drift,
  resampler cubic Hermite, `cpal` CoreAudio default output,
  `SuspendedWarm` 3 dtk → `Closed` (melepas assertion sleep
  `coreaudiod`, terverifikasi via `pmset -g assertions`).
- M5: polish audio (cold-start backlog trim + PI anti-windup), hotplug
  supervisor `nusb::watch_devices()` (settle 250 ms, retry sleep/wake
  2 dtk), aplikasi menu bar `winit` + `tray-icon` (pairing mode 60 dtk,
  Hapus Perangkat Tersimpan, toggle Login Item LaunchAgent), mode
  `--cli`, dan packaging `scripts/package-macos-app.sh` →
  `/Applications/BT Audio Receiver SYH.app` (`LSUIElement`, ad-hoc
  signed). Log menu bar: `~/Library/Logs/local.syahril.bt-audio-receiver.log`.
- Koeksistensi BT internal Intel vs CSR8510 selesai via kext codeless
  `contrib/CSR8510HideFromBT.kext` (terverifikasi, lihat
  `contrib/README.md`).
- Berikutnya M6 (pasca v1): AVRCP absolute volume + play/pause,
  evaluasi AAC.
