use std::path::{Path, PathBuf};

use bt_audio::{
    AudioFormat, AudioOutputConfig, AudioOutputError, AudioPlayerStats, AudioPlayerWithBackend,
    CpalOutputBackend, DecodeStats, OutputBackend, OutputStreamState, SbcStreamDecoder, WavWriter,
};
use bt_core::avdtp::codec::SbcCodecInfo;
use bt_core::avdtp::media::parse_a2dp_sbc_packet;

/// Log decoded media and audio playback summary every N received RTP packets.
pub const MEDIA_STATS_LOG_INTERVAL: u64 = 100;

/// Format an SBC codec configuration for human-readable diagnostic logs.
pub fn format_sbc_config(config: SbcCodecInfo) -> String {
    let freq = match config.frequency_mask {
        0x08 => "16kHz",
        0x04 => "32kHz",
        0x02 => "44.1kHz",
        0x01 => "48kHz",
        _ => "unknownHz",
    };
    let ch = match config.channel_mode_mask {
        0x08 => "Mono",
        0x04 => "DualChannel",
        0x02 => "Stereo",
        0x01 => "JointStereo",
        _ => "unknownCh",
    };
    let blocks = match config.block_len_mask {
        0x08 => "4blk",
        0x04 => "8blk",
        0x02 => "12blk",
        0x01 => "16blk",
        _ => "unknownBlk",
    };
    let subbands = match config.subbands_mask {
        0x02 => "4sb",
        0x01 => "8sb",
        _ => "unknownSb",
    };
    let alloc = match config.allocation_mask {
        0x02 => "SNR",
        0x01 => "Loudness",
        _ => "unknownAlloc",
    };
    format!(
        "{freq} {ch} {blocks} {subbands} {alloc} bp={}..{}",
        config.min_bitpool, config.max_bitpool
    )
}

/// Map a single-bit SBC codec configuration mask to [`AudioFormat`].
pub fn sbc_config_to_audio_format(config: SbcCodecInfo) -> Option<AudioFormat> {
    let sample_rate = match config.frequency_mask {
        0x08 => 16_000,
        0x04 => 32_000,
        0x02 => 44_100,
        0x01 => 48_000,
        _ => return None,
    };
    let channels = match config.channel_mode_mask {
        0x08 => 1,
        0x04 | 0x02 | 0x01 => 2,
        _ => return None,
    };
    Some(AudioFormat {
        sample_rate,
        channels,
    })
}

fn rotated_wav_path(base: &Path, format: AudioFormat, segment_index: u32) -> PathBuf {
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("recording");
    let ext = base
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("wav");
    let filename = format!(
        "{stem}-{}hz-{}ch-{segment_index}.{ext}",
        format.sample_rate, format.channels
    );
    match base.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
    }
}

/// Extracts `(fill_ms, target_ms, rate_ppm, underruns, overrun_drops, overrun_skips)`
/// from [`AudioPlayerStats`], defaulting to zeros when no stream metrics are active.
pub fn metrics_summary(stats: &AudioPlayerStats) -> (f64, f64, i32, u64, u64, u64) {
    match stats.metrics {
        Some(m) => (
            m.fill_ms,
            m.target_ms,
            m.rate_ppm,
            m.underruns,
            m.overrun_drops,
            m.overrun_skips,
        ),
        None => (0.0, 0.0, 0, 0, 0, 0),
    }
}

/// Combined SBC decoder, optional WAV recorder, and real-time audio player.
pub struct MediaPipelineWithBackend<B: OutputBackend> {
    decoder: SbcStreamDecoder,
    audio: AudioPlayerWithBackend<B>,
    audio_enabled: bool,
    last_logged_audio_error: Option<AudioOutputError>,
    base_wav_path: Option<PathBuf>,
    writer: Option<WavWriter>,
    current_format: Option<AudioFormat>,
    segment_index: u32,
    packets_received: u64,
    packets_since_log: u64,
    parse_errors: u64,
    decode_errors: u64,
    writer_failed: bool,
    pcm_buf: Vec<i16>,
}

/// Default [`MediaPipelineWithBackend`] backed by CoreAudio via `cpal`.
pub type MediaPipeline = MediaPipelineWithBackend<CpalOutputBackend>;

impl MediaPipelineWithBackend<CpalOutputBackend> {
    pub fn new(wav_path: Option<PathBuf>, audio_enabled: bool) -> Self {
        Self::with_backend(wav_path, audio_enabled, CpalOutputBackend)
    }
}

impl<B: OutputBackend> MediaPipelineWithBackend<B> {
    pub fn with_backend(wav_path: Option<PathBuf>, audio_enabled: bool, backend: B) -> Self {
        Self {
            decoder: SbcStreamDecoder::new(),
            audio: AudioPlayerWithBackend::with_backend(AudioOutputConfig::default(), backend),
            audio_enabled,
            last_logged_audio_error: None,
            base_wav_path: wav_path,
            writer: None,
            current_format: None,
            segment_index: 0,
            packets_received: 0,
            packets_since_log: 0,
            parse_errors: 0,
            decode_errors: 0,
            writer_failed: false,
            pcm_buf: Vec::new(),
        }
    }

    pub fn set_wav_path(&mut self, path: Option<PathBuf>) {
        self.finalize_writer();
        self.base_wav_path = path;
        self.current_format = None;
        self.segment_index = 0;
        self.writer_failed = false;
    }

    pub fn set_audio_enabled(&mut self, enabled: bool) {
        self.audio_enabled = enabled;
        if !enabled {
            self.audio.on_stream_closed();
            self.last_logged_audio_error = None;
        }
    }

    pub fn is_audio_enabled(&self) -> bool {
        self.audio_enabled
    }

    pub fn on_stream_configured(&mut self, config: SbcCodecInfo) {
        if let Some(format) = sbc_config_to_audio_format(config) {
            tracing::debug!(
                sample_rate = format.sample_rate,
                channels = format.channels,
                "media pipeline configured"
            );
        } else {
            tracing::warn!(
                sbc = %format_sbc_config(config),
                "AVDTP stream configured with unmapped SBC mask"
            );
        }
    }

    pub fn on_stream_started(&mut self, config: SbcCodecInfo, now_ms: u64) {
        if !self.audio_enabled {
            return;
        }
        if let Some(format) = sbc_config_to_audio_format(config) {
            self.audio.on_stream_started(format, now_ms);
            self.sync_audio_error_log();
        } else {
            tracing::warn!(
                sbc = %format_sbc_config(config),
                "AVDTP stream started with unmapped SBC mask; deferring audio open to first decoded frame"
            );
        }
    }

    pub fn on_media_packet(&mut self, payload: &[u8], now_ms: u64) {
        self.packets_received = self.packets_received.saturating_add(1);
        self.packets_since_log = self.packets_since_log.saturating_add(1);

        let packet = match parse_a2dp_sbc_packet(payload) {
            Ok(packet) => packet,
            Err(err) => {
                self.parse_errors = self.parse_errors.saturating_add(1);
                self.decoder.record_drop(1);
                tracing::warn!(error = %err, len = payload.len(), "failed to parse RTP/SBC media packet");
                self.maybe_log_stats();
                return;
            }
        };

        for frame in packet.frames {
            self.pcm_buf.clear();
            match self.decoder.decode_frame(frame, &mut self.pcm_buf) {
                Ok(format) => {
                    if self.base_wav_path.is_some() {
                        self.ensure_writer(format);
                        if let Some(writer) = self.writer.as_mut() {
                            if let Err(err) = writer.write_samples(&self.pcm_buf) {
                                let path = writer.path().to_path_buf();
                                tracing::error!(
                                    error = %err,
                                    path = %path.display(),
                                    "failed to write PCM samples to WAV; closing file"
                                );
                                self.finalize_writer();
                                self.writer_failed = true;
                            }
                        }
                    } else {
                        self.current_format = Some(format);
                    }

                    if self.audio_enabled {
                        self.audio.push_pcm_i16(format, &self.pcm_buf, now_ms);
                    }
                }
                Err(err) => {
                    self.decode_errors = self.decode_errors.saturating_add(1);
                    tracing::warn!(error = %err, len = frame.len(), "failed to decode SBC frame");
                }
            }
        }

        if self.audio_enabled {
            self.sync_audio_error_log();
        }

        self.maybe_log_stats();
    }

    pub fn on_stream_suspended(&mut self, now_ms: u64) {
        self.reset_decoder_and_wav();
        self.audio.on_stream_suspended(now_ms);
        if self.audio.stats().state == OutputStreamState::Closed {
            self.last_logged_audio_error = None;
        }
    }

    pub fn on_stream_closed(&mut self) {
        self.reset_decoder_and_wav();
        self.audio.on_stream_closed();
        self.last_logged_audio_error = None;
    }

    pub fn tick(&mut self, now_ms: u64) {
        self.audio.tick(now_ms);
        self.sync_audio_error_log();
    }

    pub fn finish(&mut self) {
        self.on_stream_closed();
    }

    pub fn decode_stats(&self) -> DecodeStats {
        self.decoder.stats()
    }

    pub fn audio_stats(&self) -> AudioPlayerStats {
        self.audio.stats()
    }

    pub fn active_wav_path(&self) -> Option<&Path> {
        self.writer
            .as_ref()
            .map(WavWriter::path)
            .or(self.base_wav_path.as_deref())
    }

    fn reset_decoder_and_wav(&mut self) {
        self.decoder.reset();
        self.finalize_writer();
        self.current_format = None;
        self.packets_since_log = 0;
        self.writer_failed = false;
    }

    fn ensure_writer(&mut self, format: AudioFormat) {
        if self.base_wav_path.is_none() {
            return;
        }
        if self.current_format == Some(format) && (self.writer.is_some() || self.writer_failed) {
            return;
        }
        if self.current_format != Some(format) {
            self.finalize_writer();
            self.writer_failed = false;
            self.current_format = Some(format);
        }
        if self.writer_failed || self.writer.is_some() {
            return;
        }

        let Some(base) = self.base_wav_path.as_deref() else {
            return;
        };
        let target_path = if self.segment_index == 0 {
            base.to_path_buf()
        } else {
            rotated_wav_path(base, format, self.segment_index)
        };
        self.segment_index = self.segment_index.saturating_add(1);

        match WavWriter::create(&target_path, format) {
            Ok(writer) => {
                tracing::info!(
                    path = %writer.path().display(),
                    sample_rate = format.sample_rate,
                    channels = format.channels,
                    "opened WAV recording file"
                );
                self.writer = Some(writer);
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    path = %target_path.display(),
                    "failed to create WAV recording file"
                );
                self.writer_failed = true;
            }
        }
    }

    fn finalize_writer(&mut self) {
        if let Some(writer) = self.writer.take() {
            let path = writer.path().to_path_buf();
            let format = writer.format();
            match writer.finalize() {
                Ok(samples) => {
                    tracing::info!(
                        path = %path.display(),
                        sample_rate = format.sample_rate,
                        channels = format.channels,
                        samples,
                        "finalized WAV recording file"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        path = %path.display(),
                        "failed to finalize WAV recording file"
                    );
                }
            }
        }
    }

    fn sync_audio_error_log(&mut self) {
        let current = self.audio.stats().last_error;
        if current == self.last_logged_audio_error {
            return;
        }
        match &current {
            Some(err) => {
                tracing::warn!(error = %err, "audio output stream open/rebuild failed; will retry");
            }
            None => {
                tracing::info!("audio output stream recovered");
            }
        }
        self.last_logged_audio_error = current;
    }

    fn maybe_log_stats(&mut self) {
        if self.packets_since_log >= MEDIA_STATS_LOG_INTERVAL {
            self.packets_since_log = 0;
            let stats = self.decoder.stats();
            let audio_stats = self.audio.stats();
            let (
                jitter_fill_ms,
                jitter_target_ms,
                drift_ppm,
                underruns,
                overrun_drops,
                overrun_skips,
            ) = metrics_summary(&audio_stats);
            let format = match self.current_format {
                Some(fmt) => format!("{}Hz/{}ch", fmt.sample_rate, fmt.channels),
                None => "none".to_owned(),
            };
            let wav_path = self
                .active_wav_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "none".to_owned());
            tracing::info!(
                packets = self.packets_received,
                frames_decoded = stats.frames_decoded,
                frames_dropped = stats.frames_dropped,
                samples_produced = stats.samples_produced,
                parse_errors = self.parse_errors,
                decode_errors = self.decode_errors,
                format = %format,
                wav_path = %wav_path,
                audio_enabled = self.audio_enabled,
                audio_state = ?audio_stats.state,
                jitter_fill_ms = format_args!("{jitter_fill_ms:.1}"),
                jitter_target_ms = format_args!("{jitter_target_ms:.1}"),
                drift_ppm,
                underruns,
                overrun_drops,
                overrun_skips,
                xruns = audio_stats.xruns,
                device_rebuilds = audio_stats.device_rebuilds,
                "AVDTP media stats"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bt_audio::{
        ActiveOutputStream, AudioOutputError, JitterConfig, OutputControlFlags, OutputStreamState,
        PlaybackConfig, PlaybackProducer, create_playback_pair,
    };
    use bt_core::avdtp::codec::{
        CODEC_TYPE_SBC, MEDIA_TYPE_AUDIO, MessageType, SbcCodecInfo, ServiceCapability, SignalId,
        SignalingMessage, encode_capabilities, encode_signaling,
    };
    use bt_core::avdtp::{AvdtpAction, AvdtpManager, LOCAL_SINK_SEID, SepState};
    use bt_core::types::ConnHandle;

    use super::*;

    struct MockStream {
        device_name: String,
        sample_rate: u32,
        channels: u16,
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

    struct MockBackend {
        open_calls: Arc<AtomicUsize>,
    }

    impl MockBackend {
        fn new() -> (Self, Arc<AtomicUsize>) {
            let open_calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    open_calls: Arc::clone(&open_calls),
                },
                open_calls,
            )
        }
    }

    impl OutputBackend for MockBackend {
        type Stream = MockStream;

        fn open_stream(
            &mut self,
            src_format: AudioFormat,
            jitter: JitterConfig,
            _flags: Arc<OutputControlFlags>,
        ) -> Result<(PlaybackProducer, Self::Stream), AudioOutputError> {
            self.open_calls.fetch_add(1, Ordering::Relaxed);
            let (producer, _core) = create_playback_pair(PlaybackConfig {
                src_rate: src_format.sample_rate,
                dst_rate: 48_000,
                dst_channels: 2,
                jitter,
            });
            Ok((
                producer,
                MockStream {
                    device_name: "Mock Output".to_owned(),
                    sample_rate: 48_000,
                    channels: 2,
                },
            ))
        }
    }

    fn sbc_crc8(bytes: &[u8], trailing_bits: usize) -> u8 {
        let mut crc = 0x0Fu8;
        for &b in bytes {
            for bit in (0..8).rev() {
                let data_bit = (b >> bit) & 1;
                let msb = (crc >> 7) & 1;
                crc <<= 1;
                if (msb ^ data_bit) != 0 {
                    crc ^= 0x1D;
                }
            }
        }
        for _ in 0..trailing_bits {
            let msb = (crc >> 7) & 1;
            crc <<= 1;
            if msb != 0 {
                crc ^= 0x1D;
            }
        }
        crc
    }

    /// Builds a valid silent SBC frame (16 blocks, 8 subbands, Loudness) for unit tests.
    fn make_silent_sbc_frame(freq_bits: u8, channel_mode_bits: u8, bitpool: u8) -> Vec<u8> {
        let settings = (freq_bits << 6) | (0x03 << 4) | (channel_mode_bits << 2) | 0x01;
        let subbands = 8usize;
        let blocks = 16usize;
        let body_len = match channel_mode_bits {
            0 => (4 * subbands) / 8 + (blocks * bitpool as usize).div_ceil(8),
            1 => (4 * subbands * 2) / 8 + (blocks * 2 * bitpool as usize).div_ceil(8),
            2 => (4 * subbands * 2) / 8 + (blocks * bitpool as usize).div_ceil(8),
            3 => (4 * subbands * 2) / 8 + (subbands + blocks * bitpool as usize).div_ceil(8),
            _ => unreachable!(),
        };
        let mut frame = vec![0u8; 4 + body_len];
        frame[0] = 0x9C;
        frame[1] = settings;
        frame[2] = bitpool;
        let crc_full_bytes = match channel_mode_bits {
            0 => 4,
            1 | 2 => 8,
            3 => 9,
            _ => unreachable!(),
        };
        let mut crc_slice = Vec::with_capacity(2 + crc_full_bytes);
        crc_slice.extend_from_slice(&frame[1..3]);
        crc_slice.extend_from_slice(&frame[4..4 + crc_full_bytes]);
        frame[3] = sbc_crc8(&crc_slice, 0);
        frame
    }

    fn make_rtp_sbc_packet(seq: u16, frames: &[Vec<u8>]) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.push(0x80);
        pkt.push(96);
        pkt.extend_from_slice(&seq.to_be_bytes());
        pkt.extend_from_slice(&(u32::from(seq) * 128).to_be_bytes());
        pkt.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        pkt.push((frames.len() & 0x0F) as u8);
        for f in frames {
            pkt.extend_from_slice(f);
        }
        pkt
    }

    fn read_wav_header_info(path: &Path) -> (u32, u16, u32, usize) {
        let bytes = std::fs::read(path).expect("read WAV file");
        assert!(bytes.len() >= 44, "WAV shorter than 44-byte header");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(&bytes[36..40], b"data");
        let riff_size = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let channels = u16::from_le_bytes(bytes[22..24].try_into().unwrap());
        let sample_rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let data_size = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        assert_eq!(riff_size, 36 + data_size);
        assert_eq!(bytes.len() - 44, data_size as usize);
        (sample_rate, channels, data_size, bytes.len())
    }

    fn temp_test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bt-receiver-m4-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_sbc(freq_mask: u8, ch_mask: u8) -> SbcCodecInfo {
        SbcCodecInfo {
            frequency_mask: freq_mask,
            channel_mode_mask: ch_mask,
            block_len_mask: 0x01,
            subbands_mask: 0x01,
            allocation_mask: 0x01,
            min_bitpool: 2,
            max_bitpool: 53,
        }
    }

    #[test]
    fn sbc_config_to_audio_format_maps_valid_masks_and_rejects_unknown() {
        assert_eq!(
            sbc_config_to_audio_format(sample_sbc(0x08, 0x08)),
            Some(AudioFormat {
                sample_rate: 16_000,
                channels: 1,
            })
        );
        assert_eq!(
            sbc_config_to_audio_format(sample_sbc(0x04, 0x04)),
            Some(AudioFormat {
                sample_rate: 32_000,
                channels: 2,
            })
        );
        assert_eq!(
            sbc_config_to_audio_format(sample_sbc(0x02, 0x02)),
            Some(AudioFormat {
                sample_rate: 44_100,
                channels: 2,
            })
        );
        assert_eq!(
            sbc_config_to_audio_format(sample_sbc(0x01, 0x01)),
            Some(AudioFormat {
                sample_rate: 48_000,
                channels: 2,
            })
        );
        assert_eq!(sbc_config_to_audio_format(sample_sbc(0x00, 0x01)), None);
        assert_eq!(sbc_config_to_audio_format(sample_sbc(0x02, 0x00)), None);
        assert_eq!(sbc_config_to_audio_format(sample_sbc(0x03, 0x01)), None);
        assert_eq!(sbc_config_to_audio_format(sample_sbc(0x02, 0x03)), None);
    }

    #[test]
    fn media_pipeline_decodes_to_wav_and_audio_simultaneously_rotates_format_and_suspends_cleanly()
    {
        let tmp_dir = temp_test_dir("simultaneous");
        let base_wav = tmp_dir.join("out.wav");

        let handle = ConnHandle::new(0x0042);
        let sig_cid = 0x0040;
        let media_cid = 0x0041;
        let mut avdtp = AvdtpManager::new();
        let (backend, open_calls) = MockBackend::new();
        let mut pipeline = MediaPipelineWithBackend::with_backend(Some(base_wav.clone()), true, backend);

        assert!(pipeline.is_audio_enabled());
        assert!(avdtp.on_channel_opened(handle, sig_cid, 0).is_empty());

        let cfg_44k = sample_sbc(0x02, 0x01);
        let mut set_cfg_params = vec![LOCAL_SINK_SEID << 2, 1 << 2];
        set_cfg_params.extend_from_slice(&encode_capabilities(&[
            ServiceCapability::MediaTransport,
            ServiceCapability::MediaCodec {
                media_type: MEDIA_TYPE_AUDIO,
                codec_type: CODEC_TYPE_SBC,
                info: cfg_44k.encode().to_vec(),
            },
        ]));
        for action in avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 1,
                message_type: MessageType::Command,
                signal_id: SignalId::SetConfiguration,
                params: set_cfg_params,
            }),
        ) {
            if let AvdtpAction::StreamConfigured { config, .. } = action {
                pipeline.on_stream_configured(config);
            }
        }
        let _ = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 2,
                message_type: MessageType::Command,
                signal_id: SignalId::Open,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        );
        assert!(avdtp.on_channel_opened(handle, media_cid, 10).is_empty());
        for action in avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 3,
                message_type: MessageType::Command,
                signal_id: SignalId::Start,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        ) {
            if let AvdtpAction::StreamStarted { config, .. } = action {
                pipeline.on_stream_started(config, 20);
            }
        }
        assert_eq!(avdtp.sep_state(handle), SepState::Streaming);
        assert_eq!(pipeline.audio_stats().state, OutputStreamState::Playing);
        assert_eq!(open_calls.load(Ordering::Relaxed), 1);

        let pkt_44k = make_rtp_sbc_packet(1, &[make_silent_sbc_frame(0b10, 0b11, 35)]);
        let actions_44k = avdtp.on_channel_data(handle, media_cid, &pkt_44k);
        assert!(actions_44k
            .iter()
            .any(|a| matches!(a, AvdtpAction::MediaPacket { .. })));
        for action in actions_44k {
            if let AvdtpAction::MediaPacket { payload, .. } = action {
                pipeline.on_media_packet(&payload, 30);
            }
        }
        assert_eq!(pipeline.decode_stats().frames_decoded, 1);
        assert!(
            pipeline
                .audio_stats()
                .metrics
                .expect("audio metrics present")
                .frames_pushed
                > 0
        );

        let suspend_actions = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 4,
                message_type: MessageType::Command,
                signal_id: SignalId::Suspend,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        );
        assert!(suspend_actions
            .iter()
            .any(|a| matches!(a, AvdtpAction::StreamSuspended { .. })));
        pipeline.on_stream_suspended(40);
        assert!(pipeline.writer.is_none());
        assert_eq!(
            pipeline.audio_stats().state,
            OutputStreamState::SuspendedWarm
        );

        let (rate1, ch1, data1, _) = read_wav_header_info(&base_wav);
        assert_eq!(rate1, 44_100);
        assert_eq!(ch1, 2);
        assert!(data1 > 0);

        let cfg_48k = SbcCodecInfo {
            max_bitpool: 51,
            ..sample_sbc(0x01, 0x02)
        };
        let mut reconf_params = vec![LOCAL_SINK_SEID << 2];
        reconf_params.extend_from_slice(&encode_capabilities(&[ServiceCapability::MediaCodec {
            media_type: MEDIA_TYPE_AUDIO,
            codec_type: CODEC_TYPE_SBC,
            info: cfg_48k.encode().to_vec(),
        }]));
        for action in avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 5,
                message_type: MessageType::Command,
                signal_id: SignalId::Reconfigure,
                params: reconf_params,
            }),
        ) {
            if let AvdtpAction::StreamConfigured { config, .. } = action {
                pipeline.on_stream_configured(config);
            }
        }
        for action in avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 6,
                message_type: MessageType::Command,
                signal_id: SignalId::Start,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        ) {
            if let AvdtpAction::StreamStarted { config, .. } = action {
                pipeline.on_stream_started(config, 50);
            }
        }

        let pkt_48k = make_rtp_sbc_packet(2, &[make_silent_sbc_frame(0b11, 0b10, 35)]);
        for action in avdtp.on_channel_data(handle, media_cid, &pkt_48k) {
            if let AvdtpAction::MediaPacket { payload, .. } = action {
                pipeline.on_media_packet(&payload, 60);
            }
        }
        assert_eq!(pipeline.decode_stats().frames_decoded, 2);
        assert_eq!(pipeline.audio_stats().state, OutputStreamState::Playing);
        assert_eq!(open_calls.load(Ordering::Relaxed), 2);
        assert!(
            pipeline
                .audio_stats()
                .metrics
                .expect("audio metrics present")
                .frames_pushed
                > 0
        );

        pipeline.on_stream_closed();
        assert_eq!(pipeline.audio_stats().state, OutputStreamState::Closed);

        let rotated_wav = tmp_dir.join("out-48000hz-2ch-1.wav");
        assert!(rotated_wav.exists(), "rotated 48kHz WAV must exist");
        let (rate2, ch2, data2, _) = read_wav_header_info(&rotated_wav);
        assert_eq!(rate2, 48_000);
        assert_eq!(ch2, 2);
        assert!(data2 > 0);

        let (rate1_after, ch1_after, data1_after, _) = read_wav_header_info(&base_wav);
        assert_eq!((rate1_after, ch1_after, data1_after), (44_100, 2, data1));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn media_pipeline_audio_off_closes_output_while_continuing_wav_recording() {
        let tmp_dir = temp_test_dir("audio-off");
        let wav_path = tmp_dir.join("rec.wav");
        let (backend, open_calls) = MockBackend::new();
        let mut pipeline =
            MediaPipelineWithBackend::with_backend(Some(wav_path.clone()), true, backend);

        pipeline.on_stream_started(sample_sbc(0x02, 0x01), 0);
        let pkt1 = make_rtp_sbc_packet(1, &[make_silent_sbc_frame(0b10, 0b11, 35)]);
        pipeline.on_media_packet(&pkt1, 10);
        assert_eq!(pipeline.audio_stats().state, OutputStreamState::Playing);
        assert_eq!(open_calls.load(Ordering::Relaxed), 1);
        assert_eq!(pipeline.decode_stats().frames_decoded, 1);

        pipeline.set_audio_enabled(false);
        assert!(!pipeline.is_audio_enabled());
        assert_eq!(pipeline.audio_stats().state, OutputStreamState::Closed);

        let pkt2 = make_rtp_sbc_packet(2, &[make_silent_sbc_frame(0b10, 0b11, 35)]);
        pipeline.on_media_packet(&pkt2, 20);
        assert_eq!(pipeline.audio_stats().state, OutputStreamState::Closed);
        assert_eq!(open_calls.load(Ordering::Relaxed), 1);
        assert_eq!(pipeline.decode_stats().frames_decoded, 2);

        pipeline.finish();
        let (rate, channels, data_size, _) = read_wav_header_info(&wav_path);
        assert_eq!(rate, 44_100);
        assert_eq!(channels, 2);
        // Two 16-block x 8-subband stereo i16 frames = 2 * 128 * 2 * 2 = 1024 bytes.
        assert_eq!(data_size, 1024);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
