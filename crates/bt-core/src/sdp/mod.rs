//! Service Discovery Protocol (SDP) data elements and stateless server
//! (Bluetooth Core Spec Vol 3, Part B, §4).

pub mod de;

use de::{decode_de, encode_de, AttrIdRange, DataElement, Uuid128};

const PDU_ERROR_RESPONSE: u8 = 0x01;
const PDU_SERVICE_SEARCH_REQUEST: u8 = 0x02;
const PDU_SERVICE_SEARCH_RESPONSE: u8 = 0x03;
const PDU_SERVICE_ATTRIBUTE_REQUEST: u8 = 0x04;
const PDU_SERVICE_ATTRIBUTE_RESPONSE: u8 = 0x05;
const PDU_SERVICE_SEARCH_ATTRIBUTE_REQUEST: u8 = 0x06;
const PDU_SERVICE_SEARCH_ATTRIBUTE_RESPONSE: u8 = 0x07;

const MIN_MAX_ATTR_BYTE_COUNT: u16 = 7;
const MAX_SEARCH_PATTERN_UUIDS: usize = 12;
const ATTR_PDU_OVERHEAD: u16 = 10; // 5 header + 2 byte count + 3 max continuation state
const SEARCH_PDU_OVERHEAD: usize = 12; // 5 header + 2 total + 2 current + 3 max continuation state

/// Service record handle assigned to the A2DP v1.3 Audio Sink SDP record.
pub const AUDIO_SINK_RECORD_HANDLE: u32 = 0x0001_0001;

/// SDP `ErrorResponse` (`0x01`) error codes (BT Core Spec Vol 3, Part B, §4.4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum SdpErrorCode {
    InvalidSdpVersion = 0x0001,
    InvalidRecordHandle = 0x0002,
    InvalidRequestSyntax = 0x0003,
    InvalidPduSize = 0x0004,
    InvalidContinuationState = 0x0005,
    InsufficientResources = 0x0006,
}

/// SDP service record containing a handle and attributes sorted ascending by ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceRecord {
    pub handle: u32,
    pub attributes: Vec<(u16, DataElement)>,
}

/// Builds the A2DP v1.3 Audio Sink SDP service record (without AVRCP).
pub fn audio_sink_record() -> ServiceRecord {
    ServiceRecord {
        handle: AUDIO_SINK_RECORD_HANDLE,
        attributes: vec![
            (0x0000, DataElement::Uint32(AUDIO_SINK_RECORD_HANDLE)), // ServiceRecordHandle
            (
                0x0001,
                DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]),
            ), // ServiceClassIDList: AudioSink
            (
                0x0004,
                DataElement::Sequence(vec![
                    DataElement::Sequence(vec![
                        DataElement::Uuid16(0x0100), // L2CAP
                        DataElement::Uint16(0x0019), // PSM AVDTP
                    ]),
                    DataElement::Sequence(vec![
                        DataElement::Uuid16(0x0019), // AVDTP
                        DataElement::Uint16(0x0103), // v1.3
                    ]),
                ]),
            ), // ProtocolDescriptorList
            (
                0x0005,
                DataElement::Sequence(vec![DataElement::Uuid16(0x1002)]),
            ), // BrowseGroupList: PublicBrowseRoot
            (
                0x0006,
                DataElement::Sequence(vec![
                    DataElement::Uint16(0x656E), // "en"
                    DataElement::Uint16(0x006A), // UTF-8
                    DataElement::Uint16(0x0100), // Primary language attribute base
                ]),
            ), // LanguageBaseAttributeIDList
            (
                0x0009,
                DataElement::Sequence(vec![DataElement::Sequence(vec![
                    DataElement::Uuid16(0x110D), // AdvancedAudioDistribution
                    DataElement::Uint16(0x0103), // v1.3
                ])]),
            ), // BluetoothProfileDescriptorList
            (0x0100, DataElement::Text("A2DP Sink".to_string())), // ServiceName
            (0x0311, DataElement::Uint16(0x0002)), // SupportedFeatures: Speaker
        ],
    }
}

/// Stateless SDP server that encodes responses deterministically from its records.
#[derive(Clone, Debug)]
pub struct SdpServer {
    records: Vec<ServiceRecord>,
}

impl SdpServer {
    /// Creates a new SDP server serving `records`, normalizing attribute lists to ascending ID order.
    pub fn new(mut records: Vec<ServiceRecord>) -> Self {
        for record in &mut records {
            record.attributes.sort_by_key(|(id, _)| *id);
        }
        Self { records }
    }

    /// Creates an SDP server containing only the default A2DP v1.3 Audio Sink record.
    pub fn default_a2dp_sink() -> Self {
        Self::new(vec![audio_sink_record()])
    }

    /// Handles a single SDP request PDU and returns the complete SDP response PDU.
    ///
    /// Always returns a valid SDP response PDU with `pdu_id`, `transaction_id`, and `param_len`.
    /// Truncated headers shorter than 3 bytes produce `ErrorResponse(InvalidRequestSyntax)` with
    /// `transaction_id = 0x0000`.
    pub fn handle_pdu(&self, request: &[u8], peer_mtu: u16) -> Vec<u8> {
        let tid = if request.len() >= 3 {
            u16::from_be_bytes([request[1], request[2]])
        } else {
            0x0000
        };

        if request.len() < 5 {
            return error_response(tid, SdpErrorCode::InvalidRequestSyntax);
        }

        let pdu_id = request[0];
        let param_len = usize::from(u16::from_be_bytes([request[3], request[4]]));
        let params = &request[5..];
        if params.len() != param_len {
            return error_response(tid, SdpErrorCode::InvalidRequestSyntax);
        }

        let result = match pdu_id {
            PDU_SERVICE_SEARCH_REQUEST => self.handle_service_search(tid, params, peer_mtu),
            PDU_SERVICE_ATTRIBUTE_REQUEST => self.handle_service_attribute(tid, params, peer_mtu),
            PDU_SERVICE_SEARCH_ATTRIBUTE_REQUEST => {
                self.handle_service_search_attribute(tid, params, peer_mtu)
            }
            _ => Err(SdpErrorCode::InvalidRequestSyntax),
        };

        result.unwrap_or_else(|code| error_response(tid, code))
    }

    fn handle_service_search(
        &self,
        tid: u16,
        params: &[u8],
        peer_mtu: u16,
    ) -> Result<Vec<u8>, SdpErrorCode> {
        let (pattern, rest) = parse_search_pattern(params)?;
        let (max_record_count, rest) = parse_u16(rest)?;
        let cont_bytes = parse_continuation_bytes(rest)?;

        if max_record_count == 0 {
            return Err(SdpErrorCode::InvalidRequestSyntax);
        }

        let matched: Vec<u32> = self
            .matching_records(&pattern)
            .into_iter()
            .take(usize::from(max_record_count))
            .map(|r| r.handle)
            .collect();

        let offset = resolve_continuation_offset(cont_bytes, matched.len())?;
        let max_handles = usize::from(peer_mtu).saturating_sub(SEARCH_PDU_OVERHEAD) / 4;
        let page_cap = max_handles.max(1);
        let end = offset.saturating_add(page_cap).min(matched.len());
        let slice = &matched[offset..end];

        let total_count =
            u16::try_from(matched.len()).map_err(|_| SdpErrorCode::InsufficientResources)?;
        let current_count =
            u16::try_from(slice.len()).map_err(|_| SdpErrorCode::InsufficientResources)?;
        let next_cont = if end < matched.len() {
            Some(u16::try_from(end).map_err(|_| SdpErrorCode::InsufficientResources)?)
        } else {
            None
        };

        let mut resp_params = Vec::with_capacity(4 + slice.len() * 4 + 3);
        resp_params.extend_from_slice(&total_count.to_be_bytes());
        resp_params.extend_from_slice(&current_count.to_be_bytes());
        for handle in slice {
            resp_params.extend_from_slice(&handle.to_be_bytes());
        }
        push_continuation(&mut resp_params, next_cont);
        encode_pdu(PDU_SERVICE_SEARCH_RESPONSE, tid, &resp_params)
    }

    fn handle_service_attribute(
        &self,
        tid: u16,
        params: &[u8],
        peer_mtu: u16,
    ) -> Result<Vec<u8>, SdpErrorCode> {
        let (handle, rest) = parse_u32(params)?;
        let (max_attr_byte_count, rest) = parse_u16(rest)?;
        let (ranges, rest) = parse_attr_id_list(rest)?;
        let cont_bytes = parse_continuation_bytes(rest)?;

        if max_attr_byte_count < MIN_MAX_ATTR_BYTE_COUNT {
            return Err(SdpErrorCode::InvalidRequestSyntax);
        }

        let record = self
            .records
            .iter()
            .find(|r| r.handle == handle)
            .ok_or(SdpErrorCode::InvalidRecordHandle)?;

        let attr_list = DataElement::Sequence(collect_matching_attributes(record, &ranges));
        let mut encoded = Vec::new();
        encode_de(&attr_list, &mut encoded);

        let (chunk, next_cont) =
            paginate_bytes(&encoded, cont_bytes, max_attr_byte_count, peer_mtu)?;
        build_attr_response(PDU_SERVICE_ATTRIBUTE_RESPONSE, tid, chunk, next_cont)
    }

    fn handle_service_search_attribute(
        &self,
        tid: u16,
        params: &[u8],
        peer_mtu: u16,
    ) -> Result<Vec<u8>, SdpErrorCode> {
        let (pattern, rest) = parse_search_pattern(params)?;
        let (max_attr_byte_count, rest) = parse_u16(rest)?;
        let (ranges, rest) = parse_attr_id_list(rest)?;
        let cont_bytes = parse_continuation_bytes(rest)?;

        if max_attr_byte_count < MIN_MAX_ATTR_BYTE_COUNT {
            return Err(SdpErrorCode::InvalidRequestSyntax);
        }

        let mut per_record_lists = Vec::new();
        for record in self.matching_records(&pattern) {
            let attrs = collect_matching_attributes(record, &ranges);
            if !attrs.is_empty() {
                per_record_lists.push(DataElement::Sequence(attrs));
            }
        }

        let mut encoded = Vec::new();
        encode_de(&DataElement::Sequence(per_record_lists), &mut encoded);

        let (chunk, next_cont) =
            paginate_bytes(&encoded, cont_bytes, max_attr_byte_count, peer_mtu)?;
        build_attr_response(PDU_SERVICE_SEARCH_ATTRIBUTE_RESPONSE, tid, chunk, next_cont)
    }

    fn matching_records<'a>(&'a self, pattern: &[Uuid128]) -> Vec<&'a ServiceRecord> {
        let mut record_uuids = Vec::new();
        self.records
            .iter()
            .filter(|record| {
                record_uuids.clear();
                for (_, val) in &record.attributes {
                    val.collect_uuids(&mut record_uuids);
                }
                pattern.iter().all(|target| record_uuids.contains(target))
            })
            .collect()
    }
}

fn collect_matching_attributes(record: &ServiceRecord, ranges: &[AttrIdRange]) -> Vec<DataElement> {
    let mut out = Vec::new();
    for (id, value) in &record.attributes {
        if ranges.iter().any(|range| range.contains(*id)) {
            out.push(DataElement::Uint16(*id));
            out.push(value.clone());
        }
    }
    out
}

fn parse_u16(input: &[u8]) -> Result<(u16, &[u8]), SdpErrorCode> {
    if input.len() < 2 {
        return Err(SdpErrorCode::InvalidRequestSyntax);
    }
    Ok((u16::from_be_bytes([input[0], input[1]]), &input[2..]))
}

fn parse_u32(input: &[u8]) -> Result<(u32, &[u8]), SdpErrorCode> {
    if input.len() < 4 {
        return Err(SdpErrorCode::InvalidRequestSyntax);
    }
    Ok((
        u32::from_be_bytes([input[0], input[1], input[2], input[3]]),
        &input[4..],
    ))
}

fn parse_search_pattern(input: &[u8]) -> Result<(Vec<Uuid128>, &[u8]), SdpErrorCode> {
    let (el, rest) = decode_de(input).map_err(|_| SdpErrorCode::InvalidRequestSyntax)?;
    let DataElement::Sequence(items) = el else {
        return Err(SdpErrorCode::InvalidRequestSyntax);
    };
    if items.is_empty() || items.len() > MAX_SEARCH_PATTERN_UUIDS {
        return Err(SdpErrorCode::InvalidRequestSyntax);
    }
    let mut uuids = Vec::with_capacity(items.len());
    for item in items {
        let Some(uuid) = item.as_uuid128() else {
            return Err(SdpErrorCode::InvalidRequestSyntax);
        };
        uuids.push(uuid);
    }
    Ok((uuids, rest))
}

fn parse_attr_id_list(input: &[u8]) -> Result<(Vec<AttrIdRange>, &[u8]), SdpErrorCode> {
    let (el, rest) = decode_de(input).map_err(|_| SdpErrorCode::InvalidRequestSyntax)?;
    let DataElement::Sequence(items) = el else {
        return Err(SdpErrorCode::InvalidRequestSyntax);
    };
    if items.is_empty() {
        return Err(SdpErrorCode::InvalidRequestSyntax);
    }
    let mut ranges = Vec::with_capacity(items.len());
    for item in items {
        match item {
            DataElement::Uint16(id) => ranges.push(AttrIdRange { start: id, end: id }),
            DataElement::Uint32(raw) => ranges.push(AttrIdRange {
                start: (raw >> 16) as u16,
                end: raw as u16,
            }),
            _ => return Err(SdpErrorCode::InvalidRequestSyntax),
        }
    }
    Ok((ranges, rest))
}

fn parse_continuation_bytes(input: &[u8]) -> Result<&[u8], SdpErrorCode> {
    let (&cont_len, rem) = input.split_first().ok_or(SdpErrorCode::InvalidRequestSyntax)?;
    if rem.len() != usize::from(cont_len) {
        return Err(SdpErrorCode::InvalidRequestSyntax);
    }
    Ok(rem)
}

fn resolve_continuation_offset(cont_bytes: &[u8], total_len: usize) -> Result<usize, SdpErrorCode> {
    match cont_bytes {
        [] => Ok(0),
        [hi, lo] => {
            let offset = usize::from(u16::from_be_bytes([*hi, *lo]));
            if total_len == 0 || offset >= total_len {
                return Err(SdpErrorCode::InvalidContinuationState);
            }
            Ok(offset)
        }
        _ => Err(SdpErrorCode::InvalidContinuationState),
    }
}

fn paginate_bytes<'a>(
    encoded: &'a [u8],
    cont_bytes: &[u8],
    max_attr_byte_count: u16,
    peer_mtu: u16,
) -> Result<(&'a [u8], Option<u16>), SdpErrorCode> {
    let offset = resolve_continuation_offset(cont_bytes, encoded.len())?;
    let chunk_cap = usize::from(
        max_attr_byte_count
            .min(peer_mtu.saturating_sub(ATTR_PDU_OVERHEAD))
            .max(1),
    );
    let end = offset.saturating_add(chunk_cap).min(encoded.len());
    let next_cont = if end < encoded.len() {
        Some(u16::try_from(end).map_err(|_| SdpErrorCode::InsufficientResources)?)
    } else {
        None
    };
    Ok((&encoded[offset..end], next_cont))
}

fn push_continuation(out: &mut Vec<u8>, next_offset: Option<u16>) {
    match next_offset {
        None => out.push(0x00),
        Some(offset) => {
            out.push(0x02);
            out.extend_from_slice(&offset.to_be_bytes());
        }
    }
}

fn build_attr_response(
    pdu_id: u8,
    tid: u16,
    chunk: &[u8],
    next_cont: Option<u16>,
) -> Result<Vec<u8>, SdpErrorCode> {
    let byte_count = u16::try_from(chunk.len()).map_err(|_| SdpErrorCode::InsufficientResources)?;
    let mut params = Vec::with_capacity(2 + chunk.len() + 3);
    params.extend_from_slice(&byte_count.to_be_bytes());
    params.extend_from_slice(chunk);
    push_continuation(&mut params, next_cont);
    encode_pdu(pdu_id, tid, &params)
}

fn encode_pdu(pdu_id: u8, tid: u16, params: &[u8]) -> Result<Vec<u8>, SdpErrorCode> {
    let param_len = u16::try_from(params.len()).map_err(|_| SdpErrorCode::InsufficientResources)?;
    let mut pdu = Vec::with_capacity(5 + params.len());
    pdu.push(pdu_id);
    pdu.extend_from_slice(&tid.to_be_bytes());
    pdu.extend_from_slice(&param_len.to_be_bytes());
    pdu.extend_from_slice(params);
    Ok(pdu)
}

fn error_response(tid: u16, code: SdpErrorCode) -> Vec<u8> {
    let err = (code as u16).to_be_bytes();
    let mut pdu = Vec::with_capacity(7);
    pdu.push(PDU_ERROR_RESPONSE);
    pdu.extend_from_slice(&tid.to_be_bytes());
    pdu.extend_from_slice(&2u16.to_be_bytes());
    pdu.extend_from_slice(&err);
    pdu
}

#[cfg(test)]
mod tests {
    use super::*;
    use de::{decode_de, encode_de, Uuid128};

    fn build_pdu(pdu_id: u8, tid: u16, params: &[u8]) -> Vec<u8> {
        let mut pdu = Vec::with_capacity(5 + params.len());
        pdu.push(pdu_id);
        pdu.extend_from_slice(&tid.to_be_bytes());
        pdu.extend_from_slice(&(params.len() as u16).to_be_bytes());
        pdu.extend_from_slice(params);
        pdu
    }

    fn parse_pdu(pdu: &[u8]) -> (u8, u16, &[u8]) {
        assert!(pdu.len() >= 5, "response PDU too short: {} bytes", pdu.len());
        let pdu_id = pdu[0];
        let tid = u16::from_be_bytes([pdu[1], pdu[2]]);
        let param_len = u16::from_be_bytes([pdu[3], pdu[4]]) as usize;
        assert_eq!(pdu.len() - 5, param_len, "param_len mismatch in response");
        (pdu_id, tid, &pdu[5..])
    }

    fn assert_error_response(pdu: &[u8], expected_tid: u16, expected_code: SdpErrorCode) {
        let (pdu_id, tid, params) = parse_pdu(pdu);
        assert_eq!(pdu_id, 0x01, "expected ErrorResponse PDU (0x01)");
        assert_eq!(tid, expected_tid, "transaction_id mismatch");
        assert_eq!(params.len(), 2, "ErrorResponse params must be 2 bytes");
        assert_eq!(
            u16::from_be_bytes([params[0], params[1]]),
            expected_code as u16,
            "error code mismatch"
        );
    }

    fn build_service_search_req(
        tid: u16,
        pattern: DataElement,
        max_records: u16,
        cont: &[u8],
    ) -> Vec<u8> {
        let mut params = Vec::new();
        encode_de(&pattern, &mut params);
        params.extend_from_slice(&max_records.to_be_bytes());
        params.extend_from_slice(cont);
        build_pdu(0x02, tid, &params)
    }

    fn build_service_attr_req(
        tid: u16,
        handle: u32,
        max_attr_bytes: u16,
        attr_ids: DataElement,
        cont: &[u8],
    ) -> Vec<u8> {
        let mut params = Vec::new();
        params.extend_from_slice(&handle.to_be_bytes());
        params.extend_from_slice(&max_attr_bytes.to_be_bytes());
        encode_de(&attr_ids, &mut params);
        params.extend_from_slice(cont);
        build_pdu(0x04, tid, &params)
    }

    fn build_service_search_attr_req(
        tid: u16,
        pattern: DataElement,
        max_attr_bytes: u16,
        attr_ids: DataElement,
        cont: &[u8],
    ) -> Vec<u8> {
        let mut params = Vec::new();
        encode_de(&pattern, &mut params);
        params.extend_from_slice(&max_attr_bytes.to_be_bytes());
        encode_de(&attr_ids, &mut params);
        params.extend_from_slice(cont);
        build_pdu(0x06, tid, &params)
    }

    fn all_attrs_list() -> DataElement {
        DataElement::Sequence(vec![DataElement::Uint32(0x0000_FFFF)])
    }

    #[test]
    fn audio_sink_record_contains_exact_a2dp_v13_attributes_and_no_avrcp() {
        let record = audio_sink_record();
        assert_eq!(record.handle, AUDIO_SINK_RECORD_HANDLE);
        assert_eq!(record.handle, 0x0001_0001);

        // Attributes must be strictly sorted ascending by ID.
        for window in record.attributes.windows(2) {
            assert!(
                window[0].0 < window[1].0,
                "attribute IDs not strictly ascending: 0x{:04X} >= 0x{:04X}",
                window[0].0,
                window[1].0
            );
        }

        let expected = vec![
            (0x0000, DataElement::Uint32(0x0001_0001)),
            (0x0001, DataElement::Sequence(vec![DataElement::Uuid16(0x110B)])),
            (
                0x0004,
                DataElement::Sequence(vec![
                    DataElement::Sequence(vec![
                        DataElement::Uuid16(0x0100),
                        DataElement::Uint16(0x0019),
                    ]),
                    DataElement::Sequence(vec![
                        DataElement::Uuid16(0x0019),
                        DataElement::Uint16(0x0103),
                    ]),
                ]),
            ),
            (0x0005, DataElement::Sequence(vec![DataElement::Uuid16(0x1002)])),
            (
                0x0006,
                DataElement::Sequence(vec![
                    DataElement::Uint16(0x656E),
                    DataElement::Uint16(0x006A),
                    DataElement::Uint16(0x0100),
                ]),
            ),
            (
                0x0009,
                DataElement::Sequence(vec![DataElement::Sequence(vec![
                    DataElement::Uuid16(0x110D),
                    DataElement::Uint16(0x0103),
                ])]),
            ),
            (0x0100, DataElement::Text("A2DP Sink".to_string())),
            (0x0311, DataElement::Uint16(0x0002)),
        ];
        assert_eq!(record.attributes, expected);

        let mut uuids = Vec::new();
        for (_, val) in &record.attributes {
            val.collect_uuids(&mut uuids);
        }
        assert!(uuids.contains(&Uuid128::from_u16(0x110B)));
        assert!(uuids.contains(&Uuid128::from_u16(0x0100)));
        assert!(uuids.contains(&Uuid128::from_u16(0x0019)));
        assert!(uuids.contains(&Uuid128::from_u16(0x1002)));
        assert!(uuids.contains(&Uuid128::from_u16(0x110D)));
        assert!(!uuids.contains(&Uuid128::from_u16(0x110C)));
        assert!(!uuids.contains(&Uuid128::from_u16(0x110E)));
    }

    #[test]
    fn search_attribute_matches_16bit_and_128bit_uuid_and_browse_root() {
        let server = SdpServer::default_a2dp_sink();
        let a2dp_sink_uuid128 = Uuid128::from_u16(0x110B).0;

        let matching_patterns = vec![
            DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]),
            DataElement::Sequence(vec![DataElement::Uuid128(a2dp_sink_uuid128)]),
            DataElement::Sequence(vec![DataElement::Uuid16(0x110D)]),
            DataElement::Sequence(vec![DataElement::Uuid16(0x1002)]),
            // Multi-UUID AND matching.
            DataElement::Sequence(vec![
                DataElement::Uuid16(0x110B),
                DataElement::Uuid16(0x0019),
            ]),
        ];

        for (i, pattern) in matching_patterns.into_iter().enumerate() {
            let tid = 0x0100 + i as u16;
            let req = build_service_search_attr_req(tid, pattern, 1000, all_attrs_list(), &[0x00]);
            let resp = server.handle_pdu(&req, 672);
            let (pdu_id, resp_tid, params) = parse_pdu(&resp);
            assert_eq!(pdu_id, 0x07);
            assert_eq!(resp_tid, tid);

            let byte_count = u16::from_be_bytes([params[0], params[1]]) as usize;
            let list_bytes = &params[2..2 + byte_count];
            let cont = &params[2 + byte_count..];
            assert_eq!(cont, &[0x00]);

            let (el, rest) = decode_de(list_bytes).expect("valid attribute lists DE");
            assert!(rest.is_empty());
            match el {
                DataElement::Sequence(records) => {
                    assert_eq!(records.len(), 1);
                    match &records[0] {
                        DataElement::Sequence(attrs) => {
                            assert_eq!(attrs[0], DataElement::Uint16(0x0000));
                            assert_eq!(attrs[1], DataElement::Uint32(AUDIO_SINK_RECORD_HANDLE));
                        }
                        other => panic!("expected record sequence, got {other:?}"),
                    }
                }
                other => panic!("expected outer sequence, got {other:?}"),
            }
        }

        // AVRCP UUID 0x110E must return empty Sequence([0x35, 0x00]).
        let req = build_service_search_attr_req(
            0x0200,
            DataElement::Sequence(vec![DataElement::Uuid16(0x110E)]),
            1000,
            all_attrs_list(),
            &[0x00],
        );
        let resp = server.handle_pdu(&req, 672);
        let (pdu_id, resp_tid, params) = parse_pdu(&resp);
        assert_eq!(pdu_id, 0x07);
        assert_eq!(resp_tid, 0x0200);
        let byte_count = u16::from_be_bytes([params[0], params[1]]) as usize;
        assert_eq!(&params[2..2 + byte_count], &[0x35, 0x00]);
        assert_eq!(&params[2 + byte_count..], &[0x00]);

        // Multi-UUID where one UUID is missing must also return empty Sequence.
        let req = build_service_search_attr_req(
            0x0201,
            DataElement::Sequence(vec![
                DataElement::Uuid16(0x110B),
                DataElement::Uuid16(0x110E),
            ]),
            1000,
            all_attrs_list(),
            &[0x00],
        );
        let resp = server.handle_pdu(&req, 672);
        let (pdu_id, resp_tid, params) = parse_pdu(&resp);
        assert_eq!(pdu_id, 0x07);
        assert_eq!(resp_tid, 0x0201);
        let byte_count = u16::from_be_bytes([params[0], params[1]]) as usize;
        assert_eq!(&params[2..2 + byte_count], &[0x35, 0x00]);
        assert_eq!(&params[2 + byte_count..], &[0x00]);
    }

    #[test]
    fn continuation_state_paginates_large_response_and_reassembles_identically() {
        let server = SdpServer::default_a2dp_sink();
        let pattern = DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]);

        // One-shot full response.
        let full_req =
            build_service_search_attr_req(0x0010, pattern.clone(), 1000, all_attrs_list(), &[0x00]);
        let full_resp = server.handle_pdu(&full_req, 672);
        let (pdu_id, _, full_params) = parse_pdu(&full_resp);
        assert_eq!(pdu_id, 0x07);
        let full_len = u16::from_be_bytes([full_params[0], full_params[1]]) as usize;
        let full_bytes = &full_params[2..2 + full_len];
        assert_eq!(&full_params[2 + full_len..], &[0x00]);
        assert!(full_bytes.len() > 16, "record must span multiple 16-byte chunks");

        // Paginated with max_attr_byte_count = 16.
        let mut reassembled = Vec::new();
        let mut cont = vec![0x00u8];
        let mut pages = 0usize;
        loop {
            let tid = 0x0020 + pages as u16;
            let req = build_service_search_attr_req(
                tid,
                pattern.clone(),
                16,
                all_attrs_list(),
                &cont,
            );
            let resp = server.handle_pdu(&req, 672);
            let (resp_id, resp_tid, params) = parse_pdu(&resp);
            assert_eq!(resp_id, 0x07);
            assert_eq!(resp_tid, tid);

            let chunk_len = u16::from_be_bytes([params[0], params[1]]) as usize;
            assert!(chunk_len <= 16 && chunk_len > 0);
            reassembled.extend_from_slice(&params[2..2 + chunk_len]);
            cont = params[2 + chunk_len..].to_vec();
            pages += 1;

            if cont == [0x00] {
                break;
            }
            assert_eq!(cont.len(), 3);
            assert_eq!(cont[0], 0x02);
            assert!(pages < 64, "pagination did not terminate");
        }

        assert!(pages >= 2);
        assert_eq!(reassembled, full_bytes);

        // Also verify peer_mtu clamps chunk size when peer_mtu - 10 < max_attr_byte_count.
        let req = build_service_search_attr_req(0x0099, pattern, 1000, all_attrs_list(), &[0x00]);
        let resp = server.handle_pdu(&req, 22);
        assert!(resp.len() <= 22, "response {} exceeded peer_mtu 22", resp.len());
        let (_, _, params) = parse_pdu(&resp);
        let chunk_len = u16::from_be_bytes([params[0], params[1]]) as usize;
        assert_eq!(chunk_len, 12); // peer_mtu(22) - 10 = 12
        assert_eq!(params[2 + chunk_len], 0x02);
    }

    #[test]
    fn invalid_continuation_state_and_malformed_pdu_return_error_response() {
        let server = SdpServer::default_a2dp_sink();
        let pattern = DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]);

        // Continuation state length != 2 (length = 1 and length = 3).
        let req = build_service_search_attr_req(
            0x0301,
            pattern.clone(),
            100,
            all_attrs_list(),
            &[0x01, 0x00],
        );
        assert_error_response(
            &server.handle_pdu(&req, 672),
            0x0301,
            SdpErrorCode::InvalidContinuationState,
        );

        let req = build_service_search_attr_req(
            0x0302,
            pattern.clone(),
            100,
            all_attrs_list(),
            &[0x03, 0x00, 0x00, 0x01],
        );
        assert_error_response(
            &server.handle_pdu(&req, 672),
            0x0302,
            SdpErrorCode::InvalidContinuationState,
        );

        // Continuation state offset > total_len.
        let req = build_service_search_attr_req(
            0x0303,
            pattern.clone(),
            100,
            all_attrs_list(),
            &[0x02, 0xFF, 0xFF],
        );
        assert_error_response(
            &server.handle_pdu(&req, 672),
            0x0303,
            SdpErrorCode::InvalidContinuationState,
        );

        // Truncated PDU shorter than 3 bytes -> transaction_id = 0x0000.
        assert_error_response(
            &server.handle_pdu(&[0x06, 0x12], 672),
            0x0000,
            SdpErrorCode::InvalidRequestSyntax,
        );

        // Truncated PDU with header present (3-4 bytes) preserves transaction_id.
        assert_error_response(
            &server.handle_pdu(&[0x06, 0x12, 0x34, 0x00], 672),
            0x1234,
            SdpErrorCode::InvalidRequestSyntax,
        );

        // Truncated parameter body (param_len mismatch).
        let valid = build_service_search_attr_req(0x0304, pattern.clone(), 100, all_attrs_list(), &[0x00]);
        assert_error_response(
            &server.handle_pdu(&valid[..valid.len() - 2], 672),
            0x0304,
            SdpErrorCode::InvalidRequestSyntax,
        );

        // Unknown PDU ID.
        let unknown = build_pdu(0x7F, 0x0305, &[0x00]);
        assert_error_response(
            &server.handle_pdu(&unknown, 672),
            0x0305,
            SdpErrorCode::InvalidRequestSyntax,
        );

        // max_attr_byte_count < 7 is invalid per BT Core Spec Vol 3 Part B §4.6.1/§4.7.1.
        let too_small = build_service_search_attr_req(0x0306, pattern, 6, all_attrs_list(), &[0x00]);
        assert_error_response(
            &server.handle_pdu(&too_small, 672),
            0x0306,
            SdpErrorCode::InvalidRequestSyntax,
        );

        // ServiceSearchPattern containing non-UUID element.
        let bad_pattern = build_service_search_req(
            0x0307,
            DataElement::Sequence(vec![DataElement::Uint16(0x110B)]),
            10,
            &[0x00],
        );
        assert_error_response(
            &server.handle_pdu(&bad_pattern, 672),
            0x0307,
            SdpErrorCode::InvalidRequestSyntax,
        );

        // Empty ServiceSearchPattern.
        let empty_pattern = build_service_search_req(0x0308, DataElement::Sequence(vec![]), 10, &[0x00]);
        assert_error_response(
            &server.handle_pdu(&empty_pattern, 672),
            0x0308,
            SdpErrorCode::InvalidRequestSyntax,
        );
    }

    #[test]
    fn service_search_0x02_and_service_attribute_0x04_round_trip() {
        let server = SdpServer::default_a2dp_sink();

        // 0x02 ServiceSearchRequest matching 0x110B.
        let search_req = build_service_search_req(
            0x0401,
            DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]),
            10,
            &[0x00],
        );
        let search_resp = server.handle_pdu(&search_req, 672);
        let (pdu_id, tid, params) = parse_pdu(&search_resp);
        assert_eq!(pdu_id, 0x03);
        assert_eq!(tid, 0x0401);
        assert_eq!(u16::from_be_bytes([params[0], params[1]]), 1);
        assert_eq!(u16::from_be_bytes([params[2], params[3]]), 1);
        assert_eq!(
            u32::from_be_bytes([params[4], params[5], params[6], params[7]]),
            AUDIO_SINK_RECORD_HANDLE
        );
        assert_eq!(&params[8..], &[0x00]);

        // 0x02 ServiceSearchRequest non-matching UUID (0x110E).
        let miss_req = build_service_search_req(
            0x0402,
            DataElement::Sequence(vec![DataElement::Uuid16(0x110E)]),
            10,
            &[0x00],
        );
        let miss_resp = server.handle_pdu(&miss_req, 672);
        let (pdu_id, tid, params) = parse_pdu(&miss_resp);
        assert_eq!(pdu_id, 0x03);
        assert_eq!(tid, 0x0402);
        assert_eq!(u16::from_be_bytes([params[0], params[1]]), 0);
        assert_eq!(u16::from_be_bytes([params[2], params[3]]), 0);
        assert_eq!(&params[4..], &[0x00]);

        // 0x04 ServiceAttributeRequest selecting single attribute + range.
        let attr_ids = DataElement::Sequence(vec![
            DataElement::Uint16(0x0001),
            DataElement::Uint32(0x0100_0311),
        ]);
        let attr_req =
            build_service_attr_req(0x0403, AUDIO_SINK_RECORD_HANDLE, 1000, attr_ids, &[0x00]);
        let attr_resp = server.handle_pdu(&attr_req, 672);
        let (pdu_id, tid, params) = parse_pdu(&attr_resp);
        assert_eq!(pdu_id, 0x05);
        assert_eq!(tid, 0x0403);
        let byte_count = u16::from_be_bytes([params[0], params[1]]) as usize;
        assert_eq!(&params[2 + byte_count..], &[0x00]);
        let (el, rest) = decode_de(&params[2..2 + byte_count]).expect("valid attr list");
        assert!(rest.is_empty());
        assert_eq!(
            el,
            DataElement::Sequence(vec![
                DataElement::Uint16(0x0001),
                DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]),
                DataElement::Uint16(0x0100),
                DataElement::Text("A2DP Sink".to_string()),
                DataElement::Uint16(0x0311),
                DataElement::Uint16(0x0002),
            ])
        );

        // 0x04 ServiceAttributeRequest on unknown handle -> InvalidRecordHandle (0x0002).
        let bad_handle =
            build_service_attr_req(0x0404, 0x9999_9999, 1000, all_attrs_list(), &[0x00]);
        assert_error_response(
            &server.handle_pdu(&bad_handle, 672),
            0x0404,
            SdpErrorCode::InvalidRecordHandle,
        );
    }

    #[test]
    fn service_search_0x02_paginates_handles_and_caps_max_count() {
        let make_rec = |handle: u32| ServiceRecord {
            handle,
            attributes: vec![
                (0x0000, DataElement::Uint32(handle)),
                (0x0001, DataElement::Sequence(vec![DataElement::Uuid16(0x110B)])),
            ],
        };
        let records = (1..=6u32).map(|i| make_rec(0x0001_0000 + i)).collect();
        let server = SdpServer::new(records);
        let pattern = DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]);

        // Small peer_mtu forces pagination: overhead = 12 bytes, peer_mtu = 20 -> 2 handles/page.
        let mut collected = Vec::new();
        let mut cont = vec![0x00u8];
        let mut pages = 0;
        loop {
            let req = build_service_search_req(0x0500 + pages, pattern.clone(), 5, &cont);
            let resp = server.handle_pdu(&req, 20);
            assert!(resp.len() <= 20, "response {} exceeded peer_mtu 20", resp.len());
            let (pdu_id, _, params) = parse_pdu(&resp);
            assert_eq!(pdu_id, 0x03);
            let total = u16::from_be_bytes([params[0], params[1]]) as usize;
            let current = u16::from_be_bytes([params[2], params[3]]) as usize;
            assert_eq!(total, 5); // capped by max_record_count = 5
            for i in 0..current {
                let s = 4 + i * 4;
                collected.push(u32::from_be_bytes([
                    params[s],
                    params[s + 1],
                    params[s + 2],
                    params[s + 3],
                ]));
            }
            cont = params[4 + current * 4..].to_vec();
            pages += 1;
            if cont == [0x00] {
                break;
            }
            assert_eq!(cont.len(), 3);
            assert_eq!(cont[0], 0x02);
        }
        assert_eq!(pages, 3);
        assert_eq!(
            collected,
            vec![0x0001_0001, 0x0001_0002, 0x0001_0003, 0x0001_0004, 0x0001_0005]
        );

        // max_record_count == 0 must return InvalidRequestSyntax.
        let zero_req = build_service_search_req(0x0510, pattern, 0, &[0x00]);
        assert_error_response(
            &server.handle_pdu(&zero_req, 672),
            0x0510,
            SdpErrorCode::InvalidRequestSyntax,
        );
    }

    #[test]
    fn service_search_attribute_omits_records_without_requested_attrs_and_dedups_ranges() {
        let server = SdpServer::default_a2dp_sink();

        // Matching record exists, but requested attribute 0x0999 is absent -> empty Sequence.
        let req = build_service_search_attr_req(
            0x0601,
            DataElement::Sequence(vec![DataElement::Uuid32(0x0000_110B)]),
            1000,
            DataElement::Sequence(vec![DataElement::Uint16(0x0999)]),
            &[0x00],
        );
        let resp = server.handle_pdu(&req, 672);
        let (pdu_id, tid, params) = parse_pdu(&resp);
        assert_eq!(pdu_id, 0x07);
        assert_eq!(tid, 0x0601);
        let byte_count = u16::from_be_bytes([params[0], params[1]]) as usize;
        assert_eq!(&params[2..2 + byte_count], &[0x35, 0x00]);
        assert_eq!(&params[2 + byte_count..], &[0x00]);

        // Overlapping ranges must emit each matching attribute only once, in ascending order.
        let overlap_req = build_service_attr_req(
            0x0602,
            AUDIO_SINK_RECORD_HANDLE,
            1000,
            DataElement::Sequence(vec![
                DataElement::Uint16(0x0100),
                DataElement::Uint32(0x0005_0311),
                DataElement::Uint16(0x0006),
            ]),
            &[0x00],
        );
        let overlap_resp = server.handle_pdu(&overlap_req, 672);
        let (pdu_id, tid, params) = parse_pdu(&overlap_resp);
        assert_eq!(pdu_id, 0x05);
        assert_eq!(tid, 0x0602);
        let byte_count = u16::from_be_bytes([params[0], params[1]]) as usize;
        let (el, rest) = decode_de(&params[2..2 + byte_count]).expect("valid attr list");
        assert!(rest.is_empty());
        let DataElement::Sequence(items) = el else {
            panic!("expected sequence");
        };
        let ids: Vec<u16> = items
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| match pair[0] {
                DataElement::Uint16(id) => id,
                ref other => panic!("expected Uint16 attr id, got {other:?}"),
            })
            .collect();
        assert_eq!(ids, vec![0x0005, 0x0006, 0x0009, 0x0100, 0x0311]);
    }

    #[test]
    fn service_attribute_0x04_paginates_and_sorts_unsorted_custom_record() {
        let server = SdpServer::new(vec![ServiceRecord {
            handle: 0x0001_0099,
            attributes: vec![
                (0x0100, DataElement::Text("Custom Audio Sink Record".to_string())),
                (0x0000, DataElement::Uint32(0x0001_0099)),
                (0x0001, DataElement::Sequence(vec![DataElement::Uuid16(0x110B)])),
            ],
        }]);

        // Full 1-shot response.
        let full_req =
            build_service_attr_req(0x0700, 0x0001_0099, 1000, all_attrs_list(), &[0x00]);
        let full_resp = server.handle_pdu(&full_req, 672);
        let (pdu_id, _, full_params) = parse_pdu(&full_resp);
        assert_eq!(pdu_id, 0x05);
        let full_len = u16::from_be_bytes([full_params[0], full_params[1]]) as usize;
        let full_bytes = &full_params[2..2 + full_len];

        // Verify attributes were sorted ascending by SdpServer::new.
        let (decoded, _) = decode_de(full_bytes).expect("valid attr list");
        let DataElement::Sequence(items) = decoded else {
            panic!("expected sequence");
        };
        let ids: Vec<u16> = items
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| match pair[0] {
                DataElement::Uint16(id) => id,
                ref other => panic!("expected Uint16 attr id, got {other:?}"),
            })
            .collect();
        assert_eq!(ids, vec![0x0000, 0x0001, 0x0100]);

        // Paginate with max_attr_byte_count = 10.
        let mut reassembled = Vec::new();
        let mut cont = vec![0x00u8];
        let mut pages = 0u16;
        loop {
            let req = build_service_attr_req(0x0701 + pages, 0x0001_0099, 10, all_attrs_list(), &cont);
            let resp = server.handle_pdu(&req, 672);
            let (pdu_id, _, params) = parse_pdu(&resp);
            assert_eq!(pdu_id, 0x05);
            let chunk_len = u16::from_be_bytes([params[0], params[1]]) as usize;
            assert!(chunk_len <= 10 && chunk_len > 0);
            reassembled.extend_from_slice(&params[2..2 + chunk_len]);
            cont = params[2 + chunk_len..].to_vec();
            pages += 1;
            if cont == [0x00] {
                break;
            }
            assert_eq!(cont.len(), 3);
            assert_eq!(cont[0], 0x02);
        }
        assert!(pages >= 2);
        assert_eq!(reassembled, full_bytes);

        // max_attr_byte_count < 7 on 0x04 must return InvalidRequestSyntax.
        let bad = build_service_attr_req(0x0799, 0x0001_0099, 6, all_attrs_list(), &[0x00]);
        assert_error_response(
            &server.handle_pdu(&bad, 672),
            0x0799,
            SdpErrorCode::InvalidRequestSyntax,
        );
    }
}
