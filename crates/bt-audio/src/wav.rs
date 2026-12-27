use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::sbc::AudioFormat;

const WAV_HEADER_LEN: u32 = 44;
const PCM_FMT_CHUNK_SIZE: u32 = 16;
const PCM_AUDIO_FORMAT: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const BYTES_PER_SAMPLE: u16 = 2;
const RIFF_SIZE_OFFSET: u64 = 4;
const DATA_SIZE_OFFSET: u64 = 40;
const WRITE_CHUNK_SAMPLES: usize = 512;

/// Zero-dependency RIFF/WAVE PCM16LE writer with header patching on finalize and drop.
pub struct WavWriter {
    file: BufWriter<File>,
    path: PathBuf,
    format: AudioFormat,
    samples_written: u64,
    finalized: bool,
}

impl WavWriter {
    pub fn create(path: impl AsRef<Path>, format: AudioFormat) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let header = build_header(format, 0)?;

        let file = File::create(&path)?;
        let mut writer = BufWriter::new(file);
        writer.write_all(&header)?;

        Ok(Self {
            file: writer,
            path,
            format,
            samples_written: 0,
            finalized: false,
        })
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write_samples(&mut self, samples: &[i16]) -> io::Result<()> {
        let mut buf = [0u8; WRITE_CHUNK_SAMPLES * 2];
        for chunk in samples.chunks(WRITE_CHUNK_SAMPLES) {
            let byte_len = chunk.len() * 2;
            for (dst, &sample) in buf[..byte_len].as_chunks_mut::<2>().0.iter_mut().zip(chunk) {
                *dst = sample.to_le_bytes();
            }
            self.file.write_all(&buf[..byte_len])?;
            self.samples_written = self.samples_written.saturating_add(chunk.len() as u64);
        }
        Ok(())
    }

    pub fn samples_written(&self) -> u64 {
        self.samples_written
    }

    pub fn finalize(mut self) -> io::Result<u64> {
        self.finalized = true;
        self.patch_header()?;
        Ok(self.samples_written)
    }

    fn patch_header(&mut self) -> io::Result<()> {
        let (riff_size, data_size) = header_sizes(self.samples_written);
        self.file.flush()?;
        self.file.seek(SeekFrom::Start(RIFF_SIZE_OFFSET))?;
        self.file.write_all(&riff_size.to_le_bytes())?;
        self.file.seek(SeekFrom::Start(DATA_SIZE_OFFSET))?;
        self.file.write_all(&data_size.to_le_bytes())?;
        self.file.flush()
    }
}

impl Drop for WavWriter {
    fn drop(&mut self) {
        if !self.finalized {
            let _ = self.patch_header();
        }
    }
}

fn header_sizes(samples_written: u64) -> (u32, u32) {
    let data_bytes = samples_written.saturating_mul(u64::from(BYTES_PER_SAMPLE));
    let data_size = u32::try_from(data_bytes).unwrap_or(u32::MAX);
    let riff_size = (WAV_HEADER_LEN - 8).saturating_add(data_size);
    (riff_size, data_size)
}

fn build_header(format: AudioFormat, samples_written: u64) -> io::Result<[u8; 44]> {
    if format.sample_rate == 0 || format.channels == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAV sample_rate and channels must be non-zero",
        ));
    }

    let block_align = format
        .channels
        .checked_mul(BYTES_PER_SAMPLE)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "WAV block_align overflow"))?;
    let byte_rate = format
        .sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "WAV byte_rate overflow"))?;
    let (riff_size, data_size) = header_sizes(samples_written);

    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&PCM_FMT_CHUNK_SIZE.to_le_bytes());
    header[20..22].copy_from_slice(&PCM_AUDIO_FORMAT.to_le_bytes());
    header[22..24].copy_from_slice(&format.channels.to_le_bytes());
    header[24..28].copy_from_slice(&format.sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&block_align.to_le_bytes());
    header[34..36].copy_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_size.to_le_bytes());
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn assert_wav_header_and_payload(bytes: &[u8], format: AudioFormat, expected_samples: &[i16]) {
        assert_eq!(bytes.len(), 44 + expected_samples.len() * 2);

        let data_size = (expected_samples.len() * 2) as u32;
        let riff_size = 36 + data_size;
        let block_align = format.channels * 2;
        let byte_rate = format.sample_rate * u32::from(block_align);

        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            riff_size
        );
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1);
        assert_eq!(
            u16::from_le_bytes(bytes[22..24].try_into().unwrap()),
            format.channels
        );
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            format.sample_rate
        );
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            byte_rate
        );
        assert_eq!(
            u16::from_le_bytes(bytes[32..34].try_into().unwrap()),
            block_align
        );
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(bytes[40..44].try_into().unwrap()),
            data_size
        );

        let mut expected_payload = Vec::with_capacity(expected_samples.len() * 2);
        for &s in expected_samples {
            expected_payload.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(&bytes[44..], expected_payload.as_slice());
    }

    #[test]
    fn wav_writer_writes_valid_header_and_patches_on_finalize_and_drop() {
        let dir = tempdir().unwrap();
        let format = AudioFormat {
            sample_rate: 44_100,
            channels: 2,
        };
        let samples = [100i16, -100, 1000, -1000];

        // Finalize path
        let finalized_path = dir.path().join("finalized.wav");
        let mut writer = WavWriter::create(&finalized_path, format).expect("create wav");
        assert_eq!(writer.format(), format);
        assert_eq!(writer.path(), finalized_path.as_path());
        writer.write_samples(&samples).expect("write samples");
        assert_eq!(writer.samples_written(), 4);
        let written = writer.finalize().expect("finalize wav");
        assert_eq!(written, 4);

        let bytes = fs::read(&finalized_path).unwrap();
        assert_wav_header_and_payload(&bytes, format, &samples);
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            176_400
        );
        assert_eq!(u16::from_le_bytes(bytes[32..34].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 44);
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 8);

        // Drop path (without calling finalize)
        let dropped_path = dir.path().join("dropped.wav");
        {
            let mut writer = WavWriter::create(&dropped_path, format).expect("create wav");
            writer.write_samples(&samples).expect("write samples");
            assert_eq!(writer.samples_written(), 4);
        }

        let dropped_bytes = fs::read(&dropped_path).unwrap();
        assert_wav_header_and_payload(&dropped_bytes, format, &samples);
    }

    #[test]
    fn wav_writer_rejects_zero_sample_rate_or_channels() {
        let dir = tempdir().unwrap();

        let err_rate = WavWriter::create(
            dir.path().join("bad_rate.wav"),
            AudioFormat {
                sample_rate: 0,
                channels: 2,
            },
        );
        assert_eq!(
            err_rate.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );

        let err_ch = WavWriter::create(
            dir.path().join("bad_ch.wav"),
            AudioFormat {
                sample_rate: 44_100,
                channels: 0,
            },
        );
        assert_eq!(
            err_ch.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
    }

    #[test]
    fn header_sizes_saturates_at_u32_max() {
        assert_eq!(header_sizes(0), (36, 0));
        assert_eq!(header_sizes(4), (44, 8));
        assert_eq!(header_sizes(u64::from(u32::MAX)), (u32::MAX, u32::MAX));
        assert_eq!(header_sizes(u64::MAX), (u32::MAX, u32::MAX));
        let near_max = (u64::from(u32::MAX) - 10) / 2;
        assert_eq!(header_sizes(near_max), (u32::MAX, u32::MAX - 11));
    }

    #[test]
    fn wav_writer_handles_multi_chunk_writes() {
        let dir = tempdir().unwrap();
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let samples: Vec<i16> = (0..(WRITE_CHUNK_SAMPLES * 2 + 17))
            .map(|i| ((i as i32 * 37) % 30_000 - 15_000) as i16)
            .collect();
        let path = dir.path().join("multi_chunk.wav");
        let mut writer = WavWriter::create(&path, format).expect("create wav");
        writer.write_samples(&samples).expect("write multi chunk");
        assert_eq!(writer.finalize().expect("finalize"), samples.len() as u64);

        let bytes = fs::read(&path).unwrap();
        assert_wav_header_and_payload(&bytes, format, &samples);
    }
}
