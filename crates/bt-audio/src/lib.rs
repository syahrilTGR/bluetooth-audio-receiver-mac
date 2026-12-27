pub mod engine;
pub mod jitter;
pub mod output;
pub mod resampler;
pub mod sbc;
pub mod wav;

pub use engine::{
    FADE_DURATION_MS, PlaybackConfig, PlaybackCore, PlaybackMetrics, PlaybackProducer,
    RING_BUFFER_CAPACITY_FRAMES, StereoFrame, create_playback_pair,
};
pub use jitter::{JitterConfig, JitterController, JitterMode, JitterSnapshot, JitterUpdate};
pub use output::{
    ActiveOutputStream, AudioOutputConfig, AudioOutputError, AudioPlayer, AudioPlayerStats,
    AudioPlayerWithBackend, CpalOutputBackend, CpalOutputStream, DEFAULT_RECOVERY_RETRY_MS,
    DEFAULT_SUSPEND_IDLE_CLOSE_MS, OutputBackend, OutputControlFlags, OutputStreamState,
};
pub use resampler::HermiteResampler;
pub use sbc::{AudioFormat, DecodeStats, SbcDecodeError, SbcStreamDecoder};
pub use wav::WavWriter;
