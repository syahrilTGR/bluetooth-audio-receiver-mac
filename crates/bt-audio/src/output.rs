use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat};
use thiserror::Error;

use crate::engine::{PlaybackConfig, PlaybackMetrics, PlaybackProducer, create_playback_pair};
use crate::jitter::JitterConfig;
use crate::sbc::AudioFormat;

/// Default delay before closing a suspended CoreAudio output stream (ms).
pub const DEFAULT_SUSPEND_IDLE_CLOSE_MS: u64 = 3_000;

/// Default backoff delay between recovery attempts after losing the output stream (ms).
pub const DEFAULT_RECOVERY_RETRY_MS: u64 = 500;

/// Configuration for [`AudioPlayerWithBackend`] / [`AudioPlayer`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioOutputConfig {
    pub jitter: JitterConfig,
    pub suspend_idle_close_ms: Option<u64>,
    pub recovery_retry_ms: u64,
}

impl Default for AudioOutputConfig {
    fn default() -> Self {
        Self {
            jitter: JitterConfig::default(),
            suspend_idle_close_ms: Some(DEFAULT_SUSPEND_IDLE_CLOSE_MS),
            recovery_retry_ms: DEFAULT_RECOVERY_RETRY_MS,
        }
    }
}

/// Lifecycle state of the output stream wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStreamState {
    Closed,
    Playing,
    SuspendedWarm,
    Recovering,
}

/// Snapshot of player state, device metadata, and accumulated counters.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPlayerStats {
    pub state: OutputStreamState,
    pub device_name: Option<String>,
    pub src_format: Option<AudioFormat>,
    pub dst_sample_rate: Option<u32>,
    pub dst_channels: Option<u16>,
    pub metrics: Option<PlaybackMetrics>,
    pub xruns: u64,
    pub device_rebuilds: u64,
    pub last_error: Option<AudioOutputError>,
}

/// Errors produced when opening or starting an output stream.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AudioOutputError {
    #[error("no default output device available")]
    NoDefaultOutputDevice,
    #[error("unsupported output configuration: {0}")]
    UnsupportedOutputConfig(String),
    #[error("failed to build output stream: {0}")]
    StreamBuild(String),
    #[error("failed to start output stream: {0}")]
    StreamPlay(String),
}

/// Lock-free flags shared with the real-time `cpal` error callback.
#[derive(Debug, Default)]
pub struct OutputControlFlags {
    device_changed: AtomicBool,
    stream_lost: AtomicBool,
    xrun_count: AtomicU64,
}

impl OutputControlFlags {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn signal_device_changed(&self) {
        self.device_changed.store(true, Ordering::Release);
    }

    pub fn signal_stream_lost(&self) {
        self.stream_lost.store(true, Ordering::Release);
    }

    pub fn record_xrun(&self) {
        self.xrun_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn take_device_changed(&self) -> bool {
        self.device_changed.swap(false, Ordering::AcqRel)
    }

    pub fn take_stream_lost(&self) -> bool {
        self.stream_lost.swap(false, Ordering::AcqRel)
    }

    pub fn take_xruns(&self) -> u64 {
        self.xrun_count.swap(0, Ordering::Relaxed)
    }
}

/// Active output stream handle abstracted for testing.
pub trait ActiveOutputStream: Send {
    fn device_name(&self) -> &str;
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
}

/// Output backend abstraction implemented by [`CpalOutputBackend`] for CoreAudio.
pub trait OutputBackend {
    type Stream: ActiveOutputStream;

    fn open_stream(
        &mut self,
        src_format: AudioFormat,
        jitter: JitterConfig,
        flags: Arc<OutputControlFlags>,
    ) -> Result<(PlaybackProducer, Self::Stream), AudioOutputError>;
}

/// Active CoreAudio stream returned by [`CpalOutputBackend`].
pub struct CpalOutputStream {
    _stream: cpal::Stream,
    device_name: String,
    sample_rate: u32,
    channels: u16,
}

impl ActiveOutputStream for CpalOutputStream {
    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }
}

/// Real CoreAudio output backend built on `cpal`.
pub struct CpalOutputBackend;

#[inline]
fn map_error_to_flags(err: &cpal::Error, flags: &OutputControlFlags) {
    match err.kind() {
        ErrorKind::DeviceChanged => flags.signal_device_changed(),
        ErrorKind::DeviceNotAvailable | ErrorKind::StreamInvalidated => {
            flags.signal_stream_lost();
        }
        ErrorKind::Xrun => flags.record_xrun(),
        _ => flags.signal_stream_lost(),
    }
}

impl OutputBackend for CpalOutputBackend {
    type Stream = CpalOutputStream;

    fn open_stream(
        &mut self,
        src_format: AudioFormat,
        jitter: JitterConfig,
        flags: Arc<OutputControlFlags>,
    ) -> Result<(PlaybackProducer, Self::Stream), AudioOutputError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(AudioOutputError::NoDefaultOutputDevice)?;
        let device_name = device.to_string();
        let supported = device
            .default_output_config()
            .map_err(|e| AudioOutputError::UnsupportedOutputConfig(e.to_string()))?;

        let sample_format = supported.sample_format();
        if !matches!(sample_format, SampleFormat::F32 | SampleFormat::I16) {
            return Err(AudioOutputError::UnsupportedOutputConfig(format!(
                "unsupported sample format {sample_format:?} on device {device_name:?}"
            )));
        }

        // Preserve the device's native sample rate and channel count so CoreAudio
        // never forces a hardware sample-rate switch that disrupts other apps.
        let sample_rate = supported.sample_rate();
        let channels = supported.channels();
        let stream_config = supported.config();

        let (producer, mut core) = create_playback_pair(PlaybackConfig {
            src_rate: src_format.sample_rate,
            dst_rate: sample_rate,
            dst_channels: channels,
            jitter,
        });

        let error_callback = move |err: cpal::Error| {
            map_error_to_flags(&err, &flags);
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                stream_config,
                move |data: &mut [f32], _info: &cpal::OutputCallbackInfo| {
                    core.render_interleaved_f32(data);
                },
                error_callback,
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                stream_config,
                move |data: &mut [i16], _info: &cpal::OutputCallbackInfo| {
                    core.render_samples(data.len(), |i, s| {
                        data[i] = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                    });
                },
                error_callback,
                None,
            ),
            _ => unreachable!("sample format validated above"),
        }
        .map_err(|e| AudioOutputError::StreamBuild(e.to_string()))?;

        stream
            .play()
            .map_err(|e| AudioOutputError::StreamPlay(e.to_string()))?;

        Ok((
            producer,
            CpalOutputStream {
                _stream: stream,
                device_name,
                sample_rate,
                channels,
            },
        ))
    }
}

struct ActiveStreamHandle<S: ActiveOutputStream> {
    producer: PlaybackProducer,
    stream: S,
    flags: Arc<OutputControlFlags>,
}

/// Audio player managing playback lifecycle, idle suspend close, and device recovery.
pub struct AudioPlayerWithBackend<B: OutputBackend> {
    config: AudioOutputConfig,
    backend: B,
    state: OutputStreamState,
    active: Option<ActiveStreamHandle<B::Stream>>,
    desired_format: Option<AudioFormat>,
    suspended_at_ms: Option<u64>,
    next_retry_at_ms: Option<u64>,
    xruns: u64,
    device_rebuilds: u64,
    has_opened_once: bool,
    last_error: Option<AudioOutputError>,
}

/// CoreAudio-backed [`AudioPlayerWithBackend`].
pub type AudioPlayer = AudioPlayerWithBackend<CpalOutputBackend>;

impl AudioPlayerWithBackend<CpalOutputBackend> {
    pub fn new(config: AudioOutputConfig) -> Self {
        Self::with_backend(config, CpalOutputBackend)
    }
}

impl<B: OutputBackend> AudioPlayerWithBackend<B> {
    pub fn with_backend(config: AudioOutputConfig, backend: B) -> Self {
        Self {
            config,
            backend,
            state: OutputStreamState::Closed,
            active: None,
            desired_format: None,
            suspended_at_ms: None,
            next_retry_at_ms: None,
            xruns: 0,
            device_rebuilds: 0,
            has_opened_once: false,
            last_error: None,
        }
    }

    pub fn on_stream_started(&mut self, format: AudioFormat, now_ms: u64) {
        let (device_changed, stream_lost) = self.drain_active_flags();

        if self.active.is_some()
            && self.desired_format == Some(format)
            && !device_changed
            && !stream_lost
        {
            if let Some(active) = &self.active {
                active.producer.start_epoch();
            }
            self.state = OutputStreamState::Playing;
            self.suspended_at_ms = None;
            self.next_retry_at_ms = None;
            return;
        }

        let is_rebuild = self.active.is_some() || self.state == OutputStreamState::Recovering;
        self.open_or_rebuild(format, now_ms, is_rebuild);
    }

    pub fn push_pcm_i16(&mut self, format: AudioFormat, samples: &[i16], now_ms: u64) {
        if self.state == OutputStreamState::Recovering && self.desired_format == Some(format) {
            self.tick(now_ms);
        } else if self.state != OutputStreamState::Playing || self.desired_format != Some(format) {
            self.on_stream_started(format, now_ms);
        }

        if self.state == OutputStreamState::Playing {
            if let Some(active) = &mut self.active {
                let _ = active.producer.push_interleaved_i16(samples, format.channels);
            }
        }
    }

    pub fn on_stream_suspended(&mut self, now_ms: u64) {
        if self.active.is_some() {
            let (device_changed, stream_lost) = self.drain_active_flags();
            if device_changed || stream_lost {
                self.close_to_idle();
            } else if self.state == OutputStreamState::Playing {
                if let Some(active) = &self.active {
                    active.producer.flush_and_suspend();
                }
                self.state = OutputStreamState::SuspendedWarm;
                self.suspended_at_ms = Some(now_ms);
                self.next_retry_at_ms = None;
            }
        } else if self.state == OutputStreamState::Recovering {
            self.close_to_idle();
        }
    }

    pub fn on_stream_closed(&mut self) {
        self.close_to_idle();
    }

    pub fn tick(&mut self, now_ms: u64) {
        match self.state {
            OutputStreamState::Playing => {
                let (device_changed, stream_lost) = self.drain_active_flags();
                if stream_lost {
                    self.drop_active();
                    self.state = OutputStreamState::Recovering;
                    self.suspended_at_ms = None;
                    self.next_retry_at_ms =
                        Some(now_ms.saturating_add(self.config.recovery_retry_ms));
                } else if device_changed {
                    if let Some(format) = self.desired_format {
                        self.open_or_rebuild(format, now_ms, true);
                    } else {
                        self.close_to_idle();
                    }
                }
            }
            OutputStreamState::SuspendedWarm => {
                let (device_changed, stream_lost) = self.drain_active_flags();
                if device_changed || stream_lost {
                    self.close_to_idle();
                    return;
                }
                if let (Some(close_after_ms), Some(suspended_at)) =
                    (self.config.suspend_idle_close_ms, self.suspended_at_ms)
                {
                    if now_ms.saturating_sub(suspended_at) >= close_after_ms {
                        self.close_to_idle();
                    }
                }
            }
            OutputStreamState::Recovering => {
                if let (Some(format), Some(retry_at)) = (self.desired_format, self.next_retry_at_ms)
                {
                    if now_ms >= retry_at {
                        self.open_or_rebuild(format, now_ms, true);
                    }
                }
            }
            OutputStreamState::Closed => {}
        }
    }

    pub fn stats(&self) -> AudioPlayerStats {
        let pending_xruns = self
            .active
            .as_ref()
            .map_or(0, |a| a.flags.xrun_count.load(Ordering::Relaxed));
        AudioPlayerStats {
            state: self.state,
            device_name: self
                .active
                .as_ref()
                .map(|a| a.stream.device_name().to_string()),
            src_format: self.desired_format,
            dst_sample_rate: self.active.as_ref().map(|a| a.stream.sample_rate()),
            dst_channels: self.active.as_ref().map(|a| a.stream.channels()),
            metrics: self.active.as_ref().map(|a| a.producer.metrics()),
            xruns: self.xruns.saturating_add(pending_xruns),
            device_rebuilds: self.device_rebuilds,
            last_error: self.last_error.clone(),
        }
    }

    fn drain_active_flags(&mut self) -> (bool, bool) {
        if let Some(active) = &self.active {
            self.xruns = self.xruns.saturating_add(active.flags.take_xruns());
            (
                active.flags.take_device_changed(),
                active.flags.take_stream_lost(),
            )
        } else {
            (false, false)
        }
    }

    fn drop_active(&mut self) {
        let _ = self.drain_active_flags();
        self.active = None;
    }

    fn close_to_idle(&mut self) {
        self.drop_active();
        self.state = OutputStreamState::Closed;
        self.desired_format = None;
        self.suspended_at_ms = None;
        self.next_retry_at_ms = None;
        self.has_opened_once = false;
        self.last_error = None;
    }

    fn open_or_rebuild(&mut self, format: AudioFormat, now_ms: u64, is_rebuild: bool) {
        self.drop_active();
        self.desired_format = Some(format);

        // Always allocate a fresh Arc<OutputControlFlags> so late callbacks from a
        // dropped stream can never trigger rebuilds or xruns on the new stream.
        let flags = Arc::new(OutputControlFlags::new());
        match self
            .backend
            .open_stream(format, self.config.jitter, Arc::clone(&flags))
        {
            Ok((producer, stream)) => {
                producer.start_epoch();
                self.active = Some(ActiveStreamHandle {
                    producer,
                    stream,
                    flags,
                });
                self.state = OutputStreamState::Playing;
                self.suspended_at_ms = None;
                self.next_retry_at_ms = None;
                self.last_error = None;
                if is_rebuild && self.has_opened_once {
                    self.device_rebuilds = self.device_rebuilds.saturating_add(1);
                }
                self.has_opened_once = true;
            }
            Err(err) => {
                self.state = OutputStreamState::Recovering;
                self.suspended_at_ms = None;
                self.next_retry_at_ms = Some(now_ms.saturating_add(self.config.recovery_retry_ms));
                self.last_error = Some(err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use cpal::traits::{DeviceTrait, HostTrait};

    use super::*;
    use crate::engine::{PlaybackConfig, create_playback_pair};

    struct MockStream {
        device_name: String,
        sample_rate: u32,
        channels: u16,
        dropped: Arc<AtomicU64>,
    }

    impl ActiveOutputStream for MockStream {
        fn device_name(&self) -> &str {
            &self.device_name
        }

        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn channels(&self) -> u16 {
            self.channels
        }
    }

    impl Drop for MockStream {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[derive(Clone)]
    struct MockState {
        open_count: Rc<Cell<u64>>,
        dropped_count: Arc<AtomicU64>,
        device_name: Rc<RefCell<String>>,
        fail_with: Rc<RefCell<Option<AudioOutputError>>>,
        last_flags: Rc<RefCell<Option<Arc<OutputControlFlags>>>>,
        last_src_format: Rc<RefCell<Option<AudioFormat>>>,
    }

    impl MockState {
        fn new(device_name: &str) -> Self {
            Self {
                open_count: Rc::new(Cell::new(0)),
                dropped_count: Arc::new(AtomicU64::new(0)),
                device_name: Rc::new(RefCell::new(device_name.to_string())),
                fail_with: Rc::new(RefCell::new(None)),
                last_flags: Rc::new(RefCell::new(None)),
                last_src_format: Rc::new(RefCell::new(None)),
            }
        }

        fn dropped(&self) -> u64 {
            self.dropped_count.load(Ordering::Relaxed)
        }

        fn set_device_name(&self, name: &str) {
            *self.device_name.borrow_mut() = name.to_string();
        }

        fn set_error(&self, err: Option<AudioOutputError>) {
            *self.fail_with.borrow_mut() = err;
        }

        fn flags(&self) -> Arc<OutputControlFlags> {
            self.last_flags
                .borrow()
                .as_ref()
                .expect("stream not opened yet")
                .clone()
        }
    }

    struct MockOutputBackend {
        state: MockState,
    }

    impl OutputBackend for MockOutputBackend {
        type Stream = MockStream;

        fn open_stream(
            &mut self,
            src_format: AudioFormat,
            jitter: JitterConfig,
            flags: Arc<OutputControlFlags>,
        ) -> Result<(PlaybackProducer, Self::Stream), AudioOutputError> {
            self.state.open_count.set(self.state.open_count.get() + 1);
            *self.state.last_src_format.borrow_mut() = Some(src_format);
            if let Some(err) = self.state.fail_with.borrow().clone() {
                return Err(err);
            }
            *self.state.last_flags.borrow_mut() = Some(flags);
            let (producer, _core) = create_playback_pair(PlaybackConfig {
                src_rate: src_format.sample_rate,
                dst_rate: 48_000,
                dst_channels: 2,
                jitter,
            });
            let stream = MockStream {
                device_name: self.state.device_name.borrow().clone(),
                sample_rate: 48_000,
                channels: 2,
                dropped: Arc::clone(&self.state.dropped_count),
            };
            Ok((producer, stream))
        }
    }

    fn fmt(sample_rate: u32, channels: u16) -> AudioFormat {
        AudioFormat {
            sample_rate,
            channels,
        }
    }

    #[test]
    fn suspend_keeps_stream_warm_then_closes_after_idle_timeout_and_resumes_instantly_before_timeout()
    {
        let mock = MockState::new("Speakers");
        let mut player = AudioPlayerWithBackend::with_backend(
            AudioOutputConfig::default(),
            MockOutputBackend {
                state: mock.clone(),
            },
        );

        player.on_stream_started(fmt(44_100, 2), 0);
        assert_eq!(player.stats().state, OutputStreamState::Playing);
        assert_eq!(mock.open_count.get(), 1);

        player.on_stream_suspended(1_000);
        assert_eq!(player.stats().state, OutputStreamState::SuspendedWarm);

        player.tick(2_500);
        assert_eq!(player.stats().state, OutputStreamState::SuspendedWarm);
        assert_eq!(mock.open_count.get(), 1);
        assert_eq!(mock.dropped(), 0);

        player.on_stream_started(fmt(44_100, 2), 2_800);
        assert_eq!(player.stats().state, OutputStreamState::Playing);
        assert_eq!(mock.open_count.get(), 1);
        assert_eq!(mock.dropped(), 0);

        player.on_stream_suspended(3_000);
        assert_eq!(player.stats().state, OutputStreamState::SuspendedWarm);

        player.tick(6_001);
        assert_eq!(player.stats().state, OutputStreamState::Closed);
        assert_eq!(mock.dropped(), 1);
        assert_eq!(player.stats().device_name, None);
    }

    #[test]
    fn device_changed_flag_rebuilds_stream_on_new_default_device_and_increments_counter() {
        let mock = MockState::new("Speakers");
        let mut player = AudioPlayerWithBackend::with_backend(
            AudioOutputConfig::default(),
            MockOutputBackend {
                state: mock.clone(),
            },
        );

        player.on_stream_started(fmt(44_100, 2), 0);
        assert_eq!(player.stats().device_name.as_deref(), Some("Speakers"));
        assert_eq!(player.stats().device_rebuilds, 0);

        let old_flags = mock.flags();
        mock.set_device_name("Headset");
        old_flags.signal_device_changed();

        player.tick(1_000);
        let stats = player.stats();
        assert_eq!(stats.state, OutputStreamState::Playing);
        assert_eq!(stats.device_name.as_deref(), Some("Headset"));
        assert_eq!(stats.device_rebuilds, 1);
        assert_eq!(mock.open_count.get(), 2);
        assert_eq!(mock.dropped(), 1);

        // Late callback on the old stream's flags must NOT rebuild the new stream.
        old_flags.signal_device_changed();
        old_flags.signal_stream_lost();
        player.tick(1_200);
        assert_eq!(player.stats().state, OutputStreamState::Playing);
        assert_eq!(player.stats().device_rebuilds, 1);
        assert_eq!(mock.open_count.get(), 2);
    }

    #[test]
    fn stream_lost_enters_recovering_and_retries_after_backoff_until_device_returns() {
        let mock = MockState::new("Speakers");
        let mut player = AudioPlayerWithBackend::with_backend(
            AudioOutputConfig::default(),
            MockOutputBackend {
                state: mock.clone(),
            },
        );

        player.on_stream_started(fmt(44_100, 2), 0);
        assert_eq!(player.stats().state, OutputStreamState::Playing);
        assert_eq!(mock.open_count.get(), 1);

        mock.set_error(Some(AudioOutputError::NoDefaultOutputDevice));
        mock.flags().signal_stream_lost();

        player.tick(100);
        assert_eq!(player.stats().state, OutputStreamState::Recovering);
        assert_eq!(mock.dropped(), 1);
        assert_eq!(mock.open_count.get(), 1);

        player.tick(400);
        assert_eq!(player.stats().state, OutputStreamState::Recovering);
        assert_eq!(mock.open_count.get(), 1);

        player.tick(600);
        assert_eq!(player.stats().state, OutputStreamState::Recovering);
        assert_eq!(
            player.stats().last_error,
            Some(AudioOutputError::NoDefaultOutputDevice)
        );
        assert_eq!(mock.open_count.get(), 2);

        mock.set_error(None);
        mock.set_device_name("Headset");
        player.tick(1_100);
        let stats = player.stats();
        assert_eq!(stats.state, OutputStreamState::Playing);
        assert_eq!(stats.device_name.as_deref(), Some("Headset"));
        assert_eq!(stats.device_rebuilds, 1);
        assert_eq!(stats.last_error, None);
        assert_eq!(mock.open_count.get(), 3);
    }

    #[test]
    fn initial_open_recovery_tracks_error_without_bumping_rebuilds_and_clears_on_close() {
        let mock = MockState::new("Headset");
        mock.set_error(Some(AudioOutputError::NoDefaultOutputDevice));
        let mut player = AudioPlayerWithBackend::with_backend(
            AudioOutputConfig::default(),
            MockOutputBackend {
                state: mock.clone(),
            },
        );

        // Closed -> Recovering on initial open failure.
        player.on_stream_started(fmt(44_100, 2), 0);
        let stats = player.stats();
        assert_eq!(stats.state, OutputStreamState::Recovering);
        assert_eq!(stats.last_error, Some(AudioOutputError::NoDefaultOutputDevice));
        assert_eq!(stats.device_rebuilds, 0);

        // Recovering -> Playing when device appears later must NOT bump device_rebuilds.
        mock.set_error(None);
        player.tick(500);
        let stats = player.stats();
        assert_eq!(stats.state, OutputStreamState::Playing);
        assert_eq!(stats.last_error, None);
        assert_eq!(stats.device_rebuilds, 0);

        // Closing after failure clears last_error as well.
        player.on_stream_closed();
        mock.set_error(Some(AudioOutputError::NoDefaultOutputDevice));
        player.on_stream_started(fmt(44_100, 2), 1_000);
        assert_eq!(
            player.stats().last_error,
            Some(AudioOutputError::NoDefaultOutputDevice)
        );
        player.on_stream_closed();
        let closed = player.stats();
        assert_eq!(closed.state, OutputStreamState::Closed);
        assert_eq!(closed.last_error, None);
        assert_eq!(closed.device_rebuilds, 0);
    }

    #[test]
    fn format_change_44100_to_48000_rebuilds_stream_and_close_drops_immediately() {
        let mock = MockState::new("Speakers");
        let mut player = AudioPlayerWithBackend::with_backend(
            AudioOutputConfig::default(),
            MockOutputBackend {
                state: mock.clone(),
            },
        );

        player.on_stream_started(fmt(44_100, 2), 0);
        assert_eq!(player.stats().src_format, Some(fmt(44_100, 2)));
        assert_eq!(mock.open_count.get(), 1);

        let samples = vec![1_000_i16; 256 * 2];
        player.push_pcm_i16(fmt(48_000, 2), &samples, 100);
        let stats = player.stats();
        assert_eq!(stats.state, OutputStreamState::Playing);
        assert_eq!(stats.src_format, Some(fmt(48_000, 2)));
        assert_eq!(stats.device_rebuilds, 1);
        assert_eq!(mock.open_count.get(), 2);
        assert_eq!(mock.dropped(), 1);
        assert_eq!(*mock.last_src_format.borrow(), Some(fmt(48_000, 2)));
        assert_eq!(stats.metrics.unwrap().frames_pushed, 256);

        player.on_stream_closed();
        let closed = player.stats();
        assert_eq!(closed.state, OutputStreamState::Closed);
        assert_eq!(closed.device_name, None);
        assert_eq!(closed.src_format, None);
        assert_eq!(mock.dropped(), 2);
    }

    #[test]
    fn xrun_flag_accumulates_without_rebuilding_stream() {
        let mock = MockState::new("Speakers");
        let mut player = AudioPlayerWithBackend::with_backend(
            AudioOutputConfig::default(),
            MockOutputBackend {
                state: mock.clone(),
            },
        );

        player.on_stream_started(fmt(44_100, 2), 0);
        let flags = mock.flags();
        flags.record_xrun();
        flags.record_xrun();
        flags.record_xrun();

        player.tick(500);
        let stats = player.stats();
        assert_eq!(stats.state, OutputStreamState::Playing);
        assert_eq!(stats.xruns, 3);
        assert_eq!(mock.open_count.get(), 1);
        assert_eq!(stats.device_rebuilds, 0);
    }

    #[test]
    fn cpal_default_output_query_smoke() {
        let host = cpal::default_host();
        if let Some(dev) = host.default_output_device() {
            let cfg = dev
                .default_output_config()
                .expect("default output device should expose a default output config");
            let name = dev.to_string();
            eprintln!(
                "cpal default output: name={name:?}, rate={} Hz, channels={}, format={:?}",
                cfg.sample_rate(),
                cfg.channels(),
                cfg.sample_format()
            );
            assert!(cfg.sample_rate() > 0);
            assert!(cfg.channels() > 0);
        } else {
            eprintln!("cpal default output: None (skipping in headless environment)");
        }
    }
}
