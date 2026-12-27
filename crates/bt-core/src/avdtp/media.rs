//! RFC 3550 RTP header and A2DP v1.3 SBC media payload parser.

/// Parsed fixed RFC 3550 RTP header fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtpHeader {
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload_type: u8,
    pub marker: bool,
}

/// Parsed A2DP SBC media packet borrowing individual SBC frames from the input buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbcMediaPacket<'a> {
    pub rtp: RtpHeader,
    pub frames: Vec<&'a [u8]>,
}

/// Errors returned when parsing an RTP + A2DP SBC media payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MediaParseError {
    #[error("media packet too short")]
    TooShort,
    #[error("unsupported RTP version: {0}")]
    UnsupportedRtpVersion(u8),
    #[error("invalid RTP padding")]
    InvalidPadding,
    #[error("fragmented SBC media payload is unsupported")]
    FragmentedSbcUnsupported,
    #[error("SBC media payload reports zero frames")]
    ZeroFrames,
    #[error("invalid SBC sync word: {0:#04x}")]
    BadSyncWord(u8),
    #[error("SBC frame truncated (expected {expected} bytes, got {actual})")]
    FrameTruncated { expected: usize, actual: usize },
    #[error("invalid SBC frame header")]
    InvalidSbcHeader,
}

const SBC_SYNC_WORD: u8 = 0x9C;
const RTP_VERSION: u8 = 2;
const RTP_MIN_HEADER_LEN: usize = 12;
const SBC_MIN_BITPOOL: usize = 2;
const SBC_MAX_BITPOOL: usize = 250;

/// Computes the exact byte length of an SBC frame from its 4-byte header (A2DP v1.3 §12.9).
pub fn parse_sbc_frame_len(frame: &[u8]) -> Result<usize, MediaParseError> {
    let Some(&sync) = frame.first() else {
        return Err(MediaParseError::TooShort);
    };
    if sync != SBC_SYNC_WORD {
        return Err(MediaParseError::BadSyncWord(sync));
    }
    if frame.len() < 4 {
        return Err(MediaParseError::TooShort);
    }

    let settings = frame[1];
    let blocks = match (settings >> 4) & 0x03 {
        0 => 4usize,
        1 => 8,
        2 => 12,
        _ => 16,
    };
    let channel_mode = (settings >> 2) & 0x03;
    let subbands = if (settings & 0x01) == 0 { 4usize } else { 8 };
    let bitpool = frame[2] as usize;

    if !(SBC_MIN_BITPOOL..=SBC_MAX_BITPOOL).contains(&bitpool) {
        return Err(MediaParseError::InvalidSbcHeader);
    }

    let frame_body = match channel_mode {
        0 => (4 * subbands) / 8 + (blocks * bitpool).div_ceil(8), // Mono
        1 => (4 * subbands * 2) / 8 + (blocks * 2 * bitpool).div_ceil(8), // Dual Channel
        2 => (4 * subbands * 2) / 8 + (blocks * bitpool).div_ceil(8), // Stereo
        3 => (4 * subbands * 2) / 8 + (subbands + blocks * bitpool).div_ceil(8), // Joint Stereo
        _ => unreachable!("channel_mode is masked to 2 bits"),
    };

    Ok(4 + frame_body)
}

/// Parses an RFC 3550 RTP header, A2DP v1.3 §4.3.4 SBC media payload header, and frame slices.
pub fn parse_a2dp_sbc_packet(payload: &[u8]) -> Result<SbcMediaPacket<'_>, MediaParseError> {
    if payload.len() < RTP_MIN_HEADER_LEN {
        return Err(MediaParseError::TooShort);
    }

    let b0 = payload[0];
    let version = b0 >> 6;
    if version != RTP_VERSION {
        return Err(MediaParseError::UnsupportedRtpVersion(version));
    }
    let has_padding = (b0 & 0x20) != 0;
    let has_extension = (b0 & 0x10) != 0;
    let csrc_count = (b0 & 0x0F) as usize;

    let b1 = payload[1];
    let marker = (b1 & 0x80) != 0;
    let payload_type = b1 & 0x7F;

    let sequence_number = u16::from_be_bytes([payload[2], payload[3]]);
    let timestamp = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let ssrc = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]);

    let csrc_len = csrc_count.checked_mul(4).ok_or(MediaParseError::TooShort)?;
    let mut offset = RTP_MIN_HEADER_LEN
        .checked_add(csrc_len)
        .ok_or(MediaParseError::TooShort)?;
    if payload.len() < offset {
        return Err(MediaParseError::TooShort);
    }

    if has_extension {
        let ext_header_end = offset.checked_add(4).ok_or(MediaParseError::TooShort)?;
        if payload.len() < ext_header_end {
            return Err(MediaParseError::TooShort);
        }
        let ext_words = u16::from_be_bytes([payload[offset + 2], payload[offset + 3]]) as usize;
        let ext_bytes = ext_words.checked_mul(4).ok_or(MediaParseError::TooShort)?;
        offset = ext_header_end
            .checked_add(ext_bytes)
            .ok_or(MediaParseError::TooShort)?;
        if payload.len() < offset {
            return Err(MediaParseError::TooShort);
        }
    }

    let mut remaining = &payload[offset..];
    if has_padding {
        let Some(&pad_len_byte) = remaining.last() else {
            return Err(MediaParseError::InvalidPadding);
        };
        let pad_len = pad_len_byte as usize;
        if pad_len == 0 || pad_len > remaining.len() {
            return Err(MediaParseError::InvalidPadding);
        }
        remaining = &remaining[..remaining.len() - pad_len];
    }

    let Some((&sbc_header, mut cursor)) = remaining.split_first() else {
        return Err(MediaParseError::TooShort);
    };
    if (sbc_header & 0x80) != 0 {
        return Err(MediaParseError::FragmentedSbcUnsupported);
    }
    let num_frames = (sbc_header & 0x0F) as usize;
    if num_frames == 0 {
        return Err(MediaParseError::ZeroFrames);
    }

    let mut frames = Vec::with_capacity(num_frames);
    for _ in 0..num_frames {
        let frame_len = parse_sbc_frame_len(cursor)?;
        if cursor.len() < frame_len {
            return Err(MediaParseError::FrameTruncated {
                expected: frame_len,
                actual: cursor.len(),
            });
        }
        let (frame, rest) = cursor.split_at(frame_len);
        frames.push(frame);
        cursor = rest;
    }

    Ok(SbcMediaPacket {
        rtp: RtpHeader {
            sequence_number,
            timestamp,
            ssrc,
            payload_type,
            marker,
        },
        frames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rtp_header(
        version: u8,
        padding: bool,
        extension: bool,
        csrc_count: u8,
        rtp: RtpHeader,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + (csrc_count as usize) * 4);
        let b0 = ((version & 0x03) << 6)
            | ((u8::from(padding)) << 5)
            | ((u8::from(extension)) << 4)
            | (csrc_count & 0x0F);
        let b1 = ((u8::from(rtp.marker)) << 7) | (rtp.payload_type & 0x7F);
        out.push(b0);
        out.push(b1);
        out.extend_from_slice(&rtp.sequence_number.to_be_bytes());
        out.extend_from_slice(&rtp.timestamp.to_be_bytes());
        out.extend_from_slice(&rtp.ssrc.to_be_bytes());
        out
    }

    fn default_rtp() -> RtpHeader {
        RtpHeader {
            sequence_number: 1,
            timestamp: 0,
            ssrc: 0,
            payload_type: 96,
            marker: false,
        }
    }

    fn make_sbc_frame(header: [u8; 4], len: usize, fill: u8) -> Vec<u8> {
        let mut frame = vec![fill; len];
        frame[..4].copy_from_slice(&header);
        frame
    }

    #[test]
    fn parse_multi_frame_joint_stereo_44100_bitpool_53() {
        let header = [0x9C, 0xBD, 0x35, 0x00];
        let rtp = RtpHeader {
            sequence_number: 0x1234,
            timestamp: 0x5678_9ABC,
            ssrc: 0xDEAD_BEEF,
            payload_type: 96,
            marker: true,
        };
        let mut pkt = make_rtp_header(2, false, false, 0, rtp);
        pkt.push(0x03); // F=0, num_frames=3
        pkt.extend_from_slice(&make_sbc_frame(header, 119, 0x11));
        pkt.extend_from_slice(&make_sbc_frame(header, 119, 0x22));
        pkt.extend_from_slice(&make_sbc_frame(header, 119, 0x33));

        let parsed = parse_a2dp_sbc_packet(&pkt).expect("valid 3-frame packet");
        assert_eq!(parsed.rtp, rtp);
        assert_eq!(parsed.frames.len(), 3);
        for (i, frame) in parsed.frames.iter().enumerate() {
            assert_eq!(frame.len(), 119);
            assert_eq!(&frame[..4], &header);
            assert_eq!(frame[4], 0x11 * (i as u8 + 1));
        }
    }

    #[test]
    fn parse_rtp_with_csrc_extension_and_padding() {
        let header = [0x9C, 0xBD, 0x35, 0x00];
        let rtp = RtpHeader {
            sequence_number: 42,
            timestamp: 1024,
            ssrc: 0x0102_0304,
            payload_type: 97,
            marker: false,
        };
        let mut pkt = make_rtp_header(2, true, true, 2, rtp);
        // 2 CSRCs (8 bytes)
        pkt.extend_from_slice(&0x1111_2222u32.to_be_bytes());
        pkt.extend_from_slice(&0x3333_4444u32.to_be_bytes());
        // Extension header: profile + length=1 word (4 bytes)
        pkt.extend_from_slice(&0xBEEFu16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        // SBC payload header: F=0, num_frames=1
        pkt.push(0x01);
        pkt.extend_from_slice(&make_sbc_frame(header, 119, 0x5A));
        // 4 bytes RTP padding (last byte indicates padding length = 4)
        pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x04]);

        let parsed = parse_a2dp_sbc_packet(&pkt).expect("valid packet with CSRC, ext, padding");
        assert_eq!(parsed.rtp, rtp);
        assert_eq!(parsed.frames.len(), 1);
        assert_eq!(parsed.frames[0].len(), 119);
        assert_eq!(parsed.frames[0][4], 0x5A);
        assert_eq!(parsed.frames[0][118], 0x5A);
    }

    #[test]
    fn parse_sbc_frame_len_matches_all_channel_modes() {
        // 44.1 kHz (10), 16 blocks (11), subbands=8 (1), loudness (0)
        // Mono (00): 0b10_11_00_0_1 = 0xB1, bitpool 32 -> 4 + 4 + 64 = 72
        assert_eq!(parse_sbc_frame_len(&[0x9C, 0xB1, 32, 0x00]), Ok(72));
        // Dual (01): 0b10_11_01_0_1 = 0xB5, bitpool 32 -> 4 + 8 + 128 = 140
        assert_eq!(parse_sbc_frame_len(&[0x9C, 0xB5, 32, 0x00]), Ok(140));
        // Stereo (10): 0b10_11_10_0_1 = 0xB9, bitpool 53 -> 4 + 8 + 106 = 118
        assert_eq!(parse_sbc_frame_len(&[0x9C, 0xB9, 53, 0x00]), Ok(118));
        // JointStereo (11): 0b10_11_11_0_1 = 0xBD, bitpool 53 -> 4 + 8 + 107 = 119
        assert_eq!(parse_sbc_frame_len(&[0x9C, 0xBD, 53, 0x00]), Ok(119));

        // Invalid bitpool values outside 2..=250
        assert_eq!(
            parse_sbc_frame_len(&[0x9C, 0xBD, 1, 0x00]),
            Err(MediaParseError::InvalidSbcHeader)
        );
        assert_eq!(
            parse_sbc_frame_len(&[0x9C, 0xBD, 251, 0x00]),
            Err(MediaParseError::InvalidSbcHeader)
        );
        // Too short header
        assert_eq!(
            parse_sbc_frame_len(&[0x9C, 0xBD, 53]),
            Err(MediaParseError::TooShort)
        );
        // Bad syncword
        assert_eq!(
            parse_sbc_frame_len(&[0x9D, 0xBD, 53, 0x00]),
            Err(MediaParseError::BadSyncWord(0x9D))
        );
        // Non-exact bit rounding with div_ceil(8): Stereo, sub=4 (0), blk=4 (00), bp=5 -> 4 + 4 + ceil(20/8)=3 -> 11
        assert_eq!(parse_sbc_frame_len(&[0x9C, 0x88, 5, 0x00]), Ok(11));
        // Boundary valid bitpools: 2 and 250
        assert_eq!(parse_sbc_frame_len(&[0x9C, 0xB1, 2, 0x00]), Ok(12));
        assert_eq!(parse_sbc_frame_len(&[0x9C, 0xB1, 250, 0x00]), Ok(508));
    }

    #[test]
    fn parse_rejects_fragmented_bad_version_padding_and_truncated_frames() {
        let header = [0x9C, 0xBD, 0x35, 0x00];

        // Too short (< 12 bytes RTP header)
        assert_eq!(
            parse_a2dp_sbc_packet(&[0u8; 11]),
            Err(MediaParseError::TooShort)
        );

        // Unsupported RTP version (V=1)
        let mut bad_ver = make_rtp_header(1, false, false, 0, default_rtp());
        bad_ver.push(0x01);
        assert_eq!(
            parse_a2dp_sbc_packet(&bad_ver),
            Err(MediaParseError::UnsupportedRtpVersion(1))
        );

        // Fragmented SBC (F=1)
        let mut frag = make_rtp_header(2, false, false, 0, default_rtp());
        frag.push(0x81);
        assert_eq!(
            parse_a2dp_sbc_packet(&frag),
            Err(MediaParseError::FragmentedSbcUnsupported)
        );

        // Zero frames
        let mut zero = make_rtp_header(2, false, false, 0, default_rtp());
        zero.push(0x00);
        assert_eq!(parse_a2dp_sbc_packet(&zero), Err(MediaParseError::ZeroFrames));

        // Invalid padding: 0
        let mut pad_zero = make_rtp_header(2, true, false, 0, default_rtp());
        pad_zero.extend_from_slice(&[0x01, 0x00]);
        assert_eq!(
            parse_a2dp_sbc_packet(&pad_zero),
            Err(MediaParseError::InvalidPadding)
        );

        // Invalid padding: exceeds remaining length
        let mut pad_big = make_rtp_header(2, true, false, 0, default_rtp());
        pad_big.extend_from_slice(&[0x01, 0x05]);
        assert_eq!(
            parse_a2dp_sbc_packet(&pad_big),
            Err(MediaParseError::InvalidPadding)
        );

        // Invalid padding: empty payload after RTP header
        let pad_empty = make_rtp_header(2, true, false, 0, default_rtp());
        assert_eq!(
            parse_a2dp_sbc_packet(&pad_empty),
            Err(MediaParseError::InvalidPadding)
        );

        // Truncated extension header
        let mut ext_hdr_trunc = make_rtp_header(2, false, true, 0, default_rtp());
        ext_hdr_trunc.extend_from_slice(&[0xBE, 0xEF]);
        assert_eq!(
            parse_a2dp_sbc_packet(&ext_hdr_trunc),
            Err(MediaParseError::TooShort)
        );

        // Truncated extension body
        let mut ext_body_trunc = make_rtp_header(2, false, true, 0, default_rtp());
        ext_body_trunc.extend_from_slice(&0xBEEFu16.to_be_bytes());
        ext_body_trunc.extend_from_slice(&2u16.to_be_bytes());
        ext_body_trunc.extend_from_slice(&[0x00; 4]); // claims 8 bytes, has 4
        assert_eq!(
            parse_a2dp_sbc_packet(&ext_body_trunc),
            Err(MediaParseError::TooShort)
        );

        // Bad syncword
        let mut bad_sync = make_rtp_header(2, false, false, 0, default_rtp());
        bad_sync.push(0x01);
        bad_sync.extend_from_slice(&make_sbc_frame([0xAA, 0xBD, 0x35, 0x00], 119, 0x00));
        assert_eq!(
            parse_a2dp_sbc_packet(&bad_sync),
            Err(MediaParseError::BadSyncWord(0xAA))
        );

        // Frame truncated by 1 byte
        let mut trunc_frame = make_rtp_header(2, false, false, 0, default_rtp());
        trunc_frame.push(0x01);
        trunc_frame.extend_from_slice(&make_sbc_frame(header, 118, 0x00));
        assert_eq!(
            parse_a2dp_sbc_packet(&trunc_frame),
            Err(MediaParseError::FrameTruncated {
                expected: 119,
                actual: 118,
            })
        );

        // Truncated CSRC list
        let mut csrc_trunc = make_rtp_header(2, false, false, 2, default_rtp());
        csrc_trunc.extend_from_slice(&[0x00; 4]); // claims 8 bytes, has 4
        assert_eq!(
            parse_a2dp_sbc_packet(&csrc_trunc),
            Err(MediaParseError::TooShort)
        );
    }
}
