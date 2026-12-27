use std::collections::{HashMap, VecDeque};

use crate::hci::codec::{
    AclHeader, DecodeError, HciCommand, HciEvent, PbFlag, DEFAULT_EVENT_MASK, build_eir_data,
};
use crate::types::{BdAddr, ConnHandle, ScanEnable};

/// A2DP Audio Sink 16-bit Service Class UUID (Bluetooth Assigned Numbers).
const AUDIO_SINK_UUID16: u16 = 0x110B;

/// Controller metadata gathered during [`ControllerInit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerInfo {
    pub hci_version: u8,
    pub lmp_version: u8,
    pub manufacturer: u16,
    pub lmp_subversion: u16,
    pub bd_addr: BdAddr,
    pub acl_mtu: u16,
    pub acl_max_pkts: u16,
}

/// Output produced by [`ControllerInit::on_event`].
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitStatus {
    Pending(HciCommand),
    Ready(ControllerInfo),
    Failed { step: &'static str, status: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitStep {
    Reset,
    ReadLocalVersion,
    ReadBdAddr,
    ReadBufferSize,
    SetEventMask,
    WriteSimplePairingMode,
    WriteLocalName,
    WriteExtendedInquiryResponse,
    WriteClassOfDevice,
    WriteScanEnable,
}

impl InitStep {
    fn name(self) -> &'static str {
        match self {
            Self::Reset => "Reset",
            Self::ReadLocalVersion => "ReadLocalVersion",
            Self::ReadBdAddr => "ReadBdAddr",
            Self::ReadBufferSize => "ReadBufferSize",
            Self::SetEventMask => "SetEventMask",
            Self::WriteSimplePairingMode => "WriteSimplePairingMode",
            Self::WriteLocalName => "WriteLocalName",
            Self::WriteExtendedInquiryResponse => "WriteExtendedInquiryResponse",
            Self::WriteClassOfDevice => "WriteClassOfDevice",
            Self::WriteScanEnable => "WriteScanEnable",
        }
    }

    fn opcode(self) -> u16 {
        match self {
            Self::Reset => 0x0C03,
            Self::ReadLocalVersion => 0x1001,
            Self::ReadBdAddr => 0x1009,
            Self::ReadBufferSize => 0x1005,
            Self::SetEventMask => 0x0C01,
            Self::WriteSimplePairingMode => 0x0C56,
            Self::WriteLocalName => 0x0C13,
            Self::WriteExtendedInquiryResponse => 0x0C52,
            Self::WriteClassOfDevice => 0x0C24,
            Self::WriteScanEnable => 0x0C1A,
        }
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::Reset => Some(Self::ReadLocalVersion),
            Self::ReadLocalVersion => Some(Self::ReadBdAddr),
            Self::ReadBdAddr => Some(Self::ReadBufferSize),
            Self::ReadBufferSize => Some(Self::SetEventMask),
            Self::SetEventMask => Some(Self::WriteSimplePairingMode),
            Self::WriteSimplePairingMode => Some(Self::WriteLocalName),
            Self::WriteLocalName => Some(Self::WriteExtendedInquiryResponse),
            Self::WriteExtendedInquiryResponse => Some(Self::WriteClassOfDevice),
            Self::WriteClassOfDevice => Some(Self::WriteScanEnable),
            Self::WriteScanEnable => None,
        }
    }

    fn build_command(self, local_name: &str, cod: [u8; 3]) -> HciCommand {
        match self {
            Self::Reset => HciCommand::Reset,
            Self::ReadLocalVersion => HciCommand::ReadLocalVersion,
            Self::ReadBdAddr => HciCommand::ReadBdAddr,
            Self::ReadBufferSize => HciCommand::ReadBufferSize,
            Self::SetEventMask => HciCommand::SetEventMask(DEFAULT_EVENT_MASK),
            Self::WriteSimplePairingMode => HciCommand::WriteSimplePairingMode(true),
            Self::WriteLocalName => HciCommand::WriteLocalName(local_name.to_owned()),
            // FEC_Required = 0 per BT Core Spec Vol 4, Part E, §7.3.56.
            Self::WriteExtendedInquiryResponse => HciCommand::WriteExtendedInquiryResponse {
                fec_required: 0,
                data: build_eir_data(local_name, &[AUDIO_SINK_UUID16]),
            },
            Self::WriteClassOfDevice => HciCommand::WriteClassOfDevice(cod),
            Self::WriteScanEnable => HciCommand::WriteScanEnable(ScanEnable::PageOnly),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitState {
    Idle,
    Waiting(InitStep),
    Ready,
    Failed,
}

/// Sans-IO state machine that runs the CSR8510-safe HCI initialization sequence.
pub struct ControllerInit {
    local_name: String,
    cod: [u8; 3],
    state: InitState,
    info: ControllerInfo,
}

impl ControllerInit {
    pub fn new(local_name: String, cod: [u8; 3]) -> Self {
        Self {
            local_name,
            cod,
            state: InitState::Idle,
            info: ControllerInfo {
                hci_version: 0,
                lmp_version: 0,
                manufacturer: 0,
                lmp_subversion: 0,
                bd_addr: BdAddr([0; 6]),
                acl_mtu: 0,
                acl_max_pkts: 0,
            },
        }
    }

    pub fn start(&mut self) -> HciCommand {
        self.info = ControllerInfo {
            hci_version: 0,
            lmp_version: 0,
            manufacturer: 0,
            lmp_subversion: 0,
            bd_addr: BdAddr([0; 6]),
            acl_mtu: 0,
            acl_max_pkts: 0,
        };
        let step = InitStep::Reset;
        self.state = InitState::Waiting(step);
        step.build_command(&self.local_name, self.cod)
    }

    /// Advances the init sequence on a matching `CommandComplete` event.
    ///
    /// Malformed or truncated `return_params` (or zero ACL buffer limits) transition
    /// to [`InitStatus::Failed`] with `status: 0xFF`.
    pub fn on_event(&mut self, ev: &HciEvent) -> Option<InitStatus> {
        let InitState::Waiting(step) = self.state else {
            return None;
        };
        let HciEvent::CommandComplete {
            opcode,
            return_params,
            ..
        } = ev
        else {
            return None;
        };
        if *opcode != step.opcode() {
            return None;
        }

        let Some(&status) = return_params.first() else {
            self.state = InitState::Failed;
            return Some(InitStatus::Failed {
                step: step.name(),
                status: 0xFF,
            });
        };
        if status != 0x00 {
            self.state = InitState::Failed;
            return Some(InitStatus::Failed {
                step: step.name(),
                status,
            });
        }

        match step {
            InitStep::ReadLocalVersion => {
                if return_params.len() < 9 {
                    return self.fail_malformed(step);
                }
                self.info.hci_version = return_params[1];
                self.info.lmp_version = return_params[4];
                self.info.manufacturer = u16::from_le_bytes([return_params[5], return_params[6]]);
                self.info.lmp_subversion = u16::from_le_bytes([return_params[7], return_params[8]]);
            }
            InitStep::ReadBdAddr => {
                if return_params.len() < 7 {
                    return self.fail_malformed(step);
                }
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&return_params[1..7]);
                self.info.bd_addr = BdAddr(addr);
            }
            InitStep::ReadBufferSize => {
                if return_params.len() < 8 {
                    return self.fail_malformed(step);
                }
                let acl_mtu = u16::from_le_bytes([return_params[1], return_params[2]]);
                let acl_max_pkts = u16::from_le_bytes([return_params[4], return_params[5]]);
                if acl_mtu == 0 || acl_max_pkts == 0 {
                    return self.fail_malformed(step);
                }
                self.info.acl_mtu = acl_mtu;
                self.info.acl_max_pkts = acl_max_pkts;
            }
            _ => {}
        }

        match step.next() {
            Some(next_step) => {
                self.state = InitState::Waiting(next_step);
                Some(InitStatus::Pending(
                    next_step.build_command(&self.local_name, self.cod),
                ))
            }
            None => {
                self.state = InitState::Ready;
                Some(InitStatus::Ready(self.info))
            }
        }
    }

    fn fail_malformed(&mut self, step: InitStep) -> Option<InitStatus> {
        self.state = InitState::Failed;
        Some(InitStatus::Failed {
            step: step.name(),
            status: 0xFF,
        })
    }
}

/// Sans-IO ACL TX fragmentation and controller buffer credit tracker.
pub struct AclTxQueue {
    acl_mtu: u16,
    max_packets: u16,
    credits: u16,
    queue: VecDeque<(ConnHandle, Vec<u8>)>,
    inflight: HashMap<ConnHandle, u16>,
}

impl AclTxQueue {
    pub fn new(acl_mtu: u16, max_packets: u16) -> Self {
        Self {
            acl_mtu,
            max_packets,
            credits: max_packets,
            queue: VecDeque::new(),
            inflight: HashMap::new(),
        }
    }

    pub fn enqueue_l2cap_pdu(&mut self, handle: ConnHandle, pdu: &[u8]) {
        if self.acl_mtu == 0 || pdu.is_empty() {
            return;
        }
        let handle = ConnHandle::new(handle.raw());
        let mtu = self.acl_mtu as usize;
        for (idx, chunk) in pdu.chunks(mtu).enumerate() {
            let pb = if idx == 0 {
                PbFlag::FirstAutoFlushable
            } else {
                PbFlag::Continuing
            };
            let hdr = AclHeader {
                handle,
                pb,
                bc: 0,
                length: chunk.len() as u16,
            };
            let mut frame = Vec::with_capacity(4 + chunk.len());
            frame.extend_from_slice(&hdr.encode());
            frame.extend_from_slice(chunk);
            self.queue.push_back((handle, frame));
        }
    }

    pub fn poll_tx(&mut self) -> Option<Vec<u8>> {
        if self.credits == 0 {
            return None;
        }
        let (handle, frame) = self.queue.pop_front()?;
        self.credits -= 1;
        let entry = self.inflight.entry(handle).or_insert(0);
        *entry = entry.saturating_add(1);
        Some(frame)
    }

    pub fn on_completed_packets(&mut self, handle: ConnHandle, count: u16) {
        let handle = ConnHandle::new(handle.raw());
        let Some(entry) = self.inflight.get_mut(&handle) else {
            return;
        };
        let reclaimed = count.min(*entry);
        *entry -= reclaimed;
        if *entry == 0 {
            self.inflight.remove(&handle);
        }
        self.credits = self.credits.saturating_add(reclaimed).min(self.max_packets);
    }

    pub fn on_disconnect(&mut self, handle: ConnHandle) {
        let handle = ConnHandle::new(handle.raw());
        self.queue.retain(|(h, _)| *h != handle);
        if let Some(in_flight) = self.inflight.remove(&handle) {
            self.credits = self.credits.saturating_add(in_flight).min(self.max_packets);
        }
    }

    pub fn credits(&self) -> u16 {
        self.credits
    }
}

/// Complete reassembled L2CAP Basic Mode PDU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L2capPdu {
    pub handle: ConnHandle,
    pub cid: u16,
    pub payload: Vec<u8>,
}

struct PartialPdu {
    buf: Vec<u8>,
    expected_total: Option<usize>,
}

/// Sans-IO ACL RX reassembler for L2CAP Basic Mode PDUs.
#[derive(Default)]
pub struct AclRxReassembler {
    partials: HashMap<ConnHandle, PartialPdu>,
}

impl AclRxReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_acl_frame(&mut self, frame: &[u8]) -> Result<Option<L2capPdu>, DecodeError> {
        let header = AclHeader::decode(frame)?;
        let data = &frame[4..];
        if data.len() != header.length as usize {
            return Err(DecodeError::LengthMismatch {
                expected: header.length as usize,
                actual: data.len(),
            });
        }
        let handle = ConnHandle::new(header.handle.raw());

        let partial = match header.pb {
            PbFlag::FirstAutoFlushable | PbFlag::FirstNonFlushable => {
                self.partials.remove(&handle);
                PartialPdu {
                    buf: data.to_vec(),
                    expected_total: None,
                }
            }
            PbFlag::Continuing => {
                let Some(mut partial) = self.partials.remove(&handle) else {
                    return Ok(None);
                };
                partial.buf.extend_from_slice(data);
                partial
            }
        };

        self.finish_or_store(handle, partial)
    }

    pub fn on_disconnect(&mut self, handle: ConnHandle) {
        self.partials.remove(&ConnHandle::new(handle.raw()));
    }

    fn finish_or_store(
        &mut self,
        handle: ConnHandle,
        mut partial: PartialPdu,
    ) -> Result<Option<L2capPdu>, DecodeError> {
        if partial.expected_total.is_none() && partial.buf.len() >= 4 {
            let l2cap_len = u16::from_le_bytes([partial.buf[0], partial.buf[1]]) as usize;
            partial.expected_total = Some(4 + l2cap_len);
        }

        if let Some(expected) = partial.expected_total {
            if partial.buf.len() == expected {
                let cid = u16::from_le_bytes([partial.buf[2], partial.buf[3]]);
                let payload = partial.buf[4..].to_vec();
                return Ok(Some(L2capPdu {
                    handle,
                    cid,
                    payload,
                }));
            }
            if partial.buf.len() > expected {
                return Err(DecodeError::LengthMismatch {
                    expected,
                    actual: partial.buf.len(),
                });
            }
        }

        self.partials.insert(handle, partial);
        Ok(None)
    }
}

/// Host-to-controller HCI command flow-control queue (BT Core Spec Vol 4, Part E, §4.4).
///
/// Tracks the controller's `Num_HCI_Command_Packets` credit so clones with a single
/// command buffer slot (such as CSR8510) never receive overlapping commands.
#[derive(Debug)]
pub struct HciCmdQueue {
    credits: u8,
    queue: VecDeque<HciCommand>,
}

impl Default for HciCmdQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl HciCmdQueue {
    pub fn new() -> Self {
        Self {
            credits: 1,
            queue: VecDeque::new(),
        }
    }

    pub fn enqueue(&mut self, cmd: HciCommand) {
        self.queue.push_back(cmd);
    }

    pub fn poll_tx(&mut self) -> Option<HciCommand> {
        if self.credits == 0 {
            return None;
        }
        let cmd = self.queue.pop_front()?;
        self.credits -= 1;
        Some(cmd)
    }

    pub fn on_event(&mut self, ev: &HciEvent) {
        match ev {
            HciEvent::CommandComplete {
                num_hci_command_packets,
                ..
            }
            | HciEvent::CommandStatus {
                num_hci_command_packets,
                ..
            } => {
                self.credits = *num_hci_command_packets;
            }
            _ => {}
        }
    }

    pub fn credits(&self) -> u8 {
        self.credits
    }

    pub fn pending(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hci::codec::{DEFAULT_COD, encode_command, is_forbidden_csr_command};

    fn cmd_complete(opcode: u16, return_params: Vec<u8>) -> HciEvent {
        HciEvent::CommandComplete {
            num_hci_command_packets: 1,
            opcode,
            return_params,
        }
    }

    fn assert_not_forbidden(cmd: &HciCommand) {
        let encoded = encode_command(cmd);
        assert!(
            !is_forbidden_csr_command(cmd.opcode(), &encoded[3..]),
            "emitted forbidden CSR command: {cmd:?}"
        );
    }

    fn make_acl_frame(handle: ConnHandle, pb: PbFlag, payload: &[u8]) -> Vec<u8> {
        let hdr = AclHeader {
            handle,
            pb,
            bc: 0,
            length: payload.len() as u16,
        };
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&hdr.encode());
        frame.extend_from_slice(payload);
        frame
    }

    fn make_l2cap_basic_pdu(cid: u16, payload: &[u8]) -> Vec<u8> {
        let mut pdu = Vec::with_capacity(4 + payload.len());
        pdu.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        pdu.extend_from_slice(&cid.to_le_bytes());
        pdu.extend_from_slice(payload);
        pdu
    }

    #[test]
    fn controller_init_walks_exact_sequence_without_forbidden_opcodes() {
        let name = "Syahril Mac Receiver";
        let mut init = ControllerInit::new(name.to_owned(), DEFAULT_COD);
        let addr = BdAddr::from_str_colon("00:1A:7D:DA:71:12").unwrap();

        let expected_eir = build_eir_data(name, &[0x110B]);

        let c0 = init.start();
        assert_not_forbidden(&c0);
        assert_eq!(c0, HciCommand::Reset);

        // Unrelated event is ignored without advancing.
        assert_eq!(
            init.on_event(&cmd_complete(0x1001, vec![0x00])),
            None
        );

        let c1 = match init.on_event(&cmd_complete(c0.opcode(), vec![0x00])) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected ReadLocalVersion, got {other:?}"),
        };
        assert_not_forbidden(&c1);
        assert_eq!(c1, HciCommand::ReadLocalVersion);

        let c2 = match init.on_event(&cmd_complete(
            c1.opcode(),
            vec![
                0x00, // status
                0x06, // hci_version
                0x34, 0x12, // hci_revision
                0x06, // lmp_version
                0x0A, 0x00, // manufacturer (CSR)
                0xAB, 0x22, // lmp_subversion
            ],
        )) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected ReadBdAddr, got {other:?}"),
        };
        assert_not_forbidden(&c2);
        assert_eq!(c2, HciCommand::ReadBdAddr);

        let mut bd_resp = vec![0x00];
        bd_resp.extend_from_slice(&addr.0);
        let c3 = match init.on_event(&cmd_complete(c2.opcode(), bd_resp)) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected ReadBufferSize, got {other:?}"),
        };
        assert_not_forbidden(&c3);
        assert_eq!(c3, HciCommand::ReadBufferSize);

        let mut buf_resp = vec![0x00];
        buf_resp.extend_from_slice(&679u16.to_le_bytes()); // acl_mtu
        buf_resp.push(48); // sco_mtu
        buf_resp.extend_from_slice(&8u16.to_le_bytes()); // acl_max_pkts
        buf_resp.extend_from_slice(&16u16.to_le_bytes()); // sco_max_pkts
        let c4 = match init.on_event(&cmd_complete(c3.opcode(), buf_resp)) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected SetEventMask, got {other:?}"),
        };
        assert_not_forbidden(&c4);
        assert_eq!(c4, HciCommand::SetEventMask(DEFAULT_EVENT_MASK));

        let c5 = match init.on_event(&cmd_complete(c4.opcode(), vec![0x00])) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected WriteSimplePairingMode, got {other:?}"),
        };
        assert_not_forbidden(&c5);
        assert_eq!(c5, HciCommand::WriteSimplePairingMode(true));

        let c6 = match init.on_event(&cmd_complete(c5.opcode(), vec![0x00])) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected WriteLocalName, got {other:?}"),
        };
        assert_not_forbidden(&c6);
        assert_eq!(c6, HciCommand::WriteLocalName(name.to_owned()));

        let c7 = match init.on_event(&cmd_complete(c6.opcode(), vec![0x00])) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected WriteExtendedInquiryResponse, got {other:?}"),
        };
        assert_not_forbidden(&c7);
        assert_eq!(
            c7,
            HciCommand::WriteExtendedInquiryResponse {
                fec_required: 0,
                data: expected_eir,
            }
        );

        let c8 = match init.on_event(&cmd_complete(c7.opcode(), vec![0x00])) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected WriteClassOfDevice, got {other:?}"),
        };
        assert_not_forbidden(&c8);
        assert_eq!(c8, HciCommand::WriteClassOfDevice(DEFAULT_COD));

        let c9 = match init.on_event(&cmd_complete(c8.opcode(), vec![0x00])) {
            Some(InitStatus::Pending(cmd)) => cmd,
            other => panic!("expected WriteScanEnable, got {other:?}"),
        };
        assert_not_forbidden(&c9);
        assert_eq!(c9, HciCommand::WriteScanEnable(ScanEnable::PageOnly));

        let ready = init.on_event(&cmd_complete(c9.opcode(), vec![0x00]));
        assert_eq!(
            ready,
            Some(InitStatus::Ready(ControllerInfo {
                hci_version: 0x06,
                lmp_version: 0x06,
                manufacturer: 0x000A,
                lmp_subversion: 0x22AB,
                bd_addr: addr,
                acl_mtu: 679,
                acl_max_pkts: 8,
            }))
        );

        // Events after Ready are ignored.
        assert_eq!(init.on_event(&cmd_complete(c9.opcode(), vec![0x00])), None);
    }

    #[test]
    fn controller_init_reports_failure_on_nonzero_status() {
        let mut init = ControllerInit::new("Syahril Mac Receiver".to_owned(), DEFAULT_COD);
        let c0 = init.start();
        assert!(matches!(
            init.on_event(&cmd_complete(c0.opcode(), vec![0x00])),
            Some(InitStatus::Pending(HciCommand::ReadLocalVersion))
        ));
        assert!(matches!(
            init.on_event(&cmd_complete(0x1001, vec![0x00, 6, 0, 0, 6, 10, 0, 1, 0])),
            Some(InitStatus::Pending(HciCommand::ReadBdAddr))
        ));
        assert!(matches!(
            init.on_event(&cmd_complete(0x1009, vec![0x00, 1, 2, 3, 4, 5, 6])),
            Some(InitStatus::Pending(HciCommand::ReadBufferSize))
        ));

        let failed = init.on_event(&cmd_complete(0x1005, vec![0x12]));
        assert_eq!(
            failed,
            Some(InitStatus::Failed {
                step: "ReadBufferSize",
                status: 0x12,
            })
        );

        // Subsequent events after failure are ignored.
        assert_eq!(init.on_event(&cmd_complete(0x1005, vec![0x00])), None);
    }

    #[test]
    fn controller_init_handles_truncated_command_complete_without_panic() {
        let mut init = ControllerInit::new("Test".to_owned(), DEFAULT_COD);
        let c0 = init.start();
        assert_eq!(
            init.on_event(&cmd_complete(c0.opcode(), vec![])),
            Some(InitStatus::Failed {
                step: "Reset",
                status: 0xFF,
            })
        );

        let c0 = init.start();
        let _ = init.on_event(&cmd_complete(c0.opcode(), vec![0x00]));
        assert_eq!(
            init.on_event(&cmd_complete(0x1001, vec![0x00, 0x06])),
            Some(InitStatus::Failed {
                step: "ReadLocalVersion",
                status: 0xFF,
            })
        );
    }

    #[test]
    fn acl_tx_fragments_over_mtu_and_enforces_credits() {
        let h = ConnHandle::new(0xF042);
        let mut tx = AclTxQueue::new(10, 2);
        let pdu: Vec<u8> = (0u8..25).collect();

        tx.enqueue_l2cap_pdu(h, &pdu);
        assert_eq!(tx.credits(), 2);

        let f0 = tx.poll_tx().expect("first fragment");
        let h0 = AclHeader::decode(&f0).unwrap();
        assert_eq!(h0.handle, ConnHandle::new(0x0042));
        assert_eq!(h0.pb, PbFlag::FirstAutoFlushable);
        assert_eq!(h0.bc, 0);
        assert_eq!(h0.length, 10);
        assert_eq!(&f0[4..], &pdu[0..10]);
        assert_eq!(tx.credits(), 1);

        let f1 = tx.poll_tx().expect("second fragment");
        let h1 = AclHeader::decode(&f1).unwrap();
        assert_eq!(h1.handle, ConnHandle::new(0x0042));
        assert_eq!(h1.pb, PbFlag::Continuing);
        assert_eq!(h1.length, 10);
        assert_eq!(&f1[4..], &pdu[10..20]);
        assert_eq!(tx.credits(), 0);

        assert_eq!(tx.poll_tx(), None);

        // Using unmasked raw handle should still match stored normalized handle.
        tx.on_completed_packets(ConnHandle(0xA042), 1);
        assert_eq!(tx.credits(), 1);

        let f2 = tx.poll_tx().expect("third fragment");
        let h2 = AclHeader::decode(&f2).unwrap();
        assert_eq!(h2.handle, ConnHandle::new(0x0042));
        assert_eq!(h2.pb, PbFlag::Continuing);
        assert_eq!(h2.length, 5);
        assert_eq!(&f2[4..], &pdu[20..25]);
        assert_eq!(tx.credits(), 0);
    }

    #[test]
    fn acl_tx_disconnect_clears_queue_and_reclaims_inflight_credits() {
        let ha = ConnHandle::new(0x0042);
        let hb = ConnHandle::new(0x0043);
        let mut tx = AclTxQueue::new(10, 2);

        tx.enqueue_l2cap_pdu(ha, &[1; 15]); // 2 fragments on A
        tx.enqueue_l2cap_pdu(hb, &[2; 5]); // 1 fragment on B

        let first = tx.poll_tx().expect("frag from A");
        assert_eq!(AclHeader::decode(&first).unwrap().handle, ha);
        assert_eq!(tx.credits(), 1);

        tx.on_disconnect(ConnHandle(0xF042));
        assert_eq!(tx.credits(), 2);

        // Remaining fragment belongs to handle B; handle A's queued fragment is gone.
        let next = tx.poll_tx().expect("frag from B");
        assert_eq!(AclHeader::decode(&next).unwrap().handle, hb);
        assert_eq!(tx.credits(), 1);
        assert_eq!(tx.poll_tx(), None);

        // Stale completion for disconnected handle A must not inflate credits.
        tx.on_completed_packets(ha, 5);
        assert_eq!(tx.credits(), 1);
    }

    #[test]
    fn acl_rx_reassembles_split_l2cap_pdu() {
        let h = ConnHandle::new(0x0042);
        let payload: Vec<u8> = (0u8..12).collect();
        let pdu = make_l2cap_basic_pdu(0x0041, &payload);

        let f0 = make_acl_frame(h, PbFlag::FirstAutoFlushable, &pdu[..9]);
        let f1 = make_acl_frame(h, PbFlag::Continuing, &pdu[9..]);

        let mut rx = AclRxReassembler::new();
        assert_eq!(rx.push_acl_frame(&f0), Ok(None));
        assert_eq!(
            rx.push_acl_frame(&f1),
            Ok(Some(L2capPdu {
                handle: h,
                cid: 0x0041,
                payload,
            }))
        );
    }

    #[test]
    fn acl_rx_drops_orphan_continuation_without_panic() {
        let h = ConnHandle::new(0x0042);
        let mut rx = AclRxReassembler::new();

        let orphan = make_acl_frame(h, PbFlag::Continuing, &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(rx.push_acl_frame(&orphan), Ok(None));

        let payload = vec![0x01, 0x02, 0x03];
        let pdu = make_l2cap_basic_pdu(0x0001, &payload);
        let complete = make_acl_frame(h, PbFlag::FirstAutoFlushable, &pdu);
        assert_eq!(
            rx.push_acl_frame(&complete),
            Ok(Some(L2capPdu {
                handle: h,
                cid: 0x0001,
                payload,
            }))
        );
    }

    #[test]
    fn acl_rx_disconnect_clears_partial_buffer() {
        let h = ConnHandle::new(0x0042);
        let payload: Vec<u8> = (0u8..10).collect();
        let pdu = make_l2cap_basic_pdu(0x0040, &payload);

        let mut rx = AclRxReassembler::new();
        let f0 = make_acl_frame(h, PbFlag::FirstAutoFlushable, &pdu[..6]);
        assert_eq!(rx.push_acl_frame(&f0), Ok(None));

        rx.on_disconnect(ConnHandle(0xF042));

        let f1 = make_acl_frame(h, PbFlag::Continuing, &pdu[6..]);
        assert_eq!(rx.push_acl_frame(&f1), Ok(None));
    }

    #[test]
    fn acl_rx_handles_split_l2cap_header_and_overflow() {
        let h = ConnHandle::new(0x0042);
        let payload = vec![0x11, 0x22, 0x33, 0x44];
        let pdu = make_l2cap_basic_pdu(0x0043, &payload);

        let mut rx = AclRxReassembler::new();
        assert_eq!(
            rx.push_acl_frame(&make_acl_frame(h, PbFlag::FirstNonFlushable, &pdu[..2])),
            Ok(None)
        );
        assert_eq!(
            rx.push_acl_frame(&make_acl_frame(h, PbFlag::Continuing, &pdu[2..5])),
            Ok(None)
        );
        assert_eq!(
            rx.push_acl_frame(&make_acl_frame(h, PbFlag::Continuing, &pdu[5..])),
            Ok(Some(L2capPdu {
                handle: h,
                cid: 0x0043,
                payload,
            }))
        );

        // Overflow drops the corrupt buffer and returns LengthMismatch.
        let overflow_hdr = make_l2cap_basic_pdu(0x0043, &[0x01, 0x02]);
        assert_eq!(
            rx.push_acl_frame(&make_acl_frame(h, PbFlag::FirstAutoFlushable, &overflow_hdr[..5])),
            Ok(None)
        );
        assert_eq!(
            rx.push_acl_frame(&make_acl_frame(h, PbFlag::Continuing, &[0xAA, 0xBB])),
            Err(DecodeError::LengthMismatch {
                expected: 6,
                actual: 7,
            })
        );
    }

    #[test]
    fn hci_cmd_queue_enforces_single_command_credit_and_replenishes_on_status_and_complete() {
        let mut q = HciCmdQueue::new();
        assert_eq!(q.credits(), 1);
        assert_eq!(q.pending(), 0);

        let cmd1 = HciCommand::AuthenticationRequested(ConnHandle::new(0x0080));
        let cmd2 = HciCommand::LinkKeyRequestNegativeReply(BdAddr([1, 2, 3, 4, 5, 6]));
        let cmd3 = HciCommand::SetConnectionEncryption {
            handle: ConnHandle::new(0x0080),
            enable: true,
        };

        q.enqueue(cmd1.clone());
        q.enqueue(cmd2.clone());
        assert_eq!(q.pending(), 2);

        assert_eq!(q.poll_tx(), Some(cmd1));
        assert_eq!(q.credits(), 0);
        assert_eq!(q.pending(), 1);
        assert_eq!(q.poll_tx(), None);

        // CommandStatus with 0 credits keeps queue stalled.
        q.on_event(&HciEvent::CommandStatus {
            status: 0x00,
            num_hci_command_packets: 0,
            opcode: 0x0411,
        });
        assert_eq!(q.credits(), 0);
        assert_eq!(q.poll_tx(), None);

        // CommandStatus with 1 credit allows the next queued command out.
        q.on_event(&HciEvent::CommandStatus {
            status: 0x00,
            num_hci_command_packets: 1,
            opcode: 0x0411,
        });
        assert_eq!(q.credits(), 1);
        assert_eq!(q.poll_tx(), Some(cmd2));
        assert_eq!(q.credits(), 0);
        assert_eq!(q.pending(), 0);

        // CommandComplete with 1 credit replenishes the slot.
        q.on_event(&HciEvent::CommandComplete {
            num_hci_command_packets: 1,
            opcode: 0x040C,
            return_params: vec![0x00],
        });
        assert_eq!(q.credits(), 1);
        q.enqueue(cmd3.clone());
        assert_eq!(q.poll_tx(), Some(cmd3));
        assert_eq!(q.credits(), 0);
    }
}
