# M5: Audio Polish, USB Hotplug Supervisor, macOS Menu Bar App & Packaging Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Menyelesaikan polish audio hasil temuan live M4 (cold-start backlog trim + PI conditional integration anti-windup di `bt-audio`) dan membangun aplikasi menu bar macOS penjaga (`winit` + `tray-icon` di main thread, hotplug `nusb::watch_devices()`, timer Mode Pairing 60 dtk, pemulihan cabut-colok & sleep/wake, Login Item `LaunchAgents`, serta script packaging bundle `.app` `LSUIElement` *ad-hoc signed* di `~/Applications/Syahril Mac Receiver.app`).

**Architecture:** `crates/bt-core` dan `crates/bt-store` tidak disentuh. `crates/bt-audio` mendapat polish kecil sans-IO pada `jitter.rs`/`engine.rs` (cold-start trim sebelum fade-in + anti-windup integral). `crates/bt-usb` menambah `hotplug.rs` (`CsrHotplugWatcher`) yang menggerakkan `nusb::watch_devices()` pada thread khusus dengan `std::task::Wake` minimal (tanpa `tokio`). `apps/receiver` memisahkan sesi Bluetooth + supervisor hotplug ke `runtime.rs` dan `supervisor.rs` (state machine sans-IO `SupervisorLogic` + `UiSnapshot` + `SupervisorCommand`) yang dipakai bersama oleh mode **Menu Bar** (default) dan mode **`--cli`** (terminal interaktif yang sudah terbukti di M1–M4). UI menu bar (`tray.rs`) memakai `winit 0.30.13` (`ActivationPolicy::Accessory`, tanpa curi fokus) + `tray-icon 0.29.0` (ikon template monokrom 22×22 RGBA pure-Rust tanpa crate gambar eksternal) + `launch_agent.rs` (`~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist`). Packaging ditangani `scripts/package-macos-app.sh` tanpa `sudo`.

**Tech Stack:** Rust `1.101.0` (edition 2021), workspace crates (`bt-core`, `bt-store`, `bt-usb`, `bt-audio`, `receiver`), **3 dependency langsung baru (menunggu ACC Syahril):**
1. `futures-core = "0.3"` (`MIT OR Apache-2.0`, hanya di `crates/bt-usb/Cargo.toml`) — **sudah ada di `Cargo.lock`** (dep transitif `nusb`), dipakai hanya untuk trait `Stream::poll_next` pada `nusb::hotplug::HotplugWatch` tanpa menarik async runtime (`tokio`).
2. `winit = "0.30.13"` (`Apache-2.0`, hanya di `apps/receiver/Cargo.toml`) — event loop main thread macOS (`ActivationPolicy::Accessory`, `with_default_menu(false)`, `with_activate_ignoring_other_apps(false)`).
3. `tray-icon = "0.29.0"` (`MIT OR Apache-2.0`, hanya di `apps/receiver/Cargo.toml`) — ikon menu bar template macOS dan menu konteks (`tray_icon::menu::*` re-export `muda`).
*(Ikon 22×22 RGBA dirender langsung di pure Rust tanpa crate `image`/`png`.)*

**Spec:** `DESAIN.md` (§2, §3 Quirk #4–5, §5.1, §5.3, §5.8, §6 M5, §7, §8), `HANDOFF.md`, `REFERENCES.md`, `contrib/README.md`, serta hasil verifikasi live M4 (`142.9 ms` cold-start burst + `+3000 ppm` integral windup).

---

## Global Constraints

- Host: ThinkPad T480 hackintosh macOS 26.7.3 x86_64; Rust 1.101.0 di `~/.cargo/bin`; **tanpa `sudo`**.
- Build di APFS: selalu jalankan cargo dengan `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target"`.
- `hci-probe/`, `crates/bt-core/`, dan `crates/bt-store/` tidak disentuh; 3 file trailing-newline pre-existing (`.gitignore`, `LICENSE-MIT`, `docs/superpowers/plans/2026-12-27-m2-l2cap-sdp.md`) tidak disentuh.
- **3 dependency langsung baru (menunggu ACC Syahril sebelum implementasi):** `futures-core = "0.3"` di `crates/bt-usb/Cargo.toml`, `winit = "0.30.13"` dan `tray-icon = "0.29.0"` di `apps/receiver/Cargo.toml` (catat di `REFERENCES.md`).
- **Nama, Bundle ID, & Path dikunci Syahril (`DESAIN.md` §7):**
  - Bluetooth local name: `Syahril Mac Receiver`
  - App bundle: `~/Applications/Syahril Mac Receiver.app` (APFS user-space, `LSUIElement = true`, *ad-hoc signed*)
  - Bundle ID: `local.syahril.bt-audio-receiver`
  - DeviceStore: `~/Library/Application Support/local.syahril.bt-audio-receiver/devices.json` (`0700`/`0600`)
  - LaunchAgent: `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist`
  - Log file (mode menu bar): `~/Library/Logs/local.syahril.bt-audio-receiver.log`
- **Main-thread macOS rule:** `winit` `EventLoop` dan `TrayIcon` wajib hidup di main thread (`TrayIcon` dibuat pada `StartCause::Init`); supervisor USB/Bluetooth berjalan di background thread terpisah dan membangunkan UI via `EventLoopProxy::send_event`.
- **Anti-Goal cabut mendadak & sleep/wake (`DESAIN.md` §2 & §3 Quirk #4–5):** saat dongle dicabut mendadak atau error USB pasca sleep/wake, hentikan sesi audio & USB bersih tanpa hang/panic/zombie thread, reset status menu ke `Dongle tidak tercolok`, dan pulihkan otomatis saat dongle tersedia lagi (tanpa mengganggu BT internal Intel).

---

## Review Focus

1. **Cold-start backlog trim & PI anti-windup tanpa klik/overshoot (temuan live M4):** ketika CoreAudio cold-start menghasilkan `140+ ms` backlog di `Buffering`, transisi ke `Playing` memangkas kelebihan langsung ke `60 ms` saat `fade_gain == 0` (tanpa klik dan tanpa menaikkan `overrun_skips`); selama burst > `20 ms`, integral PI membeku (conditional integration) dan dibatasi `±1000 ppm` sehingga tidak terjadi overshoot turun ke `44 ms` atau underrun palsu, sementara drift kristal `±250 ppm` tetap terkunci akurat selama 30 menit. *(Dites di **Task 1**.)*
2. **Hotplug settle, cabut mendadak, & sleep/wake recovery tanpa thread zombie:** dongle yang sudah tercolok saat start maupun baru dicolok mengalami jeda settle `250 ms` sebelum `open_csr_dongle()`; event disconnect USB atau I/O error saat init/streaming selalu menutup `AudioPlayer` dan `UsbTransport` bersih, beralih ke `NotPlugged` / `RetryWait`, lalu re-init otomatis saat dongle muncul lagi atau masih hadir pasca sleep/wake (backoff `2 s`). *(Dites di **Task 2** & **Task 3**.)*
3. **Mode Pairing 60 detik, auto-lock, single-device, & Hapus Perangkat Tersimpan dari menu bar:** hitung mundur 60 dtk pada menu (`Buka Mode Pairing (60 dtk)` ↔ `Batalkan Mode Pairing (XX dtk)`) sinkron dengan `PairingManager`; `Sambungkan Sekarang` hanya aktif saat dongle siap, tidak sedang pairing, belum terhubung, dan ada `last_connected`; menghapus perangkat tersimpan dari submenu langsung menghapus dari `DeviceStore` dan memutus ACL aktif jika sedang terhubung. *(Dites di **Task 3** & **Task 4**.)*
4. **LaunchAgent plist valid & toggle Login Item aman di APFS:** pembuatan/penghapusan `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist` menghasilkan XML plist valid (`plutil -lint`), menunjuk tepat ke `~/Applications/Syahril Mac Receiver.app/Contents/MacOS/syahril-mac-receiver` (menangani spasi di path dengan `<array><string>...</string></array>`), `RunAtLoad = true`, `KeepAlive = false`, tulis atomik, dan tidak merusak jika file belum ada saat uninstall. *(Dites di **Task 4**.)*
5. **Graceful shutdown (`Keluar` / `--cli` `quit`) & packaging `.app` ad-hoc signed tanpa `sudo`:** memilih `Keluar` mengirim `SupervisorCommand::Shutdown`, menunggu runtime menutup audio + mengirim `HCI_Reset` *best-effort* + melepas USB (timeout pengaman ~2 dtk), lalu keluar bersih dari `EventLoop`; script `scripts/package-macos-app.sh` merakit bundle `.app` dengan `LSUIElement = true`, *ad-hoc sign* (`codesign --force --deep --sign -`), dan lolos `codesign --verify` + `plutil -lint`. *(Dites di **Task 3**, **Task 4**, & **Task 5**.)*

---

## File Structure (M5)

- Modify `crates/bt-audio/src/jitter.rs` & `crates/bt-audio/src/engine.rs` — cold-start trim (`cold_start_trim_margin_ms = 15.0`) + PI conditional integration anti-windup (`integral_err_band_ms = 20.0`, `max_integral = 0.001`).
- Modify `crates/bt-usb/Cargo.toml` — tambahkan `futures-core = "0.3"`.
- Create `crates/bt-usb/src/hotplug.rs` & modify `crates/bt-usb/src/lib.rs` — `DongleHotplugEvent`, `HotplugTracker`, `CsrHotplugWatcher` (`nusb::watch_devices()` difilter `0a12:0001`).
- Create `apps/receiver/src/runtime.rs` — sesi runtime Bluetooth (`run_dongle_session`) diekstrak dari `main.rs`, menerima `SupervisorCommand` + mengeluarkan `UiSnapshot` update via callback/channel.
- Create `apps/receiver/src/supervisor.rs` — state machine sans-IO `SupervisorLogic` + thread `DongleSupervisor` (hotplug settle `250 ms`, auto-restart pasca sleep/wake error `2_000 ms`, graceful shutdown).
- Modify `apps/receiver/Cargo.toml` — tambahkan `winit = "0.30.13"` dan `tray-icon = "0.29.0"`.
- Create `apps/receiver/src/launch_agent.rs` — pengelola `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist` (`LaunchAgentManager`).
- Create `apps/receiver/src/tray.rs` — menu bar UI (`winit` `ActivationPolicy::Accessory` + `tray-icon` template icon 22×22 RGBA pure-Rust + menu dinamis + submenu `Hapus Perangkat Tersimpan` + `Jalankan saat Login`).
- Modify `apps/receiver/src/main.rs` — entrypoint dual-mode: default menu bar UI (logging ke `~/Library/Logs/local.syahril.bt-audio-receiver.log`), flag `--cli` untuk mode terminal interaktif lama (`--wav`, `--no-audio` tetap bekerja).
- Create `scripts/package-macos-app.sh` — build `--release`, rakit `~/Applications/Syahril Mac Receiver.app`, *ad-hoc sign*, verifikasi `plutil -lint` & `codesign --verify`.
- Modify `REFERENCES.md`, `contrib/README.md`, `HANDOFF.md`, `RISET.md` — dokumentasikan `futures-core`, `winit`, `tray-icon`, status terverifikasi `CSR8510HideFromBT.kext`, dan progres M1–M5.

---

### Task 1: `bt-audio` Polish — Cold-Start Backlog Trim & PI Conditional Integration Anti-Windup

**Files:**
- Modify: `crates/bt-audio/src/jitter.rs`
- Modify: `crates/bt-audio/src/engine.rs`

**Interfaces:**
- Consumes: `JitterConfig`, `JitterMode`, `JitterUpdate`, `JitterController`, `PlaybackCore`.
- Produces:
  - `JitterConfig` menambah 2 field & memperketat `max_integral`:
    - `pub cold_start_trim_margin_ms: f64` (`Default: 15.0`)
    - `pub integral_err_band_ms: f64` (`Default: 20.0`)
    - `max_integral`: ubah `Default` dari `0.003` menjadi `0.001` (`±1000 ppm`).
  - `JitterUpdate` menambah `pub cold_start_trim: bool`.
  - Perilaku `JitterController::update`:
    - Pada transisi `Buffering → Playing`: jika `fill_ms > target_ms + config.cold_start_trim_margin_ms` (dan `src_rate > 0`), hitung `target_frames = (target_ms * src_rate / 1000.0).round()`, kembalikan `skip_frames = buffered_frames.saturating_sub(target_frames)` dengan `cold_start_trim = true`, set `fill_ema_ms = target_ms`, dan **jangan** menaikkan `overrun_skips`.
    - Pada state `Playing`: *conditional integration* — hanya akumulasikan `integral += config.ki * err_ms * dt` bila `err_ms.abs() <= config.integral_err_band_ms` dan tidak mendorong output PI makin jauh melewati batas `±max_rate_delta` (anti-windup).
  - Perilaku `PlaybackCore::render_samples`: saat `update.cold_start_trim && update.skip_frames > 0 && self.fade_gain == 0.0`, langsung pangkas `self.cons.skip(to_skip)` dan reset `resampler` sebelum menghasilkan frame pertama agar tidak ada klik dan latensi awal langsung ~`target_ms`.

- [ ] **Step 1: Write failing unit tests**
  - `crates/bt-audio/src/jitter.rs`:
    - `cold_start_backlog_trims_to_target_without_incrementing_overrun_skips` *(Review Focus #1)*: dengan `src_rate = 44_100` dan `target_ms = 60.0` (`cold_start_trim_margin_ms = 15.0`), panggil `update(6_300, 0.01)` (~142.9 ms) → assert `mode == Playing`, `cold_start_trim == true`, `skip_frames == 6_300 - 2_646`, `overrun_skips == 0`; panggil lagi dengan `fill_ms = 68.0` (`<= 75.0 ms`) → `cold_start_trim == false`, `skip_frames == 0`.
    - `pi_anti_windup_freezes_integral_during_large_burst_and_avoids_overshoot` *(Review Focus #1)*: masuk `Playing` di `60 ms`, suntik burst `120 ms` (`err_ms = +60 > 20`) selama `5 s` → lalu kembali tepat ke `60 ms` (`err_ms = 0`) → assert `rate_factor == 1.0` (integral tidak windup!); lalu simulasikan `err_ms = +10 ms` sampai mentok `max_integral = 0.001` → assert `rate_factor <= 1.0 + max_rate_delta` dan integral terclamp pada `0.001`.
  - `crates/bt-audio/src/engine.rs`:
    - `cold_start_145ms_backlog_trims_cleanly_at_zero_gain_without_click` *(Review Focus #1)*: push `145 ms` frame sinus stereo pada `44.1 kHz`, panggil `render_interleaved_f32` untuk chunk `512` frame @ `48 kHz` → assert `metrics().overrun_skips == 0`, `metrics().fill_ms` langsung turun di sekitar `[45.0, 65.0] ms` setelah render pertama, dan tidak ada lompatan sample-ke-sample `> 0.05` pada awal fade-in.

- [ ] **Step 2: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio jitter::tests engine::tests::cold_start`
Expected: FAIL (field `cold_start_trim_margin_ms`, `integral_err_band_ms`, dan `cold_start_trim` belum ada).

- [ ] **Step 3: Implement cold-start trim & PI anti-windup di `crates/bt-audio/src/jitter.rs` dan `crates/bt-audio/src/engine.rs`**
  - Pertahankan kompatibilitas seluruh test `jitter`, `engine`, `output`, dan `receiver` yang sudah ada (termasuk test drift 30 menit `+250/-250 ppm`).
  - Di `engine.rs`, pastikan bila `update.cold_start_trim` tiba sementara `self.fade_gain > 0.0` (sangat jarang, mis. saat transisi), tetap jatuh ke jalur `pending_skip_frames` fade-out de-click yang sudah ada.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio jitter::tests engine::tests::cold_start engine::tests::end_to_end engine::tests::overrun && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test --release -p bt-audio jitter::tests::pi_controller engine::tests::simulated_30_minute`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/bt-audio/src/jitter.rs crates/bt-audio/src/engine.rs
git commit -m "fix(bt-audio): add cold-start backlog trim and PI conditional integration anti-windup"
```

---

### Task 2: `bt-usb::hotplug` — CSR8510 USB Hotplug Watcher (`nusb::watch_devices`)

**Files:**
- Modify: `crates/bt-usb/Cargo.toml`
- Create: `crates/bt-usb/src/hotplug.rs`
- Modify: `crates/bt-usb/src/lib.rs`
- Modify: `REFERENCES.md`

**Interfaces:**
- Consumes: `nusb::{list_devices, watch_devices, hotplug::HotplugEvent, DeviceId}`, `futures_core::Stream`, `crate::{CSR_VID, CSR_PID, UsbError}`.
- Produces:
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum DongleHotplugEvent { Connected, Disconnected }`
  - `pub fn is_csr_dongle(vendor_id: u16, product_id: u16) -> bool`
  - `pub fn has_csr_dongle_connected() -> Result<bool, UsbError>`
  - `pub struct HotplugTracker` *(sans-IO, pakai `std::collections::HashSet<u64>` atau generic key `K: Eq + Hash`)*:
    - `pub fn new() -> Self`
    - `pub fn on_connected(&mut self, id: K, vendor_id: u16, product_id: u16) -> Option<DongleHotplugEvent>` *(emit `Some(Connected)` hanya saat `is_csr_dongle` dan jumlah dongle ter-track berubah `0 → 1`, atau bila id baru — simpan id di set)*
    - `pub fn on_disconnected(&mut self, id: &K) -> Option<DongleHotplugEvent>` *(emit `Some(Disconnected)` hanya bila `id` ada di set dan setelah dihapus set menjadi kosong)*
    - `pub fn tracked_count(&self) -> usize`
  - `pub struct CsrHotplugWatcher`:
    - `pub fn start() -> Result<Self, UsbError>`
    - `pub fn rx(&self) -> &mpsc::Receiver<DongleHotplugEvent>`
    - `pub fn stop(self)` *(set `stop` flag, unpark watcher thread via `std::task::Wake`, join thread)*

- [ ] **Step 1: Tambahkan `futures-core = "0.3"` ke `crates/bt-usb/Cargo.toml` dan catat di `REFERENCES.md`**
  - `crates/bt-usb/Cargo.toml` → tambahkan `futures-core = "0.3"` di `[dependencies]` (tanpa `default-features`, tidak menambah crate baru ke `Cargo.lock`).
  - `REFERENCES.md` → dokumentasikan `futures-core = "0.3"` (`MIT OR Apache-2.0`, sudah transitif dari `nusb`), serta persiapan `winit` / `tray-icon` nanti di Task 4.

- [ ] **Step 2: Write failing unit tests in `crates/bt-usb/src/hotplug.rs`**
  - `is_csr_dongle_matches_exact_vid_pid_only`: `0x0a12:0x0001` → `true`; `0x8087:0x0a2b` (Intel BT), `0x0a12:0x0002`, `0x0001:0x0001` → `false`.
  - `hotplug_tracker_filters_csr_vid_pid_and_matches_disconnect_by_device_id` *(Review Focus #2)*: `on_connected(1, 0x0a12, 0x0001)` → `Some(Connected)`; `on_connected(2, 0x8087, 0x0a2b)` → `None`; `on_disconnected(&2)` → `None`; `on_disconnected(&1)` → `Some(Disconnected)`.
  - `hotplug_tracker_ignores_unrelated_usb_devices_and_duplicate_disconnects` *(Review Focus #2)*: connect id `10` dan id `11` sama-sama CSR → hanya yang pertama emit `Some(Connected)`; disconnect `10` → `None` (masih ada `11`); disconnect `11` → `Some(Disconnected)`; disconnect `11` lagi → `None`.

- [ ] **Step 3: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-usb hotplug::tests`
Expected: FAIL.

- [ ] **Step 4: Implement `crates/bt-usb/src/hotplug.rs` dan ekspor di `crates/bt-usb/src/lib.rs`**
  - Implementasi `ThreadWaker(Thread)` (`impl std::task::Wake`) + loop `poll_next` pada `Pin::new(&mut watch)` yang memanggil `thread::park()` saat `Poll::Pending` (bangun seketika baik dari event IOKit `nusb` maupun dari `unpark()` pada `stop()`).
  - Pre-seed `HotplugTracker` dari `nusb::list_devices().wait()` atau tangani initial events dari `HotplugWatch` (`kIOFirstMatchNotification` di macOS langsung mengeluarkan device eksisting); gunakan `HashSet<DeviceId>` agar idempoten tanpa event duplikat.
  - Ekspor `pub mod hotplug;` dan `pub use hotplug::{has_csr_dongle_connected, is_csr_dongle, CsrHotplugWatcher, DongleHotplugEvent, HotplugTracker};` di `crates/bt-usb/src/lib.rs`.

- [ ] **Step 5: Run tests & clippy to verify GREEN, then commit**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-usb && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo clippy -p bt-usb --all-targets -- -D warnings`
Expected: PASS.

```bash
git add crates/bt-usb/Cargo.toml crates/bt-usb/src/hotplug.rs crates/bt-usb/src/lib.rs REFERENCES.md Cargo.lock
git commit -m "feat(bt-usb): add zero-runtime nusb hotplug watcher filtered for CSR8510"
```

---

### Task 3: `apps/receiver` — Extract `runtime.rs` & Sans-IO Hotplug `supervisor.rs`

**Files:**
- Create: `apps/receiver/src/runtime.rs`
- Create: `apps/receiver/src/supervisor.rs`
- Modify: `apps/receiver/src/main.rs`

**Interfaces:**
- Consumes: `bt_usb::{CsrHotplugWatcher, DongleHotplugEvent, has_csr_dongle_connected, UsbTransport}`, `bt_core::*`, `bt_store::*`, `crate::media::MediaPipeline`.
- Produces (in `apps/receiver/src/supervisor.rs`):
  - `pub const SETTLE_DELAY_MS: u64 = 250;`
  - `pub const SLEEP_RECOVERY_RETRY_MS: u64 = 2_000;`
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub enum SupervisorCommand { StartPairing, CancelPairing, ConnectNow, ForgetDevice(BdAddr), SetAudioEnabled(bool), SetWavPath(Option<PathBuf>), RequestStatus, Shutdown }`
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub enum DongleStatus { NotPlugged, Settling, Initializing, Ready, Error(String) }`
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub struct StoredDeviceSummary { pub bd_addr: BdAddr, pub name: Option<String> }`
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub struct UiSnapshot { pub dongle: DongleStatus, pub connected_peer: Option<BdAddr>, pub encrypted: bool, pub avdtp_streaming: bool, pub pairing_remaining_secs: Option<u64>, pub known_devices: Vec<StoredDeviceSummary>, pub last_connected: Option<BdAddr>, pub can_connect_now: bool, pub audio_enabled: bool, pub audio_device: Option<String> }`
  - `impl UiSnapshot`: helper `pub fn compute_can_connect_now(dongle: &DongleStatus, pairing_open: bool, connected_peer: Option<BdAddr>, last_connected: Option<BdAddr>) -> bool` *(true hanya jika `matches!(dongle, DongleStatus::Ready) && !pairing_open && connected_peer.is_none() && last_connected.is_some()`)*.
  - `#[derive(Clone, Debug, PartialEq, Eq)] pub enum SupervisorAction { OpenSession, EmitStatus(DongleStatus) }`
  - `pub struct SupervisorLogic` (sans-IO):
    - `pub fn new(initial_present: bool, now_ms: u64) -> Self` *(jika `initial_present`, langsung masuk `Settling` dengan deadline `now_ms + SETTLE_DELAY_MS`)*
    - `pub fn on_hotplug_connected(&mut self, now_ms: u64) -> Vec<SupervisorAction>`
    - `pub fn on_hotplug_disconnected(&mut self) -> Vec<SupervisorAction>`
    - `pub fn on_session_ended(&mut self, reason: Option<String>, dongle_still_present: bool, now_ms: u64) -> Vec<SupervisorAction>` *(jika `dongle_still_present`, jadwalkan retry `now_ms + SLEEP_RECOVERY_RETRY_MS` + emit `Error(reason)` atau `Settling`; jika tidak hadir, emit `NotPlugged`)*
    - `pub fn tick(&mut self, now_ms: u64) -> Vec<SupervisorAction>`
    - `pub fn next_deadline_ms(&self) -> Option<u64>`
    - `pub fn status(&self) -> &DongleStatus`
  - `pub struct DongleSupervisor`:
    - `pub fn start(wav_path: Option<PathBuf>, audio_enabled: bool, on_snapshot: impl Fn(UiSnapshot) + Send + 'static) -> Result<Self, String>`
    - `pub fn send(&self, cmd: SupervisorCommand)`
    - `pub fn shutdown(self)` *(kirim `Shutdown`, join background thread dengan rapi)*
- Produces (in `apps/receiver/src/runtime.rs`):
  - `pub const LOCAL_NAME: &str = "Syahril Mac Receiver";`
  - `pub struct SessionConfig { pub wav_path: Option<PathBuf>, pub audio_enabled: bool }`
  - `pub enum SessionExit { ShutdownRequested, DongleDisconnected(String), Error(String) }`
  - `pub fn run_dongle_session(cfg: &SessionConfig, cmd_rx: &mpsc::Receiver<SupervisorCommand>, on_snapshot: &impl Fn(UiSnapshot)) -> SessionExit` *(menerima `SupervisorCommand` langsung di event loop `100 ms`, memperbarui `UiSnapshot` tiap perubahan status atau countdown pairing berubah 1 detik, selalu memanggil `media.finish()` dan `usb.shutdown(graceful)` sebelum return)*.
  - `pub fn load_store_snapshot(audio_enabled: bool, dongle: DongleStatus) -> Result<UiSnapshot, String>` *(agar UI tetap menampilkan daftar perangkat tersimpan & tombol `Hapus Perangkat Tersimpan` walau dongle sedang tidak tercolok)*.
  - `pub fn forget_device_offline(bd_addr: BdAddr) -> Result<UiSnapshot, String>`.
  - *(Semua helper lama yang dites di `main.rs` — `ActiveConnTracker`, `AuthCoordinator`, `handle_auth_complete_event`, `handle_acl_disconnect`, `handle_sdp_channel_data`, `apply_store_action`, `persist_store_action`, `store_to_peers`, `resolve_forget_target`, `command_summary` — dipindah rapi ke `runtime.rs` tanpa mengubah perilaku.)*

- [ ] **Step 1: Write failing unit tests in `apps/receiver/src/supervisor.rs`**
  - `supervisor_logic_settles_250ms_before_opening_and_cancels_on_early_unplug` *(Review Focus #2)*: `new(true, 100)` → `tick(349)` kosong, `tick(350)` menghasilkan `OpenSession`; pada kasus cabut dini (`new(true, 100)` → `on_hotplug_disconnected()` → `tick(500)`), tidak ada `OpenSession` dan status `NotPlugged`.
  - `supervisor_logic_retries_after_2s_when_session_errors_with_dongle_still_present` *(Review Focus #2)*: `on_session_ended(Some("I/O error".into()), true, 1_000)` → emit `Error("I/O error")`, `tick(2_999)` kosong, `tick(3_000)` menghasilkan `OpenSession`.
  - `supervisor_logic_stays_not_plugged_after_unplug_until_replugged` *(Review Focus #2)*: `on_session_ended(Some("unplugged".into()), false, 1_000)` → status `NotPlugged`, `next_deadline_ms() == None`, `tick(10_000)` kosong; `on_hotplug_connected(10_000)` → `Settling`, `tick(10_250)` → `OpenSession`.
  - `ui_snapshot_computes_can_connect_now_and_pairing_countdown_accurately` *(Review Focus #3)*: uji `compute_can_connect_now` untuk `Ready` + idle + `last_connected: Some` (`true`), `pairing_open: true` (`false`), `connected_peer: Some` (`false`), `last_connected: None` (`false`), `NotPlugged` (`false`).

- [ ] **Step 2: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p receiver supervisor::tests`
Expected: FAIL.

- [ ] **Step 3: Implement `apps/receiver/src/runtime.rs`, `apps/receiver/src/supervisor.rs`, dan sambungkan mode CLI di `apps/receiver/src/main.rs`**
  - Di `runtime.rs`: kirim `PairingManager::pairing_remaining_secs(now)` — bila method belum ada di `bt-core`, hitung dari `Instant` di `runtime.rs` ketika `StartPairing` (`60 s`) dijalankan dan reset saat `CancelPairing` / `LinkKeyNotification` / `pairing.is_pairing_open() == false`, **tanpa menyentuh `crates/bt-core/`**.
  - Saat `ForgetDevice(bd_addr)` diterima saat dongle tidak tercolok, `DongleSupervisor` memanggil `forget_device_offline(bd_addr)` dan mem-push `UiSnapshot` baru.
  - Pastikan `apps/receiver/src/main.rs` tetap mendukung seluruh perintah CLI (`pair`, `cancel`, `connect`, `forget [BD_ADDR]`, `wav <path|stop>`, `audio <on|off>`, `status`, `help`, `quit`) dan seluruh 19 unit test eksisting tetap lulus!

- [ ] **Step 4: Run tests & clippy to verify GREEN, then commit**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p receiver && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo clippy -p receiver --all-targets -- -D warnings`
Expected: PASS.

```bash
git add apps/receiver/src/runtime.rs apps/receiver/src/supervisor.rs apps/receiver/src/main.rs
git commit -m "feat(receiver): extract Bluetooth runtime session and sans-IO hotplug supervisor"
```

---

### Task 4: `apps/receiver` — LaunchAgent Manager (`launch_agent.rs`), Menu Bar UI (`tray.rs`), & Dual-Mode `main.rs`

**Files:**
- Modify: `apps/receiver/Cargo.toml`
- Modify: `REFERENCES.md`
- Create: `apps/receiver/src/launch_agent.rs`
- Create: `apps/receiver/src/tray.rs`
- Modify: `apps/receiver/src/main.rs`

**Interfaces:**
- Consumes: `crate::supervisor::{DongleStatus, DongleSupervisor, StoredDeviceSummary, SupervisorCommand, UiSnapshot}`, `winit` `0.30.13`, `tray-icon` `0.29.0` (termasuk `tray_icon::menu::*`).
- Produces (in `apps/receiver/src/launch_agent.rs`):
  - `pub const LAUNCH_AGENT_LABEL: &str = "local.syahril.bt-audio-receiver";`
  - `pub const APP_BUNDLE_NAME: &str = "Syahril Mac Receiver.app";`
  - `pub const APP_EXECUTABLE_NAME: &str = "syahril-mac-receiver";`
  - `pub fn default_plist_path() -> Result<PathBuf, String>` *(`~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist`)*
  - `pub fn default_app_executable_path() -> Result<PathBuf, String>` *(`~/Applications/Syahril Mac Receiver.app/Contents/MacOS/syahril-mac-receiver`)*
  - `pub fn default_log_path() -> Result<PathBuf, String>` *(`~/Library/Logs/local.syahril.bt-audio-receiver.log`)*
  - `pub fn render_launch_agent_plist(executable: &Path, log_path: &Path) -> String` *(XML plist valid dengan `<array><string>...</string></array>`, escape `& < > " '`, `RunAtLoad = true`, `KeepAlive = false`, `StandardOutPath` & `StandardErrorPath` ke `log_path`)*
  - `pub struct LaunchAgentManager`: `new(plist_path: PathBuf)`, `is_installed(&self) -> bool`, `install(&self, executable: &Path, log_path: &Path) -> Result<(), String>` *(tulis atomik via temp file + rename)*, `uninstall(&self) -> Result<(), String>` *(hapus aman, `NotFound` dianggap sukses)*.
- Produces (in `apps/receiver/src/tray.rs`):
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum TrayIconState { Unplugged, Ready, Active }`
  - `pub fn icon_state_for(snapshot: &UiSnapshot) -> TrayIconState`
  - `pub fn render_template_icon_rgba(state: TrayIconState) -> (Vec<u8>, u32, u32)` *(22×22 RGBA = `1_936` byte; hitam `(0,0,0,alpha)` untuk macOS template icon — siluet headphone/gelombang sederhana yang berbeda jelas antar `Unplugged`, `Ready`, dan `Active`, pure Rust tanpa crate gambar)*
  - `pub fn format_status_label(snapshot: &UiSnapshot) -> String` *(mis. `Status: Dongle tidak tercolok`, `Status: Menunggu dongle stabil...`, `Status: Siap — Terkunci`, `Status: Terhubung — Redmi Note 14 (Memutar)`, dll.)*
  - `pub fn format_pairing_label(remaining_secs: Option<u64>) -> String` *(`Buka Mode Pairing (60 dtk)` atau `Batalkan Mode Pairing (42 dtk)`)*
  - `pub fn run_menubar(wav_path: Option<PathBuf>, audio_enabled: bool) -> Result<(), String>`
- Changes in `apps/receiver/src/main.rs`:
  - `CliArgs` menambah `cli_mode: bool` (flag `--cli`).
  - Default (tanpa `--cli`): inisialisasi logging ke file `~/Library/Logs/local.syahril.bt-audio-receiver.log` (append, fallback stderr jika gagal) lalu jalankan `tray::run_menubar(args.wav_path, !args.no_audio)`.
  - Dengan `--cli`: inisialisasi logging stdout/stderr seperti M1–M4 lalu jalankan mode terminal interaktif melalui `DongleSupervisor` / `run_dongle_session`.

- [ ] **Step 1: Tambahkan `winit = "0.30.13"` dan `tray-icon = "0.29.0"` di `apps/receiver/Cargo.toml` serta catat keduanya di `REFERENCES.md`**
  - Pastikan `crates/bt-audio`, `crates/bt-core`, `crates/bt-store`, `crates/bt-usb` tidak menarik `winit`/`tray-icon`.

- [ ] **Step 2: Write failing unit tests**
  - `apps/receiver/src/launch_agent.rs`:
    - `launch_agent_plist_is_valid_xml_handles_spaces_and_installs_uninstalls_atomically` *(Review Focus #4)*: render plist dengan path berspasi (`/Users/Test User/Applications/Syahril Mac Receiver.app/Contents/MacOS/syahril-mac-receiver`) dan karakter `&`, install ke tempdir, jalankan `plutil -lint` (exit 0), assert `is_installed() == true`, uninstall → `is_installed() == false`, uninstall kedua tetap `Ok(())`.
  - `apps/receiver/src/tray.rs`:
    - `template_icon_rgba_dimensions_and_non_empty_alpha_for_all_states`: untuk `Unplugged`, `Ready`, `Active`, assert `(w, h) == (22, 22)`, `rgba.len() == 22 * 22 * 4`, ada piksel `alpha > 0`, dan ketiga state menghasilkan byte buffer yang berbeda.
    - `status_and_pairing_labels_match_indonesian_ui_states` *(Review Focus #3)*: uji seluruh varian `DongleStatus`, terhubung tanpa nama vs bernama, `avdtp_streaming = true`, dan `format_pairing_label(None)` / `format_pairing_label(Some(42))`.
  - `apps/receiver/src/main.rs`:
    - `parse_args_supports_cli_flag_alongside_wav_and_no_audio`: uji `--cli`, `--cli --wav foo.wav --no-audio`, default tanpa flag (`cli_mode == false`), dan tolak `--cli=1`.

- [ ] **Step 3: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p receiver launch_agent::tests tray::tests parse_args_supports_cli`
Expected: FAIL.

- [ ] **Step 4: Implement `apps/receiver/src/launch_agent.rs`, `apps/receiver/src/tray.rs`, dan perbarui `apps/receiver/src/main.rs`**
  - Di `tray.rs`:
    - Build `EventLoop::<TrayUserEvent>::with_user_event()` dengan `EventLoopBuilderExtMacOS`:
      - `.with_activation_policy(ActivationPolicy::Accessory)`
      - `.with_default_menu(false)`
      - `.with_activate_ignoring_other_apps(false)`
    - Gunakan `ApplicationHandler` (`winit 0.30.13`): buat `TrayIcon` (`with_icon_as_template(true)`) di `new_events(StartCause::Init)` (bukan sebelum `run_app`), forward `MenuEvent::set_event_handler` ke `EventLoopProxy<TrayUserEvent>`.
    - Struktur menu minimal (`DESAIN.md` §5.8):
      - `Status: ...` (disabled info item)
      - Separator
      - `Sambungkan Sekarang` (enabled hanya saat `snapshot.can_connect_now`)
      - `Buka Mode Pairing (60 dtk)` / `Batalkan Mode Pairing (XX dtk)` (enabled saat `DongleStatus::Ready` dan belum ada peer aktif, atau saat pairing sedang terbuka)
      - Submenu `Hapus Perangkat Tersimpan` (berisi daftar `known_devices` atau `(Kosong)` disabled)
      - CheckMenuItem `Jalankan saat Login` (toggle `LaunchAgentManager::install` / `uninstall`)
      - Separator
      - `Keluar` (kirim `SupervisorCommand::Shutdown`, tunggu `supervisor.shutdown()`, lalu `event_loop.exit()`).
    - Saat `Jalankan saat Login` diklik: bila executable `~/Applications/Syahril Mac Receiver.app/Contents/MacOS/syahril-mac-receiver` belum ada, tetap fallback ke `std::env::current_exe()` atau tampilkan peringatan di log dan jangan centang jika gagal.

- [ ] **Step 5: Run tests & clippy to verify GREEN, then commit**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p receiver && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo clippy -p receiver --all-targets -- -D warnings`
Expected: PASS.

```bash
git add apps/receiver/Cargo.toml REFERENCES.md apps/receiver/src/launch_agent.rs apps/receiver/src/tray.rs apps/receiver/src/main.rs Cargo.lock
git commit -m "feat(receiver): add macOS menu bar UI (winit + tray-icon), LaunchAgent toggle, and dual-mode CLI"
```

---

### Task 5: macOS `.app` Packaging Script, Documentation Update, & Live Hardware Verification

**Files:**
- Create: `scripts/package-macos-app.sh`
- Modify: `contrib/README.md`
- Modify: `HANDOFF.md`
- Modify: `RISET.md`

**Interfaces:**
- Consumes: binary release `$HOME/Library/Caches/bt-audio-receiver-target/release/receiver`.
- Produces: bundle `$HOME/Applications/Syahril Mac Receiver.app` (`CFBundleIdentifier = local.syahril.bt-audio-receiver`, `LSUIElement = true`, *ad-hoc signed* tanpa `sudo`).

- [ ] **Step 1: Write `scripts/package-macos-app.sh` (`chmod +x`)**
  - Tanpa `sudo`. Menggunakan `set -euo pipefail`.
  - Membangun `cargo build --release -p receiver` dengan `PATH="$HOME/.cargo/bin:$PATH"` dan `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target"`.
  - Merakit `$HOME/Applications/Syahril Mac Receiver.app/Contents/{MacOS/syahril-mac-receiver,Info.plist}` (hapus file `._*` bila ada; salin binary dengan mode `0755`).
  - `Info.plist`: `CFBundleIdentifier = local.syahril.bt-audio-receiver`, `CFBundleName = Syahril Mac Receiver`, `CFBundleDisplayName = Syahril Mac Receiver`, `CFBundleExecutable = syahril-mac-receiver`, `CFBundlePackageType = APPL`, `CFBundleShortVersionString = 0.1.0`, `CFBundleVersion = 1`, `LSUIElement = true`, `NSHighResolutionCapable = true`, `LSMinimumSystemVersion = 12.0`.
  - Validasi: `plutil -lint "$INFO_PLIST"`, ad-hoc sign `codesign --force --deep --sign - "$APP_DIR"`, verifikasi `codesign --verify --verbose=2 "$APP_DIR"`.

- [ ] **Step 2: Perbarui `contrib/README.md`, `HANDOFF.md`, dan `RISET.md`**
  - `contrib/README.md`: ubah status dari `[belum terverifikasi]` menjadi **Terverifikasi di macOS 26.7.3 (28 Des 2026)** dengan bukti `"bDeviceClass" = 254`, log `bluetoothd` melewati `0a12:0001`, dan `hci-probe`/M4 lulus.
  - `HANDOFF.md` & `RISET.md`: catat progres selesai M1–M5, temuan akar masalah `bm3_usb` (`0xE0/0xEF/0xFF`) + `CSR8510HideFromBT.kext`, serta fakta M3 (fallback AVDTP Initiator `2_000 ms` wajib di Redmi Note 14) dan M4 (`pmset -g assertions` bersih pasca `SuspendedWarm` 3 dtk).

- [ ] **Step 3: Verifikasi script packaging, full workspace tests, & clippy**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH" && \
export CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" && \
bash -n scripts/package-macos-app.sh && \
./scripts/package-macos-app.sh && \
cargo test --workspace && \
cargo clippy --workspace --all-targets -- -D warnings
```
Expected: `plutil -lint` OK, `codesign --verify` valid, `$HOME/Applications/Syahril Mac Receiver.app` ada, semua unit test workspace lulus, clippy bersih.

- [ ] **Step 4: Commit**

```bash
git add scripts/package-macos-app.sh contrib/README.md HANDOFF.md RISET.md
git commit -m "chore(macos): add ad-hoc .app packaging script and update docs for M5"
```

- [ ] **Step 5: Live Hardware Verification (setelah Final Whole-Branch Review `pro` & fix wave)**
  1. Jalankan `open "$HOME/Applications/Syahril Mac Receiver.app"` → konfirmasi tidak ada ikon Dock, ikon menu bar muncul, dan log di `~/Library/Logs/local.syahril.bt-audio-receiver.log` menunjukkan auto-reconnect ke Redmi Note 14 (`AA:BB:CC:DD:EE:FF`).
  2. Putar audio dari Redmi Note 14 → konfirmasi di log bahwa **cold-start trim** langsung menjaga `jitter_fill_ms` awal di sekitar `~60 ms` tanpa `drift_ppm` windup `> 1000 ppm` atau overshoot turun ke `44 ms`.
  3. Uji hotplug: cabut dongle CSR8510 → menu beralih ke `Dongle tidak tercolok`, tidak hang/zombie; colok kembali → stack otomatis pulih & auto-reconnect.
  4. Uji menu `Buka Mode Pairing (60 dtk)` → `Batalkan Mode Pairing`, toggle `Jalankan saat Login` (verifikasi file `~/Library/LaunchAgents/local.syahril.bt-audio-receiver.plist` valid dengan `plutil -lint`), lalu `Keluar` bersih & pastikan BT internal Intel tetap `State: On` (`bluetoothExternalDongleFailed %00`).
