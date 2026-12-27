# M1: HCI, Pairing Terkunci, & Auto-Reconnect Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Membangun fondasi workspace Rust, lapis sans-IO HCI + SSP (`Just Works`) + auto-reconnect aktif (`Create_Connection`) + Page Scan, penyimpanan link key APFS (`0600`), transport USB `nusb`, dan CLI `m1-pairing` yang terverifikasi langsung dengan Redmi Note 14.

**Architecture:** Inti protokol (`bt-core`) ditulis sans-IO murni tanpa I/O atau async runtime sehingga seluruh state machine dan codec biner dapat di-unit-test secara deterministik. Shell I/O dipisah ke `bt-store` (persistensi APFS atomik), `bt-usb` (transport `nusb` dengan thread paralel Interrupt IN + Bulk IN), dan `apps/receiver` (CLI runner M1 yang kelak berkembang menjadi aplikasi menu bar di M5).

**Tech Stack:** Rust 1.101.0 (edition 2021), `nusb 0.2`, `serde 1`, `serde_json 1`, `thiserror 2`, `tracing 0.1`, `tracing-subscriber 0.3`, `tempfile 3` (dev-only).

**Spec:** `DESAIN.md` (APPROVED 27 Des 2026), `HANDOFF.md`, `RISET.md`, `REFERENCES.md`

---

## Global Constraints

- Host: ThinkPad T480 hackintosh macOS 26.7.3 x86_64; Rust 1.101.0 user-space di `~/.cargo/bin` (`export PATH="$HOME/.cargo/bin:$PATH"` per sesi); tanpa `sudo` dan tanpa instalasi system-wide.
- Build di APFS agar terhindar dari quirk exFAT: selalu jalankan cargo dengan `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target"`.
- Lisensi workspace: `MIT OR Apache-2.0`; aturan *clean-room* (tidak menyalin kode GPL-2.0 dari `btusb.c`).
- Hardware target: dongle klon CSR8510 (`VID:PID = 0a12:0001`, `bcdDevice = 0x8891`, `LMP subversion = 0x22bb`, `BD_ADDR = 00:1A:7D:DA:71:12`, ACL MTU `679` × `8` buffer).
- 5 Quirk wajib klon CSR8510:
  1. DILARANG kirim `HCI_OP_SET_EVENT_FLT` (`0x0C05`) dengan `HCI_FLT_CLEAR_ALL` (`0x00`).
  2. DILARANG kirim `Read/Write/Delete_Stored_Link_Key` (`0x0C0D`, `0x0C11`, `0x0C12`).
  3. DILARANG kirim `Read/Write_Default_Erroneous_Data_Reporting` (`0x0C5A`, `0x0C5B`).
  4. Kirim `HCI_Reset` (`0x0C03`) *best-effort* saat shutdown bersih.
  5. Perlakukan I/O error sleep/wake sebagai teardown penuh + re-init.
- Identitas terkunci: Local Name / EIR = `"Syahril Mac Receiver"`, CoD = `0x240414`, Bundle ID = `"local.syahril.bt-audio-receiver"`, `DeviceStore` path = `~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json` (dir `0700`, file `0600`, tulis atomik).
- SSP terkunci: `IO_Capability = NoInputNoOutput (0x03)`, `OOB = 0x00`, `Authentication_Requirements = 0x04` (General Bonding, No MITM), Mode Pairing `60` detik + *auto-lock* setelah 1 pairing berhasil.
- Auto-reconnect terkunci: aktif `HCI_Create_Connection` (`0x0405`, `Packet_Type = 0xCC18`, `Page_Scan_Repetition_Mode = 0x02`, `Clock_Offset = 0x0000`, `Allow_Role_Switch = 0x01`) + *Page Scan* (`0x02`), backoff terbatas `2 -> 5 -> 10 -> 20` detik (maks 4 retry setelah percobaan awal = 5 total), supresi pada `Disconnection_Complete` reason `0x13`/`0x14`/`0x15`.
- Jangan ubah `hci-probe/` (tetap menjadi baseline M0 yang terverifikasi).

---

## Scope & Milestone Roadmap (M1–M5)

Plan dipecah per milestone agar setiap lapis protokol diverifikasi langsung di Redmi Note 14 sebelum membangun lapis di atasnya:

- **M1 (plan ini):** Workspace + `bt-core` (`types`, `hci`, `pairing`, auto-reconnect) + `bt-store` + `bt-usb` + CLI runner `apps/receiver`.
- **M2 (plan terpisah pasca verifikasi M1):** `bt-core::l2cap` (Basic Mode, `Information Request`, gerbang enkripsi `Pending 0x0001` timeout ~5 dtk) + `bt-core::sdp` (record Audio Sink `0x110B` / A2DP v1.3, `ContinuationState`).
- **M3 (plan terpisah pasca verifikasi M2):** Evaluasi crate decoder SBC (`nanoaudio-sbc` vs `bt-classic-sbc` dengan test vector) + `bt-core::avdtp` (Acceptor + fallback Initiator minimal + RTP/SBC parser) + dump WAV.
- **M4 (plan terpisah pasca verifikasi M3):** `crates/bt-audio` (SPSC lock-free ring buffer, adaptive jitter buffer 60–100 ms, fractional resampler + clock drift PI, `cpal`, listener CoreAudio `kAudioHardwarePropertyDefaultOutputDevice`).
- **M5 (plan terpisah pasca verifikasi M4):** `apps/receiver` menu bar (`winit` + `tray-icon`), hotplug `nusb::watch_devices()`, sleep/wake recovery, bundle `~/Applications/Syahril Mac Receiver.app`, `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist`.

### Daftar Dependency Baru M1 & Alasannya

| Crate | Versi | Lisensi | Dipakai di | Alasan |
|---|---|---|---|---|
| `nusb` | `0.2` | MIT OR Apache-2.0 | `bt-usb` | Transport USB userspace IOKit pure-Rust (sudah terbukti di `hci-probe/`). |
| `serde` | `1` (`derive`) | MIT OR Apache-2.0 | `bt-store` | Serialisasi/deserialisasi `devices.json`. |
| `serde_json` | `1` | MIT OR Apache-2.0 | `bt-store` | Format JSON mudah diaudit untuk `DeviceStore`. |
| `thiserror` | `2` | MIT OR Apache-2.0 | `bt-core`, `bt-store`, `bt-usb` | Definisi enum error ergonomis tanpa boilerplate. |
| `tracing` | `0.1` | MIT | `bt-usb`, `apps/receiver` | Logging terstruktur event HCI/pairing/error. |
| `tracing-subscriber` | `0.3` (`env-filter`) | MIT | `apps/receiver` | Output log CLI & filter `RUST_LOG`. |
| `tempfile` | `3` (dev-only) | MIT OR Apache-2.0 | `bt-store` | Uji persistensi & permission APFS terisolasi. |

---

## Review Focus

1. **Paket HCI Event / ACL terpotong, panjang tidak cocok, atau fragmen ACL lanjutan (`PB=0b01`) yatim tanpa `PB=0b10`:** harus mengembalikan `DecodeError` / drop aman tanpa panic atau merusak framing paket berikutnya. (Dites di **Task 2** dan **Task 3**.)
2. **Opcode terlarang klon CSR8510 (`0x0C05` dengan `filter_type=0x00`, `0x0C0D`/`0x0C11`/`0x0C12`, `0x0C5A`/`0x0C5B`):** harus dicegah secara struktural oleh guard dan diuji eksplisit. (Dites di **Task 2** dan **Task 6**.)
3. **File `devices.json` korup, belum ada, atau permission longgar:** `NotFound` dianggap store kosong; JSON korup mengembalikan `Err(StoreError::Corrupt)` tanpa menghapus/menimpa file; `save()` selalu menegakkan dir `0700` + file `0600` atomik. (Dites di **Task 5**.)
4. **Balapan state Mode Pairing vs Active Reconnect & re-pair aman:** membuka Mode Pairing saat `Create_Connection` sedang in-flight wajib memancarkan `CreateConnectionCancel` (`0x0408`) sebelum `WriteScanEnable(0x03)`; perangkat lama yang reconnect saat Mode Pairing aktif tetap mendapat `LinkKeyRequestReply`, dan key lamanya hanya dihapus saat `AuthenticationComplete` gagal (`0x05`/`0x06`). (Dites di **Task 4**.)
5. **Cabut dongle mendadak / I/O error saat reader paralel aktif atau saat shutdown:** thread reader keluar bersih tanpa deadlock, `HCI_Reset` dilewati bila device sudah putus, dan `UsbError::Disconnected` naik ke caller. (Dites di **Task 6** dan uji hardware **Task 7**.)

---

## File Structure (M1)

- `Cargo.toml` — workspace root (`members = ["crates/bt-core", "crates/bt-store", "crates/bt-usb", "apps/receiver"]`, `exclude = ["hci-probe"]`, `edition = "2021"`, `license = "MIT OR Apache-2.0"`).
- `crates/bt-core/Cargo.toml` — sans-IO core (`thiserror` saja).
- `crates/bt-core/src/lib.rs` — re-export modul `types`, `hci`, `pairing`.
- `crates/bt-core/src/types.rs` — `BdAddr`, `LinkKey`, `ConnHandle`, `LinkKeyType`, `ScanEnable`, `DisconnectReason`.
- `crates/bt-core/src/hci/mod.rs` — re-export `codec` dan `controller`.
- `crates/bt-core/src/hci/codec.rs` — `HciCommand`, `HciEvent`, `AclHeader`, `PbFlag`, `DecodeError`, `encode_command`, `decode_event`, `is_forbidden_csr_command`, `build_eir_data`.
- `crates/bt-core/src/hci/controller.rs` — `ControllerInit`, `InitStatus`, `ControllerInfo`, `AclTxQueue`, `AclTxPacket`, `AclRxReassembler`, `L2capPdu`.
- `crates/bt-core/src/pairing.rs` — `PairingManager`, `PairingConfig`, `PairingAction`, `PeerRecord`, `ConnectionState`, `ReconnectState`, `PairingMode`.
- `crates/bt-store/Cargo.toml` — `serde`, `serde_json`, `thiserror`; dev: `tempfile`.
- `crates/bt-store/src/lib.rs` — `DeviceStore`, `StoreData`, `StoredDevice`, `StoreError`, `default_store_path`.
- `crates/bt-usb/Cargo.toml` — `bt-core`, `nusb`, `thiserror`, `tracing`.
- `crates/bt-usb/src/lib.rs` — `UsbTransport`, `UsbEndpoints`, `UsbRxPacket`, `UsbError`, `discover_endpoints`, `read_hci_event_frame`, `read_hci_acl_frame`.
- `apps/receiver/Cargo.toml` — `bt-core`, `bt-store`, `bt-usb`, `tracing`, `tracing-subscriber`.
- `apps/receiver/src/main.rs` — CLI runner M1 (`pair`, `cancel`, `connect`, `forget`, `status`, `quit`) + loop tick 250 ms + logging.

---

### Task 1: Workspace Cargo Scaffolding & Smoke Check

**Files:**
- Create: `Cargo.toml`
- Create: `crates/bt-core/Cargo.toml`, `crates/bt-core/src/lib.rs`
- Create: `crates/bt-store/Cargo.toml`, `crates/bt-store/src/lib.rs`
- Create: `crates/bt-usb/Cargo.toml`, `crates/bt-usb/src/lib.rs`
- Create: `apps/receiver/Cargo.toml`, `apps/receiver/src/main.rs`

**Interfaces:**
- Consumes: toolchain Rust `1.101.0` di `~/.cargo/bin`.
- Produces: workspace Cargo terkompilasi dengan `exclude = ["hci-probe"]` dan shared `[workspace.package]` (`edition = "2021"`, `license = "MIT OR Apache-2.0"`, `version = "0.1.0"`).

- [ ] **Step 1: Buat `Cargo.toml` root dan manifest + stub minimal 4 crate**
  - `Cargo.toml`: `resolver = "2"`, `members = ["crates/bt-core", "crates/bt-store", "crates/bt-usb", "apps/receiver"]`, `exclude = ["hci-probe"]`, `[workspace.package]` (`version = "0.1.0"`, `edition = "2021"`, `license = "MIT OR Apache-2.0"`), `[workspace.dependencies]` untuk semua dependency tabel di atas.
  - `crates/bt-core/src/lib.rs`, `crates/bt-store/src/lib.rs`, `crates/bt-usb/src/lib.rs`: kosong dulu (`//! ...` crate doc).
  - `apps/receiver/src/main.rs`: `fn main() {}` sementara.

- [ ] **Step 2: Verifikasi workspace check di APFS target dir**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo check --workspace
```
Expected: `Finished` tanpa error; `hci-probe/` tidak berubah (`git status` hanya menampilkan file baru di atas).

- [ ] **Step 3: Commit**

```bash
git add Cargo.toml Cargo.lock crates/ apps/
git commit -m "chore: scaffold Rust workspace for M1 crates"
```

---

### Task 2: `bt-core` Types, HCI Binary Codec, EIR Builder, & CSR8510 Quirk Guard

**Files:**
- Create: `crates/bt-core/src/types.rs`
- Create: `crates/bt-core/src/hci/mod.rs`
- Create: `crates/bt-core/src/hci/codec.rs`
- Modify: `crates/bt-core/src/lib.rs`

**Interfaces:**
- Produces:
  - `types`:
    - `BdAddr(pub [u8; 6])` (disimpan **wire order little-endian**; `from_str_colon("00:1A:7D:DA:71:12")`, `to_colon_string()`).
    - `LinkKey(pub [u8; 16])` (`from_hex`, `to_hex`).
    - `ConnHandle(pub u16)` (12-bit mask `0x0FFF`).
    - `ScanEnable`: `None = 0x00`, `InquiryOnly = 0x01`, `PageOnly = 0x02`, `InquiryAndPage = 0x03`.
    - `DisconnectReason`: `AuthenticationFailure = 0x05`, `PinOrKeyMissing = 0x06`, `ConnectionTimeout = 0x08`, `LimitedResources = 0x0D`, `RemoteUserTerminated = 0x13`, `RemoteLowResources = 0x14`, `RemotePowerOff = 0x15`, `Other(u8)`.
  - `hci::codec`:
    - `pub const DEFAULT_EVENT_MASK: u64 = 0x00A7_1FFF_FFFF_FFFF;` *(byte 6 `0xA7` mengaktifkan bits 48, 49, 50, 53, 55: IO Cap Req/Resp, User Conf Req, Simple Pairing Complete, Link Supervision Timeout Changed — tanpa LE Meta bit 61)*
    - `pub const DEFAULT_COD: [u8; 3] = [0x14, 0x04, 0x24];` *(little-endian `0x240414`: Audio + Rendering, Audio/Video, Loudspeaker)*
    - `pub fn is_forbidden_csr_command(opcode: u16, params: &[u8]) -> bool`
    - `pub fn build_eir_data(local_name: &str, service_uuid16: &[u16]) -> [u8; 240]` *(Complete Local Name `0x09` + Complete 16-bit UUIDs `0x03`, NUL-padded)*
    - `pub enum HciCommand` (22 varian: `Reset` `0x0C03`, `ReadLocalVersion` `0x1001`, `ReadBdAddr` `0x1009`, `ReadBufferSize` `0x1005`, `SetEventMask(u64)` `0x0C01`, `WriteSimplePairingMode(bool)` `0x0C56`, `WriteLocalName(String)` `0x0C13`, `WriteExtendedInquiryResponse { fec_required: u8, data: [u8; 240] }` `0x0C52`, `WriteClassOfDevice([u8; 3])` `0x0C24`, `WriteScanEnable(ScanEnable)` `0x0C1A`, `CreateConnection { bd_addr: BdAddr, packet_type: u16, page_scan_rep_mode: u8, clock_offset: u16, allow_role_switch: u8 }` `0x0405`, `Disconnect { handle: ConnHandle, reason: u8 }` `0x0406`, `CreateConnectionCancel(BdAddr)` `0x0408`, `AcceptConnectionRequest { bd_addr: BdAddr, role: u8 }` `0x0409`, `RejectConnectionRequest { bd_addr: BdAddr, reason: u8 }` `0x040A`, `LinkKeyRequestReply { bd_addr: BdAddr, link_key: LinkKey }` `0x040B`, `LinkKeyRequestNegativeReply(BdAddr)` `0x040C`, `AuthenticationRequested(ConnHandle)` `0x0411`, `SetConnectionEncryption { handle: ConnHandle, enable: bool }` `0x0413`, `IoCapabilityRequestReply { bd_addr: BdAddr, io_cap: u8, oob_present: u8, auth_req: u8 }` `0x042B`, `UserConfirmationRequestReply(BdAddr)` `0x042C`, `UserConfirmationRequestNegativeReply(BdAddr)` `0x042D`)
    - `pub fn encode_command(cmd: &HciCommand) -> Vec<u8>` *(wire format: `opcode LE (2) + param_len (1) + params`)*
    - `pub enum HciEvent` (`ConnectionComplete` `0x03`, `ConnectionRequest` `0x04`, `DisconnectionComplete` `0x05`, `AuthenticationComplete` `0x06`, `EncryptionChange` `0x08`, `CommandComplete` `0x0E`, `CommandStatus` `0x0F`, `HardwareError` `0x10`, `NumberOfCompletedPackets` `0x13`, `LinkKeyRequest` `0x17`, `LinkKeyNotification` `0x18`, `IoCapabilityRequest` `0x31`, `IoCapabilityResponse` `0x32`, `UserConfirmationRequest` `0x33`, `SimplePairingComplete` `0x36`, `Unknown { code: u8, params: Vec<u8> }`)
    - `pub fn decode_event(raw: &[u8]) -> Result<HciEvent, DecodeError>`
    - `pub enum PbFlag { FirstNonFlushable = 0b00, Continuing = 0b01, FirstAutoFlushable = 0b10 }`
    - `pub struct AclHeader { pub handle: ConnHandle, pub pb: PbFlag, pub bc: u8, pub length: u16 }` (`encode(&self) -> [u8; 4]`, `decode(raw: &[u8]) -> Result<AclHeader, DecodeError>`)
    - `pub enum DecodeError { Truncated, LengthMismatch { expected: usize, actual: usize }, InvalidFlag(u8) }`

- [ ] **Step 1: Write failing unit tests in `types.rs` and `hci/codec.rs`**
  - `bd_addr_colon_round_trip_wire_le`: `"00:1A:7D:DA:71:12"` ↔ `[0x12, 0x71, 0xDA, 0x7D, 0x1A, 0x00]`.
  - `encode_init_and_ssp_commands_exact_opcodes`: assert exact header bytes for `Reset`, `SetEventMask(DEFAULT_EVENT_MASK)`, `WriteLocalName("Syahril Mac Receiver")` (total len `3 + 248`), `WriteClassOfDevice(DEFAULT_COD)` (`[0x24, 0x0C, 0x03, 0x14, 0x04, 0x24]`), `CreateConnection` (`0x0405`, `0xCC18`, `0x02`, `0x0000`, `0x01`), `IoCapabilityRequestReply(0x03, 0x00, 0x04)` (`0x042B`).
  - `eir_data_contains_name_and_audio_sink_uuid`: assert `build_eir_data("Syahril Mac Receiver", &[0x110B])` starts with `[21, 0x09, ...name..., 3, 0x03, 0x0B, 0x11, 0x00, ...]`.
  - `decode_all_core_events_and_num_completed`: sample byte slices for `0x03`, `0x04`, `0x05`, `0x06`, `0x08`, `0x0E`, `0x0F`, `0x13` (2 handles), `0x17`, `0x18`, `0x31`, `0x33`, `0x36`.
  - `truncated_or_mismatched_event_returns_error` *(Review Focus #1)*: assert `decode_event(&[0x0E])`, `decode_event(&[0x05, 0x04, 0x00])`, and `AclHeader::decode(&[0x01, 0x20])` return `Err(DecodeError::...)`.
  - `csr_quirk_guard_blocks_forbidden_opcodes` *(Review Focus #2)*: assert `true` for `(0x0C05, &[0x00])`, `(0x0C0D, &[])`, `(0x0C11, &[])`, `(0x0C12, &[])`, `(0x0C5A, &[])`, `(0x0C5B, &[])`; assert `false` for `(0x0C05, &[0x01])`, `(0x0C03, &[])`, `(0x0405, &[])`.

- [ ] **Step 2: Run tests to verify failure**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core
```
Expected: FAIL (modul & fungsi belum didefinisikan).

- [ ] **Step 3: Implement `types.rs`, `hci/mod.rs`, `hci/codec.rs`, and wire `lib.rs`**

- [ ] **Step 4: Run tests to verify pass**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core
```
Expected: PASS (semua unit test codec, EIR, dan CSR guard hijau).

- [ ] **Step 5: Commit**

```bash
git add crates/bt-core/
git commit -m "feat(bt-core): add types, HCI codec, EIR builder, and CSR8510 quirk guard"
```

---

### Task 3: `bt-core` Controller Init, ACL TX Flow Control, & ACL RX Reassembly

**Files:**
- Create: `crates/bt-core/src/hci/controller.rs`
- Modify: `crates/bt-core/src/hci/mod.rs`

**Interfaces:**
- Consumes: `types::*`, `hci::codec::{HciCommand, HciEvent, AclHeader, PbFlag, DEFAULT_EVENT_MASK, DEFAULT_COD, build_eir_data, is_forbidden_csr_command, encode_command}`.
- Produces:
  - `pub struct ControllerInfo { pub hci_version: u8, pub lmp_version: u8, pub manufacturer: u16, pub lmp_subversion: u16, pub bd_addr: BdAddr, pub acl_mtu: u16, pub acl_max_pkts: u16 }`
  - `pub enum InitStatus { Pending(HciCommand), Ready(ControllerInfo), Failed { step: &'static str, status: u8 } }`
  - `ControllerInit::new(local_name: String, cod: [u8; 3]) -> Self`, `start(&mut self) -> HciCommand`, `on_event(&mut self, ev: &HciEvent) -> Option<InitStatus>`
  - `pub struct AclTxQueue` (`new(acl_mtu: u16, max_packets: u16)`, `enqueue_l2cap_pdu(&mut self, handle: ConnHandle, pdu: &[u8])`, `poll_tx(&mut self) -> Option<Vec<u8>>`, `on_completed_packets(&mut self, handle: ConnHandle, count: u16)`, `on_disconnect(&mut self, handle: ConnHandle)`, `credits(&self) -> u16`)
  - `pub struct L2capPdu { pub handle: ConnHandle, pub cid: u16, pub payload: Vec<u8> }`
  - `pub struct AclRxReassembler` (`new()`, `push_acl_frame(&mut self, frame: &[u8]) -> Result<Option<L2capPdu>, DecodeError>`, `on_disconnect(&mut self, handle: ConnHandle)`)

- [ ] **Step 1: Write failing unit tests in `hci/controller.rs`**
  - `controller_init_walks_exact_sequence_without_forbidden_opcodes`: feed synthetic `CommandComplete(status=0x00)` responses for every step; verify exact order (`Reset`, `ReadLocalVersion`, `ReadBdAddr`, `ReadBufferSize` returning `679`/`8`, `SetEventMask(DEFAULT_EVENT_MASK)`, `WriteSimplePairingMode(true)`, `WriteLocalName("Syahril Mac Receiver")`, `WriteExtendedInquiryResponse`, `WriteClassOfDevice(DEFAULT_COD)`, `WriteScanEnable(PageOnly)`), assert `!is_forbidden_csr_command` on every emitted command, and assert final `InitStatus::Ready(info)` matches `679`, `8`, `00:1A:7D:DA:71:12`.
  - `controller_init_reports_failure_on_nonzero_status`: return status `0x12` at `ReadBufferSize` → `InitStatus::Failed { step: "ReadBufferSize", status: 0x12 }`.
  - `acl_tx_fragments_over_mtu_and_enforces_credits`: with `acl_mtu = 10`, `max_packets = 2`, enqueue 25-byte PDU → produces 3 fragments (`PB=FirstAutoFlushable` 10 B, `PB=Continuing` 10 B, `PB=Continuing` 5 B); first 2 `poll_tx()` succeed (credits `0`), 3rd returns `None`, after `on_completed_packets(h, 1)` 3rd fragment is emitted.
  - `acl_tx_disconnect_clears_queue_and_reclaims_inflight_credits`: enqueue & poll 1 fragment on handle A, disconnect handle A → queue empty and credits restored to `max_packets`.
  - `acl_rx_reassembles_split_l2cap_pdu`: push 2-byte-length-prefixed L2CAP PDU split across `PB=0b10` + `PB=0b01` → returns `Ok(Some(L2capPdu))`.
  - `acl_rx_drops_orphan_continuation_without_panic` *(Review Focus #1)*: push `PB=0b01` with no prior `PB=0b10` → returns `Ok(None)`, then push a valid complete PDU → returns `Ok(Some(L2capPdu))`.

- [ ] **Step 2: Run tests to verify failure**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core controller`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-core/src/hci/controller.rs` and export from `hci/mod.rs`**

- [ ] **Step 4: Run tests to verify pass**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-core/src/hci/
git commit -m "feat(bt-core): add controller init state machine and ACL flow control"
```

---

### Task 4: `bt-core` Pairing, Security, & Active Auto-Reconnect State Machine

**Files:**
- Create: `crates/bt-core/src/pairing.rs`
- Modify: `crates/bt-core/src/lib.rs`

**Interfaces:**
- Consumes: `types::*`, `hci::codec::{HciCommand, HciEvent}`.
- Produces:
  - `pub const PAIRING_WINDOW_MS: u64 = 60_000;`
  - `pub const RECONNECT_BACKOFF_MS: [u64; 4] = [2_000, 5_000, 10_000, 20_000];`
  - `pub struct PeerRecord { pub bd_addr: BdAddr, pub link_key: LinkKey, pub key_type: u8, pub name: Option<String> }`
  - `pub enum PairingAction { SendCommand(HciCommand), PersistDevice { peer: PeerRecord, set_last_connected: bool }, RemoveDevice(BdAddr), SetLastConnected(BdAddr), StatusChanged(String) }`
  - `pub struct PairingManager`
    - `new(known_devices: Vec<PeerRecord>, last_connected: Option<BdAddr>) -> Self`
    - `on_controller_ready(&mut self, now_ms: u64) -> Vec<PairingAction>`
    - `start_pairing(&mut self, now_ms: u64) -> Vec<PairingAction>`
    - `cancel_pairing(&mut self) -> Vec<PairingAction>`
    - `trigger_manual_reconnect(&mut self, now_ms: u64) -> Vec<PairingAction>`
    - `forget_device(&mut self, bd_addr: BdAddr) -> Vec<PairingAction>`
    - `on_event(&mut self, ev: &HciEvent, now_ms: u64) -> Vec<PairingAction>`
    - `tick(&mut self, now_ms: u64) -> Vec<PairingAction>`
    - `is_pairing_open(&self) -> bool`, `active_peer(&self) -> Option<(ConnHandle, BdAddr, bool /* encrypted */)>`, `is_reconnect_suppressed(&self) -> bool`, `known_devices(&self) -> &[PeerRecord]`

- [ ] **Step 1: Write failing unit tests in `pairing.rs`**
  - `locked_mode_rejects_unknown_device_with_limited_resources`: `ConnectionRequest` from unknown addr → `RejectConnectionRequest(0x0D)`.
  - `locked_mode_accepts_known_device_as_peripheral_and_replies_key`: role `0x01` + `LinkKeyRequestReply(saved_key)`.
  - `single_device_policy_rejects_second_known_device_when_active`: while peer A connected, `ConnectionRequest` from peer B → `RejectConnectionRequest(0x0D)`.
  - `start_pairing_cancels_inflight_create_connection_before_scan_enable` *(Review Focus #4)*: start outbound `Create_Connection`, call `start_pairing(1000)` → actions emit `CreateConnectionCancel` BEFORE `WriteScanEnable(InquiryAndPage)`.
  - `ssp_just_works_saves_key_and_autolocks`: `IoCapabilityRequest` → `IoCapabilityRequestReply(io_cap: 0x03, oob_present: 0x00, auth_req: 0x04)`; `UserConfirmationRequest` → `UserConfirmationRequestReply`; `LinkKeyNotification` → `PersistDevice` + `WriteScanEnable(PageOnly)` + `!is_pairing_open()`.
  - `pairing_window_expires_after_60s_and_cancel_locks`: `tick(1000 + 59_999)` stays open; `tick(1000 + 60_000)` emits `WriteScanEnable(PageOnly)`.
  - `repair_keeps_existing_key_until_auth_failure` *(Review Focus #4)*: during Mode Pairing, known peer A reconnects → emits `LinkKeyRequestReply` (NOT negative reply); then `AuthenticationComplete(0x06)` → emits `RemoveDevice(peer_a)`.
  - `encryption_change_tracks_flag_and_forget_disconnects_active_peer`: `EncryptionChange(0x00, true)` updates `encrypted=true` & emits `SetLastConnected`; `forget_device` emits `RemoveDevice` + `Disconnect(handle, 0x13)`.
  - `active_reconnect_retries_with_exact_backoff_and_stops_after_limit`: `on_controller_ready(0)` emits `CreateConnection(0xCC18, 0x02, 0x0000, 0x01)`; feed `ConnectionComplete(status=0x04)` repeatedly and advance `tick` → retries occur at `+2_000`, `+5_000`, `+10_000`, `+20_000` ms, then stops (5 attempts total) and stays in Page Scan.
  - `manual_remote_disconnect_suppresses_reconnect_until_manual_trigger`: `DisconnectionComplete(reason=0x13)` sets `is_reconnect_suppressed()==true` (no retry on tick); `reason=0x08` does NOT suppress (retries scheduled); `trigger_manual_reconnect` clears suppression and emits `CreateConnection`.
  - `outbound_connection_initiates_auth_then_encryption`: after outbound `ConnectionComplete(0x00)` → emits `AuthenticationRequested(handle)`; after `AuthenticationComplete(0x00)` → emits `SetConnectionEncryption(handle, true)`.

- [ ] **Step 2: Run tests to verify failure**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core pairing`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-core/src/pairing.rs` and export from `lib.rs`**

- [ ] **Step 4: Run tests to verify pass**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-core`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-core/src/pairing.rs crates/bt-core/src/lib.rs
git commit -m "feat(bt-core): add SSP Just Works pairing and active auto-reconnect state machine"
```

---

### Task 5: `bt-store` APFS Persistent `DeviceStore`

**Files:**
- Create: `crates/bt-store/src/lib.rs`

**Interfaces:**
- Consumes: `serde`, `serde_json`, `thiserror`, `std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt}`.
- Produces:
  - `pub const APP_ID: &str = "local.syahril.bt-audio-receiver";`
  - `pub fn default_store_path() -> Result<PathBuf, StoreError>` (`$HOME/Library/Application Support/local.syahril.bt-audio-receiver/devices.json`)
  - `pub struct StoredDevice { pub bd_addr: String, pub link_key: String, pub key_type: u8, pub name: Option<String> }`
  - `pub struct StoreData { pub version: u32, pub last_connected: Option<String>, pub devices: Vec<StoredDevice> }` (default `version = 1`)
  - `pub enum StoreError { MissingHome, Io(std::io::Error), Corrupt(serde_json::Error) }`
  - `pub struct DeviceStore` (`open(path: PathBuf) -> Self`, `path(&self) -> &Path`, `load(&self) -> Result<StoreData, StoreError>`, `save(&self, data: &StoreData) -> Result<(), StoreError>`)

- [ ] **Step 1: Write failing unit tests in `crates/bt-store/src/lib.rs`**
  - `load_missing_file_returns_empty_store`: tempdir non-existent path → `Ok(StoreData { version: 1, last_connected: None, devices: vec![] })`.
  - `save_and_load_round_trip_enforces_unix_permissions` *(Review Focus #3)*: save 1 device + `last_connected` into nested dir inside `tempfile::tempdir()` → assert parent dir mode `& 0o777 == 0o700`, file mode `& 0o777 == 0o600`, no leftover `.tmp` file, reload matches exactly.
  - `corrupt_json_returns_error_without_overwriting_file` *(Review Focus #3)*: write `"{broken"`, call `load()` → `Err(StoreError::Corrupt(_))` and file contents still `"{broken"`.

- [ ] **Step 2: Run tests to verify failure**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-store`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-store/src/lib.rs`**
  - Atomic write: create parent dir `0o700`, write temp file in same directory with `OpenOptionsExt::mode(0o600)`, enforce `set_permissions(0o600)` (in case of umask), `sync_all()`, `fs::rename`.

- [ ] **Step 4: Run tests to verify pass**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-store`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-store/
git commit -m "feat(bt-store): add atomic 0600 APFS device and link-key store"
```

---

### Task 6: `bt-usb` `nusb` Transport & Pure Frame Readers

**Files:**
- Create: `crates/bt-usb/src/lib.rs`

**Interfaces:**
- Consumes: `bt_core::hci::codec::{is_forbidden_csr_command, encode_command, HciCommand}`, `nusb 0.2`, `thiserror`, `tracing`.
- Produces:
  - `pub const CSR_VID: u16 = 0x0a12;`
  - `pub const CSR_PID: u16 = 0x0001;`
  - `pub struct UsbEndpoints { pub event_in: u8, pub acl_in: u8, pub acl_out: u8 }`
  - `pub enum UsbRxPacket { Event(Vec<u8>), Acl(Vec<u8>), Disconnected(String) }`
  - `pub enum UsbError { DeviceNotFound, MissingEndpoint(&'static str), ForbiddenCsrCommand(u16), Disconnected(String), Io(std::io::Error), Nusb(String) }`
  - `pub fn read_hci_event_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, UsbError>` (`2 + param_len`)
  - `pub fn read_hci_acl_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, UsbError>` (`4 + data_len`)
  - `pub fn check_tx_command(raw: &[u8]) -> Result<(), UsbError>` *(validasi panjang header minimal 3 byte dan memanggil `is_forbidden_csr_command`)*
  - `pub fn discover_endpoints(interface_desc: nusb::descriptors::InterfaceDescriptor<'_>) -> Result<UsbEndpoints, UsbError>`
  - `pub struct UsbTransport` (`open_csr_dongle() -> Result<Self, UsbError>`, `endpoints(&self) -> UsbEndpoints`, `rx(&self) -> &std::sync::mpsc::Receiver<UsbRxPacket>`, `send_command(&self, raw: &[u8]) -> Result<(), UsbError>`, `send_acl(&self, raw: &[u8]) -> Result<(), UsbError>`, `shutdown(self, send_reset: bool)`)

- [ ] **Step 1: Write failing unit tests in `crates/bt-usb/src/lib.rs`**
  - `read_hci_event_frame_reads_exact_and_zero_param`: read concatenated 0-param event (`[0x0E, 0x00]`) + `DisconnectionComplete` (`[0x05, 0x04, ...]`) from `Cursor` → returns exact frames in order.
  - `read_hci_acl_frame_reads_exact_length`: read ACL header with LE length `5` + 5 payload bytes → returns 9-byte frame.
  - `truncated_frame_returns_disconnected` *(Review Focus #5)*: `Cursor` containing `[0x05, 0x04, 0x00]` → `Err(UsbError::Disconnected(_))`.
  - `validate_command_blocks_forbidden_csr_opcode` *(Review Focus #2)*: helper `check_tx_command(raw)` rejects `[0x05, 0x0C, 0x01, 0x00]` with `Err(UsbError::ForbiddenCsrCommand(0x0C05))`.

- [ ] **Step 2: Run tests to verify failure**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-usb`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-usb/src/lib.rs`**
  - `open_csr_dongle`: `list_devices().wait()` filter `0a12:0001`, `set_configuration(1)` if `active_configuration().is_err()`, `claim_interface(0)`, `discover_endpoints`, spawn 2 threads (`hci-event-rx` reading Interrupt IN with 250 ms timeout checking `AtomicBool` stop flag; `hci-acl-rx` reading Bulk IN with 250 ms timeout checking `AtomicBool` stop flag). Timeout errors continue loop when `!stop`; disconnect/other I/O errors set `disconnected = true`, send `UsbRxPacket::Disconnected`, and exit cleanly.
  - `shutdown(mut self, send_reset: bool)`: if `send_reset && !self.disconnected.load(...)`, send `encode_command(&HciCommand::Reset)` best-effort (ignore error); set `stop = true`; join both reader threads cleanly *(Review Focus #5)*.
  - `send_command`: panggil `check_tx_command(raw)?` sebelum `control_out` (`ControlType::Class`, `Recipient::Device`, request `0`, value `0`, index `0`, timeout 2 dtk).

- [ ] **Step 4: Run tests to verify pass**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-usb`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-usb/
git commit -m "feat(bt-usb): add nusb HCI transport with parallel readers and CSR guard"
```

---

### Task 7: `apps/receiver` M1 CLI Runner & Verifikasi Hardware Redmi Note 14

**Files:**
- Modify: `apps/receiver/src/main.rs`

**Interfaces:**
- Consumes: `bt_core::hci::codec::*`, `bt_core::hci::controller::*`, `bt_core::pairing::*`, `bt_core::types::*`, `bt_store::{DeviceStore, StoreData, StoredDevice, default_store_path}`, `bt_usb::{UsbTransport, UsbRxPacket}`.
- Produces: binary `receiver` (CLI interaktif M1) yang dapat dijalankan dengan `cargo run -p receiver`.

- [ ] **Step 1: Implement `apps/receiver/src/main.rs`**
  - Inisialisasi `tracing_subscriber` (default level `info`, menghormati `RUST_LOG`).
  - Muat `DeviceStore::open(default_store_path()?)` → konversi `StoreData` ke `Vec<PeerRecord>` + `Option<BdAddr>`.
  - Buka `UsbTransport::open_csr_dongle()`, jalankan `ControllerInit::new("Syahril Mac Receiver".into(), DEFAULT_COD)` sampai `InitStatus::Ready(info)`, cetak ringkasan controller (`BD_ADDR`, `acl_mtu`, `acl_max_pkts`, endpoints).
  - Buat `PairingManager::new(known, last_connected)` lalu jalankan `on_controller_ready(now_ms)`.
  - Spawn thread pembaca `stdin` yang mengirim command ke channel `mpsc`: `pair` (`start_pairing`), `cancel` (`cancel_pairing`), `connect` (`trigger_manual_reconnect`), `forget` (`forget_device` perangkat tersimpan), `status` (cetak status pairing/koneksi/enkripsi/supresi), `quit` (keluar bersih).
  - Loop utama polling `usb.rx().recv_timeout(250 ms)`:
    - Decode `UsbRxPacket::Event` → `decode_event` → feed ke `PairingManager::on_event` & `AclTxQueue::on_completed_packets` / `on_disconnect`.
    - `UsbRxPacket::Acl` → log ringkas (M2 akan menyambungkan ke L2CAP).
    - `UsbRxPacket::Disconnected(msg)` → log peringatan & keluar bersih (`shutdown(false)`).
    - Drain stdin commands & panggil `PairingManager::tick(now_ms)`.
    - Terjemahkan `PairingAction`: `SendCommand` → `usb.send_command(&encode_command(&cmd))`; `PersistDevice`/`RemoveDevice`/`SetLastConnected` → perbarui `StoreData` + `store.save(&data)` atomik.

- [ ] **Step 2: Build & jalankan seluruh unit test workspace**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test --workspace && \
CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo build -p receiver
```
Expected: semua unit test lulus, binary `receiver` terkompilasi tanpa error.

- [ ] **Step 3: Commit sebelum uji hardware**

```bash
git add apps/receiver/src/main.rs
git commit -m "feat(receiver): add M1 CLI runner for pairing and auto-reconnect"
```

- [ ] **Step 4: Verifikasi Hardware M1 bersama Syahril & Redmi Note 14**
  Jalankan:
  ```bash
  export PATH="$HOME/.cargo/bin:$PATH"
  CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo run -p receiver
  ```
  Checklist yang **wajib** diamati & dilaporkan apa adanya (termasuk kegagalan bila ada):
  1. Saat baru start (belum ada device tersimpan, Mode Terkunci `0x02`): `Syahril Mac Receiver` **tidak muncul** di scan Bluetooth Redmi Note 14.
  2. Ketik `pair` → `Syahril Mac Receiver` muncul sebagai perangkat **audio** di Redmi Note 14.
  3. Tap untuk pairing → pairing berhasil tanpa PIN (`Just Works`), log menampilkan `LinkKeyNotification` + auto-lock kembali ke `Page Scan (0x02)`, file `~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json` tercipta dengan permission `-rw-------` (`0600`).
  4. *(Bila ada HP/perangkat ke-2)* Coba connect saat Mode Terkunci → ditolak (`0x0D`).
  5. Ketik `quit`, jalankan ulang `cargo run -p receiver` → dongle mengirim `Create_Connection` aktif ke Redmi Note 14, koneksi naik, dan `Encryption_Change` aktif (`encrypted=true`).
  6. Putus koneksi manual dari menu Bluetooth Redmi Note 14 → log mencatat `DisconnectionComplete` reason `0x13` dan **tidak** auto-reconnect balik; ketik `connect` → menyambung ulang.
  7. Cabut dongle USB mendadak → program keluar bersih tanpa hang, panic, atau thread zombie.
