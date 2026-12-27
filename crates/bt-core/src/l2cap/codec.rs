//! L2CAP Basic Mode PDU framing and signaling channel (`CID 0x0001`) binary codec.

use crate::hci::codec::DecodeError;

/// Fixed L2CAP channel ID for the BR/EDR signaling channel.
pub const CID_SIGNALING: u16 = 0x0001;

/// Wraps a payload in an L2CAP Basic Mode PDU: `length (u16 LE) + cid (u16 LE) + payload`.
pub fn wrap_basic_pdu(cid: u16, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).expect("L2CAP basic PDU payload exceeds u16::MAX");
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&cid.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn invalid_u16_code(raw: u16) -> DecodeError {
    DecodeError::InvalidFlag(u8::try_from(raw).unwrap_or(0xFF))
}

/// Command Reject reason codes (Bluetooth Core Spec Vol 3, Part A, §4.1).
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    CommandNotUnderstood = 0x0000,
    SignalingMtuExceeded = 0x0001,
    InvalidCidInRequest = 0x0002,
}

impl TryFrom<u16> for RejectReason {
    type Error = DecodeError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0x0000 => Ok(Self::CommandNotUnderstood),
            0x0001 => Ok(Self::SignalingMtuExceeded),
            0x0002 => Ok(Self::InvalidCidInRequest),
            other => Err(invalid_u16_code(other)),
        }
    }
}

/// Connection Response result codes (Bluetooth Core Spec Vol 3, Part A, §4.3).
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnResult {
    Success = 0x0000,
    Pending = 0x0001,
    PsmNotSupported = 0x0002,
    SecurityBlock = 0x0003,
    NoResources = 0x0004,
}

impl TryFrom<u16> for ConnResult {
    type Error = DecodeError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0x0000 => Ok(Self::Success),
            0x0001 => Ok(Self::Pending),
            0x0002 => Ok(Self::PsmNotSupported),
            0x0003 => Ok(Self::SecurityBlock),
            0x0004 => Ok(Self::NoResources),
            other => Err(invalid_u16_code(other)),
        }
    }
}

/// Connection Response status codes when `result == ConnResult::Pending`.
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnStatus {
    NoFurtherInfo = 0x0000,
    AuthenticationPending = 0x0001,
    AuthorizationPending = 0x0002,
}

impl TryFrom<u16> for ConnStatus {
    type Error = DecodeError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0x0000 => Ok(Self::NoFurtherInfo),
            0x0001 => Ok(Self::AuthenticationPending),
            0x0002 => Ok(Self::AuthorizationPending),
            other => Err(invalid_u16_code(other)),
        }
    }
}

/// Configuration Response result codes (Bluetooth Core Spec Vol 3, Part A, §4.5).
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigResult {
    Success = 0x0000,
    UnacceptableParams = 0x0001,
    Rejected = 0x0002,
    UnknownOptions = 0x0003,
    Pending = 0x0004,
}

impl TryFrom<u16> for ConfigResult {
    type Error = DecodeError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0x0000 => Ok(Self::Success),
            0x0001 => Ok(Self::UnacceptableParams),
            0x0002 => Ok(Self::Rejected),
            0x0003 => Ok(Self::UnknownOptions),
            0x0004 => Ok(Self::Pending),
            other => Err(invalid_u16_code(other)),
        }
    }
}

/// Information Request/Response info types (Bluetooth Core Spec Vol 3, Part A, §4.10–§4.11).
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfoType {
    ConnectionlessMtu = 0x0001,
    ExtendedFeatures = 0x0002,
    FixedChannels = 0x0003,
}

impl TryFrom<u16> for InfoType {
    type Error = DecodeError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0x0001 => Ok(Self::ConnectionlessMtu),
            0x0002 => Ok(Self::ExtendedFeatures),
            0x0003 => Ok(Self::FixedChannels),
            other => Err(invalid_u16_code(other)),
        }
    }
}

/// Information Response result codes (Bluetooth Core Spec Vol 3, Part A, §4.11).
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfoResult {
    Success = 0x0000,
    NotSupported = 0x0001,
}

impl TryFrom<u16> for InfoResult {
    type Error = DecodeError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0x0000 => Ok(Self::Success),
            0x0001 => Ok(Self::NotSupported),
            other => Err(invalid_u16_code(other)),
        }
    }
}

/// L2CAP Configuration Option TLV (Bluetooth Core Spec Vol 3, Part A, §5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigOption {
    Mtu(u16),
    FlushTimeout(u16),
    Qos(Vec<u8>),
    RetransmissionFlowControl(Vec<u8>),
    Unknown { opt_type: u8, data: Vec<u8> },
}

impl ConfigOption {
    /// Returns the wire option type byte.
    pub fn opt_type(&self) -> u8 {
        match self {
            Self::Mtu(_) => 0x01,
            Self::FlushTimeout(_) => 0x02,
            Self::Qos(_) => 0x03,
            Self::RetransmissionFlowControl(_) => 0x04,
            Self::Unknown { opt_type, .. } => *opt_type,
        }
    }

    /// Returns `true` if the option type's hint bit (bit 7) is set.
    pub fn is_hint(&self) -> bool {
        self.opt_type() & 0x80 != 0
    }
}

/// L2CAP signaling channel command (Bluetooth Core Spec Vol 3, Part A, §4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SigCommand {
    CommandReject {
        id: u8,
        reason: RejectReason,
        data: Vec<u8>,
    },
    ConnectionRequest {
        id: u8,
        psm: u16,
        source_cid: u16,
    },
    ConnectionResponse {
        id: u8,
        dest_cid: u16,
        source_cid: u16,
        result: ConnResult,
        status: ConnStatus,
    },
    ConfigurationRequest {
        id: u8,
        dest_cid: u16,
        flags: u16,
        options: Vec<ConfigOption>,
    },
    ConfigurationResponse {
        id: u8,
        source_cid: u16,
        flags: u16,
        result: ConfigResult,
        options: Vec<ConfigOption>,
    },
    DisconnectionRequest {
        id: u8,
        dest_cid: u16,
        source_cid: u16,
    },
    DisconnectionResponse {
        id: u8,
        dest_cid: u16,
        source_cid: u16,
    },
    EchoRequest {
        id: u8,
        data: Vec<u8>,
    },
    EchoResponse {
        id: u8,
        data: Vec<u8>,
    },
    InformationRequest {
        id: u8,
        info_type: InfoType,
    },
    InformationResponse {
        id: u8,
        info_type: InfoType,
        result: InfoResult,
        data: Vec<u8>,
    },
    Unknown {
        code: u8,
        id: u8,
        data: Vec<u8>,
    },
}

fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16, DecodeError> {
    let bytes = buf.get(offset..offset + 2).ok_or(DecodeError::Truncated)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn require_len(actual: usize, expected: usize) -> Result<(), DecodeError> {
    if actual != expected {
        return Err(DecodeError::LengthMismatch { expected, actual });
    }
    Ok(())
}

fn encode_config_options(options: &[ConfigOption], out: &mut Vec<u8>) {
    for opt in options {
        out.push(opt.opt_type());
        match opt {
            ConfigOption::Mtu(mtu) => {
                out.push(2);
                out.extend_from_slice(&mtu.to_le_bytes());
            }
            ConfigOption::FlushTimeout(timeout) => {
                out.push(2);
                out.extend_from_slice(&timeout.to_le_bytes());
            }
            ConfigOption::Qos(data)
            | ConfigOption::RetransmissionFlowControl(data)
            | ConfigOption::Unknown { data, .. } => {
                let len = u8::try_from(data.len())
                    .expect("L2CAP configuration option exceeds u8::MAX");
                out.push(len);
                out.extend_from_slice(data);
            }
        }
    }
}

fn decode_config_options(data: &[u8]) -> Result<Vec<ConfigOption>, DecodeError> {
    let mut options = Vec::new();
    let mut offset = 0usize;

    while offset < data.len() {
        let header = data.get(offset..offset + 2).ok_or(DecodeError::Truncated)?;
        let opt_type = header[0];
        let opt_len = usize::from(header[1]);
        let start = offset + 2;
        let end = start.checked_add(opt_len).ok_or(DecodeError::Truncated)?;
        let opt_data = data.get(start..end).ok_or(DecodeError::Truncated)?;

        let option = match opt_type {
            0x01 => {
                require_len(opt_len, 2)?;
                ConfigOption::Mtu(u16::from_le_bytes([opt_data[0], opt_data[1]]))
            }
            0x02 => {
                require_len(opt_len, 2)?;
                ConfigOption::FlushTimeout(u16::from_le_bytes([opt_data[0], opt_data[1]]))
            }
            0x03 => ConfigOption::Qos(opt_data.to_vec()),
            0x04 => ConfigOption::RetransmissionFlowControl(opt_data.to_vec()),
            other => ConfigOption::Unknown {
                opt_type: other,
                data: opt_data.to_vec(),
            },
        };
        options.push(option);
        offset = end;
    }

    Ok(options)
}

/// Encodes a single L2CAP signaling command: `code (1) + id (1) + len LE (2) + data`.
pub fn encode_sig_command(cmd: &SigCommand) -> Vec<u8> {
    let mut body = Vec::new();
    let (code, id) = match cmd {
        SigCommand::CommandReject { id, reason, data } => {
            body.extend_from_slice(&(*reason as u16).to_le_bytes());
            body.extend_from_slice(data);
            (0x01u8, *id)
        }
        SigCommand::ConnectionRequest {
            id,
            psm,
            source_cid,
        } => {
            body.extend_from_slice(&psm.to_le_bytes());
            body.extend_from_slice(&source_cid.to_le_bytes());
            (0x02, *id)
        }
        SigCommand::ConnectionResponse {
            id,
            dest_cid,
            source_cid,
            result,
            status,
        } => {
            body.extend_from_slice(&dest_cid.to_le_bytes());
            body.extend_from_slice(&source_cid.to_le_bytes());
            body.extend_from_slice(&(*result as u16).to_le_bytes());
            body.extend_from_slice(&(*status as u16).to_le_bytes());
            (0x03, *id)
        }
        SigCommand::ConfigurationRequest {
            id,
            dest_cid,
            flags,
            options,
        } => {
            body.extend_from_slice(&dest_cid.to_le_bytes());
            body.extend_from_slice(&flags.to_le_bytes());
            encode_config_options(options, &mut body);
            (0x04, *id)
        }
        SigCommand::ConfigurationResponse {
            id,
            source_cid,
            flags,
            result,
            options,
        } => {
            body.extend_from_slice(&source_cid.to_le_bytes());
            body.extend_from_slice(&flags.to_le_bytes());
            body.extend_from_slice(&(*result as u16).to_le_bytes());
            encode_config_options(options, &mut body);
            (0x05, *id)
        }
        SigCommand::DisconnectionRequest {
            id,
            dest_cid,
            source_cid,
        } => {
            body.extend_from_slice(&dest_cid.to_le_bytes());
            body.extend_from_slice(&source_cid.to_le_bytes());
            (0x06, *id)
        }
        SigCommand::DisconnectionResponse {
            id,
            dest_cid,
            source_cid,
        } => {
            body.extend_from_slice(&dest_cid.to_le_bytes());
            body.extend_from_slice(&source_cid.to_le_bytes());
            (0x07, *id)
        }
        SigCommand::EchoRequest { id, data } => {
            body.extend_from_slice(data);
            (0x08, *id)
        }
        SigCommand::EchoResponse { id, data } => {
            body.extend_from_slice(data);
            (0x09, *id)
        }
        SigCommand::InformationRequest { id, info_type } => {
            body.extend_from_slice(&(*info_type as u16).to_le_bytes());
            (0x0A, *id)
        }
        SigCommand::InformationResponse {
            id,
            info_type,
            result,
            data,
        } => {
            body.extend_from_slice(&(*info_type as u16).to_le_bytes());
            body.extend_from_slice(&(*result as u16).to_le_bytes());
            body.extend_from_slice(data);
            (0x0B, *id)
        }
        SigCommand::Unknown { code, id, data } => {
            body.extend_from_slice(data);
            (*code, *id)
        }
    };

    let len = u16::try_from(body.len()).expect("L2CAP signaling command payload exceeds u16::MAX");
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(code);
    out.push(id);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Decodes one or more concatenated L2CAP signaling commands from a signaling PDU payload.
pub fn decode_sig_commands(pdu: &[u8]) -> Result<Vec<SigCommand>, DecodeError> {
    let mut commands = Vec::new();
    let mut offset = 0usize;

    while offset < pdu.len() {
        let header = pdu.get(offset..offset + 4).ok_or(DecodeError::Truncated)?;
        let code = header[0];
        let id = header[1];
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let start = offset + 4;
        let end = start.checked_add(len).ok_or(DecodeError::Truncated)?;
        let body = pdu.get(start..end).ok_or(DecodeError::Truncated)?;

        let cmd = match code {
            0x01 => {
                let reason = RejectReason::try_from(read_u16_le(body, 0)?)?;
                let data = &body[2..];
                let expected = match reason {
                    RejectReason::CommandNotUnderstood => 0,
                    RejectReason::SignalingMtuExceeded => 2,
                    RejectReason::InvalidCidInRequest => 4,
                };
                require_len(data.len(), expected)?;
                SigCommand::CommandReject {
                    id,
                    reason,
                    data: data.to_vec(),
                }
            }
            0x02 => {
                require_len(body.len(), 4)?;
                SigCommand::ConnectionRequest {
                    id,
                    psm: read_u16_le(body, 0)?,
                    source_cid: read_u16_le(body, 2)?,
                }
            }
            0x03 => {
                require_len(body.len(), 8)?;
                SigCommand::ConnectionResponse {
                    id,
                    dest_cid: read_u16_le(body, 0)?,
                    source_cid: read_u16_le(body, 2)?,
                    result: ConnResult::try_from(read_u16_le(body, 4)?)?,
                    status: ConnStatus::try_from(read_u16_le(body, 6)?)?,
                }
            }
            0x04 => {
                let dest_cid = read_u16_le(body, 0)?;
                let flags = read_u16_le(body, 2)?;
                let options = decode_config_options(&body[4..])?;
                SigCommand::ConfigurationRequest {
                    id,
                    dest_cid,
                    flags,
                    options,
                }
            }
            0x05 => {
                let source_cid = read_u16_le(body, 0)?;
                let flags = read_u16_le(body, 2)?;
                let result = ConfigResult::try_from(read_u16_le(body, 4)?)?;
                let options = decode_config_options(&body[6..])?;
                SigCommand::ConfigurationResponse {
                    id,
                    source_cid,
                    flags,
                    result,
                    options,
                }
            }
            0x06 => {
                require_len(body.len(), 4)?;
                SigCommand::DisconnectionRequest {
                    id,
                    dest_cid: read_u16_le(body, 0)?,
                    source_cid: read_u16_le(body, 2)?,
                }
            }
            0x07 => {
                require_len(body.len(), 4)?;
                SigCommand::DisconnectionResponse {
                    id,
                    dest_cid: read_u16_le(body, 0)?,
                    source_cid: read_u16_le(body, 2)?,
                }
            }
            0x08 => SigCommand::EchoRequest {
                id,
                data: body.to_vec(),
            },
            0x09 => SigCommand::EchoResponse {
                id,
                data: body.to_vec(),
            },
            0x0A => {
                require_len(body.len(), 2)?;
                SigCommand::InformationRequest {
                    id,
                    info_type: InfoType::try_from(read_u16_le(body, 0)?)?,
                }
            }
            0x0B => {
                let info_type = InfoType::try_from(read_u16_le(body, 0)?)?;
                let result = InfoResult::try_from(read_u16_le(body, 2)?)?;
                let data = &body[4..];
                let expected = match result {
                    InfoResult::NotSupported => 0,
                    InfoResult::Success => match info_type {
                        InfoType::ConnectionlessMtu => 2,
                        InfoType::ExtendedFeatures => 4,
                        InfoType::FixedChannels => 8,
                    },
                };
                require_len(data.len(), expected)?;
                SigCommand::InformationResponse {
                    id,
                    info_type,
                    result,
                    data: data.to_vec(),
                }
            }
            other => SigCommand::Unknown {
                code: other,
                id,
                data: body.to_vec(),
            },
        };

        commands.push(cmd);
        offset = end;
    }

    Ok(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_basic_pdu_writes_le_length_and_cid() {
        assert_eq!(
            wrap_basic_pdu(CID_SIGNALING, &[0xAA, 0xBB]),
            vec![0x02, 0x00, 0x01, 0x00, 0xAA, 0xBB]
        );
    }

    #[test]
    fn sig_commands_round_trip_all_variants() {
        let cases = vec![
            SigCommand::CommandReject {
                id: 1,
                reason: RejectReason::CommandNotUnderstood,
                data: vec![],
            },
            SigCommand::CommandReject {
                id: 2,
                reason: RejectReason::SignalingMtuExceeded,
                data: 672u16.to_le_bytes().to_vec(),
            },
            SigCommand::CommandReject {
                id: 3,
                reason: RejectReason::InvalidCidInRequest,
                data: vec![0x40, 0x00, 0x41, 0x00],
            },
            SigCommand::ConnectionRequest {
                id: 4,
                psm: 0x0001,
                source_cid: 0x0040,
            },
            SigCommand::ConnectionResponse {
                id: 5,
                dest_cid: 0x0041,
                source_cid: 0x0040,
                result: ConnResult::Success,
                status: ConnStatus::NoFurtherInfo,
            },
            SigCommand::ConnectionResponse {
                id: 6,
                dest_cid: 0x0000,
                source_cid: 0x0040,
                result: ConnResult::Pending,
                status: ConnStatus::AuthorizationPending,
            },
            SigCommand::ConfigurationRequest {
                id: 7,
                dest_cid: 0x0041,
                flags: 0x0000,
                options: vec![
                    ConfigOption::Mtu(672),
                    ConfigOption::FlushTimeout(0xFFFF),
                    ConfigOption::Qos(vec![0x00; 22]),
                    ConfigOption::RetransmissionFlowControl(vec![0x00; 9]),
                    ConfigOption::Unknown {
                        opt_type: 0x85,
                        data: vec![0x11, 0x22],
                    },
                ],
            },
            SigCommand::ConfigurationResponse {
                id: 8,
                source_cid: 0x0040,
                flags: 0x0000,
                result: ConfigResult::Success,
                options: vec![ConfigOption::Mtu(672)],
            },
            SigCommand::DisconnectionRequest {
                id: 9,
                dest_cid: 0x0041,
                source_cid: 0x0040,
            },
            SigCommand::DisconnectionResponse {
                id: 10,
                dest_cid: 0x0041,
                source_cid: 0x0040,
            },
            SigCommand::EchoRequest {
                id: 11,
                data: vec![0xDE, 0xAD, 0xBE, 0xEF],
            },
            SigCommand::EchoResponse {
                id: 12,
                data: vec![0xDE, 0xAD, 0xBE, 0xEF],
            },
            SigCommand::InformationRequest {
                id: 13,
                info_type: InfoType::ExtendedFeatures,
            },
            SigCommand::InformationRequest {
                id: 14,
                info_type: InfoType::FixedChannels,
            },
            SigCommand::InformationResponse {
                id: 15,
                info_type: InfoType::ExtendedFeatures,
                result: InfoResult::Success,
                data: 0x0000_0080u32.to_le_bytes().to_vec(),
            },
            SigCommand::InformationResponse {
                id: 16,
                info_type: InfoType::FixedChannels,
                result: InfoResult::Success,
                data: 0x0000_0000_0000_0002u64.to_le_bytes().to_vec(),
            },
            SigCommand::InformationResponse {
                id: 17,
                info_type: InfoType::ConnectionlessMtu,
                result: InfoResult::NotSupported,
                data: vec![],
            },
        ];

        for cmd in cases {
            let encoded = encode_sig_command(&cmd);
            let decoded = decode_sig_commands(&encoded).expect("valid signaling command");
            assert_eq!(decoded, vec![cmd]);
        }

        assert!(
            !ConfigOption::Mtu(672).is_hint(),
            "standard MTU option is not a hint"
        );
        assert!(
            ConfigOption::Unknown {
                opt_type: 0x85,
                data: vec![0x11, 0x22],
            }
            .is_hint(),
            "option type 0x85 has hint bit 7 set"
        );
    }

    #[test]
    fn decode_batched_signaling_commands_and_unknown() {
        let info_req = SigCommand::InformationRequest {
            id: 0x01,
            info_type: InfoType::ExtendedFeatures,
        };
        let unknown = SigCommand::Unknown {
            code: 0x7F,
            id: 0x02,
            data: vec![0x10, 0x20, 0x30],
        };

        let mut pdu = encode_sig_command(&info_req);
        pdu.extend_from_slice(&encode_sig_command(&unknown));

        let decoded = decode_sig_commands(&pdu).expect("batched signaling PDU");
        assert_eq!(decoded, vec![info_req, unknown]);
    }

    #[test]
    fn decode_truncated_signaling_or_option_returns_error() {
        // Header shorter than 4 bytes.
        assert_eq!(decode_sig_commands(&[0x0A, 0x01, 0x02]), Err(DecodeError::Truncated));

        // Declared length exceeds remaining slice.
        assert_eq!(
            decode_sig_commands(&[0x0A, 0x01, 0x04, 0x00, 0x02, 0x00]),
            Err(DecodeError::Truncated)
        );

        // ConfigurationRequest with MTU option having opt_len != 2 (opt_len = 1).
        let bad_mtu_opt = [
            0x04, 0x01, 0x07, 0x00, // code=ConfigReq, id=1, len=7
            0x41, 0x00, // dest_cid = 0x0041
            0x00, 0x00, // flags = 0
            0x01, 0x01, 0xA0, // option type=MTU (0x01), len=1 (invalid), data=[0xA0]
        ];
        assert_eq!(
            decode_sig_commands(&bad_mtu_opt),
            Err(DecodeError::LengthMismatch {
                expected: 2,
                actual: 1,
            })
        );

        // ConfigurationRequest with FlushTimeout option having opt_len != 2 (opt_len = 3).
        let bad_flush_opt = [
            0x04, 0x02, 0x09, 0x00, // code=ConfigReq, id=2, len=9
            0x41, 0x00, // dest_cid = 0x0041
            0x00, 0x00, // flags = 0
            0x02, 0x03, 0xFF, 0xFF, 0x00, // FlushTimeout len=3 (invalid)
        ];
        assert_eq!(
            decode_sig_commands(&bad_flush_opt),
            Err(DecodeError::LengthMismatch {
                expected: 2,
                actual: 3,
            })
        );

        // Truncated option header (1 byte remaining).
        let trunc_opt_hdr = [
            0x04, 0x03, 0x05, 0x00, // code=ConfigReq, id=3, len=5
            0x41, 0x00, 0x00, 0x00, // dest_cid, flags
            0x01, // truncated TLV header
        ];
        assert_eq!(decode_sig_commands(&trunc_opt_hdr), Err(DecodeError::Truncated));

        // Option length exceeds remaining option bytes.
        let trunc_opt_data = [
            0x04, 0x04, 0x07, 0x00, // code=ConfigReq, id=4, len=7
            0x41, 0x00, 0x00, 0x00, // dest_cid, flags
            0x01, 0x02, 0xA0, // MTU len=2, only 1 byte present
        ];
        assert_eq!(decode_sig_commands(&trunc_opt_data), Err(DecodeError::Truncated));
    }

    #[test]
    fn decode_empty_signaling_pdu_returns_empty_vec() {
        assert_eq!(decode_sig_commands(&[]), Ok(vec![]));
    }

    #[test]
    fn decode_rejects_mismatched_fixed_command_lengths() {
        // InformationRequest with 1 byte instead of 2.
        assert_eq!(
            decode_sig_commands(&[0x0A, 0x01, 0x01, 0x00, 0x02]),
            Err(DecodeError::LengthMismatch {
                expected: 2,
                actual: 1,
            })
        );
        // CommandReject SignalingMtuExceeded with 0 bytes instead of 2.
        assert_eq!(
            decode_sig_commands(&[0x01, 0x01, 0x02, 0x00, 0x01, 0x00]),
            Err(DecodeError::LengthMismatch {
                expected: 2,
                actual: 0,
            })
        );
        // InformationResponse ExtendedFeatures Success with 2 bytes instead of 4.
        assert_eq!(
            decode_sig_commands(&[0x0B, 0x01, 0x06, 0x00, 0x02, 0x00, 0x00, 0x00, 0x80, 0x00]),
            Err(DecodeError::LengthMismatch {
                expected: 4,
                actual: 2,
            })
        );
    }
}
