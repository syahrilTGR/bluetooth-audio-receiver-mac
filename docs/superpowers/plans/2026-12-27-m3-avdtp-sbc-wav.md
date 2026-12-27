# M3: AVDTP Signaling, Fallback Initiator, RTP/SBC Parser & WAV Decode Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Membangun lapis sans-IO `bt-core::avdtp` (acceptor v1.3 dengan `GetAllCapabilities`, pemisahan signaling/media channel, dan fallback initiator minimal pasca `Create_Connection`), parser media RTP+SBC, crate `bt-audio` (decoder `bt-classic-sbc` + `WavWriter`), serta menutup temuan entry M2 (`T2-I1`, `T2-m3`, `T2-m4`), lalu menyambungkannya ke `apps/receiver` hingga audio SBC dari Redmi Note 14 terekam bersih ke file WAV yang dapat diputar tanpa distorsi.

**Architecture:** `crates/bt-core` tetap pure sans-IO (`thiserror` saja) untuk protokol `l2cap` dan `avdtp` (signaling + RTP/SBC parser). Crate baru `crates/bt-audio` membungkus decoder SBC pure-Rust (`bt-classic-sbc = "0.0.6"`) dan writer WAV PCM16LE 44-byte tanpa dependency tambahan (nantinya menjadi rumah jitter buffer, resampler, dan `cpal` di M4). `apps/receiver` menyambungkan `L2capManager` ↔ `AvdtpManager` ↔ `bt-audio` dengan CLI `--wav <path>` serta perintah interaktif `wav <path>` / `wav stop` untuk verifikasi langsung dengan Redmi Note 14.

**Tech Stack:** Rust 1.101.0 (edition 2021), workspace crates (`bt-core`, `bt-store`, `bt-usb`, `bt-audio` baru, `receiver`), **1 dependency eksternal baru:** `bt-classic-sbc = "0.0.6"` (`MIT OR Apache-2.0`, `#![no_std]`, `#![deny(unsafe_code)]`, tanpa `build.rs`, hanya menarik `derive_more` `no-default-features`).

**Spec:** `DESAIN.md` (§5.3, §5.4, §5.6, §5.7, §6 M3), `HANDOFF.md`, `REFERENCES.md`, serta temuan final review & tes hardware M2 (`T2-I1`, `T2-m3`, `T2-m4`, fakta AVDTP `DISCOVER` `00 01` dari Redmi Note 14, dan log benign `a2dp_sdp_cback` Fluoride).

---

## Global Constraints

- Host: ThinkPad T480 hackintosh macOS 26.7.3 x86_64; Rust 1.101.0 di `~/.cargo/bin` (`export PATH="$HOME/.cargo/bin:$PATH"` per sesi); tanpa `sudo`.
- Build di APFS: selalu jalankan cargo dengan `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target"`.
- `hci-probe/` tidak disentuh. Lisensi `MIT OR Apache-2.0`; aturan *clean-room* (BT Core Spec Vol 3 Part A L2CAP, AVDTP v1.3, A2DP v1.3, RFC 3550).
- `crates/bt-core` tetap pure sans-IO (**hanya** `thiserror`; tanpa I/O, USB, `std::time`, async runtime, maupun `bt-classic-sbc`).
- **1 dependency eksternal baru (disetujui Syahril sebelum implementasi):** `bt-classic-sbc = "0.0.6"` hanya di `crates/bt-audio` (dipilih atas `nanoaudio-sbc 0.1.1` karena lisensi identik `MIT OR Apache-2.0`, `#![deny(unsafe_code)]`, tanpa `build.rs`/`wide`, API frame-per-frame `DecodedFrame { config, bytes_consumed, samples }` + `Encoder` bawaan untuk test vector deterministik, dan sudah teruji melawan FFmpeg hingga `<= 1` LSB). Catat di `REFERENCES.md`. Writer WAV ditulis murni (44-byte RIFF/WAVE PCM16LE, tanpa `hound`).
- **Aturan enkripsi wajib (`DESAIN.md` §2 Anti-Goal, §5.3–5.4, fix `T2-I1`):** tidak boleh ada channel `PSM_AVDTP` (`0x0019`) yang tetap terbuka atau dibuka outbound saat `!encrypted`. Jika `EncryptionChange` melaporkan `status != 0x00 || !enabled`, seluruh channel `PSM_AVDTP` (`PendingSecurity`, `Config`, `WaitConnectRsp`, maupun `Open`) wajib segera ditutup.
- **Kapabilitas SBC v1 (`DESAIN.md` §5.6):** 1 SEP Audio Sink (`SEID = 1`, Media Type `Audio 0x00`, TSEP `Sink 0x01`), sampling 44.1 kHz & 48 kHz, channel mode Mono/Dual/Stereo/JointStereo, blocks 4/8/12/16, subbands 4/8, allocation SNR & Loudness, bitpool `2..=53`. Tanpa *Delay Reporting* (`0x08`) dan tanpa AVRCP di v1.
- **Jangan sentuh Bluetooth internal Mac** dan jangan ubah 3 file trailing-newline pre-existing (`.gitignore`, `LICENSE-MIT`, `docs/superpowers/plans/2026-12-27-m2-l2cap-sdp.md`).

*Catatan temuan log M2:* `a2dp_sdp_cback` Fluoride mencatat `ATTR_ID_SERVICE_NAME`, `ATTR_ID_PROVIDER_NAME`, dan `ATTR_ID_SUPPORTED_FEATURES` tidak ditemukan namun tetap menghasilkan `status: 0`, `SetAvdtpVersion: 0x103`, dan mengirim `AVDT_DiscoverReq`. Berdasarkan sumber AOSP Fluoride, peringatan itu bersifat benign bila atribut opsional tidak dibaca oleh query `A2DP_FindService`; M3 akan memverifikasi apakah streaming berjalan penuh tanpa perubahan record SDP.

---

## Review Focus

1. **Fragmented / multi-packet AVDTP signaling & unknown signal IDs:** reassembly `Start`/`Continue`/`End` menolak orphan `Continue`/`End` atau overflow (> `1024` B) tanpa panic; signal ID tak dikenal (mis. `DelayReport 0x0D`) dibalas `GeneralReject` (`msg_type = 0b01`, 2 byte: byte 0 `TL|PKT=00|MT=01` + byte 1 `SignalID`) dengan `transaction_label` sama. (Dites di **Task 2** & **Task 3**.)
2. **Glare AVDTP Initiator vs Acceptor & hilangnya enkripsi di tengah stream (`T2-I1`):** saat timer fallback initiator `2_000 ms` berpacu dengan HP yang membuka `PSM 0x0019` sendiri, initiator batal/mengalah bersih tanpa membekukan SEP; saat `EncryptionChange(false)` tiba ketika `PSM_AVDTP` sudah `Open`/`Streaming`, `L2capManager` langsung menutup channel `PSM_AVDTP` dan `AvdtpManager` berhenti streaming + mereset decoder. (Dites di **Task 1** & **Task 3**.)
3. **Paket media RTP korup, SBC terfragmentasi (`F=1`), atau frame SBC `BadCrc`:** paket RTP versi bukan `2`, padding/extension melampaui slice, `F=1`, `num_frames == 0`, atau frame `BadCrc` hanya menjatuhkan paket/frame tersebut, menaikkan counter drop, dan tidak boleh panic maupun merusak decode frame berikutnya. (Dites di **Task 4** & **Task 5**.)
4. **`Suspend`/`Resume`, `Reconfigure` (44.1 kHz ↔ 48 kHz), dan disconnect/quit saat menulis WAV:** pada `Suspend`/`Close`/`Abort`/disconnect, `SbcStreamDecoder::reset()` dipanggil agar resume bebas klik state filter lama, dan `WavWriter` memfinalisasi header RIFF/`data` secara aman (termasuk saat `quit` atau cabut dongle via `Drop`); perubahan sample rate/channel di tengah sesi memfinalisasi file lama dan membuka file segmen baru (bukan merusak kecepatan putar WAV). (Dites di **Task 3**, **Task 5**, & **Task 6**.)
5. **Urutan channel Signaling vs Media & penolakan `AVDTP_START` sebelum Media `OPEN`:** channel `PSM 0x0019` pertama selalu Signaling, kedua selalu Media (tidak pernah menimpa Signaling); `Start` sebelum Media channel terbuka ditolak `BadState (0x31)`; seluruh balasan signaling melewati `L2capManager::send_channel_data` → `AclTxQueue` → `drain_acl_tx`. (Dites di **Task 3** & **Task 6**.)

---

## File Structure (M3)

- Modify `crates/bt-core/src/l2cap/mod.rs` — fix `T2-I1`, `T2-m3`, `T2-m4`, tambah `open_channel`, `ChannelOpenFailed`, dan handler `ConnectionResponse`.
- Create `crates/bt-core/src/avdtp/codec.rs` — codec biner signaling AVDTP v1.3, `SeidInfo`, `SbcCodecInfo`, `ServiceCapability`, `SignalingReassembler`.
- Create `crates/bt-core/src/avdtp/media.rs` — parser header RTP + SBC Media Payload Header + `parse_sbc_frame_len`.
- Create `crates/bt-core/src/avdtp/mod.rs` — `AvdtpManager` (acceptor + fallback initiator minimal `2_000 ms`), `AvdtpAction`, `SepState`.
- Modify `crates/bt-core/src/lib.rs` — tambahkan `pub mod avdtp;`.
- Create `crates/bt-audio/Cargo.toml`, `crates/bt-audio/src/lib.rs`, `crates/bt-audio/src/sbc.rs`, `crates/bt-audio/src/wav.rs` — wrapper `bt-classic-sbc` (`SbcStreamDecoder`) + writer WAV PCM16LE 44-byte (`WavWriter`).
- Modify root `Cargo.toml` — tambahkan `"crates/bt-audio"` ke `[workspace.members]`.
- Modify `REFERENCES.md` — dokumentasikan `bt-classic-sbc = "0.0.6"` (`MIT OR Apache-2.0`).
- Modify `apps/receiver/Cargo.toml` — tambahkan `bt-audio = { path = "../../crates/bt-audio" }`.
- Modify `apps/receiver/src/main.rs` — integrasikan `AvdtpManager`, `parse_a2dp_sbc_packet`, `SbcStreamDecoder`, `WavWriter`, guard `AuthenticationComplete`, `--wav <path>`, `wav <path>`/`wav stop`, dan pembaruan `status`.

---

### Task 1: `bt-core::l2cap` — M2 Review Entry Fixes (`T2-I1`, `T2-m3`, `T2-m4`) & Outbound `open_channel`

**Files:**
- Modify: `crates/bt-core/src/l2cap/mod.rs`

**Interfaces:**
- Consumes: `l2cap::codec::*`, `crate::types::ConnHandle`.
- Produces (tambahan pada API existing):
  - `L2capAction::ChannelOpenFailed { handle: ConnHandle, psm: u16, local_cid: u16, result: ConnResult }`
  - `pub fn open_channel(&mut self, handle: ConnHandle, psm: u16) -> Vec<L2capAction>`
  - `pub fn close_channel(&mut self, handle: ConnHandle, local_cid: u16) -> Vec<L2capAction>` *(kirim `DisconnectionRequest` dan hapus channel dari state; emit `ChannelClosed` bila sebelumnya `Open`)*
  - *(untuk `open_channel` pada `PSM_AVDTP` saat `!encrypted`: tidak membuka channel dan mengembalikan `[L2capAction::RequestEncryption { handle }]` atau menolak aman via `StatusChanged` — pastikan tidak mengirim `ConnectionRequest` sebelum terenkripsi).*

- [ ] **Step 1: Write failing unit tests in `crates/bt-core/src/l2cap/mod.rs`**
  - `encryption_loss_closes_open_and_configuring_avdtp_channels` *(T2-I1, Review Focus #2)*: buka 1 channel `PSM_AVDTP` hingga `Open` (dan 1 lagi dalam `Config`) serta 1 `PSM_SDP` `Open`; panggil `on_encryption_change(h, 0x00, false)` → assert channel `PSM_AVDTP` menerima `DisconnectionRequest` (yang punya `remote_cid`), emit `ChannelClosed` hanya untuk yang `Open`, `send_channel_data` ke CID AVDTP mengembalikan `None`, sementara channel `PSM_SDP` tetap `Open`.
  - `disconnection_request_validates_source_cid_and_only_emits_closed_for_open` *(T2-m3)*: `DisconnectionRequest` dengan `source_cid != remote_cid` → balas `CommandReject(InvalidCidInRequest)` tanpa menghapus channel; `DisconnectionRequest` valid pada channel `Config` → balas `DisconnectionResponse` dan hapus channel **tanpa** `ChannelClosed`; pada channel `Open` → balas `DisconnectionResponse` + emit `ChannelClosed`.
  - `config_response_ignores_mismatched_id_and_renegotiates_mtu_once` *(T2-m4)*: `ConfigurationResponse` dengan `id` berbeda diabaikan (channel tidak menjadi `local_configured`); `ConfigurationResponse(UnacceptableParams)` dengan `Mtu(600)` → mengirim ulang 1 `ConfigurationRequest` dengan `Mtu(600)` dan `id` baru; `UnacceptableParams` kedua tidak memicu loop tak terbatas (berhenti dan emit `StatusChanged`).
  - `open_channel_outbound_completes_handshake_and_enforces_avdtp_encryption`: `open_channel(h, PSM_AVDTP)` saat `!encrypted` **tidak** mengirim `ConnectionRequest`; setelah `on_encryption_change(h, 0x00, true)`, `open_channel` mengirim `ConnectionRequest(PSM_AVDTP, local_cid)` → terima `ConnectionResponse(Success, remote_cid)` → kirim `ConfigurationRequest(Mtu(672))` → dual config → `ChannelOpened`.
  - `open_channel_outbound_handles_pending_and_rejection`: `ConnectionResponse(Pending)` tetap menunggu; `ConnectionResponse(PsmNotSupported)` menghapus channel dan memancarkan `ChannelOpenFailed`.

- [ ] **Step 2: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core l2cap::tests`
Expected: FAIL.

- [ ] **Step 3: Implement `T2-I1`, `T2-m3`, `T2-m4`, `open_channel`, dan handler `ConnectionResponse` di `crates/bt-core/src/l2cap/mod.rs`**
  - Simpan `local_config_id: Option<u8>` dan `config_retries: u8` (maks `1`) pada `Channel`.
  - Tambah varian internal `ChannelState::WaitConnectRsp { req_id: u8 }`.
  - Tangani `SigCommand::ConnectionResponse` berdasarkan `source_cid` (= `local_cid` kita).
  - Pada `on_encryption_change` saat `status != 0x00 || !enabled`: tolak `PendingSecurity`, hapus semua channel `PSM_AVDTP` (`WaitConnectRsp`/`Config`/`Open`), kirim `DisconnectionRequest` untuk yang memiliki `remote_cid != 0`, dan emit `ChannelClosed` hanya untuk yang sebelumnya `Open`.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core l2cap`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-core/src/l2cap/mod.rs
git commit -m "fix(bt-core): enforce AVDTP encryption drop, strict L2CAP config/disconnect, and outbound open"
```

---

### Task 2: `bt-core::avdtp::codec` — AVDTP v1.3 Signaling Binary Codec & Reassembler

**Files:**
- Create: `crates/bt-core/src/avdtp/codec.rs`
- Create: `crates/bt-core/src/avdtp/mod.rs` *(stub `pub mod codec;`)*
- Modify: `crates/bt-core/src/lib.rs` *(tambahkan `pub mod avdtp;`)*

**Interfaces:**
- Consumes: `crate::hci::codec::DecodeError`.
- Produces:
  - `pub const MEDIA_TYPE_AUDIO: u8 = 0x00;`
  - `pub const TSEP_SOURCE: u8 = 0x00; pub const TSEP_SINK: u8 = 0x01;`
  - `pub const CAT_MEDIA_TRANSPORT: u8 = 0x01; pub const CAT_MEDIA_CODEC: u8 = 0x07;`
  - `pub const CODEC_TYPE_SBC: u8 = 0x00;`
  - `pub const MAX_SIGNALING_REASSEMBLED_LEN: usize = 1024;`
  - `pub enum PacketType { Single = 0x00, Start = 0x01, Continue = 0x02, End = 0x03 }`
  - `pub enum MessageType { Command = 0x00, GeneralReject = 0x01, ResponseAccept = 0x02, ResponseReject = 0x03 }`
  - `pub enum SignalId { Discover = 0x01, GetCapabilities = 0x02, SetConfiguration = 0x03, GetConfiguration = 0x04, Reconfigure = 0x05, Open = 0x06, Start = 0x07, Close = 0x08, Suspend = 0x09, Abort = 0x0A, GetAllCapabilities = 0x0C, Unknown(u8) }`
  - `pub enum AvdtpErrorCode { BadHeaderFormat = 0x01, BadLength = 0x11, BadAcpSeid = 0x12, SepInUse = 0x13, SepNotInUse = 0x14, BadServCategory = 0x17, BadPayloadFormat = 0x18, NotSupportedCommand = 0x19, InvalidCapabilities = 0x1A, BadState = 0x31 }`
  - `pub struct SeidInfo { pub seid: u8, pub in_use: bool, pub media_type: u8, pub tsep: u8 }` (`encode(&self) -> [u8; 2]`, `decode(bytes: [u8; 2]) -> Self`)
  - `pub struct SbcCodecInfo { pub frequency_mask: u8, pub channel_mode_mask: u8, pub block_len_mask: u8, pub subbands_mask: u8, pub allocation_mask: u8, pub min_bitpool: u8, pub max_bitpool: u8 }`
    - `pub fn sink_capabilities() -> Self` *(44.1 kHz `0x02` | 48 kHz `0x01`, Mono/Dual/Stereo/JointStereo `0x0F`, blocks 4/8/12/16 `0x0F`, subbands 4/8 `0x03`, SNR/Loudness `0x03`, bitpool `2..=53`)*
    - `pub fn encode(&self) -> [u8; 4]` & `pub fn decode(bytes: [u8; 4]) -> Result<Self, DecodeError>` *(sesuai A2DP v1.3 §4.3.2: byte 0 = `freq(4)|ch_mode(4)`, byte 1 = `blocks(4)|subbands(2)|alloc(2)`, byte 2 = `min_bitpool`, byte 3 = `max_bitpool`)*
    - `pub fn is_valid_single_config(&self) -> bool` *(masing-masing mask memiliki tepat 1 bit aktif, subset dari `sink_capabilities()`, dan `2 <= min_bitpool <= max_bitpool <= 53`)*
    - `pub fn select_from_source(&self) -> Option<Self>` *(untuk fallback initiator: pilih preferensi 44.1 kHz → 48 kHz, JointStereo → Stereo → Dual → Mono, 16 → 12 → 8 → 4 blocks, 8 → 4 subbands, Loudness → SNR, bitpool di-intersect dengan `2..=53`)*
  - `pub enum ServiceCapability { MediaTransport, MediaCodec { media_type: u8, codec_type: u8, info: Vec<u8> }, Unknown { category: u8, data: Vec<u8> } }`
  - `pub fn encode_capabilities(caps: &[ServiceCapability]) -> Vec<u8>` & `pub fn decode_capabilities(data: &[u8]) -> Result<Vec<ServiceCapability>, DecodeError>`
  - `pub struct SignalingMessage { pub transaction_label: u8, pub message_type: MessageType, pub signal_id: SignalId, pub params: Vec<u8> }`
  - `pub fn encode_signaling(msg: &SignalingMessage) -> Vec<u8>` *(single-packet; Byte 0 = `(tl << 4) | (0 << 2) | mt`, Byte 1 = `signal_id & 0x3F`, lalu `params`; untuk `GeneralReject` tidak ada params per AVDTP v1.3 §8.4.5)*
  - `pub struct SignalingReassembler` (`new()`, `push_packet(&mut self, data: &[u8]) -> Result<Option<SignalingMessage>, DecodeError>`, `clear(&mut self)`)

- [ ] **Step 1: Write failing unit tests in `crates/bt-core/src/avdtp/codec.rs`**
  - `seid_info_exact_wire_bytes_and_round_trip`: `SEID=1, in_use=false, Audio=0, Sink=1` → `[0x04, 0x08]`; `SEID=1, in_use=true` → `[0x06, 0x08]`.
  - `sbc_codec_info_capabilities_validation_and_selection`: encode/decode exact bytes `sink_capabilities()` (`[0x3F, 0xFF, 0x02, 0x35]`); `is_valid_single_config` menerima 44.1 kHz JointStereo 16/8/Loudness bitpool `2..=53`, menolak 32 kHz / multi-bit mask / `min > max` / `max > 53`; `select_from_source` mengembalikan `None` jika tidak ada irisan dengan kapabilitas sink.
  - `signaling_round_trip_all_ids_and_general_reject_layout` *(Review Focus #1)*: round-trip `Discover`, `GetCapabilities`, `GetAllCapabilities`, `SetConfiguration`, `GetConfiguration`, `Reconfigure`, `Open`, `Start`, `Close`, `Suspend`, `Abort`, `Unknown(0x0D)`, dan assert `GeneralReject` untuk `tl=5, signal_id=0x0D` bernilai tepat `[0x51, 0x0D]`.
  - `capabilities_encode_decode_and_truncation`: round-trip `[MediaTransport, MediaCodec(SBC), Unknown(0x08, [0x01, 0x02])]`, tolak capability `losc` melewati batas.
  - `reassembler_multi_packet_and_error_guards` *(Review Focus #1)*: `Start` (berisi `num_signal_packets`) + `Continue` + `End` merakit pesan utuh; orphan `Continue`/`End`, `tl` mismatch, `Start` dengan `num_signal_packets < 2`, dan payload > `1024` byte mengembalikan `Err(DecodeError)` dan membersihkan state tanpa panic.

- [ ] **Step 2: Run tests to verify RED**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core avdtp::codec`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-core/src/avdtp/codec.rs`, stub `mod.rs`, dan export `pub mod avdtp;` di `lib.rs`**

- [ ] **Step 4: Run tests to verify GREEN**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core avdtp::codec`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-core/src/avdtp/ crates/bt-core/src/lib.rs
git commit -m "feat(bt-core): add AVDTP v1.3 signaling codec and multi-packet reassembler"
```

---

### Task 3: `bt-core::avdtp` — `AvdtpManager` Acceptor & Minimal Fallback Initiator

**Files:**
- Modify: `crates/bt-core/src/avdtp/mod.rs`

**Interfaces:**
- Consumes: `crate::types::ConnHandle`, `crate::l2cap::PSM_AVDTP`, `avdtp::codec::*`.
- Produces:
  - `pub const LOCAL_SINK_SEID: u8 = 1;`
  - `pub const INITIATOR_FALLBACK_DELAY_MS: u64 = 2_000;`
  - `pub enum SepState { Idle, Configured, Open, Streaming, Closing, Aborting }`
  - `pub enum AvdtpAction`:
    - `SendSignaling { handle: ConnHandle, local_cid: u16, payload: Vec<u8> }`
    - `OpenL2capChannel { handle: ConnHandle, psm: u16 }`
    - `CloseL2capChannel { handle: ConnHandle, local_cid: u16 }`
    - `StreamConfigured { handle: ConnHandle, config: SbcCodecInfo }`
    - `StreamStarted { handle: ConnHandle, config: SbcCodecInfo }`
    - `StreamSuspended { handle: ConnHandle }`
    - `StreamClosed { handle: ConnHandle }`
    - `MediaPacket { handle: ConnHandle, payload: Vec<u8> }`
    - `StatusChanged(String)`
  - `pub struct AvdtpManager`:
    - `pub fn new() -> Self`
    - `pub fn on_link_encrypted(&mut self, handle: ConnHandle, outbound: bool, now_ms: u64)`
    - `pub fn on_channel_opened(&mut self, handle: ConnHandle, local_cid: u16, now_ms: u64) -> Vec<AvdtpAction>`
    - `pub fn on_channel_open_failed(&mut self, handle: ConnHandle, local_cid: u16) -> Vec<AvdtpAction>`
    - `pub fn on_channel_data(&mut self, handle: ConnHandle, local_cid: u16, payload: &[u8]) -> Vec<AvdtpAction>`
    - `pub fn on_channel_closed(&mut self, handle: ConnHandle, local_cid: u16) -> Vec<AvdtpAction>`
    - `pub fn on_disconnect(&mut self, handle: ConnHandle) -> Vec<AvdtpAction>`
    - `pub fn tick(&mut self, now_ms: u64) -> Vec<AvdtpAction>`
    - `pub fn sep_state(&self, handle: ConnHandle) -> SepState`
    - `pub fn active_config(&self, handle: ConnHandle) -> Option<SbcCodecInfo>`

- [ ] **Step 1: Write failing unit tests in `crates/bt-core/src/avdtp/mod.rs`**
  - `acceptor_full_stream_lifecycle`: `Discover(0x01)` (exact 2-byte `[0x00, 0x01]` seperti log M2 Redmi Note 14) → balas `SeidInfo(SEID=1, Audio, Sink)`; `GetAllCapabilities(0x0C)` & `GetCapabilities(0x02)` → balas `[MediaTransport, MediaCodec(SBC sink_capabilities)]`; `SetConfiguration` (valid 44.1 kHz JointStereo) → `Accept` + `StreamConfigured`; `GetConfiguration` → balas config aktif; `Open` → `Accept` + `SepState::Open`; channel `PSM_AVDTP` ke-2 dibuka → terdaftar sebagai Media channel (Signaling tidak tertimpa); `Start` → `Accept` + `StreamStarted`; data pada Media channel → `MediaPacket`; `Suspend` → `Accept` + `StreamSuspended` + `SepState::Open`; `Start` lagi → `StreamStarted`; `Close` → `Accept` + `StreamClosed` + tutup Media channel + reset `SepState::Idle`.
  - `start_rejected_before_media_channel_open` *(Review Focus #5)*: `Start` saat `SepState::Open` tetapi Media channel belum dibuka → `ResponseReject(BadState 0x31)`.
  - `reconfigure_allowed_in_open_and_rejected_in_streaming` *(Review Focus #4)*: `Reconfigure` ke 48 kHz Stereo saat `Open` → `Accept` + `StreamConfigured(48kHz)`; saat `Streaming` → `ResponseReject(BadState)`.
  - `set_configuration_rejects_bad_seid_busy_and_invalid_codec`: SEID salah → `BadAcpSeid (0x12)`; saat sudah `Configured` → `SepInUse (0x13)`; config SBC tidak valid / codec bukan SBC → `InvalidCapabilities (0x1A)` (dengan byte service category).
  - `unknown_signal_id_replies_general_reject_and_abort_resets` *(Review Focus #1)*: `Unknown(0x0D)` → `GeneralReject` `[tl<<4 | 0x01, 0x0D]`; `Abort` dari state `Open`/`Streaming` → `ResponseAccept` + `StreamClosed` + `CloseL2capChannel` (media) + reset ke `Idle`.
  - `fallback_initiator_fires_after_2s_and_completes_open`: `on_link_encrypted(h, true, 1000)` → `tick(2999)` kosong → `tick(3000)` memancarkan `OpenL2capChannel(PSM_AVDTP)` → saat Signaling channel dibuka, jalankan `Discover` → pilih SEP Audio Source (`media_type=0, tsep=0`) → `GetAllCapabilities` (fallback ke `GetCapabilities` bila ditolak `NotSupportedCommand`) → `SetConfiguration` (`select_from_source`) → `Open` → `OpenL2capChannel(PSM_AVDTP)` untuk Media channel.
  - `initiator_yields_on_glare_when_peer_opens_first` *(Review Focus #2)*: saat fallback timer dijadwalkan (`outbound == true`), jika peer membuka channel `PSM_AVDTP` sebelum `tick(+2_000)`, timer batal dan `tick()` sesudahnya tidak memancarkan `OpenL2capChannel`; bila `OpenL2capChannel` sudah diminta dan peer juga membuka channel masuk terlebih dahulu, initiator mengalah cleanly tanpa menggagalkan SEP acceptor.
  - `channel_close_and_disconnect_reset_state_cleanly` *(Review Focus #2, #4)*: penutupan Media channel saat `Streaming` memancarkan `StreamClosed` dan mereset ke `Idle`; penutupan Signaling channel atau `on_disconnect` membersihkan seluruh state, reassembler, dan timer fallback.

- [ ] **Step 2: Run tests to verify RED**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core avdtp::tests`
Expected: FAIL.

- [ ] **Step 3: Implement `AvdtpManager` di `crates/bt-core/src/avdtp/mod.rs`**
  - Normalisasi semua `ConnHandle` dengan `ConnHandle::new(handle.raw())`.
  - Catat peran channel pertama sebagai Signaling, kedua sebagai Media; jika channel ke-3 tiba, tutup dengan `CloseL2capChannel` + `StatusChanged`.
  - Pada `on_channel_closed` untuk Signaling saat `Open`/`Streaming`, tutup juga Media channel bila masih aktif dan emit `StreamClosed`.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core avdtp`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-core/src/avdtp/mod.rs
git commit -m "feat(bt-core): add AVDTP v1.3 acceptor and minimal fallback initiator"
```

---

### Task 4: `bt-core::avdtp::media` — RTP & A2DP SBC Media Payload Parser

**Files:**
- Create: `crates/bt-core/src/avdtp/media.rs`
- Modify: `crates/bt-core/src/avdtp/mod.rs` *(tambahkan `pub mod media;`)*

**Interfaces:**
- Produces:
  - `pub struct RtpHeader { pub sequence_number: u16, pub timestamp: u32, pub ssrc: u32, pub payload_type: u8, pub marker: bool }`
  - `pub struct SbcMediaPacket<'a> { pub rtp: RtpHeader, pub frames: Vec<&'a [u8]> }`
  - `pub enum MediaParseError { TooShort, UnsupportedRtpVersion(u8), InvalidPadding, FragmentedSbcUnsupported, ZeroFrames, BadSyncWord(u8), FrameTruncated { expected: usize, actual: usize }, InvalidSbcHeader }`
  - `pub fn parse_sbc_frame_len(frame: &[u8]) -> Result<usize, MediaParseError>` *(rumus exact A2DP v1.3 §12.9: `4 + (4 * subbands * channels) / 8 + ceil(blocks * channels * bitpool / 8)` untuk Mono/Dual, `4 + (4 * subbands * channels) / 8 + ceil(((join ? subbands : 0) + blocks * bitpool) / 8)` untuk Stereo/JointStereo)*
  - `pub fn parse_a2dp_sbc_packet(payload: &[u8]) -> Result<SbcMediaPacket<'_>, MediaParseError>`

- [ ] **Step 1: Write failing unit tests in `crates/bt-core/src/avdtp/media.rs`**
  - `parse_multi_frame_joint_stereo_44100_bitpool_53`: 3 frame SBC (sync `0x9C`, `header=[0x9C, 0xBD, 0x35, 0x00]`, panjang `119` B/frame) dibungkus RTP 12-byte + SBC header `[0x03]` → assert `rtp.sequence_number`, `rtp.timestamp`, `frames.len() == 3`, tiap frame `119` B.
  - `parse_rtp_with_csrc_extension_and_padding`: `V=2, P=1, X=1, CC=2`, extension 1 word (4 B), padding 4 B → payload terpotong tepat, `frames.len() == 1`.
  - `parse_sbc_frame_len_matches_all_channel_modes`: cek Mono (subbands 8, blocks 16, bitpool 32 → `72`), Dual (subbands 8, blocks 16, bitpool 32 → `140`), Stereo (subbands 8, blocks 16, bitpool 53 → `118`), JointStereo (subbands 8, blocks 16, bitpool 53 → `119`).
  - `parse_rejects_fragmented_bad_version_padding_and_truncated_frames` *(Review Focus #3)*: `F=1` → `FragmentedSbcUnsupported`; `V=1` → `UnsupportedRtpVersion(1)`; `num_frames=0` → `ZeroFrames`; padding `0` atau melebihi payload → `InvalidPadding`; extension truncated → `TooShort`; syncword bukan `0x9C` → `BadSyncWord`; frame kurang 1 B → `FrameTruncated`.

- [ ] **Step 2: Run tests to verify RED**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core avdtp::media`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-core/src/avdtp/media.rs` dan export `pub mod media;` di `avdtp/mod.rs`**

- [ ] **Step 4: Run tests to verify GREEN**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core avdtp::media`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-core/src/avdtp/media.rs crates/bt-core/src/avdtp/mod.rs
git commit -m "feat(bt-core): add RTP and A2DP SBC media payload parser"
```

---

### Task 5: `crates/bt-audio` — `bt-classic-sbc` Stream Decoder & Zero-Dep `WavWriter`

**Files:**
- Create: `crates/bt-audio/Cargo.toml`
- Create: `crates/bt-audio/src/lib.rs`
- Create: `crates/bt-audio/src/sbc.rs`
- Create: `crates/bt-audio/src/wav.rs`
- Modify: `Cargo.toml` *(tambahkan `"crates/bt-audio"` ke `[workspace.members]`)*
- Modify: `REFERENCES.md` *(catat dependency `bt-classic-sbc = "0.0.6"`, `MIT OR Apache-2.0`)*

**Interfaces:**
- Consumes: `bt-classic-sbc = "0.0.6"`, `thiserror = "2"`.
- Produces:
  - `pub struct AudioFormat { pub sample_rate: u32, pub channels: u16 }` *(derive `Clone, Copy, Debug, PartialEq, Eq`)*
  - `pub struct DecodeStats { pub frames_decoded: u64, pub frames_dropped: u64, pub samples_produced: u64 }`
  - `pub enum SbcDecodeError { Codec(bt_classic_sbc::Error) }` *(via `thiserror`)*
  - `pub struct SbcStreamDecoder`:
    - `pub fn new() -> Self`
    - `pub fn decode_frame(&mut self, frame: &[u8], out: &mut Vec<i16>) -> Result<AudioFormat, SbcDecodeError>` *(memakai buffer scratch `[0i16; bt_classic_sbc::MAX_PCM_SAMPLES]`, append `info.samples` ke `out`, update `stats`)*
    - `pub fn record_drop(&mut self, count: u64)` *(untuk paket media yang gagal di `parse_a2dp_sbc_packet`)*
    - `pub fn reset(&mut self)` *(reset filter sintesis decoder)*
    - `pub fn stats(&self) -> DecodeStats`
  - `pub struct WavWriter`:
    - `pub fn create(path: impl AsRef<Path>, format: AudioFormat) -> io::Result<Self>`
    - `pub fn format(&self) -> AudioFormat`
    - `pub fn path(&self) -> &Path`
    - `pub fn write_samples(&mut self, samples: &[i16]) -> io::Result<()>` *(tulis little-endian i16; catat `samples_written`)*
    - `pub fn samples_written(&self) -> u64`
    - `pub fn finalize(mut self) -> io::Result<u64>` *(flush, patch `riff_size` & `data_size` di offset `4` & `40`, tangani batas `u32::MAX` dengan saturating check)*
    - `impl Drop for WavWriter` *(best-effort patch header bila belum difinalisasi)*

- [ ] **Step 1: Scaffold `crates/bt-audio` + write failing unit tests in `crates/bt-audio/src/sbc.rs` and `crates/bt-audio/src/wav.rs`**
  - `sbc_round_trip_joint_stereo_44100_stereo_48000_and_mono`: encode sinus 440 Hz/660 Hz memakai `bt_classic_sbc::Encoder`, decode lewat `SbcStreamDecoder`, assert exact `AudioFormat`, `frames_decoded`, `samples_produced`, dan RMS sinyal output > 1000.
  - `corrupt_crc_frame_drops_and_recovers_next_frame` *(Review Focus #3)*: balik 1 bit CRC pada frame tengah → `decode_frame` mengembalikan `Err`, `frames_dropped == 1`, lalu frame valid berikutnya tetap ter-decode bersih.
  - `reset_clears_synthesis_filter_deterministically` *(Review Focus #4)*: decode frame 1 lalu `reset()` → decode ulang frame 1 menghasilkan output identik bit-per-bit dengan decoder baru.
  - `wav_writer_writes_valid_header_and_patches_on_finalize_and_drop` *(Review Focus #4)*: tulis `[100, -100, 1000, -1000]` stereo 44100 Hz → verifikasi exact 44-byte RIFF/WAVE/fmt/data header (`byte_rate = 176400`, `block_align = 4`, `riff_size = 44`, `data_size = 8`) dan payload LE `i16`; uji pula jalur `Drop` tanpa `finalize()`.

- [ ] **Step 2: Run tests to verify RED**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio`
Expected: FAIL.

- [ ] **Step 3: Implement `SbcStreamDecoder` (`sbc.rs`), `WavWriter` (`wav.rs`), `lib.rs`, dan perbarui `REFERENCES.md`**

- [ ] **Step 4: Run tests to verify GREEN**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock REFERENCES.md crates/bt-audio/
git commit -m "feat(bt-audio): add bt-classic-sbc stream decoder and zero-dep WAV writer"
```

---

### Task 6: `apps/receiver` M3 Integration & Live Hardware Verification (Redmi Note 14 → WAV)

**Files:**
- Modify: `apps/receiver/Cargo.toml` *(tambahkan `bt-audio = { path = "../../crates/bt-audio" }`)*
- Modify: `apps/receiver/src/main.rs`

**Interfaces:**
- Consumes: `AvdtpManager`, `AvdtpAction`, `parse_a2dp_sbc_packet`, `SbcStreamDecoder`, `WavWriter`, `AudioFormat`, updated `L2capManager` (`open_channel`, `ChannelOpenFailed`).
- Produces:
  - Binary `receiver` dengan argumen CLI opsional `--wav <path>` serta perintah interaktif `wav <path>` dan `wav stop`.
  - Helper murni yang di-unit-test: `parse_args`, `MediaRecorder` (membungkus `SbcStreamDecoder`, target WAV path opsional, `Option<WavWriter>`, rotasi segmen `<stem>-<rate>hz-<ch>ch-<n>.wav` saat `AudioFormat` berubah, dan `finish()` saat `Suspend`/`Close`/disconnect/`quit`).

- [ ] **Step 1: Tambahkan unit test helper integrasi & implement wiring di `apps/receiver/src/main.rs`**
  - `parse_args_supports_optional_wav_flag_and_cli_wav_commands`: uji `--wav out.wav`, tanpa argumen, `wav rec.wav`, `wav stop`, dan penolakan argumen tak dikenal.
  - `auth_failure_does_not_clear_already_encrypted_l2cap`: fix minor dari final review M2 — `AuthenticationComplete` non-zero hanya memanggil `l2cap.on_encryption_change(handle, status, false)` bila `!l2cap.is_encrypted(handle)`.
  - `avdtp_media_pipeline_decodes_to_wav_rotates_on_format_change_and_resets_on_suspend` *(Review Focus #4, #5)*: kirim paket RTP+SBC sintetis 44.1 kHz ke `AvdtpManager` + `MediaRecorder` → `StreamSuspended` mereset decoder & memfinalisasi WAV → kirim paket 48 kHz Stereo → WAV baru terbuka dengan format 48 kHz tanpa mencampur sample rate.
  - Wiring utama:
    - Lacak `active_conn_outbound: Option<(ConnHandle, bool)>` (set `true` ketika `PairingManager` memancarkan `CreateConnection` dan cocok saat `ConnectionComplete(status=0x00)`; reset pada disconnect).
    - Pada `EncryptionChange { status: 0x00, handle, enabled: true }` (dan `ConnectionComplete(encryption_enabled=true)`): panggil `avdtp.on_link_encrypted(handle, outbound, now_ms(start))`.
    - Pada `L2capAction`:
      - `ChannelOpened { psm: PSM_AVDTP, local_cid, .. }` → `avdtp.on_channel_opened(handle, local_cid, now_ms(start))`
      - `ChannelOpenFailed { psm: PSM_AVDTP, local_cid, .. }` → `avdtp.on_channel_open_failed(handle, local_cid)`
      - `ChannelData { psm: PSM_AVDTP, local_cid, payload, .. }` → `avdtp.on_channel_data(handle, local_cid, &payload)`
      - `ChannelClosed { psm: PSM_AVDTP, local_cid, .. }` → `avdtp.on_channel_closed(handle, local_cid)`
    - Pada `AvdtpAction`:
      - `SendSignaling` → `l2cap.send_channel_data(handle, local_cid, &payload)` → `acl_tx.enqueue_l2cap_pdu` → `drain_acl_tx`
      - `OpenL2capChannel { handle, psm }` → `l2cap.open_channel(handle, psm)` → `execute_l2cap_actions`
      - `CloseL2capChannel { handle, local_cid }` → `l2cap.close_channel(handle, local_cid)` → `execute_l2cap_actions`
      - `MediaPacket { payload, .. }` → `media_recorder.on_media_packet(&payload)`
      - `StreamSuspended` / `StreamClosed` → `media_recorder.on_stream_stopped()`
    - Pada `DisconnectionComplete { status: 0x00, handle, .. }` → bersihkan `active_conn_outbound`, `avdtp.on_disconnect(*handle)`, dan `media_recorder.on_stream_stopped()`.
    - Pada tick 250 ms → jalankan `avdtp.tick(now_ms(start))` → `execute_avdtp_actions`.
    - Pada `quit` / `Eof` / USB disconnect → panggil `media_recorder.finish()` sebelum keluar agar header WAV selalu valid.
    - Perbarui `status` untuk menampilkan `avdtp_state`, `sbc_params`, `frames_decoded`, `frames_dropped`, dan `wav_path`.

- [ ] **Step 2: Jalankan unit test workspace, clippy, dan build**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH" && \
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test --workspace && \
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo clippy --workspace --all-targets -- -D warnings && \
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo build -p receiver
```
Expected: semua unit test lulus, clippy bersih (`-D warnings`), binary `receiver` ter-build tanpa error.

- [ ] **Step 3: Commit sebelum uji hardware**

```bash
git add apps/receiver/Cargo.toml apps/receiver/src/main.rs
git commit -m "feat(receiver): wire AVDTP, RTP/SBC decoder, and WAV recording for M3"
```

- [ ] **Step 4: Verifikasi Hardware M3 bersama Redmi Note 14 + `adb` + `ffmpeg`** *(dijalankan setelah final whole-branch review)*
  Checklist wajib diamati & dilaporkan apa adanya:
  1. **Jalur reconnect:** catat apakah Redmi Note 14 membuka `PSM 0x0019` sendiri pasca `Create_Connection` + enkripsi atau memicu fallback **AVDTP Initiator** (`2_000 ms`).
  2. **Handshake AVDTP:** `Discover` → `GetAllCapabilities` → `SetConfiguration` → `Open` → Media L2CAP `OPEN` → `Start` berhasil, dan Android menampilkan `Syahril Mac Receiver` terhubung untuk **Media audio** (periksa pula apakah warning benign `a2dp_sdp_cback` menghambat sesuatu).
  3. **Decode & rekam WAV:** putar audio dari HP selama ~5–10 dtk dengan `--wav <path_di_folder_project_atau_scratch>`, lalu verifikasi file dengan `ffmpeg -v error -i <wav> -f null -` (0 error) dan `ffmpeg -i <wav> -af volumedetect -f null -` (bukan hening/clipping), siap didengar Syahril lewat `afplay`.
  4. **`Suspend` → `Start` & `quit`:** jeda/lanjut audio atau notifikasi berjalan mulus tanpa putus ACL, dan `quit` memfinalisasi header WAV dengan rapi.
