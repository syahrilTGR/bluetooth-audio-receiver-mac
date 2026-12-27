//! AVDTP v1.3 signaling binary codec and multi-packet reassembler.

use crate::hci::codec::DecodeError;

/// AVDTP Media Type: Audio (Bluetooth Assigned Numbers / AVDTP v1.3).
pub const MEDIA_TYPE_AUDIO: u8 = 0x00;

/// AVDTP Stream Endpoint Type: Source (SRC).
pub const TSEP_SOURCE: u8 = 0x00;

/// AVDTP Stream Endpoint Type: Sink (SNK).
pub const TSEP_SINK: u8 = 0x01;

/// AVDTP Service Category: Media Transport (AVDTP v1.3 §8.21.2).
pub const CAT_MEDIA_TRANSPORT: u8 = 0x01;

/// AVDTP Service Category: Media Codec (AVDTP v1.3 §8.21.5).
pub const CAT_MEDIA_CODEC: u8 = 0x07;

/// A2DP Audio Media Codec Type: SBC (A2DP v1.3 §4.3).
pub const CODEC_TYPE_SBC: u8 = 0x00;

/// Maximum allowed reassembled AVDTP signaling `params` length in bytes.
pub const MAX_SIGNALING_REASSEMBLED_LEN: usize = 1024;

// A2DP v1.3 §4.3.2 SBC capability bit positions (within each unpacked field mask).
const SBC_FREQ_44100: u8 = 0x02;
const SBC_FREQ_48000: u8 = 0x01;

const SBC_CH_MONO: u8 = 0x08;
const SBC_CH_DUAL: u8 = 0x04;
const SBC_CH_STEREO: u8 = 0x02;
const SBC_CH_JOINT_STEREO: u8 = 0x01;

const SBC_BLOCK_4: u8 = 0x08;
const SBC_BLOCK_8: u8 = 0x04;
const SBC_BLOCK_12: u8 = 0x02;
const SBC_BLOCK_16: u8 = 0x01;

const SBC_SUBBANDS_4: u8 = 0x02;
const SBC_SUBBANDS_8: u8 = 0x01;

const SBC_ALLOC_SNR: u8 = 0x02;
const SBC_ALLOC_LOUDNESS: u8 = 0x01;

const SBC_MIN_BITPOOL: u8 = 2;
const SBC_MAX_BITPOOL: u8 = 53;

/// AVDTP signaling header packet type (AVDTP v1.3 §8.4.1, bits 3..2 of byte 0).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketType {
    Single = 0x00,
    Start = 0x01,
    Continue = 0x02,
    End = 0x03,
}

impl TryFrom<u8> for PacketType {
    type Error = DecodeError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::Single),
            0x01 => Ok(Self::Start),
            0x02 => Ok(Self::Continue),
            0x03 => Ok(Self::End),
            other => Err(DecodeError::InvalidFlag(other)),
        }
    }
}

/// AVDTP signaling header message type (AVDTP v1.3 §8.4.1, bits 1..0 of byte 0).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageType {
    Command = 0x00,
    GeneralReject = 0x01,
    ResponseAccept = 0x02,
    ResponseReject = 0x03,
}

impl TryFrom<u8> for MessageType {
    type Error = DecodeError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::Command),
            0x01 => Ok(Self::GeneralReject),
            0x02 => Ok(Self::ResponseAccept),
            0x03 => Ok(Self::ResponseReject),
            other => Err(DecodeError::InvalidFlag(other)),
        }
    }
}

/// AVDTP signaling identifier (AVDTP v1.3 §8.5, 6-bit value in bits 5..0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalId {
    Discover,
    GetCapabilities,
    SetConfiguration,
    GetConfiguration,
    Reconfigure,
    Open,
    Start,
    Close,
    Suspend,
    Abort,
    GetAllCapabilities,
    Unknown(u8),
}

impl SignalId {
    /// Converts a 6-bit wire signal identifier into a [`SignalId`].
    pub fn from_u8(value: u8) -> Self {
        match value & 0x3F {
            0x01 => Self::Discover,
            0x02 => Self::GetCapabilities,
            0x03 => Self::SetConfiguration,
            0x04 => Self::GetConfiguration,
            0x05 => Self::Reconfigure,
            0x06 => Self::Open,
            0x07 => Self::Start,
            0x08 => Self::Close,
            0x09 => Self::Suspend,
            0x0A => Self::Abort,
            0x0C => Self::GetAllCapabilities,
            other => Self::Unknown(other),
        }
    }

    /// Returns the 6-bit wire signal identifier value.
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Discover => 0x01,
            Self::GetCapabilities => 0x02,
            Self::SetConfiguration => 0x03,
            Self::GetConfiguration => 0x04,
            Self::Reconfigure => 0x05,
            Self::Open => 0x06,
            Self::Start => 0x07,
            Self::Close => 0x08,
            Self::Suspend => 0x09,
            Self::Abort => 0x0A,
            Self::GetAllCapabilities => 0x0C,
            Self::Unknown(v) => v & 0x3F,
        }
    }
}

/// AVDTP signaling response reject error codes (AVDTP v1.3 §8.20.6.2).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvdtpErrorCode {
    BadHeaderFormat = 0x01,
    BadLength = 0x11,
    BadAcpSeid = 0x12,
    SepInUse = 0x13,
    SepNotInUse = 0x14,
    BadServCategory = 0x17,
    BadPayloadFormat = 0x18,
    NotSupportedCommand = 0x19,
    InvalidCapabilities = 0x1A,
    BadState = 0x31,
}

/// Stream Endpoint descriptor entry returned in `Discover` response (AVDTP v1.3 §8.6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeidInfo {
    /// 6-bit Stream Endpoint ID (`1..=62`).
    pub seid: u8,
    /// Whether the endpoint is currently in use.
    pub in_use: bool,
    /// 4-bit Media Type (e.g., [`MEDIA_TYPE_AUDIO`]).
    pub media_type: u8,
    /// 1-bit Endpoint Type (`0` = [`TSEP_SOURCE`], `1` = [`TSEP_SINK`]).
    pub tsep: u8,
}

impl SeidInfo {
    /// Encodes the endpoint info into the 2-byte AVDTP wire format.
    pub fn encode(&self) -> [u8; 2] {
        let byte0 = ((self.seid & 0x3F) << 2) | (u8::from(self.in_use) << 1);
        let byte1 = ((self.media_type & 0x0F) << 4) | ((self.tsep & 0x01) << 3);
        [byte0, byte1]
    }

    /// Decodes a 2-byte AVDTP wire endpoint descriptor.
    pub fn decode(bytes: [u8; 2]) -> Self {
        Self {
            seid: (bytes[0] >> 2) & 0x3F,
            in_use: (bytes[0] & 0x02) != 0,
            media_type: (bytes[1] >> 4) & 0x0F,
            tsep: (bytes[1] >> 3) & 0x01,
        }
    }
}

/// Unpacked SBC Codec Specific Information Elements (A2DP v1.3 §4.3.2).
///
/// Each mask field stores the unpacked bit field (right-aligned, no byte-shift):
/// - `frequency_mask` (wire byte 0, bits 7..4): `0x08`=16 kHz, `0x04`=32 kHz, `0x02`=44.1 kHz, `0x01`=48 kHz
/// - `channel_mode_mask` (wire byte 0, bits 3..0): `0x08`=Mono, `0x04`=Dual, `0x02`=Stereo, `0x01`=Joint Stereo
/// - `block_len_mask` (wire byte 1, bits 7..4): `0x08`=4, `0x04`=8, `0x02`=12, `0x01`=16
/// - `subbands_mask` (wire byte 1, bits 3..2): `0x02`=4, `0x01`=8
/// - `allocation_mask` (wire byte 1, bits 1..0): `0x02`=SNR, `0x01`=Loudness
/// - `min_bitpool` (wire byte 2): minimum SBC bitpool value
/// - `max_bitpool` (wire byte 3): maximum SBC bitpool value
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SbcCodecInfo {
    pub frequency_mask: u8,
    pub channel_mode_mask: u8,
    pub block_len_mask: u8,
    pub subbands_mask: u8,
    pub allocation_mask: u8,
    pub min_bitpool: u8,
    pub max_bitpool: u8,
}

impl SbcCodecInfo {
    /// Returns this receiver's advertised SBC sink capabilities:
    /// 44.1/48 kHz, all channel modes, all block lengths, 4/8 subbands, SNR/Loudness, bitpool `2..=53`.
    /// Encodes to `[0x3F, 0xFF, 0x02, 0x35]`.
    pub fn sink_capabilities() -> Self {
        Self {
            frequency_mask: SBC_FREQ_44100 | SBC_FREQ_48000,
            channel_mode_mask: SBC_CH_MONO | SBC_CH_DUAL | SBC_CH_STEREO | SBC_CH_JOINT_STEREO,
            block_len_mask: SBC_BLOCK_4 | SBC_BLOCK_8 | SBC_BLOCK_12 | SBC_BLOCK_16,
            subbands_mask: SBC_SUBBANDS_4 | SBC_SUBBANDS_8,
            allocation_mask: SBC_ALLOC_SNR | SBC_ALLOC_LOUDNESS,
            min_bitpool: SBC_MIN_BITPOOL,
            max_bitpool: SBC_MAX_BITPOOL,
        }
    }

    /// Encodes into the 4-byte A2DP v1.3 §4.3.2 SBC Codec Specific Information Element.
    pub fn encode(&self) -> [u8; 4] {
        let byte0 = ((self.frequency_mask & 0x0F) << 4) | (self.channel_mode_mask & 0x0F);
        let byte1 = ((self.block_len_mask & 0x0F) << 4)
            | ((self.subbands_mask & 0x03) << 2)
            | (self.allocation_mask & 0x03);
        [byte0, byte1, self.min_bitpool, self.max_bitpool]
    }

    /// Decodes a 4-byte A2DP v1.3 §4.3.2 SBC Codec Specific Information Element.
    pub fn decode(bytes: [u8; 4]) -> Result<Self, DecodeError> {
        Ok(Self {
            frequency_mask: (bytes[0] >> 4) & 0x0F,
            channel_mode_mask: bytes[0] & 0x0F,
            block_len_mask: (bytes[1] >> 4) & 0x0F,
            subbands_mask: (bytes[1] >> 2) & 0x03,
            allocation_mask: bytes[1] & 0x03,
            min_bitpool: bytes[2],
            max_bitpool: bytes[3],
        })
    }

    /// Returns `true` if each mask selects exactly one bit supported by [`Self::sink_capabilities`]
    /// and `2 <= min_bitpool <= max_bitpool <= 53`.
    pub fn is_valid_single_config(&self) -> bool {
        let caps = Self::sink_capabilities();
        let single_subset = |mask: u8, allowed: u8| mask.count_ones() == 1 && (mask & !allowed) == 0;

        single_subset(self.frequency_mask, caps.frequency_mask)
            && single_subset(self.channel_mode_mask, caps.channel_mode_mask)
            && single_subset(self.block_len_mask, caps.block_len_mask)
            && single_subset(self.subbands_mask, caps.subbands_mask)
            && single_subset(self.allocation_mask, caps.allocation_mask)
            && self.min_bitpool >= caps.min_bitpool
            && self.min_bitpool <= self.max_bitpool
            && self.max_bitpool <= caps.max_bitpool
    }

    /// Selects a single concrete SBC configuration by intersecting a remote source's capability
    /// masks with [`Self::sink_capabilities`].
    ///
    /// Preference order:
    /// - Frequency: 44.1 kHz (`0x02`) -> 48 kHz (`0x01`)
    /// - Channel mode: Joint Stereo (`0x01`) -> Stereo (`0x02`) -> Dual (`0x04`) -> Mono (`0x08`)
    /// - Block length: 16 (`0x01`) -> 12 (`0x02`) -> 8 (`0x04`) -> 4 (`0x08`)
    /// - Subbands: 8 (`0x01`) -> 4 (`0x02`)
    /// - Allocation: Loudness (`0x01`) -> SNR (`0x02`)
    /// - Bitpool: intersection with `2..=53`
    pub fn select_from_source(&self) -> Option<Self> {
        let caps = Self::sink_capabilities();
        let frequency_mask = pick_first(self.frequency_mask, &[SBC_FREQ_44100, SBC_FREQ_48000])?;
        let channel_mode_mask = pick_first(
            self.channel_mode_mask,
            &[SBC_CH_JOINT_STEREO, SBC_CH_STEREO, SBC_CH_DUAL, SBC_CH_MONO],
        )?;
        let block_len_mask = pick_first(
            self.block_len_mask,
            &[SBC_BLOCK_16, SBC_BLOCK_12, SBC_BLOCK_8, SBC_BLOCK_4],
        )?;
        let subbands_mask = pick_first(self.subbands_mask, &[SBC_SUBBANDS_8, SBC_SUBBANDS_4])?;
        let allocation_mask = pick_first(self.allocation_mask, &[SBC_ALLOC_LOUDNESS, SBC_ALLOC_SNR])?;

        let min_bitpool = self.min_bitpool.max(caps.min_bitpool);
        let max_bitpool = self.max_bitpool.min(caps.max_bitpool);
        if min_bitpool > max_bitpool {
            return None;
        }

        Some(Self {
            frequency_mask,
            channel_mode_mask,
            block_len_mask,
            subbands_mask,
            allocation_mask,
            min_bitpool,
            max_bitpool,
        })
    }
}

fn pick_first(mask: u8, preference: &[u8]) -> Option<u8> {
    preference.iter().copied().find(|&bit| (mask & bit) != 0)
}

/// AVDTP Service Capability TLV entry (AVDTP v1.3 §8.21).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceCapability {
    MediaTransport,
    MediaCodec {
        media_type: u8,
        codec_type: u8,
        info: Vec<u8>,
    },
    Unknown {
        category: u8,
        data: Vec<u8>,
    },
}

/// Encodes a slice of [`ServiceCapability`] TLVs into wire bytes.
pub fn encode_capabilities(caps: &[ServiceCapability]) -> Vec<u8> {
    let mut out = Vec::new();
    for cap in caps {
        match cap {
            ServiceCapability::MediaTransport => {
                out.push(CAT_MEDIA_TRANSPORT);
                out.push(0x00);
            }
            ServiceCapability::MediaCodec {
                media_type,
                codec_type,
                info,
            } => {
                let losc = u8::try_from(2 + info.len())
                    .expect("AVDTP MediaCodec capability LOSC exceeds u8::MAX");
                out.push(CAT_MEDIA_CODEC);
                out.push(losc);
                out.push((media_type & 0x0F) << 4);
                out.push(*codec_type);
                out.extend_from_slice(info);
            }
            ServiceCapability::Unknown { category, data } => {
                let losc = u8::try_from(data.len())
                    .expect("AVDTP capability LOSC exceeds u8::MAX");
                out.push(*category);
                out.push(losc);
                out.extend_from_slice(data);
            }
        }
    }
    out
}

/// Decodes a sequence of AVDTP Service Capability TLVs from wire bytes.
pub fn decode_capabilities(data: &[u8]) -> Result<Vec<ServiceCapability>, DecodeError> {
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < data.len() {
        if data.len() - pos < 2 {
            return Err(DecodeError::Truncated);
        }
        let category = data[pos];
        let losc = data[pos + 1] as usize;
        pos += 2;

        if data.len() - pos < losc {
            return Err(DecodeError::Truncated);
        }
        let payload = &data[pos..pos + losc];
        pos += losc;

        match category {
            CAT_MEDIA_TRANSPORT => {
                if losc != 0 {
                    return Err(DecodeError::LengthMismatch {
                        expected: 0,
                        actual: losc,
                    });
                }
                out.push(ServiceCapability::MediaTransport);
            }
            CAT_MEDIA_CODEC => {
                if losc < 2 {
                    return Err(DecodeError::Truncated);
                }
                out.push(ServiceCapability::MediaCodec {
                    media_type: (payload[0] >> 4) & 0x0F,
                    codec_type: payload[1],
                    info: payload[2..].to_vec(),
                });
            }
            _ => {
                out.push(ServiceCapability::Unknown {
                    category,
                    data: payload.to_vec(),
                });
            }
        }
    }

    Ok(out)
}

/// Reassembled AVDTP signaling message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalingMessage {
    /// 4-bit transaction label.
    pub transaction_label: u8,
    pub message_type: MessageType,
    pub signal_id: SignalId,
    pub params: Vec<u8>,
}

/// Encodes a [`SignalingMessage`] as a single-packet AVDTP signaling PDU.
///
/// Per AVDTP v1.3 §8.4.5, `GeneralReject` messages are always encoded as 2 bytes
/// with no parameters (`[(tl << 4) | 0x01, signal_id & 0x3F]`).
pub fn encode_signaling(msg: &SignalingMessage) -> Vec<u8> {
    let byte0 = ((msg.transaction_label & 0x0F) << 4)
        | ((PacketType::Single as u8) << 2)
        | (msg.message_type as u8);
    let byte1 = msg.signal_id.as_u8() & 0x3F;

    if msg.message_type == MessageType::GeneralReject {
        return vec![byte0, byte1];
    }

    let mut out = Vec::with_capacity(2 + msg.params.len());
    out.push(byte0);
    out.push(byte1);
    out.extend_from_slice(&msg.params);
    out
}

struct InProgress {
    transaction_label: u8,
    message_type: MessageType,
    signal_id: SignalId,
    expected_packets: u8,
    received_packets: u8,
    params: Vec<u8>,
}

/// Reassembles single-packet and multi-packet (`Start`/`Continue`/`End`) AVDTP signaling PDUs.
#[derive(Default)]
pub struct SignalingReassembler {
    in_progress: Option<InProgress>,
}

impl SignalingReassembler {
    /// Creates an empty signaling reassembler.
    pub fn new() -> Self {
        Self { in_progress: None }
    }

    /// Discards any in-progress multi-packet reassembly state.
    pub fn clear(&mut self) {
        self.in_progress = None;
    }

    /// Feeds one L2CAP signaling channel payload into the reassembler.
    ///
    /// Returns `Ok(Some(msg))` when a complete message is ready, `Ok(None)` when awaiting
    /// subsequent `Continue`/`End` packets, or `Err(DecodeError)` on framing violations
    /// (clearing any in-progress state).
    pub fn push_packet(&mut self, data: &[u8]) -> Result<Option<SignalingMessage>, DecodeError> {
        if data.is_empty() {
            self.clear();
            return Err(DecodeError::Truncated);
        }

        let tl = (data[0] >> 4) & 0x0F;
        let pkt_type = PacketType::try_from((data[0] >> 2) & 0x03)?;
        let msg_type = MessageType::try_from(data[0] & 0x03)?;

        match pkt_type {
            PacketType::Single => {
                self.clear();
                if data.len() < 2 {
                    return Err(DecodeError::Truncated);
                }
                let signal_id = SignalId::from_u8(data[1] & 0x3F);
                if msg_type == MessageType::GeneralReject {
                    if data.len() != 2 {
                        return Err(DecodeError::LengthMismatch {
                            expected: 2,
                            actual: data.len(),
                        });
                    }
                    return Ok(Some(SignalingMessage {
                        transaction_label: tl,
                        message_type: msg_type,
                        signal_id,
                        params: Vec::new(),
                    }));
                }

                let params = &data[2..];
                if params.len() > MAX_SIGNALING_REASSEMBLED_LEN {
                    return Err(DecodeError::LengthMismatch {
                        expected: MAX_SIGNALING_REASSEMBLED_LEN,
                        actual: params.len(),
                    });
                }
                Ok(Some(SignalingMessage {
                    transaction_label: tl,
                    message_type: msg_type,
                    signal_id,
                    params: params.to_vec(),
                }))
            }
            PacketType::Start => {
                self.clear();
                if msg_type == MessageType::GeneralReject {
                    return Err(DecodeError::InvalidFlag(msg_type as u8));
                }
                if data.len() < 3 {
                    return Err(DecodeError::Truncated);
                }
                let num_packets = data[1];
                if num_packets < 2 {
                    return Err(DecodeError::InvalidFlag(num_packets));
                }
                let signal_id = SignalId::from_u8(data[2] & 0x3F);
                let chunk = &data[3..];
                if chunk.len() > MAX_SIGNALING_REASSEMBLED_LEN {
                    return Err(DecodeError::LengthMismatch {
                        expected: MAX_SIGNALING_REASSEMBLED_LEN,
                        actual: chunk.len(),
                    });
                }
                self.in_progress = Some(InProgress {
                    transaction_label: tl,
                    message_type: msg_type,
                    signal_id,
                    expected_packets: num_packets,
                    received_packets: 1,
                    params: chunk.to_vec(),
                });
                Ok(None)
            }
            PacketType::Continue => {
                let mut state = self
                    .in_progress
                    .take()
                    .ok_or(DecodeError::InvalidFlag(PacketType::Continue as u8))?;
                if tl != state.transaction_label || msg_type != state.message_type {
                    return Err(DecodeError::InvalidFlag(tl));
                }
                let chunk = &data[1..];
                let new_len = state.params.len().saturating_add(chunk.len());
                if new_len > MAX_SIGNALING_REASSEMBLED_LEN {
                    return Err(DecodeError::LengthMismatch {
                        expected: MAX_SIGNALING_REASSEMBLED_LEN,
                        actual: new_len,
                    });
                }
                let next_count = state.received_packets.saturating_add(1);
                if next_count >= state.expected_packets {
                    return Err(DecodeError::LengthMismatch {
                        expected: state.expected_packets as usize,
                        actual: next_count as usize,
                    });
                }
                state.received_packets = next_count;
                state.params.extend_from_slice(chunk);
                self.in_progress = Some(state);
                Ok(None)
            }
            PacketType::End => {
                let mut state = self
                    .in_progress
                    .take()
                    .ok_or(DecodeError::InvalidFlag(PacketType::End as u8))?;
                if tl != state.transaction_label || msg_type != state.message_type {
                    return Err(DecodeError::InvalidFlag(tl));
                }
                let chunk = &data[1..];
                let new_len = state.params.len().saturating_add(chunk.len());
                if new_len > MAX_SIGNALING_REASSEMBLED_LEN {
                    return Err(DecodeError::LengthMismatch {
                        expected: MAX_SIGNALING_REASSEMBLED_LEN,
                        actual: new_len,
                    });
                }
                let next_count = state.received_packets.saturating_add(1);
                if next_count != state.expected_packets {
                    return Err(DecodeError::LengthMismatch {
                        expected: state.expected_packets as usize,
                        actual: next_count as usize,
                    });
                }
                state.params.extend_from_slice(chunk);
                Ok(Some(SignalingMessage {
                    transaction_label: state.transaction_label,
                    message_type: state.message_type,
                    signal_id: state.signal_id,
                    params: state.params,
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seid_info_exact_wire_bytes_and_round_trip() {
        let sink_free = SeidInfo {
            seid: 1,
            in_use: false,
            media_type: MEDIA_TYPE_AUDIO,
            tsep: TSEP_SINK,
        };
        assert_eq!(sink_free.encode(), [0x04, 0x08]);
        assert_eq!(SeidInfo::decode([0x04, 0x08]), sink_free);

        let sink_busy = SeidInfo {
            seid: 1,
            in_use: true,
            media_type: MEDIA_TYPE_AUDIO,
            tsep: TSEP_SINK,
        };
        assert_eq!(sink_busy.encode(), [0x06, 0x08]);
        assert_eq!(SeidInfo::decode([0x06, 0x08]), sink_busy);

        let max_seid_src = SeidInfo {
            seid: 0x3E,
            in_use: true,
            media_type: MEDIA_TYPE_AUDIO,
            tsep: TSEP_SOURCE,
        };
        assert_eq!(SeidInfo::decode(max_seid_src.encode()), max_seid_src);
    }

    #[test]
    fn sbc_codec_info_capabilities_validation_and_selection() {
        let caps = SbcCodecInfo::sink_capabilities();
        let encoded = caps.encode();
        assert_eq!(encoded, [0x3F, 0xFF, 0x02, 0x35]);
        assert_eq!(SbcCodecInfo::decode(encoded).unwrap(), caps);

        let valid_single = SbcCodecInfo {
            frequency_mask: 0x02,    // 44.1 kHz
            channel_mode_mask: 0x01, // Joint Stereo
            block_len_mask: 0x01,    // 16 blocks
            subbands_mask: 0x01,     // 8 subbands
            allocation_mask: 0x01,   // Loudness
            min_bitpool: 2,
            max_bitpool: 53,
        };
        assert!(valid_single.is_valid_single_config());

        // Reject 32 kHz (0x04)
        assert!(
            !SbcCodecInfo {
                frequency_mask: 0x04,
                ..valid_single
            }
            .is_valid_single_config()
        );
        // Reject multi-bit mask
        assert!(
            !SbcCodecInfo {
                frequency_mask: 0x03,
                ..valid_single
            }
            .is_valid_single_config()
        );
        assert!(
            !SbcCodecInfo {
                channel_mode_mask: 0x03,
                ..valid_single
            }
            .is_valid_single_config()
        );
        // Reject min > max
        assert!(
            !SbcCodecInfo {
                min_bitpool: 30,
                max_bitpool: 20,
                ..valid_single
            }
            .is_valid_single_config()
        );
        // Reject max > 53
        assert!(
            !SbcCodecInfo {
                max_bitpool: 54,
                ..valid_single
            }
            .is_valid_single_config()
        );
        // Reject min < 2
        assert!(
            !SbcCodecInfo {
                min_bitpool: 1,
                ..valid_single
            }
            .is_valid_single_config()
        );

        // Selection prefers 44.1 kHz, JointStereo, 16 blocks, 8 subbands, Loudness, intersected bitpool.
        let source_all = SbcCodecInfo {
            frequency_mask: 0x0F,
            channel_mode_mask: 0x0F,
            block_len_mask: 0x0F,
            subbands_mask: 0x03,
            allocation_mask: 0x03,
            min_bitpool: 2,
            max_bitpool: 64,
        };
        assert_eq!(source_all.select_from_source(), Some(valid_single));

        // Selection falls back cleanly when preferred bits aren't offered.
        let source_alt = SbcCodecInfo {
            frequency_mask: 0x01,    // 48 kHz
            channel_mode_mask: 0x04, // Dual
            block_len_mask: 0x04,    // 8 blocks
            subbands_mask: 0x02,     // 4 subbands
            allocation_mask: 0x02,   // SNR
            min_bitpool: 10,
            max_bitpool: 32,
        };
        assert_eq!(
            source_alt.select_from_source(),
            Some(SbcCodecInfo {
                frequency_mask: 0x01,
                channel_mode_mask: 0x04,
                block_len_mask: 0x04,
                subbands_mask: 0x02,
                allocation_mask: 0x02,
                min_bitpool: 10,
                max_bitpool: 32,
            })
        );

        // No overlap with sink capabilities -> None.
        let no_freq = SbcCodecInfo {
            frequency_mask: 0x0C, // 16 | 32 kHz only
            ..source_all
        };
        assert_eq!(no_freq.select_from_source(), None);

        let no_bitpool = SbcCodecInfo {
            min_bitpool: 54,
            max_bitpool: 60,
            ..source_all
        };
        assert_eq!(no_bitpool.select_from_source(), None);
    }

    #[test]
    fn signaling_round_trip_all_ids_and_general_reject_layout() {
        let all_ids = [
            SignalId::Discover,
            SignalId::GetCapabilities,
            SignalId::SetConfiguration,
            SignalId::GetConfiguration,
            SignalId::Reconfigure,
            SignalId::Open,
            SignalId::Start,
            SignalId::Close,
            SignalId::Suspend,
            SignalId::Abort,
            SignalId::GetAllCapabilities,
            SignalId::Unknown(0x0D),
        ];

        let mut reassembler = SignalingReassembler::new();
        for (i, &signal_id) in all_ids.iter().enumerate() {
            let msg = SignalingMessage {
                transaction_label: (i as u8) & 0x0F,
                message_type: MessageType::Command,
                signal_id,
                params: vec![0x11, 0x22, i as u8],
            };
            let wire = encode_signaling(&msg);
            let decoded = reassembler.push_packet(&wire).unwrap().unwrap();
            assert_eq!(decoded, msg);
        }

        // GeneralReject: AVDTP v1.3 §8.4.5 — strictly 2 bytes, no params.
        let gr = SignalingMessage {
            transaction_label: 5,
            message_type: MessageType::GeneralReject,
            signal_id: SignalId::Unknown(0x0D),
            params: vec![0xAA, 0xBB], // must be ignored by encoder
        };
        let gr_wire = encode_signaling(&gr);
        assert_eq!(gr_wire, vec![0x51, 0x0D]);
        let gr_decoded = reassembler.push_packet(&gr_wire).unwrap().unwrap();
        assert_eq!(
            gr_decoded,
            SignalingMessage {
                transaction_label: 5,
                message_type: MessageType::GeneralReject,
                signal_id: SignalId::Unknown(0x0D),
                params: Vec::new(),
            }
        );

        // Decoding a malformed GeneralReject with trailing params must fail.
        assert!(reassembler.push_packet(&[0x51, 0x0D, 0x00]).is_err());
    }

    #[test]
    fn capabilities_encode_decode_and_truncation() {
        let caps = vec![
            ServiceCapability::MediaTransport,
            ServiceCapability::MediaCodec {
                media_type: MEDIA_TYPE_AUDIO,
                codec_type: CODEC_TYPE_SBC,
                info: SbcCodecInfo::sink_capabilities().encode().to_vec(),
            },
            ServiceCapability::Unknown {
                category: 0x08,
                data: vec![0x01, 0x02],
            },
        ];

        let wire = encode_capabilities(&caps);
        assert_eq!(
            wire,
            vec![
                0x01, 0x00, // MediaTransport
                0x07, 0x06, 0x00, 0x00, 0x3F, 0xFF, 0x02, 0x35, // MediaCodec (SBC)
                0x08, 0x02, 0x01, 0x02, // Unknown
            ]
        );
        assert_eq!(decode_capabilities(&wire).unwrap(), caps);

        // Truncated LOSC header
        assert!(decode_capabilities(&[0x07]).is_err());
        // LOSC extends past slice end
        assert!(decode_capabilities(&[0x07, 0x06, 0x00, 0x00, 0x3F]).is_err());
        // MediaTransport with non-zero LOSC
        assert!(decode_capabilities(&[0x01, 0x01, 0x00]).is_err());
        // MediaCodec with LOSC < 2
        assert!(decode_capabilities(&[0x07, 0x01, 0x00]).is_err());
    }

    #[test]
    fn reassembler_multi_packet_and_error_guards() {
        let mut r = SignalingReassembler::new();

        // Start (tl=3, Start=1, ResponseAccept=2 => 0x36), num_signal_packets=3, signal_id=GetAllCapabilities(0x0C)
        let p_start = [0x36, 0x03, 0x0C, 0x01, 0x00];
        // Continue (tl=3, Continue=2, ResponseAccept=2 => 0x3A)
        let p_cont = [0x3A, 0x07, 0x06, 0x00, 0x00];
        // End (tl=3, End=3, ResponseAccept=2 => 0x3E)
        let p_end = [0x3E, 0x3F, 0xFF, 0x02, 0x35];

        assert_eq!(r.push_packet(&p_start).unwrap(), None);
        assert_eq!(r.push_packet(&p_cont).unwrap(), None);
        let msg = r.push_packet(&p_end).unwrap().unwrap();
        assert_eq!(
            msg,
            SignalingMessage {
                transaction_label: 3,
                message_type: MessageType::ResponseAccept,
                signal_id: SignalId::GetAllCapabilities,
                params: vec![0x01, 0x00, 0x07, 0x06, 0x00, 0x00, 0x3F, 0xFF, 0x02, 0x35],
            }
        );

        // Orphan Continue and End must error
        assert!(r.push_packet(&p_cont).is_err());
        assert!(r.push_packet(&p_end).is_err());

        // Start with num_signal_packets < 2 must error and clear state
        assert!(r.push_packet(&[0x46, 0x01, 0x02, 0xAA]).is_err());
        assert!(r.push_packet(&[0x4E, 0xBB]).is_err());

        // TL mismatch must error and clear state
        assert_eq!(r.push_packet(&[0x36, 0x02, 0x0C, 0x01]).unwrap(), None);
        assert!(r.push_packet(&[0x4E, 0x02]).is_err());
        // Previous reassembly must have been cleared
        assert!(r.push_packet(&[0x3E, 0x02]).is_err());

        // MessageType mismatch must error and clear state
        assert_eq!(r.push_packet(&[0x36, 0x02, 0x0C, 0x01]).unwrap(), None);
        assert!(r.push_packet(&[0x3C, 0x02]).is_err());
        assert!(r.push_packet(&[0x3E, 0x02]).is_err());

        // Premature End (num_signal_packets=3, End arrives as packet #2) must error and clear
        assert_eq!(r.push_packet(&p_start).unwrap(), None);
        assert!(r.push_packet(&p_end).is_err());
        assert!(r.push_packet(&p_cont).is_err());

        // Payload exceeding MAX_SIGNALING_REASSEMBLED_LEN (1024) must error and clear
        let mut big_start = vec![0x26, 0x02, 0x0C];
        big_start.extend(vec![0xAA; 600]);
        let mut big_end = vec![0x2E];
        big_end.extend(vec![0xBB; 425]); // 600 + 425 = 1025 > 1024
        assert_eq!(r.push_packet(&big_start).unwrap(), None);
        assert!(r.push_packet(&big_end).is_err());
        assert!(r.push_packet(&[0x2E, 0x01]).is_err());

        // Empty packet must error
        assert!(r.push_packet(&[]).is_err());
    }
}
