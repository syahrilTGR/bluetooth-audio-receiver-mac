# Bluetooth Audio Receiver untuk macOS (Rust) — Riset Awal

Tanggal: 27 Des 2026. Permintaan Syahril: bikin Bluetooth audio receiver buat Mac
seperti di Windows, pakai Rust. Tahap ini baru studi + rencana, belum ada kode.

## Cara kerja di Windows

- Aplikasi "Bluetooth Audio Receiver" di Microsoft Store (buatan Mark Smirnov,
  pihak ketiga, bukan Microsoft) itu pada dasarnya UI tipis.
- Sejak Windows 10 versi 2004 (build 19041), stack Bluetooth Windows sendiri
  yang mengimplementasikan peran **A2DP sink** (PC menerima audio stereo dari
  HP), diekspos lewat API WinRT `Windows.Media.Audio.AudioPlaybackConnection`.
- Alur aplikasi: HP di-pair dulu lewat Settings, lalu aplikasi memantau
  perangkat dengan `DeviceWatcher` + `AudioPlaybackConnection.GetDeviceSelector()`,
  membuat koneksi via `TryCreateFromId(deviceId)`, memanggil `StartAsync()`
  (mengizinkan koneksi masuk dari sumber audio) lalu `OpenAsync()` (menyambung).
  Pairing saja tidak mengaktifkan sink; aplikasi harus tetap jalan memegang
  objek koneksi.
- Semua kerja berat diurus OS: SDP, signaling + media AVDTP di L2CAP PSM 25
  (0x0019), negosiasi codec (SBC/AAC), decode, dan routing ke output default
  Windows. Aplikasi tidak pernah melihat PCM.
- Batasan API itu: kontrol AVRCP (play/pause dari PC) dan HFP/HSP (telepon)
  tidak diekspos; murni terima audio media satu arah.

## Kondisi di macOS

- **Tidak ada API publik setara `AudioPlaybackConnection`.** macOS hanya
  menyediakan peran A2DP *source* (Mac kirim audio ke headphone/speaker).
- `CoreBluetooth` hanya untuk BLE/GATT — tidak relevan untuk A2DP Classic.
- `IOBluetooth` adalah framework Bluetooth Classic: inquiry, pairing, RFCOMM,
  channel L2CAP, dan publikasi record SDP
  (`IOBluetoothSDPServiceRecord.publishedServiceRecordWithDictionary:`).
  Binding Rust-nya ada: crate `objc2-io-bluetooth`.
- Artinya di Mac kita tidak bisa sekadar "menyalakan" sink; kita harus
  **mengimplementasikan sendiri** sisi sink-nya di atas L2CAP mentah:
  1. Publikasi record SDP Audio Sink (UUID 0x110B, profil A2DP 0x110D,
     ProtocolDescriptorList L2CAP PSM 0x0019 + AVDTP).
  2. State machine AVDTP acceptor: Discover, Get Capabilities /
     Get All Capabilities, Set Configuration, Open, Start, Suspend, Close,
     Abort, Reconfigure. Channel signaling dan channel media sama-sama
     L2CAP PSM 25 (dua koneksi).
  3. Parsing paket media (header RTP-like AVDTP), decoder SBC (codec wajib
     A2DP; tawarkan SBC saja dulu, HP akan fallback ke SBC), AAC belakangan.
  4. Jitter buffer + resample + playback CoreAudio (crate `cpal`).
  5. Discoverable + Class of Device sementara sebagai perangkat audio
     (`IOBluetoothHostController.setClassOfDevice:forTimeInterval:`, berlaku
     30–120 detik, perlu diperbarui berkala) dan API privat discoverable
     ala blueutil (`IOBluetoothPreferenceSetDiscoverableState`).
  6. AVRCP target (AVCTP PSM 0x0017) untuk play/pause/volume: fase lanjut.
- Pairing tetap urusan macOS; HP mungkin perlu re-pair agar cache SDP/CoD
  Mac yang baru terbaca sebagai perangkat audio.

## Gerbang penentu (belum terverifikasi)

Apple mendokumentasikan: kalau PSM yang diminta di record SDP sedang dipakai,
sistem akan menetapkan PSM alternatif. PSM 0x0019 kemungkinan sudah dipegang
`bluetoothaudiod` untuk peran source. Dua kemungkinan:

- PSM 0x0019 diberikan ke aplikasi kita (atau HP menghormati PSM alternatif
  dari SDP) dan notifikasi channel L2CAP masuk sampai ke aplikasi →
  jalur native IOBluetooth layak, lanjut implementasi AVDTP.
- PSM ditolak/dialihkan dan HP tetap menembak 0x0019 → jalur native mati.
  Cadangan: dongle USB Bluetooth kedua yang diambil alih mentah via HCI
  (libusb) dan stack Classic penuh di Rust (SDP/L2CAP/AVDTP/SBC; crate
  `bt-classic-stack` punya fitur `a2dp-sink` tapi masih sangat baru,
  perlu audit), atau terima bahwa ini bukan Bluetooth (AirPlay/Wi-Fi).

Preseden pendukung: proyek btkb berhasil mempublikasi record SDP HID dengan
PSM tetap 0x0011/0x0013 di macOS modern, jadi publikasi PSM tetap bukan
mustahil secara umum. Tapi PSM AVDTP bisa saja diperlakukan khusus.

## Kondisi Mac Syahril (probe read-only 27 Des 2026)

- ThinkPad T480 hackintosh, macOS 26.7.3 (build 25G342), x86_64.
- Bluetooth controller: `THIRD_PARTY_DONGLE`, transport USB, state On,
  supported services termasuk A2DP/AVRCP/HFP. Perilaku bisa beda dari Mac asli.
- Belum ada toolchain Rust (`cargo`/`rustc` tidak ditemukan); Xcode dan
  `swiftc` tersedia.
- Aplikasi nanti perlu bundle .app dengan `NSBluetoothAlwaysUsageDescription`
  (TCC) dan ad-hoc signing; delegate IOBluetooth dibuat dari Rust lewat
  `objc2` (`define_class!`).

## Dongle USB yang dicolok Syahril (probe 27 Des 2026, 18:52 WIB)

- Terenumerasi sebagai `BT DONGLE10`, VID:PID `0a12:0001` (CSR), bcdDevice
  `0x8891`, kelas `E0/01/01` (Wireless/RF/Bluetooth HCI standar), USB
  full-speed 12 Mb/s, tanpa serial number.
- Descriptor persis sama dengan klon CSR8510 "fake CSR" yang dikenal kernel
  Linux: HCI/LMP 4.0, nama lokal `CSR8510 A10`, BD_ADDR pola `00:1A:7D:DA:7x:xx`.
  Quirk penting: klon ini bisa lock-up kalau menerima
  `HCI_OP_SET_EVENT_FLT` dengan `HCI_FLT_CLEAR_ALL` — jangan kirim perintah
  itu saat inisialisasi. BT 4.0 + EDR cukup untuk A2DP SBC.
- **macOS tidak mengambil alih dongle ini.** Controller aktif di
  `SPBluetoothDataType` tetap yang internal (alamat sama seperti sebelum
  dongle dicolok), hanya ada satu `IOBluetoothHCIController` (Built-In),
  dan tidak ada driver kernel yang match ke interface dongle.
- Konsekuensinya jalur HCI mentah jadi menarik, bukan sekadar cadangan:
  dongle khusus untuk receiver, Bluetooth internal tetap normal untuk
  headphone dsb., dan tidak perlu bertarung dengan `bluetoothd` soal PSM.
  Dari Rust bisa pakai crate `nusb` (pure Rust, IOKit di macOS, tanpa
  libusb); catatan nusb: device dengan driver kernel tidak bisa diakses
  (dongle ini tidak punya), dan karena `bDeviceClass != 0x00` tanpa driver
  dikenal, konfigurasi USB mungkin perlu di-set manual
  (`Device::set_configuration`).
- Harga jalur ini: kita menulis stack Classic sendiri di atas HCI
  (pairing/SSP, L2CAP, SDP, AVDTP, AVRCP, penyimpanan link key), bukan
  cuma AVDTP di atas IOBluetooth. Crate `bt-classic-stack` (sans-IO, ada
  fitur `a2dp-sink`) kandidat untuk diaudit sebelum menulis dari nol.
- Di Mac belum ada Homebrew, libusb, maupun Rust; `python3` sistem ada
  tanpa pyusb. Probe HCI pertama paling bersih sekalian jadi program Rust
  pertama: install rustup, program `nusb` kecil yang claim interface 0,
  kirim HCI Reset lewat control endpoint, baca event di interrupt endpoint,
  lalu Read Local Version / Read BD_ADDR / Read Buffer Size.

## Hasil probe HCI (27 Des 2026, 18:58 WIB) — LOLOS

- Rust terinstall di Mac via rustup user-space (`~/.cargo`, tanpa sudo,
  `--no-modify-path`): rustc/cargo 1.101.0. PATH belum diubah; pakai
  `export PATH="$HOME/.cargo/bin:$PATH"` per sesi.
- Program probe di `hci-probe/` (repo ini) dan di Mac
  `/Volumes/Data Shared/Project/bluetooth-audio-receiver-mac/hci-probe/`
  (dipindah ke sana 27 Des 2026 atas perintah Syahril; folder project Mac
  memang di `/Volumes/Data Shared/Project/`), crate `nusb` 0.2.10.
  Claim interface 0 sukses setelah `set_configuration(1)` (konfigurasi
  memang belum aktif, sesuai catatan nusb).
- Semua perintah dijawab status 0x00: HCI Reset, Read Local Version
  (HCI/LMP 6 = BT 4.0, revision 0x3120, manufacturer 10 CSR, LMP
  subversion 0x22bb — persis sidik klon CSR8510), Read BD_ADDR
  `00:1A:7D:DA:71:12`, Read Buffer Size (ACL MTU 679, 8 buffer; SCO MTU
  48, 16 buffer), features `bf 3e 4d fa db 3d 7b c7`, nama lokal
  `CSR8510 A10`, CoD masih 0x000000.
- Catatan versi: Syahril menyebut dongle ini dijual sebagai Bluetooth 5.0,
  tetapi controller melaporkan HCI/LMP version 6, yang berarti Bluetooth
  4.0 (versi 9 baru 5.0). Jadi label 5.0 itu klaim pemasaran klon CSR8510,
  bukan kemampuan chip. Untuk A2DP Classic + SBC ini tidak masalah (EDR
  cukup); yang tidak dapat adalah fitur 5.0/LE Audio.
- Kesimpulan: fondasi jalur dongle terbukti. Berikutnya stack Classic di
  atas HCI (audit `bt-classic-stack` dulu vs tulis sendiri), dimulai dari
  inisialisasi controller (nama, CoD audio, scan enable, SSP) sampai HP
  bisa pairing ke dongle.

## Rencana bertahap

- **Fase 0 — probe go/no-go (murah, menentukan segalanya):** program kecil
  yang mempublikasi record SDP Audio Sink PSM 0x0019, mencatat PSM yang
  benar-benar ditetapkan sistem, menyalakan discoverable + CoD audio,
  mendaftarkan notifikasi buka channel L2CAP, lalu Syahril mencoba connect
  dari HP (Redmi Note 14). Sukses = paket AVDTP Discover tiba di aplikasi.
  Probe bisa Swift dulu (toolchain sudah ada) atau langsung Rust setelah
  install rustup.
- **Fase 1 — MVP audio:** AVDTP acceptor + SBC saja, dump ke WAV dulu untuk
  verifikasi, lalu playback `cpal` dengan jitter buffer.
- **Fase 2 — aplikasi beneran:** menu bar app, reconnect otomatis, AVRCP,
  volume absolut, mungkin AAC.

## Sumber utama

- Microsoft Learn: `AudioPlaybackConnection` (StartAsync/OpenAsync/
  TryCreateFromId/GetDeviceSelector), artikel "Enable audio playback from
  remote Bluetooth-connected devices".
- Spesifikasi A2DP v1.4.1 (Bluetooth SIG): record SDP Audio Sink, PSM AVDTP.
- Dokumentasi Apple `IOBluetoothSDPServiceRecord.publishedServiceRecord(with:)`
  (PSM alternatif bila sedang dipakai) dan `IOBluetoothHostController`
  (`setClassOfDevice:forTimeInterval:`).
- Chromium `bluetooth_socket_mac.mm` (pola registrasi service SDP + verifikasi
  PSM di macOS), blueutil (API privat discoverable), btkb (preseden PSM tetap).
- Crate: `objc2-io-bluetooth`, `cpal`, `bt-classic-stack` (cadangan HCI).

## Temuan implementasi M1–M5 (28 Des 2026)

- **Akar masalah koeksistensi BT internal:** `bluetoothd`
  (`bm3_usb::Found_USB_Dongle`) hanya meloloskan dongle USB dengan
  `bDeviceClass` `0xE0`/`0xEF`/`0xFF`. CSR8510 (`0xE0`) menimpa kandidat
  `THIRD_PARTY_DONGLE` milik Intel internal, inisialisasi Apple HCI ke
  klon gagal, lalu `bluetoothExternalDongleFailed = %01` mematikan BT
  internal. Solusi terverifikasi: kext codeless
  `CSR8510HideFromBT.kext` menyuntikkan `bDeviceClass = 254` khusus
  `0a12:0001`/`bcdDevice 0x8891`; `bluetoothd` melewatinya, BT internal
  tetap `State: On` (`%00`), `nusb` tetap bisa membuka dongle.
- **Fallback AVDTP initiator wajib di Redmi Note 14:** setelah
  `Create_Connection` aktif + enkripsi, HP tidak membuka L2CAP PSM
  `0x0019` sendiri; sink harus membuka channel dan menjalankan
  Discover → GetAllCapabilities → SetConfiguration → Open setelah jeda
  ~2.000 ms.
- **Cold-start backlog CoreAudio:** render pertama bisa membawa
  backlog ~143 ms; transisi Buffering → Playing memangkas ke target
  60 ms saat gain nol (tanpa klik), dan integral PI dibekukan saat
  error > 20 ms (conditional integration, clamp ±1000 ppm) agar tidak
  windup/overshoot.
- **Sleep assertion:** stream `cpal` yang dibiarkan terbuka menahan
  assertion sleep `coreaudiod`; pola `SuspendedWarm` 3 dtk → `Closed`
  melepasnya (terverifikasi `pmset -g assertions` bersih).
