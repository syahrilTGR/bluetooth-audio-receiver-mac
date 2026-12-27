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

/// Maximum number of MTU renegotiation retries after `UnacceptableParams`.
const MAX_CONFIG_RETRIES: u8 = 1;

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
    /// Outbound channel open request was rejected by the peer.
    ChannelOpenFailed {
        handle: ConnHandle,
        psm: u16,
        local_cid: u16,
        result: ConnResult,
    },
    /// Diagnostic status message for unexpected or malformed signaling traffic.
    StatusChanged(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelState {
    PendingSecurity { req_id: u8, deadline_ms: u64 },
    WaitConnectRsp { req_id: u8 },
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
    local_config_id: Option<u8>,
    config_retries: u8,
    outbound: bool,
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
) -> u8 {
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
    cfg_req_id
}

fn disconnect_channel(
    handle: ConnHandle,
    state: &mut HandleState,
    ch: Channel,
    fail_result: ConnResult,
    actions: &mut Vec<L2capAction>,
) {
    if ch.remote_cid != 0 {
        let disc_id = state.alloc_sig_id();
        actions.push(send_sig(
            handle,
            &SigCommand::DisconnectionRequest {
                id: disc_id,
                dest_cid: ch.remote_cid,
                source_cid: ch.local_cid,
            },
        ));
    }
    if ch.state == ChannelState::Open {
        actions.push(L2capAction::ChannelClosed {
            handle,
            psm: ch.psm,
            local_cid: ch.local_cid,
        });
    } else if ch.outbound {
        actions.push(L2capAction::ChannelOpenFailed {
            handle,
            psm: ch.psm,
            local_cid: ch.local_cid,
            result: fail_result,
        });
    }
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
                let cfg_req_id =
                    push_channel_open_accept(handle, state, req_id, local_cid, remote_cid, &mut actions);
                if let Some(ch) = state.channels.get_mut(&local_cid) {
                    ch.local_config_id = Some(cfg_req_id);
                    ch.state = ChannelState::Config {
                        local_configured: false,
                        remote_configured: false,
                    };
                }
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

        let avdtp_cids: Vec<u16> = state
            .channels
            .values()
            .filter_map(|ch| {
                if ch.psm == PSM_AVDTP
                    && matches!(
                        ch.state,
                        ChannelState::WaitConnectRsp { .. }
                            | ChannelState::Config { .. }
                            | ChannelState::Open
                    )
                {
                    Some(ch.local_cid)
                } else {
                    None
                }
            })
            .collect();
        for cid in avdtp_cids {
            if let Some(ch) = state.channels.remove(&cid) {
                disconnect_channel(handle, state, ch, ConnResult::SecurityBlock, &mut actions);
            }
        }

        actions
    }

    pub fn open_channel(&mut self, handle: ConnHandle, psm: u16) -> Vec<L2capAction> {
        let handle = ConnHandle::new(handle.raw());
        if psm == PSM_AVDTP && !self.is_encrypted(handle) {
            return vec![L2capAction::RequestEncryption { handle }];
        }

        let state = self
            .handles
            .entry(handle.raw())
            .or_insert_with(HandleState::new);
        let Some(local_cid) = state.alloc_cid() else {
            return vec![L2capAction::StatusChanged(format!(
                "no L2CAP CIDs available for outbound PSM 0x{psm:04x} on handle 0x{:04x}",
                handle.raw()
            ))];
        };
        let req_id = state.alloc_sig_id();
        state.channels.insert(
            local_cid,
            Channel {
                psm,
                local_cid,
                remote_cid: 0,
                peer_mtu: DEFAULT_L2CAP_MTU,
                local_config_id: None,
                config_retries: 0,
                outbound: true,
                state: ChannelState::WaitConnectRsp { req_id },
            },
        );
        vec![send_sig(
            handle,
            &SigCommand::ConnectionRequest {
                id: req_id,
                psm,
                source_cid: local_cid,
            },
        )]
    }

    pub fn close_channel(&mut self, handle: ConnHandle, local_cid: u16) -> Vec<L2capAction> {
        let handle = ConnHandle::new(handle.raw());
        let mut actions = Vec::new();
        let Some(state) = self.handles.get_mut(&handle.raw()) else {
            return actions;
        };
        if let Some(ch) = state.channels.remove(&local_cid) {
            disconnect_channel(handle, state, ch, ConnResult::NoResources, &mut actions);
        }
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
            SigCommand::ConnectionResponse {
                id,
                dest_cid,
                source_cid,
                result,
                ..
            } => self.handle_connection_response(handle, id, dest_cid, source_cid, result, actions),
            SigCommand::ConfigurationRequest {
                id,
                dest_cid,
                flags,
                options,
            } => self.handle_configuration_request(handle, id, dest_cid, flags, options, actions),
            SigCommand::ConfigurationResponse {
                id,
                source_cid,
                flags,
                result,
                options,
            } => self.handle_configuration_response(
                handle,
                id,
                source_cid,
                flags,
                result,
                options,
                actions,
            ),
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
            SigCommand::DisconnectionResponse { .. }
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
                    local_config_id: None,
                    config_retries: 0,
                    outbound: false,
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

        let cfg_req_id =
            push_channel_open_accept(handle, state, id, local_cid, source_cid, actions);
        state.channels.insert(
            local_cid,
            Channel {
                psm,
                local_cid,
                remote_cid: source_cid,
                peer_mtu: DEFAULT_L2CAP_MTU,
                local_config_id: Some(cfg_req_id),
                config_retries: 0,
                outbound: false,
                state: ChannelState::Config {
                    local_configured: false,
                    remote_configured: false,
                },
            },
        );
    }

    fn handle_connection_response(
        &mut self,
        handle: ConnHandle,
        id: u8,
        dest_cid: u16,
        source_cid: u16,
        result: ConnResult,
        actions: &mut Vec<L2capAction>,
    ) {
        let Some(state) = self.handles.get_mut(&handle.raw()) else {
            return;
        };
        let matches_pending = state
            .channels
            .get(&source_cid)
            .is_some_and(|ch| matches!(ch.state, ChannelState::WaitConnectRsp { req_id } if req_id == id));
        if !matches_pending {
            return;
        }

        match result {
            ConnResult::Pending => {
                if dest_cid != 0 {
                    if let Some(ch) = state.channels.get_mut(&source_cid) {
                        ch.remote_cid = dest_cid;
                    }
                }
            }
            ConnResult::Success => {
                if dest_cid == 0 {
                    if let Some(ch) = state.channels.remove(&source_cid) {
                        actions.push(L2capAction::StatusChanged(format!(
                            "L2CAP ConnectionResponse(Success) had null dest_cid for local CID 0x{source_cid:04x} on handle 0x{:04x}",
                            handle.raw()
                        )));
                        actions.push(L2capAction::ChannelOpenFailed {
                            handle,
                            psm: ch.psm,
                            local_cid: ch.local_cid,
                            result: ConnResult::NoResources,
                        });
                    }
                    return;
                }
                let cfg_req_id = state.alloc_sig_id();
                if let Some(ch) = state.channels.get_mut(&source_cid) {
                    ch.remote_cid = dest_cid;
                    ch.local_config_id = Some(cfg_req_id);
                    ch.state = ChannelState::Config {
                        local_configured: false,
                        remote_configured: false,
                    };
                }
                actions.push(send_sig(
                    handle,
                    &SigCommand::ConfigurationRequest {
                        id: cfg_req_id,
                        dest_cid,
                        flags: 0x0000,
                        options: vec![ConfigOption::Mtu(DEFAULT_L2CAP_MTU)],
                    },
                ));
            }
            failure => {
                if let Some(ch) = state.channels.remove(&source_cid) {
                    actions.push(L2capAction::ChannelOpenFailed {
                        handle,
                        psm: ch.psm,
                        local_cid: ch.local_cid,
                        result: failure,
                    });
                }
            }
        }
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

        if matches!(
            channel.state,
            ChannelState::PendingSecurity { .. } | ChannelState::WaitConnectRsp { .. }
        ) {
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

    #[allow(clippy::too_many_arguments)]
    fn handle_configuration_response(
        &mut self,
        handle: ConnHandle,
        id: u8,
        source_cid: u16,
        flags: u16,
        result: ConfigResult,
        options: Vec<ConfigOption>,
        actions: &mut Vec<L2capAction>,
    ) {
        let Some(state) = self.handles.get_mut(&handle.raw()) else {
            actions.push(L2capAction::StatusChanged(format!(
                "L2CAP ConfigResponse for unknown CID 0x{source_cid:04x} on handle 0x{:04x}",
                handle.raw()
            )));
            return;
        };

        let Some(channel) = state.channels.get(&source_cid) else {
            actions.push(L2capAction::StatusChanged(format!(
                "L2CAP ConfigResponse for unknown CID 0x{source_cid:04x} on handle 0x{:04x}",
                handle.raw()
            )));
            return;
        };

        if channel.local_config_id != Some(id)
            || !matches!(
                channel.state,
                ChannelState::Config {
                    local_configured: false,
                    ..
                }
            )
        {
            return;
        }

        if flags & CONFIG_FLAG_CONTINUATION != 0 || result == ConfigResult::Pending {
            return;
        }

        if result == ConfigResult::UnacceptableParams {
            let suggested_mtu = options.iter().find_map(|opt| match opt {
                ConfigOption::Mtu(mtu) if (MIN_L2CAP_MTU..=DEFAULT_L2CAP_MTU).contains(mtu) => {
                    Some(*mtu)
                }
                _ => None,
            });
            if let Some(mtu) = suggested_mtu {
                if channel.config_retries < MAX_CONFIG_RETRIES {
                    let remote_cid = channel.remote_cid;
                    let retry_id = state.alloc_sig_id();
                    if let Some(ch) = state.channels.get_mut(&source_cid) {
                        ch.config_retries += 1;
                        ch.local_config_id = Some(retry_id);
                    }
                    actions.push(send_sig(
                        handle,
                        &SigCommand::ConfigurationRequest {
                            id: retry_id,
                            dest_cid: remote_cid,
                            flags: 0x0000,
                            options: vec![ConfigOption::Mtu(mtu)],
                        },
                    ));
                    return;
                }
            }
            actions.push(L2capAction::StatusChanged(format!(
                "L2CAP ConfigResponse unacceptable for CID 0x{source_cid:04x} on handle 0x{:04x}",
                handle.raw()
            )));
            if let Some(ch) = state.channels.remove(&source_cid) {
                disconnect_channel(handle, state, ch, ConnResult::NoResources, actions);
            }
            return;
        }

        if result != ConfigResult::Success {
            actions.push(L2capAction::StatusChanged(format!(
                "L2CAP ConfigResponse rejected for CID 0x{source_cid:04x} on handle 0x{:04x}: {result:?}",
                handle.raw()
            )));
            if let Some(ch) = state.channels.remove(&source_cid) {
                disconnect_channel(handle, state, ch, ConnResult::NoResources, actions);
            }
            return;
        }

        if let Some(channel) = state.channels.get_mut(&source_cid) {
            channel.local_config_id = None;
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
    }

    fn handle_disconnection_request(
        &mut self,
        handle: ConnHandle,
        id: u8,
        dest_cid: u16,
        source_cid: u16,
        actions: &mut Vec<L2capAction>,
    ) {
        let matches_channel = self
            .handles
            .get(&handle.raw())
            .and_then(|state| state.channels.get(&dest_cid))
            .is_some_and(|ch| ch.remote_cid != 0 && ch.remote_cid == source_cid);

        if !matches_channel {
            actions.push(send_sig(
                handle,
                &SigCommand::CommandReject {
                    id,
                    reason: RejectReason::InvalidCidInRequest,
                    data: invalid_cid_data(dest_cid, source_cid),
                },
            ));
            return;
        }

        let Some(channel) = self
            .handles
            .get_mut(&handle.raw())
            .and_then(|state| state.channels.remove(&dest_cid))
        else {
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
        if channel.state == ChannelState::Open {
            actions.push(L2capAction::ChannelClosed {
                handle,
                psm: channel.psm,
                local_cid: channel.local_cid,
            });
        }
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

    #[test]
    fn encryption_loss_closes_open_and_configuring_avdtp_channels() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);
        let _ = mgr.on_encryption_change(h, 0x00, true);

        let avdtp_open = open_channel(&mut mgr, h, PSM_AVDTP, 0x00B0, 672, 100);
        let sdp_open = open_channel(&mut mgr, h, PSM_SDP, 0x00B2, 672, 110);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 20,
                    psm: PSM_AVDTP,
                    source_cid: 0x00B1,
                },
            ),
            120,
        );
        let avdtp_cfg = match &decode_sent_sig(&actions, h)[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse, got {other:?}"),
        };

        // Also start an outbound AVDTP channel still in WaitConnectRsp (remote_cid == 0).
        let actions = mgr.open_channel(h, PSM_AVDTP);
        let avdtp_wait = match &decode_sent_sig(&actions, h)[0] {
            SigCommand::ConnectionRequest { source_cid, .. } => *source_cid,
            other => panic!("expected ConnectionRequest, got {other:?}"),
        };

        let actions = mgr.on_encryption_change(h, 0x00, false);
        assert!(!mgr.is_encrypted(h));

        let sent = decode_sent_sig(&actions, h);
        let disc_targets: Vec<(u16, u16)> = sent
            .iter()
            .filter_map(|cmd| match cmd {
                SigCommand::DisconnectionRequest {
                    dest_cid,
                    source_cid,
                    ..
                } => Some((*dest_cid, *source_cid)),
                _ => None,
            })
            .collect();
        assert_eq!(disc_targets.len(), 2);
        assert!(disc_targets.contains(&(0x00B0, avdtp_open)));
        assert!(disc_targets.contains(&(0x00B1, avdtp_cfg)));
        assert!(!disc_targets.iter().any(|(_, local)| *local == avdtp_wait));

        let closed: Vec<(u16, u16)> = actions
            .iter()
            .filter_map(|a| match a {
                L2capAction::ChannelClosed {
                    handle,
                    psm,
                    local_cid,
                } => {
                    assert_eq!(*handle, h);
                    Some((*psm, *local_cid))
                }
                _ => None,
            })
            .collect();
        assert_eq!(closed, vec![(PSM_AVDTP, avdtp_open)]);

        assert_eq!(mgr.send_channel_data(h, avdtp_open, &[1]), None);
        assert_eq!(mgr.send_channel_data(h, avdtp_cfg, &[1]), None);
        assert_eq!(mgr.send_channel_data(h, avdtp_wait, &[1]), None);
        assert_eq!(
            mgr.send_channel_data(h, sdp_open, &[0xAA]),
            Some(wrap_basic_pdu(0x00B2, &[0xAA]))
        );
    }

    #[test]
    fn disconnection_request_validates_source_cid_and_only_emits_closed_for_open() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let open_cid = open_channel(&mut mgr, h, PSM_SDP, 0x00C0, 672, 100);
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x00C1,
                },
            ),
            110,
        );
        let cfg_cid = match &decode_sent_sig(&actions, h)[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse, got {other:?}"),
        };

        // Mismatched source_cid must be rejected without removing channel.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::DisconnectionRequest {
                    id: 2,
                    dest_cid: open_cid,
                    source_cid: 0x00FF,
                },
            ),
            120,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::CommandReject {
                id: 2,
                reason: RejectReason::InvalidCidInRequest,
                data: invalid_cid_data(open_cid, 0x00FF),
            }]
        );
        assert!(mgr.send_channel_data(h, open_cid, &[1]).is_some());

        // Valid DisconnectionRequest on Config channel removes it without ChannelClosed.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::DisconnectionRequest {
                    id: 3,
                    dest_cid: cfg_cid,
                    source_cid: 0x00C1,
                },
            ),
            130,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::DisconnectionResponse {
                id: 3,
                dest_cid: cfg_cid,
                source_cid: 0x00C1,
            }]
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, L2capAction::ChannelClosed { .. }))
        );

        // Second DisconnectionRequest to removed Config channel gets CommandReject.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::DisconnectionRequest {
                    id: 4,
                    dest_cid: cfg_cid,
                    source_cid: 0x00C1,
                },
            ),
            140,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::CommandReject {
                id: 4,
                reason: RejectReason::InvalidCidInRequest,
                data: invalid_cid_data(cfg_cid, 0x00C1),
            }]
        );

        // Valid DisconnectionRequest on Open channel sends response and emits ChannelClosed.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::DisconnectionRequest {
                    id: 5,
                    dest_cid: open_cid,
                    source_cid: 0x00C0,
                },
            ),
            150,
        );
        assert_eq!(
            decode_sent_sig(&actions, h),
            vec![SigCommand::DisconnectionResponse {
                id: 5,
                dest_cid: open_cid,
                source_cid: 0x00C0,
            }]
        );
        assert!(actions.contains(&L2capAction::ChannelClosed {
            handle: h,
            psm: PSM_SDP,
            local_cid: open_cid,
        }));
    }

    #[test]
    fn config_response_ignores_mismatched_id_and_renegotiates_mtu_once() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x00D0,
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

        // Peer completes remote -> local config first.
        let _ = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![ConfigOption::Mtu(672)],
                },
            ),
            10,
        );

        // Mismatched ConfigurationResponse id must be ignored.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id.wrapping_add(1),
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Success,
                    options: vec![],
                },
            ),
            20,
        );
        assert!(actions.is_empty());
        assert_eq!(mgr.send_channel_data(h, local_cid, &[1]), None);

        // First UnacceptableParams with Mtu(600) triggers exactly 1 retry with a new id.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::UnacceptableParams,
                    options: vec![ConfigOption::Mtu(600)],
                },
            ),
            30,
        );
        let sent = decode_sent_sig(&actions, h);
        assert_eq!(sent.len(), 1);
        let retry_id = match &sent[0] {
            SigCommand::ConfigurationRequest {
                id,
                dest_cid: 0x00D0,
                flags: 0x0000,
                options,
            } => {
                assert_ne!(*id, cfg_req_id);
                assert_eq!(options, &[ConfigOption::Mtu(600)]);
                *id
            }
            other => panic!("expected retry ConfigurationRequest(Mtu(600)), got {other:?}"),
        };

        // Second UnacceptableParams must stop retrying, tear down the channel, and emit StatusChanged.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: retry_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::UnacceptableParams,
                    options: vec![ConfigOption::Mtu(512)],
                },
            ),
            40,
        );
        assert!(matches!(
            decode_sent_sig(&actions, h).as_slice(),
            [SigCommand::DisconnectionRequest {
                dest_cid: 0x00D0,
                source_cid,
                ..
            }] if *source_cid == local_cid
        ));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, L2capAction::StatusChanged(_)))
        );
        assert_eq!(mgr.send_channel_data(h, local_cid, &[1]), None);
    }

    #[test]
    fn open_channel_outbound_completes_handshake_and_enforces_avdtp_encryption() {
        let mut mgr = L2capManager::new();
        let raw_h = ConnHandle(0xF042);
        let h = ConnHandle::new(0x0042);

        // Unencrypted AVDTP open must request encryption without sending ConnectionRequest.
        let actions = mgr.open_channel(raw_h, PSM_AVDTP);
        assert_eq!(actions, vec![L2capAction::RequestEncryption { handle: h }]);
        assert!(decode_sent_sig(&actions, h).is_empty());

        // After encryption, outbound open sends ConnectionRequest.
        assert!(mgr.on_encryption_change(raw_h, 0x00, true).is_empty());
        let actions = mgr.open_channel(raw_h, PSM_AVDTP);
        let (req_id, local_cid) = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConnectionRequest {
                id,
                psm: PSM_AVDTP,
                source_cid,
            }] => {
                assert!(*source_cid >= MIN_DYNAMIC_CID);
                (*id, *source_cid)
            }
            other => panic!("expected ConnectionRequest(PSM_AVDTP), got {other:?}"),
        };

        // ConnectionResponse(Success) triggers ConfigurationRequest(Mtu(672)).
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                raw_h,
                SigCommand::ConnectionResponse {
                    id: req_id,
                    dest_cid: 0x00E0,
                    source_cid: local_cid,
                    result: ConnResult::Success,
                    status: ConnStatus::NoFurtherInfo,
                },
            ),
            10,
        );
        let cfg_req_id = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConfigurationRequest {
                id,
                dest_cid: 0x00E0,
                flags: 0x0000,
                options,
            }] => {
                assert_eq!(options, &[ConfigOption::Mtu(DEFAULT_L2CAP_MTU)]);
                *id
            }
            other => panic!("expected ConfigurationRequest(Mtu(672)), got {other:?}"),
        };

        // Complete dual config.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                raw_h,
                SigCommand::ConfigurationRequest {
                    id: 5,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![ConfigOption::Mtu(895)],
                },
            ),
            20,
        );
        assert!(matches!(
            decode_sent_sig(&actions, h).as_slice(),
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
                raw_h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Success,
                    options: vec![],
                },
            ),
            30,
        );
        assert_eq!(
            actions,
            vec![L2capAction::ChannelOpened {
                handle: h,
                psm: PSM_AVDTP,
                local_cid,
                remote_cid: 0x00E0,
                peer_mtu: 895,
            }]
        );
        assert_eq!(
            mgr.send_channel_data(raw_h, local_cid, &[0x12, 0x34]),
            Some(wrap_basic_pdu(0x00E0, &[0x12, 0x34]))
        );
    }

    #[test]
    fn open_channel_outbound_handles_pending_and_rejection() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);
        let _ = mgr.on_encryption_change(h, 0x00, true);

        let actions = mgr.open_channel(h, PSM_AVDTP);
        let (req_id, local_cid) = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConnectionRequest { id, source_cid, .. }] => (*id, *source_cid),
            other => panic!("expected ConnectionRequest, got {other:?}"),
        };

        // Pending keeps waiting.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionResponse {
                    id: req_id,
                    dest_cid: 0x00E1,
                    source_cid: local_cid,
                    result: ConnResult::Pending,
                    status: ConnStatus::AuthenticationPending,
                },
            ),
            10,
        );
        assert!(actions.is_empty());

        // Rejection removes channel and emits ChannelOpenFailed.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionResponse {
                    id: req_id,
                    dest_cid: 0,
                    source_cid: local_cid,
                    result: ConnResult::PsmNotSupported,
                    status: ConnStatus::NoFurtherInfo,
                },
            ),
            20,
        );
        assert_eq!(
            actions,
            vec![L2capAction::ChannelOpenFailed {
                handle: h,
                psm: PSM_AVDTP,
                local_cid,
                result: ConnResult::PsmNotSupported,
            }]
        );

        // Channel is gone: late Success does nothing.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionResponse {
                    id: req_id,
                    dest_cid: 0x00E1,
                    source_cid: local_cid,
                    result: ConnResult::Success,
                    status: ConnStatus::NoFurtherInfo,
                },
            ),
            30,
        );
        assert!(actions.is_empty());
        assert!(mgr.close_channel(h, local_cid).is_empty());
    }

    #[test]
    fn close_channel_sends_disconnect_and_only_emits_closed_for_open() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);

        let open_cid = open_channel(&mut mgr, h, PSM_SDP, 0x00F0, 672, 0);
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x00F1,
                },
            ),
            10,
        );
        let cfg_cid = match &decode_sent_sig(&actions, h)[0] {
            SigCommand::ConnectionResponse { dest_cid, .. } => *dest_cid,
            other => panic!("expected ConnectionResponse, got {other:?}"),
        };

        let actions = mgr.close_channel(h, cfg_cid);
        assert!(matches!(
            decode_sent_sig(&actions, h).as_slice(),
            [SigCommand::DisconnectionRequest {
                dest_cid: 0x00F1,
                source_cid,
                ..
            }] if *source_cid == cfg_cid
        ));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, L2capAction::ChannelClosed { .. }))
        );

        let actions = mgr.close_channel(h, open_cid);
        assert!(matches!(
            decode_sent_sig(&actions, h).as_slice(),
            [SigCommand::DisconnectionRequest {
                dest_cid: 0x00F0,
                source_cid,
                ..
            }] if *source_cid == open_cid
        ));
        assert!(actions.contains(&L2capAction::ChannelClosed {
            handle: h,
            psm: PSM_SDP,
            local_cid: open_cid,
        }));
    }

    #[test]
    fn encryption_loss_on_outbound_wait_and_config_emits_channel_open_failed() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);
        let _ = mgr.on_encryption_change(h, 0x00, true);

        // Outbound channel in WaitConnectRsp (remote_cid == 0).
        let actions = mgr.open_channel(h, PSM_AVDTP);
        let (wait_req_id, wait_cid) = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConnectionRequest { id, source_cid, .. }] => (*id, *source_cid),
            other => panic!("expected ConnectionRequest for wait channel, got {other:?}"),
        };
        assert_ne!(wait_req_id, 0);

        // Outbound channel moved into Config (remote_cid != 0).
        let actions = mgr.open_channel(h, PSM_AVDTP);
        let (cfg_req_id, cfg_cid) = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConnectionRequest { id, source_cid, .. }] => (*id, *source_cid),
            other => panic!("expected ConnectionRequest for config channel, got {other:?}"),
        };
        let _ = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionResponse {
                    id: cfg_req_id,
                    dest_cid: 0x00F5,
                    source_cid: cfg_cid,
                    result: ConnResult::Success,
                    status: ConnStatus::NoFurtherInfo,
                },
            ),
            10,
        );

        let actions = mgr.on_encryption_change(h, 0x00, false);
        assert!(actions.contains(&L2capAction::ChannelOpenFailed {
            handle: h,
            psm: PSM_AVDTP,
            local_cid: wait_cid,
            result: ConnResult::SecurityBlock,
        }));
        assert!(actions.contains(&L2capAction::ChannelOpenFailed {
            handle: h,
            psm: PSM_AVDTP,
            local_cid: cfg_cid,
            result: ConnResult::SecurityBlock,
        }));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, L2capAction::ChannelClosed { .. }))
        );
        let sent = decode_sent_sig(&actions, h);
        assert!(matches!(
            sent.as_slice(),
            [SigCommand::DisconnectionRequest {
                dest_cid: 0x00F5,
                source_cid,
                ..
            }] if *source_cid == cfg_cid
        ));
    }

    #[test]
    fn connection_response_success_with_zero_dest_cid_emits_open_failed() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);
        let _ = mgr.on_encryption_change(h, 0x00, true);

        let actions = mgr.open_channel(h, PSM_AVDTP);
        let (req_id, local_cid) = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConnectionRequest { id, source_cid, .. }] => (*id, *source_cid),
            other => panic!("expected ConnectionRequest, got {other:?}"),
        };

        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionResponse {
                    id: req_id,
                    dest_cid: 0,
                    source_cid: local_cid,
                    result: ConnResult::Success,
                    status: ConnStatus::NoFurtherInfo,
                },
            ),
            10,
        );
        assert!(actions.contains(&L2capAction::ChannelOpenFailed {
            handle: h,
            psm: PSM_AVDTP,
            local_cid,
            result: ConnResult::NoResources,
        }));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, L2capAction::StatusChanged(_)))
        );
        assert!(mgr.close_channel(h, local_cid).is_empty());
    }

    #[test]
    fn config_response_rejected_tears_down_outbound_and_ignores_stale_or_duplicate() {
        let mut mgr = L2capManager::new();
        let h = ConnHandle::new(0x0042);
        let _ = mgr.on_encryption_change(h, 0x00, true);

        // First outbound channel: verify stale id and post-Success duplicate are ignored.
        let actions = mgr.open_channel(h, PSM_AVDTP);
        let (req_id, local_cid) = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConnectionRequest { id, source_cid, .. }] => (*id, *source_cid),
            other => panic!("expected ConnectionRequest, got {other:?}"),
        };
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionResponse {
                    id: req_id,
                    dest_cid: 0x0100,
                    source_cid: local_cid,
                    result: ConnResult::Success,
                    status: ConnStatus::NoFurtherInfo,
                },
            ),
            10,
        );
        let cfg_req_id = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConfigurationRequest { id, .. }] => *id,
            other => panic!("expected ConfigurationRequest, got {other:?}"),
        };

        // Mismatched id before Success is ignored.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id.wrapping_add(1),
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Rejected,
                    options: vec![],
                },
            ),
            15,
        );
        assert!(actions.is_empty());

        // Matching Success marks local_configured=true and clears local_config_id.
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
            20,
        );
        assert!(actions.is_empty());

        // Post-Success duplicate Rejected with the same id must be ignored.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id,
                    source_cid: local_cid,
                    flags: 0x0000,
                    result: ConfigResult::Rejected,
                    options: vec![],
                },
            ),
            25,
        );
        assert!(actions.is_empty());

        // Channel is still waiting for remote ConfigRequest and opens normally.
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationRequest {
                    id: 7,
                    dest_cid: local_cid,
                    flags: 0x0000,
                    options: vec![ConfigOption::Mtu(672)],
                },
            ),
            30,
        );
        assert!(actions.contains(&L2capAction::ChannelOpened {
            handle: h,
            psm: PSM_AVDTP,
            local_cid,
            remote_cid: 0x0100,
            peer_mtu: 672,
        }));

        // Second outbound channel: terminal ConfigResponse(Rejected) tears down & emits OpenFailed.
        let actions = mgr.open_channel(h, PSM_AVDTP);
        let (req_id2, local_cid2) = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConnectionRequest { id, source_cid, .. }] => (*id, *source_cid),
            other => panic!("expected ConnectionRequest, got {other:?}"),
        };
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConnectionResponse {
                    id: req_id2,
                    dest_cid: 0x0101,
                    source_cid: local_cid2,
                    result: ConnResult::Success,
                    status: ConnStatus::NoFurtherInfo,
                },
            ),
            40,
        );
        let cfg_req_id2 = match decode_sent_sig(&actions, h).as_slice() {
            [SigCommand::ConfigurationRequest { id, .. }] => *id,
            other => panic!("expected ConfigurationRequest, got {other:?}"),
        };
        let actions = mgr.on_acl_pdu(
            &sig_pdu(
                h,
                SigCommand::ConfigurationResponse {
                    id: cfg_req_id2,
                    source_cid: local_cid2,
                    flags: 0x0000,
                    result: ConfigResult::Rejected,
                    options: vec![],
                },
            ),
            50,
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, L2capAction::StatusChanged(_)))
        );
        assert!(actions.contains(&L2capAction::ChannelOpenFailed {
            handle: h,
            psm: PSM_AVDTP,
            local_cid: local_cid2,
            result: ConnResult::NoResources,
        }));
        assert!(matches!(
            decode_sent_sig(&actions, h).as_slice(),
            [SigCommand::DisconnectionRequest {
                dest_cid: 0x0101,
                source_cid,
                ..
            }] if *source_cid == local_cid2
        ));
        assert!(mgr.close_channel(h, local_cid2).is_empty());
    }
}
