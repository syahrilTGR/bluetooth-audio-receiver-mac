//! L2CAP Basic Mode codec, signaling, and channel state machine.

pub mod codec;

use std::collections::BTreeMap;

use crate::hci::controller::L2capPdu;
use crate::l2cap::codec::{
    CID_SIGNALING, ConfigOption, ConfigResult, ConnResult, ConnStatus, InfoResult, InfoType,
    RejectReason, SigCommand, decode_sig_commands, encode_sig_command, wrap_basic_pdu,
};
use crate::types::ConnHandle;

/// L2CAP Protocol/Service Multiplexer for SDP.
pub const PSM_SDP: u16 = 0x0001;

/// L2CAP Protocol/Service Multiplexer for AVDTP signaling and media channels.
pub const PSM_AVDTP: u16 = 0x0019;

/// Default L2CAP Basic Mode MTU proposed by this receiver (BT Core Spec Vol 3, Part A, §5.1).
pub const DEFAULT_L2CAP_MTU: u16 = 672;

/// Maximum time to keep a `PSM_AVDTP` connection request pending encryption.
pub const SECURITY_PENDING_TIMEOUT_MS: u64 = 5_000;

/// Minimum allowed L2CAP Basic Mode MTU (BT Core Spec Vol 3, Part A, §5.1).
const MIN_L2CAP_MTU: u16 = 48;

/// First dynamically allocated L2CAP CID (BT Core Spec Vol 3, Part A, §2.1).
const MIN_DYNAMIC_CID: u16 = 0x0040;

/// Continuation bit (C) in Configuration Request/Response `flags`.
const CONFIG_FLAG_CONTINUATION: u16 = 0x0001;

/// Extended Features bitmask: Basic Mode only (no ERTM/streaming/FCS).
const EXTENDED_FEATURES_BASIC_MODE: u32 = 0x0000_0000;

/// Fixed Channels bitmask: bit 1 set (L2CAP Signaling Channel `CID 0x0001`).
const FIXED_CHANNELS_SIGNALING_ONLY: u64 = 0x0000_0000_0000_0002;

/// Events and outbound commands emitted by [`L2capManager`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum L2capAction {
    /// Outbound Basic Mode L2CAP PDU, already framed with [`codec::wrap_basic_pdu`].
    SendPdu { handle: ConnHandle, pdu: Vec<u8> },
    /// Requests the controller layer to authenticate/encrypt the ACL link.
    RequestEncryption { handle: ConnHandle },
    /// Dynamic channel completed dual configuration and is open for data.
    ChannelOpened {
        handle: ConnHandle,
        psm: u16,
        local_cid: u16,
        remote_cid: u16,
        peer_mtu: u16,
    },
    /// Payload received on an open dynamic channel.
    ChannelData {
        handle: ConnHandle,
        psm: u16,
        local_cid: u16,
        peer_mtu: u16,
        payload: Vec<u8>,
    },
    /// Dynamic channel closed due to peer disconnection request or ACL disconnect.
    ChannelClosed {
        handle: ConnHandle,
        psm: u16,
        local_cid: u16,
    },
    /// Diagnostic status message for unexpected or malformed signaling traffic.
    StatusChanged(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelState {
    PendingSecurity { req_id: u8, deadline_ms: u64 },
    Config {
        local_configured: bool,
        remote_configured: bool,
    },
    Open,
}

#[derive(Clone, Debug)]
struct Channel {
    psm: u16,
    local_cid: u16,
    remote_cid: u16,
    peer_mtu: u16,
    state: ChannelState,
}

struct HandleState {
    encrypted: bool,
    next_cid: u16,
    next_sig_id: u8,
    channels: BTreeMap<u16, Channel>,
}

impl HandleState {
    fn new() -> Self {
        Self {
            encrypted: false,
            next_cid: MIN_DYNAMIC_CID,
            next_sig_id: 1,
            channels: BTreeMap::new(),
        }
    }

    fn alloc_cid(&mut self) -> Option<u16> {
        let start = self.next_cid.max(MIN_DYNAMIC_CID);
        let mut cid = start;
        loop {
            if !self.channels.contains_key(&cid) {
                self.next_cid = if cid == u16::MAX {
                    MIN_DYNAMIC_CID
                } else {
                    cid + 1
                };
                return Some(cid);
            }
            cid = if cid == u16::MAX {
                MIN_DYNAMIC_CID
            } else {
                cid + 1
            };
            if cid == start {
                return None;
            }
        }
    }

    fn alloc_sig_id(&mut self) -> u8 {
        let id = self.next_sig_id;
        // Signaling identifier 0x00 is reserved/invalid per BT Core Spec Vol 3, Part A, §4.
        self.next_sig_id = if id == u8::MAX { 1 } else { id + 1 };
        id
    }
}

fn send_sig(handle: ConnHandle, cmd: &SigCommand) -> L2capAction {
    L2capAction::SendPdu {
        handle,
        pdu: wrap_basic_pdu(CID_SIGNALING, &encode_sig_command(cmd)),
    }
}

fn invalid_cid_data(dest_cid: u16, source_cid: u16) -> Vec<u8> {
    let mut data = Vec::with_capacity(4);
    data.extend_from_slice(&dest_cid.to_le_bytes());
    data.extend_from_slice(&source_cid.to_le_bytes());
    data
}

fn push_channel_open_accept(
    handle: ConnHandle,
    state: &mut HandleState,
    req_id: u8,
    local_cid: u16,
    remote_cid: u16,
    actions: &mut Vec<L2capAction>,
) {
    actions.push(send_sig(
        handle,
        &SigCommand::ConnectionResponse {
            id: req_id,
            dest_cid: local_cid,
            source_cid: remote_cid,
            result: ConnResult::Success,
            status: ConnStatus::NoFurtherInfo,
        },
    ));
    let cfg_req_id = state.alloc_sig_id();
    actions.push(send_sig(
        handle,
        &SigCommand::ConfigurationRequest {
            id: cfg_req_id,
            dest_cid: remote_cid,
            flags: 0x0000,
            options: vec![ConfigOption::Mtu(DEFAULT_L2CAP_MTU)],
        },
    ));
}

fn reject_pending_channels(
    handle: ConnHandle,
    state: &mut HandleState,
    cids: &[u16],
    actions: &mut Vec<L2capAction>,
) {
    for cid in cids {
        if let Some(ch) = state.channels.remove(cid) {
            if let ChannelState::PendingSecurity { req_id, .. } = ch.state {
                actions.push(send_sig(
                    handle,
                    &SigCommand::ConnectionResponse {
                        id: req_id,
                        dest_cid: ch.local_cid,
                        source_cid: ch.remote_cid,
                        result: ConnResult::SecurityBlock,
                        status: ConnStatus::NoFurtherInfo,
                    },
                ));
            }
        }
    }
}

fn channel_opened_action(handle: ConnHandle, channel: &Channel) -> L2capAction {
    L2capAction::ChannelOpened {
        handle,
        psm: channel.psm,
        local_cid: channel.local_cid,
        remote_cid: channel.remote_cid,
        peer_mtu: channel.peer_mtu,
    }
}

/// Sans-IO L2CAP Basic Mode signaling state machine with encryption gating on `PSM_AVDTP`.
pub struct L2capManager {
    handles: BTreeMap<u16, HandleState>,
}

impl L2capManager {
    pub fn new() -> Self {
        Self {
            handles: BTreeMap::new(),
        }
    }

    pub fn on_acl_pdu(&mut self, pdu: &L2capPdu, now_ms: u64) -> Vec<L2capAction> {
        let handle = ConnHandle::new(pdu.handle.raw());
        let mut actions = Vec::new();

        if pdu.cid == CID_SIGNALING {
            let cmds = match decode_sig_commands(&pdu.payload) {
                Ok(cmds) => cmds,
                Err(err) => {
                    actions.push(L2capAction::StatusChanged(format!(
                        "malformed L2CAP signaling PDU on handle 0x{:04x}: {err}",
                        handle.raw()
                    )));
                    return actions;
                }
            };
            for cmd in cmds {
                self.handle_sig_command(handle, cmd, now_ms, &mut actions);
            }
            return actions;
        }

        if let Some(channel) = self
            .handles
            .get(&handle.raw())
            .and_then(|state| state.channels.get(&pdu.cid))
        {
            if channel.state == ChannelState::Open {
                actions.push(L2capAction::ChannelData {
                    handle,
                    psm: channel.psm,
                    local_cid: channel.local_cid,
                    peer_mtu: channel.peer_mtu,
                    payload: pdu.payload.clone(),
                });
            }
        }

        actions
    }

    pub fn on_encryption_change(
        &mut self,
        handle: ConnHandle,
        status: u8,
        enabled: bool,
    ) -> Vec<L2capAction> {
        let handle = ConnHandle::new(handle.raw());
        let mut actions = Vec::new();

        if status == 0x00 && enabled {
            let state = self
                .handles
                .entry(handle.raw())
                .or_insert_with(HandleState::new);
            state.encrypted = true;

            let pending: Vec<(u16, u8, u16)> = state
                .channels
                .values()
                .filter_map(|ch| match ch.state {
                    ChannelState::PendingSecurity { req_id, .. } => {
                        Some((ch.local_cid, req_id, ch.remote_cid))
                    }
                    _ => None,
                })
                .collect();

            for (local_cid, req_id, remote_cid) in pending {
                if let Some(ch) = state.channels.get_mut(&local_cid) {
                    ch.state = ChannelState::Config {
                        local_configured: false,
                        remote_configured: false,
                    };
                }
                push_channel_open_accept(handle, state, req_id, local_cid, remote_cid, &mut actions);
            }
            return actions;
        }

        let Some(state) = self.handles.get_mut(&handle.raw()) else {
            return actions;
        };
        state.encrypted = false;

        let pending_cids: Vec<u16> = state
            .channels
            .values()
            .filter_map(|ch| match ch.state {
                ChannelState::PendingSecurity { .. } => Some(ch.local_cid),
                _ => None,
            })
            .collect();
        reject_pending_channels(handle, state, &pending_cids, &mut actions);

        actions
    }

    pub fn on_disconnect(&mut self, handle: ConnHandle) -> Vec<L2capAction> {
        let handle = ConnHandle::new(handle.raw());
        let Some(state) = self.handles.remove(&handle.raw()) else {
            return Vec::new();
        };

        state
            .channels
            .into_values()
            .filter(|ch| ch.state == ChannelState::Open)
            .map(|ch| L2capAction::ChannelClosed {
                handle,
                psm: ch.psm,
                local_cid: ch.local_cid,
            })
            .collect()
    }

    pub fn tick(&mut self, now_ms: u64) -> Vec<L2capAction> {
        let mut actions = Vec::new();

        for (&raw_handle, state) in &mut self.handles {
            let handle = ConnHandle::new(raw_handle);
            let expired: Vec<u16> = state
                .channels
                .values()
                .filter_map(|ch| match ch.state {
                    ChannelState::PendingSecurity { deadline_ms, .. } if now_ms >= deadline_ms => {
                        Some(ch.local_cid)
                    }
                    _ => None,
                })
                .collect();
            reject_pending_channels(handle, state, &expired, &mut actions);
        }

        actions
    }

    pub fn send_channel_data(
        &self,
        handle: ConnHandle,
        local_cid: u16,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let handle = ConnHandle::new(handle.raw());
        let channel = self.handles.get(&handle.raw())?.channels.get(&local_cid)?;
        if channel.state != ChannelState::Open {
            return None;
        }
        Some(wrap_basic_pdu(channel.remote_cid, payload))
    }

    pub fn is_encrypted(&self, handle: ConnHandle) -> bool {
        let handle = ConnHandle::new(handle.raw());
        self.handles
            .get(&handle.raw())
            .is_some_and(|state| state.encrypted)
    }

    fn handle_sig_command(
        &mut self,
        handle: ConnHandle,
        cmd: SigCommand,
        now_ms: u64,
        actions: &mut Vec<L2capAction>,
    ) {
        match cmd {
            SigCommand::InformationRequest { id, info_type } => {
                let (result, data) = match info_type {
                    InfoType::ExtendedFeatures => (
                        InfoResult::Success,
                        EXTENDED_FEATURES_BASIC_MODE.to_le_bytes().to_vec(),
                    ),
                    InfoType::FixedChannels => (
                        InfoResult::Success,
                        FIXED_CHANNELS_SIGNALING_ONLY.to_le_bytes().to_vec(),
                    ),
                    InfoType::ConnectionlessMtu => (InfoResult::NotSupported, Vec::new()),
                };
                actions.push(send_sig(
                    handle,
                    &SigCommand::InformationResponse {
                        id,
                        info_type,
                        result,
                        data,
                    },
                ));
            }
            SigCommand::EchoRequest { id, data } => {
                actions.push(send_sig(handle, &SigCommand::EchoResponse { id, data }));
            }
            SigCommand::Unknown { id, .. } => {
                actions.push(send_sig(
                    handle,
                    &SigCommand::CommandReject {
                        id,
                        reason: RejectReason::CommandNotUnderstood,
                        data: Vec::new(),
                    },
                ));
            }
            SigCommand::ConnectionRequest {
                id,
                psm,
                source_cid,
            } => self.handle_connection_request(handle, id, psm, source_cid, now_ms, actions),
            SigCommand::ConfigurationRequest {
                id,
                dest_cid,
                flags,
                options,
            } => self.handle_configuration_request(handle, id, dest_cid, flags, options, actions),
            SigCommand::ConfigurationResponse {
                source_cid,
                flags,
                result,
                ..
            } => self.handle_configuration_response(handle, source_cid, flags, result, actions),
            SigCommand::DisconnectionRequest {
                id,
                dest_cid,
                source_cid,
            } => self.handle_disconnection_request(handle, id, dest_cid, source_cid, actions),
            SigCommand::CommandReject { id, reason, .. } => {
                actions.push(L2capAction::StatusChanged(format!(
                    "peer rejected L2CAP sig id {id} on handle 0x{:04x}: {reason:?}",
                    handle.raw()
                )));
            }
            SigCommand::ConnectionResponse { .. }
            | SigCommand::DisconnectionResponse { .. }
            | SigCommand::EchoResponse { .. }
            | SigCommand::InformationResponse { .. } => {}
        }
    }

    fn handle_connection_request(
        &mut self,
        handle: ConnHandle,
        id: u8,
        psm: u16,
        source_cid: u16,
        now_ms: u64,
        actions: &mut Vec<L2capAction>,
    ) {
        if psm != PSM_SDP && psm != PSM_AVDTP {
            actions.push(send_sig(
                handle,
                &SigCommand::ConnectionResponse {
                    id,
                    dest_cid: 0,
                    source_cid,
                    result: ConnResult::PsmNotSupported,
                    status: ConnStatus::NoFurtherInfo,
                },
            ));
            return;
        }

        let state = self
            .handles
            .entry(handle.raw())
            .or_insert_with(HandleState::new);
        let Some(local_cid) = state.alloc_cid() else {
            actions.push(send_sig(
                handle,
                &SigCommand::ConnectionResponse {
                    id,
                    dest_cid: 0,
                    source_cid,
                    result: ConnResult::NoResources,
                    status: ConnStatus::NoFurtherInfo,
                },
            ));
            return;
        };

        if psm == PSM_AVDTP && !state.encrypted {
            state.channels.insert(
                local_cid,
                Channel {
                    psm,
                    local_cid,
                    remote_cid: source_cid,
                    peer_mtu: DEFAULT_L2CAP_MTU,
                    state: ChannelState::PendingSecurity {
                        req_id: id,
                        deadline_ms: now_ms.saturating_add(SECURITY_PENDING_TIMEOUT_MS),
                    },
                },
            );
            actions.push(send_sig(
                handle,
                &SigCommand::ConnectionResponse {
                    id,
                    dest_cid: local_cid,
                    source_cid,
                    result: ConnResult::Pending,
                    status: ConnStatus::AuthenticationPending,
                },
            ));
            actions.push(L2capAction::RequestEncryption { handle });
            return;
        }

        state.channels.insert(
            local_cid,
            Channel {
                psm,
                local_cid,
                remote_cid: source_cid,
                peer_mtu: DEFAULT_L2CAP_MTU,
                state: ChannelState::Config {
                    local_configured: false,
                    remote_configured: false,
                },
            },
        );
        push_channel_open_accept(handle, state, id, local_cid, source_cid, actions);
    }

    fn handle_configuration_request(
        &mut self,
        handle: ConnHandle,
        id: u8,
        dest_cid: u16,
        flags: u16,
        options: Vec<ConfigOption>,
        actions: &mut Vec<L2capAction>,
    ) {
        let Some(channel) = self
            .handles
            .get_mut(&handle.raw())
            .and_then(|state| state.channels.get_mut(&dest_cid))
        else {
            actions.push(send_sig(
                handle,
                &SigCommand::CommandReject {
                    id,
                    reason: RejectReason::InvalidCidInRequest,
                    data: invalid_cid_data(dest_cid, 0),
                },
            ));
            return;
        };

        if matches!(channel.state, ChannelState::PendingSecurity { .. }) {
            actions.push(send_sig(
                handle,
                &SigCommand::CommandReject {
                    id,
                    reason: RejectReason::InvalidCidInRequest,
                    data: invalid_cid_data(dest_cid, 0),
                },
            ));
            return;
        }

        let mut unknown_mandatory = Vec::new();
        let mut accepted_mtu = None;
        let mut unacceptable_mtu = false;

        for opt in options {
            match opt {
                ConfigOption::Mtu(mtu) => {
                    if mtu < MIN_L2CAP_MTU {
                        unacceptable_mtu = true;
                    } else {
                        accepted_mtu = Some(mtu);
                    }
                }
                // Accept flush timeout, QoS, and RTFC safely without indexing into raw payloads.
                ConfigOption::FlushTimeout(_)
                | ConfigOption::Qos(_)
                | ConfigOption::RetransmissionFlowControl(_) => {}
                ConfigOption::Unknown { .. } => {
                    if !opt.is_hint() {
                        unknown_mandatory.push(opt);
                    }
                }
            }
        }

        if !unknown_mandatory.is_empty() {
            actions.push(send_sig(
                handle,
                &SigCommand::ConfigurationResponse {
                    id,
                    source_cid: channel.remote_cid,
                    flags: 0x0000,
                    result: ConfigResult::UnknownOptions,
                    options: unknown_mandatory,
                },
            ));
            return;
        }

        if unacceptable_mtu {
            actions.push(send_sig(
                handle,
                &SigCommand::ConfigurationResponse {
                    id,
                    source_cid: channel.remote_cid,
                    flags: 0x0000,
                    result: ConfigResult::UnacceptableParams,
                    options: vec![ConfigOption::Mtu(MIN_L2CAP_MTU)],
                },
            ));
            return;
        }

        let mut resp_options = Vec::new();
        if let Some(mtu) = accepted_mtu {
            channel.peer_mtu = mtu;
            resp_options.push(ConfigOption::Mtu(mtu));
        }

        actions.push(send_sig(
            handle,
            &SigCommand::ConfigurationResponse {
                id,
                source_cid: channel.remote_cid,
                flags: 0x0000,
                result: ConfigResult::Success,
                options: resp_options,
            },
        ));

        if flags & CONFIG_FLAG_CONTINUATION != 0 {
            return;
        }

        if let ChannelState::Config {
            local_configured,
            remote_configured,
        } = &mut channel.state
        {
            *remote_configured = true;
            if *local_configured {
                channel.state = ChannelState::Open;
                actions.push(channel_opened_action(handle, channel));
            }
        }
    }

    fn handle_configuration_response(
        &mut self,
        handle: ConnHandle,
        source_cid: u16,
        flags: u16,
        result: ConfigResult,
        actions: &mut Vec<L2capAction>,
    ) {
        let Some(channel) = self
            .handles
            .get_mut(&handle.raw())
            .and_then(|state| state.channels.get_mut(&source_cid))
        else {
            actions.push(L2capAction::StatusChanged(format!(
                "L2CAP ConfigResponse for unknown CID 0x{source_cid:04x} on handle 0x{:04x}",
                handle.raw()
            )));
            return;
        };

        if flags & CONFIG_FLAG_CONTINUATION != 0 || result == ConfigResult::Pending {
            return;
        }

        if result != ConfigResult::Success {
            actions.push(L2capAction::StatusChanged(format!(
                "L2CAP ConfigResponse rejected for CID 0x{source_cid:04x} on handle 0x{:04x}: {result:?}",
                handle.raw()
            )));
            return;
        }

        if let ChannelState::Config {
            local_configured,
            remote_configured,
        } = &mut channel.state
        {
            *local_configured = true;
            if *remote_configured {
                channel.state = ChannelState::Open;
                actions.push(channel_opened_action(handle, channel));
            }
        }
    }

    fn handle_disconnection_request(
        &mut self,
        handle: ConnHandle,
        id: u8,
        dest_cid: u16,
        source_cid: u16,
        actions: &mut Vec<L2capAction>,
    ) {
        let removed = self
            .handles
            .get_mut(&handle.raw())
            .and_then(|state| state.channels.remove(&dest_cid));

        let Some(channel) = removed else {
            actions.push(send_sig(
                handle,
                &SigCommand::CommandReject {
                    id,
                    reason: RejectReason::InvalidCidInRequest,
                    data: invalid_cid_data(dest_cid, source_cid),
                },
            ));
            return;
        };

        actions.push(send_sig(
            handle,
            &SigCommand::DisconnectionResponse {
                id,
                dest_cid,
                source_cid,
            },
        ));
        actions.push(L2capAction::ChannelClosed {
            handle,
            psm: channel.psm,
            local_cid: channel.local_cid,
        });
    }
}

impl Default for L2capManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::l2cap::codec::{
        CID_SIGNALING, ConfigOption, ConfigResult, ConnResult, ConnStatus, InfoResult, InfoType,
        RejectReason, SigCommand, decode_sig_commands, encode_sig_command, wrap_basic_pdu,
    };

    fn sig_pdu(handle: ConnHandle, cmd: SigCommand) -> L2capPdu {
        L2capPdu {
            handle,
            cid: CID_SIGNALING,
            payload: encode_sig_command(&cmd),
        }
    }

    fn decode_sent_sig(actions: &[L2capAction], handle: ConnHandle) -> Vec<SigCommand> {
        let mut cmds = Vec::new();
        for action in actions {
            if let L2capAction::SendPdu { handle: h, pdu } = action {
                assert_eq!(*h, ConnHandle::new(handle.raw()));
                assert!(pdu.len() >= 4, "L2CAP PDU missing 4-byte Basic Mode header");
                let len = u16::from_le_bytes([pdu[0], pdu[1]]) as usize;
                let cid = u16::from_le_bytes([pdu[2], pdu[3]]);
                assert_eq!(cid, CID_SIGNALING);
                assert_eq!(pdu.len() - 4, len);
                cmds.extend(decode_sig_commands(&pdu[4..]).expect("valid outbound sig PDU"));
            }
        }
        cmds
    }

    fn open_channel(
        mgr: &mut L2capManager,
        handle: ConnHandle,
        psm: u16,
        remote_cid: u16,
        peer_mtu: u16,
        now_ms: u64,
    ) -> u16 {
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                handle,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm,
                    source_cid: remote_cid,
                },
            ),
            now_ms,
        );
        let cmds = decode_sent_sig(&actions, handle);
        let local_cid = match &cmds[0] {
            SigCommand::ConnectionResponse {
                dest_cid,
                result: ConnResult::Success,
                ..
            } => *dest_cid,
            other => panic!("expected ConnectionResponse(Success), got {other:?}"),
        };
        let cfg_req_id = match &cmds[1] {
            SigCommand::ConfigurationRequest { id, .. } => *id,
            other => panic!("expected ConfigurationRequest, got {other:?}"),
        };

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                handle,
                SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![ConfigOption::Mtu(peer_mtu)],
                },
            ),
            now_ms,
        );
        let cmds = decode_sent_sig(&actions, handle);
        assert!(matches!(
            cmds.as_slice(),
            [SigCommand::ConfigurationResponse {
                result: ConfigResult::Success,
                ..
            }]
        ));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, L2capAction::ChannelOpened { .. }))
        );

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                handle,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Success,
                    options: vec![],
                },
            ),
            now_ms,
        );
        assert!(actions.contains(&L2capAction::ChannelOpened {
            handle: ConnHandle::new(handle.raw()),
            psm,
            local_cid,
            remote_cid,
            peer_mtu,
        }));
        local_cid
    }

    #[test]
    fn information_request_replies_basic_mode_and_fixed_channels() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::InformationRequest {
                    id: 1,
                    info_type: InfoType::ExtendedFeatures,
                },
            ),
            0,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::InformationResponse {
                id: 1,
                info_type: InfoType::ExtendedFeatures,
                result: InfoResult::Success,
                data: vec![0, 0, 0, 0],
            }]
        );

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::InformationRequest {
                    id: 2,
                    info_type: InfoType::FixedChannels,
                },
            ),
            0,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::InformationResponse {
                id: 2,
                info_type: InfoType::FixedChannels,
                result: InfoResult::Success,
                data: 0x0000_0000_0000_0002u64.to_le_bytes().to_vec(),
            }]
        );

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::InformationRequest {
                    id: 3,
                    info_type: InfoType::ConnectionlessMtu,
                },
            ),
            0,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::InformationResponse {
                id: 3,
                info_type: InfoType::ConnectionlessMtu,
                result: InfoResult::NotSupported,
                data: vec![],
            }]
        );
    }

    #[test]
    fn unknown_signaling_command_sends_command_reject_and_echo_replies() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::Unknown {
                    code: 0x7F,
                    id: 9,
                    data: vec![0xAA, 0xBB],
                },
            ),
            0,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::CommandReject {
                id: 9,
                reason: RejectReason::CommandNotUnderstood,
                data: vec![],
            }]
        );

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::EchoRequest {
                    id: 10,
                    data: vec![1, 2, 3],
                },
            ),
            0,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::EchoResponse {
                id: 10,
                data: vec![1, 2, 3],
            }]
        );
    }

    #[test]
    fn sdp_connection_allowed_unencrypted_and_completes_dual_config() {
        let mut mgr = L2capManager::new();
        // Use unmasked handle bits to verify normalization.
        let raw_h = ConnHandle(0xF042);
        let h = ConnHandle::new(0x0042);
        assert!(!mgr.is_encrypted(raw_h));

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                raw_h,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x0050,
                },
            ),
            100,
        );
        let cmds = decode_sent_sig(&actions, h);
        assert_eq!(cmds.len(), 2);
        let local_cid = match &cmds[0] {
            SigCommand::ConnectionResponse {
                id: 1,
                dest_cid,
                source_cid: 0x0050,
                result: ConnResult::Success,
                status: ConnStatus::NoFurtherInfo,
            } => {
                assert!(*dest_cid >= 0x0040);
                *dest_cid
            }
            other => panic!("expected ConnectionResponse(Success), got {other:?}"),
        };
        let cfg_req_id = match &cmds[1] {
            SigCommand::ConfigurationRequest {
                id,
                dest_cid: 0x0050,
                flags: 0x0000,
                options,
            } => {
                assert_eq!(options, &[ConfigOption::Mtu(DEFAULT_L2CAP_MTU)]);
                *id
            }
            other => panic!("expected ConfigurationRequest(Mtu(672)), got {other:?}"),
        };

        // Peer sends ConfigRequest(Mtu(1000))
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                raw_h,
                SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![ConfigOption::Mtu(1000)],
                },
            ),
            110,
        );
        assert!(matches!(
            decode_sent_sig(&actions, h).as_slice(),
            [SigCommand::ConfigurationResponse {
                id: 2,
                source_cid: 0x0050,
                flags: 0x0000,
                result: ConfigResult::Success,
                ..
            }]
        ));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, L2capAction::ChannelOpened { .. }))
        );
        assert_eq!(mgr.send_channel_data(raw_h, local_cid, &[1, 2]), None);

        // Peer acknowledges our ConfigRequest
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                raw_h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Success,
                    options: vec![],
                },
            ),
            120,
        );
        assert_eq!(
            actions,
            vec![L2capAction::ChannelOpened {
                handle: h,
                psm: PSM_SDP,
                local_cid,
                remote_cid: 0x0050,
                peer_mtu: 1000,
            }]
        );

        // Inbound data routes to ChannelData
        let actions = mgr.on_acl_pdu(
            &L2capPdu {
                handle: raw_h,
                cid: local_cid,
                payload: vec![0xDE, 0xAD],
            },
            130,
        );
        assert_eq!(
            actions,
            vec![L2capAction::ChannelData {
                handle: h,
                psm: PSM_SDP,
                local_cid,
                peer_mtu: 1000,
                payload: vec![0xDE, 0xAD],
            }]
        );

        // Outbound data wraps to peer's remote_cid
        assert_eq!(
            mgr.send_channel_data(raw_h, local_cid, &[0xBE, 0xEF]),
            Some(wrap_basic_pdu(0x0050, &[0xBE, 0xEF]))
        );
    }

    #[test]
    fn unsupported_psm_rejected_immediately() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 5,
                    psm: 0x0017,
                    source_cid: 0x0044,
                },
            ),
            0,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::ConnectionResponse {
                id: 5,
                dest_cid: 0,
                source_cid: 0x0044,
                result: ConnResult::PsmNotSupported,
                status: ConnStatus::NoFurtherInfo,
            }]
        );
    }

    #[test]
    fn config_ignores_hint_option_and_rejects_unknown_mandatory_option() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x0060,
                },
            ),
            0,
        );
        let cmds = decode_sent_sig(&actions, h);
        let local_cid = match &cmds[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse, got {other:?}"),
        };
        let cfg_req_id = match &cmds[1] {
            SigCommand::ConfigurationRequest { id, .. } => *id,
            other => panic!("expected ConfigurationRequest, got {other:?}"),
        };

        // Mandatory unknown option 0x05 must be rejected with UnknownOptions.
        let mandatory_unknown = ConfigOption::Unknown {
            opt_type: 0x05,
            data: vec![0x42],
        };
        let hint_unknown = ConfigOption::Unknown {
            opt_type: 0x85,
            data: vec![0x99],
        };
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![hint_unknown.clone(), mandatory_unknown.clone()],
                },
            ),
            10,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::ConfigurationResponse {
                id: 2,
                source_cid: 0x0060,
                flags: 0x0000,
                result: ConfigResult::UnknownOptions,
                options: vec![mandatory_unknown],
            }]
        );

        // Even if peer confirms our ConfigRequest, channel is NOT open yet.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Success,
                    options: vec![],
                },
            ),
            15,
        );
        assert!(actions.is_empty());

        // Hint-only unknown option 0x85 is ignored and accepted with Success -> channel opens!
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationRequest {
                    id: 3,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![hint_unknown],
                },
            ),
            20,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::ConfigurationResponse {
                id: 3,
                source_cid: 0x0060,
                flags: 0x0000,
                result: ConfigResult::Success,
                options: vec![],
            }]
        );
        assert!(actions.contains(&L2capAction::ChannelOpened {
            handle: h,
            psm: PSM_SDP,
            local_cid,
            remote_cid: 0x0060,
            peer_mtu: DEFAULT_L2CAP_MTU,
        }));
    }

    #[test]
    fn config_rejects_mtu_below_minimum_with_unacceptable_params() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x0061,
                },
            ),
            0,
        );
        let local_cid = match &decode_sent_sig(&actions, h)[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse, got {other:?}"),
        };

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![ConfigOption::Mtu(32)],
                },
            ),
            10,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::ConfigurationResponse {
                id: 2,
                source_cid: 0x0061,
                flags: 0x0000,
                result: ConfigResult::UnacceptableParams,
                options: vec![ConfigOption::Mtu(48)],
            }]
        );
    }

    #[test]
    fn avdtp_unencrypted_replies_pending_then_opens_on_encryption_change() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 7,
                    psm: PSM_AVDTP,
                    source_cid: 0x0070,
                },
            ),
            1_000,
        );
        let cmds = decode_sent_sig(&actions, h);
        let local_cid = match &cmds[0] {
            SigCommand::ConnectionResponse {
                id: 7,
                dest_cid,
                source_cid: 0x0070,
                result: ConnResult::Pending,
                status: ConnStatus::AuthenticationPending,
            } => {
                assert!(*dest_cid >= 0x0040);
                *dest_cid
            }
            other => panic!("expected ConnectionResponse(Pending), got {other:?}"),
        };
        assert!(actions.contains(&L2capAction::RequestEncryption { handle: h }));

        // Encryption succeeds -> finalize pending channel.
        let actions = mgr.on_encryption_change(h, 0x00, true);
        assert!(mgr.is_encrypted(h));
        let cmds = decode_sent_sig(&actions, h);
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            cmds[0],
            SigCommand::ConnectionResponse {
                id: 7,
                dest_cid: local_cid,
                source_cid: 0x0070,
                result: ConnResult::Success,
                status: ConnStatus::NoFurtherInfo,
            }
        );
        assert!(matches!(
            &cmds[1],
            SigCommand::ConfigurationRequest {
                dest_cid: 0x0070,
                flags: 0x0000,
                options,
                ..
            } if options == &[ConfigOption::Mtu(DEFAULT_L2CAP_MTU)]
        ));
    }

    #[test]
    fn avdtp_pending_security_times_out_after_5s_and_rejects() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);
        let start = 10_000;

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 3,
                    psm: PSM_AVDTP,
                    source_cid: 0x0071,
                },
            ),
            start,
        );
        let local_cid = match &decode_sent_sig(&actions, h)[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse(Pending), got {other:?}"),
        };

        assert!(mgr.tick(start + SECURITY_PENDING_TIMEOUT_MS - 1).is_empty());

        let actions = mgr.tick(start + SECURITY_PENDING_TIMEOUT_MS);
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::ConnectionResponse {
                id: 3,
                dest_cid: local_cid,
                source_cid: 0x0071,
                result: ConnResult::SecurityBlock,
                status: ConnStatus::NoFurtherInfo,
            }]
        );

        // Second tick does nothing because channel was removed.
        assert!(mgr.tick(start + SECURITY_PENDING_TIMEOUT_MS + 1_000).is_empty());
    }

    #[test]
    fn avdtp_pending_security_rejects_on_encryption_disabled() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 4,
                    psm: PSM_AVDTP,
                    source_cid: 0x0072,
                },
            ),
            500,
        );
        let local_cid = match &decode_sent_sig(&actions, h)[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse(Pending), got {other:?}"),
        };

        let actions = mgr.on_encryption_change(h, 0x00, false);
        assert!(!mgr.is_encrypted(h));
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::ConnectionResponse {
                id: 4,
                dest_cid: local_cid,
                source_cid: 0x0072,
                result: ConnResult::SecurityBlock,
                status: ConnStatus::NoFurtherInfo,
            }]
        );
        assert!(mgr.tick(500 + SECURITY_PENDING_TIMEOUT_MS + 1).is_empty());
    }

    #[test]
    fn disconnect_clears_channels_including_pending_security() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let sdp_cid = open_channel(&mut mgr, h, PSM_SDP, 0x0080, 672, 100);
        let _ = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 9,
                    psm: PSM_AVDTP,
                    source_cid: 0x0081,
                },
            ),
            200,
        );

        let actions = mgr.on_disconnect(h);
        assert_eq!(
            actions,
            vec![L2capAction::ChannelClosed {
                handle: h,
                psm: PSM_SDP,
                local_cid: sdp_cid,
            }]
        );
        assert_eq!(mgr.send_channel_data(h, sdp_cid, &[1]), None);
        assert!(mgr.tick(200 + SECURITY_PENDING_TIMEOUT_MS + 100).is_empty());
    }

    #[test]
    fn config_continuation_flag_defers_acceptance_until_final_chunk() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x0090,
                },
            ),
            0,
        );
        let cmds = decode_sent_sig(&actions, h);
        let local_cid = match &cmds[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse, got {other:?}"),
        };
        let cfg_req_id = match &cmds[1] {
            SigCommand::ConfigurationRequest { id, .. } => *id,
            other => panic!("expected ConfigurationRequest, got {other:?}"),
        };

        // Confirm our ConfigRequest first so local_configured = true.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Success,
                    options: vec![],
                },
            ),
            10,
        );
        assert!(actions.is_empty());

        // Peer sends ConfigRequest chunk with continuation flag C=1.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0x0001,
                    options: vec![ConfigOption::Mtu(800)],
                },
            ),
            20,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::ConfigurationResponse {
                id: 2,
                source_cid: 0x0090,
                flags: 0x0000,
                result: ConfigResult::Success,
                options: vec![ConfigOption::Mtu(800)],
            }]
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, L2capAction::ChannelOpened { .. })),
            "continuation chunk must not finalize remote_configured"
        );

        // Final chunk with flags = 0x0000 opens channel with peer_mtu = 800.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationRequest {
                    id: 3,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![],
                },
            ),
            30,
        );
        assert!(actions.contains(&L2capAction::ChannelOpened {
            handle: h,
            psm: PSM_SDP,
            local_cid,
            remote_cid: 0x0090,
            peer_mtu: 800,
        }));
    }

    #[test]
    fn disconnection_request_sends_response_and_closes_channel() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let local_cid = open_channel(&mut mgr, h, PSM_SDP, 0x00A0, 672, 0);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::DisconnectionRequest {
                    id: 11,
                    dest_cid: local_cid,
                    source_cid: 0x00A0,
                },
            ),
            50,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::DisconnectionResponse {
                id: 11,
                dest_cid: local_cid,
                source_cid: 0x00A0,
            }]
        );
        assert!(actions.contains(&L2capAction::ChannelClosed {
            handle: h,
            psm: PSM_SDP,
            local_cid,
        }));
        assert_eq!(mgr.send_channel_data(h, local_cid, &[1]), None);
    }

    #[test]
    fn malformed_signaling_pdu_emits_status_changed_without_panic() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &L2capPdu {
                handle: h,
                cid: CID_SIGNALING,
                payload: vec![0x0A, 0x01],
            },
            0,
        );
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], L2capAction::StatusChanged(_)));
    }
}
