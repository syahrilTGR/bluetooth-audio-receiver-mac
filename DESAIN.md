# Dokumen Desain: Bluetooth Audio Receiver untuk macOS

- **Status:** `APPROVED — ACC Syahril (27 Desember 2026)`
- **Lisensi:** `MIT OR Apache-2.0` (`LICENSE-MIT`, `LICENSE-APACHE`)
- **Tanggal:** 27 Desember 2026
- **Sumber kebenaran:** `HANDOFF.md`, `RISET.md`, `AGENTS.md`, dan hasil probe M0 di `hci-probe/`

> Dokumen ini memuat seluruh rancangan arsitektur sebelum implementation plan dan kode stack ditulis. Setiap klaim yang belum diuji langsung pada hardware/OS Syahril ditandai `[belum terverifikasi]`.

---

## 1. Tujuan & Konteks (Intent & Why)

Syahril sering menggunakan headset kabel yang tercolok ke Mac (ThinkPad T480 hackintosh, macOS 26.7.3 x86_64). Kebutuhannya adalah **alat pakai harian** — bukan proyek belajar dan bukan bahan konten — agar audio dari HP Android (Redmi Note 14) masuk ke headset yang sama: notifikasi HP terdengar, dan audio saat scroll HP ikut masuk bersamaan dengan audio Mac.

Di Windows 10 2004+, fungsi ini sederhana karena OS menyediakan peran A2DP sink lewat API WinRT `AudioPlaybackConnection`. macOS tidak menyediakan API setara (hanya A2DP source), `CoreBluetooth` hanya melayani BLE/GATT, dan jalur native `IOBluetooth` berisiko bentrok PSM `0x0019` dengan `bluetoothaudiod` serta mengganggu Bluetooth internal Mac. Karena dongle USB Bluetooth klon CSR8510 (`0a12:0001`) diabaikan macOS (tidak ada driver kernel yang match), aplikasi Rust dapat menguasainya penuh dari userspace via `nusb` tanpa menyentuh Bluetooth internal Mac.

---

## 2. Goals, Non-Goals, dan Anti-Goals

### Goals (v1)
1. Menerima audio Bluetooth Classic **A2DP (codec SBC)** melalui dongle USB Bluetooth `0a12:0001`.
2. Berjalan sebagai **aplikasi menu bar penjaga** yang selalu aktif:
   - Dongle dicolok → stack otomatis menyala → HP yang sudah di-pair reconnect otomatis.
   - Dongle dicabut → stack dan stream audio mati bersih tanpa crash/zombie.
3. **Pairing terkunci:** pada mode normal hanya menerima koneksi dari perangkat dengan link key tersimpan dan wajib terenkripsi. Pairing baru hanya melalui jendela singkat yang dibuka manual dari menu bar.
4. Memutar audio secara real-time ke **output default Mac** via `cpal`, tercampur dengan audio aplikasi Mac lain melalui CoreAudio, serta otomatis mengikuti perubahan output default (mis. headset kabel dicabut/dicolok). Target latensi total `< ~200 ms` `[belum terverifikasi]`.

### Non-Goals (v1)
- HFP/HSP (telepon, mikrofon)
- Codec AAC, LDAC, aptX
- Koneksi multi-perangkat aktif bersamaan
- LE Audio
- GUI selain menu bar
- Port Windows/Linux (inti protokol tetap dibuat portabel/sans-IO)

### Anti-Goals (dianggap gagal walau audio teknisnya keluar)
- Mengganggu, memutus, atau mengambil alih Bluetooth internal Mac.
- Memonopoli atau memutus audio aplikasi Mac lain.
- Memerlukan terminal, `sudo`, atau restart aplikasi manual dalam pemakaian harian.
- Hang, panic, atau menyisakan thread zombie saat dongle dicabut mendadak atau setelah Mac bangun dari sleep.
- Menerima koneksi/pairing dari perangkat asing saat mode terkunci, atau menerima channel media AVDTP tanpa enkripsi.
- Muncul klik/dropout atau latensi makin molor setelah puluhan menit karena clock drift antara HP dan Mac.

---

## 3. Kendala Lingkungan & Hardware (Constraints)

### Host, Toolchain, dan Filesystem
- **Host:** ThinkPad T480 hackintosh, macOS 26.7.3 (build 25G342), x86_64.
- **Toolchain:** Rust `1.101.0` user-space di `~/.cargo/bin` (PATH shell tidak diubah; gunakan `export PATH="$HOME/.cargo/bin:$PATH"` per sesi). Tanpa `sudo` dan tanpa instalasi system-wide.
- **Filesystem workspace:** `/Volumes/Data Shared/Project/bluetooth-audio-receiver-mac/` adalah volume **exFAT** berbagi Windows — waspadai file `._*`, tidak ada symlink maupun permission Unix (`0600` tidak berfungsi di exFAT). Build dapat diarahkan via `CARGO_TARGET_DIR` ke disk APFS lokal bila bermasalah. Data persisten sensitif (link key) wajib disimpan di volume APFS (`~/Library/Application Support/...`).

### Hardware Dongle (terverifikasi M0 `hci-probe/`)
- Enumerasi USB: `BT DONGLE10`, VID:PID `0a12:0001`, `bcdDevice 0x8891`, kelas `E0/01/01` (Bluetooth HCI standar), USB full-speed 12 Mb/s, tanpa serial number.
- Identitas chip: klon CSR8510 (`CSR8510 A10`), HCI/LMP version `6` (**Bluetooth 4.0 + EDR**; label "5.0" hanya klaim pemasaran), revision `0x3120`, manufacturer `10` (CSR), LMP subversion `0x22bb`.
- Alamat & buffer: `BD_ADDR = 00:1A:7D:DA:71:12`, ACL MTU `679` byte × `8` buffer, SCO MTU `48` byte × `16` buffer, features `bf 3e 4d fa db 3d 7b c7`, CoD awal `0x000000`.
- Perilaku OS: macOS tidak memuat driver kernel untuk dongle ini. Transport `nusb` memerlukan `set_configuration(1)` sebelum `claim_interface(0)`.

### Quirk Wajib Klon CSR8510 (`0x8891` / `0x22bb`, merujuk Linux `btusb.c`)
1. **DILARANG** mengirim `HCI_OP_SET_EVENT_FLT` (`0x0c05`) dengan `HCI_FLT_CLEAR_ALL` (`0x00`) — dapat menyebabkan lock-up (`HCI_QUIRK_BROKEN_FILTER_CLEAR_ALL`).
2. **DILARANG** menggunakan perintah stored link key di controller (`Read/Write/Delete_Stored_Link_Key`) — `HCI_QUIRK_BROKEN_STORED_LINK_KEY`. Seluruh link key disimpan dan dikelola di host.
3. **DILARANG** mengirim `Read/Write_Default_Erroneous_Data_Reporting` — `HCI_QUIRK_BROKEN_ERR_DATA_REPORTING`.
4. Kirim `HCI_Reset` (`0x0c03`) secara *best-effort* saat shutdown bersih (`HCI_QUIRK_RESET_ON_CLOSE`); lewati bila dongle sudah dicabut.
5. Jangan mengandalkan USB suspend (`HCI_QUIRK_NO_SUSPEND_NOTIFIER` pada varian ini); perlakukan I/O error pasca sleep/wake macOS sebagai siklus teardown + re-inisialisasi penuh.

---

## 4. Pendekatan yang Dipertimbangkan (Approaches)

| Pendekatan | Deskripsi | Trade-off | Status |
|---|---|---|---|
| **A — Stack sendiri lapis demi lapis di Rust di atas `nusb`** | Tulis `hci`, `pairing` (SSP), `l2cap`, `sdp`, `avdtp` sebagai state machine sans-IO; pakai crate pure-Rust standalone hanya untuk decode SBC dan I/O (`nusb`, `cpal`, `tray-icon`/`winit`). | Usaha implementasi awal lebih besar, tetapi kendali penuh atas quirk klon CSR8510, minim abstraksi asing, pure Rust tanpa FFI/toolchain C, dan tiap lapis bisa di-unit-test dengan paket biner contoh. | **DIPILIH SYAHRIL** |
| **B — `bt-classic-stack` sebagai fondasi** | Memakai crate eksternal `bt-classic-stack` (fitur `a2dp-sink`) langsung sebagai basis stack. | Mulai lebih cepat, tetapi crate sangat baru (`v0.0.x`, Des 2026) dan berisiko menyembunyikan bug protokol/quirk dongle. Hanya boleh dirujuk sebagai pembanding saat riset. | DITOLAK |
| **C — BTstack (C) via FFI** | Menanam library C BTstack melalui binding FFI. | Stack matang, tetapi menambah kompleksitas build C/FFI, persoalan lisensi BTstack, dan melanggar preferensi pure Rust. | DITOLAK |

*Catatan:* Jalur native macOS `IOBluetooth` sudah dikesampingkan lebih awal karena PSM `0x0019` kemungkinan dipegang `bluetoothaudiod` serta berisiko mengganggu Bluetooth internal Mac.

---

## 5. Arsitektur & Desain Teknis

### Gambaran Aliran Data

```text
+-----------------------------------------------------------------------+
| Main Thread (macOS)                                                   |
|   winit EventLoop + tray-icon (Menu Bar UI)                           |
|   Supervisor Status & Timer Mode Pairing (60 dtk)                     |
+-----------------------------------+-----------------------------------+
                                    | command / event channel
+-----------------------------------v-----------------------------------+
| Bluetooth Runtime & USB Supervisor (nusb)                             |
|   - watch_devices() filter VID:PID 0a12:0001                          |
|   - Endpoint dinamis: Interrupt IN (Event), Bulk IN/OUT (ACL)         |
|   - Teardown & re-init saat cabut / sleep-wake error                  |
|   - DeviceStore (APFS, 0600, atomic write)                            |
+-----------------------------------+-----------------------------------+
                                    | event / HCI pkt / ACL PDU
+-----------------------------------v-----------------------------------+
| Sans-IO Core Stack (murni, tanpa I/O, unit-testable)                  |
|   hci -> pairing (SSP) -> l2cap (Basic Mode) -> sdp / avdtp           |
|   Output: SBC frame bytes dari AVDTP Media Payload                    |
+-----------------------------------+-----------------------------------+
                                    | SBC frame -> Decode (crate pure-Rust)
                                    v
                     [ SPSC Lock-Free Ring Buffer ]
                                    | PCM
+-----------------------------------v-----------------------------------+
| Audio Engine                                                          |
|   - Adaptive Jitter Buffer (60-100 ms)                                |
|   - Fractional Resampler + Clock Drift Compensation (±0.2-0.5%)       |
|   - cpal Output Stream -> CoreAudio Default Output                    |
|   - CoreAudio DefaultOutputDevice Listener (auto-rebuild stream)      |
+-----------------------------------------------------------------------+
```

### 5.1 Transport USB (`nusb`) & Supervisor Hotplug
- Pantau hotplug dengan `nusb::watch_devices()` (memakai IOKit macOS, pure Rust, tanpa libusb), memfilter `VID:PID = 0a12:0001`.
- Saat dongle terdeteksi: beri jeda settle singkat (~200–300 ms) agar enumerasi stabil, buka device, panggil `set_configuration(1)` jika konfigurasi belum aktif, lalu `claim_interface(0)`.
- **Penemuan endpoint dinamis:** cari alamat endpoint Interrupt IN (HCI Event), Bulk OUT (ACL TX), dan Bulk IN (ACL RX) dari descriptor interface 0 (umumnya `0x81`, `0x02`, `0x82`), bukan di-hardcode.
- **Pembacaan paralel:** Interrupt IN dan Bulk IN dibaca pada thread/task terpisah agar event penting (`Number_Of_Completed_Packets`, `Disconnection_Complete`) tidak pernah terblokir antrean data ACL.
- **Reassembly transport:** rakit ulang paket HCI berdasarkan panjang di header (`2 + param_len` untuk HCI Event, `4 + data_len` untuk ACL Data).
- **Cabut mendadak & sleep/wake:** saat event disconnect USB atau I/O error muncul, hentikan loop runtime dan stream audio secara bersih, reset status UI ke `Dongle tidak tercolok`, dan siapkan re-inisialisasi otomatis ketika dongle tersedia lagi `[perilaku sleep/wake hackintosh belum terverifikasi]`.

### 5.2 Lapis HCI & Inisialisasi Controller (Sans-IO)
Urutan inisialisasi (bebas perintah terlarang klon CSR):
1. `HCI_Reset` (`0x0c03`)
2. `Read_Local_Version` (`0x1001`), `Read_BD_ADDR` (`0x1009`), `Read_Buffer_Size` (`0x1005`) — simpan `acl_mtu` (`679`) dan `acl_max_pkts` (`8`).
3. `Set_Event_Mask` (`0x0c01`) — aktifkan event standar + SSP (`IO_Capability_Request`, `IO_Capability_Response`, `User_Confirmation_Request`, `Simple_Pairing_Complete`) + `Link_Key_Request`, `Link_Key_Notification`, `Encryption_Change`, `Connection_Request`, `Connection_Complete`, `Disconnection_Complete`, `Number_Of_Completed_Packets`.
4. `Write_Simple_Pairing_Mode` (`0x0c56`, enable = `0x01`).
5. `Write_Local_Name` (`0x0c13`) dan `Write_Extended_Inquiry_Response` (`0x0c52`, memuat Complete Local Name **`BT Audio Receiver SYH`** + UUID Audio Sink `0x110B` agar HP langsung mengenali nama dan tipe audio saat scan).
6. `Write_Class_of_Device` (`0x0c24`): `0x240414` (Service: Audio `0x200000` + Rendering `0x040000`; Major: Audio/Video `0x000400`; Minor: Loudspeaker `0x000014`).
7. `Write_Scan_Enable` (`0x0c1a`): default **`0x02` (Page Scan only)** — dongle tersembunyi dari pencarian publik, tetapi HP yang sudah paired tetap dapat reconnect langsung.

**ACL Flow Control & Fragmentasi (wajib):**
- **Host→Controller TX:** lacak kredit buffer controller (awal = `acl_max_pkts`). Kurangi 1 setiap mengirim fragmen ACL; tambah kembali sesuai laporan `Number_Of_Completed_Packets` (`0x13`). Jika kredit = 0, tahan fragmen di antrean host agar buffer klon CSR tidak overflow atau hang.
- **Fragmentasi/Reassembly:** pecah L2CAP PDU menjadi fragmen `<= acl_mtu` (`679` byte) saat TX, dan rakit ulang fragmen RX (`PB = 0b10` first packet, `PB = 0b01` continuation) karena respons SDP dan paket media A2DP dapat melewati 1 fragmen HCI.

### 5.3 Keamanan, Pairing Terkunci, & Penyimpanan Link Key
- **Mode Terkunci (default):**
  - Scan Enable = `0x02` (Page Scan only).
  - Saat `Connection_Request` (`0x04`) masuk: periksa `BD_ADDR` di `DeviceStore`.
    - Tidak dikenal → `Reject_Connection_Request` (reason `0x0D` Limited Resources).
    - Dikenal → `Accept_Connection_Request` dengan role `0x01` (tetap peripheral, menghindari quirk role-switch klon CSR).
  - Saat `Link_Key_Request` (`0x17`): balas `Link_Key_Request_Reply` dengan link key 16-byte tersimpan.
- **Mode Pairing (dibuka manual dari menu bar):**
  - Scan Enable = `0x03` (Inquiry + Page Scan) dengan timer jendela singkat (**usulan agent: 60 detik**).
  - **Auto-lock (usulan agent):** segera setelah 1 `Link_Key_Notification` berhasil disimpan, waktu habis, atau dibatalkan manual, otomatis kembali ke `Write_Scan_Enable(0x02)`.
  - Menerima `Connection_Request` dari `BD_ADDR` baru maupun lama.
  - **Penanganan re-pair (revisi pasca builder check):** saat Mode Pairing aktif, jangan otomatis mengirim `Link_Key_Request_Negative_Reply` untuk semua perangkat lama yang reconnect (mencegah bond perangkat A hilang jika perangkat A kebetulan reconnect saat menambah perangkat B). Kirim `Link_Key_Request_Reply` dengan key tersimpan bila ada; bila HP sudah menghapus bond lama ("Lupakan perangkat"), HP/controller akan melaporkan kegagalan autentikasi (`PIN or Key Missing` / `Authentication Failure`), lalu percobaan ulang atau tindakan **Hapus Perangkat Tersimpan...** di menu bar akan menghapus key lama sehingga SSP baru berjalan bersih dan menimpa entri lama saat `Link_Key_Notification` tiba.
  - **Parameter SSP (dikunci):** `IO_Capability = NoInputNoOutput (0x03)` (`Just Works`), `OOB = 0x00`, dan `Authentication_Requirements = 0x04` (General Bonding, No MITM; auto-reply `User_Confirmation_Request_Reply`), digabung dengan jendela Mode Pairing 60 detik + *auto-lock* segera setelah 1 pairing berhasil. General Bonding wajib aktif agar Android menyimpan link key secara permanen. (`DisplayYesNo` / `0x05` tidak dipilih untuk v1.)
- **Kewajiban Enkripsi & Race Handling (revisi pasca builder check):**
  - Lacak status `encrypted: bool` per ACL handle dari event `Encryption_Change` (`0x08`, `status == 0x00` dan `enabled != 0`).
  - Karena Interrupt IN (`Encryption_Change`) dan Bulk IN (`L2CAP Connection_Request`) berjalan pada endpoint/thread paralel, paket L2CAP PSM `0x0019` bisa tiba lebih dulu dari event `Encryption_Change`. Oleh karena itu, bila `L2CAP Connection_Request(PSM 0x0019)` tiba saat `!encrypted`, balas **`Connection Response` dengan `Result = 0x0001` (*Pending*)** dan status `0x0001` (*Authentication Pending*), bukan langsung menolak. Tunggu hingga maksimal ~5 detik:
    - Bila `Encryption_Change(status == 0x00, enabled != 0)` tiba → kirim `Connection Response` `Result = 0x0000` (*Success*).
    - Bila timeout, `status != 0`, atau `enabled == 0` → tolak dengan `Result = 0x0003` (*Refused – security block*).
  - Untuk inisiasi enkripsi pada koneksi masuk dari perangkat tersimpan: tunggu sebentar agar HP memulai autentikasi/enkripsi; bila belum dimulai dalam ~1–2 detik (atau saat ada `Pending` pada `0x0019`), stack dapat memicu `Authentication_Requested` (`0x0411`) / `Set_Connection_Encryption` (`0x0413`) `[perilaku inisiasi enkripsi dengan role 0x01 pada klon CSR8510 belum terverifikasi — diuji di M1]`.
  - SDP PSM `0x0001` (read-only) diizinkan pada koneksi ACL yang sudah diterima agar discovery pasca-pairing di Android tidak terhambat.
- **Auto-Reconnect Aktif (`Create_Connection`) + Page Scan (dikunci):**
  - *Trigger:* setelah inisialisasi dongle selesai (saat app start dengan dongle tercolok, hotplug colok, atau recovery pasca sleep/wake) bila `DeviceStore` memiliki `last_connected`, Mode Pairing tidak aktif, belum ada ACL aktif, dan `!auto_reconnect_suppressed`.
  - *Perintah:* kirim `HCI_Create_Connection` (`0x0405`, `Packet_Type = 0xCC18`, `Page_Scan_Repetition_Mode = 0x02`, `Clock_Offset = 0x0000`, `Allow_Role_Switch = 0x01`). Batalkan lewat `Create_Connection_Cancel` (`0x0408`) jika user membuka Mode Pairing, menghapus perangkat tersimpan, atau keluar dari aplikasi.
  - *Backoff & fallback pasif:* bila gagal dengan `Page Timeout (0x04)`, lakukan retry dengan backoff terbatas (2 dtk → 5 dtk → 10 dtk → 20 dtk, maks ~4–5 percobaan), lalu hentikan paging dan tetap siaga di `Page Scan (0x02)` agar tidak membebani radio/klon CSR8510.
  - *Supresi disconnect manual:* bila `Disconnection_Complete` (`0x05`) membawa reason `0x13` (*Remote User Terminated*), `0x14`, atau `0x15`, set `auto_reconnect_suppressed = true` agar dongle tidak mem-page balik tepat setelah Syahril memutus dari HP. Reset supresi pada dongle replug, sleep/wake recovery, klik **Sambungkan Sekarang** di menu bar, atau saat HP reconnect sendiri. Untuk reason `0x08` (*Connection Timeout*), tidak disupresi (boleh retry terbatas).
  - *Enkripsi & pembukaan AVDTP pasca `Create_Connection`:* setelah `Connection_Complete (0x00)` dari paging aktif, host memulai `Authentication_Requested` (`0x0411`) lalu `Set_Connection_Encryption` (`0x0413`). Setelah `Encryption_Change` aktif, tunggu ~1,5–2 detik apakah Redmi Note 14 membuka L2CAP PSM `0x0019` sendiri; jika tidak, lanjut ke fallback **AVDTP Initiator minimal** (lihat §5.6) `[perilaku Redmi Note 14 pasca Create_Connection dari sink belum terverifikasi — diuji di M1/M3]`.
- **Kebijakan Single-Device & `DeviceStore` (v1, usulan agent):**
  - Skema `devices.json` tetap berbentuk array (siap diperluas di masa depan), tetapi pada v1 hanya **1 koneksi ACL audio aktif** sekaligus. Jika perangkat tersimpan kedua mencoba connect saat perangkat pertama terhubung, tolak dengan reason `0x0D`.
  - Tombol **Hapus Perangkat Tersimpan...** di menu bar menghapus entri terpilih (atau seluruh isi store bila dikonfirmasi) dan langsung memutus koneksi ACL aktif jika perangkat tersebut sedang terhubung.
- **Penyimpanan Link Key (APFS):**
  - Path: `~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json` (volume APFS lokal, bukan exFAT).
  - Permission direktori `0700`, file `0600`.
  - Tulis atomik: tulis ke file sementara di direktori yang sama → set mode `0600` → `rename`.
  - Struktur: field top-level `last_connected` (opsional `bd_addr`, diperbarui setiap koneksi terenkripsi berhasil) dan array entri perangkat (`bd_addr`, `link_key` 16 byte hex, `key_type`, dan `name` opsional).

### 5.4 Lapis L2CAP (Sans-IO, Basic Mode)
- **Signaling Channel CID `0x0001`:**
  - `Connection Request/Response` (`0x02`/`0x03`)
  - `Configuration Request/Response` (`0x04`/`0x05`) — negosiasi MTU dua arah hingga kedua sisi masuk state `OPEN`; tangani flag continuation `C=1` dan option hint bit 7.
  - `Disconnection Request/Response` (`0x06`/`0x07`)
  - `Echo Request/Response` (`0x08`/`0x09`)
  - **`Information Request/Response` (`0x0A`/`0x0B`)** — balas InfoType `0x0002` (Extended Features = `0x00000000`, Basic Mode) dan InfoType `0x0003` (Fixed Channels = `0x00000002`). Wajib dibalas karena stack Bluetooth Android (Fluoride/GD) selalu mengirimkannya setelah ACL naik; mengabaikannya memicu jeda timeout 5–10 detik atau disconnect.
- **Routing PSM:**
  - `0x0001` → SDP server.
  - `0x0019` → AVDTP (dengan gerbang enkripsi `encrypted == true`; jika belum terenkripsi saat request masuk, balas `Pending (0x0001)` dan tunggu hingga ~5 detik seperti diatur di §5.3).
  - PSM lain → `Connection Response` dengan result `0x0002` (*PSM not supported*).

### 5.5 Server SDP (Sans-IO)
- Tangani `SDP_ServiceSearchRequest` (`0x02`), `SDP_ServiceAttributeRequest` (`0x04`), dan `SDP_ServiceSearchAttributeRequest` (`0x06`, utama dipakai Android), lengkap dengan `ContinuationState` untuk respons yang melampaui `MaximumAttributeByteCount` atau L2CAP MTU.
- Record v1 (**Audio Sink**):
  - `ServiceClassIDList`: `[0x110B]`
  - `ProtocolDescriptorList`: `[[L2CAP 0x0100, PSM 0x0019], [AVDTP 0x0019, v1.3 0x0103]]`
  - `BrowseGroupList`: `[0x1002]`
  - `LanguageBaseAttributeIDList`: `[0x656e, 0x006a, 0x0100]`
  - `BluetoothProfileDescriptorList`: `[[A2DP 0x110D, v1.3 0x0103]]`
  - `ServiceName`: `"A2DP Sink"`
  - `SupportedFeatures`: `0x0002` (Speaker) / `0x0001` (Headphone)
- **Aturan AVRCP:** jangan iklankan record SDP AVRCP (`0x110C`/`0x110E`) sebelum handler AVCTP/AVRCP benar-benar diimplementasikan, agar Android tidak gagal negosiasi Absolute Volume.

### 5.6 Lapis AVDTP Acceptor & Parser Media A2DP (Sans-IO)
- **Pemisahan channel PSM `0x0019`:** koneksi L2CAP PSM `0x0019` pertama pada satu ACL handle menjadi **Signaling Channel**; koneksi kedua (dibuka HP sesudah `AVDTP_OPEN` diterima) menjadi **Media Transport Channel** untuk SEP yang berada pada state `OPEN`.
- **SEP tunggal:** `SEID = 1`, Media Type `Audio (0x00)`, TSEP `Sink (0x01)`.
- **Signaling commands yang ditangani:** `Discover (0x01)`, `GetCapabilities (0x02)`, **`GetAllCapabilities (0x0C)`** (wajib untuk AVDTP v1.3 di Android), `SetConfiguration (0x03)`, `GetConfiguration (0x04)`, `Reconfigure (0x05)`, `Open (0x06)`, `Start (0x07)`, `Suspend (0x09)`, `Close (0x08)`, `Abort (0x0A)`.
- **Kapabilitas SBC yang diiklankan:** sampling frequency 44.1 kHz & 48 kHz; channel mode Mono, Dual Channel, Stereo, Joint Stereo; block length 4, 8, 12, 16; subbands 4, 8; allocation SNR & Loudness; bitpool min `2`, max `53`. (*Delay Reporting* `0x08` tidak diiklankan di v1 untuk menyederhanakan state machine; bisa ditambahkan jika lip-sync video membutuhkan.)
- **Parser paket media:** baca RTP header (validasi `V=2`, lewati CSRC sesuai `CC`, lewati extension header bila `X=1`) → baca 1-byte SBC Media Payload Header (periksa flag `F`). Jika `F=0`, iterasi `num_frames` frame dengan syncword `0x9C`. Jika `F=1` (fragmented, jarang terjadi di Android), log dan drop paket secara aman tanpa merusak state decoder.
- **Fallback AVDTP Initiator minimal (untuk auto-reconnect aktif):** bila ACL dibangun lewat `Create_Connection` dari Mac dan Redmi Note 14 tidak membuka L2CAP PSM `0x0019` dalam ~1,5–2 detik setelah enkripsi aktif, stack membuka L2CAP `0x0019` sebagai initiator dan menjalankan urutan minimal (`Discover` → `GetAllCapabilities`/`GetCapabilities` → `SetConfiguration` SBC → `Open`) agar HP siap mengirim `Start` begitu audio diputar `[kebutuhan jalur initiator pada Redmi Note 14 belum terverifikasi — dipastikan saat M3]`.

### 5.7 Pipeline Audio, Jitter Buffer, Clock Drift, & CoreAudio Output
- **Decoder SBC:** pakai crate standalone pure-Rust — kandidat `nanoaudio-sbc` atau `bt-classic-sbc` — dipilih melalui uji test vector sebelum implementasi M3. Jangan menulis decoder sendiri.
- **Ring buffer lock-free:** SPSC ring buffer antara thread decode Bluetooth dan callback audio real-time `cpal`. Callback audio dilarang melakukan alokasi memori, lock mutex, atau I/O.
- **Resampling + Kompensasi Clock Drift (usulan agent):**
  - HP umumnya mengirim 44.1 kHz (kadang 48 kHz), sementara output CoreAudio Mac sering berjalan di 48 kHz. Selain itu osilator HP dan Mac independen (drift puluhan–ratusan ppm).
  - Pipeline menyertakan **resampler fraksional + kendali laju adaptif** (koreksi rasio `±0.2–0.5%` berdasarkan tingkat isi jitter buffer) agar (a) mengonversi sample rate dengan mulus, dan (b) mencegah klik/underrun/overrun pada sesi dengar panjang.
- **Target latensi & mitigasi notifikasi pendek:**
  - Target latensi total `< ~200 ms` `[belum terverifikasi di hardware]`.
  - Jitter buffer awal `60–100 ms` adaptif: mulai drain saat pre-fill mencapai ~40–60 ms sesudah `AVDTP_START`, naik bertahap ke ~100 ms hanya bila terdeteksi jitter atau underrun.
  - Saat `AVDTP_SUSPEND`, koneksi ACL dan channel AVDTP tetap dijaga hidup agar notifikasi berikutnya tidak perlu handshake ulang dari nol. Pilihan apakah stream `cpal` dibiarkan terbuka (mengeluarkan hening sementara/selama ACL hidup) atau ditutup saat suspend akan diuji di M4 terhadap perilaku sleep Mac `[belum terverifikasi di macOS 26.7.3]`.
- **Mengikuti perubahan output default Mac (usulan agent):**
  - `cpal` tidak otomatis memindahkan stream aktif ketika headset kabel dicabut/dicolok di macOS. Aplikasi wajib memasang listener CoreAudio (`kAudioHardwarePropertyDefaultOutputDevice`) dan membangun ulang stream output `cpal` secara mulus tanpa memutus koneksi Bluetooth.

### 5.8 Aplikasi Menu Bar & Packaging (M5)
- Main thread menjalankan event loop `winit` + `tray-icon` (syarat macOS).
- Packaging sebagai bundle `.app` dengan `LSUIElement = true` (tanpa ikon Dock), *ad-hoc signed*, dipasang di **`/Applications/BT Audio Receiver SYH.app`** (tanpa `sudo` untuk user admin, bukan di `/Volumes/Data Shared/` exFAT; dipindah dari `~/Applications` 28 Des 2026 karena Spotlight/Apps launcher macOS 26 mengabaikan folder home), dengan `CFBundleIdentifier = local.syahril.bt-audio-receiver`.
- **Login Item (usulan agent):** jalankan otomatis saat login menggunakan plist user-space di `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist` (lebih dapat diprediksi untuk bundle `.app` *ad-hoc signed* dibandingkan `SMAppService`) `[perilaku LaunchAgents & toggle in-app di macOS 26.7.3 belum terverifikasi — diuji di M5]`.
- Secara desain akses USB via IOKit (`nusb`) tidak membutuhkan izin TCC Bluetooth, tetapi perilaku izin USB dan Login Item pada macOS 26.7.3 `[belum terverifikasi]` dan akan diuji pada M5.
- Sketsa menu bar minimal:

```text
[Ikon Menu Bar]
├── Status: Terhubung — Redmi Note 14 (Memutar)
├── ──────────────────────────────────────
├── Sambungkan Sekarang             [aktif saat dongle siap & belum terhubung]
├── Buka Mode Pairing (60 dtk)      [saat aktif: Batalkan Mode Pairing (42 dtk)]
├── Hapus Perangkat Tersimpan...    [untuk recovery re-pair]
├── ──────────────────────────────────────
└── Keluar
```

---

## 6. Rencana Milestone & Kriteria Verifikasi (M0–M6)

Setiap milestone harus diverifikasi langsung dengan Redmi Note 14 (kecuali M0) sebelum lanjut, dan hasil tes dilaporkan apa adanya termasuk kegagalan.

| Milestone | Scope yang Dibangun | Kriteria Verifikasi Konkret |
|---|---|---|
| **M0 — Probe HCI** *(SELESAI)* | `hci-probe/` dengan `nusb`: claim interface, HCI Reset, Read Local Version/BD_ADDR/Buffer Size/Features/Name/CoD. | Semua perintah dijawab status `0x00`; data hardware tercatat di `RISET.md`. |
| **M1 — Inisialisasi & Pairing** | Transport USB + `hci` (sans-IO) + `pairing` (SSP `Just Works`) + `Create_Connection` aktif + `DeviceStore` (`0600`). | Dongle muncul sebagai `BT Audio Receiver SYH` di Redmi Note 14 saat mode pairing dibuka; pairing berhasil & link key tersimpan di `~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json` (`0600`); perangkat asing ditolak saat terkunci; reconnect pasif maupun aktif (`Create_Connection`) terenkripsi (`Encryption_Change` aktif), termasuk backoff & supresi saat diputus manual dari HP. |
| **M2 — L2CAP & SDP** | `l2cap` (Basic Mode + `Information Request`) + server `sdp` (record Audio Sink `0x110B`). | Query SDP dari HP berhasil mengembalikan record A2DP Sink v1.3 tanpa jeda timeout 5–10 detik. |
| **M3 — AVDTP & Decode ke WAV** | `avdtp` acceptor (`GetAllCapabilities`, media channel) + fallback initiator minimal + parser RTP/SBC + crate decoder SBC terpilih. | HP mulai streaming audio; terverifikasi apakah Redmi Note 14 membuka AVDTP sendiri pasca `Create_Connection` atau memakai fallback initiator minimal; frame SBC diterima, di-decode, dan disimpan ke file WAV yang dapat diputar jernih tanpa distorsi. |
| **M4 — Playback Real-Time** | SPSC ring buffer + jitter buffer adaptif + resampler/clock-drift + `cpal` + listener output default CoreAudio. | Audio HP bunyi bersamaan dengan audio Mac; suspend/resume (notifikasi & jeda scroll) dan cabut-colok headset kabel mulus; tidak drift/klik saat uji dengar 30+ menit; pengukuran latensi nyata tercatat. |
| **M5 — Menu Bar, Hotplug, Packaging** | `winit` + `tray-icon`, hotplug `nusb::watch_devices()`, timer pairing mode 60 dtk, `.app` `LSUIElement`, ad-hoc sign, Login Item. | Colok dongle → status berubah & HP auto-connect; cabut dongle mendadak → mati bersih tanpa hang/zombie; bangun dari sleep pulih otomatis; pairing mode bisa dibuka/dibatalkan dari menu. |
| **M6 — AVRCP & Evaluasi AAC** *(di luar v1 — dikerjakan pasca M5, dikunci Syahril)* | AVCTP + AVRCP Target (absolute volume & play/pause); evaluasi AAC. | Tombol volume HP sinkron dengan volume receiver dan kontrol media bekerja. |

---

## 7. Keputusan Produk yang Dikunci Syahril (Final)

Keempat keputusan produk berikut sudah dikunci oleh Syahril:

1. **Nama perangkat Bluetooth, nama app, & bundle ID:**
   - Bluetooth local name / EIR: **`BT Audio Receiver SYH`** (diganti dari `Syahril Mac Receiver` 28 Des 2026 atas ACC Syahril)
   - Nama app: **`BT Audio Receiver SYH.app`**
   - Bundle ID: **`local.syahril.bt-audio-receiver`**
   - Path `DeviceStore`: `~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json`
2. **Posisi AVRCP (M6 — volume absolut & play/pause):** **belakangan (pasca M5)**. v1 fokus pada A2DP codec SBC; tombol volume HP tetap berfungsi lewat gain software Android.
3. **Metode konfirmasi pairing SSP:** **`Just Works` (`NoInputNoOutput`, `Authentication_Requirements = 0x04`)** digabung dengan jendela Mode Pairing 60 detik + *auto-lock* segera setelah 1 pairing berhasil.
4. **Mekanisme auto-reconnect:** **Aktif (`Create_Connection`) ke perangkat terakhir + *Page Scan* (`0x02`)**, dengan backoff terbatas, supresi setelah disconnect manual dari HP, dan fallback AVDTP Initiator minimal bila Redmi Note 14 tidak membuka PSM `0x0019` sendiri.

---

## 8. Ringkasan Keputusan Usulan Agent & Hal yang Diserahkan ke Builder

### Keputusan Usulan Agent (dapat dikoreksi Syahril saat ACC final)
- Lokasi dokumen desain di `DESAIN.md` (root repo git) dan daftar kutipan sumber di `REFERENCES.md` (aturan *clean-room*: tidak menyalin kode GPL dari referensi kernel Linux).
- Durasi jendela Mode Pairing **60 detik** dengan **auto-lock** segera setelah 1 pairing berhasil.
- Detail backoff `Create_Connection` terbatas (**2 dtk → 5 dtk → 10 dtk → 20 dtk**, maks ~4–5 percobaan) sebelum fallback ke *Page Scan* pasif, serta tombol **Sambungkan Sekarang** di menu bar untuk mereset supresi disconnect manual.
- **Re-pair aman (revisi builder check):** saat Mode Pairing aktif, tetap balas `Link_Key_Request_Reply` jika ada key tersimpan; hanya hapus key lama bila terjadi kegagalan autentikasi (bond dihapus di HP) atau lewat tombol **Hapus Perangkat Tersimpan...** di menu bar (yang juga memutus ACL aktif bila perlu).
- **Gerbang enkripsi anti-race (revisi builder check):** `L2CAP Connection_Request(PSM 0x0019)` yang tiba sebelum `Encryption_Change` dibalas `Pending (0x0001)` (timeout ~5 dtk) dan dapat memicu `Authentication_Requested`/`Set_Connection_Encryption` bila HP belum memulai, bukan langsung reject.
- Kebijakan **single-device aktif** di v1 (tolak koneksi perangkat kedua dengan reason `0x0D` saat 1 perangkat aktif; skema `devices.json` tetap array dengan field top-level `last_connected`).
- Menyertakan **resampler fraksional + kompensasi clock drift** dan **listener CoreAudio `kAudioHardwarePropertyDefaultOutputDevice`**.
- Penyimpanan link key di `~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json` (`0700` dir, `0600` file, tulis atomik).
- Lokasi instalasi bundle `.app` di **`/Applications/BT Audio Receiver SYH.app`** (tanpa `sudo` untuk user admin) dan mekanisme Login Item berbasis `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist`.
- Deteksi endpoint USB dinamis + penerapan 5 quirk CSR8510 (`0x8891` / `0x22bb`).

### Diserahkan ke Builder (Implementation Plan)
- Evaluasi dan pemilihan akhir crate decoder SBC (`nanoaudio-sbc` vs `bt-classic-sbc`) dengan test vector.
- Struktur Cargo workspace / crate internal dan pembagian modul Rust.
- Pilihan implementasi resampler (custom Hermite 4-tap vs crate ringan) dan ukuran pasti ring buffer.
- Detail threading/channel (`std::thread` vs async executor untuk `nusb`) serta strategi unit test paket biner sans-IO.

