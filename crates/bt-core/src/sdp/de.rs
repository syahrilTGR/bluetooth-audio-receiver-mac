//! SDP Data Element binary codec and canonical 128-bit UUID helpers
//! (Bluetooth Core Spec Vol 3, Part B, §2.5.1 and §3).

use crate::hci::codec::DecodeError;

/// Bluetooth Base UUID (`00000000-0000-1000-8000-00805F9B34FB`) in network byte order.
pub const BLUETOOTH_BASE_UUID: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB,
];

/// Canonical 128-bit UUID in big-endian (network) byte order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Uuid128(pub [u8; 16]);

impl Uuid128 {
    /// Expands a 16-bit Bluetooth UUID using [`BLUETOOTH_BASE_UUID`].
    pub const fn from_u16(uuid: u16) -> Self {
        let mut bytes = BLUETOOTH_BASE_UUID;
        let be = uuid.to_be_bytes();
        bytes[2] = be[0];
        bytes[3] = be[1];
        Self(bytes)
    }

    /// Expands a 32-bit Bluetooth UUID using [`BLUETOOTH_BASE_UUID`].
    pub const fn from_u32(uuid: u32) -> Self {
        let mut bytes = BLUETOOTH_BASE_UUID;
        let be = uuid.to_be_bytes();
        bytes[0] = be[0];
        bytes[1] = be[1];
        bytes[2] = be[2];
        bytes[3] = be[3];
        Self(bytes)
    }

    /// Constructs a canonical 128-bit UUID from raw big-endian bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

/// Subset of SDP Data Element variants required for A2DP Sink SDP records and queries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataElement {
    Nil,
    Uint8(u8),
    Uint16(u16),
    Uint32(u32),
    Uuid16(u16),
    Uuid32(u32),
    Uuid128([u8; 16]),
    Text(String),
    Sequence(Vec<DataElement>),
}

impl DataElement {
    /// Returns the canonical 128-bit UUID if this element is a UUID variant.
    pub fn as_uuid128(&self) -> Option<Uuid128> {
        match self {
            Self::Uuid16(u) => Some(Uuid128::from_u16(*u)),
            Self::Uuid32(u) => Some(Uuid128::from_u32(*u)),
            Self::Uuid128(b) => Some(Uuid128::from_bytes(*b)),
            _ => None,
        }
    }

    /// Recursively collects all UUIDs contained in this element (including nested sequences).
    pub fn collect_uuids(&self, out: &mut Vec<Uuid128>) {
        if let Some(uuid) = self.as_uuid128() {
            out.push(uuid);
        } else if let Self::Sequence(items) = self {
            for item in items {
                item.collect_uuids(out);
            }
        }
    }
}

/// Inclusive attribute ID range used in SDP `AttributeIDList` parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttrIdRange {
    pub start: u16,
    pub end: u16,
}

impl AttrIdRange {
    /// Returns `true` if `id` lies within `start..=end`.
    pub fn contains(&self, id: u16) -> bool {
        self.start <= id && id <= self.end
    }
}

const MAX_DE_DEPTH: usize = 8;

fn encode_var_len(type_desc: u8, payload: &[u8], out: &mut Vec<u8>) {
    if let Ok(len) = u8::try_from(payload.len()) {
        out.push((type_desc << 3) | 5);
        out.push(len);
    } else if let Ok(len) = u16::try_from(payload.len()) {
        out.push((type_desc << 3) | 6);
        out.extend_from_slice(&len.to_be_bytes());
    } else {
        panic!(
            "SDP DataElement payload exceeds u16::MAX ({} bytes)",
            payload.len()
        );
    }
    out.extend_from_slice(payload);
}

/// Encodes an SDP [`DataElement`] in big-endian wire format.
///
/// Uses size descriptor `5` (`u8` length) when a `Text` or `Sequence` payload is `<= 0xFF` bytes
/// and size descriptor `6` (`u16` BE length) when it is `<= 0xFFFF` bytes.
///
/// # Panics
///
/// Panics if a `Text` or `Sequence` encoded payload exceeds `u16::MAX` bytes.
pub fn encode_de(el: &DataElement, out: &mut Vec<u8>) {
    match el {
        DataElement::Nil => out.push(0x00),
        DataElement::Uint8(v) => {
            out.push(1 << 3);
            out.push(*v);
        }
        DataElement::Uint16(v) => {
            out.push((1 << 3) | 1);
            out.extend_from_slice(&v.to_be_bytes());
        }
        DataElement::Uint32(v) => {
            out.push((1 << 3) | 2);
            out.extend_from_slice(&v.to_be_bytes());
        }
        DataElement::Uuid16(v) => {
            out.push((3 << 3) | 1);
            out.extend_from_slice(&v.to_be_bytes());
        }
        DataElement::Uuid32(v) => {
            out.push((3 << 3) | 2);
            out.extend_from_slice(&v.to_be_bytes());
        }
        DataElement::Uuid128(v) => {
            out.push((3 << 3) | 4);
            out.extend_from_slice(v);
        }
        DataElement::Text(s) => encode_var_len(4, s.as_bytes(), out),
        DataElement::Sequence(items) => {
            let mut inner = Vec::new();
            for item in items {
                encode_de(item, &mut inner);
            }
            encode_var_len(6, &inner, out);
        }
    }
}

fn read_exact(input: &[u8], len: usize) -> Result<(&[u8], &[u8]), DecodeError> {
    if input.len() < len {
        return Err(DecodeError::Truncated);
    }
    Ok(input.split_at(len))
}

fn read_var_payload(
    header: u8,
    size_desc: u8,
    input: &[u8],
) -> Result<(&[u8], &[u8]), DecodeError> {
    let (declared_len, after_len) = match size_desc {
        5 => {
            let (len_bytes, rest) = read_exact(input, 1)?;
            (usize::from(len_bytes[0]), rest)
        }
        6 => {
            let (len_bytes, rest) = read_exact(input, 2)?;
            (usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]])), rest)
        }
        7 => {
            let (len_bytes, rest) = read_exact(input, 4)?;
            let raw = u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]);
            let len = usize::try_from(raw).map_err(|_| DecodeError::LengthMismatch {
                expected: usize::MAX,
                actual: rest.len(),
            })?;
            (len, rest)
        }
        _ => return Err(DecodeError::InvalidFlag(header)),
    };

    if after_len.len() < declared_len {
        return Err(DecodeError::LengthMismatch {
            expected: declared_len,
            actual: after_len.len(),
        });
    }
    Ok(after_len.split_at(declared_len))
}

fn decode_de_with_depth(input: &[u8], depth: usize) -> Result<(DataElement, &[u8]), DecodeError> {
    let (&header, rest) = input.split_first().ok_or(DecodeError::Truncated)?;
    let type_desc = header >> 3;
    let size_desc = header & 0x07;

    match (type_desc, size_desc) {
        (0, 0) => Ok((DataElement::Nil, rest)),
        (1, 0) => {
            let (bytes, rem) = read_exact(rest, 1)?;
            Ok((DataElement::Uint8(bytes[0]), rem))
        }
        (1, 1) => {
            let (bytes, rem) = read_exact(rest, 2)?;
            Ok((DataElement::Uint16(u16::from_be_bytes([bytes[0], bytes[1]])), rem))
        }
        (1, 2) => {
            let (bytes, rem) = read_exact(rest, 4)?;
            Ok((
                DataElement::Uint32(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
                rem,
            ))
        }
        (3, 1) => {
            let (bytes, rem) = read_exact(rest, 2)?;
            Ok((DataElement::Uuid16(u16::from_be_bytes([bytes[0], bytes[1]])), rem))
        }
        (3, 2) => {
            let (bytes, rem) = read_exact(rest, 4)?;
            Ok((
                DataElement::Uuid32(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
                rem,
            ))
        }
        (3, 4) => {
            let (bytes, rem) = read_exact(rest, 16)?;
            let mut uuid = [0u8; 16];
            uuid.copy_from_slice(bytes);
            Ok((DataElement::Uuid128(uuid), rem))
        }
        (4, 5..=7) => {
            let (payload, rem) = read_var_payload(header, size_desc, rest)?;
            let text = std::str::from_utf8(payload)
                .map_err(|_| DecodeError::InvalidFlag(header))?
                .to_owned();
            Ok((DataElement::Text(text), rem))
        }
        (6, 5..=7) => {
            if depth >= MAX_DE_DEPTH {
                return Err(DecodeError::InvalidFlag(header));
            }
            let (mut seq_rest, rem) = read_var_payload(header, size_desc, rest)?;
            let mut items = Vec::new();
            while !seq_rest.is_empty() {
                let (item, next) = decode_de_with_depth(seq_rest, depth + 1)?;
                items.push(item);
                seq_rest = next;
            }
            Ok((DataElement::Sequence(items), rem))
        }
        _ => Err(DecodeError::InvalidFlag(header)),
    }
}

/// Decodes a single SDP [`DataElement`] from the front of `input`, returning remaining bytes.
///
/// Supports size descriptors `5`, `6`, and `7` for `Text` and `Sequence`.
/// Rejects sequence nesting deeper than 8 levels, truncated inputs, out-of-bounds lengths,
/// invalid UTF-8 text, and unsupported type/size descriptors.
pub fn decode_de(input: &[u8]) -> Result<(DataElement, &[u8]), DecodeError> {
    decode_de_with_depth(input, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_normalization_matches_16_32_and_128_bit_audio_sink() {
        let expected = [
            0x00, 0x00, 0x11, 0x0B, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B,
            0x34, 0xFB,
        ];
        assert_eq!(Uuid128::from_u16(0x110B), Uuid128::from_bytes(expected));
        assert_eq!(
            Uuid128::from_u32(0x0000_110B),
            Uuid128::from_bytes(expected)
        );
        assert_eq!(Uuid128::from_u16(0x110B), Uuid128::from_u32(0x0000_110B));

        assert_eq!(
            DataElement::Uuid16(0x110B).as_uuid128(),
            Some(Uuid128(expected))
        );
        assert_eq!(
            DataElement::Uuid32(0x0000_110B).as_uuid128(),
            Some(Uuid128(expected))
        );
        assert_eq!(
            DataElement::Uuid128(expected).as_uuid128(),
            Some(Uuid128(expected))
        );
        assert_eq!(DataElement::Uint16(0x110B).as_uuid128(), None);
        assert_eq!(DataElement::Nil.as_uuid128(), None);

        let nested = DataElement::Sequence(vec![
            DataElement::Uuid16(0x0100),
            DataElement::Sequence(vec![
                DataElement::Uint16(0x0019),
                DataElement::Uuid32(0x0000_110B),
                DataElement::Text("A2DP".to_string()),
                DataElement::Uuid128(expected),
            ]),
        ]);
        let mut uuids = Vec::new();
        nested.collect_uuids(&mut uuids);
        assert_eq!(
            uuids,
            vec![
                Uuid128::from_u16(0x0100),
                Uuid128(expected),
                Uuid128(expected),
            ]
        );
    }

    #[test]
    fn encode_decode_round_trip_all_variants_including_u16_length() {
        let custom_uuid128 = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E,
            0x0F, 0x10,
        ];
        let long_text = "x".repeat(300);
        let max_u8_text = "y".repeat(255);

        let cases = vec![
            DataElement::Nil,
            DataElement::Uint8(0x42),
            DataElement::Uint16(0x1234),
            DataElement::Uint32(0x1234_5678),
            DataElement::Uuid16(0x110B),
            DataElement::Uuid32(0x0000_110B),
            DataElement::Uuid128(custom_uuid128),
            DataElement::Text(String::new()),
            DataElement::Text("A2DP Sink".to_string()),
            DataElement::Text(max_u8_text.clone()),
            DataElement::Text(long_text.clone()),
            DataElement::Sequence(vec![]),
            DataElement::Sequence(vec![
                DataElement::Nil,
                DataElement::Uint8(1),
                DataElement::Sequence(vec![
                    DataElement::Uuid16(0x0019),
                    DataElement::Uint16(0x0103),
                ]),
                DataElement::Text("nested".to_string()),
            ]),
            DataElement::Sequence(vec![DataElement::Text(long_text.clone())]),
        ];

        for item in cases {
            let mut buf = Vec::new();
            encode_de(&item, &mut buf);
            buf.extend_from_slice(&[0xDE, 0xAD]);

            let (decoded, rest) = decode_de(&buf).expect("round-trip decode should succeed");
            assert_eq!(decoded, item);
            assert_eq!(rest, &[0xDE, 0xAD]);
        }

        // Verify exact wire encoding for key headers and big-endian values.
        let mut buf = Vec::new();
        encode_de(&DataElement::Nil, &mut buf);
        assert_eq!(buf, vec![0x00]);

        buf.clear();
        encode_de(&DataElement::Uint16(0x1234), &mut buf);
        assert_eq!(buf, vec![0x09, 0x12, 0x34]);

        buf.clear();
        encode_de(&DataElement::Uuid16(0x110B), &mut buf);
        assert_eq!(buf, vec![0x19, 0x11, 0x0B]);

        buf.clear();
        encode_de(&DataElement::Text(max_u8_text), &mut buf);
        assert_eq!(buf[0], 0x25); // type 4 (Text), size 5 (u8 len)
        assert_eq!(buf[1], 0xFF);
        assert_eq!(buf.len(), 2 + 255);

        buf.clear();
        encode_de(&DataElement::Text(long_text.clone()), &mut buf);
        assert_eq!(buf[0], 0x26); // type 4 (Text), size 6 (u16 BE len)
        assert_eq!(&buf[1..3], &300u16.to_be_bytes());
        assert_eq!(buf.len(), 3 + 300);

        buf.clear();
        encode_de(&DataElement::Sequence(vec![DataElement::Text(long_text)]), &mut buf);
        assert_eq!(buf[0], 0x36); // type 6 (Sequence), size 6 (u16 BE len)
        assert_eq!(&buf[1..3], &303u16.to_be_bytes());
        assert_eq!(buf.len(), 3 + 303);
    }

    #[test]
    fn decode_truncated_or_invalid_de_returns_error() {
        // Empty input and truncated fixed-width payloads.
        assert_eq!(decode_de(&[]), Err(DecodeError::Truncated));
        assert_eq!(decode_de(&[0x08]), Err(DecodeError::Truncated)); // Uint8
        assert_eq!(decode_de(&[0x09, 0x01]), Err(DecodeError::Truncated)); // Uint16
        assert_eq!(
            decode_de(&[0x0A, 0x01, 0x02, 0x03]),
            Err(DecodeError::Truncated)
        ); // Uint32
        assert_eq!(decode_de(&[0x19, 0x11]), Err(DecodeError::Truncated)); // Uuid16
        assert_eq!(
            decode_de(&[0x1A, 0x00, 0x00, 0x11]),
            Err(DecodeError::Truncated)
        ); // Uuid32
        assert_eq!(
            decode_de(&[0x1C, 0x01, 0x02, 0x03]),
            Err(DecodeError::Truncated)
        ); // Uuid128

        // Truncated length prefixes (size descriptors 5, 6, 7).
        assert_eq!(decode_de(&[0x25]), Err(DecodeError::Truncated));
        assert_eq!(decode_de(&[0x26, 0x00]), Err(DecodeError::Truncated));
        assert_eq!(
            decode_de(&[0x27, 0x00, 0x00, 0x01]),
            Err(DecodeError::Truncated)
        );
        assert_eq!(decode_de(&[0x35]), Err(DecodeError::Truncated));
        assert_eq!(decode_de(&[0x36, 0x00]), Err(DecodeError::Truncated));
        assert_eq!(
            decode_de(&[0x37, 0x00, 0x00, 0x01]),
            Err(DecodeError::Truncated)
        );

        // Length exceeding remaining buffer.
        assert_eq!(
            decode_de(&[0x25, 0x05, b'a', b'b']),
            Err(DecodeError::LengthMismatch {
                expected: 5,
                actual: 2
            })
        );
        assert_eq!(
            decode_de(&[0x26, 0x00, 0x04, b'a', b'b', b'c']),
            Err(DecodeError::LengthMismatch {
                expected: 4,
                actual: 3
            })
        );
        assert_eq!(
            decode_de(&[0x35, 0x04, 0x00]),
            Err(DecodeError::LengthMismatch {
                expected: 4,
                actual: 1
            })
        );
        assert_eq!(
            decode_de(&[0x37, 0xFF, 0xFF, 0xFF, 0xFF]),
            Err(DecodeError::LengthMismatch {
                expected: u32::MAX as usize,
                actual: 0
            })
        );

        // Truncated element inside sequence must fail cleanly.
        assert_eq!(decode_de(&[0x35, 0x02, 0x09, 0x01]), Err(DecodeError::Truncated));

        // Invalid UTF-8 in Text.
        assert!(decode_de(&[0x25, 0x02, 0xFF, 0xFE]).is_err());

        // Unsupported type/size descriptors.
        for bad_header in [0x01u8, 0x0B, 0x0C, 0x10, 0x18, 0x20, 0x28, 0x30, 0x38, 0x40] {
            assert_eq!(
                decode_de(&[bad_header, 0x00, 0x00, 0x00]),
                Err(DecodeError::InvalidFlag(bad_header)),
                "header 0x{bad_header:02X} should be rejected"
            );
        }
    }

    #[test]
    fn decode_size_descriptor_7_u32_length_supported() {
        let text_payload = b"hello";
        let mut text_wire = vec![0x27]; // type 4 (Text), size 7 (u32 BE len)
        text_wire.extend_from_slice(&(text_payload.len() as u32).to_be_bytes());
        text_wire.extend_from_slice(text_payload);

        let (el, rest) = decode_de(&text_wire).expect("size descriptor 7 text should decode");
        assert_eq!(el, DataElement::Text("hello".to_string()));
        assert!(rest.is_empty());

        let mut seq_wire = vec![0x37]; // type 6 (Sequence), size 7 (u32 BE len)
        seq_wire.extend_from_slice(&(text_wire.len() as u32).to_be_bytes());
        seq_wire.extend_from_slice(&text_wire);

        let (el, rest) = decode_de(&seq_wire).expect("size descriptor 7 sequence should decode");
        assert_eq!(
            el,
            DataElement::Sequence(vec![DataElement::Text("hello".to_string())])
        );
        assert!(rest.is_empty());
    }

    #[test]
    fn decode_rejects_nesting_deeper_than_8() {
        let wrap = |levels: usize| {
            let mut el = DataElement::Nil;
            for _ in 0..levels {
                el = DataElement::Sequence(vec![el]);
            }
            let mut wire = Vec::new();
            encode_de(&el, &mut wire);
            wire
        };

        let wire_8 = wrap(8);
        assert!(decode_de(&wire_8).is_ok(), "depth 8 should succeed");

        let wire_9 = wrap(9);
        assert!(
            decode_de(&wire_9).is_err(),
            "depth 9 (> 8) should be rejected"
        );
    }

    #[test]
    fn attr_id_range_contains_bounds() {
        let range = AttrIdRange {
            start: 0x0001,
            end: 0x0004,
        };
        assert!(!range.contains(0x0000));
        assert!(range.contains(0x0001));
        assert!(range.contains(0x0002));
        assert!(range.contains(0x0004));
        assert!(!range.contains(0x0005));

        let empty = AttrIdRange {
            start: 0x0100,
            end: 0x00FF,
        };
        assert!(!empty.contains(0x00FF));
        assert!(!empty.contains(0x0100));
    }
}
