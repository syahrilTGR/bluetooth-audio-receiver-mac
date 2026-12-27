use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::jitter::{JitterConfig, JitterController, JitterMode};
use crate::resampler::HermiteResampler;

/// Default capacity of the lock-free SPSC playback ring buffer (in stereo frames).
pub const RING_BUFFER_CAPACITY_FRAMES: usize = 24_000;

/// Linear fade-in / fade-out duration used for de-clicking transitions (ms).
pub const FADE_DURATION_MS: f64 = 5.0;

/// Single stereo audio frame stored in the ring buffer and tagged with an epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StereoFrame {
    pub left: f32,
    pub right: f32,
    pub epoch: u32,
}

/// Configuration for creating a [`PlaybackProducer`] / [`PlaybackCore`] pair.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaybackConfig {
    pub src_rate: u32,
    pub dst_rate: u32,
    pub dst_channels: u16,
    pub jitter: JitterConfig,
}

/// Snapshot of playback telemetry shared lock-free from the audio pipeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaybackMetrics {
    pub mode: JitterMode,
    pub buffered_frames: usize,
    pub fill_ms: f64,
    pub target_ms: f64,
    pub rate_ppm: i32,
    pub underruns: u64,
    pub overrun_drops: u64,
    pub overrun_skips: u64,
    pub frames_pushed: u64,
    pub frames_rendered: u64,
}

struct SharedPlaybackState {
    /// Packs `(u64::from(active_epoch) << 1) | u64::from(playing)` so epoch and
    /// playing flag are always updated and observed atomically together.
    epoch_state: AtomicU64,
    mode: AtomicU32,
    buffered_frames: AtomicUsize,
    underruns: AtomicU64,
    overrun_drops: AtomicU64,
    overrun_skips: AtomicU64,
    frames_pushed: AtomicU64,
    frames_rendered: AtomicU64,
    target_ms_bits: AtomicU64,
    rate_ppm: AtomicI32,
}

#[inline]
fn pack_epoch_state(epoch: u32, playing: bool) -> u64 {
    (u64::from(epoch) << 1) | u64::from(playing)
}

#[inline]
fn unpack_epoch_state(packed: u64) -> (u32, bool) {
    ((packed >> 1) as u32, (packed & 1) != 0)
}

/// Returns `true` only when `frame_epoch` is strictly older than `active_epoch`
/// under `u32` wraparound arithmetic.
#[inline]
fn is_older_epoch(frame_epoch: u32, active_epoch: u32) -> bool {
    active_epoch.wrapping_sub(frame_epoch).wrapping_sub(1) < (u32::MAX / 2)
}

/// Creates a lock-free SPSC playback producer/consumer pair backed by a
/// [`HeapRb`] of [`RING_BUFFER_CAPACITY_FRAMES`] frames.
pub fn create_playback_pair(
    config: PlaybackConfig,
) -> (PlaybackProducer, PlaybackCore<HeapCons<StereoFrame>>) {
    let rb = HeapRb::<StereoFrame>::new(RING_BUFFER_CAPACITY_FRAMES);
    let (prod, cons) = rb.split();
    let shared = Arc::new(SharedPlaybackState {
        epoch_state: AtomicU64::new(pack_epoch_state(0, false)),
        mode: AtomicU32::new(mode_to_u32(JitterMode::Buffering)),
        buffered_frames: AtomicUsize::new(0),
        underruns: AtomicU64::new(0),
        overrun_drops: AtomicU64::new(0),
        overrun_skips: AtomicU64::new(0),
        frames_pushed: AtomicU64::new(0),
        frames_rendered: AtomicU64::new(0),
        target_ms_bits: AtomicU64::new(config.jitter.initial_target_ms.to_bits()),
        rate_ppm: AtomicI32::new(0),
    });

    let producer = PlaybackProducer {
        prod,
        shared: Arc::clone(&shared),
        src_rate: config.src_rate,
    };
    let core = PlaybackCore {
        cons,
        shared,
        config,
        jitter: JitterController::new(config.src_rate, config.jitter),
        resampler: HermiteResampler::new(),
        seen_epoch: 0,
        last_output: [0.0; 2],
        fade_gain: 0.0,
        pending_skip_frames: 0,
        declick_fade_out: false,
    };
    (producer, core)
}

#[inline]
fn mode_to_u32(mode: JitterMode) -> u32 {
    match mode {
        JitterMode::Buffering => 0,
        JitterMode::Playing => 1,
    }
}

#[inline]
fn u32_to_mode(value: u32) -> JitterMode {
    match value {
        1 => JitterMode::Playing,
        _ => JitterMode::Buffering,
    }
}

/// Producer handle used by the Bluetooth decoder thread to push PCM16 audio
/// and control playback epochs without locks.
pub struct PlaybackProducer {
    prod: HeapProd<StereoFrame>,
    shared: Arc<SharedPlaybackState>,
    src_rate: u32,
}

impl PlaybackProducer {
    /// Pushes interleaved PCM16 samples into the ring buffer tagged with the
    /// active epoch.
    ///
    /// Mono input is upmixed to `[s, s]`, stereo uses `[l, r]`, and inputs with
    /// more than 2 channels keep the first 2 channels. Frames that do not fit
    /// are dropped and counted in `overrun_drops`.
    pub fn push_interleaved_i16(&mut self, samples: &[i16], src_channels: u16) -> usize {
        if src_channels == 0 || samples.is_empty() {
            return 0;
        }
        let ch = src_channels as usize;
        let (epoch, _) = unpack_epoch_state(self.shared.epoch_state.load(Ordering::Acquire));
        let mut pushed = 0usize;
        let mut dropped = 0u64;

        for chunk in samples.chunks_exact(ch) {
            let left = chunk[0] as f32 / 32_768.0;
            let right = if ch == 1 {
                left
            } else {
                chunk[1] as f32 / 32_768.0
            };
            if self.prod.try_push(StereoFrame { left, right, epoch }).is_ok() {
                pushed += 1;
            } else {
                dropped += 1;
            }
        }

        if pushed > 0 {
            self.shared
                .frames_pushed
                .fetch_add(pushed as u64, Ordering::Relaxed);
        }
        if dropped > 0 {
            self.shared
                .overrun_drops
                .fetch_add(dropped, Ordering::Relaxed);
        }
        pushed
    }

    pub fn set_playing(&self, playing: bool) {
        let _ = self
            .shared
            .epoch_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                let (epoch, _) = unpack_epoch_state(state);
                Some(pack_epoch_state(epoch, playing))
            });
    }

    /// Suspends playback and advances the epoch so stale queued frames are
    /// discarded lock-free by the real-time consumer.
    pub fn flush_and_suspend(&self) {
        let _ = self
            .shared
            .epoch_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                let (epoch, _) = unpack_epoch_state(state);
                Some(pack_epoch_state(epoch.wrapping_add(1), false))
            });
    }

    /// Advances the epoch and enables playback so only subsequently pushed
    /// frames are consumed.
    pub fn start_epoch(&self) {
        let _ = self
            .shared
            .epoch_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                let (epoch, _) = unpack_epoch_state(state);
                Some(pack_epoch_state(epoch.wrapping_add(1), true))
            });
    }

    #[cfg(test)]
    fn set_epoch_state(&self, epoch: u32, playing: bool) {
        self.shared
            .epoch_state
            .store(pack_epoch_state(epoch, playing), Ordering::Release);
    }

    #[cfg(test)]
    fn push_raw_frame(&mut self, frame: StereoFrame) -> bool {
        self.prod.try_push(frame).is_ok()
    }

    pub fn metrics(&self) -> PlaybackMetrics {
        let buffered_frames = self.shared.buffered_frames.load(Ordering::Relaxed);
        let fill_ms = buffered_frames as f64 * 1000.0 / self.src_rate.max(1) as f64;
        PlaybackMetrics {
            mode: u32_to_mode(self.shared.mode.load(Ordering::Relaxed)),
            buffered_frames,
            fill_ms,
            target_ms: f64::from_bits(self.shared.target_ms_bits.load(Ordering::Relaxed)),
            rate_ppm: self.shared.rate_ppm.load(Ordering::Relaxed),
            underruns: self.shared.underruns.load(Ordering::Relaxed),
            overrun_drops: self.shared.overrun_drops.load(Ordering::Relaxed),
            overrun_skips: self.shared.overrun_skips.load(Ordering::Relaxed),
            frames_pushed: self.shared.frames_pushed.load(Ordering::Relaxed),
            frames_rendered: self.shared.frames_rendered.load(Ordering::Relaxed),
        }
    }
}

/// Real-time audio render core designed to run inside the `cpal` output callback.
pub struct PlaybackCore<C: Consumer<Item = StereoFrame>> {
    cons: C,
    shared: Arc<SharedPlaybackState>,
    config: PlaybackConfig,
    jitter: JitterController,
    resampler: HermiteResampler,
    seen_epoch: u32,
    last_output: [f32; 2],
    fade_gain: f32,
    pending_skip_frames: usize,
    declick_fade_out: bool,
}

impl<C: Consumer<Item = StereoFrame>> PlaybackCore<C> {
    /// Renders `total_samples` interleaved output samples using `write(index, sample)`.
    ///
    /// Runs strictly allocation-free, lock-free, and I/O-free for real-time audio callbacks.
    pub fn render_samples(&mut self, total_samples: usize, mut write: impl FnMut(usize, f32)) {
        let (active_epoch, playing) =
            unpack_epoch_state(self.shared.epoch_state.load(Ordering::Acquire));

        if active_epoch != self.seen_epoch {
            while let Some(front) = self.cons.try_peek() {
                if is_older_epoch(front.epoch, active_epoch) {
                    let _ = self.cons.try_pop();
                } else {
                    break;
                }
            }
            self.resampler.reset();
            self.jitter.reset();
            self.seen_epoch = active_epoch;
            self.pending_skip_frames = 0;
            self.declick_fade_out = self.fade_gain > 0.0;
        }

        let channels = self.config.dst_channels as usize;
        if channels == 0 {
            for idx in 0..total_samples {
                write(idx, 0.0);
            }
            self.publish_metrics(0);
            return;
        }

        let dst_frames = total_samples / channels;
        let tail_start = dst_frames * channels;
        let dst_rate = self.config.dst_rate.max(1) as f64;
        let fade_samples = (dst_rate * FADE_DURATION_MS / 1000.0).max(1.0);
        let fade_step = (1.0 / fade_samples) as f32;
        let base_ratio = self.config.src_rate as f64 / dst_rate;
        let dt_sec = dst_frames as f64 / dst_rate;

        if playing && self.pending_skip_frames == 0 {
            let usable_frames = count_active_epoch_frames(&self.cons, active_epoch);
            let update = self.jitter.update(usable_frames, dt_sec);
            if update.skip_frames > 0 {
                if update.cold_start_trim && self.fade_gain == 0.0 {
                    skip_active_epoch_frames(&mut self.cons, active_epoch, update.skip_frames);
                    self.resampler.reset();
                } else {
                    self.pending_skip_frames = update.skip_frames;
                }
            }
        }

        let rate_factor = self.jitter.rate_factor();
        let ratio = base_ratio * rate_factor;

        for frame_idx in 0..dst_frames {
            let out_frame = if !playing {
                self.step_fade_out(fade_step)
            } else if self.declick_fade_out {
                let frame = self.step_fade_out(fade_step);
                if self.fade_gain == 0.0 {
                    self.declick_fade_out = false;
                }
                frame
            } else if self.pending_skip_frames > 0 {
                if self.fade_gain > 0.0 {
                    let frame = self.step_fade_out(fade_step);
                    if self.fade_gain == 0.0 {
                        self.execute_pending_skip(active_epoch);
                    }
                    frame
                } else {
                    self.execute_pending_skip(active_epoch);
                    self.render_playing_or_buffering(active_epoch, ratio, fade_step)
                }
            } else {
                self.render_playing_or_buffering(active_epoch, ratio, fade_step)
            };

            let base = frame_idx * channels;
            match channels {
                1 => write(base, 0.5 * (out_frame[0] + out_frame[1])),
                2 => {
                    write(base, out_frame[0]);
                    write(base + 1, out_frame[1]);
                }
                n => {
                    write(base, out_frame[0]);
                    write(base + 1, out_frame[1]);
                    for ch in 2..n {
                        write(base + ch, 0.0);
                    }
                }
            }
        }

        for idx in tail_start..total_samples {
            write(idx, 0.0);
        }

        self.publish_metrics(dst_frames as u64);
    }

    pub fn render_interleaved_f32(&mut self, out: &mut [f32]) {
        self.render_samples(out.len(), |idx, sample| {
            out[idx] = sample;
        });
    }

    #[inline]
    fn render_playing_or_buffering(
        &mut self,
        active_epoch: u32,
        ratio: f64,
        fade_step: f32,
    ) -> [f32; 2] {
        if self.jitter.mode() != JitterMode::Playing {
            return self.step_fade_out(fade_step);
        }

        let cons = &mut self.cons;
        match self
            .resampler
            .next_frame(ratio, || pop_epoch_frame(cons, active_epoch))
        {
            Some(raw) => {
                self.last_output = raw;
                self.fade_gain = (self.fade_gain + fade_step).min(1.0);
                [raw[0] * self.fade_gain, raw[1] * self.fade_gain]
            }
            None => {
                self.jitter.on_underrun();
                self.resampler.reset();
                self.step_fade_out(fade_step)
            }
        }
    }

    #[inline]
    fn step_fade_out(&mut self, fade_step: f32) -> [f32; 2] {
        if self.fade_gain <= 0.0 {
            self.fade_gain = 0.0;
            self.last_output = [0.0; 2];
            return [0.0; 2];
        }
        self.fade_gain = (self.fade_gain - fade_step).max(0.0);
        let frame = [
            self.last_output[0] * self.fade_gain,
            self.last_output[1] * self.fade_gain,
        ];
        if self.fade_gain == 0.0 {
            self.last_output = [0.0; 2];
        }
        frame
    }

    #[inline]
    fn execute_pending_skip(&mut self, active_epoch: u32) {
        let to_skip = self.pending_skip_frames;
        self.pending_skip_frames = 0;
        skip_active_epoch_frames(&mut self.cons, active_epoch, to_skip);
        self.resampler.reset();
    }

    #[inline]
    fn publish_metrics(&self, rendered_frames: u64) {
        let occupied = self.cons.occupied_len();
        let snap = self.jitter.snapshot(occupied);
        self.shared
            .mode
            .store(mode_to_u32(snap.mode), Ordering::Relaxed);
        self.shared
            .buffered_frames
            .store(occupied, Ordering::Relaxed);
        self.shared
            .target_ms_bits
            .store(snap.target_ms.to_bits(), Ordering::Relaxed);
        self.shared.rate_ppm.store(
            ((snap.rate_factor - 1.0) * 1_000_000.0).round() as i32,
            Ordering::Relaxed,
        );
        self.shared
            .underruns
            .store(snap.underruns, Ordering::Relaxed);
        self.shared
            .overrun_skips
            .store(snap.overrun_skips, Ordering::Relaxed);
        if rendered_frames > 0 {
            self.shared
                .frames_rendered
                .fetch_add(rendered_frames, Ordering::Relaxed);
        }
    }
}

#[inline]
fn count_active_epoch_frames<C: Consumer<Item = StereoFrame>>(
    cons: &C,
    active_epoch: u32,
) -> usize {
    let (s1, s2) = cons.as_slices();
    let Some(last) = s2.last().or_else(|| s1.last()) else {
        return 0;
    };
    if last.epoch == active_epoch {
        return s1.len() + s2.len();
    }
    let mut count = 0usize;
    for f in s1.iter().chain(s2.iter()) {
        if is_older_epoch(f.epoch, active_epoch) {
            continue;
        }
        if f.epoch == active_epoch {
            count += 1;
        } else {
            break;
        }
    }
    count
}

#[inline]
fn skip_active_epoch_frames<C: Consumer<Item = StereoFrame>>(
    cons: &mut C,
    active_epoch: u32,
    count: usize,
) {
    if count == 0 {
        return;
    }
    let (s1, s2) = cons.as_slices();
    let safe_count = if s2.last().or_else(|| s1.last()).map(|f| f.epoch) == Some(active_epoch) {
        count.min(s1.len() + s2.len())
    } else {
        s1.iter()
            .chain(s2.iter())
            .take_while(|f| f.epoch == active_epoch || is_older_epoch(f.epoch, active_epoch))
            .count()
            .min(count)
    };
    if safe_count > 0 {
        let _ = cons.skip(safe_count);
    }
}

#[inline]
fn pop_epoch_frame<C: Consumer<Item = StereoFrame>>(
    cons: &mut C,
    active_epoch: u32,
) -> Option<[f32; 2]> {
    while let Some(front) = cons.try_peek() {
        if is_older_epoch(front.epoch, active_epoch) {
            let _ = cons.try_pop();
        } else if front.epoch == active_epoch {
            let frame = cons.try_pop()?;
            return Some([frame.left, frame.right]);
        } else {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use ringbuf::traits::Observer;

    use super::*;

    fn test_config(src_rate: u32, dst_rate: u32, dst_channels: u16) -> PlaybackConfig {
        PlaybackConfig {
            src_rate,
            dst_rate,
            dst_channels,
            jitter: JitterConfig::default(),
        }
    }

    fn i16_from_f32(v: f32) -> i16 {
        (v * 32_768.0).clamp(i16::MIN as f32, i16::MAX as f32).round() as i16
    }

    #[test]
    fn end_to_end_stereo_and_mono_44100_to_48000_prefill_fade_in_and_playback() {
        // Stereo case: push less than prefill first (40 ms), verify silence, then push rest to 100 ms.
        let (mut prod, mut core) = create_playback_pair(test_config(44_100, 48_000, 2));
        prod.set_playing(true);

        let frames_40ms = 1_764; // 40 ms @ 44.1 kHz < 51 ms prefill threshold
        let mut stereo_40ms = Vec::with_capacity(frames_40ms * 2);
        for _ in 0..frames_40ms {
            stereo_40ms.push(i16_from_f32(0.5));
            stereo_40ms.push(i16_from_f32(-0.25));
        }
        assert_eq!(prod.push_interleaved_i16(&stereo_40ms, 2), frames_40ms);

        let mut buf = vec![9.0_f32; 512 * 2];
        core.render_interleaved_f32(&mut buf);
        assert!(
            buf.iter().all(|&s| s == 0.0),
            "expected silence before prefill threshold"
        );
        assert_eq!(prod.metrics().mode, JitterMode::Buffering);

        // Push another 60 ms so total buffered exceeds prefill threshold (100 ms total pushed).
        let frames_60ms = 2_646;
        let mut stereo_60ms = Vec::with_capacity(frames_60ms * 2);
        for _ in 0..frames_60ms {
            stereo_60ms.push(i16_from_f32(0.5));
            stereo_60ms.push(i16_from_f32(-0.25));
        }
        assert_eq!(prod.push_interleaved_i16(&stereo_60ms, 2), frames_60ms);

        core.render_interleaved_f32(&mut buf);
        assert_eq!(prod.metrics().mode, JitterMode::Playing);

        // First frame ramps up from ~0.0; end of 512 frames (~10.67 ms > 5 ms fade) is at full amplitude.
        assert!(buf[0].abs() < 0.05, "expected fade-in start near 0, got {}", buf[0]);
        assert!(buf[1].abs() < 0.05, "expected fade-in start near 0, got {}", buf[1]);
        let end_l = buf[buf.len() - 2];
        let end_r = buf[buf.len() - 1];
        assert!((end_l - 0.5).abs() < 0.01, "expected steady L=0.5, got {end_l}");
        assert!((end_r - (-0.25)).abs() < 0.01, "expected steady R=-0.25, got {end_r}");

        // Verify monotonic fade-in on L channel across the first ~240 frames (5 ms @ 48 kHz).
        for i in 1..200 {
            assert!(
                buf[i * 2] >= buf[(i - 1) * 2] - 1e-6,
                "fade-in not monotonic at frame {i}: {} -> {}",
                buf[(i - 1) * 2],
                buf[i * 2]
            );
        }

        // Mono case: upmixed to identical L == R.
        let (mut m_prod, mut m_core) = create_playback_pair(test_config(44_100, 48_000, 2));
        m_prod.set_playing(true);
        let mono_frames = 4_410; // 100 ms
        let mono: Vec<i16> = vec![i16_from_f32(0.4); mono_frames];
        assert_eq!(m_prod.push_interleaved_i16(&mono, 1), mono_frames);

        let mut m_buf = vec![0.0_f32; 512 * 2];
        m_core.render_interleaved_f32(&mut m_buf);
        assert_eq!(m_prod.metrics().mode, JitterMode::Playing);
        for f in 0..512 {
            assert!(
                (m_buf[f * 2] - m_buf[f * 2 + 1]).abs() < 1e-6,
                "mono upmix L != R at frame {f}"
            );
        }
        assert!((m_buf[m_buf.len() - 2] - 0.4).abs() < 0.01);
    }

    #[test]
    fn rapid_suspend_then_start_epoch_discards_stale_and_preserves_new_frames_without_click() {
        let (mut prod, mut core) = create_playback_pair(test_config(44_100, 48_000, 2));
        prod.set_playing(true);

        // Push stale frames with positive amplitude +0.8 in epoch 0.
        let stale_frames = 4_410;
        let stale: Vec<i16> = vec![i16_from_f32(0.8); stale_frames * 2];
        assert_eq!(prod.push_interleaved_i16(&stale, 2), stale_frames);

        // Suspend and immediately start a new epoch WITHOUT rendering in between.
        prod.flush_and_suspend();
        prod.start_epoch();

        // Push new frames with negative amplitude -0.5 in the new epoch (100 ms).
        let new_frames = 4_410;
        let fresh: Vec<i16> = vec![i16_from_f32(-0.5); new_frames * 2];
        assert_eq!(prod.push_interleaved_i16(&fresh, 2), new_frames);

        let mut buf = vec![0.0_f32; 512 * 2];
        core.render_interleaved_f32(&mut buf);

        assert!(
            buf.iter().all(|&s| s <= 1e-6),
            "stale positive +0.8 frame leaked into new epoch output"
        );
        assert_eq!(prod.metrics().mode, JitterMode::Playing);
        // Smooth fade-in from ~0.0 toward -0.5.
        assert!(buf[0].abs() < 0.05, "expected fade-in start near 0, got {}", buf[0]);
        assert!(
            (buf[buf.len() - 2] - (-0.5)).abs() < 0.01,
            "expected steady -0.5 after fade-in, got {}",
            buf[buf.len() - 2]
        );
    }

    #[test]
    fn underrun_fades_out_ramps_target_and_recovers_cleanly() {
        let (mut prod, mut core) = create_playback_pair(test_config(44_100, 48_000, 2));
        prod.set_playing(true);

        // Push 70 ms of constant +0.6 audio so playback starts and reaches full gain.
        let initial_frames = (70.0 * 44.1) as usize;
        let audio = vec![i16_from_f32(0.6); initial_frames * 2];
        assert_eq!(prod.push_interleaved_i16(&audio, 2), initial_frames);

        let mut all_samples_l = Vec::new();
        let mut buf = vec![0.0_f32; 512 * 2];
        for _ in 0..15 {
            core.render_interleaved_f32(&mut buf);
            for f in 0..512 {
                all_samples_l.push(buf[f * 2]);
            }
        }

        let metrics = prod.metrics();
        assert!(metrics.underruns >= 1, "expected at least 1 underrun");
        assert!(
            metrics.target_ms > 60.0,
            "expected target_ms to ramp above 60.0, got {}",
            metrics.target_ms
        );
        assert_eq!(metrics.mode, JitterMode::Buffering);

        // Verify tail faded cleanly to 0.0 with no sample-to-sample jump > 0.05.
        assert_eq!(*all_samples_l.last().unwrap(), 0.0);
        for w in all_samples_l.windows(2) {
            let jump = (w[1] - w[0]).abs();
            assert!(jump <= 0.05, "de-click violation: jump {jump} ({} -> {})", w[0], w[1]);
        }

        // Refill with 100 ms of audio and verify recovery to Playing.
        let refill_frames = 4_410;
        let refill = vec![i16_from_f32(0.4); refill_frames * 2];
        assert_eq!(prod.push_interleaved_i16(&refill, 2), refill_frames);
        core.render_interleaved_f32(&mut buf);
        assert_eq!(prod.metrics().mode, JitterMode::Playing);
        assert!((buf[buf.len() - 2] - 0.4).abs() < 0.01);
    }

    #[test]
    fn overrun_drops_producer_excess_and_consumer_skips_extreme_backlog() {
        // (a) Producer drop when exceeding RING_BUFFER_CAPACITY_FRAMES.
        let (mut prod, _core) = create_playback_pair(test_config(44_100, 48_000, 2));
        let excess_total = RING_BUFFER_CAPACITY_FRAMES + 2_000;
        let big = vec![i16_from_f32(0.2); excess_total * 2];
        let pushed = prod.push_interleaved_i16(&big, 2);
        assert_eq!(pushed, RING_BUFFER_CAPACITY_FRAMES);
        assert_eq!(prod.metrics().overrun_drops, 2_000);

        // (b) Consumer skip on extreme backlog (> hard_max_fill_ms 250 ms) while Playing.
        let (mut prod2, mut core2) = create_playback_pair(test_config(44_100, 48_000, 2));
        prod2.set_playing(true);
        let initial_frames = 2_646; // 60 ms @ 44.1 kHz
        let initial = vec![i16_from_f32(0.3); initial_frames * 2];
        assert_eq!(prod2.push_interleaved_i16(&initial, 2), initial_frames);

        let mut buf = vec![0.0_f32; 512 * 2];
        // First render enters Playing cleanly without cold-start trim.
        core2.render_interleaved_f32(&mut buf);
        assert_eq!(prod2.metrics().mode, JitterMode::Playing);
        assert_eq!(prod2.metrics().overrun_skips, 0);

        // Push 250 ms while Playing (~299 ms total > 250 ms hard_max_fill_ms); next render
        // triggers hard_max_fill_ms skip and executes it within a 512-frame callback.
        let burst_frames = 11_025;
        let burst = vec![i16_from_f32(0.3); burst_frames * 2];
        assert_eq!(prod2.push_interleaved_i16(&burst, 2), burst_frames);
        core2.render_interleaved_f32(&mut buf);

        let m = prod2.metrics();
        assert!(m.overrun_skips > 0, "expected consumer overrun_skips > 0");
        assert!(
            m.fill_ms < 100.0,
            "expected backlog trimmed near target_ms (60 ms), got {} ms",
            m.fill_ms
        );
    }

    #[test]
    fn simulated_30_minute_250ppm_drift_runs_zero_underruns_and_bounded_fill() {
        for (drift_ppm, duration_sec) in [(250.0_f64, 1_800.0_f64), (-250.0_f64, 180.0_f64)] {
            let (mut prod, mut core) = create_playback_pair(test_config(44_100, 48_000, 2));
            prod.set_playing(true);

            // Pre-fill 60 ms @ 44.1 kHz.
            let prefill_frames = (60.0_f64 * 44.1).round() as usize;
            let prefill = vec![i16_from_f32(0.1); prefill_frames * 2];
            assert_eq!(prod.push_interleaved_i16(&prefill, 2), prefill_frames);

            let chunk_frames = 512_usize;
            let mut out = vec![0.0_f32; chunk_frames * 2];
            let total_chunks = ((duration_sec * 48_000.0) / chunk_frames as f64).round() as usize;
            let frames_per_chunk =
                chunk_frames as f64 * (44_100.0 / 48_000.0) * (1.0 + drift_ppm * 1e-6);

            let mut acc = 0.0_f64;
            let mut in_buf = Vec::with_capacity(1024);

            for _ in 0..total_chunks {
                acc += frames_per_chunk;
                let n = acc.floor() as usize;
                acc -= n as f64;
                if n > 0 {
                    in_buf.clear();
                    in_buf.resize(n * 2, i16_from_f32(0.1));
                    prod.push_interleaved_i16(&in_buf, 2);
                }
                core.render_interleaved_f32(&mut out);
            }

            let m = prod.metrics();
            assert_eq!(m.underruns, 0, "drift {drift_ppm} ppm had underruns");
            assert_eq!(
                m.overrun_drops, 0,
                "drift {drift_ppm} ppm had overrun drops"
            );
            assert_eq!(
                m.overrun_skips, 0,
                "drift {drift_ppm} ppm had overrun skips"
            );
            assert!(
                (35.0..=90.0).contains(&m.fill_ms),
                "drift {drift_ppm} ppm final fill_ms {} out of [35.0, 90.0]",
                m.fill_ms
            );
        }
    }

    #[test]
    fn output_channel_mapping_supports_mono_stereo_quad_and_unaligned_tail() {
        let frames_100ms = 4_410;
        let mut stereo_in = Vec::with_capacity(frames_100ms * 2);
        for _ in 0..frames_100ms {
            stereo_in.push(i16_from_f32(0.6));
            stereo_in.push(i16_from_f32(0.2));
        }

        // Mono output: (L + R) * 0.5 = 0.4.
        let (mut p1, mut c1) = create_playback_pair(test_config(44_100, 48_000, 1));
        p1.set_playing(true);
        p1.push_interleaved_i16(&stereo_in, 2);
        let mut out1 = vec![0.0_f32; 512];
        c1.render_interleaved_f32(&mut out1);
        assert!(
            (out1[out1.len() - 1] - 0.4).abs() < 0.01,
            "mono downmix expected 0.4, got {}",
            out1[out1.len() - 1]
        );

        // Stereo output: [L=0.6, R=0.2].
        let (mut p2, mut c2) = create_playback_pair(test_config(44_100, 48_000, 2));
        p2.set_playing(true);
        p2.push_interleaved_i16(&stereo_in, 2);
        let mut out2 = vec![0.0_f32; 512 * 2];
        c2.render_interleaved_f32(&mut out2);
        assert!((out2[out2.len() - 2] - 0.6).abs() < 0.01);
        assert!((out2[out2.len() - 1] - 0.2).abs() < 0.01);

        // Quad output: [L, R, 0.0, 0.0].
        let (mut p4, mut c4) = create_playback_pair(test_config(44_100, 48_000, 4));
        p4.set_playing(true);
        p4.push_interleaved_i16(&stereo_in, 2);
        let mut out4 = vec![9.0_f32; 512 * 4];
        c4.render_interleaved_f32(&mut out4);
        assert!((out4[out4.len() - 4] - 0.6).abs() < 0.01);
        assert!((out4[out4.len() - 3] - 0.2).abs() < 0.01);
        assert_eq!(out4[out4.len() - 2], 0.0);
        assert_eq!(out4[out4.len() - 1], 0.0);

        // Unaligned tail (len = 11, dst_channels = 4 -> 2 full frames + 3 zeroed tail samples).
        let mut tail = vec![7.0_f32; 11];
        c4.render_interleaved_f32(&mut tail);
        assert_eq!(tail[8], 0.0);
        assert_eq!(tail[9], 0.0);
        assert_eq!(tail[10], 0.0);
        assert_eq!(tail[2], 0.0);
        assert_eq!(tail[3], 0.0);
        assert_eq!(tail[6], 0.0);
        assert_eq!(tail[7], 0.0);
    }

    #[test]
    fn wrapping_age_epoch_comparison_discards_stale_and_preserves_future_across_u32_max() {
        assert!(!is_older_epoch(0, 0));
        assert!(is_older_epoch(0, 1));
        assert!(!is_older_epoch(1, 0));
        assert!(is_older_epoch(u32::MAX, 0));
        assert!(!is_older_epoch(0, u32::MAX));
        assert!(is_older_epoch(u32::MAX - 1, 1));
        assert!(!is_older_epoch(1, u32::MAX - 1));
        assert!(is_older_epoch(0, u32::MAX / 2));
        assert!(!is_older_epoch(0, u32::MAX / 2 + 1));

        // Direct pop_epoch_frame test: discards older, returns current, preserves newer.
        let rb = HeapRb::<StereoFrame>::new(8);
        let (mut raw_prod, mut raw_cons) = rb.split();
        assert!(raw_prod
            .try_push(StereoFrame {
                left: 0.9,
                right: 0.9,
                epoch: u32::MAX - 1,
            })
            .is_ok());
        assert!(raw_prod
            .try_push(StereoFrame {
                left: -0.4,
                right: -0.2,
                epoch: u32::MAX,
            })
            .is_ok());
        assert!(raw_prod
            .try_push(StereoFrame {
                left: 0.3,
                right: 0.6,
                epoch: 0,
            })
            .is_ok());
        assert_eq!(pop_epoch_frame(&mut raw_cons, u32::MAX), Some([-0.4, -0.2]));
        assert_eq!(pop_epoch_frame(&mut raw_cons, u32::MAX), None);
        assert_eq!(raw_cons.occupied_len(), 1);
        assert_eq!(raw_cons.try_peek().unwrap().epoch, 0);

        // End-to-end PlaybackCore flush + render + wraparound from u32::MAX to 0.
        let (mut prod, mut core) = create_playback_pair(test_config(44_100, 48_000, 2));
        prod.set_epoch_state(u32::MAX - 1, true);

        // Stale frames (u32::MAX - 1, +0.8).
        for _ in 0..500 {
            assert!(prod.push_raw_frame(StereoFrame {
                left: 0.8,
                right: 0.8,
                epoch: u32::MAX - 1,
            }));
        }
        // Current frames (u32::MAX, -0.5) — 3000 frames (~68 ms) exceeds prefill threshold.
        for _ in 0..3_000 {
            assert!(prod.push_raw_frame(StereoFrame {
                left: -0.5,
                right: -0.5,
                epoch: u32::MAX,
            }));
        }
        // Future frames (0, +0.3) — 3000 frames (~68 ms) must survive untouched.
        for _ in 0..3_000 {
            assert!(prod.push_raw_frame(StereoFrame {
                left: 0.3,
                right: 0.3,
                epoch: 0,
            }));
        }

        // Advance active epoch to u32::MAX: flush loop must pop only the 500 stale frames.
        prod.set_epoch_state(u32::MAX, true);
        let mut buf = vec![0.0_f32; 512 * 2];
        let mut saw_current = false;
        for _ in 0..8 {
            core.render_interleaved_f32(&mut buf);
            for &s in &buf {
                assert!(
                    s <= 1e-6,
                    "stale (+0.8) or premature future (+0.3) sample leaked during epoch u32::MAX: {s}"
                );
                if (s - (-0.5)).abs() < 0.01 {
                    saw_current = true;
                }
            }
        }
        assert!(saw_current, "expected current epoch u32::MAX (-0.5) audio to play");
        assert_eq!(
            prod.metrics().buffered_frames,
            3_000,
            "all 3000 future-epoch (0) frames must remain intact in ring buffer"
        );

        // Advance via start_epoch(), wrapping u32::MAX -> 0.
        prod.start_epoch();
        core.render_interleaved_f32(&mut buf);
        assert_eq!(prod.metrics().mode, JitterMode::Playing);
        assert!(
            buf.iter().all(|&s| s >= -1e-6),
            "unexpected negative sample after advancing to epoch 0"
        );
        assert!(
            (buf[buf.len() - 2] - 0.3).abs() < 0.01,
            "expected preserved epoch 0 (+0.3) audio after wraparound, got {}",
            buf[buf.len() - 2]
        );
    }

    #[test]
    fn cold_start_145ms_backlog_trims_cleanly_at_zero_gain_without_click() {
        let (mut prod, mut core) = create_playback_pair(test_config(44_100, 48_000, 2));
        prod.set_playing(true);

        // 145 ms stereo sine @ 44.1 kHz.
        let frames_145ms = (145.0 * 44.1_f64).round() as usize;
        let mut sine = Vec::with_capacity(frames_145ms * 2);
        for i in 0..frames_145ms {
            let sample =
                (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 44_100.0).sin() as f32 * 0.8;
            let q = i16_from_f32(sample);
            sine.push(q);
            sine.push(q);
        }
        assert_eq!(prod.push_interleaved_i16(&sine, 2), frames_145ms);

        let mut buf = vec![0.0_f32; 512 * 2];
        core.render_interleaved_f32(&mut buf);

        let m = prod.metrics();
        assert_eq!(m.mode, JitterMode::Playing);
        assert_eq!(m.overrun_skips, 0);
        assert!(
            (45.0..=65.0).contains(&m.fill_ms),
            "expected fill_ms in [45.0, 65.0] after cold-start trim, got {} ms",
            m.fill_ms
        );

        // Verify smooth fade-in from 0 with no sample-to-sample jump > 0.05 on either channel.
        assert!(
            buf[0].abs() <= 0.05 && buf[1].abs() <= 0.05,
            "expected fade-in start near 0, got L={} R={}",
            buf[0],
            buf[1]
        );
        for f in 1..512 {
            let jump_l = (buf[f * 2] - buf[(f - 1) * 2]).abs();
            let jump_r = (buf[f * 2 + 1] - buf[(f - 1) * 2 + 1]).abs();
            assert!(
                jump_l <= 0.05 && jump_r <= 0.05,
                "click detected at frame {f}: jump_l={jump_l}, jump_r={jump_r}"
            );
        }
    }
}
