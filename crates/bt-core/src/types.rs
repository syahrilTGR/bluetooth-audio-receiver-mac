use std::fmt;

/// Error returned when parsing a [`BdAddr`] from a colon-separated string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid BD_ADDR format: {0}")]
pub struct ParseBdAddrError(pub String);

/// Error returned when parsing a [`LinkKey`] from a hex string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid link key hex format")]
pub struct ParseLinkKeyError;

/// Bluetooth device address stored in HCI wire order (little-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BdAddr(pub [u8; 6]);

impl BdAddr {
    /// Parses a colon-separated big-endian address such as `"00:1A:7D:DA:71:12"`
    /// into little-endian wire byte order.
    pub fn from_str_colon(s: &str) -> Result<Self, ParseBdAddrError> {
        let mut parts = s.split(':');
        let mut bytes = [0u8; 6];
        for i in (0..6).rev() {
            let part = parts
                .next()
                .ok_or_else(|| ParseBdAddrError(s.to_owned()))?;
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ParseBdAddrError(s.to_owned()));
            }
            bytes[i] = u8::from_str_radix(part, 16)
                .map_err(|_| ParseBdAddrError(s.to_owned()))?;
        }
        if parts.next().is_some() {
            return Err(ParseBdAddrError(s.to_owned()));
        }
        Ok(Self(bytes))
    }

    /// Formats the address in canonical uppercase colon-separated order.
    pub fn to_colon_string(&self) -> String {
        format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[5], self.0[4], self.0[3], self.0[2], self.0[1], self.0[0]
        )
    }
}

impl fmt::Display for BdAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_colon_string())
    }
}

/// 128-bit Bluetooth Classic link key.
///
/// The `Debug` implementation intentionally redacts key material.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LinkKey(pub [u8; 16]);

impl LinkKey {
    /// Parses a 32-character hex string into raw link key bytes.
    pub fn from_hex(s: &str) -> Result<Self, ParseLinkKeyError> {
        if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ParseLinkKeyError);
        }
        let mut bytes = [0u8; 16];
        for (i, slot) in bytes.iter_mut().enumerate() {
            let start = i * 2;
            *slot = u8::from_str_radix(&s[start..start + 2], 16)
                .map_err(|_| ParseLinkKeyError)?;
        }
        Ok(Self(bytes))
    }

    /// Formats the key bytes as a 32-character lowercase hex string.
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(32);
        for byte in self.0 {
            use fmt::Write as _;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }
}

impl fmt::Debug for LinkKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LinkKey([REDACTED])")
    }
}

/// 12-bit HCI connection handle (masked with `0x0FFF`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnHandle(pub u16);

impl ConnHandle {
    pub const MASK: u16 = 0x0FFF;

    pub fn new(raw: u16) -> Self {
        Self(raw & Self::MASK)
    }

    pub fn raw(self) -> u16 {
        self.0 & Self::MASK
    }
}

/// HCI scan enable mode (`Write_Scan_Enable`, opcode `0x0C1A`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanEnable {
    None = 0x00,
    InquiryOnly = 0x01,
    PageOnly = 0x02,
    InquiryAndPage = 0x03,
}

/// HCI disconnection reason codes relevant to Classic A2DP pairing and reconnect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DisconnectReason {
    AuthenticationFailure,
    PinOrKeyMissing,
    ConnectionTimeout,
    LimitedResources,
    RemoteUserTerminated,
    RemoteLowResources,
    RemotePowerOff,
    Other(u8),
}

impl DisconnectReason {
    pub fn from_u8(code: u8) -> Self {
        match code {
            0x05 => Self::AuthenticationFailure,
            0x06 => Self::PinOrKeyMissing,
            0x08 => Self::ConnectionTimeout,
            0x0D => Self::LimitedResources,
            0x13 => Self::RemoteUserTerminated,
            0x14 => Self::RemoteLowResources,
            0x15 => Self::RemotePowerOff,
            other => Self::Other(other),
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::AuthenticationFailure => 0x05,
            Self::PinOrKeyMissing => 0x06,
            Self::ConnectionTimeout => 0x08,
            Self::LimitedResources => 0x0D,
            Self::RemoteUserTerminated => 0x13,
            Self::RemoteLowResources => 0x14,
            Self::RemotePowerOff => 0x15,
            Self::Other(code) => code,
        }
    }
}

impl From<u8> for DisconnectReason {
    fn from(code: u8) -> Self {
        Self::from_u8(code)
    }
}

impl From<DisconnectReason> for u8 {
    fn from(reason: DisconnectReason) -> Self {
        reason.to_u8()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bd_addr_colon_round_trip_wire_le() {
        let addr = BdAddr::from_str_colon("00:1A:7D:DA:71:12").expect("valid BD_ADDR");
        assert_eq!(addr.0, [0x12, 0x71, 0xDA, 0x7D, 0x1A, 0x00]);
        assert_eq!(addr.to_colon_string(), "00:1A:7D:DA:71:12");

        let lower = BdAddr::from_str_colon("00:1a:7d:da:71:12").expect("lowercase hex");
        assert_eq!(lower, addr);

        assert!(BdAddr::from_str_colon("00:1A:7D:DA:71").is_err());
        assert!(BdAddr::from_str_colon("00:1A:7D:DA:71:12:34").is_err());
        assert!(BdAddr::from_str_colon("00:1G:7D:DA:71:12").is_err());
        assert!(BdAddr::from_str_colon("00-1A-7D-DA-71-12").is_err());
        assert!(BdAddr::from_str_colon("0:1A:7D:DA:71:12").is_err());
    }

    #[test]
    fn link_key_hex_round_trip_and_redacted_debug() {
        let hex = "00112233445566778899aabbccddeeff";
        let key = LinkKey::from_hex(hex).expect("valid link key");
        assert_eq!(
            key.0,
            [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC,
                0xDD, 0xEE, 0xFF
            ]
        );
        assert_eq!(key.to_hex(), hex);
        assert_eq!(LinkKey::from_hex(&hex.to_ascii_uppercase()).unwrap(), key);

        let dbg = format!("{key:?}");
        assert!(!dbg.contains("00112233"), "debug must redact key bytes");

        assert!(LinkKey::from_hex("0011").is_err());
        assert!(LinkKey::from_hex("zz112233445566778899aabbccddeeff").is_err());
    }

    #[test]
    fn conn_handle_masks_12_bits() {
        assert_eq!(ConnHandle::new(0xF123).raw(), 0x0123);
        assert_eq!(ConnHandle(0xA042).raw(), 0x0042);
    }

    #[test]
    fn scan_enable_discriminants() {
        assert_eq!(ScanEnable::None as u8, 0x00);
        assert_eq!(ScanEnable::InquiryOnly as u8, 0x01);
        assert_eq!(ScanEnable::PageOnly as u8, 0x02);
        assert_eq!(ScanEnable::InquiryAndPage as u8, 0x03);
    }

    #[test]
    fn disconnect_reason_round_trip() {
        let known = [
            (0x05, DisconnectReason::AuthenticationFailure),
            (0x06, DisconnectReason::PinOrKeyMissing),
            (0x08, DisconnectReason::ConnectionTimeout),
            (0x0D, DisconnectReason::LimitedResources),
            (0x13, DisconnectReason::RemoteUserTerminated),
            (0x14, DisconnectReason::RemoteLowResources),
            (0x15, DisconnectReason::RemotePowerOff),
        ];
        for (byte, variant) in known {
            assert_eq!(DisconnectReason::from_u8(byte), variant);
            assert_eq!(variant.to_u8(), byte);
        }
        assert_eq!(DisconnectReason::from_u8(0x22), DisconnectReason::Other(0x22));
        assert_eq!(DisconnectReason::Other(0x22).to_u8(), 0x22);
    }
}
