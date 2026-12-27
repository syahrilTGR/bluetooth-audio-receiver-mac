# AGENTS.md — Bluetooth Audio Receiver untuk Mac

Aturan kerja untuk agent apa pun (Antigravity, Muse, dll.) yang
melanjutkan project ini. Baca `HANDOFF.md` dan `RISET.md` di folder ini
sebelum menyentuh apa pun; keduanya sumber kebenaran konteks project.

## Project ini apa

Aplikasi Rust di macOS (ThinkPad T480 hackintosh, x86_64) yang membuat
Mac menerima audio Bluetooth A2DP dari HP Syahril (Redmi Note 14)
lewat dongle USB Bluetooth, lalu memutarnya ke output default Mac
(headset kabel Syahril), bersamaan dengan audio Mac. Alat pakai harian:
notifikasi HP terdengar dan audio scroll HP masuk headset yang sama.

## Keputusan Syahril yang sudah dikunci — jangan dibuka ulang

1. Jalur dongle HCI mentah dari userspace Rust. Bukan Bluetooth
   internal Mac, bukan IOBluetooth/CoreBluetooth (macOS tidak punya
   API A2DP sink).
2. Nyala otomatis saat dongle dicolok: aplikasi menu bar penjaga yang
   selalu jalan, hotplug dongle menyalakan stack, HP pairing connect
   sendiri, dongle dicabut mati bersih.
3. Pairing terkunci: pairing baru hanya saat Syahril membuka pairing
   mode secara manual (jendela singkat). Di luar itu hanya perangkat
   dengan link key tersimpan yang diterima.
4. Pendekatan A: stack Bluetooth Classic ditulis sendiri lapis demi
   lapis di Rust (HCI, L2CAP, SDP, AVDTP, SSP). Crate
   `bt-classic-stack` hanya boleh jadi referensi pembanding, bukan
   fondasi. BTstack C/FFI tidak dipakai.
5. Syahril satu-satunya pengambil keputusan. Agent bukan bosnya:
   keputusan scope, nama perangkat, dan ACC ada di Syahril.

## Alur kerja

- Dokumen desain formal belum ditulis dan belum di-ACC. Urutannya:
  tulis desain → ACC Syahril → implementation plan → kode. Jangan
  menulis kode stack sebelum desain di-ACC, kecuali spike kecil yang
  Syahril setujui eksplisit dan diberi label throwaway.
- Kerjakan per milestone di HANDOFF.md (M1 inisialisasi+pairing,
  M2 L2CAP+SDP, M3 AVDTP+SBC ke WAV, M4 playback realtime,
  M5 menu bar+hotplug+packaging, M6 AVRCP). Tiap milestone harus
  bisa diverifikasi dengan HP Syahril sebelum lanjut; laporkan hasil
  verifikasi apa adanya, termasuk yang gagal.
- State machine tiap lapis dibuat sans-IO (murni, tanpa akses
  hardware) supaya bisa di-unit-test dengan paket contoh. Tes dulu
  atau bersamaan, bukan belakangan.
- Komunikasi dengan Syahril: Bahasa Indonesia ringkas, jawaban/hasil
  dulu baru alasan, tanpa filler. Jelaskan mengapa/mekanisme, bukan
  cuma kesimpulan. Jangan langsung setuju kalau ada celah; uji
  asumsinya dengan argumen, tapi keputusan akhir tetap Syahril.
- Klaim yang belum terverifikasi ditulis sebagai belum terverifikasi.
  Jangan mengarang hasil tes, angka latensi, atau perilaku HP.

## Lingkungan

- Project di Mac: `/Volumes/Data Shared/Project/bluetooth-audio-receiver-mac/`
  (aturan Syahril: project kode di `/Volumes/Data Shared/Project/`).
- Volume itu exFAT berbagi Windows: waspadai file `._*`, tidak ada
  symlink/permission Unix. Arahkan `CARGO_TARGET_DIR` ke disk APFS
  lokal kalau build bertingkah aneh.
- Rust user-space di `~/.cargo/bin` (1.101.0), PATH shell tidak diubah:
  `export PATH="$HOME/.cargo/bin:$PATH"` per sesi.
- Jangan sudo, jangan ubah pengaturan sistem, jangan install
  system-wide tanpa instruksi eksplisit Syahril. Dependency baru
  sebutkan alasannya sebelum ditambah.

## Hardware: dongle klon CSR8510

- VID:PID `0a12:0001`, BD_ADDR `00:1A:7D:DA:71:12`, HCI/LMP version 6
  = Bluetooth 4.0 (label "5.0" cuma pemasaran). ACL MTU 679,
  8 buffer; SCO MTU 48, 16 buffer. Detail lengkap di RISET.md.
- **Jangan pernah kirim `HCI_OP_SET_EVENT_FLT` dengan
  `HCI_FLT_CLEAR_ALL`** — klon ini bisa lock-up (quirk dikenal di
  kernel Linux).
- macOS mengabaikan dongle ini (tidak ada driver kernel yang match),
  itu yang membuat jalur userspace mungkin. Transport: `nusb`,
  `set_configuration(1)` dulu, claim interface 0, perintah HCI lewat
  control endpoint, event interrupt `0x81`, ACL bulk. Contoh yang
  sudah terbukti: `hci-probe/`.
- Jangan sentuh Bluetooth internal Mac; itu tetap dipakai Syahril
  untuk headphone dan perangkat lain.

## Batasan desain v1

- Codec SBC saja (wajib di A2DP). Decoder SBC pakai crate standalone
  pure-Rust yang dievaluasi dengan test vector (kandidat:
  `nanoaudio-sbc`, `bt-classic-sbc`), jangan tulis decoder sendiri.
- Playback `cpal` ke output default, mengikuti perubahan output,
  target latensi total < ~200 ms, jitter buffer awal 60–100 ms
  adaptif. Audio HP harus bisa bunyi bersamaan dengan audio Mac.
- Link key disimpan di `~/Library/Application Support/<app>/`
  permission 0600. Enkripsi wajib untuk koneksi yang diterima.
- Non-goals v1: HFP/telepon/mikrofon, AAC, multi-perangkat, LE
  Audio, GUI selain menu bar, port OS lain.
- Keputusan terbuka milik Syahril: nama perangkat yang diiklankan ke
  HP; AVRCP (M6) masuk scope awal atau belakangan. Tanyakan, jangan
  putuskan sendiri.
