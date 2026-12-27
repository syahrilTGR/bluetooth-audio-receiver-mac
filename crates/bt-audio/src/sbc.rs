use bt_classic_sbc::{Decoder, Error as CodecError, MAX_PCM_SAMPLES};
use thiserror::Error;

/// Decoded PCM audio format derived from an SBC frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Cumulative counters for SBC stream decoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeStats {
    pub frames_decoded: u64,
    pub frames_dropped: u64,
    pub samples_produced: u64,
}

/// Errors produced while decoding an SBC frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum SbcDecodeError {
    #[error("SBC codec error: {0}")]
    Codec(#[from] CodecError),
}

/// Stateful streaming wrapper over [`bt_classic_sbc::Decoder`].
pub struct SbcStreamDecoder {
    decoder: Decoder,
    stats: DecodeStats,
}

impl Default for SbcStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SbcStreamDecoder {
    pub fn new() -> Self {
        Self {
            decoder: Decoder::new(),
            stats: DecodeStats::default(),
        }
    }

    pub fn decode_frame(
        &mut self,
        frame: &[u8],
        out: &mut Vec<i16>,
    ) -> Result<AudioFormat, SbcDecodeError> {
        let mut scratch = [0i16; MAX_PCM_SAMPLES];
        match self.decoder.decode(frame, &mut scratch) {
            Ok(info) => {
                out.extend_from_slice(&scratch[..info.samples]);
                self.stats.frames_decoded = self.stats.frames_decoded.saturating_add(1);
                self.stats.samples_produced = self
                    .stats
                    .samples_produced
                    .saturating_add(info.samples as u64);
                Ok(AudioFormat {
                    sample_rate: info.config.frequency.hertz(),
                    channels: info.config.channels() as u16,
                })
            }
            Err(err) => {
                self.stats.frames_dropped = self.stats.frames_dropped.saturating_add(1);
                Err(err.into())
            }
        }
    }

    pub fn record_drop(&mut self, count: u64) {
        self.stats.frames_dropped = self.stats.frames_dropped.saturating_add(count);
    }

    pub fn reset(&mut self) {
        self.decoder.reset();
    }

    pub fn stats(&self) -> DecodeStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_classic_sbc::{
        AllocationMethod, Blocks, ChannelMode, Config, Encoder, SamplingFrequency, Subbands,
        MAX_FRAME_LEN,
    };
    use std::f64::consts::TAU;

    fn sine_frames(config: Config, frame_count: usize, freq_left: f64, freq_right: f64) -> Vec<u8> {
        let mut encoder = Encoder::new(config).expect("valid SBC config");
        let channels = config.channels();
        let pcm_frames = config.pcm_frames();
        let sample_rate = config.frequency.hertz() as f64;
        let mut pcm = vec![0i16; config.pcm_samples()];
        let mut frame_buf = [0u8; MAX_FRAME_LEN];
        let mut encoded = Vec::new();
        let amplitude = 16_000.0;

        for frame_idx in 0..frame_count {
            for sample_idx in 0..pcm_frames {
                let t = (frame_idx * pcm_frames + sample_idx) as f64 / sample_rate;
                let left = (amplitude * (TAU * freq_left * t).sin()) as i16;
                if channels == 1 {
                    pcm[sample_idx] = left;
                } else {
                    let right = (amplitude * (TAU * freq_right * t).sin()) as i16;
                    pcm[sample_idx * 2] = left;
                    pcm[sample_idx * 2 + 1] = right;
                }
            }
            let len = encoder
                .encode(&pcm, &mut frame_buf)
                .expect("encode SBC frame");
            encoded.extend_from_slice(&frame_buf[..len]);
        }
        encoded
    }

    fn rms(samples: &[i16]) -> f64 {
        let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum_sq / samples.len() as f64).sqrt()
    }

    #[test]
    fn sbc_round_trip_joint_stereo_44100_stereo_48000_and_mono() {
        let cases = [
            Config {
                frequency: SamplingFrequency::Hz44100,
                channel_mode: ChannelMode::JointStereo,
                blocks: Blocks::Sixteen,
                subbands: Subbands::Eight,
                allocation: AllocationMethod::Loudness,
                bitpool: 53,
            },
            Config {
                frequency: SamplingFrequency::Hz48000,
                channel_mode: ChannelMode::Stereo,
                blocks: Blocks::Sixteen,
                subbands: Subbands::Eight,
                allocation: AllocationMethod::Loudness,
                bitpool: 51,
            },
            Config {
                frequency: SamplingFrequency::Hz44100,
                channel_mode: ChannelMode::Mono,
                blocks: Blocks::Sixteen,
                subbands: Subbands::Eight,
                allocation: AllocationMethod::Snr,
                bitpool: 35,
            },
        ];

        let num_frames = 8;
        for config in cases {
            let encoded = sine_frames(config, num_frames, 440.0, 660.0);
            let frame_len = config.frame_len();
            assert_eq!(encoded.len(), frame_len * num_frames);

            let mut decoder = SbcStreamDecoder::new();
            let mut decoded = Vec::new();
            let expected_format = AudioFormat {
                sample_rate: config.frequency.hertz(),
                channels: config.channels() as u16,
            };

            for chunk in encoded.chunks_exact(frame_len) {
                let fmt = decoder
                    .decode_frame(chunk, &mut decoded)
                    .expect("decode valid SBC frame");
                assert_eq!(fmt, expected_format);
            }

            let stats = decoder.stats();
            let expected_samples = (num_frames * config.pcm_samples()) as u64;
            assert_eq!(stats.frames_decoded, num_frames as u64);
            assert_eq!(stats.frames_dropped, 0);
            assert_eq!(stats.samples_produced, expected_samples);
            assert_eq!(decoded.len() as u64, expected_samples);

            let signal_rms = rms(&decoded);
            assert!(
                signal_rms > 1000.0,
                "expected RMS > 1000 for {config:?}, got {signal_rms}"
            );
        }
    }

    #[test]
    fn corrupt_crc_frame_drops_and_recovers_next_frame() {
        let config = Config {
            frequency: SamplingFrequency::Hz44100,
            channel_mode: ChannelMode::JointStereo,
            blocks: Blocks::Sixteen,
            subbands: Subbands::Eight,
            allocation: AllocationMethod::Loudness,
            bitpool: 53,
        };
        let mut encoded = sine_frames(config, 3, 440.0, 660.0);
        let frame_len = config.frame_len();

        // Flip 1 bit in CRC byte of middle frame.
        encoded[frame_len + 3] ^= 0x01;

        let mut decoder = SbcStreamDecoder::new();
        let mut out = Vec::new();

        let fmt0 = decoder
            .decode_frame(&encoded[0..frame_len], &mut out)
            .expect("frame 0 decodes");
        assert_eq!(
            fmt0,
            AudioFormat {
                sample_rate: 44_100,
                channels: 2,
            }
        );

        let err = decoder
            .decode_frame(&encoded[frame_len..2 * frame_len], &mut out)
            .expect_err("corrupt CRC frame must fail");
        assert_eq!(err, SbcDecodeError::Codec(CodecError::BadCrc));
        assert_eq!(out.len(), config.pcm_samples());

        let stats_mid = decoder.stats();
        assert_eq!(stats_mid.frames_decoded, 1);
        assert_eq!(stats_mid.frames_dropped, 1);
        assert_eq!(stats_mid.samples_produced, config.pcm_samples() as u64);

        let fmt2 = decoder
            .decode_frame(&encoded[2 * frame_len..3 * frame_len], &mut out)
            .expect("frame 2 recovers cleanly");
        assert_eq!(fmt2, fmt0);

        let stats_end = decoder.stats();
        assert_eq!(stats_end.frames_decoded, 2);
        assert_eq!(stats_end.frames_dropped, 1);
        assert_eq!(
            stats_end.samples_produced,
            (config.pcm_samples() * 2) as u64
        );
    }

    #[test]
    fn reset_clears_synthesis_filter_deterministically() {
        let config = Config {
            frequency: SamplingFrequency::Hz44100,
            channel_mode: ChannelMode::JointStereo,
            blocks: Blocks::Sixteen,
            subbands: Subbands::Eight,
            allocation: AllocationMethod::Loudness,
            bitpool: 53,
        };
        let encoded = sine_frames(config, 2, 440.0, 660.0);
        let frame_len = config.frame_len();
        let frame0 = &encoded[0..frame_len];
        let frame1 = &encoded[frame_len..2 * frame_len];

        let mut reused = SbcStreamDecoder::new();
        let mut scratch = Vec::new();
        reused.decode_frame(frame0, &mut scratch).unwrap();
        reused.decode_frame(frame1, &mut scratch).unwrap();

        reused.reset();
        let mut after_reset = Vec::new();
        reused.decode_frame(frame0, &mut after_reset).unwrap();

        let mut fresh = SbcStreamDecoder::new();
        let mut from_fresh = Vec::new();
        fresh.decode_frame(frame0, &mut from_fresh).unwrap();

        assert_eq!(after_reset, from_fresh);
    }

    #[test]
    fn record_drop_updates_dropped_counter() {
        let mut decoder = SbcStreamDecoder::new();
        decoder.record_drop(3);
        decoder.record_drop(2);
        assert_eq!(decoder.stats().frames_dropped, 5);
        assert_eq!(decoder.stats().frames_decoded, 0);
        assert_eq!(decoder.stats().samples_produced, 0);
    }
}
