# M4: Real-Time Audio Playback, Adaptive Jitter Buffer & CoreAudio Output Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Menambahkan pipeline playback audio real-time pada `crates/bt-audio` (SPSC lock-free ring buffer `ringbuf`, adaptive jitter buffer 60–100 ms + PI clock-drift controller ±0.5%, 4-tap cubic Hermite stereo resampler, dan output CoreAudio `cpal` yang mengikuti perubahan output default macOS) lalu menyambungkannya ke `apps/receiver` agar audio A2DP dari Redmi Note 14 terdengar real-time bersamaan dengan audio Mac dengan target latensi `< ~200 ms`, tahan `Suspend`/`Resume`, cabut-colok output, dan bebas drift/klik pada sesi panjang.

**Architecture:** `crates/bt-core` tidak disentuh (tetap pure sans-IO `thiserror`-only). Seluruh DSP (`jitter.rs`, `resampler.rs`, `engine.rs`) di `crates/bt-audio` dibangun sans-IO dan 100% unit-testable tanpa hardware, dengan callback audio real-time dan `error_callback` 100% bebas alokasi heap dan bebas lock mutex. `output.rs` membungkus `cpal 0.18.2` di balik trait `OutputBackend` (memanfaatkan `IOType::DefaultOutput` AudioUnit + `DefaultOutputMonitor` bawaan `cpal 0.18.2` yang sudah memasang `AudioObjectPropertyListener` pada `kAudioHardwarePropertyDefaultOutputDevice` tanpa perlu crate FFI CoreAudio tambahan) serta memakai strategi hybrid idle-close 3 detik pada `AVDTP_SUSPEND` agar transisi notifikasi/scroll instan sementara idle panjang tetap melepas assertion sleep `coreaudiod`. `apps/receiver` memisahkan `MediaPipeline` ke `apps/receiver/src/media.rs` untuk menggabungkan decoder SBC, playback live default (bisa dimatikan via `--no-audio` / `audio off`), dan rekaman WAV opsional dari M3.

**Tech Stack:** Rust `1.101.0` (edition 2021), workspace crates (`bt-core`, `bt-store`, `bt-usb`, `bt-audio`, `receiver`), **2 dependency eksternal baru hanya di `crates/bt-audio`:**
1. `cpal = "0.18.2"` (`Apache-2.0`) — playback CoreAudio ke output default Mac, sudah membawa `IOType::DefaultOutput` + `kAudioHardwarePropertyDefaultOutputDevice` (`ErrorKind::DeviceChanged` / `DeviceNotAvailable` / `Xrun`), sehingga tidak butuh `coreaudio-sys`.
2. `ringbuf = "0.6.1"` (`MIT OR Apache-2.0`) — lock-free SPSC ring buffer (`HeapRb<StereoFrame>`) antara thread decode Bluetooth dan callback audio real-time CoreAudio.
*(Resampler 4-tap cubic Hermite ditulis pure Rust ~90 baris tanpa crate tambahan — zero allocation, continuous ratio ±0.5%, latensi hanya 2 frame.)*

**Spec:** `DESAIN.md` (§2, §5.7, §6 M4, §8), `HANDOFF.md`, `REFERENCES.md`, serta fakta hardware terverifikasi M3 (`44.1 kHz` / `48 kHz` SBC dari Redmi Note 14, `Built-in Output` Mac `44100 Hz 2ch`, dan perilaku `cpal 0.18.2` CoreAudio `DefaultOutputMonitor`).

---

## Global Constraints

- Host: ThinkPad T480 hackintosh macOS 26.7.3 x86_64; Rust 1.101.0 di `~/.cargo/bin` (`export PATH="$HOME/.cargo/bin:$PATH"` per sesi); tanpa `sudo`.
- Build di APFS: selalu jalankan cargo dengan `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target"`.
- `hci-probe/` dan `crates/bt-core/` tidak disentuh. Lisensi `MIT OR Apache-2.0`; aturan *clean-room*.
- **2 dependency eksternal baru (menunggu ACC Syahril sebelum implementasi):** `cpal = "0.18.2"` (`Apache-2.0`) dan `ringbuf = "0.6.1"` (`MIT OR Apache-2.0`), hanya di `crates/bt-audio/Cargo.toml` (catat di `REFERENCES.md`).
- **Aturan real-time callback (`DESAIN.md` §5.7):** callback render audio `cpal` dan `error_callback` dilarang melakukan alokasi heap (`Vec`, `String`, `mpsc::Sender::send`), lock mutex, atau I/O. Semua komunikasi ke/dari RT thread hanya lewat SPSC `ringbuf` dan `Atomic*`.
- **Anti-Goal pencampuran audio Mac (`DESAIN.md` §2):** selalu buka stream `cpal` memakai `default_output_config()` asli device output Mac (sample rate & channel native-nya) agar tidak memaksa perubahan hardware sample rate yang memutus/mengganggu audio aplikasi Mac lain; biarkan `HermiteResampler` mengonversi sample rate sumber SBC (`44.1`/`48 kHz`) ke rate output native Mac.
- **Jangan sentuh Bluetooth internal Mac** dan jangan ubah 3 file trailing-newline pre-existing (`.gitignore`, `LICENSE-MIT`, `docs/superpowers/plans/2026-12-27-m2-l2cap-sdp.md`).

---

## Review Focus

1. **Clock drift & stabilitas sesi panjang (30+ menit tanpa klik atau latensi molor):** mismatch kristal ±250 ppm antara HP dan Mac harus dikompensasi PI controller dalam rentang `±0.5%` sehingga isi buffer tetap terpusat dekat `target_ms` dengan `0` underrun dan `0` overrun skip selama simulasi 30+ menit (`44.1 → 48 kHz`). *(Dites di **Task 1** & **Task 3**.)*
2. **Burst jitter, pemulihan underrun tanpa klik, dan batas keras latensi:** saat underrun terjadi, fade-out halus ke `0.0` (tanpa DC-step click), `target_ms` naik bertahap (`60 → 75 → 90 → 100 ms`), kembali ke `Buffering` lalu fade-in 5 ms setelah prefill, dan perlahan turun kembali ke `60 ms` setelah playback bersih; saat burst ekstrem melampaui `250 ms`, skip kelebihan frame ke `target_ms` dengan de-click dan catat `overrun_skips` agar latensi tidak pernah macet tinggi. *(Dites di **Task 1** & **Task 3**.)*
3. **Konversi sample rate / channel & `Reconfigure` di tengah stream (`44.1 ↔ 48 kHz`, Mono ↔ Stereo, output 1/2/>2 channel):** sumber mono di-upmix ke stereo `[s, s]`; resampler menjaga frekuensi dominan akurat untuk `44.1→48`, `48→44.1`, dan `44.1→96 kHz` tanpa NaN; output 1ch melakukan downmix `(L+R)*0.5`, output >2ch menulis stereo ke ch 0..1 dan `0.0` ke kanal sisa tanpa panic meski panjang slice tak habis dibagi channel; perubahan `AudioFormat` mid-stream membangun ulang sesi playback bersih. *(Dites di **Task 2**, **Task 3**, & **Task 4**.)*
4. **Hot-swap output default macOS (`DeviceChanged`, `DeviceNotAvailable`, `StreamInvalidated`) & `Xrun` tanpa memutus Bluetooth:** `error_callback` 100% lock-free & alloc-free (atomic flags); `DeviceChanged` membangun ulang stream di output default baru tanpa menyentuh ACL/AVDTP; `DeviceNotAvailable` menjatuhkan stream rusak dan retry periodik (`500 ms`) di `tick()` sampai output default kembali. *(Dites di **Task 4**.)*
5. **Siklus hidup `AVDTP_SUSPEND` / `RESUME` / `CLOSE` / Disconnect / Quit & pelepasan assertion sleep:** epoch-tagged `StereoFrame` menjamin flush bebas race walau `Suspend → Start` terjadi dalam < 1 ms sebelum callback RT sempat jalan; `Suspend` mereset `SbcStreamDecoder`, fade-out halus, menahan stream `cpal` tetap hangat selama `3_000 ms` (`SuspendedWarm`) untuk resume instan, lalu menutup stream setelah idle timeout agar `coreaudiod` melepas sleep assertion; `Close`/disconnect/`quit`/USB-disconnect langsung menutup stream `cpal` tanpa menunggu. *(Dites di **Task 3**, **Task 4**, & **Task 5**.)*

---

## File Structure (M4)

- Modify `crates/bt-audio/Cargo.toml` — tambahkan `cpal = "0.18.2"` dan `ringbuf = "0.6.1"`.
- Modify `REFERENCES.md` — dokumentasikan `cpal` (`0.18.2`, `Apache-2.0`) dan `ringbuf` (`0.6.1`, `MIT OR Apache-2.0`).
- Create `crates/bt-audio/src/jitter.rs` — `JitterConfig`, `JitterMode`, `JitterUpdate`, `JitterSnapshot`, `JitterController` (sans-IO).
- Create `crates/bt-audio/src/resampler.rs` — `HermiteResampler` (4-tap Catmull-Rom/cubic Hermite stereo, sans-IO, zero-alloc).
- Create `crates/bt-audio/src/engine.rs` — `StereoFrame`, `PlaybackConfig`, `PlaybackMetrics`, `PlaybackProducer`, `PlaybackCore`, `create_playback_pair` (SPSC lock-free + de-click ramp + epoch flush).
- Create `crates/bt-audio/src/output.rs` — `AudioOutputConfig`, `OutputStreamState`, `AudioPlayerStats`, `AudioOutputError`, `OutputControlFlags`, `OutputBackend`, `CpalOutputBackend`, `AudioPlayerWithBackend`, `pub type AudioPlayer = AudioPlayerWithBackend<CpalOutputBackend>`.
- Modify `crates/bt-audio/src/lib.rs` — ekspor `pub mod engine; pub mod jitter; pub mod output; pub mod resampler;` dan re-export tipe utama.
- Create `apps/receiver/src/media.rs` — `MediaPipeline` (gabungan `SbcStreamDecoder` + `WavWriter` opsional + `AudioPlayer` default-on dengan toggle `--no-audio` / `audio on|off`).
- Modify `apps/receiver/src/main.rs` — gunakan `media::MediaPipeline`, tambah `--no-audio`, perintah CLI `audio on` / `audio off`, turunkan `RX_POLL_TIMEOUT` ke `100 ms`, tampilkan metrik audio di `status`, dan panggil `media.tick(now)` pada event loop.

---

### Task 1: `bt-audio::jitter` — Dependencies (`cpal`, `ringbuf`), `REFERENCES.md`, & Adaptive Jitter + PI Clock-Drift Controller

**Files:**
- Modify: `crates/bt-audio/Cargo.toml`
- Modify: `REFERENCES.md`
- Create: `crates/bt-audio/src/jitter.rs`
- Modify: `crates/bt-audio/src/lib.rs`

**Interfaces:**
- Consumes: standard library saja (sans-IO).
- Produces:
  - `#[derive(Clone, Copy, Debug, PartialEq)] pub struct JitterConfig` dengan field & `Default`:
    - `initial_target_ms: 60.0`
    - `min_target_ms: 60.0`
    - `max_target_ms: 100.0`
    - `prefill_ratio: 0.85`
    - `underrun_step_ms: 15.0`
    - `relax_interval_ms: 30_000.0`
    - `relax_step_ms: 5.0`
    - `hard_max_fill_ms: 250.0`
    - `ema_tau_sec: 0.5`
    - `kp: 0.00004`
    - `ki: 0.000003`
    - `max_integral: 0.003`
    - `max_rate_delta: 0.005`
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum JitterMode { Buffering, Playing }`
  - `#[derive(Clone, Copy, Debug, PartialEq)] pub struct JitterUpdate { pub mode: JitterMode, pub rate_factor: f64, pub skip_frames: usize }`
  - `#[derive(Clone, Copy, Debug, PartialEq)] pub struct JitterSnapshot { pub mode: JitterMode, pub target_ms: f64, pub fill_ms: f64, pub fill_ema_ms: f64, pub rate_factor: f64, pub underruns: u64, pub overrun_skips: u64 }`
  - `pub struct JitterController`:
    - `pub fn new(src_rate: u32, config: JitterConfig) -> Self`
    - `pub fn reset(&mut self)` *(kembali ke `Buffering`, `target_ms = initial_target_ms`, reset EMA/integral/relax timer/`rate_factor = 1.0`, mempertahankan atau mereset counter `underruns`/`overrun_skips` — reset counter hanya saat konstruksi; `reset()` membersihkan state transient per sesi/flush)*
    - `pub fn update(&mut self, buffered_frames: usize, dt_sec: f64) -> JitterUpdate`
    - `pub fn on_underrun(&mut self)`
    - `pub fn snapshot(&self, buffered_frames: usize) -> JitterSnapshot`
    - `pub fn mode(&self) -> JitterMode`
    - `pub fn target_ms(&self) -> f64`
    - `pub fn rate_factor(&self) -> f64`

- [ ] **Step 1: Tambahkan dependency `cpal = "0.18.2"` dan `ringbuf = "0.6.1"` di `crates/bt-audio/Cargo.toml` serta catat keduanya di `REFERENCES.md`**
  - `crates/bt-audio/Cargo.toml` → tambahkan di `[dependencies]`:
    - `cpal = "0.18.2"`
    - `ringbuf = "0.6.1"`
  - `REFERENCES.md` → perbarui baris `cpal` (`0.18.2`, `Apache-2.0`, aktif di `crates/bt-audio`) dan tambahkan baris `ringbuf` (`0.6.1`, `https://github.com/agerasev/ringbuf`, `MIT OR Apache-2.0`, lock-free SPSC ring buffer di `crates/bt-audio`).

- [ ] **Step 2: Write failing unit tests in `crates/bt-audio/src/jitter.rs`**
  - `buffering_transitions_to_playing_at_prefill_threshold`: dengan `src_rate = 44_100` dan `target_ms = 60.0` (`prefill_ratio = 0.85` → `51.0 ms` = `2_249.1` frame), `update(2_000, 0.01)` tetap `Buffering` dengan `rate_factor == 1.0` dan `skip_frames == 0`; `update(2_300, 0.01)` berpindah ke `Playing`.
  - `underrun_ramps_target_to_100ms_and_clean_playback_relaxes_to_60ms` *(Review Focus #2)*: panggil `on_underrun()` 4 kali → `mode() == Buffering`, `target_ms()` naik `60 → 75 → 90 → 100 → 100` (clamp di `max_target_ms`), `underruns == 4`; setelah kembali `Playing` dan `update` pada `target_ms` selama `8 * 30_000 ms`, `target_ms()` turun bertahap 5 ms per interval dan clamp di `60.0`.
  - `pi_controller_tracks_positive_and_negative_250ppm_drift_over_30_minutes` *(Review Focus #1)*: simulasikan loop `dt = 0.01 s` selama `1_800 s` (30 menit) dengan mismatch laju masuk `+250 ppm` dan kasus terpisah `-250 ppm` (`buffered += (src_rate * (1 ± 250e-6) - src_rate * rate_factor) * dt`); assert `rate_factor` konvergen mendekati `1 ± 250e-6` (error `< 50 ppm`), `fill_ms` tetap dalam `[35.0, 85.0]` ms, `underruns == 0`, dan `overrun_skips == 0`.
  - `extreme_overfill_requests_skip_frames_down_to_target_and_clamps_rate_factor` *(Review Focus #2)*: `update` dengan `fill_ms = 300.0` (`> hard_max_fill_ms 250.0`) mengembalikan `skip_frames` tepat sebesar kelebihan di atas `target_ms`, menambah `overrun_skips`, mereset `fill_ema_ms` ke `target_ms`, dan menjaga `rate_factor` selalu dalam `[1.0 - max_rate_delta, 1.0 + max_rate_delta]`.

- [ ] **Step 3: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio jitter::tests`
Expected: FAIL (modul `jitter` belum ada / belum diekspor).

- [ ] **Step 4: Implement `crates/bt-audio/src/jitter.rs` dan ekspor di `crates/bt-audio/src/lib.rs`**
  - Hitung `fill_ms = buffered_frames as f64 * 1000.0 / src_rate.max(1) as f64`.
  - EMA: `alpha = 1.0 - (-dt_sec.max(0.0) / config.ema_tau_sec.max(1e-3)).exp()`, `fill_ema_ms += alpha * (fill_ms - fill_ema_ms)`.
  - Saat `Buffering`: tetap `rate_factor = 1.0`, `skip_frames = 0`; pindah ke `Playing` saat `fill_ms >= target_ms * prefill_ratio` (dan inisialisasi `fill_ema_ms = fill_ms`).
  - Saat `Playing`:
    - Jika `fill_ms > hard_max_fill_ms`: hitung `target_frames = (target_ms * src_rate / 1000.0).round() as usize`, `skip_frames = buffered_frames.saturating_sub(target_frames)`, `overrun_skips += skip_frames as u64`, reset `fill_ema_ms = target_ms`, `integral = 0.0`, `clean_ms = 0.0`.
    - Error: `err_ms = fill_ema_ms - target_ms` (positif → buffer penuh → baca sedikit lebih cepat → `rate_factor > 1.0`).
    - Integral PI dengan anti-windup clamp `[-max_integral, +max_integral]`: `integral = (integral + config.ki * err_ms * dt_sec).clamp(...)`.
    - `rate_factor = 1.0 + (config.kp * err_ms + integral).clamp(-config.max_rate_delta, config.max_rate_delta)`.
    - Relax: tambah `clean_ms += dt_sec * 1000.0`; tiap `clean_ms >= relax_interval_ms`, kurangi `target_ms = (target_ms - relax_step_ms).max(min_target_ms)` dan reset `clean_ms = 0.0`.
  - `on_underrun()`: `underruns += 1`, `target_ms = (target_ms + underrun_step_ms).min(max_target_ms)`, `mode = Buffering`, `integral = 0.0`, `rate_factor = 1.0`, `clean_ms = 0.0`.
  - Pastikan guard `src_rate == 0` / `dt_sec <= 0.0` tidak menghasilkan `NaN` atau `Inf`.

- [ ] **Step 5: Run tests to verify GREEN & commit**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio jitter::tests`
Expected: PASS (4/4).

```bash
git add crates/bt-audio/Cargo.toml REFERENCES.md crates/bt-audio/src/jitter.rs crates/bt-audio/src/lib.rs Cargo.lock
git commit -m "feat(bt-audio): add cpal/ringbuf deps and sans-IO adaptive jitter PI controller"
```

---

### Task 2: `bt-audio::resampler` — Pure Sans-IO 4-Tap Cubic Hermite Stereo Resampler

**Files:**
- Create: `crates/bt-audio/src/resampler.rs`
- Modify: `crates/bt-audio/src/lib.rs`

**Interfaces:**
- Consumes: standard library saja (zero heap allocation, sans-IO).
- Produces:
  - `pub struct HermiteResampler`:
    - `pub fn new() -> Self` *(plus `Default`)*
    - `pub fn reset(&mut self)`
    - `pub fn is_primed(&self) -> bool`
    - `pub fn next_frame<F: FnMut() -> Option<[f32; 2]>>(&mut self, ratio: f64, mut pop_input: F) -> Option<[f32; 2]>`

- [ ] **Step 1: Write failing unit tests in `crates/bt-audio/src/resampler.rs`**
  - `unity_ratio_passes_samples_through_exactly`: dorong sinyal ramp/linear stereo pada `ratio = 1.0`; setelah priming, setiap output frame sama persis (`abs diff < 1e-6`) dengan input frame berurutan (mengingat priming `[x0, x0, x1, x2]` sehingga output pertama berada di `x0`).
  - `resamples_44100_to_48000_48000_to_44100_and_44100_to_96000_preserving_tone` *(Review Focus #3)*: untuk tiga rasio `(44_100, 48_000)`, `(48_000, 44_100)`, `(44_100, 96_000)`, generate sinus stereo `L=440 Hz`, `R=1000 Hz`, resample `~0.1 s`, assert puncak DFT kanal L ada di `440 Hz` dan kanal R di `1000 Hz` (selisih bin `<= 1`), tidak ada `NaN`/`Inf`, dan galat RMS terhadap sinus ideal `< 0.02`.
  - `continuous_rate_modulation_stays_smooth_and_finite`: modulasi `ratio` sinusoid `44100/48000 * (1.0 + 0.005 * sin(...))` di 4_800 output frame; assert semua nilai finite dan lonjakan antar-sample berturutan `< 0.2`.
  - `underflow_returns_none_and_recovers_after_reset`: saat `pop_input` mengembalikan `None` di tengah priming maupun di tengah advance `frac >= 1.0`, `next_frame` mengembalikan `None` tanpa panic dan menjaga `frac` tidak korup; setelah `reset()` dan input baru tersedia, `is_primed()` menjadi `true` dan output kembali valid.

- [ ] **Step 2: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio resampler::tests`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-audio/src/resampler.rs` dan ekspor di `crates/bt-audio/src/lib.rs`**
  - Simpan window 4 frame `[f32; 2]` (`history: [[f32; 2]; 4]`), `primed_count: u8` (`0..=3`), `frac: f64`.
  - Priming 3 frame input pertama: frame 0 mengisi `history[0]` dan `history[1]` (`[x0, x0, _, _]`), frame 1 mengisi `history[2]`, frame 2 mengisi `history[3]` → `is_primed() == true` (`frac = 0.0`).
  - Sebelum interpolasi, selama `frac >= 1.0`, pop 1 frame baru; bila `pop_input()` mengembalikan `None`, langsung return `None` tanpa menggeser `history` atau mengubah `frac`. Bila `Some(next)`, geser `[h1, h2, h3, next]` dan `frac -= 1.0`.
  - Formula Catmull-Rom / cubic Hermite per kanal (`y0..y3`, `t = frac as f32`):
    - `c0 = y1`
    - `c1 = 0.5 * (y2 - y0)`
    - `c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3`
    - `c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2)`
    - `out = ((c3 * t + c2) * t + c1) * t + c0`
  - Clamp `ratio`: jika `!ratio.is_finite()`, fallback `1.0`; lalu `ratio.clamp(0.05, 8.0)`. Setelah menghitung output, `frac += ratio`.

- [ ] **Step 4: Run tests to verify GREEN & commit**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio resampler::tests`
Expected: PASS (4/4).

```bash
git add crates/bt-audio/src/resampler.rs crates/bt-audio/src/lib.rs
git commit -m "feat(bt-audio): add zero-alloc 4-tap cubic Hermite stereo resampler"
```

---

### Task 3: `bt-audio::engine` — Lock-Free SPSC Playback Render Core, Epoch Flush & De-Click

**Files:**
- Create: `crates/bt-audio/src/engine.rs`
- Modify: `crates/bt-audio/src/lib.rs`

**Interfaces:**
- Consumes: `crate::jitter::*`, `crate::resampler::HermiteResampler`, `ringbuf::{HeapCons, HeapProd, HeapRb, traits::{Consumer, Observer, Producer, Split}}`.
- Produces:
  - `pub const RING_BUFFER_CAPACITY_FRAMES: usize = 24_000;`
  - `pub const FADE_DURATION_MS: f64 = 5.0;`
  - `#[derive(Clone, Copy, Debug, Default, PartialEq)] pub struct StereoFrame { pub left: f32, pub right: f32, pub epoch: u32 }`
  - `#[derive(Clone, Copy, Debug, PartialEq)] pub struct PlaybackConfig { pub src_rate: u32, pub dst_rate: u32, pub dst_channels: u16, pub jitter: JitterConfig }`
  - `#[derive(Clone, Copy, Debug, PartialEq)] pub struct PlaybackMetrics { pub mode: JitterMode, pub buffered_frames: usize, pub fill_ms: f64, pub target_ms: f64, pub rate_ppm: i32, pub underruns: u64, pub overrun_drops: u64, pub overrun_skips: u64, pub frames_pushed: u64, pub frames_rendered: u64 }`
  - `pub fn create_playback_pair(config: PlaybackConfig) -> (PlaybackProducer, PlaybackCore<HeapCons<StereoFrame>>)`
  - `pub struct PlaybackProducer`:
    - `pub fn push_interleaved_i16(&mut self, samples: &[i16], src_channels: u16) -> usize` *(upmix mono `[s, s]`, stereo `[l, r]`, >2ch ambil 2 kanal pertama; tag tiap frame dengan `epoch` aktif; overflow ditolak dan menambah `overrun_drops`)*
    - `pub fn set_playing(&self, playing: bool)`
    - `pub fn flush_and_suspend(&self)` *(set `playing = false` lalu increment `active_epoch` dengan `Ordering::Release` sehingga seluruh frame lama otomatis dibuang di RT consumer tanpa lock)*
    - `pub fn start_epoch(&self)` *(increment `active_epoch` lalu set `playing = true` dengan `Ordering::Release`)*
    - `pub fn metrics(&self) -> PlaybackMetrics`
  - `pub struct PlaybackCore<C: Consumer<Item = StereoFrame>>`:
    - `pub fn render_samples(&mut self, total_samples: usize, mut write: impl FnMut(usize, f32))`
    - `pub fn render_interleaved_f32(&mut self, out: &mut [f32])`

- [ ] **Step 1: Write failing unit tests in `crates/bt-audio/src/engine.rs`**
  - `end_to_end_stereo_and_mono_44100_to_48000_prefill_fade_in_and_playback` *(Review Focus #3)*: push 100 ms PCM16 stereo (dan uji kedua mono `[s, s]`), render callback `512` frame; sebelum prefill tercapai output `0.0`, sesudah prefill output ramp-in mulus dari `~0.0` menuju penuh dalam `~5 ms`, amplitudo L=R pada input mono.
  - `rapid_suspend_then_start_epoch_discards_stale_and_preserves_new_frames_without_click` *(Review Focus #5)*: push frame lama amplitudo `+0.8` di epoch 0 → panggil `flush_and_suspend()` → langsung `start_epoch()` (tanpa memanggil `render` di antaranya!) → push frame baru amplitudo `-0.5` → panggil `render_interleaved_f32`; assert tidak ada satu pun sample positif `+0.8` yang keluar, dan frame `-0.5` terputar mulus sesudah prefill dengan fade-in.
  - `underrun_fades_out_ramps_target_and_recovers_cleanly` *(Review Focus #2)*: mulai playing sampai stabil pada sinyal DC/sinus, lalu stop push sampai ring buffer kosong; assert output fade-out ke `0.0` tanpa lonjakan sample-ke-sample > `0.05` (de-click), `metrics().underruns >= 1`, `metrics().target_ms > 60.0`; lalu push audio lagi dan pastikan kembali `Playing`.
  - `overrun_drops_producer_excess_and_consumer_skips_extreme_backlog` *(Review Focus #2)*: (a) push > `RING_BUFFER_CAPACITY_FRAMES` (mis. `26_000` frame) → `overrun_drops == 2_000`; (b) push `300 ms` (`13_230` frame) di `44.1 kHz` saat `Playing` → `render_interleaved_f32` memotong kelebihan ke `target_ms` dan `metrics().overrun_skips > 0`.
  - `simulated_30_minute_250ppm_drift_runs_zero_underruns_and_bounded_fill` *(Review Focus #1)*: gunakan `create_playback_pair` untuk `44_100 → 48_000 Hz`, jalankan loop chunk `512` frame output selama simulasi `1_800 s` (30 menit) dengan laju input `+250 ppm` (dan cek singkat `-250 ppm`); assert `underruns == 0`, `overrun_drops == 0`, `overrun_skips == 0`, dan `fill_ms` akhir berada di `[35.0, 90.0]`.
  - `output_channel_mapping_supports_mono_stereo_quad_and_unaligned_tail` *(Review Focus #3)*: uji `dst_channels = 1` (downmix `(L+R)*0.5`), `2` (stereo), `4` (stereo di ch `0..1`, `0.0` di ch `2..3`), dan panjang slice `out.len() = 11` (tak habis dibagi `4`) → tidak panic, sisa ekor terisi `0.0`.

- [ ] **Step 2: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio engine::tests`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-audio/src/engine.rs` dan ekspor di `crates/bt-audio/src/lib.rs`**
  - Shared lock-free state `Arc<SharedPlaybackState>` berisi `AtomicBool` (`playing`), `AtomicU32` (`active_epoch`, `mode`), `AtomicUsize` (`buffered_frames`), `AtomicU64` (`underruns`, `overrun_drops`, `overrun_skips`, `frames_pushed`, `frames_rendered`, `target_ms_bits` via `f64::to_bits`), `AtomicI32` (`rate_ppm`).
  - Di `PlaybackCore::render_samples`:
    - **Tanpa alokasi heap, tanpa lock mutex, tanpa I/O.**
    - Saat awal callback: cek `active_epoch` vs `seen_epoch`; bila berubah, buang seluruh item ring buffer dengan `epoch != active_epoch` (tanpa menyentuh item epoch baru!), reset `resampler` & `jitter`, simpan `seen_epoch = active_epoch`, set fade target ke `0.0` (atau fade-out dari `last_output` bila sebelumnya berbunyi).
    - Jika `!playing`: fade-out ke `0.0` lalu isi sisa dengan `0.0`.
    - Hitung `dt_sec = dst_frames as f64 / dst_rate.max(1) as f64`, panggil `jitter.update(usable_frames, dt_sec)`.
    - Bila `skip_frames > 0`: skip sejumlah frame lama dengan fade-out/fade-in 5 ms agar tidak ada klik, reset `resampler`.
    - Saat `Buffering`: output fade-out ke `0.0` / hening.
    - Saat `Playing`: untuk tiap output frame, panggil `resampler.next_frame(base_ratio * rate_factor, || pop_epoch_frame(...))`. Bila `None` → panggil `jitter.on_underrun()`, mulai fade-out dari `last_output` ke `0.0`, dan lanjut isi hening.
    - Terapkan gain ramp linear `fade_step = 1.0 / (dst_rate * FADE_DURATION_MS / 1000.0).max(1.0)` menuju `1.0` saat playing atau `0.0` saat mute/underrun/suspend.
    - Petakan `[left, right]` ke `dst_channels` (1 → `0.5*(l+r)`, 2 → `[l, r]`, >2 → `[l, r, 0.0, ...]`) dan nol-kan sisa sample bila `total_samples % dst_channels != 0`.
    - Di akhir callback, tulis metrik terbaru ke `SharedPlaybackState` dengan `Ordering::Relaxed`.

- [ ] **Step 4: Run tests to verify GREEN & commit**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio engine::tests`
Expected: PASS (6/6).

```bash
git add crates/bt-audio/src/engine.rs crates/bt-audio/src/lib.rs
git commit -m "feat(bt-audio): add lock-free SPSC playback render core with epoch flush and de-click"
```

---

### Task 4: `bt-audio::output` — CoreAudio `cpal` Output Wrapper & Default-Device Recovery

**Files:**
- Create: `crates/bt-audio/src/output.rs`
- Modify: `crates/bt-audio/src/lib.rs`

**Interfaces:**
- Consumes: `crate::engine::*`, `crate::jitter::JitterConfig`, `crate::sbc::AudioFormat`, `cpal`.
- Produces:
  - `pub const DEFAULT_SUSPEND_IDLE_CLOSE_MS: u64 = 3_000;`
  - `pub const DEFAULT_RECOVERY_RETRY_MS: u64 = 500;`
  - `#[derive(Clone, Copy, Debug, PartialEq)] pub struct AudioOutputConfig { pub jitter: JitterConfig, pub suspend_idle_close_ms: Option<u64>, pub recovery_retry_ms: u64 }` *(plus `Default`)*
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum OutputStreamState { Closed, Playing, SuspendedWarm, Recovering }`
  - `#[derive(Clone, Debug, PartialEq)] pub struct AudioPlayerStats { pub state: OutputStreamState, pub device_name: Option<String>, pub src_format: Option<AudioFormat>, pub dst_sample_rate: Option<u32>, pub dst_channels: Option<u16>, pub metrics: Option<PlaybackMetrics>, pub xruns: u64, pub device_rebuilds: u64 }`
  - `#[derive(Clone, Debug, PartialEq, Eq, Error)] pub enum AudioOutputError { NoDefaultOutputDevice, UnsupportedOutputConfig(String), StreamBuild(String), StreamPlay(String) }`
  - `pub struct OutputControlFlags` *(dibagi via `Arc<OutputControlFlags>` ke `error_callback` `cpal`: `AtomicBool` `device_changed`, `stream_lost`, `AtomicU64` `xrun_count`; helper `signal_device_changed()`, `signal_stream_lost()`, `record_xrun()`, `take_device_changed() -> bool`, `take_stream_lost() -> bool`, `take_xruns() -> u64`)*
  - `pub trait ActiveOutputStream: Send { fn device_name(&self) -> &str; fn sample_rate(&self) -> u32; fn channels(&self) -> u16; }`
  - `pub trait OutputBackend`:
    - `type Stream: ActiveOutputStream;`
    - `fn open_stream(&mut self, src_format: AudioFormat, jitter: JitterConfig, flags: Arc<OutputControlFlags>) -> Result<(PlaybackProducer, Self::Stream), AudioOutputError>;`
  - `pub struct CpalOutputBackend;` *(implementasi CoreAudio default output nyata memakai `cpal::default_host().default_output_device()` & `device.default_output_config()`, mendukung `SampleFormat::F32` dan `SampleFormat::I16` — bila device mengembalikan format lain seperti `I32`/`F64` atau `U16`, laporkan `UnsupportedOutputConfig` jelas)*
  - `pub struct AudioPlayerWithBackend<B: OutputBackend>` + `pub type AudioPlayer = AudioPlayerWithBackend<CpalOutputBackend>;`:
    - `pub fn new(config: AudioOutputConfig) -> Self` *(khusus `CpalOutputBackend`)*
    - `pub fn with_backend(config: AudioOutputConfig, backend: B) -> Self`
    - `pub fn on_stream_started(&mut self, format: AudioFormat, now_ms: u64)`
    - `pub fn push_pcm_i16(&mut self, format: AudioFormat, samples: &[i16], now_ms: u64)`
    - `pub fn on_stream_suspended(&mut self, now_ms: u64)`
    - `pub fn on_stream_closed(&mut self)`
    - `pub fn tick(&mut self, now_ms: u64)`
    - `pub fn stats(&self) -> AudioPlayerStats`

- [ ] **Step 1: Write failing unit tests in `crates/bt-audio/src/output.rs`**
  - Gunakan `MockOutputBackend` yang mencatat jumlah `open_stream`, nama device, `Drop` stream, dan bisa mensimulasikan kegagalan `NoDefaultOutputDevice`.
  - `suspend_keeps_stream_warm_then_closes_after_idle_timeout_and_resumes_instantly_before_timeout` *(Review Focus #5)*: `on_stream_started(44.1k/2ch, 0)` → `on_stream_suspended(1_000)` → `tick(2_500)` masih `SuspendedWarm` (`open_count == 1`) → `on_stream_started(44.1k/2ch, 2_800)` langsung `Playing` tanpa membuka stream baru (`open_count == 1`) → `on_stream_suspended(3_000)` → `tick(6_001)` menutup stream (`Closed`, dropped == 1).
  - `device_changed_flag_rebuilds_stream_on_new_default_device_and_increments_counter` *(Review Focus #4)*: saat `Playing`, trigger `flags.signal_device_changed()` → `tick(1_000)` membangun ulang stream pada device baru (`device_rebuilds == 1`, `state == Playing`, `device_name == Some("Headset")`).
  - `stream_lost_enters_recovering_and_retries_after_backoff_until_device_returns` *(Review Focus #4)*: set mock mengembalikan `Err(NoDefaultOutputDevice)`, trigger `flags.signal_stream_lost()` → `tick(100)` menjatuhkan stream lama dan masuk `Recovering` → `tick(400)` belum retry → `tick(600)` retry (masih gagal, tetap `Recovering`) → aktifkan device lagi → `tick(1_100)` berhasil rebuild (`Playing`, `device_rebuilds == 1`).
  - `format_change_44100_to_48000_rebuilds_stream_and_close_drops_immediately` *(Review Focus #3 & #5)*: `on_stream_started(44.1k/2ch, 0)` → `push_pcm_i16(48k/2ch, ...)` membangun ulang stream untuk `48k` → `on_stream_closed()` langsung menjatuhkan stream ke `Closed` tanpa menunggu idle timeout.
  - `xrun_flag_accumulates_without_rebuilding_stream` *(Review Focus #4)*: trigger `flags.record_xrun()` 3 kali → `tick(500)` menaikkan `stats().xruns == 3` sementara `open_count == 1` dan `device_rebuilds == 0`.
  - `cpal_default_output_query_smoke`: panggil `cpal::default_host().default_output_device()`; jika `Some(dev)`, assert `dev.default_output_config()` berhasil dan log nama/rate/channels/format (jika `None` di environment headless, skip cleanly tanpa panic).

- [ ] **Step 2: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio output::tests`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/bt-audio/src/output.rs` dan ekspor di `crates/bt-audio/src/lib.rs`**
  - Di `CpalOutputBackend::open_stream`:
    - Ambil `cpal::default_host().default_output_device().ok_or(AudioOutputError::NoDefaultOutputDevice)?`.
    - Ambil `supported = device.default_output_config()` (jangan override `sample_rate` atau `channels` agar CoreAudio tidak memaksa ganti sample rate sistem).
    - Panggil `create_playback_pair(PlaybackConfig { src_rate: src_format.sample_rate, dst_rate: cfg.sample_rate, dst_channels: cfg.channels, jitter })`.
    - `error_callback` **hanya** memetakan `ErrorKind`:
      - `ErrorKind::DeviceChanged` → `flags.signal_device_changed()`
      - `ErrorKind::DeviceNotAvailable | ErrorKind::StreamInvalidated` → `flags.signal_stream_lost()`
      - `ErrorKind::Xrun` → `flags.record_xrun()`
      - lainnya → `flags.signal_stream_lost()`
      *(0 alokasi heap, 0 mutex, 0 logging di `error_callback`!)*
    - Data callback:
      - `SampleFormat::F32`: `core.render_interleaved_f32(data)`.
      - `SampleFormat::I16`: `core.render_samples(data.len(), |i, s| { data[i] = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16; })` *(tanpa alokasi `Vec` sementara!)*.
    - Panggil `stream.play()`.
  - Catatan `AudioPlayerWithBackend`: simpan `last_xruns`/`last_rebuilds`, dan selalu `take_xruns()` / `take_device_changed()` / `take_stream_lost()` di `tick(now_ms)` dan `on_stream_started`. Saat `flags` lama diganti dengan `Arc<OutputControlFlags>` baru ketika stream dibangun ulang, pastikan error callback stream lama yang sudah di-drop tidak dapat memicu rebuild palsu pada stream baru.

- [ ] **Step 4: Run tests to verify GREEN & commit**

Run: `CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p bt-audio output::tests`
Expected: PASS (6/6).

```bash
git add crates/bt-audio/src/output.rs crates/bt-audio/src/lib.rs
git commit -m "feat(bt-audio): add cpal CoreAudio output player with default-device recovery and suspend idle close"
```

---

### Task 5: `apps/receiver` — Extract `media.rs`, Wire Live Audio Playback, CLI Controls, & Live Hardware Verification

**Files:**
- Create: `apps/receiver/src/media.rs`
- Modify: `apps/receiver/src/main.rs`

**Interfaces:**
- Consumes: `bt_audio::{AudioFormat, AudioOutputConfig, AudioPlayer, AudioPlayerStats, DecodeStats, OutputStreamState, SbcStreamDecoder, WavWriter}`, `bt_core::avdtp::codec::SbcCodecInfo`, `bt_core::avdtp::media::parse_a2dp_sbc_packet`.
- Produces (in `apps/receiver/src/media.rs`):
  - `pub fn format_sbc_config(config: SbcCodecInfo) -> String`
  - `pub fn sbc_config_to_audio_format(config: SbcCodecInfo) -> Option<AudioFormat>` *(mapping `frequency_mask` `0x08/0x04/0x02/0x01` → `16000/32000/44100/48000` dan `channel_mode_mask` `0x08` → `1`, `0x04/0x02/0x01` → `2`)*
  - `pub struct MediaPipeline`:
    - `pub fn new(wav_path: Option<PathBuf>, audio_enabled: bool) -> Self`
    - `pub fn set_wav_path(&mut self, path: Option<PathBuf>)`
    - `pub fn set_audio_enabled(&mut self, enabled: bool)` *(jika `false`, langsung panggil `audio.on_stream_closed()`)*
    - `pub fn is_audio_enabled(&self) -> bool`
    - `pub fn on_stream_configured(&mut self, config: SbcCodecInfo)`
    - `pub fn on_stream_started(&mut self, config: SbcCodecInfo, now_ms: u64)`
    - `pub fn on_media_packet(&mut self, payload: &[u8], now_ms: u64)`
    - `pub fn on_stream_suspended(&mut self, now_ms: u64)`
    - `pub fn on_stream_closed(&mut self)`
    - `pub fn tick(&mut self, now_ms: u64)`
    - `pub fn finish(&mut self)`
    - `pub fn decode_stats(&self) -> DecodeStats`
    - `pub fn audio_stats(&self) -> AudioPlayerStats`
    - `pub fn active_wav_path(&self) -> Option<&Path>`
- Changes in `apps/receiver/src/main.rs`:
  - Deklarasikan `mod media;` dan hapus `MediaRecorder` / `format_sbc_config` / `rotated_wav_path` inline.
  - `RX_POLL_TIMEOUT` diturunkan dari `250 ms` ke `100 ms` agar `media.tick(tick_now)` responsif terhadap hot-swap output dan timeout suspend.
  - `CliArgs`: tambah `pub no_audio: bool` (flag `--no-audio`).
  - `CliCommand`: tambah `AudioOn` (`audio on`) dan `AudioOff` (`audio off`).
  - Panggil `media.on_stream_configured(config)`, `media.on_stream_started(config, now)`, `media.on_stream_suspended(now)`, `media.on_stream_closed()`, `media.on_media_packet(&payload, now)`, dan `media.tick(tick_now)` di event loop.
  - Pada `log_status`, tambahkan field `audio_enabled`, `audio_state`, `audio_device`, `audio_dst` (`rate/ch`), `jitter_fill_ms`, `jitter_target_ms`, `drift_ppm`, `underruns`, `overrun_drops`, `overrun_skips`, `xruns`, `device_rebuilds`.
  - Pada `MEDIA_STATS_LOG_INTERVAL` (`100` paket), ikut sertakan ringkasan jitter/drift/underrun/overrun di log INFO.

- [ ] **Step 1: Write failing unit tests in `apps/receiver/src/media.rs` dan `apps/receiver/src/main.rs`**
  - `apps/receiver/src/media.rs`:
    - `media_pipeline_decodes_to_wav_and_audio_simultaneously_rotates_format_and_suspends_cleanly` *(pindahkan & perluas tes M3 `avdtp_media_pipeline_...` dengan `audio_enabled = true` atau mock/flag check)*: pastikan paket 44.1 kHz & 48 kHz menghasilkan dua file WAV valid berotasi, `decode_stats().frames_decoded > 0`, `on_stream_suspended` memfinalisasi WAV dan mereset decoder, dan `on_stream_closed` mengembalikan `audio_stats().state == OutputStreamState::Closed`.
    - `media_pipeline_audio_off_closes_output_while_continuing_wav_recording`: mulai dengan `audio_enabled = true`, kirim paket valid, panggil `set_audio_enabled(false)` → assert `audio_stats().state == OutputStreamState::Closed` sementara paket berikutnya tetap tertulis utuh ke file WAV.
    - `sbc_config_to_audio_format_maps_valid_masks_and_rejects_unknown`: verifikasi seluruh mask `44.1`/`48`/`32`/`16 kHz` & `Mono`/`JointStereo`, serta `0x00` → `None`.
  - `apps/receiver/src/main.rs`:
    - `parse_args_supports_no_audio_and_wav_flags`: verifikasi `--no-audio`, `--wav foo.wav --no-audio`, `--no-audio --wav=foo.wav`, dan tolak `--no-audio=1`.
    - `parse_cli_command_supports_audio_on_and_off`: verifikasi `audio on` → `CliCommand::AudioOn`, `audio off` → `CliCommand::AudioOff`, dan tolak `audio` / `audio maybe`.

- [ ] **Step 2: Run tests to verify RED**

Run: `export PATH="$HOME/.cargo/bin:$PATH" && CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" cargo test -p receiver`
Expected: FAIL.

- [ ] **Step 3: Implement `apps/receiver/src/media.rs` dan perbarui `apps/receiver/src/main.rs`**
  - Pindahkan `format_sbc_config` & `rotated_wav_path` ke `media.rs` tanpa mengubah perilaku rotasi WAV M3.
  - Pada `on_media_packet`, untuk tiap frame SBC yang sukses di-decode: (1) jika `wav` aktif, tulis ke `WavWriter` (rotasi bila `AudioFormat` berubah); (2) jika `audio_enabled`, panggil `audio.push_pcm_i16(format, &self.pcm_buf, now_ms)`.
  - Pada `on_stream_suspended(now_ms)`: reset decoder, finalize `WavWriter`, panggil `audio.on_stream_suspended(now_ms)`.
  - Pada `on_stream_closed()` / disconnect / `finish()`: reset decoder, finalize `WavWriter`, panggil `audio.on_stream_closed()`.
  - Pastikan `apps/receiver/src/main.rs` memperbarui pesan `log_help()` dengan `audio <on|off>`.

- [ ] **Step 4: Run full workspace tests, clippy, and build**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH" && \
export CARGO_TARGET_DIR="$HOME/Library/Caches/bt-audio-receiver-target" && \
cargo test --workspace && \
cargo clippy --workspace --all-targets -- -D warnings && \
cargo build -p receiver
```
Expected: semua unit test lulus, clippy bersih tanpa warning, binary `receiver` terbuild.

- [ ] **Step 5: Commit**

```bash
git add apps/receiver/src/media.rs apps/receiver/src/main.rs
git commit -m "feat(receiver): extract media pipeline and wire real-time cpal audio playback for M4"
```

- [ ] **Step 6: Hardware Verification with Redmi Note 14 & Mac (setelah final whole-branch review)**
  1. Jalankan `receiver` dengan dongle CSR8510 (`0a12:0001`), biarkan auto-reconnect ke Redmi Note 14 (`AA:BB:CC:DD:EE:FF`).
  2. Putar audio dari Redmi Note 14 bersamaan dengan audio Mac (`afplay` / browser); konfirmasi keduanya terdengar jernih bersamaan di output default Mac.
  3. Uji `Suspend` → `Start` (pause/play dan bunyi notifikasi pendek); cek `pmset -g assertions` sekitar 4 detik setelah `Suspend` untuk memverifikasi pelepasan assertion sleep `coreaudiod` pada macOS 26.7.3.
  4. Uji pindah output default (cabut/colok headset kabel dan/atau ganti output di Control Center); konfirmasi audio berpindah tanpa memutus koneksi Bluetooth (`device_rebuilds` bertambah, ACL tetap hidup).
  5. Jalankan `status` selama streaming dan catat hasil aktual apa adanya: `audio_device`, `audio_dst`, `jitter_fill_ms`, `jitter_target_ms`, `drift_ppm`, `underruns`, `overrun_drops`, `overrun_skips`, `xruns`, `device_rebuilds`, serta estimasi latensi total di `HANDOFF.md` / laporan akhir.
