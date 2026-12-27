use crate::types::{BdAddr, ConnHandle, LinkKey, ScanEnable};

/// Default HCI event mask enabling standard Classic + SSP events without LE Meta (bit 61).
///
/// Byte 6 (`0xA7`) enables bits 48, 49, 50, 53, and 55:
/// IO Capability Request, IO Capability Response, User Confirmation Request,
/// Simple Pairing Complete, and Link Supervision Timeout Changed.
pub const DEFAULT_EVENT_MASK: u64 = 0x00A7_1FFF_FFFF_FFFF;

/// Default Class of Device in little-endian wire order (`0x240414`):
/// Audio + Rendering service, Audio/Video major class, Loudspeaker minor class.
pub const DEFAULT_COD: [u8; 3] = [0x14, 0x04, 0x24];

/// Returns `true` if `(opcode, params)` is known to hang or misbehave on CSR8510 clone dongles.
///
/// Blocks `Set_Event_Filter` (`0x0C05`) with `Filter_Type = 0x00` (Clear All Filters),
/// plus stored-link-key and erroneous-data-reporting commands (`0x0C0D`, `0x0C11`, `0x0C12`,
/// `0x0C5A`, `0x0C5B`).
pub fn is_forbidden_csr_command(opcode: u16, params: &[u8]) -> bool {
    match opcode {
        0x0C05 => params.first() == Some(&0x00),
        0x0C0D | 0x0C11 | 0x0C12 | 0x0C5A | 0x0C5B => true,
        _ => false,
    }
}

/// Builds a 240-byte NUL-padded Extended Inquiry Response payload containing the local name
/// and 16-bit service class UUIDs.
pub fn build_eir_data(local_name: &str, service_uuid16: &[u16]) -> [u8; 240] {
    let mut out = [0u8; 240];
    let mut pos = 0usize;

    if !local_name.is_empty() {
        const MAX_NAME_BYTES: usize = 238; // 240 - len(1) - type(1)
        let (ad_type, name_end) = if local_name.len() <= MAX_NAME_BYTES {
            (0x09u8, local_name.len()) // Complete Local Name
        } else {
            let mut end = MAX_NAME_BYTES;
            while !local_name.is_char_boundary(end) {
                end -= 1;
            }
            (0x08u8, end) // Shortened Local Name
        };
        if name_end > 0 {
            out[pos] = (1 + name_end) as u8;
            out[pos + 1] = ad_type;
            out[pos + 2..pos + 2 + name_end].copy_from_slice(&local_name.as_bytes()[..name_end]);
            pos += 2 + name_end;
        }
    }

    if !service_uuid16.is_empty() {
        let remaining = out.len() - pos;
        if remaining >= 4 {
            let max_uuids = (remaining - 2) / 2;
            let count = service_uuid16.len().min(max_uuids);
            let ad_type = if count == service_uuid16.len() {
                0x03u8 // Complete List of 16-bit Service Class UUIDs
            } else {
                0x02u8 // Incomplete List of 16-bit Service Class UUIDs
            };
            out[pos] = (1 + count * 2) as u8;
            out[pos + 1] = ad_type;
            pos += 2;
            for &uuid in &service_uuid16[..count] {
                out[pos..pos + 2].copy_from_slice(&uuid.to_le_bytes());
                pos += 2;
            }
        }
    }

    out
}

/// HCI commands emitted by the M1 host state machine.
#[allow(clippy::large_enum_variant)] // Keep inline `[u8; 240]` EIR buffer to match HCI/brief API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HciCommand {
    Reset,
    ReadLocalVersion,
    ReadBdAddr,
    ReadBufferSize,
    SetEventMask(u64),
    WriteSimplePairingMode(bool),
    WriteLocalName(String),
    WriteExtendedInquiryResponse {
        fec_required: u8,
        data: [u8; 240],
    },
    WriteClassOfDevice([u8; 3]),
    WriteScanEnable(ScanEnable),
    CreateConnection {
        bd_addr: BdAddr,
        packet_type: u16,
        page_scan_rep_mode: u8,
        clock_offset: u16,
        allow_role_switch: u8,
    },
    Disconnect {
        handle: ConnHandle,
        reason: u8,
    },
    CreateConnectionCancel(BdAddr),
    AcceptConnectionRequest {
        bd_addr: BdAddr,
        role: u8,
    },
    RejectConnectionRequest {
        bd_addr: BdAddr,
        reason: u8,
    },
    LinkKeyRequestReply {
        bd_addr: BdAddr,
        link_key: LinkKey,
    },
    LinkKeyRequestNegativeReply(BdAddr),
    AuthenticationRequested(ConnHandle),
    SetConnectionEncryption {
        handle: ConnHandle,
        enable: bool,
    },
    IoCapabilityRequestReply {
        bd_addr: BdAddr,
        io_cap: u8,
        oob_present: u8,
        auth_req: u8,
    },
    IoCapabilityRequestNegativeReply {
        bd_addr: BdAddr,
        reason: u8,
    },
    UserConfirmationRequestReply(BdAddr),
    UserConfirmationRequestNegativeReply(BdAddr),
}

impl HciCommand {
    /// Returns the 16-bit HCI opcode (OGF << 10 | OCF).
    pub fn opcode(&self) -> u16 {
        match self {
            Self::Reset => 0x0C03,
            Self::ReadLocalVersion => 0x1001,
            Self::ReadBdAddr => 0x1009,
            Self::ReadBufferSize => 0x1005,
            Self::SetEventMask(_) => 0x0C01,
            Self::WriteSimplePairingMode(_) => 0x0C56,
            Self::WriteLocalName(_) => 0x0C13,
            Self::WriteExtendedInquiryResponse { .. } => 0x0C52,
            Self::WriteClassOfDevice(_) => 0x0C24,
            Self::WriteScanEnable(_) => 0x0C1A,
            Self::CreateConnection { .. } => 0x0405,
            Self::Disconnect { .. } => 0x0406,
            Self::CreateConnectionCancel(_) => 0x0408,
            Self::AcceptConnectionRequest { .. } => 0x0409,
            Self::RejectConnectionRequest { .. } => 0x040A,
            Self::LinkKeyRequestReply { .. } => 0x040B,
            Self::LinkKeyRequestNegativeReply(_) => 0x040C,
            Self::AuthenticationRequested(_) => 0x0411,
            Self::SetConnectionEncryption { .. } => 0x0413,
            Self::IoCapabilityRequestReply { .. } => 0x042B,
            Self::IoCapabilityRequestNegativeReply { .. } => 0x0434,
            Self::UserConfirmationRequestReply(_) => 0x042C,
            Self::UserConfirmationRequestNegativeReply(_) => 0x042D,
        }
    }
}

/// Encodes an [`HciCommand`] into wire format: `opcode LE (2) + param_len (1) + params`.
pub fn encode_command(cmd: &HciCommand) -> Vec<u8> {
    let mut params = Vec::new();
    match cmd {
        HciCommand::Reset
        | HciCommand::ReadLocalVersion
        | HciCommand::ReadBdAddr
        | HciCommand::ReadBufferSize => {}
        HciCommand::SetEventMask(mask) => params.extend_from_slice(&mask.to_le_bytes()),
        HciCommand::WriteSimplePairingMode(enabled) => params.push(u8::from(*enabled)),
        HciCommand::WriteLocalName(name) => {
            let mut buf = [0u8; 248];
            let mut end = name.len().min(247);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            buf[..end].copy_from_slice(&name.as_bytes()[..end]);
            params.extend_from_slice(&buf);
        }
        HciCommand::WriteExtendedInquiryResponse { fec_required, data } => {
            params.reserve(241);
            params.push(*fec_required);
            params.extend_from_slice(data);
        }
        HciCommand::WriteClassOfDevice(cod) => params.extend_from_slice(cod),
        HciCommand::WriteScanEnable(mode) => params.push(*mode as u8),
        HciCommand::CreateConnection {
            bd_addr,
            packet_type,
            page_scan_rep_mode,
            clock_offset,
            allow_role_switch,
        } => {
            params.reserve(13);
            params.extend_from_slice(&bd_addr.0);
            params.extend_from_slice(&packet_type.to_le_bytes());
            params.push(*page_scan_rep_mode);
            params.push(0x00); // Reserved byte per BT Core Spec Vol 4, Part E, §7.1.5
            params.extend_from_slice(&clock_offset.to_le_bytes());
            params.push(*allow_role_switch);
        }
        HciCommand::Disconnect { handle, reason } => {
            params.extend_from_slice(&handle.raw().to_le_bytes());
            params.push(*reason);
        }
        HciCommand::CreateConnectionCancel(bd_addr)
        | HciCommand::LinkKeyRequestNegativeReply(bd_addr)
        | HciCommand::UserConfirmationRequestReply(bd_addr)
        | HciCommand::UserConfirmationRequestNegativeReply(bd_addr) => {
            params.extend_from_slice(&bd_addr.0);
        }
        HciCommand::AcceptConnectionRequest { bd_addr, role } => {
            params.extend_from_slice(&bd_addr.0);
            params.push(*role);
        }
        HciCommand::RejectConnectionRequest { bd_addr, reason } => {
            params.extend_from_slice(&bd_addr.0);
            params.push(*reason);
        }
        HciCommand::LinkKeyRequestReply { bd_addr, link_key } => {
            params.reserve(22);
            params.extend_from_slice(&bd_addr.0);
            params.extend_from_slice(&link_key.0);
        }
        HciCommand::AuthenticationRequested(handle) => {
            params.extend_from_slice(&handle.raw().to_le_bytes());
        }
        HciCommand::SetConnectionEncryption { handle, enable } => {
            params.extend_from_slice(&handle.raw().to_le_bytes());
            params.push(u8::from(*enable));
        }
        HciCommand::IoCapabilityRequestReply {
            bd_addr,
            io_cap,
            oob_present,
            auth_req,
        } => {
            params.extend_from_slice(&bd_addr.0);
            params.push(*io_cap);
            params.push(*oob_present);
            params.push(*auth_req);
        }
        HciCommand::IoCapabilityRequestNegativeReply { bd_addr, reason } => {
            params.extend_from_slice(&bd_addr.0);
            params.push(*reason);
        }
    }

    let mut frame = Vec::with_capacity(3 + params.len());
    frame.extend_from_slice(&cmd.opcode().to_le_bytes());
    frame.push(params.len() as u8);
    frame.extend_from_slice(&params);
    frame
}

/// Errors produced when decoding HCI events or ACL headers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("packet truncated")]
    Truncated,
    #[error("length mismatch: expected {expected} bytes, got {actual}")]
    LengthMismatch { expected: usize, actual: usize },
    #[error("invalid flag value: 0x{0:02X}")]
    InvalidFlag(u8),
}

/// Decoded HCI events handled by the M1 Classic pairing stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HciEvent {
    ConnectionComplete {
        status: u8,
        handle: ConnHandle,
        bd_addr: BdAddr,
        link_type: u8,
        encryption_enabled: bool,
    },
    ConnectionRequest {
        bd_addr: BdAddr,
        class_of_device: [u8; 3],
        link_type: u8,
    },
    DisconnectionComplete {
        status: u8,
        handle: ConnHandle,
        reason: u8,
    },
    AuthenticationComplete {
        status: u8,
        handle: ConnHandle,
    },
    EncryptionChange {
        status: u8,
        handle: ConnHandle,
        enabled: bool,
    },
    CommandComplete {
        num_hci_command_packets: u8,
        opcode: u16,
        return_params: Vec<u8>,
    },
    CommandStatus {
        status: u8,
        num_hci_command_packets: u8,
        opcode: u16,
    },
    HardwareError {
        code: u8,
    },
    NumberOfCompletedPackets {
        entries: Vec<(ConnHandle, u16)>,
    },
    LinkKeyRequest {
        bd_addr: BdAddr,
    },
    LinkKeyNotification {
        bd_addr: BdAddr,
        link_key: LinkKey,
        key_type: u8,
    },
    IoCapabilityRequest {
        bd_addr: BdAddr,
    },
    IoCapabilityResponse {
        bd_addr: BdAddr,
        io_cap: u8,
        oob_present: u8,
        auth_req: u8,
    },
    UserConfirmationRequest {
        bd_addr: BdAddr,
        numeric_value: u32,
    },
    SimplePairingComplete {
        status: u8,
        bd_addr: BdAddr,
    },
    Unknown {
        code: u8,
        params: Vec<u8>,
    },
}

fn require_exact_len(params: &[u8], expected: usize) -> Result<(), DecodeError> {
    if params.len() != expected {
        return Err(DecodeError::LengthMismatch {
            expected,
            actual: params.len(),
        });
    }
    Ok(())
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn read_bd_addr(buf: &[u8], offset: usize) -> BdAddr {
    let mut addr = [0u8; 6];
    addr.copy_from_slice(&buf[offset..offset + 6]);
    BdAddr(addr)
}

/// Decodes a single HCI event packet (`event_code`, `param_len`, `params...`).
pub fn decode_event(raw: &[u8]) -> Result<HciEvent, DecodeError> {
    if raw.len() < 2 {
        return Err(DecodeError::Truncated);
    }
    let code = raw[0];
    let declared_len = raw[1] as usize;
    let params = &raw[2..];
    if params.len() != declared_len {
        return Err(DecodeError::LengthMismatch {
            expected: declared_len,
            actual: params.len(),
        });
    }

    match code {
        0x03 => {
            require_exact_len(params, 11)?;
            Ok(HciEvent::ConnectionComplete {
                status: params[0],
                handle: ConnHandle::new(read_u16_le(params, 1)),
                bd_addr: read_bd_addr(params, 3),
                link_type: params[9],
                encryption_enabled: params[10] != 0,
            })
        }
        0x04 => {
            require_exact_len(params, 10)?;
            Ok(HciEvent::ConnectionRequest {
                bd_addr: read_bd_addr(params, 0),
                class_of_device: [params[6], params[7], params[8]],
                link_type: params[9],
            })
        }
        0x05 => {
            require_exact_len(params, 4)?;
            Ok(HciEvent::DisconnectionComplete {
                status: params[0],
                handle: ConnHandle::new(read_u16_le(params, 1)),
                reason: params[3],
            })
        }
        0x06 => {
            require_exact_len(params, 3)?;
            Ok(HciEvent::AuthenticationComplete {
                status: params[0],
                handle: ConnHandle::new(read_u16_le(params, 1)),
            })
        }
        0x08 => {
            require_exact_len(params, 4)?;
            Ok(HciEvent::EncryptionChange {
                status: params[0],
                handle: ConnHandle::new(read_u16_le(params, 1)),
                enabled: params[3] != 0,
            })
        }
        0x0E => {
            if params.len() < 3 {
                return Err(DecodeError::LengthMismatch {
                    expected: 3,
                    actual: params.len(),
                });
            }
            Ok(HciEvent::CommandComplete {
                num_hci_command_packets: params[0],
                opcode: read_u16_le(params, 1),
                return_params: params[3..].to_vec(),
            })
        }
        0x0F => {
            require_exact_len(params, 4)?;
            Ok(HciEvent::CommandStatus {
                status: params[0],
                num_hci_command_packets: params[1],
                opcode: read_u16_le(params, 2),
            })
        }
        0x10 => {
            require_exact_len(params, 1)?;
            Ok(HciEvent::HardwareError { code: params[0] })
        }
        0x13 => {
            if params.is_empty() {
                return Err(DecodeError::LengthMismatch {
                    expected: 1,
                    actual: 0,
                });
            }
            let num_handles = params[0] as usize;
            let expected = 1 + num_handles * 4;
            require_exact_len(params, expected)?;
            // BT Core Spec Vol 4, Part E, §7.7.19: parallel arrays of handles then counts.
            let counts_offset = 1 + num_handles * 2;
            let mut entries = Vec::with_capacity(num_handles);
            for i in 0..num_handles {
                let handle = ConnHandle::new(read_u16_le(params, 1 + i * 2));
                let count = read_u16_le(params, counts_offset + i * 2);
                entries.push((handle, count));
            }
            Ok(HciEvent::NumberOfCompletedPackets { entries })
        }
        0x17 => {
            require_exact_len(params, 6)?;
            Ok(HciEvent::LinkKeyRequest {
                bd_addr: read_bd_addr(params, 0),
            })
        }
        0x18 => {
            require_exact_len(params, 23)?;
            let mut key = [0u8; 16];
            key.copy_from_slice(&params[6..22]);
            Ok(HciEvent::LinkKeyNotification {
                bd_addr: read_bd_addr(params, 0),
                link_key: LinkKey(key),
                key_type: params[22],
            })
        }
        0x31 => {
            require_exact_len(params, 6)?;
            Ok(HciEvent::IoCapabilityRequest {
                bd_addr: read_bd_addr(params, 0),
            })
        }
        0x32 => {
            require_exact_len(params, 9)?;
            Ok(HciEvent::IoCapabilityResponse {
                bd_addr: read_bd_addr(params, 0),
                io_cap: params[6],
                oob_present: params[7],
                auth_req: params[8],
            })
        }
        0x33 => {
            require_exact_len(params, 10)?;
            Ok(HciEvent::UserConfirmationRequest {
                bd_addr: read_bd_addr(params, 0),
                numeric_value: read_u32_le(params, 6),
            })
        }
        0x36 => {
            require_exact_len(params, 7)?;
            Ok(HciEvent::SimplePairingComplete {
                status: params[0],
                bd_addr: read_bd_addr(params, 1),
            })
        }
        other => Ok(HciEvent::Unknown {
            code: other,
            params: params.to_vec(),
        }),
    }
}

/// HCI ACL packet boundary (PB) flag values.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PbFlag {
    FirstNonFlushable = 0b00,
    Continuing = 0b01,
    FirstAutoFlushable = 0b10,
}

/// 4-byte HCI ACL Data packet header (BT Core Spec Vol 4, Part E, §5.4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclHeader {
    pub handle: ConnHandle,
    pub pb: PbFlag,
    pub bc: u8,
    pub length: u16,
}

impl AclHeader {
    pub fn encode(&self) -> [u8; 4] {
        let word0 = self.handle.raw() | ((self.pb as u16) << 12) | ((u16::from(self.bc) & 0x03) << 14);
        let h = word0.to_le_bytes();
        let l = self.length.to_le_bytes();
        [h[0], h[1], l[0], l[1]]
    }

    pub fn decode(raw: &[u8]) -> Result<Self, DecodeError> {
        if raw.len() < 4 {
            return Err(DecodeError::Truncated);
        }
        let word0 = read_u16_le(raw, 0);
        let pb_raw = ((word0 >> 12) & 0x03) as u8;
        let pb = match pb_raw {
            0b00 => PbFlag::FirstNonFlushable,
            0b01 => PbFlag::Continuing,
            0b10 => PbFlag::FirstAutoFlushable,
            other => return Err(DecodeError::InvalidFlag(other)),
        };
        Ok(Self {
            handle: ConnHandle::new(word0),
            pb,
            bc: ((word0 >> 14) & 0x03) as u8,
            length: read_u16_le(raw, 2),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BdAddr, ConnHandle, LinkKey, ScanEnable};

    #[test]
    fn encode_init_and_ssp_commands_exact_opcodes() {
        let reset = encode_command(&HciCommand::Reset);
        assert_eq!(reset, vec![0x03, 0x0C, 0x00]);

        let event_mask = encode_command(&HciCommand::SetEventMask(DEFAULT_EVENT_MASK));
        assert_eq!(event_mask.len(), 3 + 8);
        assert_eq!(&event_mask[..3], &[0x01, 0x0C, 0x08]);
        assert_eq!(&event_mask[3..], &0x00A7_1FFF_FFFF_FFFFu64.to_le_bytes());

        let name = "Syahril Mac Receiver";
        let write_name = encode_command(&HciCommand::WriteLocalName(name.to_owned()));
        assert_eq!(write_name.len(), 3 + 248);
        assert_eq!(&write_name[..3], &[0x13, 0x0C, 248]);
        assert_eq!(&write_name[3..3 + name.len()], name.as_bytes());
        assert!(write_name[3 + name.len()..].iter().all(|&b| b == 0));

        // Ensure long multi-byte UTF-8 names are truncated safely with NUL terminator.
        let long_name = "é".repeat(200);
        let write_long = encode_command(&HciCommand::WriteLocalName(long_name));
        assert_eq!(write_long.len(), 3 + 248);
        assert_eq!(write_long[write_long.len() - 1], 0x00);

        let cod = encode_command(&HciCommand::WriteClassOfDevice(DEFAULT_COD));
        assert_eq!(cod, vec![0x24, 0x0C, 0x03, 0x14, 0x04, 0x24]);

        let addr = BdAddr::from_str_colon("00:1A:7D:DA:71:12").unwrap();
        let create_conn = encode_command(&HciCommand::CreateConnection {
            bd_addr: addr,
            packet_type: 0xCC18,
            page_scan_rep_mode: 0x02,
            clock_offset: 0x0000,
            allow_role_switch: 0x01,
        });
        assert_eq!(
            create_conn,
            vec![
                0x05, 0x04, 0x0D, // opcode 0x0405, len 13
                0x12, 0x71, 0xDA, 0x7D, 0x1A, 0x00, // bd_addr LE
                0x18, 0xCC, // packet_type LE
                0x02, // page_scan_rep_mode
                0x00, // reserved
                0x00, 0x00, // clock_offset LE
                0x01, // allow_role_switch
            ]
        );

        let io_reply = encode_command(&HciCommand::IoCapabilityRequestReply {
            bd_addr: addr,
            io_cap: 0x03,
            oob_present: 0x00,
            auth_req: 0x04,
        });
        assert_eq!(
            io_reply,
            vec![
                0x2B, 0x04, 0x09, // opcode 0x042B, len 9
                0x12, 0x71, 0xDA, 0x7D, 0x1A, 0x00, // bd_addr LE
                0x03, 0x00, 0x04,
            ]
        );
    }

    #[test]
    fn encode_remaining_commands_spot_checks() {
        let addr = BdAddr([1, 2, 3, 4, 5, 6]);
        let key = LinkKey([0xAA; 16]);
        let h = ConnHandle::new(0xF042);

        assert_eq!(encode_command(&HciCommand::ReadLocalVersion), vec![0x01, 0x10, 0x00]);
        assert_eq!(encode_command(&HciCommand::ReadBdAddr), vec![0x09, 0x10, 0x00]);
        assert_eq!(encode_command(&HciCommand::ReadBufferSize), vec![0x05, 0x10, 0x00]);
        assert_eq!(encode_command(&HciCommand::WriteSimplePairingMode(true)), vec![0x56, 0x0C, 0x01, 0x01]);
        assert_eq!(encode_command(&HciCommand::WriteSimplePairingMode(false)), vec![0x56, 0x0C, 0x01, 0x00]);
        assert_eq!(
            encode_command(&HciCommand::WriteExtendedInquiryResponse {
                fec_required: 0x00,
                data: [0x55; 240],
            })[..4],
            [0x52, 0x0C, 241, 0x00]
        );
        assert_eq!(
            encode_command(&HciCommand::WriteScanEnable(ScanEnable::InquiryAndPage)),
            vec![0x1A, 0x0C, 0x01, 0x03]
        );
        assert_eq!(
            encode_command(&HciCommand::Disconnect { handle: h, reason: 0x13 }),
            vec![0x06, 0x04, 0x03, 0x42, 0x00, 0x13]
        );
        assert_eq!(
            encode_command(&HciCommand::CreateConnectionCancel(addr)),
            vec![0x08, 0x04, 0x06, 1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            encode_command(&HciCommand::AcceptConnectionRequest { bd_addr: addr, role: 0x01 }),
            vec![0x09, 0x04, 0x07, 1, 2, 3, 4, 5, 6, 0x01]
        );
        assert_eq!(
            encode_command(&HciCommand::RejectConnectionRequest { bd_addr: addr, reason: 0x0D }),
            vec![0x0A, 0x04, 0x07, 1, 2, 3, 4, 5, 6, 0x0D]
        );
        let mut expected_lk = vec![0x0B, 0x04, 22, 1, 2, 3, 4, 5, 6];
        expected_lk.extend_from_slice(&[0xAA; 16]);
        assert_eq!(
            encode_command(&HciCommand::LinkKeyRequestReply { bd_addr: addr, link_key: key }),
            expected_lk
        );
        assert_eq!(
            encode_command(&HciCommand::LinkKeyRequestNegativeReply(addr)),
            vec![0x0C, 0x04, 0x06, 1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            encode_command(&HciCommand::AuthenticationRequested(h)),
            vec![0x11, 0x04, 0x02, 0x42, 0x00]
        );
        assert_eq!(
            encode_command(&HciCommand::SetConnectionEncryption { handle: h, enable: true }),
            vec![0x13, 0x04, 0x03, 0x42, 0x00, 0x01]
        );
        assert_eq!(
            encode_command(&HciCommand::UserConfirmationRequestReply(addr)),
            vec![0x2C, 0x04, 0x06, 1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            encode_command(&HciCommand::UserConfirmationRequestNegativeReply(addr)),
            vec![0x2D, 0x04, 0x06, 1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            encode_command(&HciCommand::IoCapabilityRequestNegativeReply {
                bd_addr: addr,
                reason: 0x05,
            }),
            vec![0x34, 0x04, 0x07, 1, 2, 3, 4, 5, 6, 0x05]
        );
    }

    #[test]
    fn eir_data_contains_name_and_audio_sink_uuid() {
        let name = "Syahril Mac Receiver";
        let eir = build_eir_data(name, &[0x110B]);

        let mut expected = vec![(name.len() + 1) as u8, 0x09];
        expected.extend_from_slice(name.as_bytes());
        expected.extend_from_slice(&[3, 0x03, 0x0B, 0x11]);

        assert_eq!(&eir[..expected.len()], expected.as_slice());
        assert!(eir[expected.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn eir_data_handles_empty_and_oversized_inputs() {
        let empty = build_eir_data("", &[]);
        assert!(empty.iter().all(|&b| b == 0));

        let long_name = "A".repeat(250);
        let eir = build_eir_data(&long_name, &[0x110B]);
        assert_eq!(eir[0], 239); // 1 type byte + 238 name bytes
        assert_eq!(eir[1], 0x08); // Shortened Local Name
        assert!(eir[2..240].iter().all(|&b| b == b'A'));
    }

    #[test]
    fn decode_all_core_events_and_num_completed() {
        let addr_bytes = [0x12, 0x71, 0xDA, 0x7D, 0x1A, 0x00];
        let addr = BdAddr(addr_bytes);

        // 0x03 ConnectionComplete
        let mut raw = vec![0x03, 11, 0x00, 0x42, 0xF0];
        raw.extend_from_slice(&addr_bytes);
        raw.extend_from_slice(&[0x01, 0x01]);
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::ConnectionComplete {
                status: 0x00,
                handle: ConnHandle(0x0042),
                bd_addr: addr,
                link_type: 0x01,
                encryption_enabled: true,
            }
        );

        // 0x04 ConnectionRequest
        let mut raw = vec![0x04, 10];
        raw.extend_from_slice(&addr_bytes);
        raw.extend_from_slice(&[0x0C, 0x02, 0x5A, 0x01]);
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::ConnectionRequest {
                bd_addr: addr,
                class_of_device: [0x0C, 0x02, 0x5A],
                link_type: 0x01,
            }
        );

        // 0x05 DisconnectionComplete
        assert_eq!(
            decode_event(&[0x05, 4, 0x00, 0x42, 0x10, 0x13]).unwrap(),
            HciEvent::DisconnectionComplete {
                status: 0x00,
                handle: ConnHandle(0x0042),
                reason: 0x13,
            }
        );

        // 0x06 AuthenticationComplete
        assert_eq!(
            decode_event(&[0x06, 3, 0x05, 0x42, 0xF0]).unwrap(),
            HciEvent::AuthenticationComplete {
                status: 0x05,
                handle: ConnHandle(0x0042),
            }
        );

        // 0x08 EncryptionChange
        assert_eq!(
            decode_event(&[0x08, 4, 0x00, 0x42, 0xF0, 0x01]).unwrap(),
            HciEvent::EncryptionChange {
                status: 0x00,
                handle: ConnHandle(0x0042),
                enabled: true,
            }
        );

        // 0x0E CommandComplete
        assert_eq!(
            decode_event(&[0x0E, 4, 0x01, 0x03, 0x0C, 0x00]).unwrap(),
            HciEvent::CommandComplete {
                num_hci_command_packets: 1,
                opcode: 0x0C03,
                return_params: vec![0x00],
            }
        );

        // 0x0F CommandStatus
        assert_eq!(
            decode_event(&[0x0F, 4, 0x00, 0x01, 0x05, 0x04]).unwrap(),
            HciEvent::CommandStatus {
                status: 0x00,
                num_hci_command_packets: 1,
                opcode: 0x0405,
            }
        );

        // 0x10 HardwareError
        assert_eq!(
            decode_event(&[0x10, 1, 0x42]).unwrap(),
            HciEvent::HardwareError { code: 0x42 }
        );

        // 0x13 NumberOfCompletedPackets (2 handles — BT Core Spec Vol 4 Part E §7.7.19 parallel arrays)
        assert_eq!(
            decode_event(&[
                0x13, 9, 2, // 2 handles
                0x42, 0xF0, 0x43, 0x00, // Connection_Handle[0..2] LE
                0x03, 0x00, 0x05, 0x00, // Num_Completed_Packets[0..2] LE
            ])
            .unwrap(),
            HciEvent::NumberOfCompletedPackets {
                entries: vec![(ConnHandle(0x0042), 3), (ConnHandle(0x0043), 5)],
            }
        );

        // 0x17 LinkKeyRequest
        let mut raw = vec![0x17, 6];
        raw.extend_from_slice(&addr_bytes);
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::LinkKeyRequest { bd_addr: addr }
        );

        // 0x18 LinkKeyNotification
        let key_bytes = [0x11u8; 16];
        let mut raw = vec![0x18, 23];
        raw.extend_from_slice(&addr_bytes);
        raw.extend_from_slice(&key_bytes);
        raw.push(0x04);
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::LinkKeyNotification {
                bd_addr: addr,
                link_key: LinkKey(key_bytes),
                key_type: 0x04,
            }
        );

        // 0x31 IoCapabilityRequest
        let mut raw = vec![0x31, 6];
        raw.extend_from_slice(&addr_bytes);
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::IoCapabilityRequest { bd_addr: addr }
        );

        // 0x32 IoCapabilityResponse
        let mut raw = vec![0x32, 9];
        raw.extend_from_slice(&addr_bytes);
        raw.extend_from_slice(&[0x01, 0x00, 0x05]);
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::IoCapabilityResponse {
                bd_addr: addr,
                io_cap: 0x01,
                oob_present: 0x00,
                auth_req: 0x05,
            }
        );

        // 0x33 UserConfirmationRequest
        let mut raw = vec![0x33, 10];
        raw.extend_from_slice(&addr_bytes);
        raw.extend_from_slice(&123_456u32.to_le_bytes());
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::UserConfirmationRequest {
                bd_addr: addr,
                numeric_value: 123_456,
            }
        );

        // 0x36 SimplePairingComplete
        let mut raw = vec![0x36, 7, 0x00];
        raw.extend_from_slice(&addr_bytes);
        assert_eq!(
            decode_event(&raw).unwrap(),
            HciEvent::SimplePairingComplete {
                status: 0x00,
                bd_addr: addr,
            }
        );

        // Unknown event
        assert_eq!(
            decode_event(&[0xFF, 2, 0xDE, 0xAD]).unwrap(),
            HciEvent::Unknown {
                code: 0xFF,
                params: vec![0xDE, 0xAD],
            }
        );
    }

    #[test]
    fn truncated_or_mismatched_event_returns_error() {
        assert_eq!(decode_event(&[]), Err(DecodeError::Truncated));
        assert_eq!(decode_event(&[0x0E]), Err(DecodeError::Truncated));
        assert_eq!(
            decode_event(&[0x05, 0x04, 0x00]),
            Err(DecodeError::LengthMismatch {
                expected: 4,
                actual: 1,
            })
        );
        // Header says 2 bytes, but DisconnectionComplete requires 4.
        assert_eq!(
            decode_event(&[0x05, 0x02, 0x00, 0x01]),
            Err(DecodeError::LengthMismatch {
                expected: 4,
                actual: 2,
            })
        );
        // CommandComplete requires at least 3 bytes.
        assert_eq!(
            decode_event(&[0x0E, 0x02, 0x01, 0x03]),
            Err(DecodeError::LengthMismatch {
                expected: 3,
                actual: 2,
            })
        );
        // NumberOfCompletedPackets claims 2 handles (needs 9 bytes) but has 5.
        assert_eq!(
            decode_event(&[0x13, 0x05, 0x02, 0x01, 0x00, 0x02, 0x00]),
            Err(DecodeError::LengthMismatch {
                expected: 9,
                actual: 5,
            })
        );
        // NumberOfCompletedPackets with 0-length params.
        assert_eq!(
            decode_event(&[0x13, 0x00]),
            Err(DecodeError::LengthMismatch {
                expected: 1,
                actual: 0,
            })
        );

        assert_eq!(AclHeader::decode(&[0x01, 0x20]), Err(DecodeError::Truncated));
        assert_eq!(
            AclHeader::decode(&[0x42, 0x30, 0x10, 0x00]),
            Err(DecodeError::InvalidFlag(0b11))
        );
    }

    #[test]
    fn acl_header_round_trip() {
        let hdr = AclHeader {
            handle: ConnHandle::new(0x0042),
            pb: PbFlag::FirstAutoFlushable,
            bc: 0b01,
            length: 0x0123,
        };
        let encoded = hdr.encode();
        assert_eq!(encoded, [0x42, 0x60, 0x23, 0x01]);
        assert_eq!(AclHeader::decode(&encoded).unwrap(), hdr);

        let cont = AclHeader {
            handle: ConnHandle::new(0xF007),
            pb: PbFlag::Continuing,
            bc: 0b00,
            length: 12,
        };
        assert_eq!(
            AclHeader::decode(&cont.encode()).unwrap(),
            AclHeader {
                handle: ConnHandle(0x0007),
                ..cont
            }
        );
    }

    #[test]
    fn csr_quirk_guard_blocks_forbidden_opcodes() {
        assert!(is_forbidden_csr_command(0x0C05, &[0x00]));
        assert!(is_forbidden_csr_command(0x0C0D, &[]));
        assert!(is_forbidden_csr_command(0x0C11, &[]));
        assert!(is_forbidden_csr_command(0x0C12, &[]));
        assert!(is_forbidden_csr_command(0x0C5A, &[]));
        assert!(is_forbidden_csr_command(0x0C5B, &[]));

        assert!(!is_forbidden_csr_command(0x0C05, &[0x01]));
        assert!(!is_forbidden_csr_command(0x0C05, &[]));
        assert!(!is_forbidden_csr_command(0x0C03, &[]));
        assert!(!is_forbidden_csr_command(0x0405, &[]));
    }
}
